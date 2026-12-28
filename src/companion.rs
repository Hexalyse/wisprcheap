//! Local, versioned interface for the optional desktop companion. No GUI dependency lives here.
//! Disk work is dispatched off the dictation actor. All writes use validated YAML patches.

use std::collections::{BTreeMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};
use jiff::ToSpan;
use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use wisprcheap_sync::{crypto::DataKey, profile::KIND_HISTORY, protocol::MeResponse};

use crate::config::{ConfigArgs, load_config_lenient, validate_config_text};
use crate::history::{HistoryEntry, for_each_entry, read_history};
use crate::sync::state::SyncState;
use crate::yaml_edit::YamlText;

pub const PREFIX: &str = "ui-v1 ";
pub const MAX_MESSAGE: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    Text,
    Secret,
    Number,
    Keys,
    /// Comma-separated list of string items (written as a YAML sequence).
    List,
    Bool,
    LongText,
    /// One of a fixed set of values, picked from a list.
    Choice(&'static [Choice]),
}

/// A value a `FieldKind::Choice` setting can take, and how it's shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    pub value: &'static str,
    pub label: &'static str,
}

impl Choice {
    /// The choice `value` stands for, ignoring case and dashes like the config file does (`edge-glow`).
    pub fn find(choices: &'static [Choice], value: &str) -> Option<Choice> {
        let key = |s: &str| s.replace('-', "").to_ascii_lowercase();
        let value = key(value.trim());
        choices.iter().copied().find(|c| key(c.value) == value)
    }
}

impl std::fmt::Display for Choice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label)
    }
}

const OVERLAY_STYLES: &[Choice] = &[
    Choice {
        value: "pill",
        label: "Pill (bottom of the screen)",
    },
    Choice {
        value: "edgeGlow",
        label: "Edge glow (around the active window)",
    },
];

const PROVIDERS: &[Choice] = &[
    Choice {
        value: "elevenlabs",
        label: "ElevenLabs",
    },
    Choice {
        value: "openai",
        label: "OpenAI (or a compatible endpoint)",
    },
];

const NUMBERS_FORMATS: &[Choice] = &[
    Choice {
        value: "digits",
        label: "Digits (42)",
    },
    Choice {
        value: "words",
        label: "Words (forty-two)",
    },
    Choice {
        value: "auto",
        label: "Auto (model decides)",
    },
];

pub struct SettingSpec {
    pub path: &'static str,
    pub section: &'static str,
    pub label: &'static str,
    pub kind: FieldKind,
    pub hint: &'static str,
}

macro_rules! fields {
    ($(($section:literal, $path:literal, $label:literal, $kind:expr, $hint:literal)),* $(,)?) => {
        pub const SETTINGS: &[SettingSpec] = &[$(SettingSpec { section: $section, path: $path, label: $label, kind: { use FieldKind::*; $kind }, hint: $hint }),*];
    };
}

