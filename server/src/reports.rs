//! Indexed, parameterized reporting queries shared by HTML, CSV and the statistics API.
use anyhow::{Result, bail};
use jiff::civil::{Date, Time};
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{SignedDuration, Timestamp, ToSpan};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Deserialize;
use wisprcheap_sync::protocol::{Change, DeviceMonth, HistoryCursor, HistoryPage, MAX_PULL_BYTES, MonthStats};
use wisprcheap_sync::protocol::{ReportResponse, ReportRow, ReportTotals};

use crate::stats::Row;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Query {
    pub from: Option<String>,
    pub to: Option<String>,
    pub device: Option<String>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub status: Option<String>,
    pub before: Option<i64>,
    pub before_id: Option<String>,
}

#[derive(Clone)]
pub enum Zone {
    Named(TimeZone),
    Offset(i64),
}

impl Zone {
    pub fn named(name: &str) -> Result<Self> {
        let tz = jiff::tz::db().get(name)?;
        // The database lookup ignores case; only accept the canonical spelling the picker offers.
        if tz.iana_name() != Some(name) {
            bail!("unknown time zone {name:?}");
        }
        Ok(Self::Named(tz))
    }
    pub fn date_ms(&self, date: Date) -> Result<i64> {
        let local = date.to_datetime(Time::midnight());
        match self {
            Self::Named(tz) => {
                // A few zones advance their clocks at midnight. Use the first valid instant.
                for minute in 0..=180 {
                    let t = tz.to_ambiguous_timestamp(local.checked_add(SignedDuration::from_mins(minute))?);
                    if !matches!(t.offset(), AmbiguousOffset::Gap { .. }) {
                        return Ok(t.earlier()?.as_millisecond());
                    }
                }
                bail!("date does not exist in this time zone")
            }
            Self::Offset(min) => Ok(TimeZone::UTC.to_timestamp(local)?.as_millisecond() - min * 60_000),
        }
    }
    pub fn format(&self, ms: i64, format: &str) -> String {
        let Ok(t) = Timestamp::from_millisecond(ms) else { return String::new() };
        let zoned = match self {
            Self::Named(tz) => t.to_zoned_datetime(tz.clone()),
            Self::Offset(min) => match t.checked_add(SignedDuration::from_mins(*min)) {
                Ok(t) => t.to_zoned_datetime(TimeZone::UTC),
                Err(_) => return String::new(),
            },
        };
        jiff::fmt::strtime::format(format, &zoned).unwrap_or_default()
    }
    /// First day of the month containing `ms` in this zone.
    fn month_of(&self, ms: i64) -> Result<Date> {
        parse_date(&self.format(ms, "%Y-%m-01"))
    }
}

/// Every time zone name the account page offers, sorted.
pub fn time_zone_names() -> Vec<String> {
    let mut names: Vec<String> = jiff::tz::db()
        .available()
        .map(|n| n.as_str().to_string())
        // System zoneinfo directories may also hold placeholders and helper files that are not real zones.
        .filter(|n| !matches!(n.as_str(), "Factory" | "localtime" | "posixrules"))
        .collect();
    names.sort();
    names.dedup();
    names
}

fn parse_date(v: &str) -> Result<Date> {
    Ok(Date::strptime("%Y-%m-%d", v)?)
}

/// Whole months from the month of `first` to the month of `last`.
fn months_between(first: Date, last: Date) -> i32 {
    (i32::from(last.year()) - i32::from(first.year())) * 12 + i32::from(last.month()) - i32::from(first.month())
}

#[derive(Clone)]
pub struct Filter {
    pub query: Query,
    pub start: i64,
    pub end: i64,
}

const PREDICATE: &str = "user_id=?1 AND deleted=0 AND timestamp_ms>=?2 AND timestamp_ms<?3 \
 AND (?4 IS NULL OR device_id=?4) AND (?5 IS NULL OR provider=?5) \
 AND (?6 IS NULL OR stt_model=?6 OR llm_model=?6) AND (?7 IS NULL OR status=?7)";

