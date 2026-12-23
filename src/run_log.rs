//! Compact, bounded run-history ledger (`$XDG_STATE_HOME/fedora-updater/runs.jsonl`).
//!
//! Records one schema-versioned JSON line per completed update check or apply run
//! (timestamps, per-source backend/status/count/bytes/duration, and DNF repo
//! metadata provenance) without logging per-package lists, `$HOME` paths, or
//! user hook commands. Growth is bounded by both a user-configurable day-based
//! retention policy (default 90 days) and hard file-size / entry-count ceilings.

use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::model::format_bytes;
use crate::presenter::redact_home_path;

pub const RUN_LOG_SCHEMA_VERSION: u32 = 1;
pub const DEFAULT_LOG_RETENTION_DAYS: u32 = 90;
pub const LOG_RETENTION_PRESETS: &[u32] = &[30, 90, 180, 365];
pub const MIN_LOG_RETENTION_DAYS: u32 = 7;
pub const MAX_LOG_RETENTION_DAYS: u32 = 3_650;

/// Hard safety ceilings enforced regardless of day-based retention.
pub const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_LOG_ENTRIES: usize = 4_000;

const APP_STATE_DIR: &str = "fedora-updater";
const RUN_LOG_FILE_NAME: &str = "runs.jsonl";
const SECS_PER_DAY: i64 = 86_400;

fn is_false(b: &bool) -> bool {
    !*b
}

fn default_schema_version() -> u32 {
    RUN_LOG_SCHEMA_VERSION
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunKind {
    Check,
    Apply,
}

impl RunKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Apply => "apply",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceRunStatus {
    Ok,
    Warning,
    Error,
    Skipped,
    Cancelled,
}

impl SourceRunStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Skipped => "skipped",
            Self::Cancelled => "cancelled",
        }
    }
}

/// DNF repository freshness provenance captured during a native check.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct DnfRunMeta {
    pub repos_total: usize,
    pub repos_refreshed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updates_repomd_ts: Option<i64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raced_repos: Vec<String>,
}

/// Compact per-source telemetry recorded inside a [`RunLogEntry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceRunSummary {
    pub source: String,
    pub backend: String,
    pub status: SourceRunStatus,
    pub duration_ms: u64,
    #[serde(default)]
    pub items: usize,
    #[serde(default)]
    pub security: usize,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub retried: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub fallback: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dnf: Option<DnfRunMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// One JSONL record written per completed check or apply run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunLogEntry {
    #[serde(default = "default_schema_version")]
    pub v: u32,
    pub ts: i64,
    pub app_version: String,
    pub kind: RunKind,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apply_mode: Option<String>,
    #[serde(default)]
    pub sources: Vec<SourceRunSummary>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub needs_reboot: bool,
}

impl RunLogEntry {
    pub fn total_items(&self) -> usize {
        self.sources.iter().map(|s| s.items).sum()
    }

    pub fn total_security(&self) -> usize {
        self.sources.iter().map(|s| s.security).sum()
    }

    pub fn total_bytes(&self) -> u64 {
        self.sources.iter().map(|s| s.bytes).sum()
    }
}

/// Current on-disk footprint and age span of `runs.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RunLogStats {
    pub exists: bool,
    pub entry_count: usize,
    pub file_bytes: u64,
    pub oldest_ts: Option<i64>,
    pub newest_ts: Option<i64>,
    pub oldest_age_days: Option<u32>,
}

/// Preview of what trimming `runs.jsonl` to `retention_days` would remove.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrimAnalysis {
    pub stats: RunLogStats,
    pub retention_days: u32,
    pub cutoff_ts: i64,
    pub expired_entries: usize,
    pub expired_bytes: u64,
    /// Whole days (rounded up) of log history older than `cutoff_ts`.
    pub extra_days: u32,
}

impl TrimAnalysis {
    pub fn has_trimmable_entries(&self) -> bool {
        self.expired_entries > 0
    }
}

