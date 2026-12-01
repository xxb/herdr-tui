//! Passive, client-side agent reply completion timestamps.
//!
//! Strictly observes `herdr-core` `status`/`turn` transitions and in-memory `vt100::Screen`
//! contents with local wall-clock time (`SystemTime`) and a local-only cache file under
//! `$XDG_CACHE_HOME/herdr-tui/reply-timestamps.json`. Never reads agent credentials, never
//! modifies agent logs/files, and never makes network requests.

use crate::model::{AgentState, TerminalInfo, World};
use crate::reader::{
    is_agent_user_prompt, is_box_or_rule_line, is_elapsed_summary_row, is_trailing_chrome_text,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplyTimestampEntry {
    pub turn: u64,
    pub completed_at_secs: u64,
    #[serde(default)]
    pub anchor_lines: Vec<String>,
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
        // Tolerate differing soft-wrap widths between `vt100` and `terminal.read`.
        let joined_anchor = format!("{a0} {a1}");
        joined_anchor.chars().count() >= 16
            && line_matches_anchor(&candidate_lines[len - 1], &joined_anchor)
    } else {
        let a0 = &anchor_lines[0];
        if line_matches_anchor(&candidate_lines[len - 1], a0) {
            return true;
        }
        len >= 2
            && a0.chars().count() >= 16
            && line_matches_anchor(
                &format!("{} {}", candidate_lines[len - 2], candidate_lines[len - 1]),
                a0,
            )
    }
}

#[derive(Clone, Debug)]
struct ScreenLogicalLine {
    raw: String,
    norm: String,
    end_row: u16,
    indent: u16,
    is_blank: bool,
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

/// Captures up to 2 normalized tail lines of the latest agent response currently visible on
/// `screen` (stripping trailing input prompts, rules, and chrome), always restoring scrollback.
pub fn extract_response_tail_anchor(screen: &mut vt100::Screen) -> Vec<String> {
    let orig_sb = screen.scrollback();
    let guard = ScrollbackRestoreGuard { screen, orig_sb };
    guard.screen.set_scrollback(0);
    let (rows_nz, cols_nz) = guard.screen.size();
    let (rows, cols) = (rows_nz.get(), cols_nz.get());
    let mut lines = extract_screen_logical_lines(guard.screen, rows, cols);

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
        let summary_row_below_blank = lines[last_idx].end_row + 1 < rows
            && row_is_blank_on_screen(guard.screen, lines[last_idx].end_row + 1, cols);
        if has_body_above && (has_blank_before_summary || !summary_row_below_blank) {
            lines.pop();
            while lines.last().is_some_and(is_skippable_tail_line) {
                lines.pop();
            }
        }
    }

