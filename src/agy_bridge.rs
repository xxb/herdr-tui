//! Opt-in local snapshot bridge for Antigravity CLI's official `title` / `statusLine`
//! customization hooks.
//!
//! Strictly complies with Agent ToS & Privacy invariants:
//! - Uses only Antigravity CLI's officially documented `title` / `statusLine` hook stdin JSON.
//! - Zero network calls, zero credential/keyring access, zero undocumented endpoints.
//! - Persists only minimal non-PII numeric/status telemetry (`0600`, atomic rename) under
//!   `$XDG_CACHE_HOME/herdr-tui/agy-bridge/`; never writes emails, paths, titles, or transcripts.
//! - Never modifies `~/.gemini/antigravity-cli/settings.json` unless the user explicitly runs
//!   `hct agy-bridge install` or `hct agy-bridge uninstall`.

use crate::usage::{
    format_duration_short, now_unix_secs, parse_utc_iso8601_secs, AgySessionHint, ContextUsage,
    QuotaMetric,
};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SCHEMA_VERSION: u32 = 1;

/// Maximum age for per-terminal / per-conversation snapshots (6 hours).
pub const BRIDGE_SESSION_MAX_AGE_SECS: u64 = 6 * 3_600;
/// Maximum age for account-wide quota snapshots (15 minutes).
pub const BRIDGE_QUOTA_MAX_AGE_SECS: u64 = 15 * 60;
/// Grace window after all quota bucket resets pass before treating quota as stale.
const QUOTA_RESET_GRACE_SECS: u64 = 60;
/// Prune stale `term-*.json` and `conv-*.json` files older than 24 hours.
const STALE_FILE_PRUNE_AGE_SECS: u64 = 24 * 3_600;
/// Cap stdin read size so malformed input cannot allocate unbounded memory.
const MAX_STDIN_BYTES: u64 = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgyBridgeContext {
    pub tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_percentage: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgyBridgeQuotaBucket {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_fraction: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_amount: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgyBridgeSnapshot {
    pub schema_version: u32,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<AgyBridgeContext>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub quota: Vec<AgyBridgeQuotaBucket>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct AgyBridgeQuotaFile {
    schema_version: u32,
    updated_at: u64,
    #[serde(default)]
    quota: Vec<AgyBridgeQuotaBucket>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct BridgeReadResult {
    /// Authoritative remaining quota metrics from a fresh bridge snapshot, if available.
    pub metrics: Option<Vec<QuotaMetric>>,
    /// Whether a fresh per-terminal or per-conversation snapshot matched this tab.
    pub session_matched: bool,
    /// Exact context usage from the matched snapshot (`None` when matched on a fresh empty turn).
    pub context: Option<ContextUsage>,
    /// Exact conversation ID from the matched snapshot.
    pub conversation_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallStatus {
    Installed { command: String, enabled: bool },
    NotInstalled,
    OtherTitleCommand { command: String, enabled: bool },
}

pub fn default_bridge_cache_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|s| !s.is_empty())
                .map(|h| PathBuf::from(h).join(".cache"))
        })
        .map(|base| base.join("herdr-tui").join("agy-bridge"))
}

pub fn default_agy_settings_path() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .map(|h| PathBuf::from(h).join(".gemini/antigravity-cli/settings.json"))
}

pub fn resolve_bridge_session_scope<F: Fn(&str) -> Option<String>>(env_get: F) -> String {
    if let Some(session) = env_get("HC_SESSION")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        return session;
    }
    if let Some(sock) = env_get("HC_TERMINAL_SOCKET") {
        if let Some(stem) = Path::new(sock.trim())
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return stem.to_string();
        }
    }
    "default".to_string()
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

fn sanitize_key_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(64));
    let mut changed = false;
    for ch in raw.chars() {
        if out.len() >= 64 {
            changed = true;
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
            changed = true;
        }
    }
    if out.is_empty() {
        changed = true;
    }
    if changed {
        let suffix = fnv1a_64(raw.as_bytes());
        if out.is_empty() {
            format!("{suffix:016x}")
        } else {
            format!("{out}_{suffix:08x}")
        }
    } else {
        out
    }
}

fn terminal_snapshot_path(dir: &Path, session_scope: &str, terminal_id: &str) -> PathBuf {
    let s = sanitize_key_component(session_scope);
    let t = sanitize_key_component(terminal_id);
    dir.join(format!("term-{s}__{t}.json"))
}

fn conversation_snapshot_path(dir: &Path, conversation_id: &str) -> PathBuf {
    let c = sanitize_key_component(conversation_id);
    dir.join(format!("conv-{c}.json"))
}

fn quota_snapshot_path(dir: &Path) -> PathBuf {
    dir.join("quota.json")
}

