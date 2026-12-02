//! Lightweight `terminal.read`-first reader extraction, reflow, and wrapping.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub const AGENT_MAX_SCAN_ROWS: usize = 600;
pub const AGENT_MAX_TURNS: usize = 3;
pub const FULL_MAX_SCAN_ROWS: usize = 420;
pub const SHELL_MAX_SCAN_ROWS: usize = 260;
pub const SHELL_MAX_CLEAN_LINES: usize = 200;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum ReaderRunStyle {
    Body = 0,
    Bold = 1,
    Muted = 2,
    Code = 3,
    Timestamp = 4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReaderDividerKind {
    /// Major boundary between conversation turns or shell command blocks (`═`).
    Major,
    /// In-content Markdown section horizontal rule (`─`).
    Section,
    /// Omitted intermediate AI process rows collapsed in Clean mode (`┄`).
    Collapsed,
}

impl ReaderDividerKind {
    fn rank(self) -> u8 {
        match self {
            Self::Collapsed => 0,
            Self::Section => 1,
            Self::Major => 2,
        }
    }

    fn merge(self, other: Self) -> Self {
        if self.rank() >= other.rank() {
            self
        } else {
            other
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReaderLineKind {
    Text(Vec<(String, ReaderRunStyle)>),
    Blank,
    Divider(ReaderDividerKind),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReaderDoc {
    pub title: String,
    pub is_agent: bool,
    pub clean_mode: bool,
    pub source_note: Option<String>,
    pub lines: Vec<ReaderLineKind>,
    pub anchor_line: usize,
    pub hidden_process_lines: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WrappedReaderView {
    pub rows: Vec<ReaderLineKind>,
    pub anchor_visual_row: usize,
}

struct ScrollbackGuard<'a> {
    screen: &'a mut vt100::Screen,
    orig_sb: usize,
}

impl Drop for ScrollbackGuard<'_> {
    fn drop(&mut self) {
        self.screen.set_scrollback(self.orig_sb);
    }
}

/// Offline fallback: extract soft-wrap-joined plain text from a `vt100::Screen`
/// and always restore the caller's original scrollback offset.
pub fn extract_plain_text_from_screen(screen: &mut vt100::Screen, max_rows: usize) -> String {
    let orig_sb = screen.scrollback();
    let guard = ScrollbackGuard { screen, orig_sb };
    let (rows_nz, cols_nz) = guard.screen.size();
    let (rows, cols) = (usize::from(rows_nz.get()), cols_nz.get());
    let total_sb = guard.screen.scrollback_len();
    let hist_rows = total_sb.min(max_rows.saturating_sub(rows));

    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut push_row = |scr: &vt100::Screen, r: u16| {
        let (mut prev_wide, mut prev_col) = (false, 0u16);
        for c in 0..cols {
            if prev_wide {
                prev_wide = false;
                continue;
            }
            let Some(cell) = scr.cell(r, c) else { continue };
            prev_wide = cell.is_wide();
            if cell.has_contents() {
                if c > prev_col {
                    cur.extend(std::iter::repeat_n(' ', usize::from(c - prev_col)));
                }
                prev_col = c + if cell.is_wide() { 2 } else { 1 };
                cur.push_str(cell.contents());
            }
        }
        if !scr.row_wrapped(r) {
            lines.push(cur.trim_end().to_string());
            cur.clear();
        }
    };

    let mut cur_abs = total_sb.saturating_sub(hist_rows);
    while cur_abs < total_sb {
        guard.screen.set_scrollback(total_sb - cur_abs);
        let take = (total_sb - cur_abs).min(rows);
        for r in 0..take {
            push_row(guard.screen, r as u16);
        }
        cur_abs += take;
    }
    guard.screen.set_scrollback(0);
    for r in rows.saturating_sub(max_rows)..rows {
        push_row(guard.screen, r as u16);
    }
    if !cur.is_empty() {
        lines.push(cur.trim_end().to_string());
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

#[derive(Clone)]
enum RawKind {
    Text(String),
    Blank,
    Divider(ReaderDividerKind),
}

#[derive(Clone)]
struct RawLine {
    kind: RawKind,
    is_fence: bool,
    is_code_body: bool,
    is_process: bool,
    is_turn_start: bool,
    is_shell_prompt: bool,
    is_timestamp: bool,
    is_wide_box_rule: bool,
}

impl RawLine {
    fn blank() -> Self {
        Self::meta(RawKind::Blank)
    }

    fn divider(kind: ReaderDividerKind) -> Self {
        Self::meta(RawKind::Divider(kind))
    }

    fn timestamp(label: String) -> Self {
        Self {
            is_timestamp: true,
            ..Self::meta(RawKind::Text(label))
        }
    }

    fn meta(kind: RawKind) -> Self {
        Self {
            kind,
            is_fence: false,
            is_code_body: false,
            is_process: false,
            is_turn_start: false,
            is_shell_prompt: false,
            is_timestamp: false,
            is_wide_box_rule: false,
        }
    }

    fn text(&self) -> &str {
        match &self.kind {
            RawKind::Text(s) => s,
            RawKind::Blank | RawKind::Divider(_) => "",
        }
    }
}

fn is_box_or_rule_char(c: char) -> bool {
    c.is_whitespace() || ('\u{2500}'..='\u{257F}').contains(&c)
}

pub(crate) fn is_wide_box_rule_line(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && trimmed.chars().all(is_box_or_rule_char)
        && trimmed
            .chars()
            .filter(|&c| ('\u{2500}'..='\u{257F}').contains(&c))
            .count()
            >= 16
}

pub(crate) fn is_box_or_rule_line(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && (trimmed.chars().all(is_box_or_rule_char)
            || (trimmed.len() >= 3 && trimmed.bytes().all(|b| b == b'-' || b == b'=')))
}

fn is_horizontal_rule(s: &str) -> bool {
    let mut rules = 0usize;
    for c in s.chars() {
        if matches!(c, '─' | '━' | '═') {
            rules += 1;
        } else if !c.is_whitespace() {
            return false;
        }
    }
    rules >= 3
}

fn clean_box_and_rule_line(raw: &str, in_code_fence: bool) -> Option<RawKind> {
    let mut s = raw.trim_end();
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Some(RawKind::Blank);
    }
    if !in_code_fence && trimmed.chars().all(is_box_or_rule_char) {
        return Some(if is_horizontal_rule(trimmed) {
            RawKind::Divider(ReaderDividerKind::Section)
        } else {
            RawKind::Blank
        });
    }
    let has_vert_edges = trimmed.starts_with(['│', '┃', '║'])
        && trimmed.ends_with(['│', '┃', '║'])
        && trimmed.chars().count() >= 2;
    if (!in_code_fence && trimmed.starts_with(['│', '┃', '║'])) || has_vert_edges {
        let inner = trimmed.trim_start();
        let after_left = inner.get(inner.chars().next()?.len_utf8()..).unwrap_or("");
        let mut unwrapped = after_left
            .strip_prefix(' ')
            .unwrap_or(after_left)
            .trim_end();
        if let Some(last) = unwrapped.chars().next_back() {
            if matches!(last, '│' | '┃' | '║') {
                unwrapped = unwrapped[..unwrapped.len() - last.len_utf8()].trim_end();
            }
        }
        s = unwrapped;
    } else if !in_code_fence
        && ((trimmed.starts_with(['╭', '┌', '┏', '╔']) && trimmed.ends_with(['╮', '┐', '┓', '╗']))
            || (trimmed.starts_with(['╰', '└', '┗', '╚'])
                && trimmed.ends_with(['╯', '┘', '┛', '╝'])))
    {
        s = trimmed.trim_matches(is_box_or_rule_char).trim();
    }
    let rem = s.trim();
    if rem.is_empty() {
        return Some(RawKind::Blank);
    }
    if !in_code_fence && rem.chars().all(is_box_or_rule_char) {
        return is_horizontal_rule(rem).then_some(RawKind::Divider(ReaderDividerKind::Section));
    }
    if !in_code_fence && rem.len() >= 3 && rem.bytes().all(|b| b == b'-') {
        return Some(RawKind::Divider(ReaderDividerKind::Section));
    }
    Some(RawKind::Text(s.to_string()))
}

fn looks_like_numbered_code_line(trimmed: &str) -> bool {
    let digits = trimmed
        .bytes()
        .take(6)
        .take_while(|b| b.is_ascii_digit())
        .count();
    digits > 0
        && digits < trimmed.len()
        && matches!(
            trimmed[digits..].chars().next(),
            Some(' ' | ':' | '│' | '|')
        )
}

fn is_collapsed_action_summary_row(trimmed: &str) -> bool {
    const NOUNS: &[&str] = &[
        "action", "actions", "step", "steps", "tool", "tools", "read", "reads", "edit", "edits",
        "command", "commands", "call", "calls", "file", "files", "search", "searches", "message",
        "messages", "item", "items",
    ];
    let Some(rest) = trimmed
        .strip_prefix("… ")
        .or_else(|| trimmed.strip_prefix("... "))
    else {
        return false;
    };
    let rest = rest.trim_start();
    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    let Some(after) = (digits > 0)
        .then(|| rest[digits..].strip_prefix(" more "))
        .flatten()
    else {
        return false;
    };
    let noun = after
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .next()
        .unwrap_or("");
    NOUNS.iter().any(|&n| noun.eq_ignore_ascii_case(n))
}

fn starts_with_tool_call_syntax(rest: &str) -> bool {
    let Some(paren) = rest.find('(') else {
        return false;
    };
    (2..=28).contains(&paren)
        && paren + 1 < rest.len()
        && rest[..paren].chars().enumerate().all(|(i, c)| {
            c.is_ascii_alphabetic()
                || (i > 0 && (c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
        })
}

pub(crate) fn is_agent_user_prompt(text: &str) -> bool {
    let indent = text.bytes().take_while(|&b| b == b' ').count();
    if indent > 2 {
        return false;
    }
    let rest = &text[indent..];
    rest.starts_with("❯ ")
        || rest.starts_with("› ")
        || rest.starts_with("> ")
        || ["You:", "User:"].iter().any(|lbl| {
            rest.strip_prefix(lbl)
                .is_some_and(|a| a.is_empty() || a.starts_with(char::is_whitespace))
        })
}

pub(crate) fn is_counted_process_verb(rest: &str) -> bool {
    ["Checked ", "Read "].iter().any(|v| {
        rest.strip_prefix(v)
            .is_some_and(|tail| tail.starts_with(|c: char| c.is_ascii_digit()))
    })
}

pub(crate) fn starts_with_thought_duration(s: &str) -> bool {
    s.strip_prefix("Thought for ").is_some_and(|tail| {
        tail.starts_with(|c: char| c.is_ascii_digit())
            || tail
                .strip_prefix('<')
                .is_some_and(|t| t.starts_with(|c: char| c.is_ascii_digit()))
    })
}

fn is_plain_text_process_row(line: &str, prev_is_process: bool) -> bool {
    const PROCESS_VERBS: &[&str] = &[
        "Ran ",
        "Used ",
        "Explored ",
        "Exploring ",
        "Checking ",
        "Waiting ",
        "Scheduled ",
        "Scheduling ",
        "Scheduling...",
        "Scheduling…",
        "Updated ",
        "Reading ",
        "Searching ",
        "Searched ",
        "Running ",
        "Editing ",
        "Edited ",
        "Writing ",
        "Wrote ",
        "Calling ",
        "Invoking ",
        "Launching ",
        "Subagent ",
    ];
    const CODEX_VERBS: &[&str] = &["Ran ", "Explored ", "Searched ", "Edited ", "Updated "];
    let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
    let trimmed = line.trim();
    let content = trimmed
        .strip_prefix(['┃', '▎', '▍', '▌', '▋', '▊', '▉', '▏'])
        .and_then(|s| s.strip_prefix(' '))
        .map_or(trimmed, str::trim_start);
    if content.is_empty() || looks_like_numbered_code_line(content) {
        return false;
    }
    if is_collapsed_action_summary_row(content)
        || content.starts_with("└ Tip:")
        || content.starts_with('⎿')
        || content.starts_with('↳')
        || (leading_spaces <= 4 && starts_with_thought_duration(content))
    {
        return true;
    }
    if !content.contains("\"(ctrl+")
        && !content.contains("\"(esc ")
        && [
            "(ctrl+o to expand)",
            "(ctrl+r to expand)",
            "(ctrl+o to show",
            "(esc to interrupt)",
            "(esc to cancel)",
        ]
        .iter()
        .any(|h| content.contains(h))
    {
        return true;
    }
    if let Some(ch) = content.chars().next() {
        let is_spin = ('\u{2801}'..='\u{28FF}').contains(&ch)
            || ('\u{25DC}'..='\u{25E1}').contains(&ch)
            || matches!(
                ch,
                '◐' | '◓' | '◑' | '◒' | '◴' | '◷' | '◶' | '◵' | '✻' | '∴'
            );
        let after = &content[ch.len_utf8()..];
        if is_spin
            && after.starts_with(char::is_whitespace)
            && after.trim().chars().any(char::is_alphabetic)
        {
            return true;
        }
    }
    if let Some(after) = content.strip_prefix("• ") {
        if CODEX_VERBS
            .iter()
            .any(|v| after.trim_start().starts_with(v))
        {
            return true;
        }
    }
    if let Some((marker, after)) = ["○ ", "▸ ", "● ", "◈ "]
        .iter()
        .find_map(|&m| content.strip_prefix(m).map(|r| (m, r.trim_start())))
    {
        if after == "Thought"
            || after.starts_with("Thought for ")
            || after.starts_with("Thought (")
            || after.starts_with("Thinking")
            || after.starts_with("Reasoning")
            || (marker != "▸ "
                && (PROCESS_VERBS.iter().any(|v| after.starts_with(v))
                    || is_counted_process_verb(after)
                    || starts_with_tool_call_syntax(after)))
        {
            return true;
        }
    }
    prev_is_process
        && !is_agent_user_prompt(line)
        && !is_markdown_heading(line)
        && (content.starts_with("└ ") || leading_spaces >= 2)
}

fn is_markdown_heading(text: &str) -> bool {
    let indent = text.bytes().take_while(|&b| b == b' ').count();
    let rest = &text[indent..];
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    indent <= 2 && (1..=6).contains(&hashes) && rest.as_bytes().get(hashes) == Some(&b' ')
}

pub(crate) fn is_elapsed_summary_row(trimmed: &str) -> bool {
    if trimmed.is_empty() || trimmed.chars().count() > 64 {
        return false;
    }
    let stripped = trimmed
        .trim_start_matches(['✻', '✽', '✶', '✳', '✢', '·', '•', '●', '▸', '○', '◈'])
        .trim();
    let Some((verb, dur)) = stripped
        .split_once(" for ")
        .or_else(|| stripped.split_once(" in "))
    else {
        return false;
    };
    let verb_words: Vec<&str> = verb.split_whitespace().collect();
    if verb_words.is_empty()
        || verb_words.len() > 3
        || !verb_words
            .iter()
            .all(|w| !w.is_empty() && w.chars().all(|c| c.is_ascii_alphabetic()))
    {
        return false;
    }
    let dur_words: Vec<&str> = dur.trim_end_matches('.').split_whitespace().collect();
    !dur_words.is_empty()
        && dur_words.len() <= 3
        && dur_words.iter().all(|w| {
            let digits = w.bytes().take_while(|b| b.is_ascii_digit()).count();
            digits > 0
                && matches!(
                    &w[digits..],
                    "ms" | "s" | "m" | "h" | "sec" | "secs" | "min" | "mins"
                )
        })
}

pub(crate) fn is_empty_input_prompt_text(trimmed: &str) -> bool {
    if matches!(trimmed, "❯" | "›" | ">") {
        return true;
    }
    let Some(rest) = ["❯ ", "› ", "> "]
        .iter()
        .find_map(|p| trimmed.strip_prefix(p))
        .map(str::trim)
    else {
        return false;
    };
    if rest.chars().count() > 80 {
        return false;
    }
    let lower = rest.to_ascii_lowercase();
    matches!(
        lower.trim_end_matches(['.', '…']),
        "type a message" | "send a message" | "ask anything" | "enter a message"
    )
}

fn is_bracketed_hms_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 10
        && b[0] == b'['
        && b[1].is_ascii_digit()
        && b[2].is_ascii_digit()
        && b[3] == b':'
        && b[4].is_ascii_digit()
        && b[5].is_ascii_digit()
        && b[6] == b':'
        && b[7].is_ascii_digit()
        && b[8].is_ascii_digit()
        && b[9] == b']'
}

pub(crate) fn is_trailing_chrome_text(trimmed: &str) -> bool {
    if matches!(trimmed, "❯" | "›" | ">") {
        return true;
    }
    let mut collapsed = String::with_capacity(trimmed.len().min(144));
    let mut prev_ws = false;
    for ch in trimmed.chars() {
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
    let collapsed_chars = collapsed.chars().count();
    if collapsed_chars > 140 {
        return false;
    }
    let lower = collapsed.to_ascii_lowercase();
    let banner_body = collapsed
        .strip_prefix("● ")
        .or_else(|| collapsed.strip_prefix("○ "))
        .or_else(|| collapsed.strip_prefix("• "))
        .unwrap_or(&collapsed)
        .trim_start();
    let banner_lower = banner_body.to_ascii_lowercase();
    if (banner_lower.starts_with("swarm(")
        && (lower.contains("alt+s board")
            || lower.contains("alt+x dismiss")
            || (collapsed.contains(" · ") && (lower.contains("alt+s") || lower.contains("alt+x")))))
        || (is_bracketed_hms_prefix(banner_body)
            && (lower.contains("timer running") || lower.contains("cron")))
    {
        return true;
    }
    if collapsed_chars > 120 {
        return false;
    }
    if [
        "type a message",
        "send a message",
        "ask anything",
        "enter a message",
        "? for shortcuts",
        "shift+tab",
        "ctrl+c to exit",
        "ctrl+d to exit",
        "/help for commands",
    ]
    .iter()
    .any(|p| lower.contains(p))
        || lower.starts_with("auto ·")
        || (collapsed.contains(" · ")
            && [
                "auto",
                "esc to",
                "shortcuts",
                "context",
                "tokens",
                "shift+tab",
                "ctrl+",
                "% left",
            ]
            .iter()
            .any(|k| lower.contains(k)))
        || (!trimmed.starts_with(['-', '*', '>', '•', '●', '○', '▸', '◈', '⎿', '↳', '└'])
            && collapsed_chars <= 80
            && ["accept edits", "bypass permissions", "plan mode"]
                .iter()
                .any(|k| lower.contains(k)))
    {
        return true;
    }
    let is_proc_bullet = ["○ ", "▸ ", "● ", "◈ ", "• ", "⎿", "↳", "└ "]
        .iter()
        .any(|m| trimmed.starts_with(m));
    !is_proc_bullet
        && [
            "esc to cancel",
            "(esc to cancel)",
            "esc to interrupt",
            "(esc to interrupt)",
            "(ctrl+o to expand)",
            "(ctrl+r to expand)",
            "(ctrl+o to show",
        ]
        .iter()
        .any(|h| lower.contains(h))
}

/// Finds the start index of a trailing empty framed input prompt (plus any status/Swarm/timer
/// banners rendered below it) so callers can truncate trailing TUI chrome without stripping real
/// Markdown blockquotes.
pub(crate) fn find_trailing_input_box_start<'a, T: 'a>(
    lines: &'a [T],
    is_blank: impl Fn(&T) -> bool,
    is_code: impl Fn(&T) -> bool,
    is_wide_rule: impl Fn(&T) -> bool,
    unboxed_text: impl Fn(&'a T) -> &'a str,
) -> Option<usize> {
    let mut end = lines.len();
    while end > 0 && is_blank(&lines[end - 1]) {
        end -= 1;
    }
    if end == 0 {
        return None;
    }

    let min_idx = end.saturating_sub(10);
    for i in (min_idx..end).rev() {
        let line = &lines[i];
        if is_code(line) || is_blank(line) || is_wide_rule(line) {
            continue;
        }
        if !is_empty_input_prompt_text(unboxed_text(line).trim()) {
            continue;
        }
        let has_wide_rule_before = lines[..i]
            .iter()
            .rev()
            .find(|l| !is_blank(l))
            .is_some_and(&is_wide_rule);
        let has_wide_rule_after = lines[i + 1..end]
            .iter()
            .find(|l| !is_blank(l))
            .is_some_and(&is_wide_rule);
        if !has_wide_rule_before || !has_wide_rule_after {
            continue;
        }
        let below = &lines[i + 1..end];
        if below.iter().any(&is_code) {
            continue;
        }
        let non_blank_below = below.iter().filter(|l| !is_blank(l)).count();
        if non_blank_below > 6 {
            continue;
        }
        let non_rule_below: Vec<&str> = below
            .iter()
            .filter(|l| !is_blank(l) && !is_wide_rule(l))
            .map(|l| unboxed_text(l).trim())
            .filter(|t| !t.is_empty())
            .collect();
        if !non_rule_below.is_empty() {
            if !non_rule_below
                .last()
                .is_some_and(|t| is_trailing_chrome_text(t))
            {
                continue;
            }
            let mut unrecognized = 0usize;
            let mut valid = true;
            for t in non_rule_below {
                if !is_trailing_chrome_text(t) {
                    unrecognized += 1;
                    if unrecognized > 2
                        || t.chars().count() > 120
                        || is_agent_user_prompt(t)
                        || t.starts_with('>')
                    {
                        valid = false;
                        break;
                    }
                }
            }
            if !valid {
                continue;
            }
        }
        return Some(i);
    }
    None
}

fn is_trailing_chrome(line: &RawLine) -> bool {
    if line.is_code_body || line.is_fence {
        return false;
    }
    is_trailing_chrome_text(line.text().trim())
}

fn is_cjk_join_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{1100}'..='\u{11FF}'
            | '\u{3000}'..='\u{30FF}'
            | '\u{31F0}'..='\u{31FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FF00}'..='\u{FFEF}'
            | '\u{20000}'..='\u{2A6DF}'
    )
}

fn is_bullet_or_list(trimmed: &str) -> bool {
    if ["- ", "* ", "+ ", "• ", "◦ ", "▪ "]
        .iter()
        .any(|p| trimmed.starts_with(p))
    {
        return true;
    }
    let digits = trimmed
        .bytes()
        .take(4)
        .take_while(|b| b.is_ascii_digit())
        .count();
    digits > 0
        && matches!(trimmed.as_bytes().get(digits), Some(b'.' | b')'))
        && trimmed.as_bytes().get(digits + 1) == Some(&b' ')
}

fn is_reflowable_prose(line: &RawLine) -> bool {
    let RawKind::Text(s) = &line.kind else {
        return false;
    };
    if line.is_code_body
        || line.is_fence
        || line.is_process
        || line.is_turn_start
        || line.is_timestamp
    {
        return false;
    }
    let trimmed = s.trim_start();
    !trimmed.is_empty()
        && !is_markdown_heading(s)
        && !is_bullet_or_list(trimmed)
        && !is_agent_user_prompt(s)
        && trimmed != ">"
        && !trimmed.starts_with("> ")
        && !(trimmed.starts_with('|') && (trimmed.ends_with('|') || trimmed.contains(" | ")))
}

fn join_prose(dst: &mut String, next: &str) {
    let prev = dst.trim_end();
    let prev_len = prev.len();
    let join_tight = prev
        .chars()
        .next_back()
        .zip(next.trim_start().chars().next())
        .is_some_and(|(a, b)| is_cjk_join_char(a) && is_cjk_join_char(b));
    dst.truncate(prev_len);
    if !join_tight {
        dst.push(' ');
    }
    dst.push_str(next.trim_start());
}

fn cap_lines_preserving_fences(
    lines: Vec<ReaderLineKind>,
    max_lines: usize,
    anchors: [Option<usize>; 3],
) -> (Vec<ReaderLineKind>, [Option<usize>; 3]) {
    if lines.len() <= max_lines {
        return (lines, anchors);
    }
    let mut start_idx = lines.len() - max_lines;
    let mut inside = lines[..start_idx]
        .iter()
        .filter(|l| is_fence_line(l))
        .count()
        % 2
        == 1;
    while start_idx < lines.len() && lines.len() - start_idx + usize::from(inside) > max_lines {
        if is_fence_line(&lines[start_idx]) {
            inside = !inside;
        }
        start_idx += 1;
    }
    let mut kept = Vec::with_capacity(lines.len() - start_idx + usize::from(inside));
    if inside {
        kept.push(ReaderLineKind::Text(vec![(
            "```".to_string(),
            ReaderRunStyle::Body,
        )]));
    }
    kept.extend(lines.into_iter().skip(start_idx));
    let mut lead = 0usize;
    while kept
        .get(lead)
        .is_some_and(|l| matches!(l, ReaderLineKind::Blank | ReaderLineKind::Divider(_)))
    {
        lead += 1;
    }
    if lead > 0 {
        kept.drain(..lead);
    }
    let shift = |opt: Option<usize>| {
        opt.filter(|&i| i >= start_idx)
            .map(|i| (i - start_idx + usize::from(inside)).saturating_sub(lead))
    };
    (
        kept,
        [shift(anchors[0]), shift(anchors[1]), shift(anchors[2])],
    )
}

fn normalize_and_style(
    lines: Vec<RawLine>,
    bold_headings: bool,
    reflow: bool,
) -> (
    Vec<ReaderLineKind>,
    Option<usize>,
    Option<usize>,
    Option<usize>,
) {
    let mut staged: Vec<RawLine> = Vec::with_capacity(lines.len() + 8);
    let (mut in_fence, mut need_blank) = (false, false);

    for item in lines {
        match item.kind {
            RawKind::Blank => {
                if !staged.is_empty()
                    && !matches!(staged.last().map(|l| &l.kind), Some(RawKind::Blank))
                {
                    staged.push(item);
                    need_blank = false;
                }
            }
            RawKind::Divider(kind) => {
                let prev_div_idx = match staged.last().map(|l| &l.kind) {
                    Some(RawKind::Divider(_)) => Some(staged.len() - 1),
                    Some(RawKind::Blank)
                        if staged.len() >= 2
                            && matches!(staged[staged.len() - 2].kind, RawKind::Divider(_)) =>
                    {
                        Some(staged.len() - 2)
                    }
                    _ => None,
                };
                if let Some(idx) = prev_div_idx {
                    if let RawKind::Divider(prev_kind) = staged[idx].kind {
                        staged[idx].kind = RawKind::Divider(prev_kind.merge(kind));
                    }
                    need_blank = true;
                    continue;
                }
                if !staged.is_empty()
                    && !matches!(staged.last().map(|l| &l.kind), Some(RawKind::Blank))
                {
                    staged.push(RawLine::blank());
                }
                staged.push(RawLine::divider(kind));
                need_blank = true;
            }
            RawKind::Text(ref s) => {
                let opening = item.is_fence && !in_fence;
                let closing = item.is_fence && in_fence;
                if !need_blank
                    && reflow
                    && !opening
                    && !closing
                    && staged.last().is_some_and(is_reflowable_prose)
                    && is_reflowable_prose(&item)
                {
                    if let Some(RawLine {
                        kind: RawKind::Text(prev_s),
                        ..
                    }) = staged.last_mut()
                    {
                        join_prose(prev_s, s);
                        continue;
                    }
                }
                if (need_blank || opening)
                    && !staged.is_empty()
                    && !matches!(staged.last().map(|l| &l.kind), Some(RawKind::Blank))
                {
                    staged.push(RawLine::blank());
                }
                need_blank = false;
                if opening {
                    in_fence = true;
                } else if closing {
                    in_fence = false;
                    need_blank = true;
                }
                staged.push(item);
            }
        }
    }

    while staged
        .first()
        .is_some_and(|l| matches!(l.kind, RawKind::Blank | RawKind::Divider(_)))
    {
        staged.remove(0);
    }
    while staged
        .last()
        .is_some_and(|l| matches!(l.kind, RawKind::Blank | RawKind::Divider(_)))
    {
        staged.pop();
    }

    let mut last_turn = None;
    let mut last_shell = None;
    let mut first_body_after_last_turn = None;
    let mut first_non_proc_after_last_turn = None;
    let out = staged
        .iter()
        .enumerate()
        .map(|(i, l)| match &l.kind {
            RawKind::Blank => ReaderLineKind::Blank,
            RawKind::Divider(kind) => ReaderLineKind::Divider(*kind),
            RawKind::Text(s) => {
                if l.is_turn_start {
                    last_turn = Some(i);
                    first_body_after_last_turn = None;
                    first_non_proc_after_last_turn = None;
                } else if last_turn.is_some() && !l.is_timestamp {
                    if first_body_after_last_turn.is_none() {
                        first_body_after_last_turn = Some(i);
                    }
                    if !l.is_process && first_non_proc_after_last_turn.is_none() {
                        first_non_proc_after_last_turn = Some(i);
                    }
                }
                if l.is_shell_prompt {
                    last_shell = Some(i);
                }
                let style = if l.is_timestamp {
                    ReaderRunStyle::Timestamp
                } else if l.is_code_body {
                    ReaderRunStyle::Code
                } else if l.is_process {
                    ReaderRunStyle::Muted
                } else if l.is_turn_start
                    || l.is_shell_prompt
                    || (bold_headings && !l.is_fence && is_markdown_heading(s))
                {
                    ReaderRunStyle::Bold
                } else {
                    ReaderRunStyle::Body
                };
                ReaderLineKind::Text(vec![(s.clone(), style)])
            }
        })
        .collect();
    (
        out,
        last_turn,
        first_non_proc_after_last_turn.or(first_body_after_last_turn),
        last_shell,
    )
}

fn is_valid_shell_prompt_prefix(prefix: &str) -> bool {
    let chars = prefix.chars().count();
    chars > 0
        && chars <= 64
        && !prefix
            .chars()
            .any(|c| matches!(c, '"' | '\'' | '{' | '}' | ';' | '\t' | '='))
        && !prefix.trim_end().is_empty()
        && !prefix.trim_end().ends_with(',')
}

fn is_shell_prompt_line(text: &str) -> bool {
    let indent = text.bytes().take_while(|&b| b == b' ').count();
    if indent > 2 {
        return false;
    }
    let rest = &text[indent..];
    for marker in ["$ ", "% ", "❯ ", "➜ "] {
        if let Some(after) = rest.strip_prefix(marker) {
            return !after.trim().is_empty();
        }
    }
    for marker in ["$ ", "❯ "] {
        if let Some(pos) = rest.find(marker) {
            if !rest[pos + marker.len()..].trim().is_empty()
                && is_valid_shell_prompt_prefix(&rest[..pos])
            {
                return true;
            }
        }
    }
    false
}

fn find_raw_trailing_input_box_start(lines: &[RawLine]) -> Option<usize> {
    find_trailing_input_box_start(
        lines,
        |l| matches!(l.kind, RawKind::Blank),
        |l| l.is_fence || l.is_code_body,
        |l| l.is_wide_box_rule,
        |l| l.text().trim(),
    )
}

fn inject_reader_turn_timestamps(
    lines: &mut Vec<RawLine>,
    timestamps: &[crate::timestamps::ReplyTimestampEntry],
    allow_tail_fallback: bool,
    now_secs: u64,
    utc_offset_secs: i64,
) {
    if timestamps.is_empty() || lines.is_empty() {
        return;
    }

    let mut ranges = Vec::new();
    let mut start = 0usize;
    for (idx, line) in lines.iter().enumerate() {
        if matches!(line.kind, RawKind::Divider(ReaderDividerKind::Major)) {
            if start < idx {
                ranges.push(start..idx);
            }
            start = idx + 1;
        }
    }
    if start < lines.len() {
        ranges.push(start..lines.len());
    }
    if ranges.is_empty() {
        return;
    }

    let total_len = lines.len();
    let turn_effective: Vec<Vec<(usize, String)>> = ranges
        .into_iter()
        .map(|range| {
            let mut trim_end = range.end;
            if range.end == total_len {
                if let Some(rel_cut) =
                    find_raw_trailing_input_box_start(&lines[range.start..trim_end])
                {
                    trim_end = range.start + rel_cut;
                }
            }
            while trim_end > range.start
                && lines.get(trim_end - 1).is_some_and(|l| {
                    matches!(l.kind, RawKind::Blank | RawKind::Divider(_)) || is_trailing_chrome(l)
                })
            {
                trim_end -= 1;
            }
            let mut eff = Vec::new();
            for (idx, line) in lines.iter().enumerate().take(trim_end).skip(range.start) {
                if line.is_turn_start
                    || line.is_process
                    || line.is_timestamp
                    || is_trailing_chrome(line)
                {
                    continue;
                }
                if let RawKind::Text(ref s) = line.kind {
                    let norm = crate::timestamps::normalize_anchor_line(s);
                    if !norm.is_empty() {
                        eff.push((idx, norm));
                    }
                }
            }
            eff
        })
        .collect();

    let mut assigned_turn: Vec<Option<usize>> = vec![None; turn_effective.len()];
    let mut used_entries = vec![false; timestamps.len()];
    let mut upper_turn = turn_effective.len();

    for (entry_idx, entry) in timestamps.iter().enumerate().rev() {
        if entry.anchor_lines.is_empty() || upper_turn == 0 {
            continue;
        }
        let matched = (0..upper_turn).rev().find(|&t_idx| {
            let eff = &turn_effective[t_idx];
            if eff.is_empty() {
                return false;
            }
            let texts: Vec<String> = eff.iter().map(|(_, s)| s.clone()).collect();
            if crate::timestamps::match_anchor_tail(&texts, &entry.anchor_lines) {
                return true;
            }
            texts.len() >= 2
                && is_elapsed_summary_row(texts.last().unwrap().trim())
                && crate::timestamps::match_anchor_tail(
                    &texts[..texts.len() - 1],
                    &entry.anchor_lines,
                )
        });
        if let Some(t_idx) = matched {
            assigned_turn[t_idx] = Some(entry_idx);
            used_entries[entry_idx] = true;
            upper_turn = t_idx;
        }
    }

    if allow_tail_fallback {
        let last_entry_idx = timestamps.len() - 1;
        let last_turn_idx = turn_effective.len() - 1;
        if assigned_turn[last_turn_idx].is_none()
            && !turn_effective[last_turn_idx].is_empty()
            && !used_entries[last_entry_idx]
        {
            assigned_turn[last_turn_idx] = Some(last_entry_idx);
        }
    }

    let mut insertions: Vec<(usize, String)> = turn_effective
        .iter()
        .zip(assigned_turn.iter())
        .filter_map(|(eff, opt_entry)| {
            let entry_idx = (*opt_entry)?;
            let last_line_idx = eff.last()?.0;
            let label = crate::timestamps::format_reply_meta_full(
                &timestamps[entry_idx],
                now_secs,
                utc_offset_secs,
            );
            Some((last_line_idx + 1, label))
        })
        .collect();
    insertions.sort_by_key(|b| std::cmp::Reverse(b.0));
    for (pos, label) in insertions {
        lines.insert(pos, RawLine::timestamp(label));
    }
}

/// Build a structured [`ReaderDoc`] from plain terminal text (from `hc terminal.read` or screen fallback).
#[cfg_attr(not(test), allow(dead_code))]
pub fn build_reader_doc_from_text(
    text: &str,
    title: &str,
    is_agent: bool,
    clean_mode: bool,
    source_note: Option<String>,
) -> ReaderDoc {
    build_reader_doc_from_text_with_timestamps(
        text,
        title,
        is_agent,
        clean_mode,
        source_note,
        &[],
        false,
        0,
        0,
    )
}

/// Build a structured [`ReaderDoc`] and attach passive agent reply completion timestamps beneath
/// matched turns (with optional latest-turn fallback when settled).
#[allow(clippy::too_many_arguments)]
pub fn build_reader_doc_from_text_with_timestamps(
    text: &str,
    title: &str,
    is_agent: bool,
    clean_mode: bool,
    source_note: Option<String>,
    timestamps: &[crate::timestamps::ReplyTimestampEntry],
    allow_tail_fallback: bool,
    now_secs: u64,
    utc_offset_secs: i64,
) -> ReaderDoc {
    let mut parsed = Vec::new();
    let (mut in_code_fence, mut prev_is_process) = (false, false);

    for raw in text.lines() {
        let Some(kind) = clean_box_and_rule_line(raw, in_code_fence) else {
            continue;
        };
        let is_fence = matches!(&kind, RawKind::Text(s) if s.trim_start().starts_with("```"));
        if is_fence {
            in_code_fence = !in_code_fence;
        }
        let is_code_body = in_code_fence && !is_fence;
        let is_process = match &kind {
            RawKind::Text(s) if is_agent && !is_fence && !is_code_body => {
                is_plain_text_process_row(s, prev_is_process)
            }
            _ => false,
        };
        prev_is_process = is_process;
        let is_turn_start = is_agent
            && !is_process
            && !is_fence
            && !is_code_body
            && matches!(&kind, RawKind::Text(s) if is_agent_user_prompt(s));
        let is_shell_prompt = !is_agent
            && !is_fence
            && !is_code_body
            && matches!(&kind, RawKind::Text(s) if is_shell_prompt_line(s));
        let is_wide_box_rule = !in_code_fence && is_wide_box_rule_line(raw.trim());
        parsed.push(RawLine {
            kind,
            is_fence,
            is_code_body,
            is_process,
            is_turn_start,
            is_shell_prompt,
            is_timestamp: false,
            is_wide_box_rule,
        });
    }

    if !is_agent {
        let mut with_div = Vec::with_capacity(parsed.len() + 8);
        let mut has_output = false;
        for line in parsed {
            match &line.kind {
                RawKind::Blank => with_div.push(line),
                RawKind::Divider(_) => {
                    has_output = false;
                    with_div.push(line);
                }
                RawKind::Text(_) => {
                    if line.is_shell_prompt {
                        if has_output {
                            with_div.push(RawLine::divider(ReaderDividerKind::Major));
                        }
                        has_output = false;
                    } else {
                        has_output = true;
                    }
                    with_div.push(line);
                }
            }
        }
        let (lines, _, _, last_shell) = normalize_and_style(with_div, false, false);
        let (lines, [_, _, last_shell]) =
            cap_lines_preserving_fences(lines, SHELL_MAX_CLEAN_LINES, [None, None, last_shell]);
        let anchor_line = last_shell
            .map(|i| i.min(lines.len().saturating_sub(1)))
            .unwrap_or_else(|| {
                lines
                    .len()
                    .saturating_sub(24)
                    .min(lines.len().saturating_sub(1))
            });
        return ReaderDoc {
            title: title.to_string(),
            is_agent: false,
            clean_mode,
            source_note,
            lines,
            anchor_line,
            hidden_process_lines: 0,
        };
    }

    let trailing_input_cut = find_raw_trailing_input_box_start(&parsed);
    if let Some(cut) = trailing_input_cut {
        parsed[cut].is_turn_start = false;
    }

    if !clean_mode {
        let mut parsed_full = Vec::with_capacity(parsed.len() + 8);
        let mut saw_text = false;
        for line in parsed {
            if matches!(line.kind, RawKind::Text(_)) {
                if line.is_turn_start && saw_text {
                    parsed_full.push(RawLine::divider(ReaderDividerKind::Major));
                }
                saw_text = true;
            }
            parsed_full.push(line);
        }
        inject_reader_turn_timestamps(
            &mut parsed_full,
            timestamps,
            allow_tail_fallback,
            now_secs,
            utc_offset_secs,
        );
        let (lines, last_turn, body_after, _) = normalize_and_style(parsed_full, true, false);
        let (lines, [last_turn, body_after, _]) =
            cap_lines_preserving_fences(lines, FULL_MAX_SCAN_ROWS, [last_turn, body_after, None]);
        let anchor_line = body_after.or(last_turn).unwrap_or_else(|| {
            lines
                .len()
                .saturating_sub(24)
                .min(lines.len().saturating_sub(1))
        });
        return ReaderDoc {
            title: title.to_string(),
            is_agent: true,
            clean_mode: false,
            source_note,
            lines,
            anchor_line,
            hidden_process_lines: 0,
        };
    }

    if let Some(cut) = trailing_input_cut {
        parsed.truncate(cut);
    }
    while parsed.last().is_some_and(|l| {
        matches!(l.kind, RawKind::Blank | RawKind::Divider(_)) || is_trailing_chrome(l)
    }) {
        parsed.pop();
    }
    let turn_indices: Vec<usize> = parsed
        .iter()
        .enumerate()
        .filter_map(|(i, l)| l.is_turn_start.then_some(i))
        .collect();
    let trimmed = if turn_indices.len() > AGENT_MAX_TURNS {
        let start_idx = turn_indices[turn_indices.len() - AGENT_MAX_TURNS];
        let inside = parsed[..start_idx].iter().filter(|l| l.is_fence).count() % 2 == 1;
        let mut out = Vec::with_capacity(parsed.len() - start_idx + usize::from(inside));
        if inside {
            out.push(RawLine {
                kind: RawKind::Text("```".to_string()),
                is_fence: true,
                ..RawLine::meta(RawKind::Blank)
            });
        }
        out.extend(parsed.drain(start_idx..));
        out
    } else {
        parsed
    };

    let (mut collapsed, mut hidden_process_lines, mut pending_div, mut saw_text) =
        (Vec::with_capacity(trimmed.len()), 0usize, false, false);
    for line in trimmed {
        if line.is_process {
            hidden_process_lines += 1;
            pending_div = true;
            continue;
        }
        match line.kind {
            RawKind::Blank => {
                if !pending_div {
                    collapsed.push(line);
                }
            }
            RawKind::Divider(kind) => {
                pending_div = false;
                collapsed.push(RawLine::divider(kind.merge(ReaderDividerKind::Collapsed)));
            }
            RawKind::Text(_) => {
                if line.is_turn_start {
                    if saw_text {
                        collapsed.push(RawLine::divider(ReaderDividerKind::Major));
                    }
                    pending_div = false;
                } else if pending_div {
                    if saw_text {
                        collapsed.push(RawLine::divider(ReaderDividerKind::Collapsed));
                    }
                    pending_div = false;
                }
                saw_text = true;
                collapsed.push(line);
            }
        }
    }

    inject_reader_turn_timestamps(
        &mut collapsed,
        timestamps,
        allow_tail_fallback,
        now_secs,
        utc_offset_secs,
    );
    let (lines, last_turn, body_after, _) = normalize_and_style(collapsed, true, true);
    let raw_anchor = body_after.or(last_turn).unwrap_or(0);
    let anchor_line = if lines.is_empty() {
        0
    } else {
        raw_anchor.min(lines.len() - 1)
    };
    ReaderDoc {
        title: title.to_string(),
        is_agent: true,
        clean_mode: true,
        source_note,
        lines,
        anchor_line,
        hidden_process_lines,
    }
}

struct WrapCluster {
    text: String,
    style: ReaderRunStyle,
    width: usize,
    is_ascii_ws: bool,
}

fn push_text_clusters(text: &str, style: ReaderRunStyle, atoms: &mut Vec<WrapCluster>) {
    let mut chars = text.chars().peekable();
    while let Some(first) = chars.next() {
        let mut cluster = String::from(first);
        if ('\u{1F1E6}'..='\u{1F1FF}').contains(&first)
            && chars
                .peek()
                .is_some_and(|&c| ('\u{1F1E6}'..='\u{1F1FF}').contains(&c))
        {
            cluster.push(chars.next().unwrap());
        }
        while let Some(&next) = chars.peek() {
            if next == '\u{200D}' {
                cluster.push(chars.next().unwrap());
                if chars.peek().is_some_and(|c| !c.is_control()) {
                    cluster.push(chars.next().unwrap());
                }
            } else if matches!(
                next,
                '\u{FE00}'..='\u{FE0F}'
                    | '\u{20E3}'
                    | '\u{1F3FB}'..='\u{1F3FF}'
                    | '\u{E0020}'..='\u{E007F}'
                    | '\u{E0100}'..='\u{E01EF}'
            ) || (!next.is_control()
                && next != '\u{200D}'
                && UnicodeWidthChar::width(next).unwrap_or(0) == 0)
            {
                cluster.push(chars.next().unwrap());
            } else {
                break;
            }
        }
        let is_ascii_ws = cluster.len() == 1 && cluster.as_bytes()[0].is_ascii_whitespace();
        let width = UnicodeWidthStr::width(cluster.as_str());
        atoms.push(WrapCluster {
            text: cluster,
            style,
            width,
            is_ascii_ws,
        });
    }
}

fn emit_cluster_slice(
    atoms: &[WrapCluster],
    prefix: Option<(&str, ReaderRunStyle)>,
) -> ReaderLineKind {
    let mut runs: Vec<(String, ReaderRunStyle)> = Vec::new();
    let mut push = |t: &str, st: ReaderRunStyle| {
        if t.is_empty() {
            return;
        }
        if let Some((last_t, _)) = runs.last_mut().filter(|(_, s)| *s == st) {
            last_t.push_str(t);
        } else {
            runs.push((t.to_string(), st));
        }
    };
    if let Some((pfx, pfx_st)) = prefix {
        push(pfx, pfx_st);
    }
    for atom in atoms {
        push(&atom.text, atom.style);
    }
    ReaderLineKind::Text(runs)
}

/// Wrap logical lines of a [`ReaderDoc`] to `content_width` columns with atomic cluster & CJK handling.
pub fn wrap_reader_doc(doc: &ReaderDoc, content_width: u16) -> WrappedReaderView {
    let max_w = usize::from(content_width.max(1));
    let mut rows = Vec::with_capacity(doc.lines.len());
    let mut anchor_visual_row = 0usize;

    for (line_idx, line) in doc.lines.iter().enumerate() {
        if line_idx == doc.anchor_line {
            anchor_visual_row = rows.len();
        }
        match line {
            ReaderLineKind::Blank => rows.push(ReaderLineKind::Blank),
            ReaderLineKind::Divider(kind) => rows.push(ReaderLineKind::Divider(*kind)),
            ReaderLineKind::Text(runs) => {
                let is_code = runs.iter().any(|(_, s)| *s == ReaderRunStyle::Code);
                let (prefix, avail_w) = if is_code && max_w >= 6 {
                    (Some(("▎ ", ReaderRunStyle::Muted)), max_w - 2)
                } else if is_code && max_w >= 4 {
                    (Some((" ", ReaderRunStyle::Muted)), max_w - 1)
                } else {
                    (None, max_w)
                };
                let mut atoms = Vec::new();
                for (t, s) in runs {
                    push_text_clusters(t, *s, &mut atoms);
                }
                if atoms.is_empty() {
                    rows.push(emit_cluster_slice(&[], prefix));
                    continue;
                }
                let mut pos = 0usize;
                while pos < atoms.len() {
                    let (mut i, mut w, mut last_ws) = (pos, 0usize, None);
                    while i < atoms.len() {
                        if i > pos && w + atoms[i].width > avail_w {
                            break;
                        }
                        if i > pos && atoms[i].is_ascii_ws {
                            last_ws = Some(i);
                        }
                        w += atoms[i].width;
                        i += 1;
                    }
                    if i == atoms.len() {
                        rows.push(emit_cluster_slice(&atoms[pos..], prefix));
                        break;
                    }
                    let break_at =
                        if atoms[i].is_ascii_ws && atoms[pos..i].iter().any(|c| !c.is_ascii_ws) {
                            Some(i)
                        } else {
                            last_ws.filter(|&ws| atoms[pos..ws].iter().any(|c| !c.is_ascii_ws))
                        };
                    if let Some(ws) = break_at {
                        let mut end = ws;
                        while end > pos && atoms[end - 1].is_ascii_ws {
                            end -= 1;
                        }
                        rows.push(emit_cluster_slice(&atoms[pos..end], prefix));
                        pos = ws + 1;
                        if !is_code {
                            while pos < atoms.len() && atoms[pos].is_ascii_ws {
                                pos += 1;
                            }
                        }
                    } else {
                        rows.push(emit_cluster_slice(&atoms[pos..i], prefix));
                        pos = i;
                    }
                }
            }
        }
    }

    if doc.lines.is_empty() {
        anchor_visual_row = 0;
    } else if doc.anchor_line >= doc.lines.len() {
        anchor_visual_row = rows.len().saturating_sub(1);
    }
    WrappedReaderView {
        rows,
        anchor_visual_row,
    }
}

fn is_fence_line(line: &ReaderLineKind) -> bool {
    matches!(line, ReaderLineKind::Text(runs) if runs.iter().map(|(t, _)| t.as_str()).collect::<String>().trim_start().starts_with("```"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_text(line: &ReaderLineKind) -> String {
        match line {
            ReaderLineKind::Text(runs) => runs.iter().map(|(t, _)| t.as_str()).collect(),
            ReaderLineKind::Blank => String::new(),
            ReaderLineKind::Divider(ReaderDividerKind::Major) => "════════".to_string(),
            ReaderLineKind::Divider(ReaderDividerKind::Section) => "────────".to_string(),
            ReaderLineKind::Divider(ReaderDividerKind::Collapsed) => "┄┄┄┄┄┄┄┄".to_string(),
        }
    }

    #[test]
    fn agent_clean_antigravity_sample_reflows_cjk_hides_process_and_anchors_latest() {
        let sample = concat!(
            "> Turn 1 old\n",
            "▸ Thought for 1s\n  step\n",
            "Old answer 1.\n\n",
            "> Turn 2\n",
            "● Used Read(a.rs)\n",
            "Answer 2.\n\n",
            "> Turn 3\n",
            "• Ran cargo test\n",
            "Answer 3.\n\n",
            "> Turn 4 latest\n",
            "▸ Thought for 11s\n",
            "  inspecting layout\n",
            "● Explored 4 files\n",
            "… 31 more actions (12 reads, 18 edits, 1 tool)\n",
            "└ Tip: Use /help for options\n",
            "## 结论\n",
            "这是中文段落第一行因终端宽度折\n",
            "行后的第二行内容。\n\n",
            "Soft wrapped English\n",
            "words join cleanly.\n",
            "- bullet stays separate\n",
            "```rust\n",
            "fn ok() {}\n",
            "```\n",
            "────────────────────\n",
            "> \n",
            "────────────────────\n",
            "  auto · sonnet · esc to cancel\n"
        );
        let doc = build_reader_doc_from_text(
            sample,
            "agy",
            true,
            true,
            Some("live partial (working)".to_string()),
        );
        assert_eq!(doc.source_note.as_deref(), Some("live partial (working)"));
        assert_eq!(doc.hidden_process_lines, 7);
        let texts: Vec<String> = doc.lines.iter().map(line_text).collect();

        assert!(!texts.iter().any(|t| t == "> Turn 1 old"));
        assert!(texts.iter().any(|t| t == "> Turn 2"));
        assert!(texts.iter().any(|t| t == "> Turn 4 latest"));
        assert!(!texts.iter().any(|t| t.contains("Thought for")
            || t.contains("31 more actions")
            || t.contains("Tip:")
            || t.contains("esc to cancel")));
        assert!(texts
            .iter()
            .any(|t| t == "这是中文段落第一行因终端宽度折行后的第二行内容。"));
        assert!(texts
            .iter()
            .any(|t| t == "Soft wrapped English words join cleanly."));
        assert!(texts.iter().any(|t| t == "- bullet stays separate"));
        assert!(doc
            .lines
            .contains(&ReaderLineKind::Divider(ReaderDividerKind::Major)));
        assert!(doc
            .lines
            .contains(&ReaderLineKind::Divider(ReaderDividerKind::Collapsed)));

        let heading_idx = texts.iter().position(|t| t == "## 结论").unwrap();
        assert_eq!(doc.anchor_line, heading_idx);
        assert_eq!(
            doc.lines[heading_idx],
            ReaderLineKind::Text(vec![("## 结论".to_string(), ReaderRunStyle::Bold)])
        );
    }

    #[test]
    fn agent_full_keeps_process_lines_muted_and_caps_tail() {
        let sample =
            "> Ask\n▸ Thought for 3s\n● Explored 2 files\n… 4 more steps …\nFinal answer.\n";
        let doc = build_reader_doc_from_text(sample, "full", true, false, None);
        assert_eq!(doc.hidden_process_lines, 0);
        let texts: Vec<String> = doc.lines.iter().map(line_text).collect();
        for proc_line in ["▸ Thought for 3s", "● Explored 2 files", "… 4 more steps …"] {
            let idx = texts.iter().position(|t| t == proc_line).unwrap();
            assert_eq!(
                doc.lines[idx],
                ReaderLineKind::Text(vec![(proc_line.to_string(), ReaderRunStyle::Muted)])
            );
        }
        assert_eq!(
            doc.anchor_line,
            texts.iter().position(|t| t == "Final answer.").unwrap()
        );

        // Full mode caps at FULL_MAX_SCAN_ROWS (420) while preserving code fence parity.
        let mut long_full = String::from("```txt\n");
        for i in 0..450 {
            long_full.push_str(&format!("full line {i:03}\n"));
        }
        long_full.push_str("```\n> Final ask\nFinal full body.\n");
        let capped = build_reader_doc_from_text(&long_full, "full-cap", true, false, None);
        assert!(capped.lines.len() <= FULL_MAX_SCAN_ROWS);
        assert_eq!(
            capped
                .lines
                .iter()
                .filter(|l| line_text(l).trim_start().starts_with("```"))
                .count()
                % 2,
            0
        );
    }

    #[test]
    fn shell_mode_caps_200_ignores_percentages_and_adds_dividers() {
        let mut raw = String::from("$ echo start\n```sh\n");
        for i in 0..220 {
            raw.push_str(&format!("line {i:03}\n"));
        }
        raw.push_str("```\n~/repo$ cargo test\n100% passed\nProgress: 50% complete\n● Running\n");
        let doc = build_reader_doc_from_text(&raw, "sh", false, true, None);
        assert!(doc.lines.len() <= SHELL_MAX_CLEAN_LINES);
        let texts: Vec<String> = doc.lines.iter().map(line_text).collect();
        assert!(texts.iter().any(|t| t == "● Running"));
        assert_eq!(
            texts
                .iter()
                .filter(|t| t.trim_start().starts_with("```"))
                .count()
                % 2,
            0
        );
        let prompt_idx = texts
            .iter()
            .position(|t| t == "~/repo$ cargo test")
            .unwrap();
        assert_eq!(doc.anchor_line, prompt_idx);
        assert_eq!(
            doc.lines[prompt_idx],
            ReaderLineKind::Text(vec![(
                "~/repo$ cargo test".to_string(),
                ReaderRunStyle::Bold
            )])
        );
        let pct_idx = texts.iter().position(|t| t == "100% passed").unwrap();
        assert_eq!(
            doc.lines[pct_idx],
            ReaderLineKind::Text(vec![("100% passed".to_string(), ReaderRunStyle::Body)])
        );
        assert!(
            doc.lines[prompt_idx - 1] == ReaderLineKind::Divider(ReaderDividerKind::Major)
                || doc.lines[prompt_idx - 2] == ReaderLineKind::Divider(ReaderDividerKind::Major)
        );
    }

    #[test]
    fn semantic_divider_hierarchy_and_dedup_precedence() {
        let multi_turn = concat!(
            "> Turn A\n",
            "▸ Thought for 1s\n",
            "First answer.\n",
            "---\n",
            "Second section.\n",
            "● Trailing tool call\n",
            "> Turn B\n",
            "Final reply.\n"
        );
        let clean = build_reader_doc_from_text(multi_turn, "agy", true, true, None);
        let dividers: Vec<ReaderDividerKind> = clean
            .lines
            .iter()
            .filter_map(|l| match l {
                ReaderLineKind::Divider(k) => Some(*k),
                _ => None,
            })
            .collect();
        // Turn A internal collapsed process -> Collapsed; Markdown --- -> Section;
        // Trailing tool call right before > Turn B merges into a single Major divider.
        assert_eq!(
            dividers,
            vec![
                ReaderDividerKind::Collapsed,
                ReaderDividerKind::Section,
                ReaderDividerKind::Major,
            ]
        );

        let full = build_reader_doc_from_text(multi_turn, "agy", true, false, None);
        let full_dividers: Vec<ReaderDividerKind> = full
            .lines
            .iter()
            .filter_map(|l| match l {
                ReaderLineKind::Divider(k) => Some(*k),
                _ => None,
            })
            .collect();
        assert_eq!(
            full_dividers,
            vec![ReaderDividerKind::Section, ReaderDividerKind::Major]
        );
    }

    #[test]
    fn wrap_reader_doc_handles_zwj_cjk_code_gutter_and_long_prose_chrome_guard() {
        let long_prose = "In this detailed explanation we describe pressing shift+tab or opening ? for shortcuts without stripping real prose lines.";
        assert!(long_prose.chars().count() > 120);
        let doc = build_reader_doc_from_text(
            &format!("> Q\n{long_prose}\n? for shortcuts\n"),
            "g",
            true,
            true,
            None,
        );
        let texts: Vec<String> = doc.lines.iter().map(line_text).collect();
        assert!(texts.iter().any(|t| t == long_prose));
        assert!(!texts.iter().any(|t| t == "? for shortcuts"));

        let emoji_doc = ReaderDoc {
            title: "w".to_string(),
            is_agent: true,
            clean_mode: true,
            source_note: None,
            lines: vec![
                ReaderLineKind::Text(vec![("ab👨‍💻cd 👍🏽 🇺🇸".to_string(), ReaderRunStyle::Body)]),
                ReaderLineKind::Text(vec![(
                    "let x = compute(12345);".to_string(),
                    ReaderRunStyle::Code,
                )]),
            ],
            anchor_line: 1,
            hidden_process_lines: 0,
        };
        for width in [2u16, 3, 4] {
            let wrapped = wrap_reader_doc(&emoji_doc, width);
            let rows: Vec<String> = wrapped.rows.iter().map(line_text).collect();
            assert!(rows.iter().any(|r| r.contains("👨‍💻")));
            assert!(rows.iter().any(|r| r.contains("👍🏽")));
            assert!(rows.iter().any(|r| r.contains("🇺🇸")));
            assert!(!rows.iter().any(|r| r.ends_with('\u{200D}')));
        }
        let wide = wrap_reader_doc(&emoji_doc, 12);
        let code_rows: Vec<String> = wide.rows[wide.anchor_visual_row..]
            .iter()
            .map(line_text)
            .collect();
        assert!(code_rows.len() >= 2 && code_rows.iter().all(|r| r.starts_with("▎ ")));
    }

    #[test]
    fn screen_fallback_restores_scrollback_and_unwraps_titled_and_indented_colored_boxes_with_cjk_join(
    ) {
        let nz = |v: u16| std::num::NonZeroU16::new(v).unwrap();
        let mut parser = vt100::Parser::new(nz(4), nz(10), 40);
        parser.process("┌────────┐\r\n".as_bytes());
        parser.process("\x1b[2m思考过程\x1b[0m\r\n".as_bytes());
        parser.process("└────────┘\r\n".as_bytes());
        parser.process("中文连续文本测试换行\r\n\r\n".as_bytes());
        parser.process("正文已完成".as_bytes());
        parser.screen_mut().set_scrollback(2);

        let plain = extract_plain_text_from_screen(parser.screen_mut(), 40);
        assert_eq!(parser.screen().scrollback(), 2);
        let doc = build_reader_doc_from_text(&plain, "agy-1", true, true, None);
        let lines: Vec<String> = doc.lines.iter().map(line_text).collect();
        assert!(
            lines.iter().any(|s| s == "中文连续文本测试换行"),
            "plain={plain:?}, lines={lines:?}"
        );
        assert!(lines.iter().any(|s| s == "正文已完成"));
        assert!(!lines.iter().any(|s| s.contains('┌') || s.contains('└')));

        let mut boxed = vt100::Parser::new(nz(6), nz(80), 20);
        boxed.process("╭─── Summary ───╮\r\n".as_bytes());
        boxed.process(
            "\x1b[2C\x1b[90m│\x1b[0m \x1b[1m# 结论\x1b[0m \x1b[90m│\x1b[0m\r\n".as_bytes(),
        );
        boxed.process("Body line.".as_bytes());
        let boxed_plain = extract_plain_text_from_screen(boxed.screen_mut(), 40);
        let boxed_doc = build_reader_doc_from_text(&boxed_plain, "small", true, true, None);
        let boxed_lines: Vec<String> = boxed_doc.lines.iter().map(line_text).collect();
        assert!(boxed_lines.iter().any(|s| s == "Summary"));
        assert!(boxed_lines.iter().any(|s| s == "# 结论"));
        let heading = boxed_doc
            .lines
            .iter()
            .find(|l| line_text(l) == "# 结论")
            .unwrap();
        assert!(matches!(
            heading,
            ReaderLineKind::Text(runs) if runs.iter().any(|(_, st)| *st == ReaderRunStyle::Bold)
        ));
    }

    #[test]
    fn reader_injects_turn_timestamps_in_clean_and_full_modes_with_tail_fallback() {
        let base_secs = 1_700_000_000u64;
        let transcript = concat!(
            "> First ask\n",
            "▸ Thought for 1s\n",
            "Answer one.\n",
            "> Second ask\n",
            "Answer two.\n",
            "───\n",
            "❯ \n",
            "? for shortcuts\n",
        );
        let entries = vec![
            crate::timestamps::ReplyTimestampEntry {
                turn: 1,
                completed_at_secs: base_secs,
                anchor_lines: vec!["Answer one.".to_string()],
                context_tokens: Some(154_000),
                context_window: None,
            },
            crate::timestamps::ReplyTimestampEntry {
                turn: 2,
                completed_at_secs: base_secs + 120,
                anchor_lines: vec!["non-matching-tail-forcing-fallback".to_string()],
                context_tokens: Some(22_000),
                context_window: Some(475_000),
            },
        ];
        let t1_str = crate::timestamps::format_reply_meta_full(&entries[0], base_secs + 180, 0);
        let t2_str = crate::timestamps::format_reply_meta_full(&entries[1], base_secs + 180, 0);
        assert!(t1_str.ends_with("ctx 154k"), "t1_str={t1_str:?}");
        assert!(t2_str.ends_with("ctx 22k/475k (5%)"), "t2_str={t2_str:?}");

        let wide_footer = format!(
            "? for shortcuts{}auto · Orchestrator · Model",
            " ".repeat(140)
        );
        assert!(is_trailing_chrome_text(&wide_footer));

        for clean in [true, false] {
            let doc = build_reader_doc_from_text_with_timestamps(
                transcript,
                "codex",
                true,
                clean,
                None,
                &entries,
                true,
                base_secs + 180,
                0,
            );
            let ts1_idx = doc
                .lines
                .iter()
                .position(|l| {
                    matches!(
                        l,
                        ReaderLineKind::Text(runs)
                            if runs == &vec![(t1_str.clone(), ReaderRunStyle::Timestamp)]
                    )
                })
                .expect("Turn 1 timestamp present");
            let ts2_idx = doc
                .lines
                .iter()
                .position(|l| {
                    matches!(
                        l,
                        ReaderLineKind::Text(runs)
                            if runs == &vec![(t2_str.clone(), ReaderRunStyle::Timestamp)]
                    )
                })
                .expect("Turn 2 tail fallback timestamp present");
            assert_eq!(line_text(&doc.lines[ts1_idx - 1]), "Answer one.");
            assert_eq!(line_text(&doc.lines[ts2_idx - 1]), "Answer two.");
            assert_ne!(doc.anchor_line, ts2_idx);
            assert_eq!(line_text(&doc.lines[doc.anchor_line]), "Answer two.");
        }

        // Unanswered final prompt must NOT receive tail fallback timestamp.
        let unanswered = "> First ask\nAnswer one.\n> Unanswered?\n";
        let only_latest = vec![crate::timestamps::ReplyTimestampEntry {
            turn: 2,
            completed_at_secs: base_secs + 120,
            anchor_lines: vec!["unmatched".to_string()],
            ..Default::default()
        }];
        let doc_unanswered = build_reader_doc_from_text_with_timestamps(
            unanswered,
            "codex",
            true,
            true,
            None,
            &only_latest,
            true,
            base_secs + 180,
            0,
        );
        assert!(!doc_unanswered.lines.iter().any(|l| matches!(
            l,
            ReaderLineKind::Text(runs) if runs.iter().any(|(_, st)| *st == ReaderRunStyle::Timestamp)
        )));
    }

    #[test]
    fn strips_trailing_input_box_banners_and_preserves_markdown_blockquotes() {
        let base_secs = 1_700_000_000u64;
        let ts_entry = [crate::timestamps::ReplyTimestampEntry {
            turn: 1,
            completed_at_secs: base_secs + 60,
            anchor_lines: vec!["Final answer line.".to_string()],
            ..Default::default()
        }];
        let expected_ts =
            crate::timestamps::format_reply_meta_full(&ts_entry[0], base_secs + 120, 0);

        let swarm_transcript = concat!(
            "> Summarize changes\n",
            "Final answer line.\n\n",
            "────────────────────────────────────────\n",
            ">\n",
            "────────────────────────────────────────\n",
            "  ● Swarm(Track PR #42 review and docs)  Done · 6 posts · alt+s board · alt+x dismiss\n",
            "────────────────────────────────────────\n",
            "? for shortcuts                        auto · Agent · Model\n",
        );
        let timer_transcript = concat!(
            "> Check status\n",
            "Final answer line.\n\n",
            "────────────────────────────────────────\n",
            ">\n",
            "────────────────────────────────────────\n",
            "  ● [16:09:37] 2m timer running\n",
            "────────────────────────────────────────\n",
            "esc to cancel\n",
        );
        let unknown_widget_transcript = concat!(
            "> Check status\n",
            "Final answer line.\n\n",
            "────────────────────────────────────────\n",
            "> Type a message\n",
            "────────────────────────────────────────\n",
            "  custom status badge\n",
            "? for shortcuts\n",
        );

        for sample in [
            swarm_transcript,
            timer_transcript,
            unknown_widget_transcript,
        ] {
            for clean in [true, false] {
                let doc = build_reader_doc_from_text_with_timestamps(
                    sample,
                    "antigravity",
                    true,
                    clean,
                    None,
                    &ts_entry,
                    true,
                    base_secs + 120,
                    0,
                );
                let ts_idx = doc
                    .lines
                    .iter()
                    .position(|l| {
                        matches!(
                            l,
                            ReaderLineKind::Text(runs)
                                if runs == &vec![(expected_ts.clone(), ReaderRunStyle::Timestamp)]
                        )
                    })
                    .expect("timestamp after real answer");
                assert_eq!(line_text(&doc.lines[ts_idx - 1]), "Final answer line.");
                if clean {
                    assert!(
                        !doc.lines.iter().any(|l| {
                            let t = line_text(l);
                            t.contains("Swarm(")
                                || t.contains("timer running")
                                || t.contains("custom status badge")
                        }),
                        "Clean mode should strip trailing input-box banner"
                    );
                }
            }
        }

        // Real Markdown blockquote following a rule must NOT be stripped.
        let blockquote_transcript = concat!(
            "> Summarize docs\n",
            "Intro paragraph.\n\n",
            "---\n",
            "> Actual quoted sentence from spec.\n",
        );
        let quote_entry = [crate::timestamps::ReplyTimestampEntry {
            turn: 1,
            completed_at_secs: base_secs + 60,
            anchor_lines: vec!["> Actual quoted sentence from spec.".to_string()],
            ..Default::default()
        }];
        let doc_quote = build_reader_doc_from_text_with_timestamps(
            blockquote_transcript,
            "antigravity",
            true,
            true,
            None,
            &quote_entry,
            false,
            base_secs + 120,
            0,
        );
        assert!(doc_quote
            .lines
            .iter()
            .any(|l| line_text(l).contains("Actual quoted sentence from spec.")));

        // Codex regression: empty `>` blockquote between ASCII `---` rules must keep following body.
        let split_blockquote = concat!(
            "> Summarize docs\n",
            "Intro\n",
            "---\n",
            ">\n",
            "> Quoted warning.\n",
            "---\n",
            "Final conclusion.\n",
        );
        let conclusion_entry = [crate::timestamps::ReplyTimestampEntry {
            turn: 1,
            completed_at_secs: base_secs + 60,
            anchor_lines: vec!["Final conclusion.".to_string()],
            ..Default::default()
        }];
        let doc_split = build_reader_doc_from_text_with_timestamps(
            split_blockquote,
            "antigravity",
            true,
            true,
            None,
            &conclusion_entry,
            true,
            base_secs + 120,
            0,
        );
        assert!(doc_split
            .lines
            .iter()
            .any(|l| line_text(l).contains("Quoted warning.")));
        assert!(doc_split
            .lines
            .iter()
            .any(|l| line_text(l).contains("Final conclusion.")));
        let split_ts_idx = doc_split
            .lines
            .iter()
            .position(|l| {
                matches!(
                    l,
                    ReaderLineKind::Text(runs)
                        if runs == &vec![(expected_ts.clone(), ReaderRunStyle::Timestamp)]
                )
            })
            .expect("timestamp below Final conclusion.");
        assert_eq!(
            line_text(&doc_split.lines[split_ts_idx - 1]),
            "Final conclusion."
        );

        // Wide Unicode rules without recognized trailing chrome must also preserve response prose.
        let wide_prose = concat!(
            "> Summarize docs\n",
            "Intro\n",
            "────────────────────\n",
            ">\n",
            "────────────────────\n",
            "Final conclusion.\n",
        );
        let doc_wide_prose = build_reader_doc_from_text_with_timestamps(
            wide_prose,
            "antigravity",
            true,
            true,
            None,
            &conclusion_entry,
            true,
            base_secs + 120,
            0,
        );
        assert!(doc_wide_prose
            .lines
            .iter()
            .any(|l| line_text(l).contains("Final conclusion.")));
    }
}