impl Filter {
    pub fn new(mut q: Query, zone: &Zone, dashboard: bool) -> Result<Self> {
        for value in [&mut q.device, &mut q.provider, &mut q.model, &mut q.status] {
            if value.as_deref() == Some("") {
                *value = None;
            }
            if value.as_ref().is_some_and(|s| s.len() > 100) {
                bail!("filter is too long");
            }
        }
        if q.status.as_deref().is_some_and(|v| !["ok", "failed", "empty"].contains(&v)) {
            bail!("invalid status");
        }
        if dashboard && q.from.as_deref().is_none_or(str::is_empty) && q.to.as_deref().is_none_or(str::is_empty) {
            let month = zone.month_of(Timestamp::now().as_millisecond())?;
            q.from = Some(month.checked_sub(11.months())?.to_string());
            q.to = Some(month.checked_add(1.month())?.yesterday()?.to_string());
        }
        if dashboard {
            if q.to.as_deref().is_none_or(str::is_empty) {
                let month = zone.month_of(Timestamp::now().as_millisecond())?;
                q.to = Some(month.checked_add(1.month())?.yesterday()?.to_string());
            }
            if q.from.as_deref().is_none_or(str::is_empty) {
                let month = parse_date(q.to.as_deref().unwrap())?.first_of_month();
                q.from = Some(month.checked_sub(11.months())?.to_string());
            }
        }
        let date = |v: &Option<String>| -> Result<Option<Date>> {
            let Some(v) = v.as_deref().filter(|v| !v.is_empty()) else { return Ok(None) };
            if v.len() != 10 {
                bail!("dates must use YYYY-MM-DD");
            }
            Ok(Some(parse_date(v)?))
        };
        let start = date(&q.from)?.map(|d| zone.date_ms(d)).transpose()?.unwrap_or(0);
        let end = date(&q.to)?.map(|d| zone.date_ms(d.tomorrow()?)).transpose()?.unwrap_or(253_402_300_799_000);
        if start >= end {
            bail!("start date must be on or before end date");
        }
        if dashboard && months_between(zone.month_of(start)?, zone.month_of(end - 1)?) >= 60 {
            bail!("choose a range of at most five years");
        }
        if q.before_id.as_ref().is_some_and(|v| v.len() > 100) {
            bail!("invalid history cursor");
        }
        if q.before.is_some() != q.before_id.is_some() {
            bail!("history cursor requires both timestamp and entry ID");
        }
        Ok(Self { query: q, start, end })
    }
    pub fn url_query(&self) -> String {
        let q = &self.query;
        [
            ("from", &q.from),
            ("to", &q.to),
            ("device", &q.device),
            ("provider", &q.provider),
            ("model", &q.model),
            ("status", &q.status),
        ]
        .into_iter()
        .filter_map(|(k, v)| {
            v.as_ref().filter(|s| !s.is_empty()).map(|v| format!("{k}={}", crate::util::url_encode(v)))
        })
        .collect::<Vec<_>>()
        .join("&")
    }
}

#[derive(Default)]
pub struct Summary {
    pub entries: u64,
    pub failed: u64,
    pub empty: u64,
    pub commands: u64,
    pub words: u64,
    pub audio_minutes: f64,
    pub stt_usd: f64,
    pub llm_usd: f64,
    pub total_usd: f64,
    pub unknown: u64,
    pub stt_avg: Option<f64>,
    pub llm_avg: Option<f64>,
    pub stt_p95: Option<f64>,
    pub llm_p95: Option<f64>,
}

pub fn summary(conn: &Connection, user: &str, f: &Filter) -> Result<Summary> {
    let q = &f.query;
    let sql = format!(
        "SELECT COALESCE(SUM(status='ok'),0), COALESCE(SUM(status='failed'),0), COALESCE(SUM(status='empty'),0), \
        COALESCE(SUM(status='ok' AND mode='command'),0), COALESCE(SUM(words),0), COALESCE(SUM(duration_sec)/60,0), \
        COALESCE(SUM(resolved_stt),0), COALESCE(SUM(resolved_llm),0), COALESCE(SUM(resolved_total),0), \
        COALESCE(SUM(unknown_price AND status!='failed'),0), AVG(NULLIF(stt_ms,0)), AVG(NULLIF(llm_ms,0)) FROM history_stats WHERE {PREDICATE}"
    );
    let mut s = conn.query_row(&sql, params![user, f.start, f.end, q.device, q.provider, q.model, q.status], |r| {
        Ok(Summary {
            entries: r.get::<_, i64>(0)?.max(0) as u64,
            failed: r.get::<_, i64>(1)?.max(0) as u64,
            empty: r.get::<_, i64>(2)?.max(0) as u64,
            commands: r.get::<_, i64>(3)?.max(0) as u64,
            words: r.get::<_, i64>(4)?.max(0) as u64,
            audio_minutes: r.get(5)?,
            stt_usd: r.get(6)?,
            llm_usd: r.get(7)?,
            total_usd: r.get(8)?,
            unknown: r.get::<_, i64>(9)?.max(0) as u64,
            stt_avg: r.get(10)?,
            llm_avg: r.get(11)?,
            ..Default::default()
        })
    })?;
    for (column, target) in [("stt_ms", &mut s.stt_p95), ("llm_ms", &mut s.llm_p95)] {
        let sql = format!(
            "SELECT AVG(v) FROM (SELECT {column} v, ROW_NUMBER() OVER (ORDER BY {column}) n, COUNT(*) OVER () total \
            FROM history_stats WHERE {PREDICATE} AND {column}>0) WHERE n=(total*95+99)/100"
        );
        *target =
            conn.query_row(&sql, params![user, f.start, f.end, q.device, q.provider, q.model, q.status], |r| r.get(0))?;
    }
    Ok(s)
}