fields![
    (
        "General",
        "hotkey.keys",
        "Dictation shortcut",
        Keys,
        "Key names separated by +, for example Ctrl + Win. Leave empty to dictate only through `wisprcheap record` (Omarchy's dictation keys)"
    ),
    (
        "General",
        "hotkey.commandKeys",
        "Command shortcut",
        Keys,
        "Leave empty to disable command mode"
    ),
    (
        "General",
        "hotkey.handsFreeKeys",
        "Hands-free shortcut",
        Keys,
        "Press once to record, again to finish, for example F9 or Ctrl + Win + Space. Leave empty to disable"
    ),
    (
        "General",
        "hotkey.addWordKeys",
        "Add-word shortcut",
        Keys,
        "Adds the selected word to your dictionary"
    ),
    (
        "General",
        "hotkey.handsFreeDoubleTap",
        "Double-tap for hands-free recording",
        Bool,
        "Tap again to finish"
    ),
    (
        "General",
        "hotkey.cancelOnOtherKey",
        "Cancel when another key is pressed",
        Bool,
        "Keeps system shortcuts usable"
    ),
    (
        "General",
        "hotkey.escapeCancels",
        "Escape cancels the recording",
        Bool,
        "However it was started: hands-free, or Omarchy's dictation keys"
    ),
    (
        "General",
        "hotkey.tapMaxMs",
        "Maximum tap duration (ms)",
        Number,
        "A longer press records normally"
    ),
    (
        "General",
        "hotkey.doubleTapWindowMs",
        "Double-tap interval (ms)",
        Number,
        "Time between the two taps"
    ),
    (
        "General",
        "overlay.enabled",
        "Show the native recording overlay",
        Bool,
        "The overlay remains native; this window is independent"
    ),
    (
        "General",
        "overlay.style",
        "Overlay style",
        Choice(OVERLAY_STYLES),
        "The pill shows a waveform at the bottom of the screen; the edge glow lights up the bottom of the window you're dictating into"
    ),
    (
        "General",
        "sounds.enabled",
        "Play sound cues",
        Bool,
        "Recording, processing and error feedback"
    ),
    (
        "General",
        "sounds.volume",
        "Sound volume",
        Number,
        "From 0 to 1"
    ),
    (
        "General",
        "notifications.errors",
        "Show error notifications",
        Bool,
        "Click a notification to open the log"
    ),
    (
        "Recording",
        "recording.device",
        "Microphone",
        Text,
        "default, a device index, or part of its name"
    ),
    (
        "Recording",
        "recording.minDurationMs",
        "Minimum recording length (ms)",
        Number,
        "Shorter recordings are discarded"
    ),
    (
        "Recording",
        "recording.tailMs",
        "Audio after releasing the shortcut (ms)",
        Number,
        "Helps keep the last word intact"
    ),
    (
        "Recording",
        "recording.maxDurationSec",
        "Maximum recording length (seconds)",
        Number,
        "Recording stops at this limit"
    ),
    (
        "Recording",
        "recording.silenceThresholdDb",
        "Silence threshold (dBFS)",
        Number,
        "Skip requests for audio quieter than this level"
    ),
    (
        "Speech-to-text",
        "transcription.provider",
        "Provider",
        Choice(PROVIDERS),
        "Which speech-to-text service transcribes your recordings"
    ),
    (
        "Speech-to-text",
        "transcription.language",
        "Spoken language",
        Text,
        "auto, en, fr, de, or another supported language code"
    ),
    (
        "Speech-to-text",
        "transcription.timeoutMs",
        "Request timeout (ms)",
        Number,
        "Applies to speech-to-text requests"
    ),
    (
        "Speech-to-text",
        "transcription.elevenlabs.apiKey",
        "ElevenLabs API key",
        Secret,
        "Empty inherits ELEVENLABS_API_KEY; ${VAR} references are preserved"
    ),
    (
        "Speech-to-text",
        "transcription.elevenlabs.model",
        "ElevenLabs model",
        Text,
        "For example scribe_v3"
    ),
    (
        "Speech-to-text",
        "transcription.elevenlabs.baseUrl",
        "ElevenLabs endpoint",
        Text,
        "Provider base URL"
    ),
    (
        "Speech-to-text",
        "transcription.elevenlabs.keyterms",
        "Send dictionary as keyterms",
        Bool,
        "ElevenLabs charges a keyterms surcharge"
    ),
    (
        "Speech-to-text",
        "transcription.elevenlabs.noVerbatim",
        "Let ElevenLabs remove filler words",
        Bool,
        "Use non-verbatim transcription"
    ),
    (
        "Speech-to-text",
        "transcription.elevenlabs.numbersFormat",
        "Numbers format",
        Choice(NUMBERS_FORMATS),
        "How Scribe v3 writes numbers (digits, words, or auto)"
    ),
    (
        "Speech-to-text",
        "transcription.elevenlabs.secondaryLanguages",
        "Secondary languages",
        List,
        "Comma-separated ISO codes for mixed-language audio, for example en (Scribe v3 only; requires Spoken language to be set, not auto)"
    ),
    (
        "Speech-to-text",
        "transcription.openai.apiKey",
        "OpenAI-compatible transcription key",
        Secret,
        "Empty inherits OPENAI_API_KEY"
    ),
    (
        "Speech-to-text",
        "transcription.openai.model",
        "OpenAI-compatible transcription model",
        Text,
        "For example gpt-4o-transcribe"
    ),
    (
        "Speech-to-text",
        "transcription.openai.baseUrl",
        "OpenAI-compatible transcription endpoint",
        Text,
        "Include /v1 where required"
    ),
    (
        "Speech-to-text",
        "transcription.openai.prompt",
        "Transcription context",
        LongText,
        "Dictionary terms are appended automatically"
    ),
    (
        "Cleanup",
        "polish.enabled",
        "Clean up dictations",
        Bool,
        "Remove filler words and fix punctuation"
    ),
    (
        "Cleanup",
        "polish.apiKey",
        "Cleanup API key",
        Secret,
        "Empty inherits OPENAI_API_KEY"
    ),
    (
        "Cleanup",
        "polish.model",
        "Cleanup model",
        Text,
        "Any model supported by your endpoint"
    ),
    (
        "Cleanup",
        "polish.baseUrl",
        "Cleanup endpoint",
        Text,
        "OpenAI-compatible Chat Completions endpoint"
    ),
    (
        "Cleanup",
        "polish.reasoningEffort",
        "Reasoning effort",
        Text,
        "none, low, medium, high; null disables the parameter"
    ),
    (
        "Cleanup",
        "polish.temperature",
        "Temperature",
        Number,
        "0 to 2, or null to omit the parameter"
    ),
    (
        "Cleanup",
        "polish.minWords",
        "Skip cleanup below this word count",
        Number,
        "0 always uses cleanup; translation still uses its model"
    ),
    (
        "Cleanup",
        "polish.timeoutMs",
        "Cleanup timeout (ms)",
        Number,
        "Falls back to the raw transcript on failure"
    ),
    (
        "Cleanup",
        "polish.instructions",
        "Cleanup instructions",
        LongText,
        "Instructions sent with each transcript"
    ),
    (
        "Command",
        "command.apiKey",
        "Command API key",
        Secret,
        "Empty inherits the cleanup key"
    ),
    (
        "Command",
        "command.model",
        "Command model",
        Text,
        "Empty inherits the cleanup model"
    ),
    (
        "Command",
        "command.baseUrl",
        "Command endpoint",
        Text,
        "Empty inherits the cleanup endpoint"
    ),
    (
        "Command",
        "command.reasoningEffort",
        "Command reasoning effort",
        Text,
        "Empty inherits cleanup; null disables it"
    ),
    (
        "Command",
        "command.temperature",
        "Command temperature",
        Number,
        "Empty inherits cleanup; null disables it"
    ),
    (
        "Command",
        "command.timeoutMs",
        "Command timeout (ms)",
        Number,
        "Applies to spoken commands"
    ),
    (
        "Translation",
        "translation.apiKey",
        "Translation API key",
        Secret,
        "Empty inherits the cleanup key"
    ),
    (
        "Translation",
        "translation.model",
        "Translation model",
        Text,
        "Empty inherits the cleanup model"
    ),
    (
        "Translation",
        "translation.baseUrl",
        "Translation endpoint",
        Text,
        "Empty inherits the cleanup endpoint"
    ),
    (
        "Translation",
        "translation.reasoningEffort",
        "Translation reasoning effort",
        Text,
        "Empty inherits cleanup; null disables it"
    ),
    (
        "Translation",
        "translation.temperature",
        "Translation temperature",
        Number,
        "Empty inherits cleanup; null disables it"
    ),
    (
        "Translation",
        "translation.timeoutMs",
        "Translation timeout (ms)",
        Number,
        "Applies when a translation pair is selected"
    ),
    (
        "Output & privacy",
        "output.paste",
        "Paste into the focused application",
        Bool,
        "Otherwise the result is copied to the clipboard"
    ),
    (
        "Output & privacy",
        "output.restoreClipboard",
        "Restore the previous clipboard after pasting",
        Bool,
        "Text, images and copied files"
    ),
    (
        "Output & privacy",
        "output.trailingSpace",
        "Append a space to dictations",
        Bool,
        "Helps consecutive dictations stay separated"
    ),
    (
        "Output & privacy",
        "history.enabled",
        "Keep dictation history",
        Bool,
        "Includes raw and cleaned-up text"
    ),
    (
        "Output & privacy",
        "history.path",
        "History file",
        Text,
        "Relative to your config folder, or an absolute path"
    ),
    (
        "Output & privacy",
        "history.saveFailedAudio",
        "Save audio when transcription fails",
        Bool,
        "Allows recovery of failed recordings"
    ),
    (
        "Output & privacy",
        "history.failedAudioDir",
        "Failed recordings folder",
        Text,
        "Relative to your config folder, or an absolute path"
    ),
    (
        "Output & privacy",
        "history.logDictatedText",
        "Write dictated text in the log",
        Bool,
        "Your dictations are in the history either way. Ignored when the history is off"
    ),
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigDocument {
    pub path: String,
    pub revision: String,
    pub fields: BTreeMap<String, Value>,
    pub dictionary: Value,
    pub pairs: Value,
    pub prices: Value,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    /// None removes an override; Some(null) is an explicit YAML null.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "change_value"
    )]
    pub value: Option<Value>,
}

