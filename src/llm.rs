//! HTTP plumbing and the OpenAI-compatible Chat Completions call.

use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};

use crate::config::LlmOptions;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// No complete response arrived.
    Network,
    Timeout,
    /// The server answered with an error, `retry` tells whether it may go away by itself.
    Status {
        retry: bool,
        after: Option<Duration>,
    },
}

/// A failed request, with what's needed to decide whether to send it again.
#[derive(Debug)]
struct RequestError {
    message: String,
    failure: Failure,
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RequestError {}

/// Waits before the second and third attempts, unless the server says when to come back.
const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(400), Duration::from_millis(1200)];
/// The user is waiting: when the server asks for a longer pause, give up instead.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(5);

/// The pause before sending the request again, or None to give up. `attempt`: how many failed so far.
fn retry_delay(e: &anyhow::Error, attempt: usize, retry_timeouts: bool) -> Option<Duration> {
    let delay = *RETRY_DELAYS.get(attempt - 1)?;
    match e.downcast_ref::<RequestError>()?.failure {
        Failure::Network => Some(delay),
        // The user already waited for the whole timeout: only once more.
        Failure::Timeout => (retry_timeouts && attempt == 1).then_some(delay),
        Failure::Status { retry, after } => {
            let delay = delay.max(after.unwrap_or_default());
            (retry && delay <= MAX_RETRY_AFTER).then_some(delay)
        }
    }
}

/// Send a request up to three times when it fails for a reason that may be temporary: connection problems,
/// an overloaded server, too many requests.
pub async fn with_retries<T, F: Future<Output = Result<T>>>(
    what: &str,
    retry_timeouts: bool,
    mut request: impl FnMut() -> F,
) -> Result<T> {
    let mut attempt = 1;
    loop {
        let e = match request().await {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        let Some(delay) = retry_delay(&e, attempt, retry_timeouts) else {
            return Err(e);
        };
        crate::info!("{what} failed, trying again... ({e})");
        tokio::time::sleep(delay).await;
        attempt += 1;
    }
}

/// Shared client, so connections are kept alive between dictations.
pub fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            // Redirects can forward audio/text and nonstandard credentials such as xi-api-key.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("wisprcheap/", env!("CARGO_PKG_VERSION")))
            .build()
            .expect("HTTP client")
    })
}

/// The error of a request that got no (complete) response, with its causes.
fn request_error(e: reqwest::Error) -> anyhow::Error {
    if e.is_timeout() {
        return RequestError {
            message: "The operation was aborted due to timeout".into(),
            failure: Failure::Timeout,
        }
        .into();
    }
    let mut message = e.to_string();
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        let text = s.to_string();
        if !message.contains(&text) {
            message.push_str(": ");
            message.push_str(&text);
        }
        source = s.source();
    }
    if e.is_builder() {
        return anyhow!(message); // e.g. an invalid URL
    }
    RequestError {
        message,
        failure: Failure::Network,
    }
    .into()
}

/// "HTTP 401 Unauthorized: <body>" for a non-2xx response.
async fn status_error(label: &str, res: reqwest::Response) -> anyhow::Error {
    let status = res.status();
    let after = res
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok()?.trim().parse().ok())
        .map(Duration::from_secs);
    let body = res.text().await.unwrap_or_default();
    let reason = status.canonical_reason().unwrap_or("");
    let mut message = format!("{label}: HTTP {} {reason}", status.as_u16());
    if !body.is_empty() {
        message.push_str(": ");
        message.extend(body.chars().take(500));
    }
    // 429 also means "no credit left", which waiting doesn't fix.
    let out_of_credit = ["insufficient_quota", "quota_exceeded"]
        .iter()
        .any(|code| body.contains(code));
    let retry =
        (matches!(status.as_u16(), 408 | 425 | 429) || status.is_server_error()) && !out_of_credit;
    RequestError {
        message,
        failure: Failure::Status { retry, after },
    }
    .into()
}

/// Send a request and parse its JSON response. `label` starts the message of an HTTP error.
pub async fn send_json(label: &str, req: reqwest::RequestBuilder) -> Result<Value> {
    let res = req.send().await.map_err(request_error)?;
    if !res.status().is_success() {
        return Err(status_error(label, res).await);
    }
    let body = res.bytes().await.map_err(request_error)?;
    serde_json::from_slice(&body).map_err(|e| anyhow!("{label}: invalid response: {e}"))
}

pub fn trim_slash(url: &str) -> &str {
    url.strip_suffix('/').unwrap_or(url)
}