/// Extract non-PII numeric/status snapshot and an optional transient plain-text window title
/// from Antigravity CLI's documented `title` / `statusLine` stdin JSON.
pub fn parse_agy_payload(raw: &str, now_secs: u64) -> Option<(AgyBridgeSnapshot, String)> {
    let val: Value = serde_json::from_str(raw.trim()).ok()?;
    let obj = val.as_object()?;

    let conversation_id = obj
        .get("conversation_id")
        .or_else(|| obj.get("session_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let agent_state = obj
        .get("agent_state")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let context = obj
        .get("context_window")
        .and_then(Value::as_object)
        .and_then(parse_context_window);

    let quota = obj
        .get("quota")
        .and_then(Value::as_object)
        .map(|m| parse_quota_buckets(m, now_secs))
        .unwrap_or_default();

    let title = format_plain_window_title(obj);

    Some((
        AgyBridgeSnapshot {
            schema_version: SCHEMA_VERSION,
            updated_at: now_secs,
            conversation_id,
            agent_state,
            context,
            quota,
        },
        title,
    ))
}

fn parse_context_window(cw: &Map<String, Value>) -> Option<AgyBridgeContext> {
    let window = cw
        .get("context_window_size")
        .and_then(Value::as_u64)
        .filter(|&w| w > 0);
    let used_percentage = cw
        .get("used_percentage")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v >= 0.0);

    let current_usage_tokens = cw
        .get("current_usage")
        .and_then(Value::as_object)
        .map(|cu| {
            let input = cu.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
            let output = cu.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
            let cache_create = cu
                .get("cache_creation_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cache_read = cu
                .get("cache_read_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            input
                .saturating_add(output)
                .saturating_add(cache_create)
                .saturating_add(cache_read)
        })
        .filter(|&t| t > 0);

    let total_tokens = {
        let tin = cw
            .get("total_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let tout = cw
            .get("total_output_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let sum = tin.saturating_add(tout);
        (sum > 0).then_some(sum)
    };

    let tokens = match (used_percentage, window) {
        (Some(pct), Some(win)) => ((pct / 100.0) * (win as f64)).round().max(0.0) as u64,
        _ => current_usage_tokens.or(total_tokens)?,
    };

    if used_percentage.is_none() && tokens == 0 {
        return None;
    }

    Some(AgyBridgeContext {
        tokens,
        window,
        used_percentage,
    })
}

fn parse_quota_buckets(map: &Map<String, Value>, now_secs: u64) -> Vec<AgyBridgeQuotaBucket> {
    let mut out = Vec::new();
    for (id, entry) in map {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if obj.get("disabled").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let remaining_fraction = obj
            .get("remaining_fraction")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .map(|v| v.clamp(0.0, 1.0));
        let remaining_amount = obj
            .get("remaining_amount")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0);
        if remaining_fraction.is_none() && remaining_amount.is_none() {
            continue;
        }
        let reset_at = obj
            .get("reset_time")
            .and_then(Value::as_str)
            .and_then(parse_utc_iso8601_secs)
            .or_else(|| {
                obj.get("reset_in_seconds")
                    .and_then(|v| {
                        v.as_u64().or_else(|| {
                            v.as_f64()
                                .filter(|f| f.is_finite() && *f >= 0.0)
                                .map(|f| f.round() as u64)
                        })
                    })
                    .filter(|&s| s > 0)
                    .map(|s| now_secs.saturating_add(s))
            });
        out.push(AgyBridgeQuotaBucket {
            id: id.clone(),
            remaining_fraction,
            remaining_amount,
            reset_at,
        });
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out
}

fn sanitize_single_line_title(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    if cleaned.chars().count() <= max_chars {
        cleaned
    } else {
        cleaned
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect::<String>()
            + "…"
    }
}

fn format_plain_window_title(obj: &Map<String, Value>) -> String {
    if let Some(title) = obj
        .get("conversation_title")
        .and_then(Value::as_str)
        .map(|s| sanitize_single_line_title(s, 48))
        .filter(|s| !s.is_empty())
    {
        return title;
    }
    let dir = obj
        .get("workspace")
        .and_then(Value::as_object)
        .and_then(|ws| ws.get("current_dir"))
        .and_then(Value::as_str)
        .or_else(|| obj.get("cwd").and_then(Value::as_str))
        .and_then(|p| Path::new(p).file_name().and_then(|n| n.to_str()))
        .map(|s| sanitize_single_line_title(s, 48))
        .filter(|s| !s.is_empty());
    dir.unwrap_or_else(|| "agy".to_string())
}

fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    ensure_private_dir(parent)?;
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_name = format!(".tmp-{}-{nanos}.json", std::process::id());
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

fn prune_stale_snapshots(dir: &Path, now_secs: u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let cutoff =
        UNIX_EPOCH + Duration::from_secs(now_secs.saturating_sub(STALE_FILE_PRUNE_AGE_SECS));
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !((name_str.starts_with("term-") || name_str.starts_with("conv-"))
            && name_str.ends_with(".json"))
        {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if let Ok(mtime) = meta.modified() {
            if mtime < cutoff {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

pub fn write_ingested_snapshot(
    cache_dir: &Path,
    session_scope: &str,
    terminal_id: Option<&str>,
    snap: &AgyBridgeSnapshot,
) -> io::Result<()> {
    if let Some(tid) = terminal_id.map(str::trim).filter(|s| !s.is_empty()) {
        let path = terminal_snapshot_path(cache_dir, session_scope, tid);
        write_json_atomic(&path, snap)?;
    }
    if let Some(cid) = snap.conversation_id.as_deref() {
        let path = conversation_snapshot_path(cache_dir, cid);
        write_json_atomic(&path, snap)?;
    }
    if !snap.quota.is_empty() {
        let quota_file = AgyBridgeQuotaFile {
            schema_version: SCHEMA_VERSION,
            updated_at: snap.updated_at,
            quota: snap.quota.clone(),
        };
        write_json_atomic(&quota_snapshot_path(cache_dir), &quota_file)?;
    }
    prune_stale_snapshots(cache_dir, snap.updated_at);
    Ok(())
}

fn compact_bucket_label(id: &str) -> String {
    let lower = id.to_ascii_lowercase();
    if lower.contains("5h") {
        "5h".to_string()
    } else if lower.contains("daily") || lower.contains("day") || lower.contains("24h") {
        "今日".to_string()
    } else if lower.contains("week") || lower.contains("7d") {
        "7d".to_string()
    } else if lower.contains("month") || lower.contains("30d") {
        "30d".to_string()
    } else {
        short_bucket_id(id)
    }
}

fn short_bucket_id(id: &str) -> String {
    let trimmed = id
        .strip_prefix("antigravity-")
        .or_else(|| id.strip_prefix("gemini-"))
        .unwrap_or(id);
    if trimmed.chars().count() <= 16 {
        trimmed.to_string()
    } else {
        trimmed.chars().take(16).collect()
    }
}

fn fresh_quota_buckets(
    buckets: &[AgyBridgeQuotaBucket],
    updated_at: u64,
    now_secs: u64,
) -> Vec<AgyBridgeQuotaBucket> {
    if buckets.is_empty() || now_secs.saturating_sub(updated_at) > BRIDGE_QUOTA_MAX_AGE_SECS {
        return Vec::new();
    }
    buckets
        .iter()
        .filter(|b| {
            !b.reset_at
                .is_some_and(|r| now_secs > r.saturating_add(QUOTA_RESET_GRACE_SECS))
        })
        .cloned()
        .collect()
}

fn buckets_to_quota_metrics(buckets: &[AgyBridgeQuotaBucket], now_secs: u64) -> Vec<QuotaMetric> {
    let mut label_counts: HashMap<String, usize> = HashMap::new();
    let base_labels: Vec<String> = buckets
        .iter()
        .map(|b| {
            let l = compact_bucket_label(&b.id);
            *label_counts.entry(l.clone()).or_insert(0) += 1;
            l
        })
        .collect();

    let mut out = Vec::with_capacity(buckets.len());
    for (bucket, base_label) in buckets.iter().zip(base_labels) {
        let window_label = if label_counts.get(&base_label).copied().unwrap_or(0) > 1 {
            short_bucket_id(&bucket.id)
        } else {
            base_label
        };
        let detail = bucket
            .reset_at
            .and_then(|r| (r > now_secs).then(|| format_duration_short(r - now_secs)));
        if let Some(frac) = bucket.remaining_fraction {
            out.push(QuotaMetric {
                window_label,
                remaining_percent: (frac * 100.0).clamp(0.0, 100.0),
                value_text: None,
                detail,
            });
        } else if let Some(amt) = bucket.remaining_amount {
            let val = if (amt - amt.round()).abs() < 0.05 {
                format!("{}", amt.round() as u64)
            } else {
                format!("{amt:.1}")
            };
            out.push(QuotaMetric::usage(window_label, val, detail));
        }
    }
    out
}

fn read_snapshot_file(path: &Path) -> Option<AgyBridgeSnapshot> {
    let text = fs::read_to_string(path).ok()?;
    let snap: AgyBridgeSnapshot = serde_json::from_str(&text).ok()?;
    (snap.schema_version == SCHEMA_VERSION).then_some(snap)
}

fn read_quota_file(path: &Path) -> Option<AgyBridgeQuotaFile> {
    let text = fs::read_to_string(path).ok()?;
    let qf: AgyBridgeQuotaFile = serde_json::from_str(&text).ok()?;
    (qf.schema_version == SCHEMA_VERSION).then_some(qf)
}

/// Read fresh bridge snapshots for the focused Antigravity tab, if available.
pub fn read_antigravity_bridge_state(
    cache_dir: &Path,
    now_secs: u64,
    hint: Option<&AgySessionHint>,
) -> BridgeReadResult {
    if !cache_dir.is_dir() {
        return BridgeReadResult::default();
    }

    let mut matched: Option<AgyBridgeSnapshot> = None;

    if let Some(h) = hint {
        let scope = h.session_scope.as_deref().unwrap_or("default");
        if let Some(tid) = h
            .terminal_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(snap) = read_snapshot_file(&terminal_snapshot_path(cache_dir, scope, tid)) {
                if now_secs.saturating_sub(snap.updated_at) <= BRIDGE_SESSION_MAX_AGE_SECS {
                    matched = Some(snap);
                }
            }
        }
        if matched.is_none() {
            for cid in [h.conversation_id.as_deref(), h.pinned_session_id.as_deref()]
                .into_iter()
                .flatten()
            {
                let cid = cid.trim();
                if cid.is_empty() {
                    continue;
                }
                if let Some(snap) = read_snapshot_file(&conversation_snapshot_path(cache_dir, cid))
                {
                    if now_secs.saturating_sub(snap.updated_at) <= BRIDGE_SESSION_MAX_AGE_SECS {
                        matched = Some(snap);
                        break;
                    }
                }
            }
        }
    }

    let mut result = BridgeReadResult::default();
    let mut best_quota: Option<(u64, Vec<QuotaMetric>)> = None;

    if let Some(snap) = matched {
        result.session_matched = true;
        result.conversation_id = snap.conversation_id.clone();
        result.context = snap.context.as_ref().map(|c| ContextUsage {
            tokens: c.tokens,
            window: c.window,
        });
        let fresh = fresh_quota_buckets(&snap.quota, snap.updated_at, now_secs);
        let metrics = buckets_to_quota_metrics(&fresh, now_secs);
        if !metrics.is_empty() {
            best_quota = Some((snap.updated_at, metrics));
        }
    }

    if let Some(qf) = read_quota_file(&quota_snapshot_path(cache_dir)) {
        let fresh = fresh_quota_buckets(&qf.quota, qf.updated_at, now_secs);
        let metrics = buckets_to_quota_metrics(&fresh, now_secs);
        if !metrics.is_empty()
            && best_quota
                .as_ref()
                .is_none_or(|(ts, _)| qf.updated_at >= *ts)
        {
            best_quota = Some((qf.updated_at, metrics));
        }
    }

    result.metrics = best_quota.map(|(_, m)| m);
    result
}

fn split_standalone_shell_words(cmd: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = cmd.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => {
                    if let Some(&next) = chars.peek() {
                        if matches!(next, '"' | '\\') {
                            chars.next();
                            current.push(next);
                        } else {
                            current.push('\\');
                        }
                    } else {
                        current.push('\\');
                    }
                }
                '$' | '`' => return None,
                _ => current.push(ch),
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '\\' => {
                if let Some(&next) = chars.peek() {
                    if next.is_whitespace() || matches!(next, '\'' | '"' | '\\') {
                        chars.next();
                        current.push(next);
                    } else {
                        current.push('\\');
                    }
                } else {
                    current.push('\\');
                }
            }
            ';' | '&' | '|' | '\n' | '\r' | '`' | '$' | '>' | '<' | '(' | ')' => return None,
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }

    if in_single || in_double {
        return None;
    }
    if !current.is_empty() {
        words.push(current);
    }
    Some(words)
}

fn is_managed_command(cmd: &str) -> bool {
    let Some(words) = split_standalone_shell_words(cmd.trim()) else {
        return false;
    };
    let is_valid_args = match words.as_slice() {
        [_, sub, action] => sub == "agy-bridge" && action == "ingest",
        [_, sub, action, flag] => sub == "agy-bridge" && action == "ingest" && flag == "--quiet",
        _ => false,
    };
    if !is_valid_args {
        return false;
    }
    let Some(bin_name) = words[0]
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    bin_name == "hct" || bin_name.eq_ignore_ascii_case("hct.exe")
}

fn command_in_path(bin_name: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin_name);
        if candidate.is_file() {
            return true;
        }
    }
    false
}

fn shell_quote_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if raw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+' | ':'))
    {
        raw.into_owned()
    } else {
        format!("'{}'", raw.replace('\'', "'\\''"))
    }
}

pub fn recommended_ingest_command() -> String {
    if command_in_path("hct") {
        return "hct agy-bridge ingest".to_string();
    }
    if let Ok(exe) = std::env::current_exe() {
        return format!("{} agy-bridge ingest", shell_quote_path(&exe));
    }
    "hct agy-bridge ingest".to_string()
}

pub fn inspect_settings_install_status(settings_path: &Path) -> Result<InstallStatus> {
    if !settings_path.exists() {
        return Ok(InstallStatus::NotInstalled);
    }
    let text = fs::read_to_string(settings_path)
        .with_context(|| format!("failed to read {}", settings_path.display()))?;
    let val: Value = serde_json::from_str(&text)
        .with_context(|| format!("invalid JSON in {}", settings_path.display()))?;
    let Some(title) = val.get("title").and_then(Value::as_object) else {
        return Ok(InstallStatus::NotInstalled);
    };
    let cmd = title
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if cmd.is_empty() {
        return Ok(InstallStatus::NotInstalled);
    }
    let enabled = title
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if is_managed_command(cmd) {
        Ok(InstallStatus::Installed {
            command: cmd.to_string(),
            enabled,
        })
    } else {
        Ok(InstallStatus::OtherTitleCommand {
            command: cmd.to_string(),
            enabled,
        })
    }
}

pub fn install_bridge_into_settings(
    settings_path: &Path,
    ingest_command: &str,
    force: bool,
) -> Result<()> {
    let mut root: Map<String, Value> = if settings_path.exists() {
        let text = fs::read_to_string(settings_path)
            .with_context(|| format!("failed to read {}", settings_path.display()))?;
        let val: Value = serde_json::from_str(&text)
            .with_context(|| format!("invalid JSON in {}", settings_path.display()))?;
        val.as_object().cloned().ok_or_else(|| {
            anyhow::anyhow!("{} must contain a JSON object", settings_path.display())
        })?
    } else {
        Map::new()
    };

    if let Some(existing_cmd) = root
        .get("title")
        .and_then(Value::as_object)
        .and_then(|t| t.get("command"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if !is_managed_command(existing_cmd) && !force {
            bail!(
                "Antigravity `title` is already configured with a custom command (`{existing_cmd}`).\n\
                 Refusing to overwrite it. Re-run with `--force` to replace it, or pipe the JSON payload\n\
                 into `hct agy-bridge ingest --quiet` from your existing script."
            );
        }
    }

    let mut title_obj = Map::new();
    title_obj.insert("type".to_string(), Value::String("command".to_string()));
    title_obj.insert(
        "command".to_string(),
        Value::String(ingest_command.to_string()),
    );
    title_obj.insert("enabled".to_string(), Value::Bool(true));
    root.insert("title".to_string(), Value::Object(title_obj));

    let parent = settings_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid settings path"))?;
    fs::create_dir_all(parent)?;
    let pretty = serde_json::to_string_pretty(&Value::Object(root))? + "\n";

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(".settings.tmp-{}-{nanos}.json", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(pretty.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    if let Err(err) = fs::rename(&tmp_path, settings_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

pub fn uninstall_bridge_from_settings(settings_path: &Path) -> Result<bool> {
    if !settings_path.exists() {
        return Ok(false);
    }
    let text = fs::read_to_string(settings_path)
        .with_context(|| format!("failed to read {}", settings_path.display()))?;
    let val: Value = serde_json::from_str(&text)
        .with_context(|| format!("invalid JSON in {}", settings_path.display()))?;
    let mut root = val
        .as_object()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("{} must contain a JSON object", settings_path.display()))?;

    let Some(existing_cmd) = root
        .get("title")
        .and_then(Value::as_object)
        .and_then(|t| t.get("command"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(false);
    };

    if !is_managed_command(existing_cmd) {
        bail!(
            "Antigravity `title` is configured with a non-hct command (`{existing_cmd}`); leaving it untouched."
        );
    }

    root.remove("title");

    let parent = settings_path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("invalid settings path"))?;
    let pretty = serde_json::to_string_pretty(&Value::Object(root))? + "\n";
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(".settings.tmp-{}-{nanos}.json", std::process::id()));
    let write_res = (|| -> io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts.open(&tmp_path)?;
        f.write_all(pretty.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    if let Err(err) = fs::rename(&tmp_path, settings_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(true)
}

/// Entrypoint for `hct agy-bridge ingest [--quiet]`.
/// Always exits cleanly so Antigravity CLI never trips its consecutive-failure breaker.
pub fn run_ingest(quiet: bool) {
    let mut raw = String::new();
    let _ = io::stdin().take(MAX_STDIN_BYTES).read_to_string(&mut raw);
    let now_secs = now_unix_secs();

    let title = if let Some((snap, plain_title)) = parse_agy_payload(&raw, now_secs) {
        if let Some(cache_dir) = default_bridge_cache_dir() {
            let scope = resolve_bridge_session_scope(|k| std::env::var(k).ok());
            let terminal_id = std::env::var("HC_TERMINAL_ID").ok();
            let _ = write_ingested_snapshot(&cache_dir, &scope, terminal_id.as_deref(), &snap);
        }
        plain_title
    } else {
        "agy".to_string()
    };

    if !quiet {
        let _ = writeln!(io::stdout(), "{title}");
    }
}

pub fn run_install(force: bool) -> Result<()> {
    let settings_path = default_agy_settings_path()
        .ok_or_else(|| anyhow::anyhow!("HOME environment variable is not set"))?;
    let cmd = recommended_ingest_command();
    install_bridge_into_settings(&settings_path, &cmd, force)?;
    println!(
        "Installed Antigravity title bridge in {} (`{cmd}`).\n\
         Your existing `statusLine` setting was left untouched.\n\
         Run `hct agy-bridge uninstall` at any time to remove it.",
        settings_path.display()
    );
    Ok(())
}

pub fn run_uninstall() -> Result<()> {
    let settings_path = default_agy_settings_path()
        .ok_or_else(|| anyhow::anyhow!("HOME environment variable is not set"))?;
    let removed = uninstall_bridge_from_settings(&settings_path)?;
    if removed {
        println!(
            "Removed hct Antigravity title bridge from {}.",
            settings_path.display()
        );
    } else {
        println!(
            "No hct Antigravity title bridge found in {}.",
            settings_path.display()
        );
    }
    Ok(())
}

pub fn run_status() -> Result<()> {
    let settings_path = default_agy_settings_path()
        .ok_or_else(|| anyhow::anyhow!("HOME environment variable is not set"))?;
    match inspect_settings_install_status(&settings_path)? {
        InstallStatus::Installed { command, enabled } => {
            println!(
                "Bridge: installed ({}) — `{command}`",
                if enabled { "enabled" } else { "disabled" }
            );
        }
        InstallStatus::NotInstalled => {
            println!("Bridge: not installed (run `hct agy-bridge install` to enable)");
        }
        InstallStatus::OtherTitleCommand { command, enabled } => {
            println!(
                "Bridge: not installed (Antigravity `title` uses another command: `{command}`, {})",
                if enabled { "enabled" } else { "disabled" }
            );
        }
    }

    if let Some(cache_dir) = default_bridge_cache_dir() {
        let now = now_unix_secs();
        if let Some(qf) = read_quota_file(&quota_snapshot_path(&cache_dir)) {
            let age = now.saturating_sub(qf.updated_at);
            let fresh_count = fresh_quota_buckets(&qf.quota, qf.updated_at, now).len();
            println!(
                "Quota snapshot: {}/{} fresh bucket(s), updated {}s ago ({})",
                fresh_count,
                qf.quota.len(),
                age,
                if fresh_count > 0 { "fresh" } else { "stale" }
            );
        } else {
            println!("Quota snapshot: none yet (start or interact with `agy` to populate)");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "herdr-tui-agy-bridge-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_official_agy_payload_without_storing_pii() {
        let raw = r#"{
            "cwd": "/tmp/demo-workspace",
            "conversation_id": "conv-12345678",
            "conversation_title": "Explain factorial",
            "email": "user@example.com",
            "agent_state": "idle",
            "context_window": {
                "total_input_tokens": 88244,
                "total_output_tokens": 61074,
                "context_window_size": 1048576,
                "used_percentage": 14.24,
                "remaining_percentage": 85.76
            },
            "quota": {
                "gemini-weekly": {
                    "remaining_fraction": 0.9378,
                    "reset_time": "2026-07-06T07:50:32Z",
                    "reset_in_seconds": 560580
                },
                "disabled-bucket": {
                    "remaining_fraction": 0.1,
                    "disabled": true
                }
            }
        }"#;
        let now = 1_782_745_252;
        let (snap, title) = parse_agy_payload(raw, now).expect("should parse");
        assert_eq!(title, "Explain factorial");
        assert_eq!(snap.conversation_id.as_deref(), Some("conv-12345678"));
        assert_eq!(snap.agent_state.as_deref(), Some("idle"));
        let ctx = snap.context.as_ref().expect("context");
        assert_eq!(ctx.window, Some(1_048_576));
        assert_eq!(ctx.tokens, 149_317);
        assert_eq!(snap.quota.len(), 1);
        assert_eq!(snap.quota[0].id, "gemini-weekly");
        assert!((snap.quota[0].remaining_fraction.unwrap() - 0.9378).abs() < 1e-6);

        let serialized = serde_json::to_string(&snap).unwrap();
        assert!(!serialized.contains("example.com"));
        assert!(!serialized.contains("demo-workspace"));
        assert!(!serialized.contains("Explain factorial"));
    }

    #[test]
    fn empty_context_before_first_turn_yields_none() {
        let raw = r#"{
            "conversation_id": "conv-new",
            "agent_state": "idle",
            "context_window": {
                "total_input_tokens": 0,
                "total_output_tokens": 0,
                "context_window_size": 1048576,
                "used_percentage": null,
                "current_usage": null
            }
        }"#;
        let (snap, _) = parse_agy_payload(raw, 1000).unwrap();
        assert!(snap.context.is_none());
    }

    #[test]
    fn separates_multiple_tabs_in_same_workspace_and_shares_account_quota() {
        let dir = temp_test_dir("multi-tab");
        let now = 1_780_000_000;

        let tab1_payload = r#"{
            "conversation_id": "conv-tab-1",
            "context_window": { "context_window_size": 1000000, "used_percentage": 12.0 },
            "quota": { "gemini-weekly": { "remaining_fraction": 0.80, "reset_in_seconds": 7200 } }
        }"#;
        let tab2_payload = r#"{
            "conversation_id": "conv-tab-2",
            "context_window": { "context_window_size": 1000000, "used_percentage": 55.0 }
        }"#;

        let (s1, _) = parse_agy_payload(tab1_payload, now).unwrap();
        let (s2, _) = parse_agy_payload(tab2_payload, now + 5).unwrap();
        write_ingested_snapshot(&dir, "default", Some("t1"), &s1).unwrap();
        write_ingested_snapshot(&dir, "default", Some("t2"), &s2).unwrap();

        let h1 = AgySessionHint {
            session_scope: Some("default".to_string()),
            terminal_id: Some("t1".to_string()),
            ..Default::default()
        };
        let h2 = AgySessionHint {
            session_scope: Some("default".to_string()),
            terminal_id: Some("t2".to_string()),
            ..Default::default()
        };

        let r1 = read_antigravity_bridge_state(&dir, now + 10, Some(&h1));
        let r2 = read_antigravity_bridge_state(&dir, now + 10, Some(&h2));

        assert!(r1.session_matched);
        assert_eq!(r1.conversation_id.as_deref(), Some("conv-tab-1"));
        assert_eq!(
            r1.context,
            Some(ContextUsage {
                tokens: 120_000,
                window: Some(1_000_000)
            })
        );
        let m1 = r1.metrics.expect("tab1 quota");
        assert_eq!(m1.len(), 1);
        assert_eq!(m1[0].window_label, "7d");
        assert!((m1[0].remaining_percent - 80.0).abs() < 1e-6);
        assert!(m1[0].value_text.is_none());
        assert_eq!(m1[0].detail.as_deref(), Some("1h59m"));

        assert!(r2.session_matched);
        assert_eq!(r2.conversation_id.as_deref(), Some("conv-tab-2"));
        assert_eq!(
            r2.context,
            Some(ContextUsage {
                tokens: 550_000,
                window: Some(1_000_000)
            })
        );
        // Tab 2 had no quota in its own payload, so it shares the fresh account-wide quota.json
        let m2 = r2.metrics.expect("tab2 shared quota");
        assert_eq!(m2[0].window_label, "7d");
        assert!((m2[0].remaining_percent - 80.0).abs() < 1e-6);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_quota_returns_none_for_graceful_fallback() {
        let dir = temp_test_dir("stale-quota");
        let t0 = 1_780_000_000;
        let payload = r#"{
            "conversation_id": "conv-stale",
            "context_window": { "context_window_size": 1000000, "used_percentage": 20.0 },
            "quota": { "gemini-5h": { "remaining_fraction": 0.50, "reset_in_seconds": 300 } }
        }"#;
        let (snap, _) = parse_agy_payload(payload, t0).unwrap();
        write_ingested_snapshot(&dir, "default", Some("t9"), &snap).unwrap();

        let hint = AgySessionHint {
            session_scope: Some("default".to_string()),
            terminal_id: Some("t9".to_string()),
            ..Default::default()
        };
        // Past BRIDGE_QUOTA_MAX_AGE_SECS
        let res =
            read_antigravity_bridge_state(&dir, t0 + BRIDGE_QUOTA_MAX_AGE_SECS + 5, Some(&hint));
        assert!(res.metrics.is_none());
        // Context is still valid within BRIDGE_SESSION_MAX_AGE_SECS
        assert!(res.session_matched);
        assert!(res.context.is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn install_preserves_statusline_and_refuses_custom_title_without_force() {
        let dir = temp_test_dir("settings");
        let settings = dir.join("settings.json");
        fs::write(
            &settings,
            r#"{"statusLine":{"type":"command","command":"~/.gemini/antigravity-cli/statusline.py"}}"#,
        )
        .unwrap();

        install_bridge_into_settings(&settings, "hct agy-bridge ingest", false).unwrap();
        assert_eq!(
            inspect_settings_install_status(&settings).unwrap(),
            InstallStatus::Installed {
                command: "hct agy-bridge ingest".to_string(),
                enabled: true,
            }
        );

        let saved: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(
            saved["statusLine"]["command"],
            "~/.gemini/antigravity-cli/statusline.py"
        );

        assert!(uninstall_bridge_from_settings(&settings).unwrap());
        assert_eq!(
            inspect_settings_install_status(&settings).unwrap(),
            InstallStatus::NotInstalled
        );
        let after: Value = serde_json::from_str(&fs::read_to_string(&settings).unwrap()).unwrap();
        assert!(after.get("title").is_none());
        assert_eq!(
            after["statusLine"]["command"],
            "~/.gemini/antigravity-cli/statusline.py"
        );

        // Non-hct custom title is protected
        fs::write(
            &settings,
            r#"{"title":{"type":"command","command":"~/my-title.sh","enabled":true}}"#,
        )
        .unwrap();
        assert!(install_bridge_into_settings(&settings, "hct agy-bridge ingest", false).is_err());
        assert!(uninstall_bridge_from_settings(&settings).is_err());
        // Force replaces it
        install_bridge_into_settings(&settings, "hct agy-bridge ingest", true).unwrap();
        assert!(matches!(
            inspect_settings_install_status(&settings).unwrap(),
            InstallStatus::Installed { .. }
        ));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolves_session_scope_from_hc_session_or_socket() {
        assert_eq!(
            resolve_bridge_session_scope(|k| match k {
                "HC_SESSION" => Some("work".to_string()),
                "HC_TERMINAL_SOCKET" => Some("/run/user/1000/herdr-core/default.sock".to_string()),
                _ => None,
            }),
            "work"
        );
        assert_eq!(
            resolve_bridge_session_scope(|k| match k {
                "HC_TERMINAL_SOCKET" => Some("/run/user/1000/herdr-core/duo.sock".to_string()),
                _ => None,
            }),
            "duo"
        );
        assert_eq!(resolve_bridge_session_scope(|_| None), "default");
    }

    #[test]
    fn disambiguates_duplicate_quota_labels() {
        let buckets = vec![
            AgyBridgeQuotaBucket {
                id: "claude-weekly".to_string(),
                remaining_fraction: Some(0.5),
                remaining_amount: None,
                reset_at: None,
            },
            AgyBridgeQuotaBucket {
                id: "gemini-weekly".to_string(),
                remaining_fraction: Some(0.9),
                remaining_amount: None,
                reset_at: None,
            },
        ];
        let metrics = buckets_to_quota_metrics(&buckets, 1000);
        assert_eq!(metrics.len(), 2);
        assert_eq!(metrics[0].window_label, "claude-weekly");
        assert_eq!(metrics[1].window_label, "weekly");
    }

    #[test]
    fn prefers_newer_account_wide_quota_over_older_tab_quota() {
        let dir = temp_test_dir("newest-quota");
        let t0 = 1_780_000_000;

        let tab1_payload = r#"{
            "conversation_id": "conv-1",
            "context_window": { "context_window_size": 1000000, "used_percentage": 15.0 },
            "quota": { "gemini-weekly": { "remaining_fraction": 0.80, "reset_in_seconds": 7200 } }
        }"#;
        let tab2_payload = r#"{
            "conversation_id": "conv-2",
            "context_window": { "context_window_size": 1000000, "used_percentage": 60.0 },
            "quota": { "gemini-weekly": { "remaining_fraction": 0.20, "reset_in_seconds": 7170 } }
        }"#;

        let (s1, _) = parse_agy_payload(tab1_payload, t0).unwrap();
        let (s2, _) = parse_agy_payload(tab2_payload, t0 + 30).unwrap();
        write_ingested_snapshot(&dir, "default", Some("t1"), &s1).unwrap();
        write_ingested_snapshot(&dir, "default", Some("t2"), &s2).unwrap();

        let h1 = AgySessionHint {
            session_scope: Some("default".to_string()),
            terminal_id: Some("t1".to_string()),
            ..Default::default()
        };
        let r1 = read_antigravity_bridge_state(&dir, t0 + 35, Some(&h1));
        assert!(r1.session_matched);
        // Tab 1 retains its own context...
        assert_eq!(
            r1.context,
            Some(ContextUsage {
                tokens: 150_000,
                window: Some(1_000_000)
            })
        );
        // ...while reflecting Tab 2's newer 20% account-wide quota.
        let m1 = r1.metrics.expect("newer account quota");
        assert_eq!(m1.len(), 1);
        assert!((m1[0].remaining_percent - 20.0).abs() < 1e-6);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn excludes_expired_quota_buckets_independently() {
        let dir = temp_test_dir("per-bucket-expiry");
        let t0 = 1_780_000_000;

        let payload = r#"{
            "conversation_id": "conv-mixed",
            "context_window": { "context_window_size": 1000000, "used_percentage": 10.0 },
            "quota": {
                "gemini-5h": { "remaining_fraction": 0.0, "reset_in_seconds": 60 },
                "gemini-weekly": { "remaining_fraction": 0.75, "reset_in_seconds": 86400 }
            }
        }"#;
        let (snap, _) = parse_agy_payload(payload, t0).unwrap();
        write_ingested_snapshot(&dir, "default", Some("t7"), &snap).unwrap();

        let hint = AgySessionHint {
            session_scope: Some("default".to_string()),
            terminal_id: Some("t7".to_string()),
            ..Default::default()
        };
        // After 5h bucket reset + grace period, 5h is dropped while 7d remains visible
        let res = read_antigravity_bridge_state(&dir, t0 + 125, Some(&hint));
        let metrics = res.metrics.expect("non-expired weekly bucket");
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].window_label, "7d");
        assert!((metrics[0].remaining_percent - 75.0).abs() < 1e-6);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn managed_command_recognizes_only_standalone_bridge_invocations() {
        assert!(is_managed_command("hct agy-bridge ingest"));
        assert!(is_managed_command("hct agy-bridge ingest --quiet"));
        assert!(is_managed_command("/usr/local/bin/hct agy-bridge ingest"));
        assert!(is_managed_command(
            "'/opt/my tools/hct' agy-bridge ingest --quiet"
        ));
        assert!(is_managed_command(r"C:\bin\hct.exe agy-bridge ingest"));

        assert!(!is_managed_command(
            "hct agy-bridge ingest --quiet; printf 'Custom title'"
        ));
        assert!(!is_managed_command(
            "hct agy-bridge ingest --quiet && echo ok"
        ));
        assert!(!is_managed_command(
            "tee /tmp/x | hct agy-bridge ingest --quiet"
        ));
        assert!(!is_managed_command("my-wrapper agy-bridge ingest"));
        assert!(!is_managed_command("hct agy-bridge ingest --extra"));
    }
}