fn change_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeStatus {
    pub running: bool,
    pub paused: bool,
    pub recording: bool,
    pub pending: usize,
    pub label: String,
    pub last_text: Option<String>,
    pub retry_available: bool,
    pub sync: Option<String>,
    pub translation: Option<String>,
    pub translations: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "request", rename_all = "camelCase")]
pub enum Request {
    Config,
    Save {
        revision: String,
        changes: Vec<Change>,
    },
    Activity {
        query: String,
        errors_only: bool,
        days: Option<u32>,
        #[serde(default)]
        scope: ActivityScope,
    },
    Status,
    Devices,
    Log,
    Pause {
        paused: bool,
    },
    Translate {
        index: i32,
    },
    CopyLast,
    RetryFailed,
    SyncNow,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "reply", content = "data", rename_all = "camelCase")]
pub enum Reply {
    Config(ConfigDocument),
    Activity(Activity),
    Status(RuntimeStatus),
    Devices(Vec<String>),
    Log(Vec<String>),
    Ok,
    Error(String),
}

impl Reply {
    pub fn json(self) -> String {
        serde_json::to_string(&self).unwrap_or_else(|_| {
            "{\"reply\":\"error\",\"data\":\"Could not encode response\"}".into()
        })
    }
}

fn revision(source: &str, env_files: &[PathBuf]) -> Result<String> {
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    source.hash(&mut hash);
    for file in env_files {
        file.hash(&mut hash);
        match std::fs::read(file) {
            Ok(bytes) => {
                1_u8.hash(&mut hash);
                bytes.hash(&mut hash);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0_u8.hash(&mut hash),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(format!("{:016x}", hash.finish()))
}

fn source_at(path: &std::path::Path) -> Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        Err(e) => Err(e.into()),
    }
}

fn value_at<'a>(doc: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(doc, |value, key| value.get(key))
}

pub fn config_document(args: &ConfigArgs) -> Result<ConfigDocument> {
    let _edit = crate::config::EDIT_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    config_document_unlocked(args)
}

fn config_document_unlocked(args: &ConfigArgs) -> Result<ConfigDocument> {
    let (loaded, warnings) = load_config_lenient(args)?;
    let path = loaded
        .config_path
        .clone()
        .unwrap_or_else(|| loaded.base_dir.join("config.yaml"));
    let source = source_at(&path)?;
    let raw: Value = yaml_serde::from_str(&source)?;
    let defaults = serde_json::to_value(&loaded.config)?;
    let mut fields = BTreeMap::new();
    for spec in SETTINGS {
        // Never expand secrets out of .env into the UI or write them back as incidental edits.
        let mut default = if spec.kind == FieldKind::Secret {
            Value::Null
        } else {
            value_at(&defaults, spec.path)
                .cloned()
                .unwrap_or(Value::Null)
        };
        if default.is_null()
            && (spec.path.starts_with("command.") || spec.path.starts_with("translation."))
        {
            default = Value::String(String::new());
        }
        fields.insert(
            spec.path.into(),
            value_at(&raw, spec.path).cloned().unwrap_or(default),
        );
    }
    Ok(ConfigDocument {
        path: path.to_string_lossy().into_owned(),
        revision: revision(&source, &loaded.env_files)?,
        fields,
        dictionary: raw
            .get("dictionary")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| serde_json::json!([])),
        pairs: raw
            .pointer("/translation/pairs")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| serde_json::json!([])),
        prices: raw
            .pointer("/pricing/overrides")
            .filter(|v| v.is_array())
            .cloned()
            .unwrap_or_else(|| serde_json::json!([])),
        warnings,
    })
}