/// Outcome of an explicit trim or clear operation.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrimResult {
    pub removed_entries: usize,
    pub removed_bytes: u64,
    pub remaining_entries: usize,
    pub remaining_bytes: u64,
}

/// Clamp/validate a persisted retention day count.
pub fn normalize_retention_days(days: u32) -> u32 {
    if days == 0 {
        DEFAULT_LOG_RETENTION_DAYS
    } else {
        days.clamp(MIN_LOG_RETENTION_DAYS, MAX_LOG_RETENTION_DAYS)
    }
}

/// Human-readable label for a retention preset (`30 days`, `90 days`, `180 days`, `1 year`).
pub fn retention_preset_label(days: u32) -> String {
    match days {
        365 => "1 year".into(),
        1 => "1 day".into(),
        n => format!("{n} days"),
    }
}

/// Resolve the XDG state log file path from explicit environment values.
///
/// Follows the XDG Base Directory Specification:
/// `$XDG_STATE_HOME/fedora-updater/runs.jsonl`, falling back to
/// `$HOME/.local/state/fedora-updater/runs.jsonl`.
pub fn state_log_path_from(
    xdg_state_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(dir) = xdg_state_home.filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(dir)
                .join(APP_STATE_DIR)
                .join(RUN_LOG_FILE_NAME),
        );
    }
    if let Some(home_dir) = home.filter(|v| !v.is_empty()) {
        return Some(
            PathBuf::from(home_dir)
                .join(".local")
                .join("state")
                .join(APP_STATE_DIR)
                .join(RUN_LOG_FILE_NAME),
        );
    }
    None
}

pub fn default_log_path() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_STATE_HOME");
    let home = std::env::var_os("HOME");
    state_log_path_from(xdg.as_deref(), home.as_deref())
}

/// Display path with leading `$HOME` shortened to `~`.
pub fn display_log_path(path: &Path) -> String {
    let home = std::env::var("HOME").ok();
    redact_home_path(&path.display().to_string(), home.as_deref())
}

pub fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Sanitize a diagnostic note so `$HOME` paths are redacted and length stays bounded.
pub fn sanitize_note(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let home = std::env::var("HOME").ok();
    let redacted = match home
        .as_deref()
        .map(|h| h.trim_end_matches('/'))
        .filter(|h| !h.is_empty())
    {
        Some(h) => trimmed.replace(h, "~"),
        None => trimmed.to_string(),
    };
    let single_line = redacted
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
    if single_line.is_empty() {
        return None;
    }
    const MAX_CHARS: usize = 220;
    if single_line.chars().count() <= MAX_CHARS {
        Some(single_line)
    } else {
        let mut s: String = single_line.chars().take(MAX_CHARS - 1).collect();
        s.push('…');
        Some(s)
    }
}

/// Format a Unix epoch second timestamp in UTC (`YYYY-MM-DD HH:MM UTC`) without external crates.
pub fn format_unix_utc(ts: i64) -> String {
    let days = ts.div_euclid(SECS_PER_DAY);
    let secs_of_day = ts.rem_euclid(SECS_PER_DAY);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

#[derive(Debug, Clone)]
struct ParsedLine {
    entry: RunLogEntry,
    raw_bytes: u64,
}

fn read_parsed_lines(path: &Path) -> (bool, u64, Vec<ParsedLine>) {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return (false, 0, Vec::new()),
    };
    let file_bytes = meta.len();
    let Ok(raw) = fs::read_to_string(path) else {
        return (true, file_bytes, Vec::new());
    };
    let mut parsed = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(entry) = serde_json::from_str::<RunLogEntry>(trimmed) {
            parsed.push(ParsedLine {
                entry,
                raw_bytes: (line.len() as u64) + 1,
            });
        }
    }
    (true, file_bytes, parsed)
}

fn serialize_line(entry: &RunLogEntry) -> io::Result<String> {
    let mut s = serde_json::to_string(entry)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    s.push('\n');
    Ok(s)
}

