//! Dictation history (`history.jsonl`), and saved failed audio.

use std::fs;
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use jiff::tz::TimeZone;
use jiff::{Timestamp, ZonedDateTime};
use serde::{Deserialize, Serialize};

use crate::audio::encode_wav;
use crate::config::HistoryConfig;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptionInfo {
    pub provider: String,
    pub model: String,
    pub ms: u64,
    pub keyterms: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PolishInfo {
    pub model: String,
    pub ms: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Costs {
    pub transcription: Option<f64>,
    pub polish: Option<f64>,
    pub total: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Delivered {
    Pasted,
    Clipboard,
    /// Android inserted text directly through its input connection.
    Inserted,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct HistoryEntry {
    pub ts: String,
    /// Unique id (UUID v4). Older entries have none (sync derives one from the device and `ts`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Sync device id of the device that recorded the entry (only when sync is set up).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// "command" for command mode; absent for dictations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    pub duration_sec: f64,
    pub transcription: TranscriptionInfo,
    pub polish: Option<PolishInfo>,
    pub raw: String,
    pub text: String,
    pub words: usize,
    pub delivered: Option<Delivered>,
    pub cost_usd: Costs,
    /// True when this entry is a retry of a failed recording.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<bool>,
    /// Translation pair used, e.g. "fr>en".
    #[serde(skip_serializing_if = "Option::is_none")]
    pub translation: Option<String>,
    /// Word count of a transcript pasted without polish because it was shorter than polish.minWords.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub polish_skipped: Option<usize>,
    /// Command mode: the text that was selected when the command was spoken (null: nothing selected).
    #[serde(
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_some",
        default
    )]
    pub selection: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_file: Option<String>,
}

fn deserialize_some<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

pub fn count_words(text: &str) -> usize {
    text.split_whitespace().count()
}

/// "2026-09" in local time.
pub fn month_key(date: &ZonedDateTime) -> String {
    format!("{}-{:02}", date.year(), date.month())
}

/// ISO timestamp like JavaScript's `toISOString()`.
pub fn iso_timestamp(date: Timestamp) -> String {
    date.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// Parses an RFC 3339 timestamp (`2026-09-01T12:00:00.000Z`, `2026-09-01T14:00:00+02:00`).
pub fn parse_timestamp(ts: &str) -> Option<Timestamp> {
    ts.parse().ok()
}

/// The current time in the system time zone.
pub fn now_local() -> ZonedDateTime {
    ZonedDateTime::now()
}

/// An instant in the system time zone.
pub fn to_local(t: Timestamp) -> ZonedDateTime {
    t.to_zoned_datetime(TimeZone::system())
}

/// An RFC 3339 timestamp formatted in local time with `strftime` directives.
pub fn local_time(ts: &str, format: &str) -> Option<String> {
    jiff::fmt::strtime::format(format, &to_local(parse_timestamp(ts)?)).ok()
}

pub fn entry_month(entry: &HistoryEntry) -> Option<String> {
    parse_timestamp(&entry.ts).map(|t| month_key(&to_local(t)))
}

pub struct History {
    file: PathBuf,
    audio_dir: PathBuf,
    enabled: bool,
    save_failed_audio: bool,
}

impl History {
    pub fn new(opts: &HistoryConfig, base_dir: &Path) -> Self {
        let file = crate::paths::resolve(base_dir, &opts.path);
        let audio_dir = crate::paths::resolve(base_dir, &opts.failed_audio_dir);
        Self {
            file,
            audio_dir,
            enabled: opts.enabled,
            save_failed_audio: opts.save_failed_audio,
        }
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    pub fn append(&self, entry: &HistoryEntry) {
        if !self.enabled {
            return;
        }
        let result = (|| -> std::io::Result<()> {
            if let Some(dir) = self.file.parent() {
                fs::create_dir_all(dir)?;
            }
            let line = serde_json::to_string(entry).map_err(std::io::Error::other)?;
            let mut f = crate::private_file::append(&self.file)?;
            writeln!(f, "{line}")
        })();
        if let Err(e) = result {
            crate::warn!("[history] write failed: {e}");
        }
    }

    /// Save audio whose transcription failed, so it can be re-transcribed by hand.
    pub fn save_failed_audio(&self, pcm: &[i16], ts: Timestamp) -> Option<String> {
        if !self.save_failed_audio {
            return None;
        }
        let name = format!("failed-{}.wav", iso_timestamp(ts).replace([':', '.'], "-"));
        let file = self.audio_dir.join(name);
        let result = (|| -> anyhow::Result<()> {
            fs::create_dir_all(&self.audio_dir)?;
            crate::private_file::write(&file, encode_wav(pcm))
        })();
        match result {
            Ok(()) => Some(file.to_string_lossy().into_owned()),
            Err(e) => {
                crate::warn!("[history] could not save audio: {e}");
                None
            }
        }
    }
}

/// Call `f` with every entry of the file from byte `start`, oldest first, one line in memory at a time.
pub fn for_each_entry(file: &Path, start: u64, mut f: impl FnMut(HistoryEntry)) {
    let Ok(mut file) = fs::File::open(file) else {
        return;
    };
    if file.seek(SeekFrom::Start(start)).is_err() {
        return;
    }
    for line in BufReader::new(file).split(b'\n') {
        let Ok(line) = line else { break };
        if let Ok(entry) = serde_json::from_slice(&line) {
            f(entry);
        }
    }
}

pub fn read_history(file: &Path) -> Vec<HistoryEntry> {
    let mut entries = Vec::new();
    for_each_entry(file, 0, |e| entries.push(e));
    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn months_use_local_time() {
        let just_after_midnight = jiff::civil::date(2026, 9, 1)
            .at(0, 30, 0, 0)
            .to_zoned_datetime(TimeZone::system())
            .unwrap();
        let entry = HistoryEntry {
            ts: iso_timestamp(just_after_midnight.timestamp()),
            ..Default::default()
        };
        assert_eq!(entry_month(&entry).as_deref(), Some("2026-09"));
    }

    #[test]
    fn unreadable_lines_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("history.jsonl");
        fs::write(&file, b"{\"raw\":\"a\"}\r\n\n{oops\n\xff\n{\"raw\":\"b\"}").unwrap();
        let raws: Vec<String> = read_history(&file).into_iter().map(|e| e.raw).collect();
        assert_eq!(raws, ["a", "b"]);
    }

    #[test]
    fn selection_null_round_trips() {
        let e = HistoryEntry {
            selection: Some(None),
            ..Default::default()
        };
        let json = serde_json::to_string(&e).unwrap();
        assert!(json.contains("\"selection\":null"));
        let back: HistoryEntry = serde_json::from_str(&json).unwrap();
        assert_eq!(back.selection, Some(None));
    }
}