pub fn save_config(
    args: &ConfigArgs,
    expected_revision: &str,
    changes: &[Change],
) -> Result<ConfigDocument> {
    let _edit = crate::config::EDIT_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let current = config_document_unlocked(args)?;
    if current.revision != expected_revision {
        bail!(
            "Settings changed in the config file or through sync. Reload settings before saving; your edits have not been written."
        );
    }
    let path = PathBuf::from(&current.path);
    let original = source_at(&path)?;
    let mut yaml = YamlText::new(if original.is_empty() {
        crate::config::EXAMPLE_CONFIG.to_string()
    } else {
        original
    });
    let mut seen = HashSet::new();
    for change in changes {
        if !SETTINGS.iter().any(|s| s.path == change.path)
            && !["dictionary", "translation.pairs", "pricing.overrides"]
                .contains(&change.path.as_str())
        {
            bail!("Unsupported setting: {}", change.path);
        }
        if !seen.insert(&change.path) {
            bail!("Duplicate setting: {}", change.path);
        }
        let keys: Vec<_> = change.path.split('.').collect();
        match &change.value {
            Some(value) => yaml.set(&keys, &yaml_serde::to_value(value)?)?,
            None => yaml.remove(&keys)?,
        }
    }
    // Missing keys are allowed so first-time setup can be completed in stages. Schema/range errors aren't.
    validate_config_text(args, yaml.as_str())?;
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("Config has no parent directory"))?;
    std::fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    // On Unix, keep the temporary file's private 0600 mode: the config contains credentials.
    #[cfg(not(unix))]
    if path.exists() {
        file.as_file()
            .set_permissions(std::fs::metadata(&path)?.permissions())?;
    }
    file.write_all(yaml.as_str().as_bytes())?;
    file.as_file().sync_all()?;
    if config_document_unlocked(args)?.revision != expected_revision {
        bail!(
            "Settings changed while saving. Reload before trying again; your edits have not been written."
        );
    }
    file.persist(&path).map_err(|e| e.error)?;
    config_document_unlocked(args)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Totals {
    pub recordings: usize,
    pub dictations: usize,
    pub commands: usize,
    pub words: usize,
    pub audio_minutes: f64,
    pub stt_usd: f64,
    pub llm_usd: f64,
    pub total_usd: f64,
    pub failures: usize,
    pub fallbacks: usize,
    pub unknown_prices: usize,
    pub median_ms: u64,
    pub p95_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatRow {
    pub label: String,
    pub words: usize,
    pub count: usize,
    pub usd: f64,
}

impl StatRow {
    fn empty(label: String) -> Self {
        Self {
            label,
            words: 0,
            count: 0,
            usd: 0.0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Activity {
    pub scope: ActivityScope,
    pub source: String,
    pub totals: Totals,
    pub daily: Vec<StatRow>,
    pub months: Vec<StatRow>,
    pub models: Vec<StatRow>,
    pub entries: Vec<HistoryEntry>,
    pub matches: usize,
    /// There may be more matches than `matches`: the search stopped before the oldest recordings.
    #[serde(default)]
    pub more: bool,
}

/// How many matching recordings are shown.
const SHOWN: usize = 200;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ActivityScope {
    #[default]
    CurrentDevice,
    AllDevices,
}

impl std::fmt::Display for ActivityScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::CurrentDevice => "Current device",
            Self::AllDevices => "All devices",
        })
    }
}

/// `date` minus `days` days, clamped to the earliest representable date.
fn days_before(date: Date, days: i64) -> Date {
    date.checked_sub(days.clamp(0, 7_000_000).days())
        .unwrap_or(Date::MIN)
}

/// What the user asked to see.
struct ActivityFilter {
    query: String,
    errors_only: bool,
    /// First day included, in local time.
    since: Option<Date>,
    scope: ActivityScope,
    device_id: Option<String>,
}

impl ActivityFilter {
    fn new(
        query: &str,
        errors_only: bool,
        days: Option<u32>,
        scope: ActivityScope,
        device_id: Option<&str>,
    ) -> Self {
        let today = crate::history::now_local().date();
        Self {
            query: query.to_lowercase(),
            errors_only,
            since: days.map(|d| days_before(today, i64::from(d.saturating_sub(1)))),
            scope,
            device_id: device_id.map(String::from),
        }
    }

    /// Whether the entry counts at all: device and period.
    fn includes(&self, entry: &HistoryEntry, date: Option<Date>) -> bool {
        let other_device = self.scope == ActivityScope::CurrentDevice
            && entry
                .device
                .as_deref()
                .is_some_and(|id| Some(id) != self.device_id.as_deref());
        !other_device
            && self
                .since
                .is_none_or(|since| date.is_some_and(|d| d >= since))
    }

    /// Whether the entry is listed: search and "errors only".
    fn matches(&self, entry: &HistoryEntry) -> bool {
        let attention =
            entry.error.is_some() || entry.polish.as_ref().is_some_and(|p| p.error.is_some());
        (!self.errors_only || attention)
            && (self.query.is_empty()
                || [
                    &entry.text,
                    &entry.raw,
                    &entry.transcription.model,
                    entry.error.as_deref().unwrap_or(""),
                ]
                .iter()
                .any(|s| s.to_lowercase().contains(&self.query)))
    }
}

/// Adds up entries one by one, keeping only the ones to show.
struct Summary {
    filter: ActivityFilter,
    tz: jiff::tz::TimeZone,
    today: Date,
    totals: Totals,
    daily: BTreeMap<String, StatRow>,
    months: BTreeMap<String, StatRow>,
    models: BTreeMap<String, StatRow>,
    /// Processing time (ms) → recordings.
    latency: BTreeMap<u64, usize>,
    matches: usize,
    more: bool,
    latest: Vec<(Option<jiff::Timestamp>, HistoryEntry)>,
}

fn add_row(rows: &mut BTreeMap<String, StatRow>, row: StatRow) {
    let sum = rows
        .entry(row.label.clone())
        .or_insert_with(|| StatRow::empty(row.label));
    sum.words += row.words;
    sum.count += row.count;
    sum.usd += row.usd;
}

impl Summary {
    fn new(filter: ActivityFilter) -> Self {
        Self {
            filter,
            tz: jiff::tz::TimeZone::system(),
            today: crate::history::now_local().date(),
            totals: Totals::default(),
            daily: BTreeMap::new(),
            months: BTreeMap::new(),
            models: BTreeMap::new(),
            latency: BTreeMap::new(),
            matches: 0,
            more: false,
            latest: Vec::new(),
        }
    }

