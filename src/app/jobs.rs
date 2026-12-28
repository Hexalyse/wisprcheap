//! Processing jobs, run one at a time so pastes land in the order they were spoken.

use std::sync::Arc;
use std::time::Instant;

use anyhow::Result;
use jiff::Timestamp;

use crate::audio::{loudest_window_db, pcm_duration_ms};
use crate::clipboard;
use crate::config::ensure_config_file;
use crate::dictionary::{AddTermResult, add_dictionary_term};
use crate::history::{
    Delivered, HistoryEntry, PolishInfo, TranscriptionInfo, count_words, iso_timestamp,
};
use crate::output::{capture_selection, deliver};
use crate::overlay::Feedback;
use crate::pricing::{llm_cost_with, transcription_cost_with};
use crate::sounds::Cue;
use crate::{error, info, say};

use super::shared::{CommandContext, LastFailed, Pipeline, Shared, fixed, js_number};

pub enum AddWordSource {
    Selection,
    Clipboard,
}

pub enum Job {
    Dictation {
        pcm: Arc<Vec<i16>>,
        retry: bool,
    },
    Command {
        pcm: Arc<Vec<i16>>,
        /// Run a failed command again (from the tray).
        retry: Option<CommandContext>,
    },
    AddWord(AddWordSource),
}

impl Job {
    /// Processes a recording (the overlay shows these).
    pub fn has_audio(&self) -> bool {
        !matches!(self, Job::AddWord(_))
    }
}

pub async fn worker(shared: Arc<Shared>, mut rx: tokio::sync::mpsc::UnboundedReceiver<Job>) {
    while let Some(job) = rx.recv().await {
        let sh = shared.clone();
        let audio = job.has_audio();
        // Run in its own task so a bug in one job doesn't stop the queue.
        let result = tokio::spawn(async move {
            match job {
                Job::Dictation { pcm, retry } => process_dictation(&sh, pcm, retry).await,
                Job::Command { pcm, retry } => process_command(&sh, pcm, retry).await,
                Job::AddWord(source) => add_word(&sh, source).await,
            }
        })
        .await;
        if let Err(e) = result {
            error!("Unexpected error: {e}");
            if audio {
                shared.overlay_feedback(Feedback::Error);
            }
        }
        {
            let mut st = shared.status.lock().unwrap();
            st.pending = st.pending.saturating_sub(1);
            if audio {
                st.audio_jobs = st.audio_jobs.saturating_sub(1);
            }
            st.busy_label = "Transcribing...".into();
        }
        shared.update_status();
    }
}

/// Common checks before sending audio anywhere. Returns false (and logs why) when it should be dropped.
fn is_usable_audio(sh: &Shared, p: &Pipeline, pcm: &[i16]) -> bool {
    let duration_ms = pcm_duration_ms(pcm.len());
    if duration_ms < p.config.recording.min_duration_ms as f64 {
        info!("Discarded: too short ({} ms).", duration_ms.round());
        return false;
    }
    let level = loudest_window_db(pcm);
    let threshold = p.config.recording.silence_threshold_db;
    if level < threshold {
        info!(
            "Discarded: no speech detected (peak {} dBFS < {}).",
            fixed(level, 1),
            js_number(threshold)
        );
        sh.play(Cue::Cancel);
        sh.overlay_feedback(Feedback::Discarded);
        return false;
    }
    true
}

/// The overlay's feedback for a delivery.
fn delivered_feedback(delivered: Option<Delivered>) -> Feedback {
    match delivered {
        Some(Delivered::Pasted | Delivered::Inserted) => Feedback::Pasted,
        Some(Delivered::Clipboard) => Feedback::Copied,
        None => Feedback::Error,
    }
}

fn new_entry(p: &Pipeline, pcm: &[i16], started_at: Timestamp) -> HistoryEntry {
    HistoryEntry {
        ts: iso_timestamp(started_at),
        id: Some(uuid::Uuid::new_v4().to_string()),
        duration_sec: (pcm_duration_ms(pcm.len()) / 1000.0 * 100.0).round() / 100.0,
        transcription: TranscriptionInfo {
            provider: p.transcriber.provider.as_str().to_string(),
            model: p.transcriber.model.clone(),
            ms: 0,
            keyterms: p.transcriber.keyterm_count,
        },
        ..Default::default()
    }
}

