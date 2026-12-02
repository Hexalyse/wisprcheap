//! Speech-to-text: ElevenLabs Scribe or OpenAI.

use std::time::Duration;

use anyhow::{Result, anyhow};
use reqwest::multipart::{Form, Part};
use serde_json::Value;

use crate::audio::{encode_wav, pcm_bytes};
use crate::config::{
    Config, DictionaryEntry, ElevenLabsConfig, OpenAiTranscriptionConfig, Provider,
};
use crate::lang::canonical_language;
use crate::llm::{client, read_error, request_error, trim_slash};

/// ElevenLabs Scribe v3-only parameters (`numbers_format`, `secondary_language_codes`) are rejected
/// with `invalid_parameters` by older Scribe models (`scribe_v1`, `scribe_v2`).
fn is_scribe_v3(model: &str) -> bool {
    let model = model.trim();
    model == "scribe_v3" || model.starts_with("scribe_v3_")
}

/// Scribe keyterm rules: < 50 chars, at most 5 words, none of `<>{}[]\`, max 1000 terms.
pub fn to_scribe_keyterms(dictionary: &[DictionaryEntry]) -> (Vec<String>, Vec<String>) {
    let mut keyterms = Vec::new();
    let mut skipped = Vec::new();
    for DictionaryEntry { term, .. } in dictionary {
        let ok = term.encode_utf16().count() < 50
            && term.split_whitespace().count() <= 5
            && !term.contains(['<', '>', '{', '}', '[', ']', '\\']);
        if ok && keyterms.len() < 1000 {
            keyterms.push(term.clone());
        } else {
            skipped.push(term.clone());
        }
    }
    (keyterms, skipped)
}

enum Backend {
    ElevenLabs {
        opts: ElevenLabsConfig,
        keyterms: Vec<String>,
    },
    OpenAi {
        opts: OpenAiTranscriptionConfig,
        prompt: String,
    },
}

pub struct Transcriber {
    pub provider: Provider,
    pub model: String,
    /// Number of dictionary terms actually sent to the API (for cost estimates).
    pub keyterm_count: usize,
    language: String,
    timeout: Duration,
    backend: Backend,
}

impl Transcriber {
    pub fn new(config: &Config, dictionary: &[DictionaryEntry]) -> Self {
        let t = &config.transcription;
        let timeout = Duration::from_millis(t.timeout_ms);
        match t.provider {
            Provider::Elevenlabs => {
                let opts = t.elevenlabs.clone();
                let (keyterms, skipped) = if opts.keyterms {
                    to_scribe_keyterms(dictionary)
                } else {
                    (Vec::new(), Vec::new())
                };
                if !skipped.is_empty() {
                    crate::warn!(
                        "[transcribe] Skipped dictionary entries not valid as Scribe keyterms: {}",
                        skipped.join(", ")
                    );
                }
                if keyterms.len() > 100 {
                    crate::warn!(
                        "[transcribe] {} keyterms: ElevenLabs bills each request at least 20 s above 100 keyterms.",
                        keyterms.len()
                    );
                }
                if !is_scribe_v3(&opts.model) && !opts.secondary_languages.is_empty() {
                    crate::warn!(
                        "[transcribe] secondaryLanguages is only supported by Scribe v3; ignored for model {}.",
                        opts.model
                    );
                } else if is_scribe_v3(&opts.model)
                    && !opts.secondary_languages.is_empty()
                    && (t.language.trim().is_empty() || t.language.trim().eq_ignore_ascii_case("auto"))
                {
                    crate::warn!(
                        "[transcribe] secondaryLanguages requires transcription.language to be set (not auto); ignored unless a translation pair sets a source language."
                    );
                }
                Self {
                    provider: Provider::Elevenlabs,
                    model: opts.model.clone(),
                    keyterm_count: keyterms.len(),
                    language: t.language.clone(),
                    timeout,
                    backend: Backend::ElevenLabs { opts, keyterms },
                }
            }
            Provider::Openai => {
                let opts = t.openai.clone();
                let terms: Vec<&str> = dictionary.iter().map(|d| d.term.as_str()).collect();
                let vocabulary = if terms.is_empty() {
                    String::new()
                } else {
                    format!("Vocabulary: {}.", terms.join(", "))
                };
                let prompt = [opts.prompt.trim().to_string(), vocabulary]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                Self {
                    provider: Provider::Openai,
                    model: opts.model.clone(),
                    keyterm_count: 0,
                    language: t.language.clone(),
                    timeout,
                    backend: Backend::OpenAi { opts, prompt },
                }
            }
        }
    }

