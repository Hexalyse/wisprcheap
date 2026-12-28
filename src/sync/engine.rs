//! One sync run (SPEC.md section 8): local edits → outbox, pull, merge and write back, push,
//! history upload/download, statistics.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::Value;
use wisprcheap_sync::crypto::DataKey;
use wisprcheap_sync::hlc::{Clock, Hlc};
use wisprcheap_sync::profile::{KIND_DICT, KIND_HISTORY, KIND_PAIR, KIND_PRICE, KIND_SECRET};
use wisprcheap_sync::protocol::{
    Change, MonthStats, PushStatus, SyncReportRequest, push_batch_len,
};
use wisprcheap_sync::stats::HistoryStats;

use crate::config::{ConfigArgs, LoadedConfig, SyncHistoryMode, load_config_lenient};
use crate::sync::client::{ApiError, Client, normalize_server};
use crate::sync::local::{self, Incoming};
use crate::sync::state::{Snap, StateLock, SyncState, record_key, split_key};

const PAGE: usize = 500;
const MAX_PAYLOAD: usize = 64 * 1024;
const MAX_CLOCK_SKEW_MS: u64 = 10 * 60 * 1000;

/// Where a sync run reads its config and keeps its state.
#[derive(Debug, Clone)]
pub struct SyncContext {
    pub config_args: ConfigArgs,
    pub state_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub enum SyncError {
    /// No `sync.server` / `sync.token`.
    Disabled,
    /// The token was revoked.
    Unauthorized,
    /// The data key is missing or outdated: `wisprcheap sync unlock`.
    NeedsKey(String),
    /// Server unreachable (retried with backoff).
    Network(String),
    /// Error answer from the server (retried with backoff).
    Server(String),
    /// Config or file problem on this device.
    Local(String),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncError::Disabled => write!(f, "sync is not set up (see `wisprcheap sync pair`)"),
            SyncError::Unauthorized => {
                write!(
                    f,
                    "this device was disconnected from the server; pair it again with `wisprcheap sync pair`"
                )
            }
            SyncError::NeedsKey(m)
            | SyncError::Network(m)
            | SyncError::Server(m)
            | SyncError::Local(m) => {
                write!(f, "{m}")
            }
        }
    }
}

impl std::error::Error for SyncError {}

impl From<ApiError> for SyncError {
    fn from(e: ApiError) -> Self {
        match e {
            ApiError::Unauthorized => SyncError::Unauthorized,
            ApiError::Network(_) => SyncError::Network(e.to_string()),
            ApiError::Status { .. } => SyncError::Server(e.to_string()),
        }
    }
}

fn local_err(e: impl fmt::Display) -> SyncError {
    SyncError::Local(e.to_string())
}

/// What a sync run did.
#[derive(Debug, Clone, Default)]
pub struct SyncOutcome {
    pub first: bool,
    /// Records received (history excluded).
    pub pulled: usize,
    /// Local changes made from remote records, per kind.
    pub applied: BTreeMap<String, usize>,
    /// Records stored by the server, per kind (history excluded).
    pub pushed: BTreeMap<String, usize>,
    pub uploaded: usize,
    pub downloaded: usize,
    /// Fetched or queued changes still waiting for a local write or upload.
    pub pending: usize,
    /// This month, every device.
    pub month: Option<MonthStats>,
    pub devices: usize,
    pub device_id: String,
    pub warnings: Vec<String>,
}

impl SyncOutcome {
    /// `pushed 3, pulled 12` style summary for the log.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        let applied: usize = self.applied.values().sum();
        let pushed: usize = self.pushed.values().sum();
        if pushed > 0 {
            parts.push(format!("sent {pushed} change(s)"));
        }
        if applied > 0 {
            parts.push(format!("applied {applied} change(s) from other devices"));
        }
        if self.uploaded > 0 {
            parts.push(format!("uploaded {} history entr(ies)", self.uploaded));
        }
        if self.downloaded > 0 {
            parts.push(format!(
                "added {} history entr(ies) from other devices",
                self.downloaded
            ));
        }
        if self.pending > 0 {
            parts.push(format!("{} change(s) waiting to sync", self.pending));
        }
        if parts.is_empty() {
            "up to date".into()
        } else {
            parts.join(", ")
        }
    }
}