/// Transcribe the recording. Fills the entry's transcription fields.
async fn transcribe(
    p: &Pipeline,
    pcm: &[i16],
    entry: &mut HistoryEntry,
    language: Option<&str>,
) -> Result<String> {
    let t0 = Instant::now();
    let raw = p.transcriber.transcribe(pcm, language).await?;
    entry.transcription.ms = t0.elapsed().as_millis() as u64;
    entry.raw = raw.clone();
    entry.cost_usd.transcription = transcription_cost_with(
        &p.config.pricing.overrides,
        &p.transcriber.model,
        entry.duration_sec,
        p.transcriber.keyterm_count,
    );
    Ok(raw)
}

fn timing_summary(entry: &HistoryEntry, llm_label: &str) -> String {
    let llm = if let Some(polish) = &entry.polish {
        format!(" | {llm_label} {} ms", polish.ms)
    } else if let Some(words) = entry.polish_skipped {
        format!(" | polish skipped ({words} words)")
    } else {
        String::new()
    };
    let cost = entry
        .cost_usd
        .total
        .map(|t| format!(" | ~${t:.5}"))
        .unwrap_or_default();
    format!(
        "{:.1}s audio | stt {} ms{llm}{cost}",
        entry.duration_sec, entry.transcription.ms
    )
}

struct FailedRecording {
    pcm: Arc<Vec<i16>>,
    started_at: Timestamp,
    /// False for a retry: its audio was already saved.
    save_audio: bool,
    command: Option<CommandContext>,
}

/// A recording couldn't be processed: record the failure, keep the audio, and offer "Retry last failed".
fn fail_recording(
    sh: &Shared,
    p: &Pipeline,
    mut entry: HistoryEntry,
    title: &str,
    message: &str,
    failed: FailedRecording,
) {
    entry.error = Some(message.to_string());
    if failed.save_audio {
        entry.audio_file = p.history.save_failed_audio(&failed.pcm, failed.started_at);
    }
    sh.record(p, &entry);
    sh.set_last_failed(Some(LastFailed {
        pcm: failed.pcm,
        ts: crate::history::to_local(failed.started_at),
        command: failed.command,
    }));
    sh.play(Cue::Error);
    sh.overlay_feedback(Feedback::Error);
    let saved = entry
        .audio_file
        .map(|f| format!("\n  Audio saved to {f}"))
        .unwrap_or_default();
    let hint = "Use \"Retry last failed\" in the tray menu to try again.";
    error!("{title}: {message}{saved}\n  {hint}");
    sh.notify_error(title, &format!("{message}\n{hint}"));
}

/// Dictation: transcribe, polish (or translate), paste. With `retry` (from the tray), the text only goes to
/// the clipboard, since focus is on the tray menu rather than on a text field.
pub async fn process_dictation(sh: &Arc<Shared>, pcm: Arc<Vec<i16>>, retry: bool) {
    let started_at = Timestamp::now();
    let p = sh.pipeline();
    if !is_usable_audio(sh, &p, &pcm) {
        return;
    }
    let mut entry = new_entry(&p, &pcm, started_at);
    if retry {
        entry.retry = Some(true);
    }
    let pair = sh.current_pair(&p);
    let translator = pair.as_ref().and_then(|pair| p.translators.get(&pair.id));
    if let Some(pair) = &pair {
        entry.translation = Some(pair.id.clone());
    }

    let language = pair.as_ref().and_then(|pair| pair.from.clone());
    let raw = match transcribe(&p, &pcm, &mut entry, language.as_deref()).await {
        Ok(raw) => raw,
        Err(e) => {
            fail_recording(
                sh,
                &p,
                entry,
                "Transcription failed",
                &e.to_string(),
                FailedRecording {
                    pcm,
                    started_at,
                    save_audio: !retry,
                    command: None,
                },
            );
            return;
        }
    };
    if retry {
        sh.set_last_failed(None);
    }

    if raw.is_empty() {
        info!("Discarded: the transcript is empty.");
        sh.record(&p, &entry);
        sh.play(Cue::Cancel);
        sh.overlay_feedback(Feedback::Discarded);
        return;
    }

    // Translate, or polish (short transcripts skip polish). Falls back to the raw transcript on any failure.
    let mut text = raw.clone();
    let words = count_words(&raw);
    let min_words = p.config.polish.min_words as usize;
    let skip_polish = translator.is_none() && min_words > 0 && words < min_words;
    let llm = translator.or(if skip_polish {
        None
    } else {
        p.polisher.as_ref()
    });
    if skip_polish && p.polisher.is_some() {
        entry.polish_skipped = Some(words);
    }
    if let Some(llm) = llm {
        let t1 = Instant::now();
        let mut info = PolishInfo {
            model: llm.model.clone(),
            ..Default::default()
        };
        match llm.polish(&raw).await {
            Ok(result) => {
                text = result.text;
                info.input_tokens = result.input_tokens;
                info.output_tokens = result.output_tokens;
                entry.cost_usd.polish = llm_cost_with(
                    &p.config.pricing.overrides,
                    &llm.model,
                    result.input_tokens,
                    result.output_tokens,
                );
            }
            Err(e) => {
                let message = e.to_string();
                error!("{message}\n  Using the raw transcript.");
                if translator.is_some() {
                    sh.notify_error(
                        "Translation failed",
                        &format!("{message}\nThe untranslated text was pasted."),
                    );
                }
                info.error = Some(message);
            }
        }
        info.ms = t1.elapsed().as_millis() as u64;
        entry.polish = Some(info);
    }

    sh.set_last_text(&text);
    let output = if p.config.output.trailing_space {
        format!("{text} ")
    } else {
        text.clone()
    };
    let mut output_opts = p.config.output.clone();
    if retry {
        output_opts.paste = false;
    }
    match deliver(&output, &output_opts, &sh.hotkey).await {
        Ok(delivered) => entry.delivered = Some(delivered),
        Err(e) => {
            sh.play(Cue::Error);
            error!("Could not copy/paste the text: {e}");
            sh.notify_error("Could not paste", &e.to_string());
        }
    }
    sh.overlay_feedback(delivered_feedback(entry.delivered));
    sh.finish_entry(&p, &mut entry, &text);

    let action = if retry {
        "Retry succeeded, copied to the clipboard"
    } else if entry.delivered == Some(Delivered::Pasted) {
        "Pasted"
    } else {
        "Copied"
    };
    let llm_label = match (&pair, translator) {
        (Some(pair), Some(_)) => format!("translate to {}", pair.to),
        _ => "polish".to_string(),
    };
    info!("{action} ({})", timing_summary(&entry, &llm_label));
    if retry {
        sh.play(Cue::Added);
    }
    if p.config.history.enabled && p.config.history.log_dictated_text {
        if text != raw {
            say!("  raw:  {raw}");
        }
        say!("  text: {text}");
    }
}