    /// `language`: spoken language for this request (overrides the config), or None to use the config.
    pub async fn transcribe(&self, pcm: &[i16], language: Option<&str>) -> Result<String> {
        let lang = language.unwrap_or(&self.language).trim().to_string();
        let primary = (!lang.is_empty() && !lang.eq_ignore_ascii_case("auto")).then_some(lang.as_str());
        let res = match &self.backend {
            Backend::ElevenLabs { opts, keyterms } => {
                // Raw 16 kHz mono s16le is accepted directly and gives lower latency than an encoded file.
                let file = Part::bytes(pcm_bytes(pcm))
                    .file_name("audio.pcm")
                    .mime_str("application/octet-stream")?;
                let mut form = Form::new()
                    .text("model_id", opts.model.clone())
                    .part("file", file)
                    .text("file_format", "pcm_s16le_16")
                    .text("tag_audio_events", "false")
                    .text("timestamps_granularity", "none");
                if let Some(primary) = primary {
                    form = form.text("language_code", primary.to_string());
                }
                if opts.no_verbatim {
                    form = form.text("no_verbatim", "true");
                }
                if is_scribe_v3(&opts.model) {
                    if let Some(fmt) = opts.numbers_format.api_value() {
                        form = form.text("numbers_format", fmt);
                    }
                    // ElevenLabs returns HTTP 500 when secondary_language_codes is sent without language_code.
                    if let Some(primary) = primary {
                        let primary_canon = canonical_language(primary);
                        for code in &opts.secondary_languages {
                            if primary_canon.as_deref() == Some(code.as_str()) {
                                continue;
                            }
                            form = form.text("secondary_language_codes", code.clone());
                        }
                    }
                }
                for term in keyterms {
                    form = form.text("keyterms", term.clone());
                }
                let res = client()
                    .post(format!("{}/v1/speech-to-text", trim_slash(&opts.base_url)))
                    .timeout(self.timeout)
                    .header("xi-api-key", opts.api_key.clone().unwrap_or_default())
                    .multipart(form)
                    .send()
                    .await
                    .map_err(request_error)?;
                if !res.status().is_success() {
                    return Err(anyhow!("ElevenLabs: {}", read_error(res).await));
                }
                res
            }
            Backend::OpenAi { opts, prompt } => {
                let file = Part::bytes(encode_wav(pcm))
                    .file_name("audio.wav")
                    .mime_str("audio/wav")?;
                let mut form = Form::new()
                    .text("model", opts.model.clone())
                    .part("file", file)
                    .text("response_format", "json")
                    .text("temperature", "0");
                if let Some(primary) = primary {
                    form = form.text("language", primary.to_string());
                }
                if !prompt.is_empty() {
                    form = form.text("prompt", prompt.clone());
                }
                let res = client()
                    .post(format!(
                        "{}/audio/transcriptions",
                        trim_slash(&opts.base_url)
                    ))
                    .timeout(self.timeout)
                    .bearer_auth(opts.api_key.clone().unwrap_or_default())
                    .multipart(form)
                    .send()
                    .await
                    .map_err(request_error)?;
                if !res.status().is_success() {
                    return Err(anyhow!("OpenAI transcription: {}", read_error(res).await));
                }
                res
            }
        };
        let json: Value = res.json().await.map_err(request_error)?;
        Ok(json["text"].as_str().unwrap_or_default().trim().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::NumbersFormat;
    use axum::{Router, body::Bytes, http::HeaderMap, routing::post};
    use std::sync::{Arc, Mutex};

    fn parse_multipart_fields(content_type: &str, body: &[u8]) -> Vec<(String, String)> {
        let boundary = content_type
            .split("boundary=")
            .nth(1)
            .unwrap()
            .trim_matches('"');
        let delim = format!("--{boundary}");
        let raw = String::from_utf8_lossy(body);
        let mut fields = Vec::new();
        for part in raw.split(&delim).skip(1) {
            if part.starts_with("--") {
                break;
            }
            let part = part.strip_prefix("\r\n").unwrap_or(part);
            let Some((headers, rest)) = part.split_once("\r\n\r\n") else {
                continue;
            };
            let value = rest.strip_suffix("\r\n").unwrap_or(rest);
            let name = headers
                .split("name=\"")
                .nth(1)
                .and_then(|s| s.split('"').next())
                .unwrap_or_default();
            if name != "file" {
                fields.push((name.to_string(), value.to_string()));
            }
        }
        fields
    }

    async fn capture_elevenlabs_fields(
        config: Config,
        dict: &[DictionaryEntry],
        lang_override: Option<&str>,
    ) -> Vec<(String, String)> {
        let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let sink = captured.clone();
        let app = Router::new().route(
            "/v1/speech-to-text",
            post(move |headers: HeaderMap, body: Bytes| {
                let sink = sink.clone();
                async move {
                    let ct = headers
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default();
                    *sink.lock().unwrap() = parse_multipart_fields(ct, &body);
                    r#"{"text":"ok"}"#
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut config = config;
        config.transcription.elevenlabs.base_url = format!("http://{addr}");
        config.transcription.elevenlabs.api_key = Some("test-key".into());
        let transcriber = Transcriber::new(&config, dict);
        let text = transcriber.transcribe(&[0i16; 160], lang_override).await.unwrap();
        assert_eq!(text, "ok");
        server.abort();
        captured.lock().unwrap().clone()
    }

    fn values<'a>(fields: &'a [(String, String)], name: &str) -> Vec<&'a str> {
        fields
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    #[tokio::test]
    async fn scribe_v3_sends_numbers_format_and_secondary_languages() {
        let mut cfg = Config::default();
        cfg.transcription.language = "fr".into();
        cfg.transcription.elevenlabs.secondary_languages = vec!["en".into(), "fr".into()];
        let dict = vec![DictionaryEntry {
            term: "WisprCheap".into(),
            sounds_like: vec![],
        }];

        let fields = capture_elevenlabs_fields(cfg, &dict, None).await;
        assert_eq!(values(&fields, "model_id"), vec!["scribe_v3"]);
        assert_eq!(values(&fields, "language_code"), vec!["fr"]);
        assert_eq!(values(&fields, "numbers_format"), vec!["digits"]);
        // Primary language ("fr") is omitted from secondary_language_codes.
        assert_eq!(values(&fields, "secondary_language_codes"), vec!["en"]);
        assert_eq!(values(&fields, "keyterms"), vec!["WisprCheap"]);
        assert_eq!(values(&fields, "no_verbatim"), vec!["true"]);
    }

    #[tokio::test]
    async fn scribe_v3_auto_language_omits_secondary_and_auto_numbers_omits_param() {
        let mut cfg = Config::default();
        cfg.transcription.language = "auto".into();
        cfg.transcription.elevenlabs.numbers_format = NumbersFormat::Auto;
        cfg.transcription.elevenlabs.secondary_languages = vec!["en".into(), "fr".into()];

        let fields = capture_elevenlabs_fields(cfg.clone(), &[], None).await;
        assert!(values(&fields, "language_code").is_empty());
        assert!(values(&fields, "numbers_format").is_empty());
        // Omitted without a primary language_code (ElevenLabs rejects it with HTTP 500).
        assert!(values(&fields, "secondary_language_codes").is_empty());

        // Translation-pair override ("en") enables secondary_language_codes and filters "en" out.
        let fields = capture_elevenlabs_fields(cfg, &[], Some("en")).await;
        assert_eq!(values(&fields, "language_code"), vec!["en"]);
        assert_eq!(values(&fields, "secondary_language_codes"), vec!["fr"]);
    }

    #[tokio::test]
    async fn scribe_v2_omits_v3_only_parameters() {
        let mut cfg = Config::default();
        cfg.transcription.elevenlabs.model = "scribe_v2".into();
        cfg.transcription.elevenlabs.numbers_format = NumbersFormat::Digits;
        cfg.transcription.elevenlabs.secondary_languages = vec!["en".into()];

        let fields = capture_elevenlabs_fields(cfg, &[], None).await;
        assert_eq!(values(&fields, "model_id"), vec!["scribe_v2"]);
        assert!(values(&fields, "numbers_format").is_empty());
        assert!(values(&fields, "secondary_language_codes").is_empty());
    }
}