fn kind_label(kind: &str, n: usize) -> String {
    let (one, many) = match kind {
        "setting" => ("setting", "settings"),
        "secret" => ("API key", "API keys"),
        "dict" => ("dictionary term", "dictionary terms"),
        "pair" => ("translation pair", "translation pairs"),
        "price" => ("price", "prices"),
        _ => ("record", "records"),
    };
    format!("{n} {}", if n == 1 { one } else { many })
}

/// "12 settings updated from the server, 3 dictionary terms uploaded" (first sync summary).
pub fn describe_counts(counts: &BTreeMap<String, usize>) -> String {
    counts
        .iter()
        .filter(|(_, n)| **n > 0)
        .map(|(k, n)| kind_label(k, *n))
        .collect::<Vec<_>>()
        .join(", ")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn hlc_ge(a: &str, b: &str) -> bool {
    match (Hlc::parse(a), Hlc::parse(b)) {
        (Some(a), Some(b)) => a >= b,
        _ => a >= b,
    }
}

/// Keyed hash of a value, for the snapshot (no plain secrets on disk).
fn value_hash(dk: &DataKey, v: &Value) -> String {
    dk.blind_id("hash", &v.to_string())
}

/// Id of a history entry written before sync (SPEC.md section 6).
pub fn legacy_entry_id(device: &str, ts: &str) -> String {
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        format!("wisprcheap:{device}:{ts}").as_bytes(),
    )
    .to_string()
}

fn is_set_kind(kind: &str) -> bool {
    matches!(kind, KIND_DICT | KIND_PAIR | KIND_PRICE)
}

fn parse_server_ms(server_time: &str) -> Option<u64> {
    crate::history::parse_timestamp(server_time)
        .and_then(|t| u64::try_from(t.as_millisecond()).ok())
}

fn max_valid_hlc(st: &SyncState, max_ms: u64) -> Option<Hlc> {
    st.snapshot
        .values()
        .filter_map(|s| Hlc::parse(&s.hlc))
        .filter(|h| h.ms <= max_ms)
        .max()
}

/// Compares the local profile with the snapshot: every difference is a local edit, queued with a
/// fresh HLC. Returns the number of changes queued.
fn diff_local(
    loaded: &LoadedConfig,
    dk: &DataKey,
    st: &mut SyncState,
    clock: &mut Clock,
    wall_ms: &(dyn Fn() -> u64 + Send + Sync),
    skip: &HashSet<String>,
) -> usize {
    let local = local::profile(loaded, dk);
    let mut records: Vec<(&String, &local::LocalRecord)> = local.iter().collect();
    records.sort_by_key(|(_, r)| r.order);
    let mut queued = 0;
    for (key, rec) in records {
        if skip.contains(key) {
            continue;
        }
        let hash = value_hash(dk, &rec.value);
        if st
            .snapshot
            .get(key)
            .is_some_and(|s| !s.deleted && s.hash == hash)
        {
            continue;
        }
        let hlc = clock.now(wall_ms()).to_string();
        let payload = dk.encrypt_record(&st.user_id, rec.kind, &rec.id, &rec.value);
        st.queue(Change {
            seq: None,
            kind: rec.kind.to_string(),
            id: rec.id.clone(),
            hlc: hlc.clone(),
            deleted: false,
            payload: Some(payload),
            device: None,
            stats: None,
        });
        st.snapshot.insert(
            key.clone(),
            Snap {
                hlc,
                hash,
                deleted: false,
            },
        );
        queued += 1;
    }
    let gone: Vec<String> = st
        .snapshot
        .iter()
        .filter(|(k, s)| {
            !s.deleted
                && !local.contains_key(*k)
                && !skip.contains(*k)
                && split_key(k).is_some_and(|(kind, _)| is_set_kind(kind))
        })
        .map(|(k, _)| k.clone())
        .collect();
    for key in gone {
        let Some((kind, id)) = split_key(&key) else {
            continue;
        };
        let hlc = clock.now(wall_ms()).to_string();
        st.queue(Change {
            seq: None,
            kind: kind.to_string(),
            id: id.to_string(),
            hlc: hlc.clone(),
            deleted: true,
            payload: None,
            device: None,
            stats: None,
        });
        st.snapshot.insert(
            key.clone(),
            Snap {
                hlc,
                hash: String::new(),
                deleted: true,
            },
        );
        queued += 1;
    }
    queued
}