    let Some(last_non_blank) = lines.last() else {
        return Vec::new();
    };
    if is_agent_user_prompt(strip_optional_box_edges(last_non_blank.raw.trim())) {
        return Vec::new();
    }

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

/// Computes non-destructive per-screen-row timestamp overlays across `0..annot_rows`
/// (`annot_rows = row_start + rows`). Overlays are placed ONLY onto safe blank separator
/// rows immediately below matched response tails and within `row_start..annot_rows`.
#[allow(clippy::too_many_arguments)]
pub fn compute_vt_timestamp_overlays(
    screen: &vt100::Screen,
    row_start: u16,
    rows: u16,
    cols: u16,
    scrollback_offset: usize,
    entries: &[ReplyTimestampEntry],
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
    let non_empty: Vec<&ScreenLogicalLine> = logical.iter().filter(|l| !l.is_blank).collect();
    if non_empty.is_empty() {
        return None;
    }

    let cursor_row =
        (scrollback_offset == 0 && !screen.hide_cursor()).then(|| screen.cursor_position().0);

    let mut overlays = vec![None; usize::from(annot_rows)];
    let mut placed_any = false;
    let mut upper_bound = non_empty.len();

    for entry in entries.iter().rev() {
        if entry.anchor_lines.is_empty() || upper_bound == 0 {
            continue;
        }
        let matched_idx = (0..upper_bound).rev().find(|&idx| {
            if entry.anchor_lines.len() >= 2 {
                let a0 = &entry.anchor_lines[entry.anchor_lines.len() - 2];
                let a1 = &entry.anchor_lines[entry.anchor_lines.len() - 1];
                line_matches_anchor(&non_empty[idx].norm, a1)
                    && ((idx > 0 && line_matches_anchor(&non_empty[idx - 1].norm, a0))
                        || (idx == 0 && a1.chars().count() >= 12))
            } else {
                line_matches_anchor(&non_empty[idx].norm, &entry.anchor_lines[0])
            }
        });
        let Some(idx) = matched_idx else {
            continue;
        };
        upper_bound = idx;

        let target_row = non_empty[idx].end_row.saturating_add(1);
        if target_row < row_start || target_row >= annot_rows {
            continue;
        }
        if overlays[usize::from(target_row)].is_some() {
            continue;
        }
        if cursor_row == Some(target_row) {
            continue;
        }
        if !vt_row_is_safe_blank_for_overlay(screen, target_row, eff_cols) {
            continue;
        }

        let label = format_reply_timestamp(entry.completed_at_secs, now_secs, utc_offset_secs);
        let label_w = label.width() as u16;
        if label_w == 0 || label_w > eff_cols {
            continue;
        }
        let preferred_col = non_empty[idx].indent.min(2);
        let col = if preferred_col.saturating_add(label_w) <= eff_cols {
            preferred_col
        } else {
            0
        };
        overlays[usize::from(target_row)] = Some(VtTimestampOverlay { col, text: label });
        placed_any = true;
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
            if !local.anchor_lines.is_empty() {
                d.anchor_lines = local.anchor_lines.clone();
            }
        } else {
            disk_list.push(local.clone());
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

    /// Initializes baseline state for already-existing terminals so pre-existing
    /// completed turns never receive fabricated completion timestamps on attach/startup.
    pub fn seed_from_world(&mut self, world: &World) {
        for (addr, info) in &world.terminals {
            self.prev_state.insert(
                addr.clone(),
                (info.agent_state(), info.turn, info.is_agent()),
            );
        }
    }

    pub fn entries_for(&self, addr: &str) -> &[ReplyTimestampEntry] {
        let key = self.cache_key(addr);
        self.entries.get(&key).map(Vec::as_slice).unwrap_or(&[])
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
        let latest = self.latest_for(addr)?;
        if info.turn > 0 {
            let matches_current = latest.turn == info.turn
                || (latest.turn == 0 && self.provisional_turn.get(addr) == Some(&info.turn));
            matches_current.then_some(latest)
        } else {
            (self.provisional_turn.get(addr) == Some(&0)).then_some(latest)
        }
    }

    /// Observes passive state transitions in `world` and captures/refines response tail anchors
    /// from live attached `vt100::Screen` buffers. Returns `true` if visible timestamp state
    /// changed and a redraw may be needed.
    pub fn observe_world(
        &mut self,
        world: &World,
        mut with_screen: impl FnMut(&str, &mut dyn FnMut(&mut vt100::Screen, u64)),
        active_addr: Option<&str>,
        last_input_seq: Option<u64>,
        now_inst: Instant,
        now_secs: u64,
    ) -> bool {
        let mut changed = false;
        let mut need_save = false;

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

        for (addr, info) in &world.terminals {
            let cur = (info.agent_state(), info.turn, info.is_agent());
            let prev = self.prev_state.insert(addr.clone(), cur);
            let Some((prev_state, prev_turn, prev_is_agent)) = prev else {
                continue;
            };

            if cur.0 == AgentState::Working {
                self.pending_anchors.remove(addr);
                self.provisional_turn.remove(addr);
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
                        completed_at_secs: now_secs,
                        anchor_lines: anchor,
                    });
                } else if cur.1 == 0 {
                    let flicker_dup = list.last().is_some_and(|last| {
                        last.turn == 0
                            && now_secs.saturating_sub(last.completed_at_secs)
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
                            completed_at_secs: now_secs,
                            anchor_lines: anchor,
                        });
                    }
                    self.provisional_turn.insert(addr.clone(), 0);
                } else {
                    // `status` settled (`Working -> Idle`) before the separate `turn` event arrived;
                    // append a provisional entry without overwriting the previous turn.
                    list.push(ReplyTimestampEntry {
                        turn: 0,
                        completed_at_secs: now_secs,
                        anchor_lines: anchor,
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
                    completed_at_secs: now_secs,
                    anchor_lines: anchor,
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
                    if pending.waiting_for_attach || vt_seq != pending.last_vt_seq {
                        let new_anchor = extract_response_tail_anchor(scr);
                        pending.last_vt_seq = vt_seq;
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
                            if pending.waiting_for_attach {
                                pending.waiting_for_attach = false;
                                pending.deadline = now_inst + ANCHOR_REFINE_WINDOW;
                                keep = true;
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
            self.prune(now_secs);
            self.save_to_disk(now_secs);
        }
        changed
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
            },
            ReplyTimestampEntry {
                turn: 2,
                completed_at_secs: base_secs + 120,
                anchor_lines: vec![
                    "> Second question".to_string(),
                    "Shared answer.".to_string(),
                ],
            },
        ];

        let overlays = compute_vt_timestamp_overlays(
            parser.screen(),
            0,
            14,
            50,
            0,
            &entries,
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
        }];
        assert!(compute_vt_timestamp_overlays(
            tight.screen(),
            0,
            6,
            40,
            0,
            &tight_entries,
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
        assert!(!store.observe_world(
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
        ));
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
        assert!(store.observe_world(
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
        ));
        assert_eq!(store.entries_for("t2").len(), 1);
        assert!(store.entries_for("t2")[0].anchor_lines.is_empty());

        // Switching to t2 attaches scr2 -> hydrates deferred anchor cleanly even after input.
        assert!(store.observe_world(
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
        ));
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
        assert!(store.observe_world(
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
        ));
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
        assert!(store.observe_world(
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
        ));
        assert_eq!(
            store.entries_for("t1"),
            &[ReplyTimestampEntry {
                turn: 1,
                completed_at_secs: t1_at,
                anchor_lines: vec!["Reply 1.".to_string()],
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
        assert!(store.observe_world(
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
        ));
        // Turn 1 must remain completely untouched while Turn 2 is recorded provisionally.
        assert_eq!(
            store.entries_for("t1"),
            &[
                ReplyTimestampEntry {
                    turn: 1,
                    completed_at_secs: t1_at,
                    anchor_lines: vec!["Reply 1.".to_string()],
                },
                ReplyTimestampEntry {
                    turn: 0,
                    completed_at_secs: t2_at,
                    anchor_lines: vec!["Reply 2.".to_string()],
                },
            ]
        );

        // Separate `turn = 2` event arrives next and upgrades the provisional entry cleanly.
        world.terminals.get_mut("t1").unwrap().turn = 2;
        assert!(store.observe_world(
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
        ));
        assert_eq!(
            store.entries_for("t1"),
            &[
                ReplyTimestampEntry {
                    turn: 1,
                    completed_at_secs: t1_at,
                    anchor_lines: vec!["Reply 1.".to_string()],
                },
                ReplyTimestampEntry {
                    turn: 2,
                    completed_at_secs: t2_at,
                    anchor_lines: vec!["Reply 2.".to_string()],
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
        assert!(client_a.observe_world(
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
        ));

        world_b.terminals.get_mut("tB").unwrap().status_word = Some("idle".to_string());
        world_b.terminals.get_mut("tB").unwrap().turn = 1;
        assert!(client_b.observe_world(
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
        ));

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
        assert!(sess_work.observe_world(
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
        ));
        assert!(sess_other.observe_world(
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
        ));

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
        assert!(store.observe_world(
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
        ));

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
}