    fn add(&mut self, entry: HistoryEntry) {
        let time = crate::history::parse_timestamp(&entry.ts);
        let date = time.map(|t| self.tz.to_datetime(t).date());
        if !self.filter.includes(&entry, date) {
            return;
        }
        let totals = &mut self.totals;
        let (stt_usd, llm_usd) = (entry.cost_usd.transcription, entry.cost_usd.polish);
        let usd = entry
            .cost_usd
            .total
            .unwrap_or(stt_usd.unwrap_or(0.0) + llm_usd.unwrap_or(0.0));
        totals.recordings += 1;
        totals.failures += usize::from(entry.error.is_some());
        totals.fallbacks += usize::from(
            entry.error.is_none() && entry.polish.as_ref().is_some_and(|p| p.error.is_some()),
        );
        totals.audio_minutes += entry.duration_sec / 60.0;
        totals.stt_usd += stt_usd.unwrap_or(0.0);
        totals.llm_usd += llm_usd.unwrap_or(0.0);
        totals.total_usd += usd;
        if entry.error.is_none() && entry.words > 0 {
            totals.words += entry.words;
            if entry.mode.as_deref() == Some("command") {
                totals.commands += 1;
            } else {
                totals.dictations += 1;
            }
            totals.unknown_prices += usize::from(
                stt_usd.is_none()
                    || (entry.polish.as_ref().is_some_and(|p| p.error.is_none())
                        && llm_usd.is_none()),
            );
            let ms = entry.transcription.ms + entry.polish.as_ref().map(|p| p.ms).unwrap_or(0);
            *self.latency.entry(ms).or_default() += 1;
        }
        let row = |label: String, words: usize, usd: f64| StatRow {
            label,
            words,
            count: 1,
            usd,
        };
        if let Some(date) = date {
            if date >= days_before(self.today, 29) {
                add_row(&mut self.daily, row(date.to_string(), entry.words, usd));
            }
            let month = date.strftime("%Y-%m").to_string();
            add_row(&mut self.months, row(month, entry.words, usd));
        }
        let stt_model = entry.transcription.model.clone();
        add_row(
            &mut self.models,
            row(stt_model, entry.words, stt_usd.unwrap_or(0.0)),
        );
        if let Some(polish) = &entry.polish {
            add_row(
                &mut self.models,
                row(polish.model.clone(), 0, llm_usd.unwrap_or(0.0)),
            );
        }
        self.add_match(entry);
    }

    /// List the entry if it matches, without counting it in the totals.
    fn add_match(&mut self, entry: HistoryEntry) {
        if self.filter.matches(&entry) {
            self.matches += 1;
            let time = crate::history::parse_timestamp(&entry.ts);
            self.latest.push((time, entry));
            if self.latest.len() >= 2 * SHOWN {
                self.keep_latest();
            }
        }
    }

    /// Synced and imported entries need not arrive in chronological order.
    fn keep_latest(&mut self) {
        self.latest
            .sort_by_key(|(time, _)| std::cmp::Reverse(*time));
        self.latest.truncate(SHOWN);
    }

    /// Add the totals of the entries the server has.
    fn add_report(&mut self, report: wisprcheap_sync::protocol::ReportResponse) {
        let n = |v: u64| usize::try_from(v).unwrap_or(usize::MAX);
        let (sum, r) = (&mut self.totals, report.totals);
        sum.recordings += n(r.recordings);
        sum.dictations += n(r.dictations);
        sum.commands += n(r.commands);
        sum.words += n(r.words);
        sum.audio_minutes += r.audio_minutes;
        sum.stt_usd += r.stt_usd;
        sum.llm_usd += r.llm_usd;
        sum.total_usd += r.total_usd;
        sum.failures += n(r.failed);
        sum.fallbacks += n(r.fallbacks);
        sum.unknown_prices += n(r.unknown_price);
        for (rows, added) in [
            (&mut self.daily, report.daily),
            (&mut self.months, report.months),
            (&mut self.models, report.models),
        ] {
            for r in added {
                let row = StatRow {
                    label: r.label,
                    words: n(r.words),
                    count: n(r.count),
                    usd: r.usd,
                };
                add_row(rows, row);
            }
        }
        for (ms, count) in report.latency {
            *self.latency.entry(ms).or_default() += n(count);
        }
    }

    fn finish(mut self, source: String) -> Activity {
        let count: usize = self.latency.values().sum();
        // The time of the `rank`th fastest recording.
        let nth = |rank: usize| {
            let mut seen = 0;
            self.latency
                .iter()
                .find(|(_, n)| {
                    seen += **n;
                    seen >= rank
                })
                .map_or(0, |(&ms, _)| ms)
        };
        self.totals.median_ms = nth(count.div_ceil(2));
        self.totals.p95_ms = nth((count * 95).div_ceil(100));
        for offset in 0..30 {
            let date = days_before(self.today, offset);
            if self.filter.since.is_none_or(|since| date >= since) {
                add_row(&mut self.daily, StatRow::empty(date.to_string()));
            }
        }
        self.keep_latest();
        Activity {
            scope: self.filter.scope,
            source,
            totals: self.totals,
            daily: self.daily.into_values().collect(),
            months: self.months.into_values().rev().collect(),
            models: self.models.into_values().collect(),
            entries: self.latest.into_iter().map(|(_, entry)| entry).collect(),
            matches: self.matches,
            more: self.more,
        }
    }
}

pub fn disk_request(args: &ConfigArgs, request: Request) -> Reply {
    let result = (|| -> Result<Reply> {
        Ok(match request {
            Request::Config => Reply::Config(config_document(args)?),
            Request::Save { revision, changes } => {
                Reply::Config(save_config(args, &revision, &changes)?)
            }
            Request::Devices => Reply::Devices(crate::recorder::list_input_devices()),
            Request::Log => Reply::Log(crate::logging::last_session_lines(
                &crate::logging::log_file_path(&crate::config::resolve_base_dir(args)),
                500,
            )),
            _ => bail!("Start dictation to use this action"),
        })
    })();
    result.unwrap_or_else(|e| Reply::Error(e.to_string()))
}

/// Fetch account history only when requested. Never changes the sync cursor, config, or history file.
pub async fn handle_request(args: ConfigArgs, request: Request) -> Reply {
    handle_request_at(args, request, crate::sync::state::default_state_dir()).await
}