/// Command mode: copy the selection, transcribe the spoken instruction, let the LLM rewrite or write, paste.
/// With `retry` (from the tray), it applies to the selection of the failed attempt, and the result only goes
/// to the clipboard, since focus is on the tray menu.
pub async fn process_command(sh: &Arc<Shared>, pcm: Arc<Vec<i16>>, retry: Option<CommandContext>) {
    let started_at = Timestamp::now();
    let is_retry = retry.is_some();
    let p = sh.pipeline();
    let Some(commander) = p.commander.as_ref() else {
        if is_retry {
            info!("Command mode is off (hotkey.commandKeys): the command can't be retried.");
        }
        return;
    };
    if !is_usable_audio(sh, &p, &pcm) {
        return;
    }
    sh.status.lock().unwrap().busy_label = "Running command...".into();
    sh.update_status();
    let mut entry = new_entry(&p, &pcm, started_at);
    entry.mode = Some("command".into());
    if is_retry {
        entry.retry = Some(true);
    }
    let fail = |entry: HistoryEntry, message: &str, selection: Option<String>| {
        fail_recording(
            sh,
            &p,
            entry,
            "Command failed",
            message,
            FailedRecording {
                pcm: pcm.clone(),
                started_at,
                save_audio: !is_retry,
                command: Some(CommandContext { selection }),
            },
        );
    };

    // Copy the selection while the instruction is being transcribed.
    let hotkey = sh.hotkey.clone();
    let terminal_apps = p.config.output.terminal_apps.clone();
    let selection_task = tokio::spawn(async move {
        match retry {
            Some(context) => Ok(context.selection),
            None => capture_selection(&hotkey, &terminal_apps).await,
        }
    });
    let transcribed = transcribe(&p, &pcm, &mut entry, None).await;
    let selection = match selection_task.await {
        Ok(Ok(selection)) => selection,
        Ok(Err(e)) => {
            let message = format!("{e}. A retry runs without the selected text.");
            return fail(entry, &message, None);
        }
        Err(e) => {
            let message = format!(
                "could not capture the selection: {e}. A retry runs without the selected text."
            );
            return fail(entry, &message, None);
        }
    };
    entry.selection = Some(selection.clone());
    let instruction = match transcribed {
        Ok(i) => i,
        Err(e) => {
            return fail(entry, &format!("Transcription failed: {e}"), selection);
        }
    };

    if instruction.is_empty() {
        info!("Command discarded: the instruction is empty.");
        if is_retry {
            sh.set_last_failed(None);
        }
        sh.record(&p, &entry);
        sh.play(Cue::Cancel);
        sh.overlay_feedback(Feedback::Discarded);
        return;
    }
    let log_text = p.config.history.enabled && p.config.history.log_dictated_text;

    let t1 = Instant::now();
    let mut info = PolishInfo {
        model: commander.model.clone(),
        ..Default::default()
    };
    let text = match commander.run(&instruction, selection.as_deref()).await {
        Ok(result) => {
            info.input_tokens = result.input_tokens;
            info.output_tokens = result.output_tokens;
            entry.cost_usd.polish = llm_cost_with(
                &p.config.pricing.overrides,
                &commander.model,
                result.input_tokens,
                result.output_tokens,
            );
            result.text
        }
        Err(e) => {
            let message = e.to_string();
            info.ms = t1.elapsed().as_millis() as u64;
            info.error = Some(message.clone());
            entry.polish = Some(info);
            fail(entry, &message, selection);
            if log_text {
                say!("  instruction: {instruction}");
            }
            return;
        }
    };
    info.ms = t1.elapsed().as_millis() as u64;
    entry.polish = Some(info);

    if is_retry {
        sh.set_last_failed(None);
    }

    sh.set_last_text(&text);
    let mut output_opts = p.config.output.clone();
    if is_retry {
        output_opts.paste = false;
    }
    match deliver(&text, &output_opts, &sh.hotkey).await {
        Ok(delivered) => entry.delivered = Some(delivered),
        Err(e) => {
            sh.play(Cue::Error);
            error!("Could not copy/paste the text: {e}");
            sh.notify_error("Could not paste", &e.to_string());
        }
    }
    sh.overlay_feedback(delivered_feedback(entry.delivered));
    sh.finish_entry(&p, &mut entry, &text);

    let target = match &selection {
        Some(sel) => format!(
            "replaced the selection ({} chars)",
            sel.encode_utf16().count()
        ),
        None => "inserted at the cursor".to_string(),
    };
    let what = if is_retry {
        "retry succeeded, copied to the clipboard".to_string()
    } else if entry.delivered == Some(Delivered::Pasted) {
        target
    } else {
        "result copied".to_string()
    };
    info!("Command {what} ({})", timing_summary(&entry, "llm"));
    if is_retry {
        sh.play(Cue::Added);
    }
    if log_text {
        say!("  instruction: {instruction}");
        let result = if text.encode_utf16().count() > 300 {
            format!(
                "{}...",
                String::from_utf16_lossy(&text.encode_utf16().take(300).collect::<Vec<_>>())
            )
        } else {
            text.clone()
        };
        say!("  result:      {result}");
    }
}

