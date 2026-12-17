//! Live Compact Process Mode ("清爽模式") for AI agent tabs.
//!
//! Passively collapses each contiguous chain of AI intermediate process rows
//! (thoughts, tool calls, collapsed action summaries, spinners, and `⎿`/`↳`/`└`
//! sub-details) into a single in-place ticker row showing the latest primary step
//! and an optional ` [+N]` hidden-step badge, while pulling earlier conversation
//! lines down from `vt100` scrollback to fill the freed vertical space.

use crate::timestamps::{
    compute_timestamp_overlays_from_logical_lines, normalize_anchor_line, ReplyTimestampEntry,
    ScreenLogicalLine, VtTimestampOverlay,
};
use crate::ui::{
    advance_code_fence_state, detect_diff_rows_with_mask_on_grid_with_initial,
    detect_process_rows_with_class_and_wrap, has_cardinal_neighbor, is_arc_or_box_drawing_char,
    is_braille_char, step_diff_row_state, vt_row_fence_line, CodeFenceState, DetectedDiffRows,
    DiffScanState, EinkDiffRowHighlight, ProcessRowClass, TerminalSelection, VtCellLike,
    VtGridLike,
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const COMPACT_INITIAL_LOOKBACK_MAX: usize = 64;
const COMPACT_PREFIX_CHECKPOINT_STRIDE: usize = 64;
const MAX_COMPACT_HARVEST_ROWS: usize = u16::MAX as usize;

const FLAG_BOLD: u16 = 1 << 0;
const FLAG_ITALIC: u16 = 1 << 1;
const FLAG_DIM: u16 = 1 << 2;
const FLAG_UNDERLINE: u16 = 1 << 3;
const FLAG_INVERSE: u16 = 1 << 4;
const FLAG_WIDE: u16 = 1 << 5;
const FLAG_WIDE_CONT: u16 = 1 << 6;
const FLAG_HAS_CONTENTS: u16 = 1 << 7;
const FLAG_EINK_FREEZE_SPINNER: u16 = 1 << 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CompactSym {
    Inline { bytes: [u8; 8], len: u8 },
    Heap(String),
}

impl CompactSym {
    pub(crate) fn from_str(s: &str) -> Self {
        let b = s.as_bytes();
        if b.len() <= 8 {
            let mut bytes = [0u8; 8];
            bytes[..b.len()].copy_from_slice(b);
            Self::Inline {
                bytes,
                len: b.len() as u8,
            }
        } else {
            Self::Heap(s.to_string())
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        match self {
            Self::Inline { bytes, len } => {
                // `from_str` only stores valid UTF-8 slices of length <= 8.
                std::str::from_utf8(&bytes[..usize::from(*len)]).unwrap_or("")
            }
            Self::Heap(s) => s.as_str(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedCell {
    sym: CompactSym,
    fg: vt100::Color,
    bg: vt100::Color,
    flags: u16,
}

impl CapturedCell {
    fn from_vt_cell(cell: &vt100::Cell) -> Self {
        let mut flags = 0u16;
        if cell.bold() {
            flags |= FLAG_BOLD;
        }
        if cell.italic() {
            flags |= FLAG_ITALIC;
        }
        if cell.dim() {
            flags |= FLAG_DIM;
        }
        if cell.underline() {
            flags |= FLAG_UNDERLINE;
        }
        if cell.inverse() {
            flags |= FLAG_INVERSE;
        }
        if cell.is_wide() {
            flags |= FLAG_WIDE;
        }
        if cell.is_wide_continuation() {
            flags |= FLAG_WIDE_CONT;
        }
        if cell.has_contents() {
            flags |= FLAG_HAS_CONTENTS;
        }
        let sym = if cell.has_contents() {
            CompactSym::from_str(cell.contents())
        } else {
            CompactSym::Inline {
                bytes: [0; 8],
                len: 0,
            }
        };
        Self {
            sym,
            fg: cell.fgcolor(),
            bg: cell.bgcolor(),
            flags,
        }
    }

    pub(crate) fn sym(&self) -> &str {
        self.sym.as_str()
    }

    pub(crate) fn eink_freeze_spinner(&self) -> bool {
        (self.flags & FLAG_EINK_FREEZE_SPINNER) != 0
    }

    fn is_visible_space(&self) -> bool {
        let s = self.sym.as_str();
        s.is_empty() || s == " "
    }
}

impl VtCellLike for CapturedCell {
    fn contents(&self) -> &str {
        self.sym.as_str()
    }
    fn has_contents(&self) -> bool {
        (self.flags & FLAG_HAS_CONTENTS) != 0
    }
    fn is_wide(&self) -> bool {
        (self.flags & FLAG_WIDE) != 0
    }
    fn is_wide_continuation(&self) -> bool {
        (self.flags & FLAG_WIDE_CONT) != 0
    }
    fn fgcolor(&self) -> vt100::Color {
        self.fg
    }
    fn bgcolor(&self) -> vt100::Color {
        self.bg
    }
    fn bold(&self) -> bool {
        (self.flags & FLAG_BOLD) != 0
    }
    fn italic(&self) -> bool {
        (self.flags & FLAG_ITALIC) != 0
    }
    fn dim(&self) -> bool {
        (self.flags & FLAG_DIM) != 0
    }
    fn underline(&self) -> bool {
        (self.flags & FLAG_UNDERLINE) != 0
    }
    fn inverse(&self) -> bool {
        (self.flags & FLAG_INVERSE) != 0
    }
}

#[derive(Clone, Debug)]
struct CapturedRow {
    cells: Vec<CapturedCell>,
    row_wrapped: bool,
    live_scr_row: Option<u16>,
    is_blank: bool,
    is_safe_blank: bool,
}

struct CapturedGrid {
    rows: Vec<CapturedRow>,
}

impl VtGridLike for CapturedGrid {
    type Cell<'a> = &'a CapturedCell;

    fn cell(&self, row: u16, col: u16) -> Option<Self::Cell<'_>> {
        self.rows
            .get(usize::from(row))
            .and_then(|r| r.cells.get(usize::from(col)))
    }

    fn row_wrapped(&self, row: u16) -> bool {
        self.rows
            .get(usize::from(row))
            .is_some_and(|r| r.row_wrapped)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactVisualRow {
    pub cells: Vec<CapturedCell>,
    pub is_process: bool,
    pub(crate) diff_highlight: Option<EinkDiffRowHighlight>,
    pub fold_badge: Option<String>,
    pub was_truncated_wrap: bool,
    pub row_wrapped: bool,
    pub live_scr_row: Option<u16>,
    pub is_safe_blank: bool,
    is_blank: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactVtView {
    pub cols: u16,
    pub view_rows: u16,
    pub rows: Vec<CompactVisualRow>,
    pub cursor_vis_row: Option<u16>,
    pub cursor_col: u16,
    pub hide_cursor: bool,
    pub timestamp_overlays: Option<Vec<Option<VtTimestampOverlay>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CompactRowLayout {
    pub prefix_end_col: u16,
    pub ellipsis_col: Option<u16>,
    pub badge_start_col: Option<u16>,
}

pub(crate) enum CompactRowItem<'a> {
    Cell {
        col: u16,
        width: u16,
        cell: &'a CapturedCell,
    },
    Ellipsis {
        col: u16,
    },
    BadgeChar {
        col: u16,
        width: u16,
        ch: char,
    },
}

impl CompactVisualRow {
    pub(crate) fn for_each_visual_item<F>(&self, cols: u16, mut f: F)
    where
        F: FnMut(CompactRowItem<'_>),
    {
        let render_cols = cols.min(self.cells.len() as u16);
        if render_cols == 0 {
            return;
        }
        let layout = resolve_compact_row_layout(self, render_cols);
        let mut c = 0u16;
        while c < layout.prefix_end_col && c < render_cols {
            let cell = &self.cells[usize::from(c)];
            if cell.is_wide_continuation() {
                c += 1;
                continue;
            }
            let step = if cell.is_wide() { 2u16 } else { 1u16 };
            f(CompactRowItem::Cell {
                col: c,
                width: step,
                cell,
            });
            c = c.saturating_add(step);
        }
        if let Some(ec) = layout.ellipsis_col {
            if ec < render_cols {
                f(CompactRowItem::Ellipsis { col: ec });
            }
        }
        if let (Some(bcol), Some(ref badge)) = (layout.badge_start_col, &self.fold_badge) {
            let mut cur_col = bcol;
            for ch in badge.chars() {
                let w = ch.width().unwrap_or(1).max(1) as u16;
                if cur_col.saturating_add(w) > render_cols {
                    break;
                }
                f(CompactRowItem::BadgeChar {
                    col: cur_col,
                    width: w,
                    ch,
                });
                cur_col = cur_col.saturating_add(w);
            }
        }
    }
}

/// Resolves exact display columns for a [`CompactVisualRow`], ensuring width-2 CJK cells are
/// never split and any `…` ellipsis + ` [+N]` badge fit cleanly within `cols`.
pub fn resolve_compact_row_layout(row: &CompactVisualRow, cols: u16) -> CompactRowLayout {
    let render_cols = cols.min(row.cells.len() as u16);
    if render_cols == 0 {
        return CompactRowLayout {
            prefix_end_col: 0,
            ellipsis_col: None,
            badge_start_col: None,
        };
    }

    let mut content_end_col = 0u16;
    let mut c = 0u16;
    while c < render_cols {
        let cell = &row.cells[usize::from(c)];
        if cell.is_wide_continuation() {
            c += 1;
            continue;
        }
        let step = if cell.is_wide() { 2u16 } else { 1u16 };
        let cell_end = c.saturating_add(step).min(render_cols);
        if !cell.is_visible_space() {
            content_end_col = cell_end;
        }
        c = c.saturating_add(step);
    }

    let prefix_limit_before = |max_prefix: u16| -> u16 {
        let mut col = 0u16;
        let mut last_non_space = 0u16;
        while col < max_prefix && col < render_cols {
            let cell = &row.cells[usize::from(col)];
            if cell.is_wide_continuation() {
                col += 1;
                continue;
            }
            let step = if cell.is_wide() { 2u16 } else { 1u16 };
            if col.saturating_add(step) > max_prefix {
                break;
            }
            col = col.saturating_add(step);
            if !cell.is_visible_space() {
                last_non_space = col;
            }
        }
        if last_non_space > 0 {
            last_non_space
        } else {
            col
        }
    };

    if let Some(ref badge) = row.fold_badge {
        let bw = badge.width() as u16;
        if render_cols < bw.saturating_add(4) {
            if row.was_truncated_wrap && render_cols >= 2 {
                let cut = prefix_limit_before(render_cols - 1);
                return CompactRowLayout {
                    prefix_end_col: cut,
                    ellipsis_col: Some(cut),
                    badge_start_col: None,
                };
            }
            return CompactRowLayout {
                prefix_end_col: render_cols,
                ellipsis_col: None,
                badge_start_col: None,
            };
        }

        if !row.was_truncated_wrap && content_end_col.saturating_add(bw) <= render_cols {
            return CompactRowLayout {
                prefix_end_col: content_end_col,
                ellipsis_col: None,
                badge_start_col: Some(content_end_col),
            };
        }

        let max_prefix = render_cols.saturating_sub(1 + bw);
        let cut = prefix_limit_before(max_prefix);
        return CompactRowLayout {
            prefix_end_col: cut,
            ellipsis_col: Some(cut),
            badge_start_col: Some(cut + 1),
        };
    }

    if row.was_truncated_wrap && render_cols >= 2 {
        let cut = prefix_limit_before(render_cols - 1);
        return CompactRowLayout {
            prefix_end_col: cut,
            ellipsis_col: Some(cut),
            badge_start_col: None,
        };
    }

    CompactRowLayout {
        prefix_end_col: render_cols,
        ellipsis_col: None,
        badge_start_col: None,
    }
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

fn should_freeze_spinner_at(grid: &CapturedGrid, r: u16, c: u16, rows: u16, cols: u16) -> bool {
    let Some(cell) = grid.cell(r, c) else {
        return false;
    };
    let mut chars = cell.sym().chars();
    let (Some(ch), None) = (chars.next(), chars.next()) else {
        return false;
    };
    if ('\u{2801}'..='\u{28FF}').contains(&ch) {
        !has_cardinal_neighbor(grid, r, c, rows, cols, is_braille_char)
    } else if ('\u{25DC}'..='\u{25E1}').contains(&ch) {
        !has_cardinal_neighbor(grid, r, c, rows, cols, is_arc_or_box_drawing_char)
    } else {
        matches!(ch, '◐' | '◓' | '◑' | '◒' | '◴' | '◷' | '◶' | '◵')
    }
}

fn capture_row_from_screen(
    screen: &vt100::Screen,
    r: u16,
    cols: u16,
    live_scr_row: Option<u16>,
) -> CapturedRow {
    let mut cells = Vec::with_capacity(usize::from(cols));
    let mut is_blank = true;
    let mut is_safe_blank = true;
    for c in 0..cols {
        if let Some(vt_cell) = screen.cell(r, c) {
            let cap = CapturedCell::from_vt_cell(vt_cell);
            if !cap.is_wide_continuation() {
                if cap.has_contents() && !cap.sym().trim().is_empty() {
                    is_blank = false;
                    is_safe_blank = false;
                } else if cap.bgcolor() != vt100::Color::Default || cap.inverse() || cap.underline()
                {
                    is_safe_blank = false;
                }
            }
            cells.push(cap);
        } else {
            cells.push(CapturedCell {
                sym: CompactSym::Inline {
                    bytes: [0; 8],
                    len: 0,
                },
                fg: vt100::Color::Default,
                bg: vt100::Color::Default,
                flags: 0,
            });
        }
    }
    CapturedRow {
        cells,
        row_wrapped: screen.row_wrapped(r),
        live_scr_row,
        is_blank,
        is_safe_blank,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CompactInitialPrefix {
    pub code_fence: CodeFenceState,
    pub diff_state: DiffScanState,
    pub prev_wrapped: bool,
}

/// Incremental checkpointed cache of retained-history fence and unified-diff state above
/// compact mode's lookback window, keyed by `(vt_seq, total_sb, cols, scr_rows)`.
#[derive(Clone, Debug, Default)]
pub struct CompactPrefixCache {
    key: Option<(u64, usize, u16, u16)>,
    checkpoints: Vec<CompactInitialPrefix>,
    last_exact: Option<(usize, CompactInitialPrefix)>,
}

impl CompactPrefixCache {
    pub fn clear(&mut self) {
        self.key = None;
        self.checkpoints.clear();
        self.last_exact = None;
    }

    pub(crate) fn resolve(
        &mut self,
        screen: &mut vt100::Screen,
        vt_seq: u64,
        end_abs: usize,
        total_sb: usize,
        scr_rows: u16,
        cols: u16,
    ) -> CompactInitialPrefix {
        if end_abs == 0 || scr_rows == 0 || cols == 0 {
            return CompactInitialPrefix::default();
        }
        let key = (vt_seq, total_sb, cols, scr_rows);
        if self.key != Some(key) {
            self.key = Some(key);
            self.checkpoints.clear();
            self.checkpoints.push(CompactInitialPrefix::default());
            self.last_exact = None;
        }
        if let Some((cached_abs, cached)) = self.last_exact {
            if cached_abs == end_abs {
                return cached;
            }
        }
        let start_cp = (end_abs / COMPACT_PREFIX_CHECKPOINT_STRIDE)
            .min(self.checkpoints.len().saturating_sub(1));
        let mut cur_abs = start_cp * COMPACT_PREFIX_CHECKPOINT_STRIDE;
        let mut state = self.checkpoints[start_cp];
        if let Some((prev_abs, prev_state)) = self.last_exact {
            if prev_abs > cur_abs && prev_abs <= end_abs {
                cur_abs = prev_abs;
                state = prev_state;
            }
        }

        let scr_rows_usize = usize::from(scr_rows);
        while cur_abs < end_abs {
            let (sb, r_start, take) = if cur_abs < total_sb {
                let sb = total_sb - cur_abs;
                let take = (end_abs - cur_abs).min(scr_rows_usize);
                (sb, 0u16, take)
            } else {
                let r_start = cur_abs - total_sb;
                let take = (end_abs - cur_abs).min(scr_rows_usize - r_start);
                (0usize, r_start as u16, take)
            };
            screen.set_scrollback(sb);
            for off in 0..take {
                let r = r_start + (off as u16);
                let abs_idx = cur_abs + off;
                let row_wrapped = screen.row_wrapped(r);
                let row_is_fence = !state.prev_wrapped
                    && advance_code_fence_state(
                        &mut state.code_fence,
                        vt_row_fence_line(screen, r, cols),
                    );
                if row_is_fence {
                    state.diff_state = DiffScanState {
                        prev_wrapped: row_wrapped,
                        ..DiffScanState::default()
                    };
                } else if state.code_fence.is_open() {
                    state.diff_state.prev_wrapped = row_wrapped;
                    state.diff_state.prev_protected = false;
                    state.diff_state.prev_highlight = None;
                } else {
                    let _ = step_diff_row_state(screen, r, scr_rows, cols, &mut state.diff_state);
                }
                state.prev_wrapped = row_wrapped;
                if abs_idx + 1 == self.checkpoints.len() * COMPACT_PREFIX_CHECKPOINT_STRIDE {
                    self.checkpoints.push(state);
                }
            }
            cur_abs += take;
        }
        self.last_exact = Some((end_abs, state));
        state
    }
}

fn harvest_grid_range(
    screen: &mut vt100::Screen,
    start_abs: usize,
    end_abs_incl: usize,
    total_sb: usize,
    live_top_abs: usize,
    scr_rows: u16,
    cols: u16,
) -> CapturedGrid {
    let count = end_abs_incl.saturating_sub(start_abs) + 1;
    let mut rows = Vec::with_capacity(count);
    let scr_rows_usize = usize::from(scr_rows);
    let mut cur_abs = start_abs;
    while cur_abs <= end_abs_incl {
        let (sb, r_start, take) = if cur_abs < total_sb {
            let sb = total_sb - cur_abs;
            let take = (end_abs_incl - cur_abs + 1).min(scr_rows_usize);
            (sb, 0u16, take)
        } else {
            let r_start = cur_abs - total_sb;
            let take = (end_abs_incl - cur_abs + 1).min(scr_rows_usize - r_start);
            (0usize, r_start as u16, take)
        };
        screen.set_scrollback(sb);
        for off in 0..take {
            let r = r_start + (off as u16);
            let abs_idx = cur_abs + off;
            let live_scr_row = (abs_idx >= live_top_abs && abs_idx < live_top_abs + scr_rows_usize)
                .then(|| (abs_idx - live_top_abs) as u16);
            rows.push(capture_row_from_screen(screen, r, cols, live_scr_row));
        }
        cur_abs += take;
    }
    CapturedGrid { rows }
}

fn extract_row_text_raw(row: &CompactVisualRow, cols: u16) -> (String, u16) {
    let mut raw = String::new();
    let mut first_non_space: Option<u16> = None;
    let mut prev_col = 0u16;
    row.for_each_visual_item(cols, |item| match item {
        CompactRowItem::Cell { col, width, cell } => {
            let sym = cell.sym();
            if !sym.is_empty() && sym != " " {
                if first_non_space.is_none() {
                    first_non_space = Some(col);
                }
                if col > prev_col {
                    raw.extend(std::iter::repeat_n(' ', usize::from(col - prev_col)));
                }
                prev_col = col.saturating_add(width);
                raw.push_str(sym);
            }
        }
        CompactRowItem::Ellipsis { col } => {
            if first_non_space.is_none() {
                first_non_space = Some(col);
            }
            if col > prev_col {
                raw.extend(std::iter::repeat_n(' ', usize::from(col - prev_col)));
            }
            prev_col = col + 1;
            raw.push('…');
        }
        CompactRowItem::BadgeChar { col, width, ch } => {
            if col > prev_col {
                raw.extend(std::iter::repeat_n(' ', usize::from(col - prev_col)));
            }
            prev_col = col.saturating_add(width);
            raw.push(ch);
        }
    });
    let trimmed = raw.trim_end().to_string();
    (trimmed, first_non_space.unwrap_or(0))
}

fn build_logical_lines_for_compact(rows: &[CompactVisualRow], cols: u16) -> Vec<ScreenLogicalLine> {
    let mut out = Vec::new();
    let mut cur_raw = String::new();
    let mut cur_indent = 0u16;
    let mut has_started = false;
    let total = rows.len();

    for (idx, row) in rows.iter().enumerate() {
        let (row_str, first_non_space) = extract_row_text_raw(row, cols);
        if !has_started {
            cur_indent = first_non_space;
            cur_raw.push_str(&row_str);
            has_started = true;
        } else {
            cur_raw.push_str(&row_str);
        }
        if !row.row_wrapped || idx + 1 == total {
            let norm = normalize_anchor_line(&cur_raw);
            let is_blank = norm.is_empty();
            out.push(ScreenLogicalLine {
                raw: std::mem::take(&mut cur_raw),
                norm,
                end_row: idx as u16,
                indent: cur_indent,
                is_blank,
            });
            has_started = false;
            cur_indent = 0;
        }
    }
    out
}

fn find_process_chain_end(
    grid: &CapturedGrid,
    proc_class: &[ProcessRowClass],
    start: usize,
    protect_cursor: bool,
    cur_row: u16,
) -> usize {
    const MAX_BRIDGE_BLANKS: usize = 2;
    let total_rows = grid.rows.len();
    let mut end = start;
    while end + 1 < total_rows {
        if proc_class[end + 1] != ProcessRowClass::None {
            end += 1;
            continue;
        }
        // Bridge up to MAX_BRIDGE_BLANKS consecutive safe blank separator rows strictly
        // between process rows (e.g. multi-paragraph thinking followed by tool calls).
        let mut blanks = 0usize;
        while blanks < MAX_BRIDGE_BLANKS {
            let idx = end + 1 + blanks;
            if idx >= total_rows
                || !grid.rows[idx].is_safe_blank
                || (protect_cursor && grid.rows[idx].live_scr_row == Some(cur_row))
            {
                break;
            }
            blanks += 1;
        }
        if blanks > 0
            && end + 1 + blanks < total_rows
            && proc_class[end + 1 + blanks] != ProcessRowClass::None
        {
            end += 1 + blanks;
        } else {
            break;
        }
    }
    end
}

#[derive(Clone, Copy)]
struct OuterBlankContext {
    is_process: bool,
    is_safe_blank: bool,
    is_protected: bool,
    prev_is_process: bool,
    next_is_process: bool,
    has_non_blank_after: bool,
}

fn should_trim_outer_process_blank(ctx: OuterBlankContext) -> bool {
    if ctx.is_process || !ctx.is_safe_blank || ctx.is_protected {
        return false;
    }
    ctx.next_is_process || (ctx.prev_is_process && ctx.has_non_blank_after)
}

fn count_compacted_rows(
    grid: &CapturedGrid,
    proc_class: &[ProcessRowClass],
    bottom_rel_idx: usize,
    protect_cursor: bool,
    cur_row: u16,
) -> (usize, Option<usize>) {
    const FLAG_PROCESS: u8 = 1 << 0;
    const FLAG_BLANK: u8 = 1 << 1;
    const FLAG_SAFE_BLANK: u8 = 1 << 2;
    const FLAG_PROTECTED_CURSOR: u8 = 1 << 3;

    let total_rows = grid.rows.len();
    let mut collapsed: Vec<u8> = Vec::with_capacity(total_rows);
    let mut raw_bottom_vis_idx = None;
    let mut i = 0usize;
    while i < total_rows {
        if proc_class[i] == ProcessRowClass::None {
            if i == bottom_rel_idx {
                raw_bottom_vis_idx = Some(collapsed.len());
            }
            let mut flags = 0u8;
            if grid.rows[i].is_blank {
                flags |= FLAG_BLANK;
            }
            if grid.rows[i].is_safe_blank {
                flags |= FLAG_SAFE_BLANK;
            }
            if protect_cursor && grid.rows[i].live_scr_row == Some(cur_row) {
                flags |= FLAG_PROTECTED_CURSOR;
            }
            collapsed.push(flags);
            i += 1;
        } else {
            let end = find_process_chain_end(grid, proc_class, i, protect_cursor, cur_row);
            if bottom_rel_idx >= i && bottom_rel_idx <= end {
                raw_bottom_vis_idx = Some(collapsed.len());
            }
            collapsed.push(FLAG_PROCESS);
            i = end + 1;
        }
    }

    let len = collapsed.len();
    let last_non_blank = collapsed.iter().rposition(|&f| (f & FLAG_BLANK) == 0);
    let mut total_vis = 0usize;
    let mut bottom_vis_idx = None;
    for k in 0..len {
        let f = collapsed[k];
        let prev_is_process = k > 0 && (collapsed[k - 1] & FLAG_PROCESS) != 0;
        let next_is_process = k + 1 < len && (collapsed[k + 1] & FLAG_PROCESS) != 0;
        let trimmed = should_trim_outer_process_blank(OuterBlankContext {
            is_process: (f & FLAG_PROCESS) != 0,
            is_safe_blank: (f & FLAG_SAFE_BLANK) != 0,
            is_protected: (f & FLAG_PROTECTED_CURSOR) != 0,
            prev_is_process,
            next_is_process,
            has_non_blank_after: last_non_blank.is_some_and(|last| k < last),
        });
        if !trimmed {
            if raw_bottom_vis_idx == Some(k) {
                bottom_vis_idx = Some(total_vis);
            }
            total_vis += 1;
        } else if raw_bottom_vis_idx == Some(k) {
            bottom_vis_idx = Some(total_vis.saturating_sub(1));
        }
    }
    (total_vis, bottom_vis_idx.filter(|&idx| idx < total_vis))
}

#[allow(clippy::too_many_arguments)]
fn classify_harvested_grid(
    screen: &mut vt100::Screen,
    vt_seq: u64,
    prefix_cache: &mut CompactPrefixCache,
    grid: &CapturedGrid,
    lookback_start: usize,
    total_sb: usize,
    scr_rows: u16,
    eff_cols: u16,
    protect_cursor: bool,
    cur_row: u16,
    keep_diff_highlight: bool,
) -> (Vec<ProcessRowClass>, Option<DetectedDiffRows>) {
    let prefix = if lookback_start > 0 {
        prefix_cache.resolve(screen, vt_seq, lookback_start, total_sb, scr_rows, eff_cols)
    } else {
        CompactInitialPrefix::default()
    };
    let grid_rows = u16::try_from(grid.rows.len()).unwrap_or(u16::MAX);
    let mut proc_class = detect_process_rows_with_class_and_wrap(
        grid,
        grid_rows,
        eff_cols,
        prefix.code_fence,
        prefix.prev_wrapped,
    );
    let need_diff = keep_diff_highlight || proc_class.iter().any(|&c| c != ProcessRowClass::None);
    let detected_diff = need_diff.then(|| {
        detect_diff_rows_with_mask_on_grid_with_initial(
            grid,
            grid_rows,
            eff_cols,
            prefix.diff_state,
        )
    });

    for (i, cls) in proc_class.iter_mut().enumerate().take(grid.rows.len()) {
        if protect_cursor && grid.rows[i].live_scr_row == Some(cur_row) {
            *cls = ProcessRowClass::None;
        }
        if detected_diff.as_ref().is_some_and(|d| d.protected[i]) {
            *cls = ProcessRowClass::None;
        }
    }
    (proc_class, detected_diff)
}

/// Builds a compacted view of the active main-screen `vt100::Screen`, collapsing each
/// contiguous AI process/tool chain into a single live ticker row while pulling earlier
/// conversation lines from scrollback to fill freed rows.
///
/// Returns `None` when `screen.alternate_screen()` is active or the viewport is empty.
#[allow(clippy::too_many_arguments)]
pub fn build_compact_vt_view(
    screen: &mut vt100::Screen,
    row_start: u16,
    view_rows: u16,
    cols: u16,
    scrollback_offset: usize,
    eink_mode: bool,
    eink_color: bool,
    timestamp_entries: &[ReplyTimestampEntry],
    allow_tail_fallback: bool,
    now_secs: u64,
    utc_offset_secs: i64,
) -> Option<CompactVtView> {
    build_compact_vt_view_with_cache(
        screen,
        row_start,
        view_rows,
        cols,
        scrollback_offset,
        eink_mode,
        eink_color,
        timestamp_entries,
        allow_tail_fallback,
        now_secs,
        utc_offset_secs,
        None,
    )
}

/// Cache-backed variant of [`build_compact_vt_view`] reusing a per-terminal
/// [`CompactPrefixCache`] keyed by `(vt_seq, total_sb, cols, scr_rows)`.
#[allow(clippy::too_many_arguments)]
pub fn build_compact_vt_view_with_cache(
    screen: &mut vt100::Screen,
    row_start: u16,
    view_rows: u16,
    cols: u16,
    scrollback_offset: usize,
    eink_mode: bool,
    eink_color: bool,
    timestamp_entries: &[ReplyTimestampEntry],
    allow_tail_fallback: bool,
    now_secs: u64,
    utc_offset_secs: i64,
    prefix_cache: Option<(u64, &mut CompactPrefixCache)>,
) -> Option<CompactVtView> {
    if screen.alternate_screen() || view_rows == 0 || cols == 0 {
        return None;
    }

    let orig_sb = screen.scrollback();
    let (cur_row, cur_col) = screen.cursor_position();
    let hide_cursor = screen.hide_cursor();
    let (scr_rows_nz, scr_cols_nz) = screen.size();
    let scr_rows = scr_rows_nz.get();
    let scr_cols = scr_cols_nz.get();
    let eff_rows = view_rows.min(scr_rows);
    let eff_cols = cols.min(scr_cols);
    if eff_rows == 0 || eff_cols == 0 {
        return None;
    }
    let row_start = row_start.min(scr_rows.saturating_sub(eff_rows));
    let total_sb = screen.scrollback_len();
    let total_timeline = total_sb.saturating_add(usize::from(scr_rows));
    if total_timeline == 0 {
        return None;
    }

    let mut local_cache;
    let (vt_seq, active_prefix_cache) = match prefix_cache {
        Some((seq, cache)) => (seq, cache),
        None => {
            local_cache = CompactPrefixCache::default();
            (0, &mut local_cache)
        }
    };

    let guard = ScrollbackRestoreGuard { screen, orig_sb };

    let eff_rows_usize = usize::from(eff_rows);
    let live_top_abs = total_sb.saturating_sub(orig_sb);
    let view_top_abs = live_top_abs.saturating_add(usize::from(row_start));
    let bottom_abs = view_top_abs
        .saturating_add(eff_rows_usize - 1)
        .min(total_timeline - 1);
    let initial_lookback = eff_rows_usize
        .clamp(16, COMPACT_INITIAL_LOOKBACK_MAX)
        .min(MAX_COMPACT_HARVEST_ROWS.saturating_sub(eff_rows_usize));
    let mut lookback_start = view_top_abs.saturating_sub(initial_lookback);
    let mut harvest_end = if scrollback_offset > 0 && lookback_start == 0 {
        bottom_abs
            .saturating_add(initial_lookback)
            .min(total_timeline - 1)
    } else {
        bottom_abs
    };

    let mut grid = harvest_grid_range(
        guard.screen,
        lookback_start,
        harvest_end,
        total_sb,
        live_top_abs,
        scr_rows,
        eff_cols,
    );
    if grid.rows.is_empty() {
        return None;
    }

    let protect_cursor = scrollback_offset == 0 && !hide_cursor;
    let keep_diff_highlight = eink_mode && eink_color;
    let (mut proc_class, mut detected_diff) = classify_harvested_grid(
        guard.screen,
        vt_seq,
        active_prefix_cache,
        &grid,
        lookback_start,
        total_sb,
        scr_rows,
        eff_cols,
        protect_cursor,
        cur_row,
        keep_diff_highlight,
    );

    let mut backward_step = initial_lookback.max(64);
    while lookback_start > 0 {
        let bottom_rel_idx = bottom_abs.saturating_sub(lookback_start);
        let (total_vis, bottom_vis_idx) =
            count_compacted_rows(&grid, &proc_class, bottom_rel_idx, protect_cursor, cur_row);
        let anchor = bottom_vis_idx.unwrap_or_else(|| total_vis.saturating_sub(1));
        let win_start = (anchor + 1).saturating_sub(eff_rows_usize);
        let top_may_continue = win_start == 0
            || (win_start <= 2 && grid.rows[..win_start].iter().all(|r| r.is_safe_blank));
        if anchor + 1 >= eff_rows_usize && !top_may_continue {
            break;
        }
        let remaining_cap = MAX_COMPACT_HARVEST_ROWS.saturating_sub(grid.rows.len());
        let want = backward_step.min(lookback_start).min(remaining_cap);
        if want == 0 {
            break;
        }
        let new_start = lookback_start - want;
        let mut older = harvest_grid_range(
            guard.screen,
            new_start,
            lookback_start - 1,
            total_sb,
            live_top_abs,
            scr_rows,
            eff_cols,
        );
        older.rows.append(&mut grid.rows);
        grid.rows = older.rows;
        lookback_start = new_start;
        backward_step = backward_step.saturating_mul(2);
        (proc_class, detected_diff) = classify_harvested_grid(
            guard.screen,
            vt_seq,
            active_prefix_cache,
            &grid,
            lookback_start,
            total_sb,
            scr_rows,
            eff_cols,
            protect_cursor,
            cur_row,
            keep_diff_highlight,
        );
    }

    if scrollback_offset > 0 && lookback_start == 0 {
        let mut forward_step = initial_lookback.max(64);
        while harvest_end + 1 < total_timeline {
            let bottom_rel_idx = bottom_abs.saturating_sub(lookback_start);
            let (total_vis, _) =
                count_compacted_rows(&grid, &proc_class, bottom_rel_idx, protect_cursor, cur_row);
            let bottom_may_continue = total_vis == eff_rows_usize
                && (proc_class
                    .last()
                    .is_some_and(|&c| c != ProcessRowClass::None)
                    || grid.rows.last().is_some_and(|r| r.is_safe_blank));
            if total_vis >= eff_rows_usize && !bottom_may_continue {
                break;
            }
            let remaining_cap = MAX_COMPACT_HARVEST_ROWS.saturating_sub(grid.rows.len());
            let want = forward_step
                .min(total_timeline - 1 - harvest_end)
                .min(remaining_cap);
            if want == 0 {
                break;
            }
            let new_end = harvest_end + want;
            let mut newer = harvest_grid_range(
                guard.screen,
                harvest_end + 1,
                new_end,
                total_sb,
                live_top_abs,
                scr_rows,
                eff_cols,
            );
            grid.rows.append(&mut newer.rows);
            harvest_end = new_end;
            forward_step = forward_step.saturating_mul(2);
            (proc_class, detected_diff) = classify_harvested_grid(
                guard.screen,
                vt_seq,
                active_prefix_cache,
                &grid,
                lookback_start,
                total_sb,
                scr_rows,
                eff_cols,
                protect_cursor,
                cur_row,
                keep_diff_highlight,
            );
        }
    }

    drop(guard);

    let grid_rows = u16::try_from(grid.rows.len()).unwrap_or(u16::MAX);
    if eink_mode {
        for r in 0..grid_rows {
            for c in 0..eff_cols {
                if should_freeze_spinner_at(&grid, r, c, grid_rows, eff_cols) {
                    if let Some(cell) = grid.rows[usize::from(r)].cells.get_mut(usize::from(c)) {
                        cell.flags |= FLAG_EINK_FREEZE_SPINNER;
                    }
                }
            }
        }
    }

    let bottom_rel_idx = bottom_abs.saturating_sub(lookback_start);
    let mut all_vis: Vec<CompactVisualRow> = Vec::with_capacity(grid.rows.len());
    let mut bottom_vis_idx: Option<usize> = None;
    let mut cursor_all_vis_idx: Option<usize> = None;

    let mut i = 0usize;
    let total_rows = grid.rows.len();
    while i < total_rows {
        if proc_class[i] == ProcessRowClass::None {
            let vis_idx = all_vis.len();
            if i == bottom_rel_idx {
                bottom_vis_idx = Some(vis_idx);
            }
            if scrollback_offset == 0 && grid.rows[i].live_scr_row == Some(cur_row) {
                cursor_all_vis_idx = Some(vis_idx);
            }
            let row_wrapped = grid.rows[i].row_wrapped;
            let live_scr_row = grid.rows[i].live_scr_row;
            let is_safe_blank = grid.rows[i].is_safe_blank;
            let is_blank = grid.rows[i].is_blank;
            let diff_highlight = keep_diff_highlight
                .then(|| detected_diff.as_ref().and_then(|d| d.highlights[i]))
                .flatten();
            all_vis.push(CompactVisualRow {
                cells: std::mem::take(&mut grid.rows[i].cells),
                is_process: false,
                diff_highlight,
                fold_badge: None,
                was_truncated_wrap: false,
                row_wrapped,
                live_scr_row,
                is_safe_blank,
                is_blank,
            });
            i += 1;
            continue;
        }

        let start = i;
        let end = find_process_chain_end(&grid, &proc_class, start, protect_cursor, cur_row);

        let is_wrap_cont = |j: usize| j > start && grid.rows[j - 1].row_wrapped;
        let logical_lines = (start..=end)
            .filter(|&j| proc_class[j] != ProcessRowClass::None && !is_wrap_cont(j))
            .count();
        let chosen = (start..=end)
            .rev()
            .find(|&j| proc_class[j] == ProcessRowClass::Primary && !is_wrap_cont(j))
            .or_else(|| {
                (start..=end)
                    .rev()
                    .find(|&j| proc_class[j] != ProcessRowClass::None && !is_wrap_cont(j))
            })
            .unwrap_or(end);

        let hidden_lines = logical_lines.saturating_sub(1);
        let fold_badge = (hidden_lines > 0).then(|| format!(" [+{hidden_lines}]"));
        let vis_idx = all_vis.len();
        if bottom_rel_idx >= start && bottom_rel_idx <= end {
            bottom_vis_idx = Some(vis_idx);
        }
        if scrollback_offset == 0
            && (start..=end).any(|j| grid.rows[j].live_scr_row == Some(cur_row))
        {
            cursor_all_vis_idx = Some(vis_idx);
        }
        let was_truncated_wrap = grid.rows[chosen].row_wrapped;
        let live_scr_row = grid.rows[chosen].live_scr_row;
        all_vis.push(CompactVisualRow {
            cells: std::mem::take(&mut grid.rows[chosen].cells),
            is_process: true,
            diff_highlight: None,
            fold_badge,
            was_truncated_wrap,
            row_wrapped: false,
            live_scr_row,
            is_safe_blank: false,
            is_blank: false,
        });
        i = end + 1;
    }

    let protected_timestamp_rows = if !timestamp_entries.is_empty() && eff_cols >= 5 {
        let all_len = u16::try_from(all_vis.len()).unwrap_or(u16::MAX);
        let logical = build_logical_lines_for_compact(&all_vis[..usize::from(all_len)], eff_cols);
        let pre_cursor = if protect_cursor {
            cursor_all_vis_idx.and_then(|idx| u16::try_from(idx).ok())
        } else {
            None
        };
        compute_timestamp_overlays_from_logical_lines(
            logical,
            |r| all_vis.get(usize::from(r)).is_some_and(|row| row.is_blank),
            |r| {
                all_vis
                    .get(usize::from(r))
                    .is_some_and(|row| row.is_safe_blank)
            },
            0,
            all_len,
            eff_cols,
            scrollback_offset,
            pre_cursor,
            timestamp_entries,
            allow_tail_fallback && scrollback_offset == 0,
            now_secs,
            utc_offset_secs,
        )
    } else {
        None
    };

    let last_non_blank = all_vis.iter().rposition(|row| !row.is_blank);
    let orig_len = all_vis.len();
    let mut keep = vec![true; orig_len];
    for k in 0..orig_len {
        let prev_is_process = k > 0 && all_vis[k - 1].is_process;
        let next_is_process = k + 1 < orig_len && all_vis[k + 1].is_process;
        let is_protected_cursor = protect_cursor && all_vis[k].live_scr_row == Some(cur_row);
        let is_protected_timestamp = protected_timestamp_rows
            .as_ref()
            .and_then(|ov| ov.get(k))
            .is_some_and(Option::is_some);
        if should_trim_outer_process_blank(OuterBlankContext {
            is_process: all_vis[k].is_process,
            is_safe_blank: all_vis[k].is_safe_blank,
            is_protected: is_protected_cursor || is_protected_timestamp,
            prev_is_process,
            next_is_process,
            has_non_blank_after: last_non_blank.is_some_and(|last| k < last),
        }) {
            keep[k] = false;
        }
    }

    let mut filtered = Vec::with_capacity(orig_len);
    let mut new_bottom_vis_idx: Option<usize> = None;
    let mut new_cursor_all_vis_idx: Option<usize> = None;
    for (k, row) in all_vis.into_iter().enumerate() {
        if keep[k] {
            let new_idx = filtered.len();
            if bottom_vis_idx == Some(k) {
                new_bottom_vis_idx = Some(new_idx);
            }
            if cursor_all_vis_idx == Some(k) {
                new_cursor_all_vis_idx = Some(new_idx);
            }
            filtered.push(row);
        } else {
            let snap_idx = filtered.len().saturating_sub(1);
            if bottom_vis_idx == Some(k) {
                new_bottom_vis_idx = Some(snap_idx);
            }
            if cursor_all_vis_idx == Some(k) {
                new_cursor_all_vis_idx = Some(snap_idx);
            }
        }
    }
    let mut all_vis = filtered;
    let bottom_vis_idx = new_bottom_vis_idx.filter(|&idx| idx < all_vis.len());
    let cursor_all_vis_idx = new_cursor_all_vis_idx.filter(|&idx| idx < all_vis.len());

    let anchor = bottom_vis_idx.unwrap_or_else(|| all_vis.len().saturating_sub(1));
    let (win_start, win_end) = if anchor + 1 >= eff_rows_usize {
        (anchor + 1 - eff_rows_usize, anchor + 1)
    } else {
        (0, all_vis.len().min(eff_rows_usize))
    };

    all_vis.truncate(win_end);
    if win_start > 0 {
        all_vis.drain(..win_start);
    }
    let visible_rows = all_vis;
    let cursor_vis_row = cursor_all_vis_idx
        .filter(|&idx| idx >= win_start && idx < win_end)
        .map(|idx| (idx - win_start) as u16);

    let timestamp_overlays = if !timestamp_entries.is_empty() && eff_cols >= 5 {
        let vis_len = visible_rows.len() as u16;
        let logical = build_logical_lines_for_compact(&visible_rows, eff_cols);
        compute_timestamp_overlays_from_logical_lines(
            logical,
            |r| {
                visible_rows
                    .get(usize::from(r))
                    .is_some_and(|row| row.is_blank)
            },
            |r| {
                visible_rows
                    .get(usize::from(r))
                    .is_some_and(|row| row.is_safe_blank)
            },
            0,
            vis_len,
            eff_cols,
            scrollback_offset,
            if protect_cursor { cursor_vis_row } else { None },
            timestamp_entries,
            allow_tail_fallback && scrollback_offset == 0,
            now_secs,
            utc_offset_secs,
        )
    } else {
        None
    };

    Some(CompactVtView {
        cols: eff_cols,
        view_rows: eff_rows,
        rows: visible_rows,
        cursor_vis_row,
        cursor_col: cur_col.min(eff_cols.saturating_sub(1)),
        hide_cursor,
        timestamp_overlays,
    })
}

impl CompactVtView {
    /// Extracts WYSIWYG selected text across compacted visual rows, joining consecutive
    /// non-collapsed rows that had `row_wrapped == true`.
    pub fn extract_selected_text(&self, sel: &TerminalSelection) -> String {
        if !sel.is_non_empty() || self.rows.is_empty() || self.cols == 0 {
            return String::new();
        }
        let ((sr, sc), (er, ec)) = sel.normalized();
        let max_row = (self.rows.len() - 1) as u16;
        if sr > max_row {
            return String::new();
        }
        let er = er.min(max_row);
        let max_col = self.cols.saturating_sub(1);
        let mut out = String::new();

        for vr in sr..=er {
            let row = &self.rows[usize::from(vr)];
            let start_c = if vr == sr { sc.min(max_col) } else { 0 };
            let end_c = if vr == er { ec.min(max_col) } else { max_col };

            let mut row_buf = String::new();
            row.for_each_visual_item(self.cols, |item| match item {
                CompactRowItem::Cell { col, width, cell } => {
                    if col.saturating_add(width - 1) >= start_c && col <= end_c {
                        let sym = cell.sym();
                        row_buf.push_str(if sym.is_empty() { " " } else { sym });
                    }
                }
                CompactRowItem::Ellipsis { col } => {
                    if col >= start_c && col <= end_c {
                        row_buf.push('…');
                    }
                }
                CompactRowItem::BadgeChar { col, ch, .. } => {
                    if col >= start_c && col <= end_c {
                        row_buf.push(ch);
                    }
                }
            });

            if vr < er && row.row_wrapped {
                out.push_str(&row_buf);
            } else {
                out.push_str(row_buf.trim_end());
                if vr < er {
                    out.push('\n');
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU16;

    fn nz(v: u16) -> NonZeroU16 {
        NonZeroU16::new(v).unwrap()
    }

    fn row_text(view: &CompactVtView, vr: usize) -> String {
        extract_row_text_raw(&view.rows[vr], view.cols).0
    }

    #[test]
    fn collapses_antigravity_tool_chain_to_single_primary_row_with_badge() {
        let mut parser = vt100::Parser::new(nz(12), nz(84), 50);
        parser.process(
            concat!(
                "> Fix the build\r\n",
                "\r\n",
                "Thought for 14.0s (Examining the accessory button configuration reveals...)\r\n",
                "● Ran 1 command, checked 1 task (cd /workspace/demo && git statu...)\r\n",
                "● Explored 3 files (HelperConfig.kt, CommandBar...)\r\n",
                "… 4 more actions (2 reads, 2 tasks) …\r\n",
                "● Explored 1 file (CommandHost.kt)\r\n",
                "● Checked 1 task (task-101) (ctrl+o to expand)\r\n",
                "\r\n",
                "All checks are done.\r\n",
                "\r\n",
                "❯ ",
            )
            .as_bytes(),
        );
        let view = build_compact_vt_view(
            parser.screen_mut(),
            0,
            12,
            84,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();

        let texts: Vec<String> = (0..view.rows.len()).map(|i| row_text(&view, i)).collect();
        assert_eq!(texts[0], "> Fix the build");
        assert!(
            texts[1].contains("● Checked 1 task (task-101)"),
            "expected latest primary row, got {:?}",
            texts[1]
        );
        assert!(
            texts[1].ends_with(" [+5]"),
            "expected [+5] badge, got {:?}",
            texts[1]
        );
        assert_eq!(texts[2], "All checks are done.");
        assert_eq!(texts[3], "");
        assert_eq!(texts[4], "❯");
        assert_eq!(view.cursor_vis_row, Some(4));
    }

    #[test]
    fn checked_and_read_with_digits_classify_without_hint_while_prose_stays_normal() {
        let mut parser = vt100::Parser::new(nz(10), nz(80), 0);
        parser.process(
            concat!(
                "Thought for <1s\r\n",
                "● Checked 1 task (task-101)\r\n",
                "● Read 2 files\r\n",
                "\r\n",
                "● Checked the logs and fixed it.\r\n",
                "● Read the docs first.\r\n",
            )
            .as_bytes(),
        );
        let view = build_compact_vt_view(
            parser.screen_mut(),
            0,
            10,
            80,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        let texts: Vec<String> = (0..view.rows.len()).map(|i| row_text(&view, i)).collect();
        assert_eq!(texts[0], "● Read 2 files [+2]");
        assert_eq!(texts[1], "● Checked the logs and fixed it.");
        assert_eq!(texts[2], "● Read the docs first.");
    }

    #[test]
    fn tool_with_sub_details_picks_latest_primary_header_never_sub_line() {
        let mut parser = vt100::Parser::new(nz(10), nz(72), 0);
        parser.process(
            concat!(
                "Thought for 2.0s\r\n",
                "● Ran 1 command\r\n",
                "  \x1b[2m⎿  cargo test\x1b[0m\r\n",
                "  \x1b[2m└ Tip: Use --lib for fast runs\x1b[0m\r\n",
                "\r\n",
                "Done.\r\n",
            )
            .as_bytes(),
        );
        let view = build_compact_vt_view(
            parser.screen_mut(),
            0,
            10,
            72,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        let texts: Vec<String> = (0..view.rows.len()).map(|i| row_text(&view, i)).collect();
        assert_eq!(texts[0], "● Ran 1 command [+3]");
        assert!(!view.rows[0].was_truncated_wrap);
        assert_eq!(texts[1], "Done.");
    }

    #[test]
    fn bridges_single_safe_blank_between_process_rows_and_trims_outer_safe_blanks() {
        let mut parser = vt100::Parser::new(nz(12), nz(72), 0);
        parser.process(
            concat!(
                "User prompt\r\n",
                "\r\n",
                "Thought for 1s\r\n",
                "\r\n",
                "● Ran 1 command\r\n",
                "\x1b[48;5;236m   \x1b[0m\r\n",
                "● Explored 2 files\r\n",
                "\r\n",
                "Reply\r\n",
            )
            .as_bytes(),
        );
        let view = build_compact_vt_view(
            parser.screen_mut(),
            0,
            12,
            72,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        let texts: Vec<String> = (0..view.rows.len()).map(|i| row_text(&view, i)).collect();
        // Safe blank between Thought and Ran is bridged; outer safe blanks around process rows
        // are trimmed; styled blank (bg!=Default) is NOT trimmed or bridged.
        assert_eq!(texts[0], "User prompt");
        assert_eq!(texts[1], "● Ran 1 command [+1]");
        assert_eq!(texts[2], ""); // styled blank preserved!
        assert_eq!(texts[3], "● Explored 2 files");
        assert_eq!(texts[4], "Reply");
    }

    #[test]
    fn trims_outer_blanks_around_single_process_summary_while_protecting_cursor_double_blank_and_scrollback(
    ) {
        // 1. Single Antigravity summary flanked by blank lines compresses 3 rows -> 1 row,
        // while a double blank above trims only the 1 adjacent padding row.
        let mut p1 = vt100::Parser::new(nz(10), nz(90), 0);
        p1.process(
            concat!(
                "Checking device state:\r\n",
                "\r\n",
                "\r\n",
                "Ran 2 commands (cmd1 · cmd2) (ctrl+o to expand)\r\n",
                "\r\n",
                "Device is ready.\r\n",
            )
            .as_bytes(),
        );
        let v1 = build_compact_vt_view(
            p1.screen_mut(),
            0,
            10,
            90,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        let t1: Vec<String> = (0..v1.rows.len()).map(|i| row_text(&v1, i)).collect();
        assert_eq!(t1[0], "Checking device state:");
        assert_eq!(t1[1], ""); // second blank above is preserved
        assert_eq!(t1[2], "Ran 2 commands (cmd1 · cmd2) (ctrl+o to expand)");
        assert_eq!(t1[3], "Device is ready.");

        // 2. Cursor sitting on an adjacent blank row is never trimmed.
        let mut p2 = vt100::Parser::new(nz(6), nz(60), 0);
        p2.process(
            concat!(
                "Ran 2 commands (cmd1) (ctrl+o to expand)\r\n",
                "\r\n",
                "Footer\r\n",
                "\x1b[2;1H",
            )
            .as_bytes(),
        );
        let v2 =
            build_compact_vt_view(p2.screen_mut(), 0, 6, 60, 0, false, false, &[], false, 0, 0)
                .unwrap();
        let t2: Vec<String> = (0..v2.rows.len()).map(|i| row_text(&v2, i)).collect();
        assert_eq!(t2[0], "Ran 2 commands (cmd1) (ctrl+o to expand)");
        assert_eq!(t2[1], "");
        assert_eq!(t2[2], "Footer");
        assert_eq!(v2.cursor_vis_row, Some(1));

        // 3. Freed height from trimmed outer blanks pulls additional history from scrollback.
        let mut p3 = vt100::Parser::new(nz(5), nz(60), 50);
        for i in 1..=6 {
            p3.process(format!("History {i}\r\n").as_bytes());
        }
        p3.process(
            concat!(
                "\r\n",
                "Ran 2 commands (cmd1) (ctrl+o to expand)\r\n",
                "\r\n",
                "Done.\r\n",
                "❯ ",
            )
            .as_bytes(),
        );
        let v3 =
            build_compact_vt_view(p3.screen_mut(), 0, 5, 60, 0, false, false, &[], false, 0, 0)
                .unwrap();
        let t3: Vec<String> = (0..v3.rows.len()).map(|i| row_text(&v3, i)).collect();
        assert_eq!(
            t3,
            vec![
                "History 5",
                "History 6",
                "Ran 2 commands (cmd1) (ctrl+o to expand)",
                "Done.",
                "❯",
            ]
        );
        assert_eq!(v3.cursor_vis_row, Some(4));
    }

    #[test]
    fn narrow_wrapped_process_row_truncates_with_ellipsis_and_respects_cjk_boundaries() {
        // 1. Single soft-wrapped process row -> no [+N], truncates cleanly with `…` without splitting CJK
        let mut p1 = vt100::Parser::new(nz(6), nz(16), 0);
        p1.process("● Running 测试中文命令名称很长\r\nReply\r\n".as_bytes());
        let v1 =
            build_compact_vt_view(p1.screen_mut(), 0, 6, 16, 0, false, false, &[], false, 0, 0)
                .unwrap();
        let t1 = row_text(&v1, 0);
        assert!(t1.ends_with('…'), "expected ellipsis in {t1:?}");
        assert!(!t1.contains("[+"), "single step has no badge: {t1:?}");
        assert!(t1.width() <= 16, "overflowed cols: {t1:?}");
        assert_eq!(row_text(&v1, 1), "Reply");

        // 2. Multi-step narrow wrapped process row -> `… [+1]` without splitting CJK
        let mut p2 = vt100::Parser::new(nz(6), nz(20), 0);
        p2.process("Thought for 1s\r\n● Running 中文工具名称测试长文本\r\nReply\r\n".as_bytes());
        let v2 =
            build_compact_vt_view(p2.screen_mut(), 0, 6, 20, 0, false, false, &[], false, 0, 0)
                .unwrap();
        let t2 = row_text(&v2, 0);
        assert!(t2.ends_with("… [+1]"), "expected `… [+1]`, got {t2:?}");
        assert!(t2.width() <= 20, "overflowed cols: {t2:?}");
    }

    #[test]
    fn in_place_ticker_pulls_scrollback_so_surrounding_rows_never_jump() {
        let mut parser = vt100::Parser::new(nz(8), nz(60), 100);
        for i in 1..=8 {
            parser.process(format!("History line {i}\r\n").as_bytes());
        }
        parser.process(concat!("Thought for 1s\r\n", "● Ran 1 command\r\n", "❯ ",).as_bytes());
        let v_before = build_compact_vt_view(
            parser.screen_mut(),
            0,
            8,
            60,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();

        // Append 3 more tool rows (overwriting / pushing earlier lines into scrollback)
        parser.process(b"\r\x1b[K"); // clear prompt line and emit new steps
        parser.process(
            concat!(
                "● Explored 2 files\r\n",
                "● Searching src/\r\n",
                "● Checked 1 task (task-9)\r\n",
                "❯ ",
            )
            .as_bytes(),
        );
        let v_after = build_compact_vt_view(
            parser.screen_mut(),
            0,
            8,
            60,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();

        let b_texts: Vec<String> = (0..v_before.rows.len())
            .map(|i| row_text(&v_before, i))
            .collect();
        let a_texts: Vec<String> = (0..v_after.rows.len())
            .map(|i| row_text(&v_after, i))
            .collect();
        assert_eq!(b_texts[..6], a_texts[..6], "history above ticker jumped!");
        assert_eq!(a_texts[6], "● Checked 1 task (task-9) [+4]");
        assert_eq!(b_texts[7], "❯");
        assert_eq!(a_texts[7], "❯");
        assert_eq!(v_before.cursor_vis_row, Some(7));
        assert_eq!(v_after.cursor_vis_row, Some(7));
    }

    #[test]
    fn fresh_session_without_scrollback_stays_top_aligned_without_jumping_input_down() {
        let mut parser = vt100::Parser::new(nz(10), nz(60), 0);
        parser.process("Prompt\r\nThought for 1s\r\n● Ran 1 command\r\n❯ ".as_bytes());
        let view = build_compact_vt_view(
            parser.screen_mut(),
            0,
            10,
            60,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        let texts: Vec<String> = (0..view.rows.len()).map(|i| row_text(&view, i)).collect();
        assert_eq!(texts[0], "Prompt");
        assert_eq!(texts[1], "● Ran 1 command [+1]");
        assert_eq!(texts[2], "❯");
        assert_eq!(view.cursor_vis_row, Some(2));
    }

    #[test]
    fn protects_cursor_fenced_code_boxes_diffs_and_alt_screen() {
        // 1. Fence opened in scrollback > 240 rows above live viewport protects lines inside
        let mut parser = vt100::Parser::new(nz(6), nz(60), 400);
        parser.process(b"```text\r\n");
        for i in 0..250 {
            parser.process(format!("code line {i}\r\n").as_bytes());
        }
        parser.process("Thought for 5s\r\n● Ran 1 command\r\n```\r\n".as_bytes());
        let view = build_compact_vt_view(
            parser.screen_mut(),
            0,
            6,
            60,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        assert!(view
            .rows
            .iter()
            .all(|r| !r.is_process && r.fold_badge.is_none()));

        // 2. Visible cursor row & box & numbered code are never folded
        let mut p2 = vt100::Parser::new(nz(8), nz(60), 0);
        p2.process(
            concat!(
                "╭───────────────────╮\r\n",
                "│ Allow tool call?  │\r\n",
                "╰───────────────────╯\r\n",
                "12 ● Ran 1 command\r\n",
                "● Ran 1 command",
            )
            .as_bytes(),
        );
        // Cursor is on row 4 (`● Ran 1 command` without newline)
        let v2 =
            build_compact_vt_view(p2.screen_mut(), 0, 8, 60, 0, false, false, &[], false, 0, 0)
                .unwrap();
        assert!(v2
            .rows
            .iter()
            .all(|r| !r.is_process && r.fold_badge.is_none()));

        // 3. Alternate screen returns None
        let mut p3 = vt100::Parser::new(nz(6), nz(40), 0);
        p3.process("\x1b[?1049hThought for 1s\r\n● Ran 1 command".as_bytes());
        assert!(build_compact_vt_view(
            p3.screen_mut(),
            0,
            6,
            40,
            0,
            false,
            false,
            &[],
            false,
            0,
            0
        )
        .is_none());
    }

    #[test]
    fn scrollback_navigation_and_top_of_history_fill_viewport_and_restore_scrollback() {
        let mut parser = vt100::Parser::new(nz(6), nz(60), 50);
        parser.process(
            "Top 1\r\nThought for 1s\r\n● Ran 1 command\r\n● Explored 2 files\r\n".as_bytes(),
        );
        for i in 1..=10 {
            parser.process(format!("Later line {i}\r\n").as_bytes());
        }
        let max_sb = parser.screen().scrollback_len();
        parser.screen_mut().set_scrollback(max_sb);
        let view = build_compact_vt_view(
            parser.screen_mut(),
            0,
            6,
            60,
            max_sb,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        assert_eq!(parser.screen().scrollback(), max_sb);
        assert_eq!(view.rows.len(), 6);
        assert_eq!(row_text(&view, 0), "Top 1");
        assert_eq!(row_text(&view, 1), "● Explored 2 files [+2]");
        assert_eq!(row_text(&view, 2), "Later line 1");
    }

    #[test]
    fn extract_selected_text_handles_collapsed_rows_wrapped_prose_and_wide_cjk() {
        let mut parser = vt100::Parser::new(nz(6), nz(20), 0);
        parser.process(
            concat!(
                "Thought for 1s\r\n",
                "● Ran 1 command\r\n",
                "中文测试第一行内容很长会换行\r\n",
                "End\r\n",
            )
            .as_bytes(),
        );
        let view = build_compact_vt_view(
            parser.screen_mut(),
            0,
            6,
            20,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();

        let sel_ticker = TerminalSelection {
            anchor: (0, 0),
            head: (0, 19),
            active: false,
            dragged: true,
        };
        assert_eq!(
            view.extract_selected_text(&sel_ticker),
            "● Ran 1 command [+1]"
        );

        let sel_wrapped = TerminalSelection {
            anchor: (1, 0),
            head: (2, 19),
            active: false,
            dragged: true,
        };
        assert_eq!(
            view.extract_selected_text(&sel_wrapped),
            "中文测试第一行内容很长会换行"
        );
    }

    #[test]
    fn reply_timestamp_overlays_attach_below_scrollback_pulled_and_live_responses() {
        let mut parser = vt100::Parser::new(nz(6), nz(50), 20);
        parser.process(
            concat!(
                "First reply line\r\n",
                "\r\n",
                "Thought for 1s\r\n",
                "● Ran 1 command\r\n",
                "● Explored 2 files\r\n",
                "Second reply line\r\n",
                "\r\n",
                "❯ ",
            )
            .as_bytes(),
        );
        let entries = vec![
            ReplyTimestampEntry {
                turn: 1,
                completed_at_secs: 1_700_000_000,
                anchor_lines: vec!["First reply line".to_string()],
                context_tokens: None,
                context_window: None,
            },
            ReplyTimestampEntry {
                turn: 2,
                completed_at_secs: 1_700_000_060,
                anchor_lines: vec!["Second reply line".to_string()],
                context_tokens: Some(12_000),
                context_window: None,
            },
        ];
        let view = build_compact_vt_view(
            parser.screen_mut(),
            0,
            6,
            50,
            0,
            false,
            false,
            &entries,
            false,
            1_700_000_120,
            0,
        )
        .unwrap();
        let texts: Vec<String> = (0..view.rows.len()).map(|i| row_text(&view, i)).collect();
        // Compact view pulled `First reply line` + blank row back into view!
        assert_eq!(texts[0], "First reply line");
        assert_eq!(texts[1], "");
        assert_eq!(texts[2], "● Explored 2 files [+2]");
        assert_eq!(texts[3], "Second reply line");
        assert_eq!(texts[4], "");
        assert_eq!(texts[5], "❯");

        let overlays = view.timestamp_overlays.as_ref().expect("overlays");
        assert!(
            overlays[1].is_some(),
            "expected turn 1 overlay on blank row 1"
        );
        assert!(
            overlays[4].is_some(),
            "expected turn 2 overlay on blank row 4"
        );

        // Selection copy on blank row with overlay must not leak overlay text
        let sel = TerminalSelection {
            anchor: (0, 0),
            head: (1, 20),
            active: false,
            dragged: true,
        };
        assert_eq!(view.extract_selected_text(&sel), "First reply line\n");
    }

    #[test]
    fn preserves_fenced_code_state_beyond_600_lines_and_tracks_closing_fence() {
        let mut parser = vt100::Parser::new(nz(8), nz(60), 900);
        parser.process(b"```text\r\n");
        for i in 0..620 {
            parser.process(format!("retained fence line {i}\r\n").as_bytes());
        }
        parser.process(
            concat!(
                "Thought for 5s\r\n",
                "● Ran 1 command\r\n",
                "```\r\n",
                "Thought for 1s\r\n",
                "● Explored 2 files\r\n",
            )
            .as_bytes(),
        );
        let view = build_compact_vt_view(
            parser.screen_mut(),
            0,
            8,
            60,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        let texts: Vec<String> = (0..view.rows.len()).map(|i| row_text(&view, i)).collect();
        // The two lines before ``` stayed inside the 620-line fence (unfolded);
        // the two lines after ``` are outside the fence and collapse cleanly into 1 row.
        assert!(texts.iter().any(|t| t == "Thought for 5s"));
        assert!(texts.iter().any(|t| t == "● Ran 1 command"));
        assert!(texts.iter().any(|t| t == "● Explored 2 files [+1]"));
    }

    #[test]
    fn protects_diff_rows_in_normal_and_monochrome_eink_and_gates_spinner_freeze() {
        for (eink_mode, eink_color) in [(false, false), (true, false), (true, true)] {
            let mut parser = vt100::Parser::new(nz(8), nz(60), 0);
            parser.process(
                concat!(
                    "\x1b[32m▎\x1b[0m ● Ran 1 command\r\n",
                    "\x1b[32m▎\x1b[0m ● Explored 2 files\r\n",
                    "⠋ Searching...\r\n",
                    "❯ ",
                )
                .as_bytes(),
            );
            let view = build_compact_vt_view(
                parser.screen_mut(),
                0,
                8,
                60,
                0,
                eink_mode,
                eink_color,
                &[],
                false,
                0,
                0,
            )
            .unwrap();
            let texts: Vec<String> = (0..view.rows.len()).map(|i| row_text(&view, i)).collect();
            assert_eq!(texts[0], "▎ ● Ran 1 command");
            assert_eq!(texts[1], "▎ ● Explored 2 files");
            assert!(!view.rows[0].is_process);
            assert!(!view.rows[1].is_process);
            if eink_mode && eink_color {
                assert!(view.rows[0].diff_highlight.is_some());
                assert!(view.rows[1].diff_highlight.is_some());
            } else {
                assert!(view.rows[0].diff_highlight.is_none());
                assert!(view.rows[1].diff_highlight.is_none());
            }
            assert_eq!(view.rows[2].cells[0].eink_freeze_spinner(), eink_mode);
        }
    }

    #[test]
    fn expands_harvested_history_past_initial_lookback_to_fill_viewport_and_badge() {
        let mut parser = vt100::Parser::new(nz(24), nz(80), 400);
        for i in 0..30 {
            parser.process(format!("Earlier conversation line {i}\r\n").as_bytes());
        }
        for i in 0..150 {
            parser.process(format!("● Ran {i} command\r\n").as_bytes());
        }
        parser.process(b"\xe2\x9d\xaf ");

        let view = build_compact_vt_view(
            parser.screen_mut(),
            0,
            24,
            80,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        assert_eq!(view.rows.len(), 24);
        let texts: Vec<String> = (0..view.rows.len()).map(|i| row_text(&view, i)).collect();
        assert_eq!(texts[0], "Earlier conversation line 8");
        assert_eq!(texts[21], "Earlier conversation line 29");
        assert_eq!(texts[22], "● Ran 149 command [+149]");
        assert_eq!(texts[23], "❯");
    }

    #[test]
    fn expands_truncated_top_chain_when_viewport_is_just_full() {
        let mut parser = vt100::Parser::new(nz(24), nz(80), 400);
        for i in 0..10 {
            parser.process(format!("Earlier msg {i}\r\n").as_bytes());
        }
        for i in 0..150 {
            parser.process(format!("● Ran {i} command\r\n").as_bytes());
        }
        for i in 0..22 {
            parser.process(format!("Live answer row {i}\r\n").as_bytes());
        }
        parser.process(b"\xe2\x9d\xaf ");

        let view = build_compact_vt_view(
            parser.screen_mut(),
            0,
            24,
            80,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        assert_eq!(view.rows.len(), 24);
        let texts: Vec<String> = (0..view.rows.len()).map(|i| row_text(&view, i)).collect();
        assert_eq!(texts[0], "● Ran 149 command [+149]");
        assert_eq!(texts[1], "Live answer row 0");
        assert_eq!(texts[22], "Live answer row 21");
        assert_eq!(texts[23], "❯");
    }

    #[test]
    fn protects_tilde_fences_nested_backticks_and_long_retained_tilde_blocks() {
        let mut parser = vt100::Parser::new(nz(12), nz(80), 600);
        parser.process(b"~~~markdown\r\n");
        parser.process(b"```text\r\n");
        parser.process("Thought for 5s\r\n● Ran 1 command\r\n".as_bytes());
        parser.process(b"```\r\n");
        parser.process("Thought for 2s\r\n● Checked 1 file\r\n".as_bytes());
        parser.process(b"~~~\r\n");
        parser.process("● Ran 1 command\r\n● Explored 2 files\r\n".as_bytes());
        parser.process(b"\xe2\x9d\xaf ");

        let view = build_compact_vt_view(
            parser.screen_mut(),
            0,
            12,
            80,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        let texts: Vec<String> = (0..view.rows.len()).map(|i| row_text(&view, i)).collect();
        assert!(texts.iter().any(|t| t == "Thought for 5s"));
        assert!(texts.iter().any(|t| t == "● Ran 1 command"));
        assert!(texts.iter().any(|t| t == "Thought for 2s"));
        assert!(texts.iter().any(|t| t == "● Checked 1 file"));
        assert!(texts.iter().any(|t| t == "● Explored 2 files [+1]"));

        let mut long_parser = vt100::Parser::new(nz(10), nz(80), 800);
        long_parser.process(b"~~~~text\r\n");
        for i in 0..380 {
            long_parser.process(format!("tilde block line {i}\r\n").as_bytes());
        }
        long_parser.process("Thought for 9s\r\n● Ran 3 commands\r\n~~~\r\nThought for 4s\r\n~~~~\r\n● Ran 1 command\r\n● Explored 2 files\r\n❯ ".as_bytes());

        let long_view = build_compact_vt_view(
            long_parser.screen_mut(),
            0,
            10,
            80,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        let long_texts: Vec<String> = (0..long_view.rows.len())
            .map(|i| row_text(&long_view, i))
            .collect();
        assert!(long_texts.iter().any(|t| t == "Thought for 9s"));
        assert!(long_texts.iter().any(|t| t == "● Ran 3 commands"));
        assert!(long_texts.iter().any(|t| t == "Thought for 4s"));
        assert!(long_texts.iter().any(|t| t == "● Explored 2 files [+1]"));
    }

    #[test]
    fn protects_unchanged_unified_diff_context_in_all_modes_and_resumes_after_hunk() {
        for (eink_mode, eink_color) in [(false, false), (true, false), (true, true)] {
            let mut parser = vt100::Parser::new(nz(12), nz(80), 0);
            parser.process(
                concat!(
                    "@@ -1,3 +1,3 @@\r\n",
                    " Thought for 5s\r\n",
                    " ● Ran 1 command\r\n",
                    "-old line\r\n",
                    "+new line\r\n",
                    "\r\n",
                    "  Thought for 1s\r\n",
                    "  ● Explored 2 files\r\n",
                    "❯ ",
                )
                .as_bytes(),
            );
            let view = build_compact_vt_view(
                parser.screen_mut(),
                0,
                12,
                80,
                0,
                eink_mode,
                eink_color,
                &[],
                false,
                0,
                0,
            )
            .unwrap();
            let texts: Vec<String> = (0..view.rows.len()).map(|i| row_text(&view, i)).collect();
            assert_eq!(texts[0], "@@ -1,3 +1,3 @@");
            assert_eq!(texts[1], " Thought for 5s");
            assert_eq!(texts[2], " ● Ran 1 command");
            assert_eq!(texts[3], "-old line");
            assert_eq!(texts[4], "+new line");
            assert_eq!(texts[5], "  ● Explored 2 files [+1]");
            assert_eq!(texts[6], "❯");
            assert!(view.rows[1].diff_highlight.is_none());
            assert!(view.rows[2].diff_highlight.is_none());
            if eink_mode && eink_color {
                assert!(view.rows[0].diff_highlight.is_some());
                assert!(view.rows[3].diff_highlight.is_some());
                assert!(view.rows[4].diff_highlight.is_some());
            } else {
                assert!(view.rows[0].diff_highlight.is_none());
                assert!(view.rows[3].diff_highlight.is_none());
                assert!(view.rows[4].diff_highlight.is_none());
            }
        }
    }

    #[test]
    fn protects_long_unfenced_unified_diff_context_seeded_from_retained_history() {
        for (eink_mode, eink_color) in [(false, false), (true, false), (true, true)] {
            let mut parser = vt100::Parser::new(nz(24), nz(80), 400);
            parser.process(b"@@ -1,200 +1,200 @@\r\n");
            for i in 0..198 {
                parser.process(format!(" unchanged ctx {i}\r\n").as_bytes());
            }
            parser.process(" Thought for 5s\r\n ● Ran 1 command\r\n".as_bytes());
            parser.process("  Thought for 1s\r\n  ● Explored 2 files\r\n".as_bytes());
            parser.process(b"\xe2\x9d\xaf ");

            let view = build_compact_vt_view(
                parser.screen_mut(),
                0,
                24,
                80,
                0,
                eink_mode,
                eink_color,
                &[],
                false,
                0,
                0,
            )
            .unwrap();
            let texts: Vec<String> = (0..view.rows.len()).map(|i| row_text(&view, i)).collect();
            let thought_idx = texts
                .iter()
                .position(|t| t == " Thought for 5s")
                .expect("hunk context Thought line must remain unfolded");
            assert_eq!(texts[thought_idx + 1], " ● Ran 1 command");
            assert!(!view.rows[thought_idx].is_process);
            assert!(!view.rows[thought_idx + 1].is_process);
            assert!(view.rows[thought_idx].diff_highlight.is_none());
            assert!(view.rows[thought_idx + 1].diff_highlight.is_none());
            assert_eq!(texts[thought_idx + 2], "  ● Explored 2 files [+1]");
            assert!(view.rows[thought_idx + 2].is_process);
            assert_eq!(texts[thought_idx + 3], "❯");
        }

        // A closed fenced ```diff block above initial lookback must not leak hunk state afterward.
        let mut fenced_parser = vt100::Parser::new(nz(24), nz(80), 400);
        fenced_parser.process(b"```diff\r\n@@ -1,300 +1,300 @@\r\n");
        for i in 0..120 {
            fenced_parser.process(format!(" fenced ctx {i}\r\n").as_bytes());
        }
        fenced_parser.process(b"```\r\n");
        for i in 0..40 {
            fenced_parser.process(format!("Prose line {i}\r\n").as_bytes());
        }
        fenced_parser.process(" Thought for 5s\r\n ● Ran 1 command\r\n❯ ".as_bytes());

        let fenced_view = build_compact_vt_view(
            fenced_parser.screen_mut(),
            0,
            24,
            80,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        let fenced_texts: Vec<String> = (0..fenced_view.rows.len())
            .map(|i| row_text(&fenced_view, i))
            .collect();
        assert!(!fenced_texts.iter().any(|t| t == " Thought for 5s"));
        assert!(fenced_texts.iter().any(|t| t == " ● Ran 1 command [+1]"));
    }

    #[test]
    fn prefix_cache_reuses_checkpoints_across_same_vt_seq_and_invalidates_on_change() {
        let mut parser = vt100::Parser::new(nz(20), nz(80), 500);
        parser.process(b"```rust\r\n");
        for i in 0..90 {
            parser.process(format!("let x_{i} = {i};\r\n").as_bytes());
        }
        parser.process(b"```\r\n@@ -1,90 +1,90 @@\r\n");
        for i in 0..88 {
            parser.process(format!(" diff ctx {i}\r\n").as_bytes());
        }
        parser.process(" Thought for 5s\r\n ● Ran 1 command\r\n".as_bytes());
        for i in 0..20 {
            parser.process(format!("● Step {i}\r\n").as_bytes());
        }
        parser.process(b"\xe2\x9d\xaf ");

        let mut cache = CompactPrefixCache::default();
        let collect = |v: &CompactVtView| -> Vec<String> {
            (0..v.rows.len())
                .map(|idx| extract_row_text_raw(&v.rows[idx], 80).0)
                .collect()
        };

        let cached_0 = build_compact_vt_view_with_cache(
            parser.screen_mut(),
            0,
            20,
            80,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
            Some((7, &mut cache)),
        )
        .unwrap();
        let cached_0_repeat = build_compact_vt_view_with_cache(
            parser.screen_mut(),
            0,
            20,
            80,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
            Some((7, &mut cache)),
        )
        .unwrap();
        let uncached_0 = build_compact_vt_view(
            parser.screen_mut(),
            0,
            20,
            80,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        assert_eq!(collect(&cached_0), collect(&uncached_0));
        assert_eq!(collect(&cached_0_repeat), collect(&uncached_0));

        parser.screen_mut().set_scrollback(80);
        let cached_sb = build_compact_vt_view_with_cache(
            parser.screen_mut(),
            0,
            20,
            80,
            80,
            false,
            false,
            &[],
            false,
            0,
            0,
            Some((7, &mut cache)),
        )
        .unwrap();
        let uncached_sb = build_compact_vt_view(
            parser.screen_mut(),
            0,
            20,
            80,
            80,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        assert_eq!(collect(&cached_sb), collect(&uncached_sb));
        parser.screen_mut().set_scrollback(0);

        parser.process(b"\r\nAnswer line after mutation\r\n");
        for i in 0..8 {
            parser.process(format!("● Tail step {i}\r\n").as_bytes());
        }
        parser.process(b"\xe2\x9d\xaf ");
        let cached_v8 = build_compact_vt_view_with_cache(
            parser.screen_mut(),
            0,
            20,
            80,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
            Some((8, &mut cache)),
        )
        .unwrap();
        let uncached_v8 = build_compact_vt_view(
            parser.screen_mut(),
            0,
            20,
            80,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        assert_eq!(collect(&cached_v8), collect(&uncached_v8));
    }

    #[test]
    fn collapses_italic_muted_thinking_prose_and_compact_check_tools_across_double_blanks() {
        let mut parser = vt100::Parser::new(nz(16), nz(80), 0);
        parser.process(
            concat!(
                "User question\r\n",
                "\x1b[2;3mFirst thinking paragraph inspecting renderer.\x1b[0m\r\n",
                "\x1b[2;3mSecond line of thinking without indent.\x1b[0m\r\n",
                "\r\n",
                "\r\n",
                "\x1b[2;3mNext thinking paragraph after double blank.\x1b[0m\r\n",
                "\r\n",
                "✓ Read ~/codes/ShellDeck/AGENTS.md\r\n",
                "✗ Ran $ cargo test\r\n",
                "\r\n",
                "\x1b[3mNormal italic emphasis in reply.\x1b[0m\r\n",
                "\x1b[2;3m// dim italic code comment stays visible\x1b[0m\r\n",
            )
            .as_bytes(),
        );
        let view = build_compact_vt_view(
            parser.screen_mut(),
            0,
            16,
            80,
            0,
            false,
            false,
            &[],
            false,
            0,
            0,
        )
        .unwrap();
        let texts: Vec<String> = (0..view.rows.len()).map(|i| row_text(&view, i)).collect();
        assert_eq!(texts[0], "User question");
        // All 3 italic+muted thinking rows + 2 check/cross tool rows collapse into 1 row [+4]
        assert_eq!(texts[1], "✗ Ran $ cargo test [+4]");
        // Non-muted italic emphasis and dim-italic code comments must NOT collapse
        assert_eq!(texts[2], "Normal italic emphasis in reply.");
        assert_eq!(texts[3], "// dim italic code comment stays visible");
    }
}