fn load(args: &ConfigArgs) -> Result<LoadedConfig, SyncError> {
    load_config_lenient(args).map(|(l, _)| l).map_err(local_err)
}

/// One complete sync. Holds the state lock for its whole duration.
pub async fn sync_once(ctx: &SyncContext) -> Result<SyncOutcome, SyncError> {
    sync_once_with_clock(ctx, &now_ms).await
}

/// One complete sync using a custom wall-clock millisecond source (for deterministic clock-skew tests).
pub async fn sync_once_with_clock(
    ctx: &SyncContext,
    wall_ms: &(dyn Fn() -> u64 + Send + Sync),
) -> Result<SyncOutcome, SyncError> {
    let _lock = StateLock::acquire(&ctx.state_dir)
        .await
        .map_err(local_err)?;
    let loaded = load(&ctx.config_args)?;
    let sc = loaded.config.sync.clone();
    if !sc.enabled() {
        return Err(SyncError::Disabled);
    }
    let server = normalize_server(&sc.server).map_err(SyncError::Local)?;
    let dk = DataKey::import(&sc.key).map_err(|_| {
        SyncError::NeedsKey(
            "this device doesn't have the encryption key (sync.key); run `wisprcheap sync unlock`"
                .into(),
        )
    })?;
    let mut st = SyncState::load(&ctx.state_dir);
    if st.server != server {
        st = SyncState {
            server: server.clone(),
            ..Default::default()
        };
    }
    if st.key_id != dk.key_id() {
        st.reset_data();
        st.key_id = dk.key_id();
    }
    let mut run = Run {
        ctx,
        client: Client::new(&server, &sc.token),
        dk,
        clock: Clock::new(if st.device_id.is_empty() {
            "dev_unknown".to_string()
        } else {
            st.device_id.clone()
        }),
        wall_ms,
        server_ms: None,
        max_remote_hlc: None,
        out: SyncOutcome::default(),
    };
    if let Some(h) = Hlc::parse(&st.hlc) {
        run.clock.observe(&h);
    }
    let result = run.run(&mut st, loaded).await;
    // Never persist a poisoned future HLC past the server's clock-skew window, or fixing the local
    // clock won't recover subsequent syncs.
    run.clamp_clock_to_server(&st);
    st.hlc = run.clock.last().to_string();
    st.save(&ctx.state_dir).map_err(local_err)?;
    result.map(|()| run.out)
}

struct Run<'a> {
    ctx: &'a SyncContext,
    client: Client,
    dk: DataKey,
    clock: Clock,
    wall_ms: &'a (dyn Fn() -> u64 + Send + Sync),
    server_ms: Option<u64>,
    max_remote_hlc: Option<Hlc>,
    out: SyncOutcome,
}