/// Add the selected text (shortcut) or the clipboard content (tray) to the dictionary in config.yaml.
pub async fn add_word(sh: &Arc<Shared>, source: AddWordSource) {
    let text = match source {
        AddWordSource::Selection => {
            let terminal_apps = sh.pipeline().config.output.terminal_apps.clone();
            match capture_selection(&sh.hotkey, &terminal_apps).await {
                Ok(selection) => selection,
                Err(e) => {
                    error!("Could not capture the selection for the dictionary: {e}");
                    sh.play(Cue::Error);
                    sh.notify_error("Not added to the dictionary", &e.to_string());
                    return;
                }
            }
        }
        AddWordSource::Clipboard => clipboard::read().await.ok(),
    };
    let p = sh.pipeline();
    let result = ensure_config_file(p.config_path.as_deref()).and_then(|file| {
        add_dictionary_term(&file, text.as_deref().unwrap_or_default()).map(|r| (file, r))
    });
    match result {
        Ok((_, (term, AddTermResult::Exists))) => {
            info!("\"{term}\" is already in the dictionary.");
            sh.play(Cue::Cancel);
        }
        Ok((file, (term, AddTermResult::Added))) => {
            let name = file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            info!(
                "Added \"{term}\" to the dictionary. Add soundsLike hints in {name} if it's often misheard."
            );
            sh.play(Cue::Added);
            sh.schedule_reload(); // the file watcher would also catch it; this covers a watcher that failed to start
        }
        Err(e) => {
            error!("Could not add to the dictionary: {e}");
            sh.play(Cue::Error);
            sh.notify_error("Not added to the dictionary", &e.to_string());
        }
    }
}

pub async fn copy_last(sh: &Arc<Shared>) {
    let Some(text) = sh.status.lock().unwrap().last_text.clone() else {
        return;
    };
    match clipboard::write(text).await {
        Ok(()) => info!("Copied the last dictation to the clipboard."),
        Err(e) => error!("Could not copy to the clipboard: {e}"),
    }
}