pub async fn handle_request_at(args: ConfigArgs, request: Request, state_dir: PathBuf) -> Reply {
    let Request::Activity {
        query,
        errors_only,
        days,
        scope,
    } = request
    else {
        return tokio::task::spawn_blocking(move || disk_request(&args, request))
            .await
            .unwrap_or_else(|e| Reply::Error(e.to_string()));
    };
    let result = async {
        let (loaded, state) = tokio::task::spawn_blocking(move || {
            let (loaded, _) = load_config_lenient(&args)?;
            Ok::<_, anyhow::Error>((loaded, SyncState::load(&state_dir)))
        })
        .await??;
        let file = crate::paths::resolve(&loaded.base_dir, &loaded.config.history.path);
        let device_id = Some(state.device_id.as_str()).filter(|id| !id.is_empty());
        let filter = ActivityFilter::new(&query, errors_only, days, scope, device_id);
        if scope == ActivityScope::AllDevices && loaded.config.sync.enabled() {
            // Fit within the local IPC deadline, and keep network work off the dictation actor.
            return tokio::time::timeout(
                std::time::Duration::from_secs(12),
                account_activity(&loaded.config.sync, file, state, filter),
            )
            .await
            .map_err(|_| {
                anyhow!("Loading all-device history timed out. Check sync and refresh to retry.")
            })?;
        }
        let source = if scope == ActivityScope::AllDevices {
            "Sync is not connected; showing only history available on this computer."
        } else {
            "Recordings from this computer, including history recorded before pairing."
        };
        tokio::task::spawn_blocking(move || {
            let mut summary = Summary::new(filter);
            for_each_entry(&file, 0, |entry| summary.add(entry));
            Ok(summary.finish(source.into()))
        })
        .await?
    }
    .await;
    match result {
        Ok(data) => Reply::Activity(data),
        Err(e) => Reply::Error(e.to_string()),
    }
}

fn history_id(entry: &HistoryEntry, device_id: &str) -> String {
    entry
        .id
        .as_deref()
        .filter(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| {
            crate::sync::engine::legacy_entry_id(
                entry.device.as_deref().unwrap_or(device_id),
                &entry.ts,
            )
        })
}

/// The account's sync server and encryption key.
struct Account {
    client: crate::sync::client::Client,
    me: MeResponse,
    key: DataKey,
}

impl Account {
    async fn open(sync: &crate::config::SyncConfig) -> Result<Self> {
        let key = DataKey::import(&sync.key).map_err(|_| {
            anyhow!("Unlock sync with `wisprcheap sync unlock` before loading all-device history.")
        })?;
        let server = crate::sync::client::normalize_server(&sync.server).map_err(|e| anyhow!(e))?;
        let client = crate::sync::client::Client::new(&server, &sync.token);
        let me = client.me().await?;
        if me
            .keyring
            .as_ref()
            .is_some_and(|ring| ring.key_id != key.key_id())
        {
            bail!("The sync encryption key changed. Run `wisprcheap sync unlock`, then refresh.");
        }
        Ok(Self { client, me, key })
    }

    fn decrypt(&self, change: wisprcheap_sync::protocol::Change) -> Result<HistoryEntry> {
        let payload = change
            .payload
            .as_deref()
            .ok_or_else(|| anyhow!("Synced history is missing its encrypted content."))?;
        let value = self
            .key
            .decrypt_record(&self.me.user.id, KIND_HISTORY, &change.id, payload)
            .map_err(|_| {
                anyhow!(
                    "Could not decrypt synced history. Check the sync key with `wisprcheap sync unlock`."
                )
            })?;
        let mut entry: HistoryEntry = serde_json::from_value(value)?;
        entry.id = Some(change.id);
        if change.device.is_some() {
            entry.device = change.device;
        }
        Ok(entry)
    }
}

/// How long a text search goes through older and older recordings. They are encrypted, so it's done here.
const SEARCH_TIME: std::time::Duration = std::time::Duration::from_secs(7);

/// Every device's activity: the server adds up what it has, and sends only the latest recordings.
async fn account_activity(
    sync: &crate::config::SyncConfig,
    file: PathBuf,
    state: SyncState,
    filter: ActivityFilter,
) -> Result<Activity> {
    const SOURCE: &str = "All synced devices, including local recordings waiting to sync.";
    let account = Account::open(sync).await?;
    if !account.me.capabilities.reports {
        // An older server: download the whole history and add it up here.
        let local = tokio::task::spawn_blocking(move || read_history(&file)).await?;
        let entries = account_history(&account, local).await?;
        let mut summary = Summary::new(filter);
        entries.into_iter().for_each(|entry| summary.add(entry));
        return Ok(summary.finish(format!(
            "{SOURCE} Update the sync server to load them faster."
        )));
    }

    let started = std::time::Instant::now();
    let now = crate::history::now_local();
    let mut params = vec![("offset", (now.offset().seconds() / 60).to_string())];
    if let Some(zone) = now.time_zone().iana_name() {
        params.push(("zone", zone.to_string()));
    }
    if let Some(since) = filter.since {
        params.push(("from", since.to_string()));
    }
    let (report, waiting) = tokio::try_join!(
        async { Ok::<_, anyhow::Error>(account.client.report(&params).await?) },
        not_uploaded(&account, file, state, filter.since),
    )?;
    let mut summary = Summary::new(filter);
    let listed = if summary.filter.errors_only {
        report.totals.failed + report.totals.fallbacks
    } else {
        report.totals.recordings
    };
    summary.add_report(report);
    let mut seen: HashSet<String> = HashSet::new();
    for (id, entry) in waiting {
        seen.insert(id);
        summary.add(entry);
    }

    let searching = !summary.filter.query.is_empty();
    params.push(("limit", if searching { 1000 } else { SHOWN }.to_string()));
    if summary.filter.errors_only {
        params.push(("attention", "true".into()));
    }
    let waiting_matches = summary.matches;
    let mut source = SOURCE.to_string();
    let mut page_params = params.clone();
    loop {
        let page = account.client.history(&page_params).await?;
        for change in page.entries {
            if seen.insert(change.id.clone()) {
                summary.add_match(account.decrypt(change)?);
            }
        }
        let Some(next) = page.next else { break };
        if summary.matches - waiting_matches >= SHOWN {
            summary.more = true;
        } else if started.elapsed() > SEARCH_TIME {
            summary.more = true;
            let back_to = jiff::Timestamp::from_millisecond(next.before)
                .map(|t| crate::history::to_local(t).date().to_string())
                .unwrap_or_default();
            source.push_str(&format!(
                " Only searched back to {back_to}: choose a shorter period, or search this device only."
            ));
        }
        if summary.more {
            break;
        }
        page_params = params.clone();
        page_params.push(("before", next.before.to_string()));
        page_params.push(("beforeId", next.before_id));
    }
    if summary.more && !searching {
        // The server knows how many there are.
        summary.matches = waiting_matches + usize::try_from(listed).unwrap_or(usize::MAX);
        summary.more = false;
    }
    Ok(summary.finish(source))
}