fn write_lines_atomic(path: &Path, lines: &[String]) -> io::Result<u64> {
    if lines.is_empty() {
        match fs::remove_file(path) {
            Ok(()) => return Ok(0),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err),
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let total_bytes: usize = lines.iter().map(String::len).sum();
    let mut payload = String::with_capacity(total_bytes);
    for line in lines {
        payload.push_str(line);
    }

    let tmp_name = format!("{RUN_LOG_FILE_NAME}.tmp.{}", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);
    if let Err(err) = fs::write(&tmp_path, payload.as_bytes()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(payload.len() as u64)
}

fn enforce_caps(
    entries: &mut Vec<RunLogEntry>,
    max_entries: usize,
    max_bytes: u64,
) -> io::Result<Vec<String>> {
    if entries.len() > max_entries {
        let drop_n = entries.len() - max_entries;
        entries.drain(0..drop_n);
    }
    let mut serialized: Vec<String> = Vec::with_capacity(entries.len());
    let mut total_bytes: u64 = 0;
    for entry in entries.iter() {
        let line = serialize_line(entry)?;
        total_bytes = total_bytes.saturating_add(line.len() as u64);
        serialized.push(line);
    }
    if total_bytes > max_bytes && serialized.len() > 1 {
        let mut drop_n = 0usize;
        while total_bytes > max_bytes && serialized.len() - drop_n > 1 {
            total_bytes = total_bytes.saturating_sub(serialized[drop_n].len() as u64);
            drop_n += 1;
        }
        if drop_n > 0 {
            serialized.drain(0..drop_n);
            entries.drain(0..drop_n);
        }
    }
    Ok(serialized)
}

fn cutoff_for_days(now_ts: i64, retention_days: u32) -> i64 {
    let days = i64::from(normalize_retention_days(retention_days));
    now_ts.saturating_sub(days.saturating_mul(SECS_PER_DAY))
}

/// Inspect `runs.jsonl` and report both current footprint and what trimming to
/// `retention_days` would reclaim.
pub fn inspect_log(path: &Path, retention_days: u32, now_ts: i64) -> TrimAnalysis {
    let retention_days = normalize_retention_days(retention_days);
    let cutoff_ts = cutoff_for_days(now_ts, retention_days);
    let (exists, file_bytes, parsed) = read_parsed_lines(path);

    let oldest_ts = parsed.iter().map(|p| p.entry.ts).min();
    let newest_ts = parsed.iter().map(|p| p.entry.ts).max();
    let oldest_age_days = oldest_ts.map(|ts| {
        let delta = now_ts.saturating_sub(ts).max(0);
        (delta / SECS_PER_DAY) as u32
    });

    let mut expired_entries = 0usize;
    let mut expired_bytes = 0u64;
    let mut oldest_expired_ts: Option<i64> = None;
    for item in &parsed {
        if item.entry.ts < cutoff_ts {
            expired_entries += 1;
            expired_bytes = expired_bytes.saturating_add(item.raw_bytes);
            oldest_expired_ts = Some(match oldest_expired_ts {
                Some(prev) => prev.min(item.entry.ts),
                None => item.entry.ts,
            });
        }
    }

    let extra_days = match oldest_expired_ts {
        Some(oldest) if oldest < cutoff_ts => {
            let extra_secs = cutoff_ts.saturating_sub(oldest);
            ((extra_secs + SECS_PER_DAY - 1) / SECS_PER_DAY).max(1) as u32
        }
        _ => 0,
    };

    TrimAnalysis {
        stats: RunLogStats {
            exists,
            entry_count: parsed.len(),
            file_bytes,
            oldest_ts,
            newest_ts,
            oldest_age_days,
        },
        retention_days,
        cutoff_ts,
        expired_entries,
        expired_bytes,
        extra_days,
    }
}

/// Append `entry` and automatically prune entries outside `retention_days` or
/// hard safety caps.
///
/// When `preserve_before_ts` is `Some(floor)` (because the user lowered
/// retention and explicitly chose "Keep for Now"), entries strictly older than
/// `floor` are preserved until the user explicitly trims or clears the log,
/// while newer entries continue aging out normally at `retention_days` (and
/// hard safety ceilings remain enforced).
pub fn append_and_maintain(
    path: &Path,
    entry: &RunLogEntry,
    retention_days: u32,
    preserve_before_ts: Option<i64>,
    now_ts: i64,
) -> io::Result<()> {
    append_and_maintain_with_caps(
        path,
        entry,
        retention_days,
        preserve_before_ts,
        now_ts,
        MAX_LOG_ENTRIES,
        MAX_LOG_BYTES,
    )
}

fn append_and_maintain_with_caps(
    path: &Path,
    entry: &RunLogEntry,
    retention_days: u32,
    preserve_before_ts: Option<i64>,
    now_ts: i64,
    max_entries: usize,
    max_bytes: u64,
) -> io::Result<()> {
    let cutoff = cutoff_for_days(now_ts, retention_days);
    let new_line = serialize_line(entry)?;
    let (exists, file_bytes, parsed) = read_parsed_lines(path);

    let should_keep = |ts: i64| -> bool {
        if ts >= cutoff {
            return true;
        }
        // Preserve explicitly-kept older history when the user declined an immediate trim.
        preserve_before_ts.is_some_and(|floor| ts < floor)
    };

    let needs_prune = parsed.iter().any(|p| !should_keep(p.entry.ts))
        || parsed.len() + 1 > max_entries
        || file_bytes.saturating_add(new_line.len() as u64) > max_bytes;

    if exists && !needs_prune {
        let mut file = OpenOptions::new().create(true).append(true).open(path)?;
        file.write_all(new_line.as_bytes())?;
        return Ok(());
    }

    let mut entries: Vec<RunLogEntry> = parsed
        .into_iter()
        .filter(|p| should_keep(p.entry.ts))
        .map(|p| p.entry)
        .collect();
    entries.push(entry.clone());

    let serialized = enforce_caps(&mut entries, max_entries, max_bytes)?;
    write_lines_atomic(path, &serialized)?;
    Ok(())
}

/// Immediately trim `runs.jsonl` down to entries within `retention_days` (and
/// hard safety caps), atomically replacing the file.
pub fn trim_to_retention(path: &Path, retention_days: u32, now_ts: i64) -> io::Result<TrimResult> {
    let cutoff = cutoff_for_days(now_ts, retention_days);
    let (exists, before_bytes, parsed) = read_parsed_lines(path);
    if !exists {
        return Ok(TrimResult::default());
    }

    let before_count = parsed.len();
    let mut surviving: Vec<RunLogEntry> = parsed
        .into_iter()
        .filter(|p| p.entry.ts >= cutoff)
        .map(|p| p.entry)
        .collect();
    let serialized = enforce_caps(&mut surviving, MAX_LOG_ENTRIES, MAX_LOG_BYTES)?;
    let remaining_bytes = write_lines_atomic(path, &serialized)?;
    let remaining_entries = serialized.len();

    Ok(TrimResult {
        removed_entries: before_count.saturating_sub(remaining_entries),
        removed_bytes: before_bytes.saturating_sub(remaining_bytes),
        remaining_entries,
        remaining_bytes,
    })
}

/// Remove `runs.jsonl` completely, returning how many entries and bytes were cleared.
pub fn clear_log(path: &Path) -> io::Result<TrimResult> {
    let (exists, before_bytes, parsed) = read_parsed_lines(path);
    if !exists {
        return Ok(TrimResult::default());
    }
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    Ok(TrimResult {
        removed_entries: parsed.len(),
        removed_bytes: before_bytes,
        remaining_entries: 0,
        remaining_bytes: 0,
    })
}

/// Read the `limit` most recent entries (newest first) for issue diagnostics.
pub fn read_recent_runs(path: &Path, limit: usize) -> Vec<RunLogEntry> {
    if limit == 0 {
        return Vec::new();
    }
    let (_, _, parsed) = read_parsed_lines(path);
    parsed
        .into_iter()
        .rev()
        .take(limit)
        .map(|p| p.entry)
        .collect()
}

/// Concise status line for the Preferences "Run Log File" row.
pub fn format_log_status_subtitle(
    display_path: &str,
    analysis: &TrimAnalysis,
    enabled: bool,
) -> String {
    let stats = &analysis.stats;
    let usage = if !stats.exists || stats.entry_count == 0 {
        if enabled {
            "No runs saved yet (0 B)".to_string()
        } else {
            "Logging disabled · No runs saved (0 B)".to_string()
        }
    } else {
        let noun = if stats.entry_count == 1 {
            "run"
        } else {
            "runs"
        };
        let size = format_bytes(stats.file_bytes);
        let age = match stats.oldest_age_days {
            Some(0) => "oldest today".to_string(),
            Some(1) => "oldest 1 day ago".to_string(),
            Some(d) => format!("oldest {d} days ago"),
            None => String::new(),
        };
        let mut parts = Vec::new();
        if !enabled {
            parts.push("Paused".to_string());
        }
        parts.push(format!("{} {noun}", stats.entry_count));
        parts.push(size);
        if !age.is_empty() {
            parts.push(age);
        }
        if analysis.expired_entries > 0 {
            let day_noun = if analysis.extra_days == 1 {
                "day"
            } else {
                "days"
            };
            parts.push(format!(
                "{} extra {day_noun} beyond {}-day limit",
                analysis.extra_days, analysis.retention_days
            ));
        }
        parts.join(" · ")
    };
    format!("{display_path}\n{usage}")
}

/// Confirmation body shown when lowering retention finds older entries in `runs.jsonl`.
pub fn format_trim_dialog_body(display_path: &str, analysis: &TrimAnalysis) -> String {
    let entry_noun = if analysis.expired_entries == 1 {
        "entry"
    } else {
        "entries"
    };
    let day_noun = if analysis.extra_days == 1 {
        "day"
    } else {
        "days"
    };
    let size = format_bytes(analysis.expired_bytes);
    let limit = retention_preset_label(analysis.retention_days);
    format!(
        "{display_path} contains {} older {entry_noun} spanning {} extra {day_noun} beyond the new {limit} limit ({size}).\n\nTrim those older entries now?",
        analysis.expired_entries, analysis.extra_days
    )
}

/// Confirmation body shown when clicking Clear on the Run Log File row.
pub fn format_clear_dialog_body(display_path: &str, stats: &RunLogStats) -> String {
    let noun = if stats.entry_count == 1 {
        "entry"
    } else {
        "entries"
    };
    let size = format_bytes(stats.file_bytes);
    format!(
        "This will remove {} saved {noun} ({size}) from {display_path}. Future runs will still be logged while Run History Log is enabled.",
        stats.entry_count
    )
}

/// Format the last 1–2 runs as a compact Markdown subsection for "Report an Issue".
pub fn format_recent_runs_markdown(runs: &[RunLogEntry]) -> Option<String> {
    if runs.is_empty() {
        return None;
    }
    let mut lines = vec!["### Recent Runs".to_string()];
    for run in runs {
        let when = format_unix_utc(run.ts);
        let secs = run.duration_ms as f64 / 1000.0;
        let kind_label = match (&run.kind, run.apply_mode.as_deref()) {
            (RunKind::Apply, Some(mode)) => format!("apply/{mode}"),
            _ => run.kind.label().to_string(),
        };
        let total_items = run.total_items();
        let total_sec = run.total_security();
        let total_bytes = run.total_bytes();

        let mut summary_parts = vec![format!("{total_items} items")];
        if total_sec > 0 {
            summary_parts.push(format!("{total_sec} security"));
        }
        if total_bytes > 0 {
            summary_parts.push(format_bytes(total_bytes));
        }
        if run.needs_reboot {
            summary_parts.push("reboot required".into());
        }

        lines.push(format!(
            "- **{when}** · `{kind_label}` ({secs:.1}s) — {}",
            summary_parts.join(", ")
        ));

        let mut source_bits = Vec::new();
        for src in &run.sources {
            let mut flags = Vec::new();
            if src.fallback {
                flags.push("fallback");
            }
            if src.retried {
                flags.push("retried");
            }
            if src.status != SourceRunStatus::Ok {
                flags.push(src.status.label());
            }
            let flag_str = if flags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", flags.join(","))
            };
            let dnf_extra = src
                .dnf
                .as_ref()
                .and_then(|d| d.updates_repomd_ts)
                .map(|ts| format!(" updates_rev={}", format_unix_utc(ts)))
                .unwrap_or_default();
            let size_extra = if src.bytes > 0 {
                format!(" {}", format_bytes(src.bytes))
            } else {
                String::new()
            };
            source_bits.push(format!(
                "{}({}: {}{size_extra}{dnf_extra}{flag_str})",
                src.source, src.backend, src.items
            ));
        }
        if !source_bits.is_empty() {
            lines.push(format!("  - {}", source_bits.join(" · ")));
        }
    }
    Some(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn sample_entry(ts: i64, kind: RunKind, items: usize) -> RunLogEntry {
        RunLogEntry {
            v: RUN_LOG_SCHEMA_VERSION,
            ts,
            app_version: "0.6.1".into(),
            kind,
            duration_ms: 4_200,
            apply_mode: (kind == RunKind::Apply).then(|| "live".into()),
            sources: vec![SourceRunSummary {
                source: "dnf".into(),
                backend: "dnf5daemon".into(),
                status: SourceRunStatus::Ok,
                duration_ms: 2_800,
                items,
                security: items.min(3),
                bytes: (items as u64) * 1_000_000,
                retried: false,
                fallback: false,
                dnf: Some(DnfRunMeta {
                    repos_total: 13,
                    repos_refreshed: 2,
                    updates_repomd_ts: Some(ts - 3600),
                    raced_repos: Vec::new(),
                }),
                note: None,
            }],
            needs_reboot: false,
        }
    }

    #[test]
    fn xdg_state_path_resolution_honors_xdg_then_home_fallback() {
        assert_eq!(
            state_log_path_from(Some(OsStr::new("/tmp/state")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/tmp/state/fedora-updater/runs.jsonl"))
        );
        assert_eq!(
            state_log_path_from(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from(
                "/home/u/.local/state/fedora-updater/runs.jsonl"
            ))
        );
        assert_eq!(
            state_log_path_from(None, Some(OsStr::new("/home/u"))),
            Some(PathBuf::from(
                "/home/u/.local/state/fedora-updater/runs.jsonl"
            ))
        );
        assert_eq!(state_log_path_from(None, None), None);
    }

    #[test]
    fn format_unix_utc_handles_known_dates() {
        assert_eq!(format_unix_utc(0), "1970-01-01 00:00 UTC");
        // 2026-12-08 01:23:55 UTC
        assert_eq!(format_unix_utc(1_796_693_035), "2026-12-08 01:23 UTC");
    }

    #[test]
    fn append_auto_prunes_entries_older_than_retention_window() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("runs.jsonl");
        let now = 1_800_000_000i64;
        let old_ts = now - 120 * SECS_PER_DAY;
        let recent_ts = now - 10 * SECS_PER_DAY;

        append_and_maintain(
            &path,
            &sample_entry(old_ts, RunKind::Check, 5),
            365,
            None,
            old_ts,
        )
        .unwrap();
        append_and_maintain(
            &path,
            &sample_entry(recent_ts, RunKind::Check, 3),
            365,
            None,
            recent_ts,
        )
        .unwrap();

        // New append with 90-day retention prunes the 120-day-old entry automatically.
        append_and_maintain(&path, &sample_entry(now, RunKind::Apply, 3), 90, None, now).unwrap();

        let recent = read_recent_runs(&path, 10);
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].ts, now);
        assert_eq!(recent[1].ts, recent_ts);
    }

    #[test]
    fn preserve_before_ts_respects_keep_for_now_until_explicit_trim() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("runs.jsonl");
        let now = 1_800_000_000i64;
        let very_old = now - 305 * SECS_PER_DAY; // 275 extra days past 30d limit
        let recent = now - 5 * SECS_PER_DAY;

        append_and_maintain(
            &path,
            &sample_entry(very_old, RunKind::Check, 2),
            365,
            None,
            very_old,
        )
        .unwrap();
        append_and_maintain(
            &path,
            &sample_entry(recent, RunKind::Check, 4),
            365,
            None,
            recent,
        )
        .unwrap();

        let analysis = inspect_log(&path, 30, now);
        assert_eq!(analysis.stats.entry_count, 2);
        assert_eq!(analysis.expired_entries, 1);
        assert_eq!(analysis.extra_days, 275);
        assert!(analysis.expired_bytes > 0);

        let dialog = format_trim_dialog_body("~/.local/state/fedora-updater/runs.jsonl", &analysis);
        assert!(dialog.contains("275 extra days"));
        assert!(dialog.contains("30 days"));
        assert!(dialog.contains("runs.jsonl"));

        // User chooses "Keep for Now": preserve_before_ts = Some(analysis.cutoff_ts).
        // Next append must NOT wipe the preserved 305-day-old entry behind their back.
        append_and_maintain(
            &path,
            &sample_entry(now, RunKind::Check, 1),
            30,
            Some(analysis.cutoff_ts),
            now,
        )
        .unwrap();
        assert_eq!(read_recent_runs(&path, 10).len(), 3);

        // Explicit trim chops the preserved older entry cleanly.
        let trimmed = trim_to_retention(&path, 30, now).unwrap();
        assert_eq!(trimmed.removed_entries, 1);
        assert_eq!(trimmed.remaining_entries, 2);
        assert!(trimmed.removed_bytes > 0);
        let after = inspect_log(&path, 30, now);
        assert_eq!(after.expired_entries, 0);
        assert_eq!(after.extra_days, 0);
    }

    #[test]
    fn hard_safety_caps_bound_pathological_growth() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("runs.jsonl");
        let now = 1_800_000_000i64;
        for i in 0..12 {
            append_and_maintain_with_caps(
                &path,
                &sample_entry(now + i, RunKind::Check, i as usize),
                90,
                None,
                now + i,
                5,
                MAX_LOG_BYTES,
            )
            .unwrap();
        }
        let entries = read_recent_runs(&path, 20);
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0].ts, now + 11);
        assert_eq!(entries[4].ts, now + 7);
    }

    #[test]
    fn clear_log_removes_file_and_reports_freed_counts() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("runs.jsonl");
        let now = 1_800_000_000i64;
        append_and_maintain(&path, &sample_entry(now, RunKind::Check, 8), 90, None, now).unwrap();
        assert!(path.exists());

        let cleared = clear_log(&path).unwrap();
        assert_eq!(cleared.removed_entries, 1);
        assert!(cleared.removed_bytes > 0);
        assert_eq!(cleared.remaining_entries, 0);
        assert!(!path.exists());
    }

    #[test]
    fn corrupt_lines_are_skipped_without_losing_valid_entries() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("runs.jsonl");
        let now = 1_800_000_000i64;
        let good = serialize_line(&sample_entry(now, RunKind::Check, 7)).unwrap();
        fs::write(&path, format!("{{not json\n{good}\n\n")).unwrap();

        let analysis = inspect_log(&path, 90, now);
        assert_eq!(analysis.stats.entry_count, 1);
        assert_eq!(read_recent_runs(&path, 5).len(), 1);
    }

    #[test]
    fn recent_runs_markdown_formats_concise_triage_summary() {
        let now = 1_796_693_035i64;
        let md = format_recent_runs_markdown(&[sample_entry(now, RunKind::Check, 80)]).unwrap();
        assert!(md.contains("### Recent Runs"));
        assert!(md.contains("2026-12-08 01:23 UTC"));
        assert!(md.contains("`check`"));
        assert!(md.contains("80 items"));
        assert!(md.contains("dnf(dnf5daemon: 80"));
        assert!(md.contains("updates_rev="));
    }
}