pub fn by_device(conn: &Connection, user: &str, f: &Filter) -> Result<Vec<DeviceMonth>> {
    let q = &f.query;
    let mut stmt=conn.prepare(&format!("SELECT COALESCE(device_id,''), SUM(status='ok'), SUM(words), SUM(resolved_total) FROM history_stats WHERE {PREDICATE} GROUP BY device_id ORDER BY SUM(resolved_total) DESC"))?;
    Ok(stmt
        .query_map(params![user, f.start, f.end, q.device, q.provider, q.model, q.status], |r| {
            Ok(DeviceMonth {
                device: r.get(0)?,
                entries: r.get::<_, i64>(1)?.max(0) as u64,
                words: r.get::<_, i64>(2)?.max(0) as u64,
                total_usd: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn by_model(conn: &Connection, user: &str, f: &Filter) -> Result<Vec<(String, String, u64, f64)>> {
    let q = &f.query;
    let sql = format!(
        "SELECT stt_model,'speech-to-text',COUNT(*),SUM(resolved_stt) FROM history_stats WHERE {PREDICATE} GROUP BY stt_model \
        UNION ALL SELECT llm_model,CASE WHEN mode='command' THEN 'command' ELSE 'cleanup / translation' END,COUNT(*),SUM(resolved_llm) \
        FROM history_stats WHERE {PREDICATE} AND llm_model IS NOT NULL GROUP BY llm_model,mode"
    );
    Ok(conn
        .prepare(&sql)?
        .query_map(params![user, f.start, f.end, q.device, q.provider, q.model, q.status], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)?.max(0) as u64, r.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn months(
    conn: &Connection,
    user: &str,
    f: &Filter,
    zone: &Zone,
    first: &str,
    last: &str,
    include_empty: bool,
) -> Result<Vec<MonthStats>> {
    let mut date = parse_date(&format!("{first}-01"))?;
    let end = parse_date(&format!("{last}-01"))?;
    if date > end || months_between(date, end) >= 60 {
        bail!("choose a range of at most five years");
    }
    let mut out = Vec::new();
    while date <= end {
        let next = date.checked_add(1.month())?;
        let mut mf = f.clone();
        mf.start = f.start.max(zone.date_ms(date)?);
        mf.end = f.end.min(zone.date_ms(next)?);
        let q = &mf.query;
        // Monthly totals avoid the latency window sorts used by the selected-period summary.
        let sql = format!(
            "SELECT COALESCE(SUM(status='ok'),0),COALESCE(SUM(status='ok' AND mode='command'),0),COALESCE(SUM(status='failed'),0), \
            COALESCE(SUM(words),0),COALESCE(SUM(duration_sec)/60,0),COALESCE(SUM(resolved_stt),0),COALESCE(SUM(resolved_llm),0), \
            COALESCE(SUM(resolved_total),0),COALESCE(SUM(unknown_price AND status!='failed'),0),COUNT(*) FROM history_stats WHERE {PREDICATE}"
        );
        let (mut m, count) =
            conn.query_row(&sql, params![user, mf.start, mf.end, q.device, q.provider, q.model, q.status], |r| {
                Ok((
                    MonthStats {
                        month: date.strftime("%Y-%m").to_string(),
                        entries: r.get::<_, i64>(0)?.max(0) as u64,
                        commands: r.get::<_, i64>(1)?.max(0) as u64,
                        failed: r.get::<_, i64>(2)?.max(0) as u64,
                        words: r.get::<_, i64>(3)?.max(0) as u64,
                        audio_minutes: r.get(4)?,
                        stt_usd: r.get(5)?,
                        llm_usd: r.get(6)?,
                        total_usd: r.get(7)?,
                        unknown_price: r.get::<_, i64>(8)?.max(0) as u64,
                        ..Default::default()
                    },
                    r.get::<_, i64>(9)?,
                ))
            })?;
        if include_empty || count > 0 {
            m.by_device = by_device(conn, user, &mf)?;
            out.push(m);
        }
        date = next;
    }
    out.reverse();
    Ok(out)
}

pub fn history(conn: &Connection, user: &str, f: &Filter, limit: i64) -> Result<Vec<Row>> {
    let q = &f.query;
    let sql = format!(
        "SELECT entry_id,device_id,stats,cost_total,cost_stt,cost_llm FROM history_stats WHERE {PREDICATE} \
        AND (?8 IS NULL OR timestamp_ms<?8 OR (timestamp_ms=?8 AND entry_id<?9)) ORDER BY timestamp_ms DESC,entry_id DESC LIMIT ?10"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        params![user, f.start, f.end, q.device, q.provider, q.model, q.status, q.before, q.before_id, limit],
        |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get::<_, String>(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
    )?;
    let mut out = Vec::new();
    for row in rows {
        let (entry_id, device_id, json, cost_total, cost_stt, cost_llm) = row?;
        let stats = serde_json::from_str(&json)?;
        out.push(Row { entry_id, device_id, stats, cost_total, cost_stt, cost_llm });
    }
    Ok(out)
}

fn report_totals(conn: &Connection, user: &str, f: &Filter) -> Result<ReportTotals> {
    let q = &f.query;
    let sql = format!(
        "SELECT COUNT(*), COALESCE(SUM(status='ok' AND mode!='command'),0), COALESCE(SUM(status='ok' AND mode='command'),0), \
        COALESCE(SUM(status='failed'),0), COALESCE(SUM(fallback),0), COALESCE(SUM(CASE WHEN status='ok' THEN words END),0), \
        COALESCE(SUM(duration_sec)/60,0), COALESCE(SUM(est_stt),0), COALESCE(SUM(est_llm),0), COALESCE(SUM(est_total),0), \
        COALESCE(SUM(status='ok' AND (est_stt IS NULL OR (llm_model IS NOT NULL AND NOT fallback AND est_llm IS NULL))),0) \
        FROM history_stats WHERE {PREDICATE}"
    );
    let count = |r: &rusqlite::Row<'_>, i: usize| r.get::<_, i64>(i).map(|v| v.max(0) as u64);
    Ok(conn.query_row(&sql, params![user, f.start, f.end, q.device, q.provider, q.model, q.status], |r| {
        Ok(ReportTotals {
            recordings: count(r, 0)?,
            dictations: count(r, 1)?,
            commands: count(r, 2)?,
            failed: count(r, 3)?,
            fallbacks: count(r, 4)?,
            words: count(r, 5)?,
            audio_minutes: r.get(6)?,
            stt_usd: r.get(7)?,
            llm_usd: r.get(8)?,
            total_usd: r.get(9)?,
            unknown_price: count(r, 10)?,
        })
    })?)
}

/// Totals of each local day (or month) that has entries, newest first. Empty ones cost nothing: each step
/// jumps to the newest entry that's left.
fn report_buckets(conn: &Connection, user: &str, f: &Filter, zone: &Zone, monthly: bool) -> Result<Vec<ReportRow>> {
    let q = &f.query;
    let mut newest = conn.prepare(&format!(
        "SELECT timestamp_ms FROM history_stats WHERE {PREDICATE} ORDER BY timestamp_ms DESC LIMIT 1"
    ))?;
    let mut sums = conn.prepare(&format!(
        "SELECT COUNT(*), COALESCE(SUM(words),0), COALESCE(SUM(est_total),0) FROM history_stats WHERE {PREDICATE}"
    ))?;
    let mut end = f.end;
    let mut out = Vec::new();
    while end > f.start {
        let last: Option<i64> = newest
            .query_row(params![user, f.start, end, q.device, q.provider, q.model, q.status], |r| r.get(0))
            .optional()?;
        let Some(last) = last else { break };
        let day = parse_date(&zone.format(last, "%Y-%m-%d"))?;
        let first = if monthly { day.first_of_month() } else { day };
        let start = zone.date_ms(first)?.min(last).max(f.start);
        let label = if monthly { first.strftime("%Y-%m").to_string() } else { first.to_string() };
        out.push(sums.query_row(params![user, start, end, q.device, q.provider, q.model, q.status], |r| {
            Ok(ReportRow {
                label,
                count: r.get::<_, i64>(0)?.max(0) as u64,
                words: r.get::<_, i64>(1)?.max(0) as u64,
                usd: r.get(2)?,
            })
        })?);
        end = start;
    }
    Ok(out)
}

/// The numbers of the desktop companion's Overview, for one account and period.
pub fn report(conn: &Connection, user: &str, f: &Filter, zone: &Zone) -> Result<ReportResponse> {
    let q = &f.query;
    let args = params![user, f.start, f.end, q.device, q.provider, q.model, q.status];
    let latency = conn
        .prepare(&format!(
            "SELECT (stt_ms+COALESCE(llm_ms,0))/10*10 AS ms, COUNT(*) FROM history_stats WHERE {PREDICATE} AND status='ok' \
            GROUP BY ms ORDER BY ms"
        ))?
        .query_map(args, |r| Ok((r.get::<_, i64>(0)?.max(0) as u64, r.get::<_, i64>(1)?.max(0) as u64)))?
        .collect::<rusqlite::Result<_>>()?;
    // A model used for both speech-to-text and cleanup is one row; words count once, for the transcription.
    let models = conn
        .prepare(&format!(
            "SELECT model, SUM(n), SUM(w), SUM(usd) FROM ( \
            SELECT stt_model AS model, COUNT(*) AS n, SUM(words) AS w, COALESCE(SUM(est_stt),0) AS usd \
            FROM history_stats WHERE {PREDICATE} GROUP BY stt_model \
            UNION ALL SELECT llm_model, COUNT(*), 0, COALESCE(SUM(est_llm),0) \
            FROM history_stats WHERE {PREDICATE} AND llm_model IS NOT NULL GROUP BY llm_model) GROUP BY model ORDER BY model"
        ))?
        .query_map(args, |r| {
            Ok(ReportRow {
                label: r.get(0)?,
                count: r.get::<_, i64>(1)?.max(0) as u64,
                words: r.get::<_, i64>(2)?.max(0) as u64,
                usd: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let today = parse_date(&zone.format(Timestamp::now().as_millisecond(), "%Y-%m-%d"))?;
    let mut recent = f.clone();
    recent.start = f.start.max(zone.date_ms(today.checked_sub(29.days())?)?);
    Ok(ReportResponse {
        totals: report_totals(conn, user, f)?,
        latency,
        daily: report_buckets(conn, user, &recent, zone, false)?,
        months: report_buckets(conn, user, f, zone, true)?,
        models,
        devices: Vec::new(),
    })
}

/// Encrypted entries, newest first, from the cursor in the query. `attention`: only failures and entries
/// delivered without cleanup. Stops at `limit` entries or at the size limit of a pull page.
pub fn history_page(conn: &Connection, user: &str, f: &Filter, attention: bool, limit: usize) -> Result<HistoryPage> {
    let q = &f.query;
    let mut stmt = conn.prepare(&format!(
        "SELECT entry_id,timestamp_ms,device_id,stats FROM history_stats WHERE {PREDICATE} \
        AND (?8 IS NULL OR timestamp_ms<?8 OR (timestamp_ms=?8 AND entry_id<?9)) \
        AND (NOT ?10 OR status='failed' OR fallback) ORDER BY timestamp_ms DESC,entry_id DESC"
    ))?;
    let mut record = conn.prepare(
        "SELECT seq,hlc,payload FROM records WHERE user_id=?1 AND kind='history' AND id=?2 AND deleted=0 AND payload IS NOT NULL",
    )?;
    let mut rows = stmt.query(params![
        user,
        f.start,
        f.end,
        q.device,
        q.provider,
        q.model,
        q.status,
        q.before,
        q.before_id,
        attention
    ])?;
    let mut page = HistoryPage::default();
    let mut last = None;
    let mut bytes = 256;
    while let Some(row) = rows.next()? {
        let (id, ms): (String, i64) = (row.get(0)?, row.get(1)?);
        // The statistics outlive the encrypted text after an encryption reset.
        let found: Option<(i64, String, String)> =
            record.query_row(params![user, id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
        let Some((seq, hlc, payload)) = found else { continue };
        let change = Change {
            seq: Some(seq),
            kind: wisprcheap_sync::profile::KIND_HISTORY.into(),
            id: id.clone(),
            hlc,
            deleted: false,
            payload: Some(payload),
            device: row.get(2)?,
            stats: row.get::<_, String>(3).ok().and_then(|s| serde_json::from_str(&s).ok()),
        };
        let size = serde_json::to_vec(&change)?.len() + 1;
        if page.entries.len() >= limit || (!page.entries.is_empty() && bytes + size > MAX_PULL_BYTES) {
            page.next = last;
            break;
        }
        bytes += size;
        last = Some(HistoryCursor { before: ms, before_id: id });
        page.entries.push(change);
    }
    Ok(page)
}

pub fn csv_cell(value: &str) -> String {
    // Spreadsheet programs interpret formula prefixes even inside quoted CSV fields.
    let prefix = if value.trim_start().starts_with(['=', '+', '-', '@', '\t', '\r']) { "'" } else { "" };
    format!("\"{prefix}{}\"", value.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paris_day_boundaries_follow_daylight_saving_time() {
        let zone = Zone::named("Europe/Paris").unwrap();
        for (day, hours) in [("2026-03-29", 23), ("2026-10-25", 25)] {
            let date = parse_date(day).unwrap();
            assert_eq!(
                (zone.date_ms(date.tomorrow().unwrap()).unwrap() - zone.date_ms(date).unwrap()) / 3_600_000,
                hours
            );
        }
        assert_eq!(csv_cell("=SUM(A1:A2)"), "\"'=SUM(A1:A2)\"");
        assert_eq!(csv_cell("quote\"comma,"), "\"quote\"\"comma,\"");
    }

    #[test]
    fn day_starts_stay_on_their_date_when_clocks_skip_midnight() {
        // Chile and Paraguay have advanced their clocks at midnight; every day must still start on that date.
        for name in ["America/Santiago", "America/Asuncion", "Europe/Paris"] {
            let zone = Zone::named(name).unwrap();
            let mut date = parse_date("2015-01-01").unwrap();
            while date.year() < 2027 {
                let start = zone.date_ms(date).unwrap();
                assert_eq!(zone.format(start, "%Y-%m-%d"), date.to_string(), "{name}");
                assert_ne!(zone.format(start - 1, "%Y-%m-%d"), date.to_string(), "{name}");
                date = date.tomorrow().unwrap();
            }
        }
    }

    #[test]
    fn zones_use_canonical_names_and_abbreviations() {
        assert!(Zone::named("europe/paris").is_err());
        assert!(Zone::named("Not/AZone").is_err());
        let paris = Zone::named("Europe/Paris").unwrap();
        assert_eq!(paris.format(1_782_900_000_000, "%Y-%m-%d %H:%M %Z"), "2026-07-01 12:00 CEST");
        assert_eq!(Zone::Offset(-90).format(1_782_900_000_000, "%Y-%m-%d %H:%M %Z"), "2026-07-01 08:30 UTC");
        let names = time_zone_names();
        assert!(names.iter().any(|n| n == "Europe/Paris") && names.iter().any(|n| n == "UTC"));
        assert!(!names.iter().any(|n| n == "Factory"));
        assert!(names.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn timestamps_parse_strict_rfc3339_and_normalize_to_utc_milliseconds() {
        use crate::util::{iso_ms, parse_rfc3339, utc_format};
        let t = parse_rfc3339("2026-07-01T14:00:00.5+02:00").unwrap();
        assert_eq!(iso_ms(t), "2026-07-01T12:00:00.500Z");
        assert_eq!(iso_ms(parse_rfc3339("2026-07-01T12:00:00Z").unwrap()), "2026-07-01T12:00:00.000Z");
        for bad in ["2026-07-01T12:00Z", "2026-07-01T12:00:00", "2026-07-01T12:00:00Z[UTC]", "2026-07-01", ""] {
            assert!(parse_rfc3339(bad).is_none(), "{bad}");
        }
        // Backup names sort by time, so the fraction must keep a fixed width.
        assert_eq!(utc_format(t, "%Y%m%d-%H%M%S-%N"), "20260701-120000-500000000");
    }
}