impl Run<'_> {
    fn observe_remote(&mut self, h: &Hlc) {
        self.clock.observe(h);
        let valid = self
            .server_ms
            .is_none_or(|s| h.ms <= s.saturating_add(MAX_CLOCK_SKEW_MS));
        if valid && self.max_remote_hlc.as_ref().is_none_or(|cur| h > cur) {
            self.max_remote_hlc = Some(h.clone());
        }
    }

    fn clamp_clock_to_server(&mut self, st: &SyncState) {
        let Some(s_ms) = self.server_ms else {
            return;
        };
        let limit = s_ms.saturating_add(MAX_CLOCK_SKEW_MS);
        if self.clock.last().ms > limit {
            let safe = [max_valid_hlc(st, limit), self.max_remote_hlc.clone()]
                .into_iter()
                .flatten()
                .max();
            self.clock.reset(safe.as_ref());
        }
    }

    async fn run(&mut self, st: &mut SyncState, loaded: LoadedConfig) -> Result<(), SyncError> {
        let sc = loaded.config.sync.clone();
        // 0. Local edits since the last sync, before any network call (so an edit made offline gets
        //    an HLC close to when it was made).
        let pending_keys = |st: &SyncState| -> HashSet<String> {
            st.pending
                .iter()
                .map(|c| record_key(&c.kind, &c.id))
                .collect()
        };
        if st.initialized && !st.device_id.is_empty() {
            let skip = pending_keys(st);
            diff_local(&loaded, &self.dk, st, &mut self.clock, self.wall_ms, &skip);
            st.save(&self.ctx.state_dir).map_err(local_err)?;
        }

        let me = self.client.me().await?;
        self.server_ms = parse_server_ms(&me.server_time);
        if st.device_id != me.device.id || st.user_id != me.user.id {
            // Paired again (or another account): start over.
            let (server, key_id) = (st.server.clone(), st.key_id.clone());
            *st = SyncState {
                server,
                key_id,
                ..Default::default()
            };
            st.device_id = me.device.id.clone();
            st.user_id = me.user.id.clone();
            self.clock = Clock::new(me.device.id.clone());
        }
        // Recover from a previously poisoned future HLC once the local clock is back within skew.
        if let Some(s_ms) = self.server_ms {
            let limit = s_ms.saturating_add(MAX_CLOCK_SKEW_MS);
            if self.clock.last().ms > limit {
                self.clamp_clock_to_server(st);
                let current_wall = (self.wall_ms)();
                if current_wall <= limit {
                    for change in &mut st.outbox {
                        if Hlc::parse(&change.hlc).is_some_and(|h| h.ms > limit) {
                            let fresh = self.clock.now(current_wall).to_string();
                            let key = record_key(&change.kind, &change.id);
                            if let Some(snap) = st.snapshot.get_mut(&key)
                                && snap.hlc == change.hlc
                            {
                                snap.hlc = fresh.clone();
                            }
                            change.hlc = fresh;
                        }
                    }
                }
            }
        }
        st.username = me.user.username.clone();
        st.device_name = me.device.name.clone();
        self.out.device_id = me.device.id.clone();
        match &me.keyring {
            None => {
                return Err(SyncError::NeedsKey(
                    "the encryption was reset on the server; run `wisprcheap sync unlock` to set a new sync passphrase"
                        .into(),
                ));
            }
            Some(k) if k.key_id != self.dk.key_id() => {
                return Err(SyncError::NeedsKey(
                    "the sync passphrase was reset on another device; run `wisprcheap sync unlock`"
                        .into(),
                ));
            }
            _ => {}
        }

        let history_on = sc.history != SyncHistoryMode::Off && loaded.config.history.enabled;
        let download = history_on && sc.history == SyncHistoryMode::Download;
        if download && st.history_mode != SyncHistoryMode::Download.as_str() {
            st.cursor = 0; // fetch the history entries skipped so far
        }
        st.history_mode = sc.history.as_str().to_string();
        let first = !st.initialized;
        self.out.first = first;

        // 1. Pull.
        let mut incoming: BTreeMap<String, Change> = BTreeMap::new();
        for c in st.pending.clone() {
            incoming.insert(record_key(&c.kind, &c.id), c);
        }
        let history_file = crate::paths::resolve(&loaded.base_dir, &loaded.config.history.path);
        loop {
            let page = self.client.pull(st.cursor, PAGE, !download).await?;
            for c in page.changes {
                if let Some(h) = Hlc::parse(&c.hlc) {
                    self.observe_remote(&h);
                }
                if c.kind == KIND_HISTORY {
                    if download && !c.deleted && c.device.as_deref() != Some(st.device_id.as_str())
                    {
                        st.history_inbox.push(c);
                    }
                    continue;
                }
                self.out.pulled += 1;
                let key = record_key(&c.kind, &c.id);
                if st
                    .snapshot
                    .get(&key)
                    .is_some_and(|s| hlc_ge(&s.hlc, &c.hlc))
                {
                    continue; // already applied (or our own change)
                }
                incoming.insert(key, c);
            }
            st.cursor = page.next_since;
            // The cursor and encrypted inbox are one atomic state file. A later network or
            // write failure cannot discard records already fetched from the server.
            st.pending = incoming.values().cloned().collect();
            st.save(&self.ctx.state_dir).map_err(local_err)?;
            if download {
                let (added, remaining) =
                    self.download_history(st, &history_file, &st.history_inbox)?;
                self.out.downloaded += added;
                st.history_inbox = remaining;
                st.save(&self.ctx.state_dir).map_err(local_err)?;
            }
            if !page.has_more {
                break;
            }
        }
        // A queued local change and a remote one on the same record: the newer wins.
        incoming.retain(|key, c| {
            match st
                .outbox
                .iter()
                .position(|o| &record_key(&o.kind, &o.id) == key)
            {
                Some(i) if hlc_ge(&st.outbox[i].hlc, &c.hlc) => false,
                Some(i) => {
                    st.outbox.remove(i);
                    true
                }
                None => true,
            }
        });

        // 2-4. Decrypt, merge (first sync) and write back.
        let changes: Vec<Change> = incoming.into_values().collect();
        let mut loaded = loaded;
        st.pending.clear();
        let files_changed = match self.apply(st, &mut loaded, changes.clone(), first) {
            Ok(changed) => changed,
            Err(e) => {
                st.pending.extend(changes);
                return Err(e);
            }
        };
        if files_changed {
            loaded = load(&self.ctx.config_args)?;
        }

        // 5. Local changes after the merge: on the first sync, what the server didn't have; later,
        //    values the write-back normalised.
        let skip = pending_keys(st);
        diff_local(&loaded, &self.dk, st, &mut self.clock, self.wall_ms, &skip);
        st.save(&self.ctx.state_dir).map_err(local_err)?;

        // 6. Push.
        let mut saw_stale = false;
        let mut clock_skew_pending = 0usize;
        while !st.outbox.is_empty() {
            let candidates: Vec<Change> = st
                .outbox
                .iter()
                .filter(|c| c.payload.as_ref().is_none_or(|p| p.len() <= MAX_PAYLOAD))
                .take(PAGE)
                .cloned()
                .collect();
            if candidates.is_empty() {
                self.warn(format!(
                    "{} changes are too large to upload (maximum encrypted payload: 64 KiB); they remain pending",
                    st.outbox.len()
                ));
                break;
            }
            let count = push_batch_len(&candidates);
            let batch: Vec<Change> = candidates.into_iter().take(count).collect();
            let resp = self.client.push(&batch).await?;
            for (sent, r) in batch.iter().zip(resp.results) {
                st.outbox
                    .retain(|o| !(o.kind == sent.kind && o.id == sent.id && o.hlc == sent.hlc));
                match r.status {
                    PushStatus::Applied | PushStatus::Exists => {
                        *self.out.pushed.entry(sent.kind.clone()).or_default() += 1;
                    }
                    PushStatus::Stale => {
                        if let Some(cur) = r.current {
                            if let Some(h) = Hlc::parse(&cur.hlc) {
                                self.observe_remote(&h);
                            }
                            st.pending.push(cur);
                            saw_stale = true;
                        }
                    }
                    PushStatus::Rejected => {
                        let error = r.error.unwrap_or_default();
                        let key = record_key(&sent.kind, &sent.id);
                        if error == "clock_skew" {
                            // Forget what was sent, so the next sync finds the change again. For a
                            // deletion, that takes a record of what's missing.
                            if sent.deleted {
                                st.snapshot.insert(
                                    key,
                                    Snap {
                                        hlc: String::new(),
                                        hash: String::new(),
                                        deleted: false,
                                    },
                                );
                            } else {
                                st.snapshot.remove(&key);
                            }
                            clock_skew_pending += 1;
                            self.warn("the server refused a change because this computer's clock is ahead; check the date and time".into());
                        } else {
                            self.warn(format!("the server refused {key}: {error}"));
                        }
                    }
                }
            }
            st.save(&self.ctx.state_dir).map_err(local_err)?;
        }
        if saw_stale {
            let mut loaded2 = load(&self.ctx.config_args)?;
            let pending = std::mem::take(&mut st.pending);
            if let Err(e) = self.apply(st, &mut loaded2, pending.clone(), false) {
                st.pending.extend(pending);
                return Err(e);
            }
            st.save(&self.ctx.state_dir).map_err(local_err)?;
        }

        // 7-8. History.
        if history_on {
            let file = crate::paths::resolve(&loaded.base_dir, &loaded.config.history.path);
            let (uploaded, retryable) = self.upload_history(st, &file).await?;
            self.out.uploaded = uploaded;
            clock_skew_pending += retryable;
        }

        // 9. This month's totals, every device.
        let now = crate::history::now_local();
        let month = now.strftime("%Y-%m").to_string();
        let offset = i64::from(now.offset().seconds() / 60);
        match self.client.stats(&month, &month, offset).await {
            Ok(stats) => {
                self.out.month = stats.months.into_iter().find(|m| m.month == month);
                self.out.devices = stats.devices.len();
            }
            Err(e) => self.warn(format!("statistics unavailable: {e}")),
        }

        st.initialized = true;
        self.out.pending =
            st.pending.len() + st.history_inbox.len() + st.outbox.len() + clock_skew_pending;
        if self.out.pending == 0 {
            st.last_sync = Some(crate::history::iso_timestamp(jiff::Timestamp::now()));
        }
        self.clamp_clock_to_server(st);
        st.save(&self.ctx.state_dir).map_err(local_err)?;
        if me.capabilities.sync_report {
            let report = SyncReportRequest {
                uploaded: (self.out.uploaded + self.out.pushed.values().sum::<usize>()) as u64,
                downloaded: (self.out.downloaded + self.out.applied.values().sum::<usize>()) as u64,
                pending: self.out.pending as u64,
                app_version: env!("CARGO_PKG_VERSION").into(),
            };
            if let Err(e) = self.client.report_sync(&report).await {
                self.warn(format!("couldn't report the completed sync: {e}"));
            }
        }
        Ok(())
    }

    fn warn(&mut self, message: String) {
        crate::warn!("[sync] {message}");
        self.out.warnings.push(message);
    }

    /// Decrypts remote records and writes them into the config. Returns whether files changed.
    fn apply(
        &mut self,
        st: &mut SyncState,
        loaded: &mut LoadedConfig,
        changes: Vec<Change>,
        first: bool,
    ) -> Result<bool, SyncError> {
        if changes.is_empty() {
            return Ok(false);
        }
        // Server order, so list items land in the order they were added.
        let mut changes = changes;
        changes.sort_by_key(|c| c.seq.unwrap_or(i64::MAX));
        let local0 = local::profile(loaded, &self.dk);
        let mut decoded: Vec<(Change, Option<Value>)> = Vec::new();
        for c in changes {
            let value = if c.deleted {
                None
            } else {
                let Some(payload) = &c.payload else {
                    continue;
                };
                match self.dk.decrypt_record(&st.user_id, &c.kind, &c.id, payload) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        self.warn(format!("can't decrypt {}/{}: {e}", c.kind, c.id));
                        st.pending.push(c);
                        continue;
                    }
                }
            };
            decoded.push((c, value));
        }
        if first {
            // Pairing a device that already has data: keep what the server only has as a deletion
            // or an empty key (it's uploaded right after instead).
            decoded.retain(|(c, v)| {
                let Some(local) = local0.get(&record_key(&c.kind, &c.id)) else {
                    return true;
                };
                match v {
                    None => false,
                    Some(Value::String(s)) if c.kind == KIND_SECRET && s.is_empty() => {
                        local.value.as_str().is_none_or(str::is_empty)
                    }
                    _ => true,
                }
            });
        }
        if decoded.is_empty() {
            return Ok(false);
        }
        let list: Vec<Incoming> = decoded
            .iter()
            .map(|(c, v)| Incoming {
                kind: c.kind.clone(),
                id: c.id.clone(),
                value: v.clone(),
            })
            .collect();
        let mut failed: HashSet<String> = HashSet::new();
        let mut files_changed = false;
        match local::apply(loaded, &self.dk, &list, first) {
            Ok(report) => {
                files_changed = report.files_changed;
                for (key, why) in report.failed {
                    self.warn(format!("can't write {key} into the config yet: {why}"));
                    failed.insert(key);
                }
                for (key, why) in report.ignored {
                    self.warn(format!("ignored {key} from another device: {why}"));
                }
                for (kind, n) in report.changed {
                    *self.out.applied.entry(kind).or_default() += n;
                }
            }
            Err(e) => {
                self.warn(format!("can't update the config: {e}"));
                failed.extend(list.iter().map(Incoming::key));
            }
        }
        for (c, v) in decoded {
            let key = record_key(&c.kind, &c.id);
            if failed.contains(&key) {
                st.pending.push(c);
                continue;
            }
            st.snapshot.insert(
                key,
                Snap {
                    hlc: c.hlc.clone(),
                    hash: v
                        .as_ref()
                        .map(|v| value_hash(&self.dk, v))
                        .unwrap_or_default(),
                    deleted: v.is_none(),
                },
            );
        }
        Ok(files_changed)
    }

    /// Builds the `history` record of one `history.jsonl` line (None: not ours, or unreadable).
    fn history_change(&mut self, st: &SyncState, line: &[u8]) -> Option<Change> {
        let mut entry: Value = serde_json::from_slice(line).ok()?;
        let obj = entry.as_object_mut()?;
        if let Some(d) = obj.get("device").and_then(Value::as_str)
            && d != st.device_id
        {
            return None; // another device's entry (downloaded)
        }
        let ts = obj.get("ts")?.as_str()?.to_string();
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| uuid::Uuid::parse_str(id).is_ok() && id.len() == 36)
            .map(str::to_lowercase)
            .unwrap_or_else(|| legacy_entry_id(&st.device_id, &ts));
        obj.insert("id".into(), Value::String(id.clone()));
        obj.insert("device".into(), Value::String(st.device_id.clone()));
        // Local recording paths are device-specific and meaningless on other devices.
        obj.remove("audioFile");
        let stats = HistoryStats::from_entry(&entry)?;
        if let Err(e) = stats.validate() {
            self.warn(format!("history entry {ts} not uploaded: {e}"));
            return None;
        }
        let payload = self
            .dk
            .encrypt_record(&st.user_id, KIND_HISTORY, &id, &entry);
        if payload.len() > MAX_PAYLOAD {
            self.warn(format!("history entry {ts} is too large to upload"));
            return None;
        }
        Some(Change {
            seq: None,
            kind: KIND_HISTORY.into(),
            id,
            hlc: self.clock.now((self.wall_ms)()).to_string(),
            deleted: false,
            payload: Some(payload),
            device: None,
            stats: Some(stats),
        })
    }

    async fn push_history(&mut self, batch: &[Change]) -> Result<(usize, usize), SyncError> {
        if batch.is_empty() {
            return Ok((0, 0));
        }
        let resp = self.client.push(batch).await?;
        let mut applied = 0;
        let mut retryable = 0;
        for r in resp.results {
            match r.status {
                PushStatus::Applied => applied += 1,
                PushStatus::Exists | PushStatus::Stale => {}
                PushStatus::Rejected => {
                    let error = r.error.unwrap_or_default();
                    if error == "clock_skew" {
                        retryable += 1;
                        self.warn(format!(
                            "history entry {} refused because this computer's clock is ahead; check the date and time",
                            r.id
                        ));
                    } else {
                        self.warn(format!("history entry {} refused: {error}", r.id));
                    }
                }
            }
        }
        Ok((applied, retryable))
    }

    /// Uploads the entries appended to `history.jsonl` since the last sync.
    /// Returns `(uploaded, retryable_pending)`.
    async fn upload_history(
        &mut self,
        st: &mut SyncState,
        file: &Path,
    ) -> Result<(usize, usize), SyncError> {
        let name = file.to_string_lossy().into_owned();
        if st.history_file != name {
            st.history_file = name;
            st.history_offset = 0;
        }
        let bytes = match std::fs::read(file) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
            Err(e) => return Err(local_err(format!("can't read {}: {e}", file.display()))),
        };
        if bytes.len() as u64 > st.history_offset {
        } else if (bytes.len() as u64) < st.history_offset {
            st.history_offset = 0; // the file was replaced
        } else {
            return Ok((0, 0));
        }
        let start = st.history_offset as usize;
        let rest = &bytes[start..];
        let complete = rest
            .iter()
            .rposition(|&b| b == b'\n')
            .map(|i| i + 1)
            .unwrap_or(0);
        let mut uploaded = 0;
        let mut batch: Vec<Change> = Vec::new();
        let mut batch_bytes = 0;
        let mut pos = start;
        for line in rest[..complete].split_inclusive(|&b| b == b'\n') {
            pos += line.len();
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            if let Some(change) = self.history_change(st, line) {
                let change_bytes = serde_json::to_vec(&change).map_err(local_err)?.len() + 1;
                if !batch.is_empty()
                    && batch_bytes + change_bytes > wisprcheap_sync::protocol::TARGET_PUSH_BYTES
                {
                    let (n, retryable) = self.push_history(&batch).await?;
                    uploaded += n;
                    if retryable > 0 {
                        // Keep st.history_offset at the start of this batch so it retries once the clock is fixed.
                        return Ok((uploaded, retryable));
                    }
                    batch.clear();
                    batch_bytes = 0;
                    st.history_offset = (pos - line.len()) as u64;
                }
                batch_bytes += change_bytes;
                batch.push(change);
            }
            if batch.len() >= 200 || batch_bytes > 600_000 {
                let (n, retryable) = self.push_history(&batch).await?;
                uploaded += n;
                if retryable > 0 {
                    return Ok((uploaded, retryable));
                }
                batch.clear();
                batch_bytes = 0;
                st.history_offset = pos as u64;
            }
        }
        let (n, retryable) = self.push_history(&batch).await?;
        uploaded += n;
        if retryable > 0 {
            return Ok((uploaded, retryable));
        }
        st.history_offset = (start + complete) as u64;
        Ok((uploaded, 0))
    }

    /// Appends the other devices' entries to `history.jsonl` (`sync.history: download`).
    fn download_history(
        &mut self,
        st: &SyncState,
        file: &Path,
        changes: &[Change],
    ) -> Result<(usize, Vec<Change>), SyncError> {
        if changes.is_empty() {
            return Ok((0, Vec::new()));
        }
        let existing = match std::fs::read_to_string(file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(local_err(format!("can't read {}: {e}", file.display()))),
        };
        let mut known: HashSet<String> = existing
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| v.get("id").and_then(Value::as_str).map(String::from))
            .collect();
        let mut text = String::new();
        if !existing.is_empty() && !existing.ends_with('\n') {
            text.push('\n');
        }
        let mut added = 0;
        let mut remaining = Vec::new();
        for c in changes {
            if known.contains(&c.id) {
                continue;
            }
            let Some(payload) = &c.payload else {
                continue;
            };
            let mut entry = match self
                .dk
                .decrypt_record(&st.user_id, KIND_HISTORY, &c.id, payload)
            {
                Ok(v) => v,
                Err(e) => {
                    self.warn(format!("can't decrypt history entry {}: {e}", c.id));
                    remaining.push(c.clone());
                    continue;
                }
            };
            if let Some(obj) = entry.as_object_mut() {
                obj.insert("id".into(), Value::String(c.id.clone()));
                if let Some(d) = &c.device {
                    obj.entry("device")
                        .or_insert_with(|| Value::String(d.clone()));
                }
                obj.remove("audioFile");
            }
            text.push_str(&entry.to_string());
            text.push('\n');
            added += 1;
            known.insert(c.id.clone());
        }
        if added == 0 {
            return Ok((0, remaining));
        }
        let result = (|| -> std::io::Result<()> {
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let mut f = crate::private_file::append(file)?;
            f.write_all(text.as_bytes())?;
            f.sync_data()
        })();
        match result {
            Ok(()) => Ok((added, remaining)),
            Err(e) => Err(local_err(format!(
                "can't add history entries to {}: {e}",
                file.display()
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_ids_are_stable() {
        let a = legacy_entry_id("dev_a", "2026-09-29T12:34:56.789Z");
        assert_eq!(a, legacy_entry_id("dev_a", "2026-09-29T12:34:56.789Z"));
        assert_ne!(a, legacy_entry_id("dev_b", "2026-09-29T12:34:56.789Z"));
        assert_eq!(a.len(), 36);
        // Same as Python's uuid.uuid5(uuid.NAMESPACE_URL, …) and the Android port.
        assert_eq!(a, "e56fc249-9fa1-523b-b544-fc2e2da4f43f");
    }
}
