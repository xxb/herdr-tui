//! Passive, client-side agent reply completion timestamps.
//!
//! Strictly observes `herdr-core` `status`/`turn` transitions and in-memory `vt100::Screen`
//! contents with local wall-clock time (`SystemTime`) and a local-only cache file under
//! `$XDG_CACHE_HOME/herdr-tui/reply-timestamps.json`. Never reads agent credentials, never
//! modifies agent logs/files, and never makes network requests.

use crate::model::{AgentState, TerminalInfo, World};
use crate::reader::{
    find_trailing_input_box_start, is_agent_user_prompt, is_box_or_rule_line,
    is_elapsed_summary_row, is_trailing_chrome_text, is_wide_box_rule_line,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;

const MAX_ENTRIES_PER_TERMINAL: usize = 32;
const MAX_TERMINALS: usize = 64;
const ENTRY_MAX_AGE_SECS: u64 = 7 * 86_400;
const ANCHOR_REFINE_WINDOW: Duration = Duration::from_millis(600);
const SAME_TURN_DEDUP_SECS: u64 = 3;
const MAX_ANCHOR_CHARS: usize = 100;
const CROSS_TERMINAL_MIN_SUBSTANTIVE_WIDTH: usize = 16;
const CROSS_TERMINAL_MIN_SINGLE_LINE_FROM_PAIR_WIDTH: usize = 24;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyTimestampEntry {
    pub turn: u64,
    pub completed_at_secs: u64,
    #[serde(default)]
    pub anchor_lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObserveOutcome {
    pub changed: bool,
    pub completed_addrs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VtTimestampOverlay {
    pub col: u16,
    pub text: String,
}

#[derive(Clone, Debug)]
struct PendingAnchorCapture {
    deadline: Instant,
    waiting_for_attach: bool,
    last_vt_seq: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ResumedReplyIdentity {
    source_key: String,
    source_turn: u64,
    completed_at_secs: u64,
    source_anchor_lines: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct PersistedTimestampCache {
    #[serde(default)]
    terminals: HashMap<String, Vec<ReplyTimestampEntry>>,
}

#[derive(Default)]
pub struct ReplyTimestampStore {
    entries: HashMap<String, Vec<ReplyTimestampEntry>>,
    prev_state: HashMap<String, (AgentState, u64, bool)>,
    pending_anchors: HashMap<String, PendingAnchorCapture>,
    provisional_turn: HashMap<String, u64>,
    resumed_entries: HashMap<String, Vec<ReplyTimestampEntry>>,
    resumed_meta: HashMap<String, (ResumedReplyIdentity, bool)>,
    last_resume_scan_vt_seq: HashMap<String, u64>,
    last_seen_input_seq: Option<u64>,
    session_scope: Option<String>,
    cache_path: Option<PathBuf>,
}

pub fn default_cache_path() -> Option<PathBuf> {
    std::env::var_os("XDG_CACHE_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|s| !s.is_empty())
                .map(|h| PathBuf::from(h).join(".cache"))
        })
        .map(|base| base.join("herdr-tui").join("reply-timestamps.json"))
}

/// Howard Hinnant's `civil_from_days` algorithm: converts days since `1970-01-01`
/// to `(year, month, day)`.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

fn local_ymd_hm(unix_secs: u64, utc_offset_secs: i64) -> (i64, u32, u32, u32, u32) {
    let local_secs = (unix_secs as i64).saturating_add(utc_offset_secs);
    let days = local_secs.div_euclid(86_400);
    let secs_of_day = local_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = (secs_of_day / 3_600) as u32;
    let minute = ((secs_of_day % 3_600) / 60) as u32;
    (year, month, day, hour, minute)
}

/// Formats a reply completion timestamp using local wall-clock offset:
/// `HH:MM` on the same local calendar day as `now_secs`, or `MM-DD HH:MM` across days.
pub fn format_reply_timestamp(
    completed_at_secs: u64,
    now_secs: u64,
    utc_offset_secs: i64,
) -> String {
    let (cy, cm, cd, ch, cmin) = local_ymd_hm(completed_at_secs, utc_offset_secs);
    let (ny, nm, nd, _, _) = local_ymd_hm(now_secs, utc_offset_secs);
    if (cy, cm, cd) == (ny, nm, nd) {
        format!("{ch:02}:{cmin:02}")
    } else {
        format!("{cm:02}-{cd:02} {ch:02}:{cmin:02}")
    }
}

/// Compact `HH:MM` format for narrow bottom-bar fallbacks.
pub fn format_reply_timestamp_short(completed_at_secs: u64, utc_offset_secs: i64) -> String {
    let (_, _, _, ch, cmin) = local_ymd_hm(completed_at_secs, utc_offset_secs);
    format!("{ch:02}:{cmin:02}")
}

/// Formats local context usage concisely without inventing hardcoded model window limits:
/// `ctx 154k` without window, or `ctx 22k/475k (5%)` when the log reports window size.
pub fn format_context_usage(tokens: u64, window: Option<u64>) -> String {
    let tok_s = crate::usage::format_tokens(tokens);
    match window.filter(|&w| w > 0) {
        Some(w) => {
            let win_s = crate::usage::format_tokens(w);
            let pct = ((tokens as f64 / w as f64) * 100.0).round() as u64;
            format!("ctx {tok_s}/{win_s} ({pct}%)")
        }
        None => format!("ctx {tok_s}"),
    }
}

/// Compact context usage without percentage (`ctx 22k/475k` or `ctx 154k`).
pub fn format_context_usage_compact(tokens: u64, window: Option<u64>) -> String {
    let tok_s = crate::usage::format_tokens(tokens);
    match window.filter(|&w| w > 0) {
        Some(w) => format!("ctx {tok_s}/{}", crate::usage::format_tokens(w)),
        None => format!("ctx {tok_s}"),
    }
}

/// Formats full reply completion metadata (`HH:MM · ctx ...`, or `HH:MM` without context).
pub fn format_reply_meta_full(
    entry: &ReplyTimestampEntry,
    now_secs: u64,
    utc_offset_secs: i64,
) -> String {
    let ts = format_reply_timestamp(entry.completed_at_secs, now_secs, utc_offset_secs);
    match entry.context_tokens.filter(|&t| t > 0) {
        Some(tokens) => format!(
            "{ts} · {}",
            format_context_usage(tokens, entry.context_window)
        ),
        None => ts,
    }
}

/// Formats reply metadata to fit within `max_width` display columns by degrading gracefully
/// from full time+context down to compact context, time only, or short `HH:MM`.
pub fn format_reply_meta_for_width(
    entry: &ReplyTimestampEntry,
    now_secs: u64,
    utc_offset_secs: i64,
    max_width: usize,
) -> String {
    let full_ts = format_reply_timestamp(entry.completed_at_secs, now_secs, utc_offset_secs);
    let short_ts = format_reply_timestamp_short(entry.completed_at_secs, utc_offset_secs);
    let mut candidates = Vec::with_capacity(5);
    if let Some(tokens) = entry.context_tokens.filter(|&t| t > 0) {
        candidates.push(format!(
            "{full_ts} · {}",
            format_context_usage(tokens, entry.context_window)
        ));
        if entry.context_window.is_some_and(|w| w > 0) {
            candidates.push(format!(
                "{full_ts} · {}",
                format_context_usage_compact(tokens, entry.context_window)
            ));
            candidates.push(format!(
                "{full_ts} · ctx {}",
                crate::usage::format_tokens(tokens)
            ));
        }
    }
    candidates.push(full_ts);
    if !candidates.contains(&short_ts) {
        candidates.push(short_ts.clone());
    }
    candidates
        .into_iter()
        .find(|c| c.width() <= max_width)
        .unwrap_or(short_ts)
}

/// Builds deduplicated richest-to-tightest candidates for bottom status-bar slack rendering.
pub fn build_bottom_bar_reply_candidates(
    entry: Option<&ReplyTimestampEntry>,
    live_context: Option<crate::usage::ContextUsage>,
    now_secs: u64,
    utc_offset_secs: i64,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut push_unique = |s: String| {
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    };
    let eff_ctx = entry
        .and_then(|e| {
            e.context_tokens
                .filter(|&t| t > 0)
                .map(|tokens| (tokens, e.context_window))
        })
        .or_else(|| {
            live_context
                .filter(|c| c.tokens > 0)
                .map(|c| (c.tokens, c.window))
        });

    if let Some(e) = entry {
        let full_ts = format_reply_timestamp(e.completed_at_secs, now_secs, utc_offset_secs);
        let short_ts = format_reply_timestamp_short(e.completed_at_secs, utc_offset_secs);
        if let Some((tokens, window)) = eff_ctx {
            push_unique(format!(
                "{full_ts} · {}",
                format_context_usage(tokens, window)
            ));
            push_unique(format!(
                "{full_ts} · {}",
                format_context_usage_compact(tokens, window)
            ));
            let tok_only = crate::usage::format_tokens(tokens);
            push_unique(format!("{full_ts} · ctx {tok_only}"));
            push_unique(format!("{short_ts} · ctx {tok_only}"));
        }
        push_unique(full_ts);
        push_unique(short_ts);
    } else if let Some(c) = live_context.filter(|c| c.tokens > 0) {
        push_unique(format_context_usage(c.tokens, c.window));
        push_unique(format_context_usage_compact(c.tokens, c.window));
        push_unique(format!("ctx {}", crate::usage::format_tokens(c.tokens)));
    }
    out
}

pub(crate) fn normalize_anchor_line(raw: &str) -> String {
    let mut collapsed = String::with_capacity(raw.len().min(MAX_ANCHOR_CHARS + 16));
    let mut prev_ws = true;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                collapsed.push(' ');
                prev_ws = true;
            }
        } else {
            collapsed.push(ch);
            prev_ws = false;
        }
    }
    if collapsed.ends_with(' ') {
        collapsed.pop();
    }
    let count = collapsed.chars().count();
    if count <= MAX_ANCHOR_CHARS {
        return collapsed;
    }
    collapsed.chars().skip(count - MAX_ANCHOR_CHARS).collect()
}

fn strip_optional_box_edges(s: &str) -> &str {
    let mut out = s.trim();
    if let Some(first) = out.chars().next() {
        if matches!(first, '│' | '┃' | '║') {
            out = out[first.len_utf8()..].trim_start();
        }
    }
    if let Some(last) = out.chars().next_back() {
        if matches!(last, '│' | '┃' | '║') {
            out = out[..out.len() - last.len_utf8()].trim_end();
        }
    }
    out
}

pub(crate) fn line_matches_anchor(candidate_norm: &str, anchor: &str) -> bool {
    if candidate_norm.is_empty() || anchor.is_empty() {
        return false;
    }
    if candidate_norm == anchor {
        return true;
    }
    let cand_unboxed = strip_optional_box_edges(candidate_norm);
    let anch_unboxed = strip_optional_box_edges(anchor);
    if !cand_unboxed.is_empty() && cand_unboxed == anch_unboxed {
        return true;
    }
    let anch_chars = anch_unboxed.chars().count();
    let cand_chars = cand_unboxed.chars().count();
    anch_chars >= 12
        && (cand_unboxed.ends_with(anch_unboxed)
            || (cand_chars >= 12 && anch_unboxed.ends_with(cand_unboxed)))
}

pub(crate) fn match_anchor_tail(candidate_lines: &[String], anchor_lines: &[String]) -> bool {
    if candidate_lines.is_empty() || anchor_lines.is_empty() {
        return false;
    }
    let len = candidate_lines.len();
    if anchor_lines.len() >= 2 {
        let a0 = &anchor_lines[anchor_lines.len() - 2];
        let a1 = &anchor_lines[anchor_lines.len() - 1];
        if len >= 2
            && line_matches_anchor(&candidate_lines[len - 2], a0)
            && line_matches_anchor(&candidate_lines[len - 1], a1)
        {
            return true;
        }
        if len == 1 && a1.chars().count() >= 12 && line_matches_anchor(&candidate_lines[0], a1) {
            return true;
        }
        // Tolerate differing soft/hard-wrap widths between `vt100` and `terminal.read` (including CJK tight joins).
        for joined_anchor in [format!("{a0} {a1}"), format!("{a0}{a1}")] {
            if joined_anchor.chars().count() >= 16
                && line_matches_anchor(&candidate_lines[len - 1], &joined_anchor)
            {
                return true;
            }
        }
        len >= 2
            && a1.chars().count() >= 16
            && [
                format!("{} {}", candidate_lines[len - 2], candidate_lines[len - 1]),
                format!("{}{}", candidate_lines[len - 2], candidate_lines[len - 1]),
            ]
            .iter()
            .any(|joined_cand| line_matches_anchor(joined_cand, a1))
    } else {
        let a0 = &anchor_lines[0];
        if line_matches_anchor(&candidate_lines[len - 1], a0) {
            return true;
        }
        len >= 2
            && a0.chars().count() >= 16
            && [
                format!("{} {}", candidate_lines[len - 2], candidate_lines[len - 1]),
                format!("{}{}", candidate_lines[len - 2], candidate_lines[len - 1]),
            ]
            .iter()
            .any(|joined| line_matches_anchor(joined, a0))
    }
}

fn is_braille_spinner_char(ch: char) -> bool {
    ('\u{2800}'..='\u{28FF}').contains(&ch)
}

fn is_generic_cross_terminal_line(raw: &str) -> bool {
    let unboxed = strip_optional_box_edges(raw.trim());
    if unboxed.is_empty()
        || is_box_or_rule_line(unboxed)
        || is_trailing_chrome_text(unboxed)
        || is_agent_user_prompt(unboxed)
        || is_elapsed_summary_row(unboxed)
    {
        return true;
    }
    if unboxed.starts_with("⎿")
        || unboxed.starts_with("└ ")
        || unboxed.starts_with("↳ ")
        || unboxed.chars().next().is_some_and(is_braille_spinner_char)
    {
        return true;
    }
    let lower = unboxed.to_ascii_lowercase();
    lower.starts_with("run /swarm board")
        || lower.contains("ctrl+p commands")
        || lower.contains("alt+s board")
        || lower.contains("alt+x dismiss")
}

fn substantive_cross_terminal_width(raw: &str) -> usize {
    if is_generic_cross_terminal_line(raw) {
        return 0;
    }
    strip_optional_box_edges(raw.trim()).width()
}

fn narrow_to_wide_reflow_matches(s_last: &str, a0: &str, a1: &str, w0: usize, w1: usize) -> bool {
    let s_unb = strip_optional_box_edges(s_last.trim());
    let a0_unb = strip_optional_box_edges(a0.trim());
    let a1_unb = strip_optional_box_edges(a1.trim());
    if s_unb.is_empty()
        || a0_unb.is_empty()
        || a1_unb.is_empty()
        || a0_unb.chars().count() + a1_unb.chars().count() < 16
        || s_unb.len() <= a1_unb.len()
        || !s_unb.ends_with(a1_unb)
        || substantive_cross_terminal_width(s_last) < CROSS_TERMINAL_MIN_SUBSTANTIVE_WIDTH
    {
        return false;
    }
    let before_a1 = &s_unb[..s_unb.len() - a1_unb.len()];
    let mut prefixes = Vec::with_capacity(2);
    if let Some(p) = before_a1.strip_suffix(' ') {
        prefixes.push(p);
    }
    prefixes.push(before_a1);
    prefixes.into_iter().any(|prefix| {
        if prefix.is_empty() {
            return false;
        }
        let matched_a0_w = if prefix == a0_unb || prefix.ends_with(a0_unb) {
            w0
        } else if s_unb.chars().count() == MAX_ANCHOR_CHARS && a0_unb.ends_with(prefix) {
            if w0 == 0 {
                0
            } else {
                prefix.width().min(w0)
            }
        } else {
            return false;
        };
        matched_a0_w.saturating_add(w1) >= CROSS_TERMINAL_MIN_SUBSTANTIVE_WIDTH
    })
}

fn wide_to_narrow_reflow_matches(
    s0: &str,
    s1: &str,
    anchor: &str,
    anchor_w: usize,
    min_width: usize,
) -> bool {
    if anchor_w < min_width || anchor.chars().count() < 16 {
        return false;
    }
    let s0_unb = strip_optional_box_edges(s0.trim());
    let s1_unb = strip_optional_box_edges(s1.trim());
    let a_unb = strip_optional_box_edges(anchor.trim());
    if s0_unb.is_empty()
        || s1_unb.is_empty()
        || s1_unb.len() >= a_unb.len()
        || !a_unb.ends_with(s1_unb)
    {
        return false;
    }
    let before_s1 = &a_unb[..a_unb.len() - s1_unb.len()];
    let mut prefixes = Vec::with_capacity(2);
    if let Some(p) = before_s1.strip_suffix(' ') {
        prefixes.push(p);
    }
    prefixes.push(before_s1);
    let w_s0 = substantive_cross_terminal_width(s0);
    let w_s1 = substantive_cross_terminal_width(s1);
    prefixes.into_iter().any(|a_prefix| {
        if a_prefix.is_empty() {
            return false;
        }
        let matched_s0_w = if s0_unb == a_prefix || a_prefix.ends_with(s0_unb) {
            w_s0
        } else if a_unb.chars().count() == MAX_ANCHOR_CHARS
            && s0_unb.ends_with(a_prefix)
            && a_prefix.width() >= 4
        {
            if w_s0 == 0 {
                0
            } else {
                a_prefix.width()
            }
        } else {
            return false;
        };
        matched_s0_w.saturating_add(w_s1).min(anchor_w) >= min_width
    })
}

pub(crate) fn cross_terminal_anchor_match(screen_tail: &[String], anchor_lines: &[String]) -> bool {
    if screen_tail.is_empty()
        || anchor_lines.is_empty()
        || anchor_lines_are_only_chrome(anchor_lines)
        || anchor_lines_are_only_chrome(screen_tail)
    {
        return false;
    }

    let s_len = screen_tail.len();
    if anchor_lines.len() >= 2 {
        let a0 = &anchor_lines[anchor_lines.len() - 2];
        let a1 = &anchor_lines[anchor_lines.len() - 1];
        let w0 = substantive_cross_terminal_width(a0);
        let w1 = substantive_cross_terminal_width(a1);

        if s_len >= 2 {
            let s0 = &screen_tail[s_len - 2];
            let s1 = &screen_tail[s_len - 1];
            if line_matches_anchor(s0, a0) && line_matches_anchor(s1, a1) {
                let eff_w = substantive_cross_terminal_width(s0).min(w0)
                    + substantive_cross_terminal_width(s1).min(w1);
                if eff_w >= CROSS_TERMINAL_MIN_SUBSTANTIVE_WIDTH {
                    return true;
                }
            }
        }

        // Narrow -> wide reflow (two anchored lines merged onto one screen line)
        let s_last = &screen_tail[s_len - 1];
        if narrow_to_wide_reflow_matches(s_last, a0, a1, w0, w1) {
            return true;
        }

        // Wide -> narrow reflow (`a1` split across two screen lines)
        if s_len >= 2
            && wide_to_narrow_reflow_matches(
                &screen_tail[s_len - 2],
                &screen_tail[s_len - 1],
                a1,
                w1,
                CROSS_TERMINAL_MIN_SINGLE_LINE_FROM_PAIR_WIDTH,
            )
        {
            return true;
        }

        // Single-line screen matching a sufficiently long substantive `a1`
        s_len == 1
            && line_matches_anchor(&screen_tail[0], a1)
            && substantive_cross_terminal_width(&screen_tail[0]).min(w1)
                >= CROSS_TERMINAL_MIN_SINGLE_LINE_FROM_PAIR_WIDTH
    } else {
        let a0 = &anchor_lines[0];
        let w0 = substantive_cross_terminal_width(a0);
        if w0 < CROSS_TERMINAL_MIN_SUBSTANTIVE_WIDTH {
            return false;
        }
        let s_last = &screen_tail[s_len - 1];
        if line_matches_anchor(s_last, a0)
            && substantive_cross_terminal_width(s_last).min(w0)
                >= CROSS_TERMINAL_MIN_SUBSTANTIVE_WIDTH
        {
            return true;
        }
        s_len >= 2
            && wide_to_narrow_reflow_matches(
                &screen_tail[s_len - 2],
                &screen_tail[s_len - 1],
                a0,
                w0,
                CROSS_TERMINAL_MIN_SUBSTANTIVE_WIDTH,
            )
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ScreenLogicalLine {
    pub raw: String,
    pub norm: String,
    pub end_row: u16,
    pub indent: u16,
    pub is_blank: bool,
}

fn extract_screen_logical_lines(
    screen: &vt100::Screen,
    max_rows: u16,
    max_cols: u16,
) -> Vec<ScreenLogicalLine> {
    let (scr_rows_nz, scr_cols_nz) = screen.size();
    let rows = max_rows.min(scr_rows_nz.get());
    let cols = max_cols.min(scr_cols_nz.get());

    let mut out = Vec::new();
    let mut cur_raw = String::new();
    let mut cur_indent = 0u16;
    let mut has_started = false;

    for r in 0..rows {
        let mut row_str = String::new();
        let (mut prev_wide, mut prev_col) = (false, 0u16);
        let mut first_non_space = None;
        for c in 0..cols {
            if prev_wide {
                prev_wide = false;
                continue;
            }
            let Some(cell) = screen.cell(r, c) else {
                continue;
            };
            prev_wide = cell.is_wide();
            let contents = if cell.has_contents() {
                cell.contents()
            } else {
                ""
            };
            if !contents.is_empty() && contents != " " {
                if first_non_space.is_none() {
                    first_non_space = Some(c);
                }
                if c > prev_col {
                    row_str.extend(std::iter::repeat_n(' ', usize::from(c - prev_col)));
                }
                prev_col = c + if cell.is_wide() { 2 } else { 1 };
                row_str.push_str(contents);
            }
        }
        let trimmed_end = row_str.trim_end();
        if !has_started {
            cur_indent = first_non_space.unwrap_or(0);
            cur_raw.push_str(trimmed_end);
            has_started = true;
        } else {
            cur_raw.push_str(trimmed_end);
        }

        if !screen.row_wrapped(r) || r + 1 == rows {
            let norm = normalize_anchor_line(&cur_raw);
            let is_blank = norm.is_empty();
            out.push(ScreenLogicalLine {
                raw: std::mem::take(&mut cur_raw),
                norm,
                end_row: r,
                indent: cur_indent,
                is_blank,
            });
            has_started = false;
            cur_indent = 0;
        }
    }
    out
}

fn is_skippable_tail_line(line: &ScreenLogicalLine) -> bool {
    if line.is_blank {
        return true;
    }
    let trimmed = line.raw.trim();
    if is_box_or_rule_line(trimmed) || is_trailing_chrome_text(trimmed) {
        return true;
    }
    let unboxed = strip_optional_box_edges(trimmed);
    unboxed.is_empty() || is_box_or_rule_line(unboxed) || is_trailing_chrome_text(unboxed)
}

fn anchor_lines_are_only_chrome(anchor_lines: &[String]) -> bool {
    !anchor_lines.is_empty()
        && anchor_lines.iter().all(|l| {
            let unboxed = strip_optional_box_edges(l.trim());
            unboxed.is_empty() || is_box_or_rule_line(unboxed) || is_trailing_chrome_text(unboxed)
        })
}

fn row_is_blank_on_screen(screen: &vt100::Screen, row: u16, cols: u16) -> bool {
    for c in 0..cols {
        if let Some(cell) = screen.cell(row, c) {
            if cell.has_contents() && !cell.contents().trim().is_empty() {
                return false;
            }
        }
    }
    true
}

struct ScrollbackRestoreGuard<'a> {
    screen: &'a mut vt100::Screen,
    orig_sb: usize,
}

impl Drop for ScrollbackRestoreGuard<'_> {
    fn drop(&mut self) {
        self.screen.set_scrollback(self.orig_sb);
    }
}

fn stripped_tail_logical_lines<F>(
    mut lines: Vec<ScreenLogicalLine>,
    rows: u16,
    is_row_blank: F,
) -> Option<Vec<ScreenLogicalLine>>
where
    F: Fn(u16) -> bool,
{
    if let Some(cut) = find_trailing_input_box_start(
        &lines,
        |l| l.is_blank,
        |_| false,
        |l| is_wide_box_rule_line(l.raw.trim()),
        |l| strip_optional_box_edges(l.raw.trim()),
    ) {
        lines.truncate(cut);
    }
    while lines.last().is_some_and(is_skippable_tail_line) {
        lines.pop();
    }

    // If the final line is a trailing elapsed-time banner (e.g. `✻ Brewed for 12s`) directly
    // below an answer that has a blank separator row above the banner, anchor on the answer.
    if lines
        .last()
        .is_some_and(|l| is_elapsed_summary_row(strip_optional_box_edges(l.raw.trim())))
    {
        let last_idx = lines.len() - 1;
        let has_blank_before_summary = lines[..last_idx]
            .iter()
            .rev()
            .take_while(|l| l.is_blank)
            .count()
            > 0;
        let has_body_above = lines[..last_idx].iter().any(|l| !is_skippable_tail_line(l));
        let summary_row_below_blank =
            lines[last_idx].end_row + 1 < rows && is_row_blank(lines[last_idx].end_row + 1);
        if has_body_above && (has_blank_before_summary || !summary_row_below_blank) {
            lines.pop();
            while lines.last().is_some_and(is_skippable_tail_line) {
                lines.pop();
            }
        }
    }

    let last_non_blank = lines.last()?;
    if is_agent_user_prompt(strip_optional_box_edges(last_non_blank.raw.trim())) {
        return None;
    }
    Some(lines)
}

/// Captures up to 2 normalized tail lines of the latest agent response currently visible on
/// `screen` (stripping trailing input prompts, rules, and chrome), always restoring scrollback.
pub fn extract_response_tail_anchor(screen: &mut vt100::Screen) -> Vec<String> {
    let orig_sb = screen.scrollback();
    let guard = ScrollbackRestoreGuard { screen, orig_sb };
    guard.screen.set_scrollback(0);
    let (rows_nz, cols_nz) = guard.screen.size();
    let (rows, cols) = (rows_nz.get(), cols_nz.get());
    let raw_lines = extract_screen_logical_lines(guard.screen, rows, cols);
    let Some(lines) = stripped_tail_logical_lines(raw_lines, rows, |r| {
        row_is_blank_on_screen(guard.screen, r, cols)
    }) else {
        return Vec::new();
    };

    let mut tail = Vec::new();
    for line in lines.iter().rev() {
        if line.is_blank {
            continue;
        }
        let unboxed = strip_optional_box_edges(line.raw.trim());
        if is_box_or_rule_line(unboxed)
            || is_trailing_chrome_text(unboxed)
            || is_agent_user_prompt(unboxed)
        {
            break;
        }
        if !line.norm.is_empty() {
            tail.push(line.norm.clone());
            if tail.len() == 2 {
                break;
            }
        }
    }
    tail.reverse();
    tail
}

fn screen_contains_anchor(screen: &mut vt100::Screen, anchor_lines: &[String]) -> bool {
    if anchor_lines.is_empty() || anchor_lines_are_only_chrome(anchor_lines) {
        return false;
    }
    let orig_sb = screen.scrollback();
    let guard = ScrollbackRestoreGuard { screen, orig_sb };
    guard.screen.set_scrollback(0);
    let (rows_nz, cols_nz) = guard.screen.size();
    let (rows, cols) = (rows_nz.get(), cols_nz.get());
    let logical = extract_screen_logical_lines(guard.screen, rows, cols);
    let non_empty: Vec<&ScreenLogicalLine> = logical.iter().filter(|l| !l.is_blank).collect();
    if non_empty.is_empty() {
        return false;
    }
    (0..non_empty.len())
        .rev()
        .any(|idx| match_anchor_at_non_empty(&non_empty, idx, anchor_lines))
}

fn vt_row_is_safe_blank_for_overlay(screen: &vt100::Screen, row: u16, cols: u16) -> bool {
    for c in 0..cols {
        let Some(cell) = screen.cell(row, c) else {
            continue;
        };
        if cell.bgcolor() != vt100::Color::Default || cell.inverse() || cell.underline() {
            return false;
        }
        if cell.has_contents() && !cell.contents().trim().is_empty() {
            return false;
        }
    }
    true
}

fn match_anchor_at_non_empty(
    non_empty: &[&ScreenLogicalLine],
    idx: usize,
    anchor_lines: &[String],
) -> bool {
    if anchor_lines.is_empty() {
        return false;
    }
    if anchor_lines.len() >= 2 {
        let a0 = &anchor_lines[anchor_lines.len() - 2];
        let a1 = &anchor_lines[anchor_lines.len() - 1];
        if line_matches_anchor(&non_empty[idx].norm, a1)
            && ((idx > 0 && line_matches_anchor(&non_empty[idx - 1].norm, a0))
                || (idx == 0 && a1.chars().count() >= 12))
        {
            return true;
        }
        // Narrow -> wide reflow (two anchored lines merged onto one line, including CJK tight join)
        for joined in [format!("{a0} {a1}"), format!("{a0}{a1}")] {
            if joined.chars().count() >= 16 && line_matches_anchor(&non_empty[idx].norm, &joined) {
                return true;
            }
        }
        // Wide -> narrow reflow (one anchored line split across two lines)
        idx > 0
            && a1.chars().count() >= 16
            && [
                format!("{} {}", non_empty[idx - 1].norm, non_empty[idx].norm),
                format!("{}{}", non_empty[idx - 1].norm, non_empty[idx].norm),
            ]
            .iter()
            .any(|joined| line_matches_anchor(joined, a1))
    } else {
        let a0 = &anchor_lines[0];
        if line_matches_anchor(&non_empty[idx].norm, a0) {
            return true;
        }
        idx > 0
            && a0.chars().count() >= 16
            && [
                format!("{} {}", non_empty[idx - 1].norm, non_empty[idx].norm),
                format!("{}{}", non_empty[idx - 1].norm, non_empty[idx].norm),
            ]
            .iter()
            .any(|joined| line_matches_anchor(joined, a0))
    }
}

/// Computes non-destructive per-screen-row timestamp overlays across `0..annot_rows`
/// (`annot_rows = row_start + rows`). Overlays are placed ONLY onto safe blank separator
/// rows immediately below matched response tails (or, when `allow_tail_fallback` is true for
/// the current settled turn, below the verified screen reply tail) within `row_start..annot_rows`.
#[allow(clippy::too_many_arguments)]
pub fn compute_vt_timestamp_overlays(
    screen: &vt100::Screen,
    row_start: u16,
    rows: u16,
    cols: u16,
    scrollback_offset: usize,
    entries: &[ReplyTimestampEntry],
    allow_tail_fallback: bool,
    now_secs: u64,
    utc_offset_secs: i64,
) -> Option<Vec<Option<VtTimestampOverlay>>> {
    if entries.is_empty() || rows == 0 || cols < 5 {
        return None;
    }
    let (scr_rows_nz, scr_cols_nz) = screen.size();
    let annot_rows = row_start.saturating_add(rows).min(scr_rows_nz.get());
    let eff_cols = cols.min(scr_cols_nz.get());
    if annot_rows <= row_start || eff_cols < 5 {
        return None;
    }

    let logical = extract_screen_logical_lines(screen, annot_rows, eff_cols);
    let cursor_row =
        (scrollback_offset == 0 && !screen.hide_cursor()).then(|| screen.cursor_position().0);
    compute_timestamp_overlays_from_logical_lines(
        logical,
        |r| row_is_blank_on_screen(screen, r, eff_cols),
        |r| vt_row_is_safe_blank_for_overlay(screen, r, eff_cols),
        row_start,
        annot_rows,
        eff_cols,
        scrollback_offset,
        cursor_row,
        entries,
        allow_tail_fallback,
        now_secs,
        utc_offset_secs,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_timestamp_overlays_from_logical_lines<FB, FS>(
    logical: Vec<ScreenLogicalLine>,
    is_row_blank: FB,
    is_safe_blank: FS,
    row_start: u16,
    annot_rows: u16,
    eff_cols: u16,
    scrollback_offset: usize,
    cursor_row: Option<u16>,
    entries: &[ReplyTimestampEntry],
    allow_tail_fallback: bool,
    now_secs: u64,
    utc_offset_secs: i64,
) -> Option<Vec<Option<VtTimestampOverlay>>>
where
    FB: Fn(u16) -> bool,
    FS: Fn(u16) -> bool,
{
    if entries.is_empty() || annot_rows <= row_start || eff_cols < 5 {
        return None;
    }

    let stripped_body = (scrollback_offset == 0)
        .then(|| stripped_tail_logical_lines(logical.clone(), annot_rows, &is_row_blank))
        .flatten();
    let max_body_end_row = stripped_body
        .as_ref()
        .and_then(|v| v.last())
        .map(|l| l.end_row);
    let non_empty: Vec<&ScreenLogicalLine> = logical.iter().filter(|l| !l.is_blank).collect();
    if non_empty.is_empty() {
        return None;
    }

    let mut overlays = vec![None; usize::from(annot_rows)];
    let mut placed_any = false;
    let place_overlay = |overlays: &mut [Option<VtTimestampOverlay>],
                         target_row: u16,
                         indent: u16,
                         entry: &ReplyTimestampEntry|
     -> bool {
        if target_row < row_start || target_row >= annot_rows {
            return false;
        }
        if overlays[usize::from(target_row)].is_some() {
            return false;
        }
        if cursor_row == Some(target_row) {
            return false;
        }
        if !is_safe_blank(target_row) {
            return false;
        }
        let preferred_col = indent.min(2);
        let max_pref = usize::from(eff_cols.saturating_sub(preferred_col));
        let mut label = format_reply_meta_for_width(entry, now_secs, utc_offset_secs, max_pref);
        let col = if preferred_col.saturating_add(label.width() as u16) <= eff_cols {
            preferred_col
        } else {
            label = format_reply_meta_for_width(
                entry,
                now_secs,
                utc_offset_secs,
                usize::from(eff_cols),
            );
            0
        };
        let label_w = label.width() as u16;
        if label_w == 0 || label_w > eff_cols {
            return false;
        }
        overlays[usize::from(target_row)] = Some(VtTimestampOverlay { col, text: label });
        true
    };

    let mut upper_bound = non_empty.len();
    let last_entry_idx = entries.len() - 1;
    let mut latest_matched = false;

    for (entry_idx, entry) in entries.iter().enumerate().rev() {
        if entry.anchor_lines.is_empty()
            || anchor_lines_are_only_chrome(&entry.anchor_lines)
            || upper_bound == 0
        {
            continue;
        }
        let matched_idx = (0..upper_bound).rev().find(|&idx| {
            max_body_end_row.is_none_or(|max_r| non_empty[idx].end_row <= max_r)
                && match_anchor_at_non_empty(&non_empty, idx, &entry.anchor_lines)
        });
        let Some(idx) = matched_idx else {
            continue;
        };
        if entry_idx == last_entry_idx {
            latest_matched = true;
        }
        upper_bound = idx;

        let target_row = non_empty[idx].end_row.saturating_add(1);
        if place_overlay(&mut overlays, target_row, non_empty[idx].indent, entry) {
            placed_any = true;
        }
    }

    if allow_tail_fallback && !latest_matched {
        if let Some(stripped) = stripped_body
            .or_else(|| stripped_tail_logical_lines(logical, annot_rows, &is_row_blank))
        {
            if let Some(tail_line) = stripped.last() {
                let target_row = tail_line.end_row.saturating_add(1);
                if place_overlay(
                    &mut overlays,
                    target_row,
                    tail_line.indent,
                    &entries[last_entry_idx],
                ) {
                    placed_any = true;
                }
            }
        }
    }

    placed_any.then_some(overlays)
}

fn prune_map(map: &mut HashMap<String, Vec<ReplyTimestampEntry>>, now_secs: u64) {
    map.retain(|_, list| {
        if now_secs > ENTRY_MAX_AGE_SECS {
            let cutoff = now_secs - ENTRY_MAX_AGE_SECS;
            list.retain(|e| e.completed_at_secs >= cutoff);
        }
        if list.len() > MAX_ENTRIES_PER_TERMINAL {
            let drop_n = list.len() - MAX_ENTRIES_PER_TERMINAL;
            list.drain(..drop_n);
        }
        !list.is_empty()
    });
    if map.len() > MAX_TERMINALS {
        let mut order: Vec<(String, u64)> = map
            .iter()
            .map(|(k, v)| {
                let latest = v.last().map_or(0, |e| e.completed_at_secs);
                (k.clone(), latest)
            })
            .collect();
        order.sort_by_key(|(_, ts)| *ts);
        let remove_n = order.len() - MAX_TERMINALS;
        for (k, _) in order.into_iter().take(remove_n) {
            map.remove(&k);
        }
    }
}

fn merge_terminal_entries(
    disk_list: &mut Vec<ReplyTimestampEntry>,
    local_list: &[ReplyTimestampEntry],
) {
    for local in local_list {
        let matched = disk_list.iter_mut().find(|d| {
            (local.turn > 0
                && d.turn == local.turn
                && (d.completed_at_secs.abs_diff(local.completed_at_secs) <= 60
                    || (!d.anchor_lines.is_empty() && d.anchor_lines == local.anchor_lines)))
                || ((d.turn == 0 || local.turn == 0)
                    && d.completed_at_secs.abs_diff(local.completed_at_secs)
                        <= SAME_TURN_DEDUP_SECS
                    && (d.anchor_lines.is_empty()
                        || local.anchor_lines.is_empty()
                        || d.anchor_lines == local.anchor_lines))
        });
        if let Some(d) = matched {
            d.turn = d.turn.max(local.turn);
            d.completed_at_secs = d.completed_at_secs.min(local.completed_at_secs);
            if anchor_lines_are_only_chrome(&d.anchor_lines) {
                d.anchor_lines.clear();
            }
            if !local.anchor_lines.is_empty() && !anchor_lines_are_only_chrome(&local.anchor_lines)
            {
                d.anchor_lines = local.anchor_lines.clone();
            }
            if local.context_tokens.is_some() {
                d.context_tokens = local.context_tokens;
                d.context_window = local.context_window;
            }
        } else {
            let mut sanitized = local.clone();
            if anchor_lines_are_only_chrome(&sanitized.anchor_lines) {
                sanitized.anchor_lines.clear();
            }
            disk_list.push(sanitized);
        }
    }
    disk_list.sort_by_key(|e| (e.completed_at_secs, e.turn));
}

impl ReplyTimestampStore {
    pub fn load_for_session(session: Option<&str>) -> Self {
        Self::load_from_path_with_session(default_cache_path(), session)
    }

    #[cfg(test)]
    pub fn load_from_path(cache_path: Option<PathBuf>) -> Self {
        Self::load_from_path_with_session(cache_path, None)
    }

    pub fn load_from_path_with_session(cache_path: Option<PathBuf>, session: Option<&str>) -> Self {
        let session_scope = session
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from);
        let mut store = Self {
            session_scope,
            cache_path,
            ..Self::default()
        };
        if let Some(ref path) = store.cache_path {
            if let Ok(text) = fs::read_to_string(path) {
                if let Ok(parsed) = serde_json::from_str::<PersistedTimestampCache>(&text) {
                    store.entries = parsed.terminals;
                }
            }
        }
        for list in store.entries.values_mut() {
            for entry in list {
                if anchor_lines_are_only_chrome(&entry.anchor_lines) {
                    entry.anchor_lines.clear();
                }
            }
        }
        let now_secs = crate::usage::now_unix_secs();
        store.prune(now_secs);
        store
    }

    fn cache_key(&self, addr: &str) -> String {
        match self.session_scope {
            Some(ref s) => format!("{s}::{addr}"),
            None => addr.to_string(),
        }
    }

    fn key_matches_session_scope(&self, key: &str) -> bool {
        match self.session_scope {
            Some(ref s) => key
                .strip_prefix(s.as_str())
                .is_some_and(|rest| rest.starts_with("::")),
            None => !key.contains("::"),
        }
    }

    fn clear_resumed_entry(&mut self, addr: &str) -> bool {
        self.resumed_meta.remove(addr);
        self.resumed_entries.remove(addr).is_some()
    }

    fn apply_resumed_match(
        &mut self,
        addr: &str,
        identity: ResumedReplyIdentity,
        mut matched: ReplyTimestampEntry,
        anchor_lines: Vec<String>,
    ) -> bool {
        matched.turn = 0;
        matched.anchor_lines = anchor_lines;
        let mut live_override = false;
        if let Some((prev_id, prev_live)) = self.resumed_meta.get(addr) {
            if prev_id == &identity && *prev_live {
                if let Some(prev) = self.resumed_entries.get(addr).and_then(|v| v.last()) {
                    matched.context_tokens = prev.context_tokens;
                    matched.context_window = prev.context_window;
                    live_override = true;
                }
            }
        }
        self.resumed_meta
            .insert(addr.to_string(), (identity, live_override));
        let new_list = vec![matched];
        if self.resumed_entries.get(addr) != Some(&new_list) {
            self.resumed_entries.insert(addr.to_string(), new_list);
            true
        } else {
            false
        }
    }

    fn find_resumed_entry_for_tail(
        &self,
        addr: &str,
        screen_tail: &[String],
    ) -> Option<(ResumedReplyIdentity, ReplyTimestampEntry)> {
        if screen_tail.is_empty() || anchor_lines_are_only_chrome(screen_tail) {
            return None;
        }
        let own_key = self.cache_key(addr);
        let mut matched_entry: Option<(&str, &ReplyTimestampEntry)> = None;
        for (key, list) in &self.entries {
            if key == &own_key || !self.key_matches_session_scope(key) {
                continue;
            }
            let mut terminal_best: Option<&ReplyTimestampEntry> = None;
            for entry in list {
                if cross_terminal_anchor_match(screen_tail, &entry.anchor_lines) {
                    let replace = terminal_best.is_none_or(|best_entry| {
                        (
                            entry.completed_at_secs,
                            entry.turn,
                            entry.context_tokens.is_some(),
                        ) > (
                            best_entry.completed_at_secs,
                            best_entry.turn,
                            best_entry.context_tokens.is_some(),
                        )
                    });
                    if replace {
                        terminal_best = Some(entry);
                    }
                }
            }
            if let Some(entry) = terminal_best {
                // Fail closed when two or more distinct source terminals match the visible tail.
                if matched_entry.is_some() {
                    return None;
                }
                matched_entry = Some((key.as_str(), entry));
            }
        }
        matched_entry.map(|(key, entry)| {
            (
                ResumedReplyIdentity {
                    source_key: key.to_string(),
                    source_turn: entry.turn,
                    completed_at_secs: entry.completed_at_secs,
                    source_anchor_lines: entry.anchor_lines.clone(),
                },
                entry.clone(),
            )
        })
    }

    fn maybe_seed_settled_terminal(
        &mut self,
        addr: &str,
        info: &TerminalInfo,
        now_inst: Instant,
    ) -> bool {
        if !info.is_agent()
            || matches!(
                info.agent_state(),
                AgentState::Working | AgentState::Blocked
            )
            || info.turn == 0
        {
            return false;
        }
        let Some(status_secs) = info.status_ms.map(|ms| ms / 1000).filter(|&s| s > 0) else {
            return false;
        };
        let key = self.cache_key(addr);
        let list = self.entries.entry(key).or_default();
        if list.last().is_some_and(|last| info.turn <= last.turn) {
            return false;
        }
        list.push(ReplyTimestampEntry {
            turn: info.turn,
            completed_at_secs: status_secs,
            anchor_lines: Vec::new(),
            context_tokens: None,
            context_window: None,
        });
        self.pending_anchors.insert(
            addr.to_string(),
            PendingAnchorCapture {
                deadline: now_inst + ANCHOR_REFINE_WINDOW,
                waiting_for_attach: true,
                last_vt_seq: 0,
            },
        );
        true
    }

    /// Initializes baseline state for already-existing terminals so pre-existing
    /// settled agent turns can immediately seed their latest completion time from
    /// `herdr-core`'s native `status_ms` without inventing timestamps when absent.
    pub fn seed_from_world(&mut self, world: &World) {
        let now_inst = Instant::now();
        let now_secs = crate::usage::now_unix_secs();
        let mut seeded_any = false;
        for (addr, info) in &world.terminals {
            self.prev_state.insert(
                addr.clone(),
                (info.agent_state(), info.turn, info.is_agent()),
            );
            if self.maybe_seed_settled_terminal(addr, info, now_inst) {
                seeded_any = true;
            }
        }
        if seeded_any {
            self.last_resume_scan_vt_seq.clear();
            self.prune(now_secs);
            self.save_to_disk(now_secs);
        }
    }

    /// Updates the latest timestamp entry for `addr` with local passive context usage once
    /// the current turn has settled. Returns `true` when visible metadata changed.
    pub fn update_latest_context_for_current_turn(
        &mut self,
        addr: &str,
        info: &TerminalInfo,
        ctx: crate::usage::ContextUsage,
        now_secs: u64,
    ) -> bool {
        if !info.is_agent()
            || matches!(
                info.agent_state(),
                AgentState::Working | AgentState::Blocked
            )
            || ctx.tokens == 0
        {
            return false;
        }
        if self.latest_for_current_turn(addr, info).is_none() {
            return false;
        }
        let key = self.cache_key(addr);
        if let Some(last) = self.entries.get_mut(&key).and_then(|v| v.last_mut()) {
            if last.context_tokens == Some(ctx.tokens) && last.context_window == ctx.window {
                return false;
            }
            last.context_tokens = Some(ctx.tokens);
            last.context_window = ctx.window;
            self.last_resume_scan_vt_seq.clear();
            self.prune(now_secs);
            self.save_to_disk(now_secs);
            return true;
        }
        let Some(last) = self
            .resumed_entries
            .get_mut(addr)
            .and_then(|v| v.last_mut())
        else {
            return false;
        };
        if last.context_tokens == Some(ctx.tokens) && last.context_window == ctx.window {
            return false;
        }
        last.context_tokens = Some(ctx.tokens);
        last.context_window = ctx.window;
        if let Some((_, live_override)) = self.resumed_meta.get_mut(addr) {
            *live_override = true;
        }
        true
    }

    /// Observes passive state transitions in `world` and captures/refines response tail anchors
    /// from live attached `vt100::Screen` buffers.
    pub fn observe_world(
        &mut self,
        world: &World,
        mut with_screen: impl FnMut(&str, &mut dyn FnMut(&mut vt100::Screen, u64)),
        active_addr: Option<&str>,
        last_input_seq: Option<u64>,
        now_inst: Instant,
        now_secs: u64,
    ) -> ObserveOutcome {
        let mut changed = false;
        let mut need_save = false;
        let mut completed_addrs = Vec::new();

        if last_input_seq != self.last_seen_input_seq {
            self.last_seen_input_seq = last_input_seq;
            if let Some(addr) = active_addr {
                if self
                    .pending_anchors
                    .get(addr)
                    .is_some_and(|p| !p.waiting_for_attach)
                {
                    self.pending_anchors.remove(addr);
                }
            }
        }

        self.prev_state
            .retain(|addr, _| world.terminals.contains_key(addr));
        self.pending_anchors
            .retain(|addr, _| world.terminals.contains_key(addr));
        self.provisional_turn
            .retain(|addr, _| world.terminals.contains_key(addr));
        self.resumed_entries
            .retain(|addr, _| world.terminals.contains_key(addr));
        self.resumed_meta
            .retain(|addr, _| world.terminals.contains_key(addr));
        self.last_resume_scan_vt_seq
            .retain(|addr, _| world.terminals.contains_key(addr));

        for (addr, info) in &world.terminals {
            let cur = (info.agent_state(), info.turn, info.is_agent());
            let prev = self.prev_state.insert(addr.clone(), cur);
            let Some((prev_state, prev_turn, prev_is_agent)) = prev else {
                if self.maybe_seed_settled_terminal(addr, info, now_inst) {
                    changed = true;
                    need_save = true;
                    completed_addrs.push(addr.clone());
                }
                continue;
            };

            if cur.0 == AgentState::Working {
                self.pending_anchors.remove(addr);
                self.provisional_turn.remove(addr);
                if self.clear_resumed_entry(addr) {
                    changed = true;
                }
                self.last_resume_scan_vt_seq.remove(addr);
                continue;
            }

            if !(cur.2 || prev_is_agent)
                || matches!(cur.0, AgentState::Working | AgentState::Blocked)
            {
                continue;
            }

            let turn_advanced = cur.1 > prev_turn && cur.1 > 0;
            let settled_from_working = prev_state == AgentState::Working;
            if !turn_advanced && !settled_from_working {
                continue;
            }

            completed_addrs.push(addr.clone());

            let completion_secs = info
                .status_ms
                .map(|ms| ms / 1000)
                .filter(|&s| s > 0 && s.abs_diff(now_secs) <= 60)
                .unwrap_or(now_secs);

            let mut extracted: Option<(Vec<String>, u64)> = None;
            with_screen(addr, &mut |scr, seq| {
                extracted = Some((extract_response_tail_anchor(scr), seq));
            });
            let (anchor, waiting_for_attach, vt_seq) = match extracted {
                Some((a, seq)) => (a, false, seq),
                None => (Vec::new(), true, 0),
            };

            let key = self.cache_key(addr);
            let list = self.entries.entry(key).or_default();
            if turn_advanced
                && !settled_from_working
                && self
                    .provisional_turn
                    .get(addr)
                    .is_some_and(|&base| cur.1 > base)
                && list.last().is_some_and(|last| last.turn == 0)
            {
                if let Some(last) = list.last_mut() {
                    last.turn = cur.1;
                    if !anchor.is_empty() {
                        last.anchor_lines = anchor;
                    }
                }
                self.provisional_turn.remove(addr);
            } else if settled_from_working {
                let turn_is_new = cur.1 > 0 && list.last().is_none_or(|last| cur.1 > last.turn);
                if turn_is_new {
                    self.provisional_turn.remove(addr);
                    list.push(ReplyTimestampEntry {
                        turn: cur.1,
                        completed_at_secs: completion_secs,
                        anchor_lines: anchor,
                        context_tokens: None,
                        context_window: None,
                    });
                } else if cur.1 == 0 {
                    let flicker_dup = list.last().is_some_and(|last| {
                        last.turn == 0
                            && completion_secs.saturating_sub(last.completed_at_secs)
                                <= SAME_TURN_DEDUP_SECS
                            && (anchor.is_empty()
                                || last.anchor_lines.is_empty()
                                || last.anchor_lines == anchor)
                    });
                    if flicker_dup {
                        if let Some(last) = list.last_mut() {
                            if !anchor.is_empty() {
                                last.anchor_lines = anchor;
                            }
                        }
                    } else {
                        list.push(ReplyTimestampEntry {
                            turn: 0,
                            completed_at_secs: completion_secs,
                            anchor_lines: anchor,
                            context_tokens: None,
                            context_window: None,
                        });
                    }
                    self.provisional_turn.insert(addr.clone(), 0);
                } else {
                    // `status` settled (`Working -> Idle`) before the separate `turn` event arrived;
                    // append a provisional entry without overwriting the previous turn.
                    list.push(ReplyTimestampEntry {
                        turn: 0,
                        completed_at_secs: completion_secs,
                        anchor_lines: anchor,
                        context_tokens: None,
                        context_window: None,
                    });
                    self.provisional_turn.insert(addr.clone(), cur.1);
                }
            } else if let Some(last) = list.last_mut().filter(|l| l.turn == cur.1 && cur.1 > 0) {
                if !anchor.is_empty() {
                    last.anchor_lines = anchor;
                }
            } else {
                list.push(ReplyTimestampEntry {
                    turn: cur.1,
                    completed_at_secs: completion_secs,
                    anchor_lines: anchor,
                    context_tokens: None,
                    context_window: None,
                });
            }

            self.pending_anchors.insert(
                addr.clone(),
                PendingAnchorCapture {
                    deadline: now_inst + ANCHOR_REFINE_WINDOW,
                    waiting_for_attach,
                    last_vt_seq: vt_seq,
                },
            );
            changed = true;
            need_save = true;
        }

        let pending_addrs: Vec<String> = self.pending_anchors.keys().cloned().collect();
        for addr in pending_addrs {
            let Some(mut pending) = self.pending_anchors.remove(&addr) else {
                continue;
            };
            let mut keep = pending.waiting_for_attach || now_inst < pending.deadline;
            if keep {
                let key = self.cache_key(&addr);
                with_screen(&addr, &mut |scr, vt_seq| {
                    if vt_seq > 0 && (pending.waiting_for_attach || vt_seq != pending.last_vt_seq) {
                        let new_anchor = extract_response_tail_anchor(scr);
                        pending.last_vt_seq = vt_seq;
                        if pending.waiting_for_attach {
                            pending.waiting_for_attach = false;
                            pending.deadline = now_inst + ANCHOR_REFINE_WINDOW;
                            keep = true;
                        }
                        if !new_anchor.is_empty() {
                            if let Some(last) =
                                self.entries.get_mut(&key).and_then(|v| v.last_mut())
                            {
                                if last.anchor_lines != new_anchor {
                                    last.anchor_lines = new_anchor;
                                    changed = true;
                                    need_save = true;
                                }
                            }
                        }
                    }
                });
            }
            if keep {
                self.pending_anchors.insert(addr, pending);
            }
        }

        if need_save {
            // Re-evaluate settled `turn == 0` terminals whenever source cache entries change
            // (new completions, refined anchors, or newly emerging ambiguity).
            self.last_resume_scan_vt_seq.clear();
        }

        enum ResumeScan {
            NotAttached,
            Unchanged,
            Scanned {
                vt_seq: u64,
                tail: Vec<String>,
                keep_existing: bool,
            },
        }

        for (addr, info) in &world.terminals {
            let key = self.cache_key(addr);
            let has_own_entries = self.entries.get(&key).is_some_and(|v| !v.is_empty());
            let eligible = info.is_agent()
                && info.turn == 0
                && !matches!(
                    info.agent_state(),
                    AgentState::Working | AgentState::Blocked
                )
                && !has_own_entries;
            if !eligible {
                if self.clear_resumed_entry(addr) {
                    changed = true;
                }
                self.last_resume_scan_vt_seq.remove(addr);
                continue;
            }

            let last_scan_seq = self.last_resume_scan_vt_seq.get(addr).copied();
            let existing_anchor = self
                .resumed_entries
                .get(addr)
                .and_then(|v| v.last())
                .map(|e| e.anchor_lines.clone());
            let mut scan = ResumeScan::NotAttached;
            with_screen(addr, &mut |scr, vt_seq| {
                if vt_seq == 0 || last_scan_seq == Some(vt_seq) {
                    scan = ResumeScan::Unchanged;
                    return;
                }
                let tail = extract_response_tail_anchor(scr);
                let keep_existing = if tail.is_empty() {
                    existing_anchor
                        .as_deref()
                        .is_some_and(|anc| screen_contains_anchor(scr, anc))
                } else {
                    false
                };
                scan = ResumeScan::Scanned {
                    vt_seq,
                    tail,
                    keep_existing,
                };
            });

            match scan {
                ResumeScan::NotAttached => {
                    self.last_resume_scan_vt_seq.remove(addr);
                    if need_save {
                        if let Some(anc) = existing_anchor {
                            if let Some((identity, matched)) =
                                self.find_resumed_entry_for_tail(addr, &anc)
                            {
                                if self.apply_resumed_match(addr, identity, matched, anc) {
                                    changed = true;
                                }
                            } else if self.clear_resumed_entry(addr) {
                                changed = true;
                            }
                        }
                    }
                }
                ResumeScan::Unchanged => {}
                ResumeScan::Scanned {
                    vt_seq,
                    tail,
                    keep_existing,
                } => {
                    self.last_resume_scan_vt_seq.insert(addr.clone(), vt_seq);
                    if !tail.is_empty() {
                        if let Some((identity, matched)) =
                            self.find_resumed_entry_for_tail(addr, &tail)
                        {
                            if self.apply_resumed_match(addr, identity, matched, tail) {
                                changed = true;
                            }
                        } else if self.clear_resumed_entry(addr) {
                            changed = true;
                        }
                    } else if keep_existing {
                        if let Some(anc) = existing_anchor {
                            if let Some((identity, matched)) =
                                self.find_resumed_entry_for_tail(addr, &anc)
                            {
                                if self.apply_resumed_match(addr, identity, matched, anc) {
                                    changed = true;
                                }
                            } else if self.clear_resumed_entry(addr) {
                                changed = true;
                            }
                        }
                    } else if self.clear_resumed_entry(addr) {
                        changed = true;
                    }
                }
            }
        }

        if need_save {
            self.prune(now_secs);
            self.save_to_disk(now_secs);
        }
        ObserveOutcome {
            changed,
            completed_addrs,
        }
    }

    pub fn entries_for(&self, addr: &str) -> &[ReplyTimestampEntry] {
        let key = self.cache_key(addr);
        if let Some(own) = self.entries.get(&key).filter(|v| !v.is_empty()) {
            own.as_slice()
        } else {
            self.resumed_entries
                .get(addr)
                .map(Vec::as_slice)
                .unwrap_or(&[])
        }
    }

    fn latest_for(&self, addr: &str) -> Option<&ReplyTimestampEntry> {
        let key = self.cache_key(addr);
        self.entries.get(&key).and_then(|v| v.last())
    }

    /// Return the latest recorded timestamp only when it still corresponds to `info`'s current turn.
    ///
    /// This prevents stale pre-disconnect cache entries (including persisted `turn == 0` entries
    /// from an older run or earlier turns that rolled out of the Clean-mode Reader window) from
    /// silently attaching to newer unobserved replies via tail fallback or the bottom status bar.
    pub fn latest_for_current_turn(
        &self,
        addr: &str,
        info: &TerminalInfo,
    ) -> Option<&ReplyTimestampEntry> {
        if let Some(latest) = self.latest_for(addr) {
            if info.turn > 0 {
                let matches_current = latest.turn == info.turn
                    || (latest.turn == 0 && self.provisional_turn.get(addr) == Some(&info.turn));
                matches_current.then_some(latest)
            } else {
                (self.provisional_turn.get(addr) == Some(&0)).then_some(latest)
            }
        } else if info.turn == 0
            && info.is_agent()
            && !matches!(
                info.agent_state(),
                AgentState::Working | AgentState::Blocked
            )
        {
            self.resumed_entries.get(addr).and_then(|v| v.last())
        } else {
            None
        }
    }

    fn prune(&mut self, now_secs: u64) {
        prune_map(&mut self.entries, now_secs);
    }

    fn save_to_disk(&self, now_secs: u64) {
        static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
        let Some(ref path) = self.cache_path else {
            return;
        };
        let Some(parent) = path.parent() else {
            return;
        };
        if fs::create_dir_all(parent).is_err() {
            return;
        }
        let file_stem = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("reply-timestamps.json");
        let lock_path = Path::new(parent).join(format!(".{file_stem}.lock"));
        let lock_file = {
            let mut opts = OpenOptions::new();
            opts.read(true).write(true).create(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let Ok(f) = opts.open(&lock_path) else {
                return;
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if f.set_permissions(fs::Permissions::from_mode(0o600))
                    .is_err()
                {
                    return;
                }
            }
            f
        };

        let mut locked = false;
        for _ in 0..25 {
            match lock_file.try_lock() {
                Ok(()) => {
                    locked = true;
                    break;
                }
                Err(fs::TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => return,
            }
        }
        if !locked {
            return;
        }

        let mut merged: HashMap<String, Vec<ReplyTimestampEntry>> = fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<PersistedTimestampCache>(&text).ok())
            .map(|parsed| parsed.terminals)
            .unwrap_or_default();
        for (k, local_list) in &self.entries {
            let disk_list = merged.entry(k.clone()).or_default();
            merge_terminal_entries(disk_list, local_list);
        }
        prune_map(&mut merged, now_secs);

        let payload = PersistedTimestampCache { terminals: merged };
        let Ok(json_bytes) = serde_json::to_vec(&payload) else {
            return;
        };
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".{file_stem}.tmp.{}.{seq}", std::process::id());
        let tmp_path = Path::new(parent).join(tmp_name);
        let write_ok = (|| -> std::io::Result<()> {
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut file = opts.open(&tmp_path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                file.set_permissions(fs::Permissions::from_mode(0o600))?;
            }
            file.write_all(&json_bytes)?;
            file.flush()?;
            Ok(())
        })();
        if write_ok.is_err() || fs::rename(&tmp_path, path).is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TerminalInfo;
    use std::num::NonZeroU16;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn nz(v: u16) -> NonZeroU16 {
        NonZeroU16::new(v).unwrap()
    }

    #[test]
    fn formats_same_day_cross_day_and_leap_day_timestamps() {
        // 2024-02-29 16:05 UTC -> +08:00 is 2024-03-01 00:05; UTC is 2024-02-29 16:05
        let ts = 1_709_222_700u64;
        assert_eq!(format_reply_timestamp(ts, ts + 60, 0), "16:05");
        assert_eq!(format_reply_timestamp(ts, ts + 60, 8 * 3600), "00:05");
        assert_eq!(format_reply_timestamp(ts, ts + 86_400, 0), "02-29 16:05");
        assert_eq!(
            format_reply_timestamp(ts, ts + 86_400, -5 * 3600),
            "02-29 11:05"
        );
        assert_eq!(format_reply_timestamp_short(ts, 8 * 3600), "00:05");
    }

    #[test]
    fn extract_anchor_strips_chrome_elapsed_banner_and_restores_scrollback() {
        let mut parser = vt100::Parser::new(nz(8), nz(60), 20);
        parser.process(b"Older scrollback line 1\r\n");
        parser.process(b"Older scrollback line 2\r\n");
        parser.process(b"> Explain Rust ownership\r\n");
        parser.process(b"Ownership guarantees memory safety.\r\n");
        parser.process(b"Borrow checker enforces it.\r\n");
        parser.process(b"\r\n");
        parser.process("✻ Brewed for 12s\r\n".as_bytes());
        parser.process("────────────────────────────────────\r\n".as_bytes());
        parser.process("❯ \r\n".as_bytes());
        parser.process(b"? for shortcuts\r\n");
        parser.screen_mut().set_scrollback(1);

        let anchor = extract_response_tail_anchor(parser.screen_mut());
        assert_eq!(parser.screen().scrollback(), 1);
        assert_eq!(
            anchor,
            vec![
                "Ownership guarantees memory safety.".to_string(),
                "Borrow checker enforces it.".to_string()
            ]
        );

        let mut prompt_only = vt100::Parser::new(nz(6), nz(40), 0);
        prompt_only.process("> What is 2+2?\r\n".as_bytes());
        assert!(extract_response_tail_anchor(prompt_only.screen_mut()).is_empty());

        // An unanswered follow-up prompt below an earlier reply must return empty instead
        // of popping the prompt and stealing Turn 1's lines.
        let mut unanswered = vt100::Parser::new(nz(10), nz(50), 0);
        unanswered.process(b"> First?\r\nTurn 1 answer.\r\n\r\n> Second question\r\n");
        assert!(extract_response_tail_anchor(unanswered.screen_mut()).is_empty());
    }

    #[test]
    fn overlay_placement_respects_blank_rows_scrollback_cursor_and_monotonicity() {
        let mut parser = vt100::Parser::new(nz(14), nz(50), 20);
        parser.process(b"> First question\r\n");
        parser.process(b"  Shared answer.\r\n");
        parser.process(b"\r\n");
        parser.process(b"> Second question\r\n");
        parser.process(b"  Shared answer.\r\n");
        parser.process(b"\r\n");
        parser.process("❯ \r\n".as_bytes());

        // Cursor sits on row 7; blank separator rows are row 2 (Turn 1) and row 5 (Turn 2).
        let base_secs = 1_700_000_000u64;
        let entries = vec![
            ReplyTimestampEntry {
                turn: 1,
                completed_at_secs: base_secs,
                anchor_lines: vec!["> First question".to_string(), "Shared answer.".to_string()],
                ..Default::default()
            },
            ReplyTimestampEntry {
                turn: 2,
                completed_at_secs: base_secs + 120,
                anchor_lines: vec![
                    "> Second question".to_string(),
                    "Shared answer.".to_string(),
                ],
                ..Default::default()
            },
        ];

        let overlays = compute_vt_timestamp_overlays(
            parser.screen(),
            0,
            14,
            50,
            0,
            &entries,
            false,
            base_secs + 180,
            0,
        )
        .expect("should place both overlays");
        assert_eq!(
            overlays[2],
            Some(VtTimestampOverlay {
                col: 2,
                text: format_reply_timestamp(base_secs, base_secs + 180, 0),
            })
        );
        assert_eq!(
            overlays[5],
            Some(VtTimestampOverlay {
                col: 2,
                text: format_reply_timestamp(base_secs + 120, base_secs + 180, 0),
            })
        );

        // Non-blank target row or colored background must be skipped.
        let mut tight = vt100::Parser::new(nz(6), nz(40), 0);
        tight.process(b"Answer text.\r\n\x1b[44m   \x1b[0m\r\n");
        let tight_entries = vec![ReplyTimestampEntry {
            turn: 1,
            completed_at_secs: base_secs,
            anchor_lines: vec!["Answer text.".to_string()],
            ..Default::default()
        }];
        assert!(compute_vt_timestamp_overlays(
            tight.screen(),
            0,
            6,
            40,
            0,
            &tight_entries,
            false,
            base_secs,
            0,
        )
        .is_none());

        // Cursor on the blank row prevents placing overlay over hardware cursor.
        let mut cursor_blank = vt100::Parser::new(nz(6), nz(40), 0);
        cursor_blank.process(b"Answer text.\r\n");
        assert!(compute_vt_timestamp_overlays(
            cursor_blank.screen(),
            0,
            6,
            40,
            0,
            &tight_entries,
            false,
            base_secs,
            0,
        )
        .is_none());
    }

    #[test]
    fn store_tracks_transitions_defers_background_attach_and_persists_cleanly() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!("herdr-tui-ts-test-{unique}"));
        let cache_path = tmp_dir.join("reply-timestamps.json");

        let mut world = World::default();
        world.terminals.insert(
            "t1".to_string(),
            TerminalInfo {
                address: "t1".to_string(),
                status_app: Some("codex".to_string()),
                status_word: Some("idle".to_string()),
                turn: 5,
                ..Default::default()
            },
        );
        world.terminals.insert(
            "t2".to_string(),
            TerminalInfo {
                address: "t2".to_string(),
                status_app: Some("claude".to_string()),
                status_word: Some("working".to_string()),
                turn: 0,
                ..Default::default()
            },
        );

        let mut store = ReplyTimestampStore::load_from_path(Some(cache_path.clone()));
        store.seed_from_world(&world);
        assert!(store.entries_for("t1").is_empty());

        let t0 = Instant::now();
        let mut scr1 = vt100::Parser::new(nz(10), nz(60), 0);
        scr1.process(b"> First?\r\nDone 1.\r\n\r\n");
        let mut scr2 = vt100::Parser::new(nz(10), nz(60), 0);
        scr2.process(b"> Second?\r\nDone 2.\r\n\r\n");

        // Blocked transition must NOT record a completion timestamp.
        let now_secs = crate::usage::now_unix_secs();
        world.terminals.get_mut("t2").unwrap().status_word = Some("blocked".to_string());
        let mut seq1 = 1u64;
        assert!(
            !store
                .observe_world(
                    &world,
                    |addr, cb| {
                        if addr == "t1" {
                            cb(scr1.screen_mut(), seq1);
                        }
                    },
                    Some("t1"),
                    Some(1),
                    t0,
                    now_secs.saturating_sub(100),
                )
                .changed
        );
        assert!(store.entries_for("t2").is_empty());

        // t2 resumes Working and settles while not yet attached; t1 advances turn.
        world.terminals.get_mut("t2").unwrap().status_word = Some("working".to_string());
        let _ = store.observe_world(
            &world,
            |addr, cb| {
                if addr == "t1" {
                    cb(scr1.screen_mut(), seq1);
                }
            },
            Some("t1"),
            Some(1),
            t0 + Duration::from_millis(10),
            now_secs.saturating_sub(90),
        );
        world.terminals.get_mut("t2").unwrap().status_word = Some("idle".to_string());
        world.terminals.get_mut("t2").unwrap().turn = 1;
        assert!(
            store
                .observe_world(
                    &world,
                    |addr, cb| {
                        if addr == "t1" {
                            cb(scr1.screen_mut(), seq1);
                        }
                    },
                    Some("t1"),
                    Some(1),
                    t0 + Duration::from_millis(20),
                    now_secs.saturating_sub(80),
                )
                .changed
        );
        assert_eq!(store.entries_for("t2").len(), 1);
        assert!(store.entries_for("t2")[0].anchor_lines.is_empty());

        // Switching to t2 attaches scr2 -> hydrates deferred anchor cleanly even after input.
        assert!(
            store
                .observe_world(
                    &world,
                    |addr, cb| match addr {
                        "t1" => cb(scr1.screen_mut(), seq1),
                        "t2" => cb(scr2.screen_mut(), 1),
                        _ => {}
                    },
                    Some("t2"),
                    Some(2),
                    t0 + Duration::from_millis(100),
                    now_secs.saturating_sub(79),
                )
                .changed
        );
        assert_eq!(
            store.entries_for("t2")[0].anchor_lines,
            vec!["Done 2.".to_string()]
        );

        // t1 Working -> Idle with late prompt refinement, then input freezes refinement.
        world.terminals.get_mut("t1").unwrap().status_word = Some("working".to_string());
        let _ = store.observe_world(
            &world,
            |addr, cb| {
                if addr == "t1" {
                    cb(scr1.screen_mut(), seq1);
                }
            },
            Some("t1"),
            Some(2),
            t0 + Duration::from_millis(120),
            now_secs.saturating_sub(50),
        );
        scr1.process(b"> Next?\r\nStreamed reply.\r\n");
        seq1 += 1;
        world.terminals.get_mut("t1").unwrap().status_word = Some("idle".to_string());
        world.terminals.get_mut("t1").unwrap().turn = 6;
        let t1_completed = now_secs.saturating_sub(40);
        assert!(
            store
                .observe_world(
                    &world,
                    |addr, cb| {
                        if addr == "t1" {
                            cb(scr1.screen_mut(), seq1);
                        }
                    },
                    Some("t1"),
                    Some(2),
                    t0 + Duration::from_millis(150),
                    t1_completed,
                )
                .changed
        );
        // Duplicate turn notification within 3s must NOT duplicate entry or overwrite timestamp.
        world.terminals.get_mut("t1").unwrap().status_word = Some("done".to_string());
        let _ = store.observe_world(
            &world,
            |addr, cb| {
                if addr == "t1" {
                    cb(scr1.screen_mut(), seq1);
                }
            },
            Some("t1"),
            Some(2),
            t0 + Duration::from_millis(180),
            t1_completed + 2,
        );
        assert_eq!(store.entries_for("t1").len(), 1);
        assert_eq!(store.entries_for("t1")[0].completed_at_secs, t1_completed);

        // Reload from disk and verify persisted entries (and 7-day pruning).
        let mut reloaded = ReplyTimestampStore::load_from_path(Some(cache_path));
        assert_eq!(reloaded.entries_for("t2").len(), 1);
        assert_eq!(
            reloaded.entries_for("t2")[0].anchor_lines,
            vec!["Done 2.".to_string()]
        );
        reloaded.prune(now_secs + 8 * 86_400);
        assert!(reloaded.entries_for("t2").is_empty());
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn status_settling_before_turn_advance_preserves_previous_reply() {
        let now_secs = crate::usage::now_unix_secs();
        let t0 = Instant::now();
        let mut world = World::default();
        world.terminals.insert(
            "t1".to_string(),
            TerminalInfo {
                address: "t1".to_string(),
                status_app: Some("codex".to_string()),
                status_word: Some("working".to_string()),
                turn: 0,
                ..Default::default()
            },
        );

        let mut store = ReplyTimestampStore::load_from_path(None);
        store.seed_from_world(&world);

        // Turn 1 completes with `turn = 1` + `status = idle` at T1.
        let mut scr = vt100::Parser::new(nz(12), nz(60), 0);
        scr.process(b"> Q1\r\nReply 1.\r\n\r\n");
        let t1_at = now_secs.saturating_sub(60);
        world.terminals.get_mut("t1").unwrap().status_word = Some("idle".to_string());
        world.terminals.get_mut("t1").unwrap().turn = 1;
        assert!(
            store
                .observe_world(
                    &world,
                    |addr, cb| {
                        if addr == "t1" {
                            cb(scr.screen_mut(), 1);
                        }
                    },
                    Some("t1"),
                    Some(1),
                    t0,
                    t1_at,
                )
                .changed
        );
        assert_eq!(
            store.entries_for("t1"),
            &[ReplyTimestampEntry {
                turn: 1,
                completed_at_secs: t1_at,
                anchor_lines: vec!["Reply 1.".to_string()],
                ..Default::default()
            }]
        );

        // Turn 2 starts working (still turn = 1), then `status = idle` arrives BEFORE `turn = 2`.
        world.terminals.get_mut("t1").unwrap().status_word = Some("working".to_string());
        let _ = store.observe_world(
            &world,
            |addr, cb| {
                if addr == "t1" {
                    cb(scr.screen_mut(), 1);
                }
            },
            Some("t1"),
            Some(2),
            t0 + Duration::from_millis(50),
            t1_at + 10,
        );
        scr.process(b"> Q2\r\nReply 2.\r\n\r\n");
        let t2_at = now_secs.saturating_sub(20);
        world.terminals.get_mut("t1").unwrap().status_word = Some("idle".to_string());
        assert!(
            store
                .observe_world(
                    &world,
                    |addr, cb| {
                        if addr == "t1" {
                            cb(scr.screen_mut(), 2);
                        }
                    },
                    Some("t1"),
                    Some(2),
                    t0 + Duration::from_millis(100),
                    t2_at,
                )
                .changed
        );
        // Turn 1 must remain completely untouched while Turn 2 is recorded provisionally.
        assert_eq!(
            store.entries_for("t1"),
            &[
                ReplyTimestampEntry {
                    turn: 1,
                    completed_at_secs: t1_at,
                    anchor_lines: vec!["Reply 1.".to_string()],
                    ..Default::default()
                },
                ReplyTimestampEntry {
                    turn: 0,
                    completed_at_secs: t2_at,
                    anchor_lines: vec!["Reply 2.".to_string()],
                    ..Default::default()
                },
            ]
        );

        // Separate `turn = 2` event arrives next and upgrades the provisional entry cleanly.
        world.terminals.get_mut("t1").unwrap().turn = 2;
        assert!(
            store
                .observe_world(
                    &world,
                    |addr, cb| {
                        if addr == "t1" {
                            cb(scr.screen_mut(), 2);
                        }
                    },
                    Some("t1"),
                    Some(2),
                    t0 + Duration::from_millis(120),
                    t2_at + 1,
                )
                .changed
        );
        assert_eq!(
            store.entries_for("t1"),
            &[
                ReplyTimestampEntry {
                    turn: 1,
                    completed_at_secs: t1_at,
                    anchor_lines: vec!["Reply 1.".to_string()],
                    ..Default::default()
                },
                ReplyTimestampEntry {
                    turn: 2,
                    completed_at_secs: t2_at,
                    anchor_lines: vec!["Reply 2.".to_string()],
                    ..Default::default()
                },
            ]
        );
    }

    #[test]
    fn concurrent_clients_merge_cache_without_losing_updates_and_enforce_0600() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!("herdr-tui-ts-merge-{unique}"));
        let cache_path = tmp_dir.join("reply-timestamps.json");
        let now_secs = crate::usage::now_unix_secs();
        let t0 = Instant::now();

        let make_world = |addr: &str, status: &str, turn: u64| {
            let mut w = World::default();
            w.terminals.insert(
                addr.to_string(),
                TerminalInfo {
                    address: addr.to_string(),
                    status_app: Some("codex".to_string()),
                    status_word: Some(status.to_string()),
                    turn,
                    ..Default::default()
                },
            );
            w
        };

        // Two default-session clients start from empty cache and observe different terminals.
        let mut client_a = ReplyTimestampStore::load_from_path(Some(cache_path.clone()));
        let mut client_b = ReplyTimestampStore::load_from_path(Some(cache_path.clone()));
        let mut world_a = make_world("tA", "working", 0);
        let mut world_b = make_world("tB", "working", 0);
        client_a.seed_from_world(&world_a);
        client_b.seed_from_world(&world_b);

        let mut scr_a = vt100::Parser::new(nz(8), nz(40), 0);
        scr_a.process(b"Answer A.\r\n\r\n");
        let mut scr_b = vt100::Parser::new(nz(8), nz(40), 0);
        scr_b.process(b"Answer B.\r\n\r\n");

        world_a.terminals.get_mut("tA").unwrap().status_word = Some("idle".to_string());
        world_a.terminals.get_mut("tA").unwrap().turn = 1;
        assert!(
            client_a
                .observe_world(
                    &world_a,
                    |addr, cb| {
                        if addr == "tA" {
                            cb(scr_a.screen_mut(), 1);
                        }
                    },
                    Some("tA"),
                    Some(1),
                    t0,
                    now_secs.saturating_sub(20),
                )
                .changed
        );

        world_b.terminals.get_mut("tB").unwrap().status_word = Some("idle".to_string());
        world_b.terminals.get_mut("tB").unwrap().turn = 1;
        assert!(
            client_b
                .observe_world(
                    &world_b,
                    |addr, cb| {
                        if addr == "tB" {
                            cb(scr_b.screen_mut(), 1);
                        }
                    },
                    Some("tB"),
                    Some(1),
                    t0,
                    now_secs.saturating_sub(15),
                )
                .changed
        );

        // Two session-scoped clients sharing terminal name "t1" stay isolated.
        let mut sess_work = ReplyTimestampStore::load_from_path_with_session(
            Some(cache_path.clone()),
            Some("work"),
        );
        let mut sess_other = ReplyTimestampStore::load_from_path_with_session(
            Some(cache_path.clone()),
            Some("other"),
        );
        let mut w_work = make_world("t1", "working", 0);
        let mut w_other = make_world("t1", "working", 0);
        sess_work.seed_from_world(&w_work);
        sess_other.seed_from_world(&w_other);
        w_work.terminals.get_mut("t1").unwrap().status_word = Some("idle".to_string());
        w_work.terminals.get_mut("t1").unwrap().turn = 1;
        w_other.terminals.get_mut("t1").unwrap().status_word = Some("idle".to_string());
        w_other.terminals.get_mut("t1").unwrap().turn = 1;
        assert!(
            sess_work
                .observe_world(
                    &w_work,
                    |addr, cb| {
                        if addr == "t1" {
                            cb(scr_a.screen_mut(), 1);
                        }
                    },
                    Some("t1"),
                    Some(1),
                    t0,
                    now_secs.saturating_sub(10),
                )
                .changed
        );
        assert!(
            sess_other
                .observe_world(
                    &w_other,
                    |addr, cb| {
                        if addr == "t1" {
                            cb(scr_b.screen_mut(), 1);
                        }
                    },
                    Some("t1"),
                    Some(1),
                    t0,
                    now_secs.saturating_sub(5),
                )
                .changed
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&cache_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let reloaded = ReplyTimestampStore::load_from_path(Some(cache_path.clone()));
        assert_eq!(
            reloaded.entries_for("tA")[0].anchor_lines,
            vec!["Answer A.".to_string()]
        );
        assert_eq!(
            reloaded.entries_for("tB")[0].anchor_lines,
            vec!["Answer B.".to_string()]
        );
        let reloaded_work = ReplyTimestampStore::load_from_path_with_session(
            Some(cache_path.clone()),
            Some("work"),
        );
        let reloaded_other =
            ReplyTimestampStore::load_from_path_with_session(Some(cache_path), Some("other"));
        assert_eq!(
            reloaded_work.entries_for("t1")[0].anchor_lines,
            vec!["Answer A.".to_string()]
        );
        assert_eq!(
            reloaded_other.entries_for("t1")[0].anchor_lines,
            vec!["Answer B.".to_string()]
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn latest_for_current_turn_guards_against_stale_or_reconnected_turns() {
        let now = crate::usage::now_unix_secs();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!(
            "herdr-tui-latest-turn-{}-{}",
            std::process::id(),
            nanos
        ));
        let _ = fs::create_dir_all(&tmp_dir);
        let cache_path = tmp_dir.join("reply-timestamps.json");

        // Case 1: active in-process turn == 0 completion + disk reload mismatch.
        let mut world = World::default();
        world.terminals.insert(
            "t1".to_string(),
            TerminalInfo {
                address: "t1".to_string(),
                status_app: Some("codex".to_string()),
                status_word: Some("working".to_string()),
                turn: 0,
                ..Default::default()
            },
        );
        // Case 2: exact turn > 0 completion + stale turn advance after reconnect.
        world.terminals.insert(
            "t2".to_string(),
            TerminalInfo {
                address: "t2".to_string(),
                status_app: Some("codex".to_string()),
                status_word: Some("working".to_string()),
                turn: 4,
                ..Default::default()
            },
        );

        let mut store = ReplyTimestampStore::load_from_path(Some(cache_path.clone()));
        store.seed_from_world(&world);

        let mut p1 = vt100::Parser::new(
            std::num::NonZeroU16::new(10).unwrap(),
            std::num::NonZeroU16::new(80).unwrap(),
            0,
        );
        p1.process(b"\xe2\x80\xba Question\r\n\r\nProvisional answer.\r\n\r\n");
        let mut p2 = vt100::Parser::new(
            std::num::NonZeroU16::new(10).unwrap(),
            std::num::NonZeroU16::new(80).unwrap(),
            0,
        );
        p2.process(b"\xe2\x80\xba Q5\r\n\r\nTurn five answer.\r\n\r\n");

        world.terminals.get_mut("t1").unwrap().status_word = Some("idle".to_string());
        world.terminals.get_mut("t2").unwrap().status_word = Some("idle".to_string());
        world.terminals.get_mut("t2").unwrap().turn = 5;

        let t_now = Instant::now();
        let obs = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| match addr {
                "t1" => cb(p1.screen_mut(), 1),
                "t2" => cb(p2.screen_mut(), 1),
                _ => {}
            },
            Some("t1"),
            None,
            t_now,
            now,
        );
        assert!(obs.changed);
        assert!(obs.completed_addrs.contains(&"t1".to_string()));
        assert!(obs.completed_addrs.contains(&"t2".to_string()));

        // Live provisional completion at turn == 0 matches turn == 0.
        let t1_turn0 = world.terminals["t1"].clone();
        assert!(store.latest_for_current_turn("t1", &t1_turn0).is_some());

        // Live provisional turn == 0 completion upgraded to provisional info.turn > 0 matches info.turn.
        store.provisional_turn.insert("t1".to_string(), 2);
        let mut t1_turn2 = t1_turn0.clone();
        t1_turn2.turn = 2;
        assert!(store.latest_for_current_turn("t1", &t1_turn2).is_some());
        let mut t1_turn3 = t1_turn0.clone();
        t1_turn3.turn = 3;
        assert!(store.latest_for_current_turn("t1", &t1_turn3).is_none());

        // Exact turn > 0 match works both live and after disk reload.
        let t2_turn5 = world.terminals["t2"].clone();
        assert!(store.latest_for_current_turn("t2", &t2_turn5).is_some());

        let reloaded = ReplyTimestampStore::load_from_path(Some(cache_path));
        assert_eq!(reloaded.entries_for("t1")[0].turn, 0);
        // Persisted turn == 0 entry after reconnect has no in-process provisional_turn -> None.
        assert!(reloaded.latest_for_current_turn("t1", &t1_turn0).is_none());
        assert!(reloaded.latest_for_current_turn("t1", &t1_turn2).is_none());
        // Persisted turn == 5 entry matches turn == 5, but NOT newer unobserved turn == 6.
        assert!(reloaded.latest_for_current_turn("t2", &t2_turn5).is_some());
        let mut t2_turn6 = t2_turn5;
        t2_turn6.turn = 6;
        assert!(reloaded.latest_for_current_turn("t2", &t2_turn6).is_none());

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn seed_from_world_uses_status_ms_without_overwriting_existing_turns_and_captures_anchors() {
        let now_secs = crate::usage::now_unix_secs();
        let seed_secs = now_secs.saturating_sub(120);
        let cached_secs = now_secs.saturating_sub(300);

        let mut world = World::default();
        world.terminals.insert(
            "t_seeded".to_string(),
            TerminalInfo {
                address: "t_seeded".to_string(),
                status_app: Some("antigravity".to_string()),
                status_word: Some("done".to_string()),
                status_ms: Some(seed_secs * 1000),
                turn: 4,
                ..Default::default()
            },
        );
        world.terminals.insert(
            "t_cached".to_string(),
            TerminalInfo {
                address: "t_cached".to_string(),
                status_app: Some("codex".to_string()),
                status_word: Some("idle".to_string()),
                status_ms: Some(seed_secs * 1000),
                turn: 2,
                ..Default::default()
            },
        );
        world.terminals.insert(
            "t_working".to_string(),
            TerminalInfo {
                address: "t_working".to_string(),
                status_app: Some("codex".to_string()),
                status_word: Some("working".to_string()),
                status_ms: Some(seed_secs * 1000),
                turn: 3,
                ..Default::default()
            },
        );

        let mut store = ReplyTimestampStore::load_from_path(None);
        store.entries.insert(
            "t_cached".to_string(),
            vec![ReplyTimestampEntry {
                turn: 2,
                completed_at_secs: cached_secs,
                anchor_lines: vec!["Cached answer.".to_string()],
                context_tokens: Some(42_000),
                context_window: None,
            }],
        );

        store.seed_from_world(&world);
        assert_eq!(store.entries_for("t_seeded").len(), 1);
        assert_eq!(store.entries_for("t_seeded")[0].turn, 4);
        assert_eq!(
            store.entries_for("t_seeded")[0].completed_at_secs,
            seed_secs
        );
        assert!(store.entries_for("t_seeded")[0].anchor_lines.is_empty());
        // Existing turn == 2 entry must NOT be overwritten
        assert_eq!(
            store.entries_for("t_cached")[0].completed_at_secs,
            cached_secs
        );
        // Working terminal must NOT be seeded
        assert!(store.entries_for("t_working").is_empty());

        // Once t_seeded attaches its screen, pending_anchors hydrates anchor_lines cleanly
        let mut scr = vt100::Parser::new(nz(8), nz(60), 0);
        scr.process(b"> Question\r\nSeeded screen answer.\r\n\r\n");
        let obs = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_seeded" {
                    cb(scr.screen_mut(), 1);
                }
            },
            Some("t_seeded"),
            None,
            Instant::now(),
            now_secs,
        );
        assert!(obs.changed);
        assert_eq!(
            store.entries_for("t_seeded")[0].anchor_lines,
            vec!["Seeded screen answer.".to_string()]
        );
    }

    #[test]
    fn cjk_cross_width_reflow_and_live_tail_fallback_overlays_work_cleanly() {
        let base_secs = 1_700_000_000u64;
        // 1. Wide -> Narrow reflow: anchor recorded at 200 cols splits across 2 CJK lines at 86 cols
        let wide_line =
            "這是一段跨越視窗寬度重新折行的中文回答內容，用於驗證寬窄切換不會遺失定位點。"
                .to_string();
        assert!(match_anchor_tail(
            &[
                "這是一段跨越視窗寬度重新折行的中文回答內容，".to_string(),
                "用於驗證寬窄切換不會遺失定位點。".to_string(),
            ],
            std::slice::from_ref(&wide_line),
        ));

        // Narrow -> Wide reflow: 2 CJK anchor lines recorded at 86 cols merge into 1 line at 200 cols
        let narrow_anchors = vec![
            "這是一段跨越視窗寬度重新折行的中文回答內容，".to_string(),
            "用於驗證寬窄切換不會遺失定位點。".to_string(),
        ];
        assert!(match_anchor_tail(
            std::slice::from_ref(&wide_line),
            &narrow_anchors
        ));

        let mut narrow_scr = vt100::Parser::new(nz(10), nz(48), 0);
        narrow_scr.process("> 提問\r\n這是一段跨越視窗寬度重新折行的中文回答內容，\r\n用於驗證寬窄切換不會遺失定位點。\r\n\r\n".as_bytes());
        let wide_entries = vec![ReplyTimestampEntry {
            turn: 1,
            completed_at_secs: base_secs,
            anchor_lines: vec![wide_line],
            ..Default::default()
        }];
        let ov_reflow = compute_vt_timestamp_overlays(
            narrow_scr.screen(),
            0,
            10,
            48,
            0,
            &wide_entries,
            false,
            base_secs + 60,
            0,
        )
        .expect("reflowed CJK line should still match without tail fallback");
        assert!(ov_reflow[3].is_some());

        // 2. Live tail fallback places ONLY when allow_tail_fallback == true and screen ends with reply
        let mut fallback_scr = vt100::Parser::new(nz(8), nz(50), 0);
        fallback_scr.process(b"> Q\r\nWrapped differently after resize.\r\n\r\n\xe2\x9d\xaf \r\n");
        let unmatched = vec![ReplyTimestampEntry {
            turn: 2,
            completed_at_secs: base_secs,
            anchor_lines: vec!["completely-different-line".to_string()],
            context_tokens: Some(154_000),
            ..Default::default()
        }];
        assert!(compute_vt_timestamp_overlays(
            fallback_scr.screen(),
            0,
            8,
            50,
            0,
            &unmatched,
            false,
            base_secs + 60,
            0,
        )
        .is_none());
        let ov_fb = compute_vt_timestamp_overlays(
            fallback_scr.screen(),
            0,
            8,
            50,
            0,
            &unmatched,
            true,
            base_secs + 60,
            0,
        )
        .expect("tail fallback places settled current reply");
        assert!(ov_fb[2]
            .as_ref()
            .is_some_and(|o| o.text.contains("ctx 154k")));

        // Screen ending in an unanswered user prompt must NOT receive tail fallback
        let mut prompt_scr = vt100::Parser::new(nz(8), nz(50), 0);
        prompt_scr.process(b"> Q1\r\nOld answer.\r\n\r\n> Unanswered follow-up?\r\n");
        assert!(compute_vt_timestamp_overlays(
            prompt_scr.screen(),
            0,
            8,
            50,
            0,
            &unmatched,
            true,
            base_secs + 60,
            0,
        )
        .is_none());
    }

    #[test]
    fn formats_context_usage_candidates_and_persists_current_turn_context() {
        let base_secs = 1_709_222_700u64;
        assert_eq!(format_context_usage(154_000, None), "ctx 154k");
        assert_eq!(
            format_context_usage(22_431, Some(475_000)),
            "ctx 22k/475k (5%)"
        );
        assert_eq!(
            format_context_usage_compact(22_431, Some(475_000)),
            "ctx 22k/475k"
        );

        let entry_with_win = ReplyTimestampEntry {
            turn: 3,
            completed_at_secs: base_secs,
            anchor_lines: vec!["Done.".to_string()],
            context_tokens: Some(22_431),
            context_window: Some(475_000),
        };
        assert_eq!(
            format_reply_meta_full(&entry_with_win, base_secs + 60, 0),
            "16:05 · ctx 22k/475k (5%)"
        );
        assert_eq!(
            format_reply_meta_for_width(&entry_with_win, base_secs + 60, 0, 26),
            "16:05 · ctx 22k/475k (5%)"
        );
        assert_eq!(
            format_reply_meta_for_width(&entry_with_win, base_secs + 60, 0, 20),
            "16:05 · ctx 22k/475k"
        );
        assert_eq!(
            format_reply_meta_for_width(&entry_with_win, base_secs + 60, 0, 15),
            "16:05 · ctx 22k"
        );
        assert_eq!(
            format_reply_meta_for_width(&entry_with_win, base_secs + 86_400, 0, 6),
            "16:05"
        );

        let candidates =
            build_bottom_bar_reply_candidates(Some(&entry_with_win), None, base_secs + 86_400, 0);
        assert_eq!(
            candidates,
            vec![
                "02-29 16:05 · ctx 22k/475k (5%)".to_string(),
                "02-29 16:05 · ctx 22k/475k".to_string(),
                "02-29 16:05 · ctx 22k".to_string(),
                "16:05 · ctx 22k".to_string(),
                "02-29 16:05".to_string(),
                "16:05".to_string(),
            ]
        );

        let now = crate::usage::now_unix_secs();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!("herdr-tui-ctx-store-{nanos}"));
        let cache_path = tmp_dir.join("reply-timestamps.json");
        let mut world = World::default();
        let info = TerminalInfo {
            address: "t1".to_string(),
            status_app: Some("codex".to_string()),
            status_word: Some("done".to_string()),
            status_ms: Some(now.saturating_sub(15) * 1000),
            turn: 3,
            ..Default::default()
        };
        world.terminals.insert("t1".to_string(), info.clone());
        let mut store = ReplyTimestampStore::load_from_path(Some(cache_path.clone()));
        store.seed_from_world(&world);
        assert!(store.update_latest_context_for_current_turn(
            "t1",
            &info,
            crate::usage::ContextUsage {
                tokens: 154_000,
                window: Some(475_000),
            },
            now,
        ));
        let reloaded = ReplyTimestampStore::load_from_path(Some(cache_path));
        assert_eq!(reloaded.entries_for("t1")[0].context_tokens, Some(154_000));
        assert_eq!(reloaded.entries_for("t1")[0].context_window, Some(475_000));
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn strips_footer_banners_below_input_box_and_self_heals_poisoned_cache() {
        let now = crate::usage::now_unix_secs();

        // 1. Live screen with framed `>` prompt followed by Swarm, timer, or unknown widget banners
        let feed_screen = |banner: &str, prompt: &str| {
            let mut parser = vt100::Parser::new(
                std::num::NonZeroU16::new(14).unwrap(),
                std::num::NonZeroU16::new(86).unwrap(),
                0,
            );
            let rule = "─".repeat(86);
            let lines = [
                "First line of the reply.",
                "Final response tail line.",
                "",
                &rule,
                prompt,
                &rule,
                banner,
                &rule,
                "? for shortcuts",
            ];
            let mut payload = lines.join("\r\n");
            // Keep cursor on the prompt row (row 4, col 2) just like live terminal apps.
            payload.push_str("\x1b[5;3H");
            parser.process(payload.as_bytes());
            parser
        };

        let swarm_banner =
            "  ● Swarm(Track PR #42 review and …)  Done · 6 posts · alt+s board · alt+x dismiss";
        let timer_banner = "  ● [16:09:37] 2m timer running";
        let unknown_banner = "  custom trailing status widget";

        for (banner, prompt) in [
            (swarm_banner, ">"),
            (timer_banner, "> "),
            (unknown_banner, "> Type a message"),
        ] {
            let mut parser = feed_screen(banner, prompt);
            let anchor = extract_response_tail_anchor(parser.screen_mut());
            assert_eq!(
                anchor,
                vec![
                    "First line of the reply.".to_string(),
                    "Final response tail line.".to_string(),
                ],
                "banner={banner:?}"
            );
        }

        // Empty blockquote line framed by Markdown `---` rules must anchor on Final conclusion.
        let mut split_parser = vt100::Parser::new(
            std::num::NonZeroU16::new(14).unwrap(),
            std::num::NonZeroU16::new(86).unwrap(),
            0,
        );
        split_parser.process(
            b"Intro\r\n---\r\n>\r\n> Quoted warning.\r\n---\r\nFinal conclusion.\x1b[7;1H",
        );
        assert_eq!(
            extract_response_tail_anchor(split_parser.screen_mut()),
            vec!["Final conclusion.".to_string()]
        );

        // 2. Poisoned cached Swarm anchor is ignored and falls back to blank row 2 under row 1
        let parser_swarm = feed_screen(swarm_banner, ">");
        let poisoned_entries = [ReplyTimestampEntry {
            turn: 24,
            completed_at_secs: now.saturating_sub(30),
            anchor_lines: vec![
                "● Swarm(Track PR #42 review and …) Done · 6 posts · alt+s board · alt+x dismiss"
                    .to_string(),
            ],
            context_tokens: Some(362_000),
            context_window: None,
        }];
        let overlays = compute_vt_timestamp_overlays(
            parser_swarm.screen(),
            0,
            14,
            86,
            0,
            &poisoned_entries,
            true,
            now,
            0,
        )
        .expect("fallback overlay should be placed");
        assert!(
            overlays[2].is_some(),
            "timestamp should land on blank separator row 2 directly under response tail"
        );
        assert!(overlays[2].as_ref().unwrap().text.contains("ctx 362k"));
        assert!(overlays[6].is_none());

        // 3. Reloading persisted cache clears poisoned chrome-only anchors while keeping timestamp & ctx
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!("herdr-tui-heal-cache-{nanos}"));
        fs::create_dir_all(&tmp_dir).unwrap();
        let cache_path = tmp_dir.join("reply-timestamps.json");
        let raw_json = serde_json::json!({
            "terminals": {
                "t1": [
                    {
                        "turn": 24,
                        "completed_at_secs": now.saturating_sub(60),
                        "anchor_lines": [
                            "● Swarm(Track PR #42 review and …) Done · 6 posts · alt+s board · alt+x dismiss"
                        ],
                        "context_tokens": 362049
                    },
                    {
                        "turn": 25,
                        "completed_at_secs": now.saturating_sub(30),
                        "anchor_lines": ["> Valid markdown blockquote."],
                        "context_tokens": 120000
                    }
                ]
            }
        });
        fs::write(&cache_path, serde_json::to_string(&raw_json).unwrap()).unwrap();
        let healed = ReplyTimestampStore::load_from_path(Some(cache_path));
        let t1_entries = healed.entries_for("t1");
        assert_eq!(t1_entries.len(), 2);
        assert!(t1_entries[0].anchor_lines.is_empty());
        assert_eq!(t1_entries[0].completed_at_secs, now.saturating_sub(60));
        assert_eq!(t1_entries[0].context_tokens, Some(362_049));
        assert_eq!(
            t1_entries[1].anchor_lines,
            vec!["> Valid markdown blockquote.".to_string()]
        );
        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn cross_terminal_resume_recovers_timestamp_and_context_without_persisting() {
        let now = crate::usage::now_unix_secs();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!(
            "herdr-tui-cross-resume-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&tmp_dir).unwrap();
        let cache_path = tmp_dir.join("reply-timestamps.json");

        let t48_secs = now.saturating_sub(7_200);
        let t49_secs = now.saturating_sub(3_600);
        let startup_secs = now.saturating_sub(15);

        let line1 = "Verification passed with zero warnings across all modules.".to_string();
        let swarm_tip =
            "Run /swarm board (default shortcut alt+s) to open the live board.".to_string();
        let raw_json = serde_json::json!({
            "terminals": {
                "t_old": [
                    {
                        "turn": 48,
                        "completed_at_secs": t48_secs,
                        "anchor_lines": [line1, swarm_tip]
                    },
                    {
                        "turn": 49,
                        "completed_at_secs": t49_secs,
                        "anchor_lines": [line1, swarm_tip],
                        "context_tokens": 427_000
                    }
                ]
            }
        });
        fs::write(&cache_path, serde_json::to_string(&raw_json).unwrap()).unwrap();

        let mut store = ReplyTimestampStore::load_from_path(Some(cache_path.clone()));
        let mut world = World::default();
        let t_new_info = TerminalInfo {
            address: "t_new".to_string(),
            status_app: Some("antigravity".to_string()),
            status_word: Some("idle".to_string()),
            status_ms: Some(startup_secs * 1000),
            turn: 0,
            ..Default::default()
        };
        world
            .terminals
            .insert("t_new".to_string(), t_new_info.clone());
        store.seed_from_world(&world);
        assert!(store.entries_for("t_new").is_empty());

        let mut scr = vt100::Parser::new(nz(12), nz(86), 0);
        let rule = "─".repeat(86);
        let payload = [
            "  Verification passed with zero warnings across all modules.",
            "  Run /swarm board (default shortcut alt+s) to open the live board.",
            "",
            &rule,
            ">",
            &rule,
            "? for shortcuts",
        ]
        .join("\r\n");
        scr.process(payload.as_bytes());
        scr.process(b"\x1b[5;3H");

        let obs = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr.screen_mut(), 1);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs.changed);
        assert!(obs.completed_addrs.is_empty());

        let recovered_entries = store.entries_for("t_new");
        assert_eq!(recovered_entries.len(), 1);
        assert_eq!(recovered_entries[0].turn, 0);
        assert_eq!(recovered_entries[0].completed_at_secs, t49_secs);
        assert_eq!(recovered_entries[0].context_tokens, Some(427_000));

        let latest = store
            .latest_for_current_turn("t_new", &t_new_info)
            .expect("recovered entry should resolve for settled turn==0 terminal");
        assert_eq!(latest.completed_at_secs, t49_secs);
        assert_eq!(latest.context_tokens, Some(427_000));

        let overlays = compute_vt_timestamp_overlays(
            scr.screen(),
            0,
            12,
            86,
            0,
            recovered_entries,
            true,
            now,
            0,
        )
        .expect("overlay should be placed on blank row below resumed reply");
        assert!(overlays[2]
            .as_ref()
            .is_some_and(|o| o.text.contains("ctx 427k")));

        let candidates = build_bottom_bar_reply_candidates(Some(latest), None, now, 0);
        let expected_ts = format_reply_timestamp(t49_secs, now, 0);
        assert!(candidates
            .first()
            .is_some_and(|c| c.contains(&expected_ts) && c.contains("ctx 427k")));

        // Trigger a real disk save from another terminal completing and confirm `t_new` is NOT persisted.
        world.terminals.insert(
            "t_other".to_string(),
            TerminalInfo {
                address: "t_other".to_string(),
                status_app: Some("codex".to_string()),
                status_word: Some("working".to_string()),
                turn: 0,
                ..Default::default()
            },
        );
        let mut scr_other = vt100::Parser::new(nz(8), nz(60), 0);
        scr_other.process(b"> Ping\r\nOther terminal reply finished cleanly.\r\n\r\n");
        let _ = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr.screen_mut(), 1);
                } else if addr == "t_other" {
                    cb(scr_other.screen_mut(), 1);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        world.terminals.get_mut("t_other").unwrap().status_word = Some("idle".to_string());
        world.terminals.get_mut("t_other").unwrap().turn = 1;
        let obs_save = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr.screen_mut(), 1);
                } else if addr == "t_other" {
                    cb(scr_other.screen_mut(), 2);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs_save.changed);

        let disk_text = fs::read_to_string(&cache_path).unwrap();
        let disk_json: serde_json::Value = serde_json::from_str(&disk_text).unwrap();
        let disk_terms = disk_json
            .get("terminals")
            .and_then(|v| v.as_object())
            .unwrap();
        assert!(!disk_terms.contains_key("t_new"));
        assert!(disk_terms.contains_key("t_other"));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn cross_terminal_anchor_match_handles_reflow_and_rejects_false_positives() {
        // 1. Narrow 2-line CJK anchor -> wider 1-line screen
        let narrow_cjk = vec![
            "這是一段跨越視窗寬度重新折行的測試輸出，".to_string(),
            "用來驗證不同終端寬度下仍能準確配對。".to_string(),
        ];
        let wide_cjk = vec![
            "這是一段跨越視窗寬度重新折行的測試輸出，用來驗證不同終端寬度下仍能準確配對。"
                .to_string(),
        ];
        assert!(cross_terminal_anchor_match(&wide_cjk, &narrow_cjk));

        // 2. Wide 1-line CJK anchor -> narrower 2-line screen
        assert!(cross_terminal_anchor_match(&narrow_cjk, &wide_cjk));

        // 3. 2-line (substantive CJK line + generic Run /swarm board line) across width change
        let swarm_tip =
            "Run /swarm board (default shortcut alt+s) to open the live board.".to_string();
        let cjk_pair = vec![
            "所有單元測試與靜態檢查已經全部通過並完成驗證。".to_string(),
            swarm_tip.clone(),
        ];
        assert!(cross_terminal_anchor_match(&cjk_pair, &cjk_pair));
        assert!(!cross_terminal_anchor_match(
            &[
                "另一段完全不同的回覆結尾內容，不應該誤配對。".to_string(),
                swarm_tip.clone(),
            ],
            &cjk_pair
        ));

        // 4. Reject short/generic single-line replies
        for short_reply in ["Done.", "OK", "好的。", "已完成。", "Sounds good."] {
            assert!(
                !cross_terminal_anchor_match(
                    &[short_reply.to_string()],
                    &[short_reply.to_string()]
                ),
                "short reply {short_reply:?} must not match across terminals"
            );
        }

        // 5. Reject chrome/boilerplate-only anchors
        for chrome in [
            "⎿ Exited /config command",
            "Run /swarm board (default shortcut alt+s) to open the live board.",
            "⢿ Working...",
            "~/repo/project:main 6.9K (1%) ctrl+p commands",
        ] {
            assert!(
                !cross_terminal_anchor_match(&[chrome.to_string()], &[chrome.to_string()]),
                "chrome line {chrome:?} must not match across terminals"
            );
        }

        // 6. Session isolation and plain-shell exclusion in ReplyTimestampStore
        let now = crate::usage::now_unix_secs();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!(
            "herdr-tui-cross-isolation-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&tmp_dir).unwrap();
        let cache_path = tmp_dir.join("reply-timestamps.json");
        let unique_line = "Unique deployment verification completed with zero errors.".to_string();
        let raw_json = serde_json::json!({
            "terminals": {
                "work::t_old": [{
                    "turn": 3,
                    "completed_at_secs": now.saturating_sub(180),
                    "anchor_lines": [unique_line],
                    "context_tokens": 88_000
                }],
                "t_default": [{
                    "turn": 2,
                    "completed_at_secs": now.saturating_sub(240),
                    "anchor_lines": ["Default scope unique verification reply completed cleanly."]
                }]
            }
        });
        fs::write(&cache_path, serde_json::to_string(&raw_json).unwrap()).unwrap();

        let mut scr_work = vt100::Parser::new(nz(8), nz(80), 0);
        scr_work.process(b"Unique deployment verification completed with zero errors.\r\n\r\n");

        let mut store_other = ReplyTimestampStore::load_from_path_with_session(
            Some(cache_path.clone()),
            Some("other"),
        );
        let mut world = World::default();
        let agent_info = TerminalInfo {
            address: "t_new".to_string(),
            status_app: Some("codex".to_string()),
            status_word: Some("idle".to_string()),
            turn: 0,
            ..Default::default()
        };
        world
            .terminals
            .insert("t_new".to_string(), agent_info.clone());
        store_other.seed_from_world(&world);
        let _ = store_other.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr_work.screen_mut(), 1);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(store_other.entries_for("t_new").is_empty());
        assert!(store_other
            .latest_for_current_turn("t_new", &agent_info)
            .is_none());

        let mut store_default =
            ReplyTimestampStore::load_from_path_with_session(Some(cache_path.clone()), None);
        store_default.seed_from_world(&world);
        let _ = store_default.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr_work.screen_mut(), 1);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(store_default.entries_for("t_new").is_empty());

        let mut store_work =
            ReplyTimestampStore::load_from_path_with_session(Some(cache_path), Some("work"));
        let mut scr_default = vt100::Parser::new(nz(8), nz(80), 0);
        scr_default.process(b"Default scope unique verification reply completed cleanly.\r\n\r\n");
        store_work.seed_from_world(&world);
        let _ = store_work.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr_default.screen_mut(), 1);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(store_work.entries_for("t_new").is_empty());

        // Plain shell (`is_agent() == false`) must never recover a timestamp.
        let mut world_shell = World::default();
        let shell_info = TerminalInfo {
            address: "t_shell".to_string(),
            fg_name: Some("zsh".to_string()),
            turn: 0,
            ..Default::default()
        };
        world_shell
            .terminals
            .insert("t_shell".to_string(), shell_info.clone());
        store_work.seed_from_world(&world_shell);
        let _ = store_work.observe_world(
            &world_shell,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_shell" {
                    cb(scr_work.screen_mut(), 1);
                }
            },
            Some("t_shell"),
            None,
            Instant::now(),
            now,
        );
        assert!(store_work.entries_for("t_shell").is_empty());
        assert!(store_work
            .latest_for_current_turn("t_shell", &shell_info)
            .is_none());

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn cross_terminal_resume_lifecycle_handles_typing_new_switch_working_and_exit() {
        let now = crate::usage::now_unix_secs();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!(
            "herdr-tui-cross-lifecycle-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&tmp_dir).unwrap();
        let cache_path = tmp_dir.join("reply-timestamps.json");

        let ts1 = now.saturating_sub(1_800);
        let ts2 = now.saturating_sub(900);
        let raw_json = serde_json::json!({
            "terminals": {
                "t_old1": [{
                    "turn": 7,
                    "completed_at_secs": ts1,
                    "anchor_lines": ["First archived response verified and ready for review."],
                    "context_tokens": 110_000
                }],
                "t_old2": [{
                    "turn": 9,
                    "completed_at_secs": ts2,
                    "anchor_lines": ["Second archived response finalized with all tests passing."],
                    "context_tokens": 220_000
                }]
            }
        });
        fs::write(&cache_path, serde_json::to_string(&raw_json).unwrap()).unwrap();

        let mut store = ReplyTimestampStore::load_from_path(Some(cache_path));
        let mut world = World::default();
        let mut info = TerminalInfo {
            address: "t_new".to_string(),
            status_app: Some("antigravity".to_string()),
            status_word: Some("idle".to_string()),
            turn: 0,
            ..Default::default()
        };
        world.terminals.insert("t_new".to_string(), info.clone());
        store.seed_from_world(&world);

        // 1. Initial attach recovers conversation #1
        let mut scr = vt100::Parser::new(nz(10), nz(80), 10);
        scr.process(b"Scrollback line\r\n> Q1\r\nFirst archived response verified and ready for review.\r\n\r\n> \r\n");
        let obs1 = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr.screen_mut(), 1);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs1.changed);
        assert_eq!(store.entries_for("t_new")[0].completed_at_secs, ts1);

        // 2. Typing a draft prompt preserves recovered entry without flicker and preserves scrollback
        let mut scr_typing = vt100::Parser::new(nz(10), nz(80), 10);
        scr_typing.process(
            b"L1\r\nL2\r\nL3\r\nL4\r\nL5\r\nL6\r\nL7\r\n> Q1\r\nFirst archived response verified and ready for review.\r\n\r\n> Follow-up question draft\r\n",
        );
        scr_typing.screen_mut().set_scrollback(1);
        assert_eq!(scr_typing.screen().scrollback(), 1);
        let obs_typing = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr_typing.screen_mut(), 2);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(!obs_typing.changed);
        assert_eq!(scr_typing.screen().scrollback(), 1);
        assert_eq!(
            store
                .latest_for_current_turn("t_new", &info)
                .map(|e| e.completed_at_secs),
            Some(ts1)
        );

        // 3. Switching via `/new` (blank/welcome screen) clears the recovered entry
        let mut scr_new = vt100::Parser::new(nz(10), nz(80), 0);
        scr_new.process(b"Welcome to a fresh session\r\n\r\n> \r\n");
        let obs_new = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr_new.screen_mut(), 3);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs_new.changed);
        assert!(store.entries_for("t_new").is_empty());
        assert!(store.latest_for_current_turn("t_new", &info).is_none());

        // 4. Detach (with_screen not called) then re-attach at vt_seq == 1 with conversation #2
        let _ = store.observe_world(
            &world,
            |_addr: &str, _cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {},
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        let mut scr2 = vt100::Parser::new(nz(10), nz(80), 0);
        scr2.process(
            b"> Q2\r\nSecond archived response finalized with all tests passing.\r\n\r\n> \r\n",
        );
        let obs2 = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr2.screen_mut(), 1);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs2.changed);
        assert_eq!(store.entries_for("t_new")[0].completed_at_secs, ts2);
        assert_eq!(store.entries_for("t_new")[0].context_tokens, Some(220_000));

        // 5. Entering Working clears resumed entry; completing Turn 1 records real Turn 1 entry
        world.terminals.get_mut("t_new").unwrap().status_word = Some("working".to_string());
        let obs_working = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr2.screen_mut(), 2);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs_working.changed);
        assert!(store.entries_for("t_new").is_empty());

        world.terminals.get_mut("t_new").unwrap().status_word = Some("done".to_string());
        world.terminals.get_mut("t_new").unwrap().turn = 1;
        info = world.terminals["t_new"].clone();
        let mut scr_turn1 = vt100::Parser::new(nz(10), nz(80), 0);
        scr_turn1.process(b"> Q3\r\nBrand new turn one reply generated live.\r\n\r\n");
        let obs_done = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr_turn1.screen_mut(), 3);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs_done.changed);
        assert_eq!(store.entries_for("t_new").len(), 1);
        assert_eq!(store.entries_for("t_new")[0].turn, 1);
        assert_eq!(
            store
                .latest_for_current_turn("t_new", &info)
                .map(|e| e.turn),
            Some(1)
        );

        // 6. Exiting agent back to plain shell on a resumed turn==0 terminal clears recovered entry
        let mut world_exit = World::default();
        world_exit.terminals.insert(
            "t_exit".to_string(),
            TerminalInfo {
                address: "t_exit".to_string(),
                status_app: Some("antigravity".to_string()),
                status_word: Some("idle".to_string()),
                turn: 0,
                ..Default::default()
            },
        );
        store.seed_from_world(&world_exit);
        let _ = store.observe_world(
            &world_exit,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_exit" {
                    cb(scr2.screen_mut(), 1);
                }
            },
            Some("t_exit"),
            None,
            Instant::now(),
            now,
        );
        assert_eq!(store.entries_for("t_exit").len(), 1);
        {
            let ex = world_exit.terminals.get_mut("t_exit").unwrap();
            ex.status_app = None;
            ex.status_word = None;
            ex.fg_name = Some("zsh".to_string());
        }
        let obs_exit = store.observe_world(
            &world_exit,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_exit" {
                    cb(scr2.screen_mut(), 2);
                }
            },
            Some("t_exit"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs_exit.changed);
        assert!(store.entries_for("t_exit").is_empty());

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn cross_terminal_reflow_requires_both_parts_and_rejects_ambiguous_sources() {
        // 1. Narrow -> wide reflow bypass rejection: `All tests passed.` (17 cols) must NOT match
        // a 2-line anchor whose first line differs or is missing.
        let pair_short_tail = vec![
            "Refactored auth handler.".to_string(),
            "All tests passed.".to_string(),
        ];
        assert!(!cross_terminal_anchor_match(
            &[
                "Fixed database timeout.".to_string(),
                "All tests passed.".to_string(),
            ],
            &pair_short_tail
        ));
        assert!(!cross_terminal_anchor_match(
            &["All tests passed.".to_string()],
            &pair_short_tail
        ));

        // True narrow -> wide reflow matches when BOTH lines participate.
        assert!(cross_terminal_anchor_match(
            &["Part one of the final summary, and part two of the summary.".to_string()],
            &[
                "Part one of the final summary,".to_string(),
                "and part two of the summary.".to_string(),
            ]
        ));

        // 2. Wide -> narrow reflow bypass rejection: contradictory `s0` with full `a1` must NOT match.
        let pair_long_tail = vec![
            "Refactored auth handler.".to_string(),
            "All tests passed cleanly with zero warnings.".to_string(),
        ];
        assert!(!cross_terminal_anchor_match(
            &[
                "Completely different previous line.".to_string(),
                "All tests passed cleanly with zero warnings.".to_string(),
            ],
            &pair_long_tail
        ));
        // Short `a1` (< 24 cols) split across 2 narrow lines must NOT bypass the 24-col guard.
        assert!(!cross_terminal_anchor_match(
            &["All tests".to_string(), "passed.".to_string()],
            &pair_short_tail
        ));
        // Long `a1` (>= 24 cols) genuinely split across 2 narrow lines DOES match.
        assert!(cross_terminal_anchor_match(
            &[
                "All tests passed cleanly".to_string(),
                "with zero warnings.".to_string(),
            ],
            &pair_long_tail
        ));

        // 3. Cross-terminal ambiguity fail-closed: two distinct source terminals with identical tail -> None.
        let now = crate::usage::now_unix_secs();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!(
            "herdr-tui-cross-ambiguous-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&tmp_dir).unwrap();
        let cache_path = tmp_dir.join("reply-timestamps.json");

        let shared_tail = vec![
            "Completed deployment verification across staging nodes.".to_string(),
            "All health checks returned nominal status.".to_string(),
        ];
        let raw_json = serde_json::json!({
            "terminals": {
                "t_src_a": [{
                    "turn": 4,
                    "completed_at_secs": now.saturating_sub(3_600),
                    "anchor_lines": shared_tail,
                    "context_tokens": 120_000
                }],
                "t_src_b": [{
                    "turn": 9,
                    "completed_at_secs": now.saturating_sub(600),
                    "anchor_lines": shared_tail,
                    "context_tokens": 240_000
                }],
                "t_single": [
                    {
                        "turn": 1,
                        "completed_at_secs": now.saturating_sub(1_200),
                        "anchor_lines": [
                            "Unique single-terminal summary verified cleanly.",
                            "Ready for final review."
                        ],
                        "context_tokens": 50_000
                    },
                    {
                        "turn": 2,
                        "completed_at_secs": now.saturating_sub(300),
                        "anchor_lines": [
                            "Unique single-terminal summary verified cleanly.",
                            "Ready for final review."
                        ],
                        "context_tokens": 95_000
                    }
                ]
            }
        });
        fs::write(&cache_path, serde_json::to_string(&raw_json).unwrap()).unwrap();

        let mut store = ReplyTimestampStore::load_from_path(Some(cache_path));
        let mut world = World::default();
        let info = TerminalInfo {
            address: "t_new".to_string(),
            status_app: Some("antigravity".to_string()),
            status_word: Some("idle".to_string()),
            turn: 0,
            ..Default::default()
        };
        world.terminals.insert("t_new".to_string(), info.clone());
        store.seed_from_world(&world);

        let mut scr_ambig = vt100::Parser::new(nz(8), nz(80), 0);
        scr_ambig.process(
            b"Completed deployment verification across staging nodes.\r\nAll health checks returned nominal status.\r\n\r\n",
        );
        let obs_ambig = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr_ambig.screen_mut(), 1);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(!obs_ambig.changed);
        assert!(store.entries_for("t_new").is_empty());
        assert!(store.latest_for_current_turn("t_new", &info).is_none());

        // Single source terminal with two matching turns still resolves unambiguously to latest turn.
        let mut scr_single = vt100::Parser::new(nz(8), nz(80), 0);
        scr_single.process(
            b"Unique single-terminal summary verified cleanly.\r\nReady for final review.\r\n\r\n",
        );
        let obs_single = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr_single.screen_mut(), 2);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs_single.changed);
        assert_eq!(store.entries_for("t_new").len(), 1);
        assert_eq!(
            store.entries_for("t_new")[0].completed_at_secs,
            now.saturating_sub(300)
        );
        assert_eq!(store.entries_for("t_new")[0].context_tokens, Some(95_000));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn update_latest_context_mirrors_into_resumed_entries_in_memory_only() {
        let now = crate::usage::now_unix_secs();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!(
            "herdr-tui-cross-ctx-update-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&tmp_dir).unwrap();
        let cache_path = tmp_dir.join("reply-timestamps.json");

        let ts1 = now.saturating_sub(1_800);
        let ts2 = now.saturating_sub(600);
        let raw_json = serde_json::json!({
            "terminals": {
                "t_old1": [{
                    "turn": 3,
                    "completed_at_secs": ts1,
                    "anchor_lines": ["First resumed conversation finished all benchmarks cleanly."],
                    "context_tokens": 110_000
                }],
                "t_old2": [{
                    "turn": 5,
                    "completed_at_secs": ts2,
                    "anchor_lines": ["Second resumed conversation deployed to production smoothly."],
                    "context_tokens": 220_000
                }]
            }
        });
        fs::write(&cache_path, serde_json::to_string(&raw_json).unwrap()).unwrap();

        let mut store = ReplyTimestampStore::load_from_path(Some(cache_path.clone()));
        let mut world = World::default();
        let info = TerminalInfo {
            address: "t_new".to_string(),
            status_app: Some("antigravity".to_string()),
            status_word: Some("idle".to_string()),
            turn: 0,
            ..Default::default()
        };
        world.terminals.insert("t_new".to_string(), info.clone());
        store.seed_from_world(&world);

        let mut scr1 = vt100::Parser::new(nz(8), nz(80), 0);
        scr1.process(b"First resumed conversation finished all benchmarks cleanly.\r\n\r\n");
        let obs1 = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr1.screen_mut(), 1);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs1.changed);

        // Live context update mirrors into `resumed_entries` and returns true once.
        let updated_ctx = crate::usage::ContextUsage {
            tokens: 512_000,
            window: Some(1_000_000),
        };
        assert!(store.update_latest_context_for_current_turn("t_new", &info, updated_ctx, now));
        assert!(!store.update_latest_context_for_current_turn("t_new", &info, updated_ctx, now));
        assert_eq!(store.entries_for("t_new")[0].context_tokens, Some(512_000));
        assert_eq!(
            store.entries_for("t_new")[0].context_window,
            Some(1_000_000)
        );
        let latest = store.latest_for_current_turn("t_new", &info).unwrap();
        assert_eq!(latest.context_tokens, Some(512_000));
        assert_eq!(latest.context_window, Some(1_000_000));

        // Subsequent `vt_seq` rescan of the same resumed reply preserves updated live context.
        let obs_rescan = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr1.screen_mut(), 2);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(!obs_rescan.changed);
        assert_eq!(store.entries_for("t_new")[0].context_tokens, Some(512_000));
        assert_eq!(
            store.entries_for("t_new")[0].context_window,
            Some(1_000_000)
        );

        // Switching to a different resumed conversation replaces with the new conversation's metadata.
        let mut scr2 = vt100::Parser::new(nz(8), nz(80), 0);
        scr2.process(b"Second resumed conversation deployed to production smoothly.\r\n\r\n");
        let obs2 = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr2.screen_mut(), 3);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs2.changed);
        assert_eq!(store.entries_for("t_new")[0].completed_at_secs, ts2);
        assert_eq!(store.entries_for("t_new")[0].context_tokens, Some(220_000));
        assert_eq!(store.entries_for("t_new")[0].context_window, None);

        // Disk cache remains untouched (`t_new` is never persisted).
        let disk_text = fs::read_to_string(&cache_path).unwrap();
        let disk_json: serde_json::Value = serde_json::from_str(&disk_text).unwrap();
        let disk_terms = disk_json
            .get("terminals")
            .and_then(|v| v.as_object())
            .unwrap();
        assert!(!disk_terms.contains_key("t_new"));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn cross_terminal_resume_rescans_when_source_cache_changes() {
        let now = crate::usage::now_unix_secs();
        let mut store = ReplyTimestampStore::load_from_path(None);
        let mut world = World::default();

        // `t_src_a` is seeded with `turn == 1` (anchor not attached yet); `t_new` is settled `turn == 0`.
        let src_a_secs = now.saturating_sub(120);
        world.terminals.insert(
            "t_src_a".to_string(),
            TerminalInfo {
                address: "t_src_a".to_string(),
                status_app: Some("antigravity".to_string()),
                status_word: Some("done".to_string()),
                status_ms: Some(src_a_secs * 1000),
                turn: 1,
                ..Default::default()
            },
        );
        world.terminals.insert(
            "t_new".to_string(),
            TerminalInfo {
                address: "t_new".to_string(),
                status_app: Some("antigravity".to_string()),
                status_word: Some("idle".to_string()),
                turn: 0,
                ..Default::default()
            },
        );
        store.seed_from_world(&world);

        let mut scr_shared = vt100::Parser::new(nz(8), nz(80), 0);
        scr_shared.process(b"> Q\r\nConsistent unique tail reply verified cleanly.\r\n\r\n");

        // 1. `t_new` scans first (at vt_seq=1) before `t_src_a` attaches -> nothing recovered yet.
        let obs_initial = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr_shared.screen_mut(), 1);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(!obs_initial.changed);
        assert!(store.entries_for("t_new").is_empty());

        // 2. `t_src_a` attaches and captures its anchor while `t_new` keeps the exact same vt_seq=1.
        // Source cache change invalidates `t_new`'s scan cache so `t_new` recovers immediately.
        let obs_late_anchor = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| match addr {
                "t_new" => cb(scr_shared.screen_mut(), 1),
                "t_src_a" => cb(scr_shared.screen_mut(), 1),
                _ => {}
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs_late_anchor.changed);
        assert_eq!(store.entries_for("t_new").len(), 1);
        assert_eq!(store.entries_for("t_new")[0].completed_at_secs, src_a_secs);

        // 3. Another terminal `t_src_b` starts working and completes with the exact same tail while
        // `t_new` STILL has unchanged vt_seq=1 -> ambiguity invalidates `t_new`'s recovered entry.
        world.terminals.insert(
            "t_src_b".to_string(),
            TerminalInfo {
                address: "t_src_b".to_string(),
                status_app: Some("antigravity".to_string()),
                status_word: Some("working".to_string()),
                turn: 0,
                ..Default::default()
            },
        );
        let _ = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr_shared.screen_mut(), 1);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        world.terminals.get_mut("t_src_b").unwrap().status_word = Some("done".to_string());
        world.terminals.get_mut("t_src_b").unwrap().turn = 1;
        let obs_ambig = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| match addr {
                "t_new" => cb(scr_shared.screen_mut(), 1),
                "t_src_b" => cb(scr_shared.screen_mut(), 1),
                _ => {}
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs_ambig.changed);
        assert!(store.entries_for("t_new").is_empty());
        assert!(store
            .latest_for_current_turn("t_new", &world.terminals["t_new"])
            .is_none());
    }

    #[test]
    fn cross_terminal_same_second_switch_and_empty_tail_ambiguity_are_exact() {
        let now = crate::usage::now_unix_secs();
        let shared_sec = now.saturating_sub(600);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_dir = std::env::temp_dir().join(format!(
            "herdr-tui-cross-p2-fixes-{}-{}",
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&tmp_dir).unwrap();
        let cache_path = tmp_dir.join("reply-timestamps.json");

        // 1. Two conversations completed in the exact same second with different tails/context.
        let raw_json = serde_json::json!({
            "terminals": {
                "t_old1": [{
                    "turn": 3,
                    "completed_at_secs": shared_sec,
                    "anchor_lines": ["First same-second conversation completed with full diagnostics."],
                    "context_tokens": 110_000
                }],
                "t_old2": [{
                    "turn": 5,
                    "completed_at_secs": shared_sec,
                    "anchor_lines": ["Second same-second conversation published release artifacts."],
                    "context_tokens": 220_000
                }]
            }
        });
        fs::write(&cache_path, serde_json::to_string(&raw_json).unwrap()).unwrap();

        let mut store = ReplyTimestampStore::load_from_path(Some(cache_path));
        let mut world = World::default();
        let old1_info = TerminalInfo {
            address: "t_old1".to_string(),
            status_app: Some("antigravity".to_string()),
            status_word: Some("idle".to_string()),
            turn: 3,
            ..Default::default()
        };
        let new_info = TerminalInfo {
            address: "t_new".to_string(),
            status_app: Some("antigravity".to_string()),
            status_word: Some("idle".to_string()),
            turn: 0,
            ..Default::default()
        };
        world
            .terminals
            .insert("t_old1".to_string(), old1_info.clone());
        world
            .terminals
            .insert("t_new".to_string(), new_info.clone());
        store.seed_from_world(&world);

        let mut scr1 = vt100::Parser::new(nz(8), nz(80), 0);
        scr1.process(b"First same-second conversation completed with full diagnostics.\r\n\r\n");
        let obs1 = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr1.screen_mut(), 1);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs1.changed);
        assert_eq!(store.entries_for("t_new")[0].context_tokens, Some(110_000));

        // Without a live override on `t_new`, updating `t_old1`'s cached context flows through on rescan.
        assert!(store.update_latest_context_for_current_turn(
            "t_old1",
            &old1_info,
            crate::usage::ContextUsage {
                tokens: 150_000,
                window: Some(500_000),
            },
            now,
        ));
        let obs_sync = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr1.screen_mut(), 1);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs_sync.changed);
        assert_eq!(store.entries_for("t_new")[0].context_tokens, Some(150_000));
        assert_eq!(store.entries_for("t_new")[0].context_window, Some(500_000));

        // Apply a live override on `t_new`, then switch to `t_old2` (completed in the exact same second):
        // `t_old2` MUST show its own `220_000 / None`, never inheriting `t_old1`'s `512_000 / 1_000_000`!
        assert!(store.update_latest_context_for_current_turn(
            "t_new",
            &new_info,
            crate::usage::ContextUsage {
                tokens: 512_000,
                window: Some(1_000_000),
            },
            now,
        ));
        let mut scr2 = vt100::Parser::new(nz(8), nz(80), 0);
        scr2.process(b"Second same-second conversation published release artifacts.\r\n\r\n");
        let obs2 = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr2.screen_mut(), 2);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs2.changed);
        assert_eq!(store.entries_for("t_new")[0].context_tokens, Some(220_000));
        assert_eq!(store.entries_for("t_new")[0].context_window, None);

        // 2. Empty-tail path (user typing a draft prompt) revalidates against newly emerging ambiguity.
        let mut scr_draft = vt100::Parser::new(nz(10), nz(80), 0);
        scr_draft.process(
            b"> Q\r\nSecond same-second conversation published release artifacts.\r\n\r\n> Draft follow-up\r\n",
        );
        let obs_draft = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr_draft.screen_mut(), 3);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(!obs_draft.changed);
        assert_eq!(store.entries_for("t_new").len(), 1);

        // Another source terminal `t_old3` completes with the exact same tail while `t_new` still
        // has the draft prompt (`tail.is_empty()` and unchanged `vt_seq=3`).
        world.terminals.insert(
            "t_old3".to_string(),
            TerminalInfo {
                address: "t_old3".to_string(),
                status_app: Some("antigravity".to_string()),
                status_word: Some("working".to_string()),
                turn: 0,
                ..Default::default()
            },
        );
        let _ = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| {
                if addr == "t_new" {
                    cb(scr_draft.screen_mut(), 3);
                }
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        world.terminals.get_mut("t_old3").unwrap().status_word = Some("done".to_string());
        world.terminals.get_mut("t_old3").unwrap().turn = 1;
        let obs_draft_ambig = store.observe_world(
            &world,
            |addr: &str, cb: &mut dyn FnMut(&mut vt100::Screen, u64)| match addr {
                "t_new" => cb(scr_draft.screen_mut(), 3),
                "t_old3" => cb(scr2.screen_mut(), 1),
                _ => {}
            },
            Some("t_new"),
            None,
            Instant::now(),
            now,
        );
        assert!(obs_draft_ambig.changed);
        assert!(store.entries_for("t_new").is_empty());
        assert!(store.latest_for_current_turn("t_new", &new_info).is_none());

        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