#[derive(Debug, Clone, Default)]
pub struct ChatResult {
    pub text: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// One non-streaming call to an OpenAI-compatible Chat Completions endpoint.
pub async fn chat_complete(
    opts: &LlmOptions,
    system: &str,
    user: &str,
    label: &str,
) -> Result<ChatResult> {
    let mut body = json!({
        "model": opts.model,
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user },
        ],
        "stream": false,
    });
    if let Some(effort) = opts.reasoning_effort.as_deref().filter(|e| !e.is_empty()) {
        body["reasoning_effort"] = json!(effort);
    }
    if let Some(t) = opts.temperature {
        body["temperature"] = json!(t);
    }

    let url = format!("{}/chat/completions", trim_slash(&opts.base_url));
    let json = with_retries(label, false, || {
        let mut req = client()
            .post(&url)
            .timeout(Duration::from_millis(opts.timeout_ms))
            .json(&body);
        if let Some(key) = opts.api_key.as_deref().filter(|k| !k.is_empty()) {
            req = req.bearer_auth(key);
        }
        send_json(label, req)
    })
    .await?;
    let choice = &json["choices"][0];
    match choice["finish_reason"].as_str() {
        Some("length") => bail!("{label}: the answer was cut off (the model's length limit)"),
        Some("content_filter") => bail!("{label}: the answer was blocked by a content filter"),
        _ => {}
    }
    Ok(ChatResult {
        text: choice["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        input_tokens: json["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
        output_tokens: json["usage"]["completion_tokens"].as_u64().unwrap_or(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::http::StatusCode;
    use axum::response::IntoResponse;

    /// Serves the given responses in order (the last one repeats). Returns its URL and the request count.
    async fn server(
        responses: Vec<(u16, &'static str, &'static str)>,
    ) -> (String, Arc<AtomicUsize>) {
        let count = Arc::new(AtomicUsize::new(0));
        let served = count.clone();
        let app = axum::Router::new().fallback(move || {
            let i = served.fetch_add(1, Ordering::SeqCst);
            let (status, retry_after, body) = responses[i.min(responses.len() - 1)];
            async move {
                let mut res = (StatusCode::from_u16(status).unwrap(), body).into_response();
                if !retry_after.is_empty() {
                    res.headers_mut()
                        .insert("retry-after", retry_after.parse().unwrap());
                }
                res
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, count)
    }

    async fn chat(url: &str) -> Result<ChatResult> {
        let opts = LlmOptions {
            api_key: None,
            base_url: url.into(),
            model: "m".into(),
            reasoning_effort: None,
            temperature: None,
            timeout_ms: 5000,
        };
        chat_complete(&opts, "system", "user", "Polish").await
    }

    const ANSWER: &str = r#"{"choices":[{"finish_reason":"stop","message":{"content":"Hi."}}]}"#;

    #[tokio::test]
    async fn temporary_errors_are_retried() {
        let (url, count) = server(vec![
            (503, "", "overloaded"),
            (429, "1", "slow down"),
            (200, "", ANSWER),
        ])
        .await;
        assert_eq!(chat(&url).await.unwrap().text, "Hi.");
        assert_eq!(count.load(Ordering::SeqCst), 3);

        let (url, count) = server(vec![(500, "", "broken")]).await;
        let e = chat(&url).await.unwrap_err().to_string();
        assert_eq!(e, "Polish: HTTP 500 Internal Server Error: broken");
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn lasting_errors_are_not_retried() {
        for response in [
            (401, "", "bad key"),
            (429, "", r#"{"error":{"code":"insufficient_quota"}}"#),
            (429, "60", "slow down"),
        ] {
            let (url, count) = server(vec![response]).await;
            assert!(chat(&url).await.is_err());
            assert_eq!(count.load(Ordering::SeqCst), 1, "{response:?}");
        }
    }

    #[tokio::test]
    async fn incomplete_answers_are_errors() {
        for (reason, expected) in [("length", "cut off"), ("content_filter", "blocked")] {
            let body = ANSWER.replace("stop", reason).leak();
            let (url, _) = server(vec![(200, "", body)]).await;
            let e = chat(&url).await.unwrap_err().to_string();
            assert!(e.contains(expected), "{e}");
        }
    }

    #[test]
    fn timeouts_are_retried_once_when_asked() {
        let e: anyhow::Error = RequestError {
            message: "timeout".into(),
            failure: Failure::Timeout,
        }
        .into();
        assert!(retry_delay(&e, 1, true).is_some());
        assert!(retry_delay(&e, 2, true).is_none());
        assert!(retry_delay(&e, 1, false).is_none());
    }
}