/// Local entries of the period that the server doesn't have, with their ids. Entries deleted from the
/// account don't count.
async fn not_uploaded(
    account: &Account,
    file: PathBuf,
    state: SyncState,
    since: Option<Date>,
) -> Result<Vec<(String, HistoryEntry)>> {
    let device_id = account.me.device.id.clone();
    // Everything before this position was uploaded, unless the device was paired with another account.
    let same_account = state.user_id == account.me.user.id
        && state.device_id == device_id
        && state.key_id == account.key.key_id()
        && state.history_file == file.to_string_lossy();
    let mut entries = tokio::task::spawn_blocking(move || {
        let size = std::fs::metadata(&file).map_or(0, |m| m.len());
        let start = if same_account && state.history_offset <= size {
            state.history_offset
        } else {
            0
        };
        let tz = jiff::tz::TimeZone::system();
        let mut entries = BTreeMap::new();
        for_each_entry(&file, start, |entry| {
            let date = crate::history::parse_timestamp(&entry.ts).map(|t| tz.to_datetime(t).date());
            if since.is_none_or(|since| date.is_some_and(|d| d >= since)) {
                entries.insert(history_id(&entry, &device_id), entry);
            }
        });
        entries
    })
    .await?;
    if !entries.is_empty() {
        let ids: Vec<String> = entries.keys().cloned().collect();
        for id in account.client.known(&ids).await? {
            entries.remove(&id);
        }
    }
    Ok(entries.into_iter().collect())
}

async fn account_history(account: &Account, local: Vec<HistoryEntry>) -> Result<Vec<HistoryEntry>> {
    let mut entries = BTreeMap::new();
    let mut deleted = HashSet::new();
    let mut cursor = 0;
    loop {
        let page = account.client.pull(cursor, 500, false).await?;
        for change in page.changes.into_iter().filter(|c| c.kind == KIND_HISTORY) {
            if change.deleted {
                entries.remove(&change.id);
                deleted.insert(change.id);
                continue;
            }
            let id = change.id.clone();
            deleted.remove(&id);
            entries.insert(id, account.decrypt(change)?);
        }
        if !page.has_more {
            break;
        }
        if page.next_since <= cursor {
            bail!("The sync server did not advance its history cursor.");
        }
        cursor = page.next_since;
    }
    // UUIDs and the sync engine's legacy IDs prevent double-counting uploads and downloaded copies.
    let device_id = &account.me.device.id;
    for entry in local {
        let id = history_id(&entry, device_id);
        if deleted.contains(&id) {
            continue;
        }
        if entry.device.as_ref().is_none_or(|id| id == device_id) {
            entries.insert(id, entry);
        } else {
            entries.entry(id).or_insert(entry);
        }
    }
    Ok(entries.into_values().collect())
}

/// An absent instance permits offline setup; a failed request to an existing instance never writes offline.
pub async fn request(args: ConfigArgs, request: Request) -> Reply {
    let command = format!("{PREFIX}{}", serde_json::to_string(&request).unwrap());
    match crate::instance::send_command(&command, std::time::Duration::from_secs(15)).await {
        Some(reply) => serde_json::from_str(&reply).unwrap_or_else(|_| Reply::Error("The running app could not answer. Check that the app and companion are the same version, then retry.".into())),
        None if matches!(request, Request::Status) => Reply::Status(RuntimeStatus::default()),
        None => handle_request(args, request).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn activity(
        entries: &[HistoryEntry],
        query: &str,
        errors_only: bool,
        days: Option<u32>,
        scope: ActivityScope,
        device_id: Option<&str>,
    ) -> Activity {
        let filter = ActivityFilter::new(query, errors_only, days, scope, device_id);
        let mut summary = Summary::new(filter);
        entries.iter().cloned().for_each(|entry| summary.add(entry));
        summary.finish(String::new())
    }

    #[test]
    fn long_histories_list_the_latest_entries_only() {
        let now = jiff::Timestamp::now();
        let entries: Vec<_> = (0..1000)
            // out of order
            .map(|i| (i * 7) % 1000)
            .map(|age| HistoryEntry {
                ts: crate::history::iso_timestamp(now - jiff::SignedDuration::from_secs(age)),
                words: 1,
                transcription: crate::history::TranscriptionInfo {
                    ms: age as u64 + 1,
                    ..Default::default()
                },
                ..Default::default()
            })
            .collect();
        let data = activity(&entries, "", false, None, ActivityScope::AllDevices, None);
        assert_eq!((data.matches, data.entries.len()), (1000, SHOWN));
        assert_eq!((data.totals.median_ms, data.totals.p95_ms), (500, 950));
        let ages: Vec<u64> = data.entries.iter().map(|e| e.transcription.ms).collect();
        assert_eq!(ages, (1..=SHOWN as u64).collect::<Vec<_>>());
    }

    #[test]
    fn choices_are_values_the_config_accepts() {
        use crate::config::{OverlayStyle, Provider};
        for choice in OVERLAY_STYLES {
            yaml_serde::from_str::<OverlayStyle>(choice.value).unwrap();
        }
        for choice in PROVIDERS {
            yaml_serde::from_str::<Provider>(choice.value).unwrap();
        }
        // the config's spellings pick the same entry
        assert_eq!(
            Choice::find(OVERLAY_STYLES, "edge-glow").map(|c| c.value),
            Some("edgeGlow")
        );
        assert_eq!(Choice::find(OVERLAY_STYLES, "${STYLE}"), None);
        // every choice setting lists its default
        let defaults = serde_json::to_value(crate::config::Config::default()).unwrap();
        for spec in SETTINGS {
            if let FieldKind::Choice(choices) = spec.kind {
                let default = value_at(&defaults, spec.path)
                    .and_then(Value::as_str)
                    .unwrap();
                assert!(Choice::find(choices, default).is_some(), "{}", spec.path);
            }
        }
    }

    fn fixture() -> (tempfile::TempDir, ConfigArgs) {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.yaml");
        std::fs::write(&file, "# preserve this comment\npolish:\n  enabled: false\n  model: ${MY_MODEL}\nunknown: keep-me\n").unwrap();
        std::fs::write(dir.path().join(".env"), "MY_MODEL=custom-model\n").unwrap();
        (
            dir,
            ConfigArgs {
                config: Some(file.to_string_lossy().into_owned()),
                isolated: true,
            },
        )
    }

    #[test]
    fn edits_preserve_comments_references_and_unknown_settings() {
        let (_dir, args) = fixture();
        let before = config_document(&args).unwrap();
        assert_eq!(before.fields["polish.model"], "${MY_MODEL}");
        let saved = save_config(
            &args,
            &before.revision,
            &[Change {
                path: "sounds.volume".into(),
                value: Some(serde_json::json!(0.5)),
            }],
        )
        .unwrap();
        let text = std::fs::read_to_string(saved.path).unwrap();
        assert!(text.contains("# preserve this comment"));
        assert!(text.contains("model: ${MY_MODEL}"));
        assert!(text.contains("unknown: keep-me"));
    }

    #[test]
    fn stale_and_invalid_changes_do_not_write() {
        let (dir, args) = fixture();
        let before = config_document(&args).unwrap();
        let original = std::fs::read_to_string(&before.path).unwrap();
        let invalid = Change {
            path: "sounds.volume".into(),
            value: Some(serde_json::json!(2)),
        };
        assert!(save_config(&args, &before.revision, &[invalid]).is_err());
        assert_eq!(std::fs::read_to_string(&before.path).unwrap(), original);
        std::fs::write(dir.path().join(".env"), "MY_MODEL=changed\n").unwrap();
        assert!(save_config(&args, &before.revision, &[]).is_err());
    }

    #[test]
    fn activity_includes_failures_unknown_prices_and_stage_latency() {
        let mut success = HistoryEntry {
            ts: crate::history::now_local()
                .strftime("%Y-%m-%dT%H:%M:%S%.f%:z")
                .to_string(),
            words: 20,
            duration_sec: 6.0,
            ..Default::default()
        };
        success.transcription.ms = 500;
        let failure = HistoryEntry {
            ts: success.ts.clone(),
            error: Some("network".into()),
            duration_sec: 3.0,
            ..Default::default()
        };
        let stats = activity(
            &[success, failure],
            "",
            false,
            Some(7),
            ActivityScope::CurrentDevice,
            None,
        );
        assert_eq!(stats.totals.failures, 1);
        assert_eq!(stats.totals.dictations, 1);
        assert_eq!(stats.totals.unknown_prices, 1);
        assert_eq!(stats.totals.median_ms, 500);
        assert!((stats.totals.audio_minutes - 0.15).abs() < 1e-10);
    }

    #[test]
    fn device_scope_filters_every_summary_and_history_before_search() {
        let mut local = HistoryEntry {
            ts: crate::history::now_local()
                .strftime("%Y-%m-%dT%H:%M:%S%.f%:z")
                .to_string(),
            words: 10,
            duration_sec: 60.0,
            ..Default::default()
        };
        local.transcription.model = "local-model".into();
        local.transcription.ms = 100;
        local.cost_usd.transcription = Some(0.01);
        local.cost_usd.total = Some(0.01);
        let mut paired = local.clone();
        paired.device = Some("this-device".into());
        let mut remote = local.clone();
        remote.device = Some("other-device".into());
        remote.transcription.model = "remote-model".into();
        remote.error = Some("remote failure".into());
        let entries = [local, paired, remote];
        let current = activity(
            &entries,
            "",
            false,
            Some(7),
            ActivityScope::CurrentDevice,
            Some("this-device"),
        );
        assert_eq!(
            (
                current.totals.recordings,
                current.totals.words,
                current.matches
            ),
            (2, 20, 2)
        );
        assert_eq!(current.totals.failures, 0);
        assert_eq!(current.totals.audio_minutes, 2.0);
        assert!((current.totals.total_usd - 0.02).abs() < 1e-10);
        assert_eq!(current.daily.iter().map(|r| r.count).sum::<usize>(), 2);
        assert_eq!(current.months[0].count, 2);
        assert_eq!(current.models.len(), 1);
        assert_eq!(current.models[0].label, "local-model");
        let errors = activity(
            &entries,
            "remote",
            true,
            None,
            ActivityScope::CurrentDevice,
            Some("this-device"),
        );
        assert_eq!(errors.totals.recordings, 2);
        assert_eq!(errors.matches, 0);
        let all = activity(
            &entries,
            "remote",
            true,
            None,
            ActivityScope::AllDevices,
            Some("this-device"),
        );
        assert_eq!(all.totals.recordings, 3);
        assert_eq!(all.totals.failures, 1);
        assert_eq!(all.matches, 1);
        assert_eq!(all.entries[0].device.as_deref(), Some("other-device"));
        // Without pairing, only untagged history belongs to this device.
        assert_eq!(
            activity(
                &entries,
                "",
                false,
                None,
                ActivityScope::CurrentDevice,
                None
            )
            .totals
            .recordings,
            1
        );
    }
}
