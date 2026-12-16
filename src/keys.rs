//! Keybinding configuration (compatible with classic `herdr`) and VT key encoder.

use crossterm::event::{KeyCode, KeyEvent, KeyEventState, KeyModifiers};
use serde::Deserialize;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    NextTab,
    PrevTab,
    SelectTab(usize),
    NewTab,
    CloseTab,
    RenameTab,
    NextSpace,
    PrevSpace,
    NewSpace,
    RenameSpace,
    ToggleSidebar,
    FuzzyFinder,
    JumpAlertAgent,
    CyclePaneInTab,
    EnterScrollback,
    ToggleHelp,
    ToggleEink,
    ToggleEinkColor,
    ToggleCompact,
    ToggleBottomBar,
    RedrawScreen,
    OpenBookReader,
    PageUp,
    PageDown,
    Detach,
    SendPrefix,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct FileConfig {
    #[serde(default)]
    pub ui: UiFileConfig,
    #[serde(default)]
    pub keys: KeysFileConfig,
    #[serde(default)]
    pub quota: QuotaFileConfig,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct QuotaFileConfig {
    pub claude_5h_tokens: Option<u64>,
    pub claude_5h_messages: Option<u64>,
    pub claude_7d_tokens: Option<u64>,
    pub claude_7d_messages: Option<u64>,
    pub opencode_daily_requests: Option<u64>,
    pub opencode_5h_requests: Option<u64>,
    #[allow(dead_code)]
    pub agy_5h_steps: Option<u64>,
    #[allow(dead_code)]
    pub agy_daily_steps: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct UiFileConfig {
    pub sidebar_width: Option<u16>,
    pub sidebar_start_collapsed: Option<bool>,
    pub mobile_width_threshold: Option<u16>,
    pub touch_mode: Option<bool>,
    pub allow_nested: Option<bool>,
    pub eink: Option<bool>,
    pub eink_color: Option<bool>,
    pub eink_interval_ms: Option<u64>,
    pub compact: Option<bool>,
    pub bottom_bar: Option<bool>,
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct KeysFileConfig {
    pub prefix: Option<String>,
}

fn resolve_config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(|h| PathBuf::from(h).join(".config"))
        })
}

fn update_multiline_quote_state(line: &str, state: &mut Option<&'static str>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(delim) = *state {
            let db = delim.as_bytes();
            if delim == "\"\"\"" && bytes[i] == b'\\' {
                i = i.saturating_add(2);
                continue;
            }
            if bytes[i..].starts_with(db) {
                *state = None;
                i += 3;
                continue;
            }
            i += 1;
            continue;
        }
        match bytes[i] {
            b'#' => break,
            b'"' => {
                if bytes[i..].starts_with(b"\"\"\"") {
                    *state = Some("\"\"\"");
                    i += 3;
                } else {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' {
                            i = i.saturating_add(2);
                            continue;
                        }
                        if bytes[i] == b'"' {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                }
            }
            b'\'' => {
                if bytes[i..].starts_with(b"'''") {
                    *state = Some("'''");
                    i += 3;
                } else {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == b'\'' {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                }
            }
            _ => i += 1,
        }
    }
}

fn strip_toml_quotes(tok: &str) -> &str {
    let t = tok.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        &t[1..t.len() - 1]
    } else {
        t
    }
}

fn parse_table_header_name(trimmed: &str) -> Option<(bool, String)> {
    if let Some(rest) = trimmed.strip_prefix("[[") {
        let close = rest.find("]]")?;
        let after = rest[close + 2..].trim();
        if after.is_empty() || after.starts_with('#') {
            return Some((true, rest[..close].trim().to_string()));
        }
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let close = rest.find(']')?;
        let after = rest[close + 1..].trim();
        if after.is_empty() || after.starts_with('#') {
            return Some((false, rest[..close].trim().to_string()));
        }
    }
    None
}

fn is_ui_table_name(raw_name: &str) -> bool {
    !raw_name.contains('.') && strip_toml_quotes(raw_name) == "ui"
}

fn extract_trailing_comment(rhs: &str) -> &str {
    let bytes = rhs.as_bytes();
    let mut i = 0;
    let mut in_double = false;
    let mut in_single = false;
    while i < bytes.len() {
        if in_double {
            if bytes[i] == b'\\' {
                i = i.saturating_add(2);
                continue;
            }
            if bytes[i] == b'"' {
                in_double = false;
            }
        } else if in_single {
            if bytes[i] == b'\'' {
                in_single = false;
            }
        } else {
            match bytes[i] {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' => {
                    let mut start = i;
                    while start > 0 && matches!(bytes[start - 1], b' ' | b'\t') {
                        start -= 1;
                    }
                    return &rhs[start..];
                }
                _ => {}
            }
        }
        i += 1;
    }
    ""
}

fn update_inline_table_bool(rhs: &str, key: &str, value: bool) -> Option<String> {
    let bytes = rhs.as_bytes();
    let open = bytes.iter().position(|b| !matches!(b, b' ' | b'\t'))?;
    if bytes[open] != b'{' {
        return None;
    }

    let mut depth_brace = 0usize;
    let mut depth_bracket = 0usize;
    let mut in_double = false;
    let mut in_single = false;
    let mut close = None;
    let mut top_commas = Vec::new();

    let mut i = open;
    while i < bytes.len() {
        if in_double {
            if bytes[i] == b'\\' {
                i = i.saturating_add(2);
                continue;
            }
            if bytes[i] == b'"' {
                in_double = false;
            }
        } else if in_single {
            if bytes[i] == b'\'' {
                in_single = false;
            }
        } else {
            match bytes[i] {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'{' => depth_brace += 1,
                b'}' => {
                    depth_brace = depth_brace.saturating_sub(1);
                    if depth_brace == 0 {
                        close = Some(i);
                        break;
                    }
                }
                b'[' => depth_bracket += 1,
                b']' => depth_bracket = depth_bracket.saturating_sub(1),
                b',' if depth_brace == 1 && depth_bracket == 0 => top_commas.push(i),
                _ => {}
            }
        }
        i += 1;
    }
    let close = close?;
    let after_brace = &rhs[close + 1..];
    let after_trim = after_brace.trim();
    if !after_trim.is_empty() && !after_trim.starts_with('#') {
        return None;
    }

    // Build top-level entry spans inside `{ ... }`
    let mut spans = Vec::new();
    let mut seg_start = open + 1;
    for comma in top_commas {
        spans.push((seg_start, comma));
        seg_start = comma + 1;
    }
    spans.push((seg_start, close));

    for (start, end) in spans {
        let entry = &rhs[start..end];
        let eb = entry.as_bytes();
        let mut eq_rel = None;
        let mut j = 0;
        let mut d_q = false;
        let mut s_q = false;
        while j < eb.len() {
            if d_q {
                if eb[j] == b'\\' {
                    j = j.saturating_add(2);
                    continue;
                }
                if eb[j] == b'"' {
                    d_q = false;
                }
            } else if s_q {
                if eb[j] == b'\'' {
                    s_q = false;
                }
            } else {
                match eb[j] {
                    b'"' => d_q = true,
                    b'\'' => s_q = true,
                    b'=' => {
                        eq_rel = Some(j);
                        break;
                    }
                    _ => {}
                }
            }
            j += 1;
        }
        let Some(eq_rel) = eq_rel else {
            continue;
        };
        let lhs = entry[..eq_rel].trim();
        if !lhs.contains('.') && strip_toml_quotes(lhs) == key {
            let val_part = &entry[eq_rel + 1..];
            let lead_ws = val_part.len() - val_part.trim_start().len();
            let trail_ws = val_part.len() - val_part.trim_end().len();
            let replace_start = start + eq_rel + 1 + lead_ws;
            let replace_end = end - trail_ws;
            let mut out = String::with_capacity(rhs.len() + 8);
            out.push_str(&rhs[..replace_start]);
            out.push_str(if value { "true" } else { "false" });
            out.push_str(&rhs[replace_end..]);
            return Some(out);
        }
    }

    // Key absent: insert inside `{ ... }` preserving surrounding spacing and trailing comment.
    let inner = &rhs[open + 1..close];
    if inner.trim().is_empty() {
        return Some(format!(
            "{}{{ {key} = {value} }}{after_brace}",
            &rhs[..open]
        ));
    }
    let last_non_ws_rel = inner.trim_end().len();
    let insert_at = open + 1 + last_non_ws_rel;
    let mut out = String::with_capacity(rhs.len() + key.len() + 10);
    out.push_str(&rhs[..insert_at]);
    out.push_str(&format!(", {key} = {value}"));
    out.push_str(&rhs[insert_at..]);
    Some(out)
}

fn verify_ui_bool(toml_text: &str, key: &str, expected: bool) -> bool {
    toml::from_str::<toml::Value>(toml_text)
        .ok()
        .and_then(|v| v.get("ui")?.get(key)?.as_bool())
        == Some(expected)
}

/// Update or insert `ui.<key> = <value>` in a TOML config string while preserving comments,
/// formatting, and unknown keys. Refuses to overwrite syntactically invalid TOML.
pub(crate) fn upsert_ui_bool_in_toml(existing: &str, key: &str, value: bool) -> Result<String, ()> {
    if existing.trim().is_empty() {
        return Ok(format!("[ui]\n{key} = {value}\n"));
    }

    let parsed: toml::Value = toml::from_str(existing).map_err(|_| ())?;
    if let Some(ui_val) = parsed.get("ui") {
        if !ui_val.is_table() {
            return Err(());
        }
        if ui_val.get(key).and_then(toml::Value::as_bool) == Some(value) {
            return Ok(existing.to_string());
        }
    }

    let eol = if existing.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut lines: Vec<String> = existing
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();
    if existing.ends_with('\n') && lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }

    let mut ml_state: Option<&'static str> = None;
    let mut in_root = true;
    let mut in_ui = false;
    let mut ui_header_idx: Option<usize> = None;
    let mut ui_section_end: Option<usize> = None;
    let mut ui_key_indent: Option<String> = None;
    let mut last_root_ui_dotted: Option<(usize, String)> = None;
    let mut replaced = false;

    for (idx, line) in lines.iter_mut().enumerate() {
        let started_in_ml = ml_state.is_some();
        let line_snapshot = line.clone();
        update_multiline_quote_state(&line_snapshot, &mut ml_state);
        if started_in_ml {
            continue;
        }
        let trimmed = line_snapshot.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((is_array, tbl_name)) = parse_table_header_name(trimmed) {
            if in_ui && ui_section_end.is_none() {
                ui_section_end = Some(idx);
            }
            in_root = false;
            in_ui = !is_array && is_ui_table_name(&tbl_name);
            if in_ui && ui_header_idx.is_none() {
                ui_header_idx = Some(idx);
            }
            continue;
        }
        let Some(eq_idx) = line_snapshot.find('=') else {
            continue;
        };
        let lhs = &line_snapshot[..eq_idx];
        let rhs = &line_snapshot[eq_idx + 1..];
        let indent_len = lhs.len() - lhs.trim_start().len();
        let indent = &lhs[..indent_len];
        let lhs_trim = lhs.trim();

        if in_ui {
            if ui_key_indent.is_none() {
                ui_key_indent = Some(indent.to_string());
            }
            if !lhs_trim.contains('.') && strip_toml_quotes(lhs_trim) == key {
                let comment = extract_trailing_comment(rhs);
                *line = format!("{indent}{lhs_trim} = {value}{comment}");
                replaced = true;
                break;
            }
        } else if in_root {
            if !lhs_trim.contains('.') && strip_toml_quotes(lhs_trim) == "ui" {
                if let Some(new_rhs) = update_inline_table_bool(rhs, key, value) {
                    *line = format!("{lhs}={new_rhs}");
                    replaced = true;
                    break;
                }
            }
            let mut segs = lhs_trim.split('.').map(strip_toml_quotes);
            if segs.next() == Some("ui") {
                if segs.next() == Some(key) && segs.next().is_none() {
                    let comment = extract_trailing_comment(rhs);
                    *line = format!("{indent}{lhs_trim} = {value}{comment}");
                    replaced = true;
                    break;
                }
                last_root_ui_dotted = Some((idx, indent.to_string()));
            }
        }
    }

    if !replaced {
        if let Some(hdr_idx) = ui_header_idx {
            let section_end = ui_section_end.unwrap_or(lines.len());
            let mut insert_at = section_end;
            while insert_at > hdr_idx + 1 && lines[insert_at - 1].trim().is_empty() {
                insert_at -= 1;
            }
            let indent = ui_key_indent.unwrap_or_default();
            lines.insert(insert_at, format!("{indent}{key} = {value}"));
        } else if let Some((dotted_idx, indent)) = last_root_ui_dotted {
            lines.insert(dotted_idx + 1, format!("{indent}ui.{key} = {value}"));
        } else {
            if !lines.is_empty() && !lines.last().is_some_and(|l| l.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push("[ui]".to_string());
            lines.push(format!("{key} = {value}"));
        }
    }

    let mut candidate = lines.join(eol);
    candidate.push_str(eol);
    if verify_ui_bool(&candidate, key, value) {
        Ok(candidate)
    } else {
        // Fail closed rather than re-serializing the whole document and stripping user comments.
        Err(())
    }
}

fn write_string_atomic(target: &Path, content: &str) -> std::io::Result<()> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let parent = target.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "config path has no parent",
        )
    })?;
    std::fs::create_dir_all(parent)?;
    let existing_perms = std::fs::metadata(target).ok().map(|m| m.permissions());
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(
        ".config.tmp-{}-{nanos}-{seq}.toml",
        std::process::id()
    ));

    let write_res = (|| -> std::io::Result<()> {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        let mut file = opts.open(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
        if let Some(perms) = existing_perms {
            let _ = std::fs::set_permissions(&tmp_path, perms);
        }
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp_path, target) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

impl FileConfig {
    pub fn load() -> Self {
        let Some(cfg_dir) = resolve_config_dir() else {
            return Self::default();
        };
        Self::load_from_dir(&cfg_dir)
    }

    pub fn load_from_dir(cfg_dir: &Path) -> Self {
        let paths = [
            cfg_dir.join("herdr-tui/config.toml"),
            cfg_dir.join("herdr/config.toml"),
        ];
        for p in paths {
            if let Ok(text) = std::fs::read_to_string(&p) {
                if let Ok(cfg) = toml::from_str::<FileConfig>(&text) {
                    return cfg;
                }
            }
        }
        Self::default()
    }

    pub fn save_bottom_bar(show: bool) -> std::io::Result<()> {
        let Some(cfg_dir) = resolve_config_dir() else {
            return Ok(());
        };
        Self::save_bottom_bar_in_dir(&cfg_dir, show)
    }

    pub fn save_bottom_bar_in_dir(cfg_dir: &Path, show: bool) -> std::io::Result<()> {
        let primary = cfg_dir.join("herdr-tui/config.toml");
        let legacy = cfg_dir.join("herdr/config.toml");

        let (write_target, primary_exists, existing) =
            if let Ok(meta) = std::fs::symlink_metadata(&primary) {
                let target = if meta.file_type().is_symlink() {
                    std::fs::canonicalize(&primary)?
                } else {
                    primary.clone()
                };
                let text = std::fs::read_to_string(&target)?;
                (target, true, text)
            } else if legacy.exists() {
                let text = std::fs::read_to_string(&legacy)?;
                (primary, false, text)
            } else {
                (primary, false, String::new())
            };

        let updated = upsert_ui_bool_in_toml(&existing, "bottom_bar", show).map_err(|()| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "existing config.toml is not valid TOML",
            )
        })?;
        if primary_exists && updated == existing {
            return Ok(());
        }
        write_string_atomic(&write_target, &updated)
    }
}

fn ctrl_char_byte(c: char) -> Option<u8> {
    match c.to_ascii_lowercase() {
        lower @ 'a'..='z' => Some((lower as u8) - b'a' + 1),
        '@' | ' ' | '2' => Some(0x00),
        '[' | '3' => Some(0x1b),
        '\\' | '4' => Some(0x1c),
        ']' | '5' => Some(0x1d),
        '^' | '6' => Some(0x1e),
        '_' | '/' | '7' => Some(0x1f),
        '?' | '8' => Some(0x7f),
        _ => None,
    }
}

pub const KITTY_FLAG_DISAMBIGUATE: u8 = 1;
pub const KITTY_SUPPORTED_MASK: u8 = KITTY_FLAG_DISAMBIGUATE;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalKeyboardMode {
    pub app_cursor: bool,
    pub kitty_flags: u8,
}

fn parse_prefix_ctrl_char(prefix_spec: &str) -> char {
    let spec = prefix_spec.trim().to_ascii_lowercase();
    if let Some(ch_str) = spec.strip_prefix("ctrl+") {
        let mut chars = ch_str.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            if ctrl_char_byte(ch).is_some() {
                return ch;
            }
        }
    }
    'b'
}

pub fn is_prefix_key(ev: &KeyEvent, prefix_spec: &str) -> bool {
    let target = parse_prefix_ctrl_char(prefix_spec);
    ev.modifiers.contains(KeyModifiers::CONTROL)
        && !ev.modifiers.contains(KeyModifiers::ALT)
        && matches!(ev.code, KeyCode::Char(c) if c.to_ascii_lowercase() == target)
}

pub fn prefix_bytes_with_mode(prefix_spec: &str, mode: TerminalKeyboardMode) -> Vec<u8> {
    let target = parse_prefix_ctrl_char(prefix_spec);
    let ev = KeyEvent::new(KeyCode::Char(target), KeyModifiers::CONTROL);
    encode_key_event_with_mode(&ev, mode)
}

/// Direct (non-prefix) global shortcuts (compatible with classic `herdr` & `~/.config/herdr/config.toml`).
pub fn match_direct_action(ev: &KeyEvent) -> Option<Action> {
    if ev.modifiers == KeyModifiers::ALT {
        match ev.code {
            KeyCode::Left => return Some(Action::PrevTab),
            KeyCode::Right => return Some(Action::NextTab),
            KeyCode::Up => return Some(Action::PrevSpace),
            KeyCode::Down => return Some(Action::NextSpace),
            KeyCode::Char(c @ '1'..='9') => {
                return Some(Action::SelectTab((c as usize) - ('1' as usize)));
            }
            _ => {}
        }
    }
    // Also support Ctrl+\ for quick detach (matching `hc attach` habit)
    if ev.modifiers.contains(KeyModifiers::CONTROL)
        && matches!(ev.code, KeyCode::Char('\\') | KeyCode::Char('\x1c'))
    {
        return Some(Action::Detach);
    }
    None
}

/// Match key pressed right after the prefix key (`Ctrl+b`).
pub fn match_prefix_action(ev: &KeyEvent, prefix_spec: &str) -> Option<Action> {
    if is_prefix_key(ev, prefix_spec) {
        return Some(Action::SendPrefix);
    }
    match ev.code {
        KeyCode::Char('n') | KeyCode::Right => Some(Action::NextTab),
        KeyCode::Char('p') | KeyCode::Left => Some(Action::PrevTab),
        KeyCode::Char(c @ '1'..='9') => Some(Action::SelectTab((c as usize) - ('1' as usize))),
        KeyCode::Char('c') => Some(Action::NewTab),
        KeyCode::Char('x' | 'X') => Some(Action::CloseTab),
        KeyCode::Char(',') => Some(Action::RenameTab),
        KeyCode::Up => Some(Action::PrevSpace),
        KeyCode::Down => Some(Action::NextSpace),
        KeyCode::Char('C' | 's') => Some(Action::NewSpace),
        KeyCode::Char('$' | 'R') => Some(Action::RenameSpace),
        KeyCode::Char('b') => Some(Action::ToggleSidebar),
        KeyCode::Char('w' | 'f') => Some(Action::FuzzyFinder),
        KeyCode::Char('a') => Some(Action::JumpAlertAgent),
        KeyCode::Char('o') => Some(Action::CyclePaneInTab),
        KeyCode::Char('[') => Some(Action::EnterScrollback),
        KeyCode::Char('h' | '?') => Some(Action::ToggleHelp),
        KeyCode::Char('e') => Some(Action::ToggleEink),
        KeyCode::Char('E') => Some(Action::ToggleEinkColor),
        KeyCode::Char('z') => Some(Action::ToggleCompact),
        KeyCode::Char('u') => Some(Action::ToggleBottomBar),
        KeyCode::Char('r') => Some(Action::RedrawScreen),
        KeyCode::Char('v') => Some(Action::OpenBookReader),
        KeyCode::PageUp => Some(Action::PageUp),
        KeyCode::PageDown => Some(Action::PageDown),
        KeyCode::Char('q' | 'd') => Some(Action::Detach),
        _ => None,
    }
}

fn modifier_param(shift: bool, alt: bool, ctrl: bool, super_mod: bool) -> u8 {
    1 + u8::from(shift) + (u8::from(alt) * 2) + (u8::from(ctrl) * 4) + (u8::from(super_mod) * 8)
}

fn special_key_code(code: KeyCode) -> Option<u16> {
    match code {
        KeyCode::Enter => Some(13),
        KeyCode::Tab | KeyCode::BackTab => Some(9),
        KeyCode::Backspace => Some(127),
        KeyCode::Esc => Some(27),
        _ => None,
    }
}

fn kitty_keypad_code(code: KeyCode) -> Option<u32> {
    match code {
        KeyCode::Char(c @ '0'..='9') => Some(57399 + (c as u32 - '0' as u32)),
        KeyCode::Char('.') => Some(57409),
        KeyCode::Char('/') => Some(57410),
        KeyCode::Char('*') => Some(57411),
        KeyCode::Char('-') => Some(57412),
        KeyCode::Char('+') => Some(57413),
        KeyCode::Enter => Some(57414),
        KeyCode::Char('=') => Some(57415),
        KeyCode::Char(',') => Some(57416),
        KeyCode::Left => Some(57417),
        KeyCode::Right => Some(57418),
        KeyCode::Up => Some(57419),
        KeyCode::Down => Some(57420),
        KeyCode::PageUp => Some(57421),
        KeyCode::PageDown => Some(57422),
        KeyCode::Home => Some(57423),
        KeyCode::End => Some(57424),
        KeyCode::Insert => Some(57425),
        KeyCode::Delete => Some(57426),
        KeyCode::KeypadBegin => Some(57427),
        _ => None,
    }
}

fn kitty_extra_functional_code(code: KeyCode) -> Option<u32> {
    match code {
        KeyCode::F(n @ 13..=35) => Some(57376 + u32::from(n - 13)),
        KeyCode::PrintScreen => Some(57361),
        KeyCode::Pause => Some(57362),
        KeyCode::Menu => Some(57363),
        KeyCode::KeypadBegin => Some(57427),
        _ => None,
    }
}

/// Encode a `crossterm` `KeyEvent` into standard xterm/VT bytes for the active PTY.
#[cfg(test)]
pub fn encode_key_event(ev: &KeyEvent, app_cursor: bool) -> Vec<u8> {
    encode_key_event_with_mode(
        ev,
        TerminalKeyboardMode {
            app_cursor,
            ..Default::default()
        },
    )
}

/// Encode a `crossterm` `KeyEvent` honoring the child PTY's negotiated Kitty keyboard mode.
pub fn encode_key_event_with_mode(ev: &KeyEvent, mode: TerminalKeyboardMode) -> Vec<u8> {
    let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
    let alt = ev.modifiers.contains(KeyModifiers::ALT);
    let shift = ev.modifiers.contains(KeyModifiers::SHIFT);
    let super_mod = ev.modifiers.contains(KeyModifiers::SUPER);
    let xterm_mod = modifier_param(shift, alt, ctrl, super_mod);
    let kitty_disambiguate = (mode.kitty_flags & KITTY_FLAG_DISAMBIGUATE) != 0;

    let encode_kitty_u = |code: u32| -> Vec<u8> {
        if xterm_mod > 1 {
            format!("\x1b[{code};{xterm_mod}u").into_bytes()
        } else {
            format!("\x1b[{code}u").into_bytes()
        }
    };

    if kitty_disambiguate {
        if ev.state.contains(KeyEventState::KEYPAD) {
            if let Some(code) = kitty_keypad_code(ev.code) {
                return encode_kitty_u(code);
            }
        }
        if let Some(code) = kitty_extra_functional_code(ev.code) {
            return encode_kitty_u(code);
        }
    }

    let encode_cursor_key = |final_char: char| -> Vec<u8> {
        if xterm_mod > 1 {
            format!("\x1b[1;{xterm_mod}{final_char}").into_bytes()
        } else if kitty_disambiguate || !mode.app_cursor {
            format!("\x1b[{final_char}").into_bytes()
        } else {
            format!("\x1bO{final_char}").into_bytes()
        }
    };

    let encode_tilde_key = |code: u8| -> Vec<u8> {
        if xterm_mod > 1 {
            format!("\x1b[{code};{xterm_mod}~").into_bytes()
        } else {
            format!("\x1b[{code}~").into_bytes()
        }
    };

    match ev.code {
        KeyCode::Up => return encode_cursor_key('A'),
        KeyCode::Down => return encode_cursor_key('B'),
        KeyCode::Right => return encode_cursor_key('C'),
        KeyCode::Left => return encode_cursor_key('D'),
        KeyCode::Home => return encode_cursor_key('H'),
        KeyCode::End => return encode_cursor_key('F'),
        KeyCode::Insert => return encode_tilde_key(2),
        KeyCode::Delete => return encode_tilde_key(3),
        KeyCode::PageUp => return encode_tilde_key(5),
        KeyCode::PageDown => return encode_tilde_key(6),
        KeyCode::F(n) => {
            if kitty_disambiguate && n == 3 {
                return encode_tilde_key(13);
            }
            let ss3_char = match n {
                1 => Some('P'),
                2 => Some('Q'),
                3 => Some('R'),
                4 => Some('S'),
                _ => None,
            };
            if let Some(ch) = ss3_char {
                return if xterm_mod > 1 {
                    format!("\x1b[1;{xterm_mod}{ch}").into_bytes()
                } else if kitty_disambiguate {
                    format!("\x1b[{ch}").into_bytes()
                } else {
                    format!("\x1bO{ch}").into_bytes()
                };
            }
            let tilde_code = match n {
                5 => Some(15),
                6 => Some(17),
                7 => Some(18),
                8 => Some(19),
                9 => Some(20),
                10 => Some(21),
                11 => Some(23),
                12 => Some(24),
                _ => None,
            };
            return tilde_code.map_or_else(Vec::new, encode_tilde_key);
        }
        _ => {}
    }

    if let Some(special_code) = special_key_code(ev.code) {
        if ev.code == KeyCode::Esc {
            if kitty_disambiguate {
                return if xterm_mod > 1 {
                    format!("\x1b[27;{xterm_mod}u").into_bytes()
                } else {
                    b"\x1b[27u".to_vec()
                };
            }
            return if alt { vec![0x1b, 0x1b] } else { vec![0x1b] };
        }
        let effective_shift = shift || matches!(ev.code, KeyCode::BackTab);
        let effective_mod = modifier_param(effective_shift, alt, ctrl, super_mod);
        let is_shift_only_tab = matches!(ev.code, KeyCode::Tab | KeyCode::BackTab)
            && effective_shift
            && !alt
            && !ctrl
            && !super_mod;
        if effective_mod > 1 && kitty_disambiguate {
            return if is_shift_only_tab {
                b"\x1b[Z".to_vec()
            } else {
                format!("\x1b[{special_code};{effective_mod}u").into_bytes()
            };
        }
        let mut out = Vec::new();
        if alt {
            out.push(0x1b);
        }
        match ev.code {
            KeyCode::Enter => out.push(b'\r'),
            KeyCode::Backspace => out.push(if ctrl { 0x17 } else { 0x7f }),
            KeyCode::Tab => {
                if effective_shift {
                    out.extend_from_slice(b"\x1b[Z");
                } else {
                    out.push(b'\t');
                }
            }
            KeyCode::BackTab => out.extend_from_slice(b"\x1b[Z"),
            _ => {}
        }
        return out;
    }

    let mut out = Vec::new();
    if let KeyCode::Char(c) = ev.code {
        let has_non_shift = ctrl || alt || super_mod;
        if kitty_disambiguate && has_non_shift {
            let (base, effective_shift) = if c.is_ascii_uppercase() {
                (c.to_ascii_lowercase(), true)
            } else {
                (c, shift)
            };
            let effective_mod = modifier_param(effective_shift, alt, ctrl, super_mod);
            return format!("\x1b[{};{}u", base as u32, effective_mod).into_bytes();
        }
        if alt {
            out.push(0x1b);
        }
        if ctrl {
            if let Some(b) = ctrl_char_byte(c) {
                out.push(b);
                return out;
            }
        }
        let legacy_char = if shift && !ctrl && c.is_ascii_lowercase() {
            c.to_ascii_uppercase()
        } else {
            c
        };
        let mut buf = [0u8; 4];
        out.extend_from_slice(legacy_char.encode_utf8(&mut buf).as_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_and_direct_shortcuts_match_classic_herdr() {
        let ctrl_b = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL);
        assert!(is_prefix_key(&ctrl_b, "ctrl+b"));

        let alt_right = KeyEvent::new(KeyCode::Right, KeyModifiers::ALT);
        assert_eq!(match_direct_action(&alt_right), Some(Action::NextTab));

        let alt_up = KeyEvent::new(KeyCode::Up, KeyModifiers::ALT);
        assert_eq!(match_direct_action(&alt_up), Some(Action::PrevSpace));

        let n_key = KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE);
        assert_eq!(match_prefix_action(&n_key, "ctrl+b"), Some(Action::NextTab));

        let b_key = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE);
        assert_eq!(
            match_prefix_action(&b_key, "ctrl+b"),
            Some(Action::ToggleSidebar)
        );
    }

    #[test]
    fn encode_key_event_preserves_combined_modifiers() {
        let ctrl_shift_left =
            KeyEvent::new(KeyCode::Left, KeyModifiers::CONTROL | KeyModifiers::SHIFT);
        assert_eq!(encode_key_event(&ctrl_shift_left, false), b"\x1b[1;6D");
        assert_eq!(encode_key_event(&ctrl_shift_left, true), b"\x1b[1;6D");

        let alt_shift_right =
            KeyEvent::new(KeyCode::Right, KeyModifiers::ALT | KeyModifiers::SHIFT);
        assert_eq!(encode_key_event(&alt_shift_right, false), b"\x1b[1;4C");

        let plain_up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        assert_eq!(encode_key_event(&plain_up, false), b"\x1b[A");
        assert_eq!(encode_key_event(&plain_up, true), b"\x1bOA");

        let ctrl_delete = KeyEvent::new(KeyCode::Delete, KeyModifiers::CONTROL);
        assert_eq!(encode_key_event(&ctrl_delete, false), b"\x1b[3;5~");
    }

    #[test]
    fn file_config_parses_allow_nested_flag() {
        let default_cfg: FileConfig = toml::from_str("").unwrap();
        assert_eq!(default_cfg.ui.allow_nested, None);
        assert_eq!(default_cfg.ui.eink, None);
        assert_eq!(default_cfg.ui.eink_color, None);
        assert_eq!(default_cfg.ui.eink_interval_ms, None);
        assert_eq!(default_cfg.ui.compact, None);

        let nested_cfg: FileConfig = toml::from_str("[ui]\nallow_nested = true\n").unwrap();
        assert_eq!(nested_cfg.ui.allow_nested, Some(true));

        let eink_cfg: FileConfig = toml::from_str(
            "[ui]\neink = true\neink_color = true\neink_interval_ms = 300\ncompact = true\n",
        )
        .unwrap();
        assert_eq!(eink_cfg.ui.eink, Some(true));
        assert_eq!(eink_cfg.ui.eink_color, Some(true));
        assert_eq!(eink_cfg.ui.eink_interval_ms, Some(300));
        assert_eq!(eink_cfg.ui.compact, Some(true));
    }

    #[test]
    fn eink_and_page_prefix_shortcuts_match_without_breaking_rename_space() {
        let e_key = KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE);
        assert_eq!(
            match_prefix_action(&e_key, "ctrl+b"),
            Some(Action::ToggleEink)
        );

        let e_upper = KeyEvent::new(KeyCode::Char('E'), KeyModifiers::SHIFT);
        assert_eq!(
            match_prefix_action(&e_upper, "ctrl+b"),
            Some(Action::ToggleEinkColor)
        );

        let r_lower = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE);
        assert_eq!(
            match_prefix_action(&r_lower, "ctrl+b"),
            Some(Action::RedrawScreen)
        );

        let r_upper = KeyEvent::new(KeyCode::Char('R'), KeyModifiers::SHIFT);
        assert_eq!(
            match_prefix_action(&r_upper, "ctrl+b"),
            Some(Action::RenameSpace)
        );

        let pg_up = KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE);
        assert_eq!(match_prefix_action(&pg_up, "ctrl+b"), Some(Action::PageUp));

        let pg_dn = KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE);
        assert_eq!(
            match_prefix_action(&pg_dn, "ctrl+b"),
            Some(Action::PageDown)
        );

        let v_key = KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE);
        assert_eq!(
            match_prefix_action(&v_key, "ctrl+b"),
            Some(Action::OpenBookReader)
        );

        let b_upper = KeyEvent::new(KeyCode::Char('B'), KeyModifiers::SHIFT);
        assert_eq!(match_prefix_action(&b_upper, "ctrl+b"), None);

        let b_lower = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::NONE);
        assert_eq!(
            match_prefix_action(&b_lower, "ctrl+b"),
            Some(Action::ToggleSidebar)
        );

        let z_lower = KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE);
        assert_eq!(
            match_prefix_action(&z_lower, "ctrl+b"),
            Some(Action::ToggleCompact)
        );

        let u_lower = KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE);
        assert_eq!(
            match_prefix_action(&u_lower, "ctrl+b"),
            Some(Action::ToggleBottomBar)
        );

        let h_lower = KeyEvent::new(KeyCode::Char('h'), KeyModifiers::NONE);
        assert_eq!(
            match_prefix_action(&h_lower, "ctrl+b"),
            Some(Action::ToggleHelp)
        );

        let qmark = KeyEvent::new(KeyCode::Char('?'), KeyModifiers::NONE);
        assert_eq!(
            match_prefix_action(&qmark, "ctrl+b"),
            Some(Action::ToggleHelp)
        );

        let h_upper = KeyEvent::new(KeyCode::Char('H'), KeyModifiers::SHIFT);
        assert_eq!(match_prefix_action(&h_upper, "ctrl+b"), None);
    }

    #[test]
    fn legacy_ctrl_digit_aliases_emit_c0_control_bytes() {
        for (ch, expected) in [
            ('2', 0x00),
            ('3', 0x1b),
            ('4', 0x1c),
            ('5', 0x1d),
            ('6', 0x1e),
            ('7', 0x1f),
            ('8', 0x7f),
            ('/', 0x1f),
        ] {
            let ev = KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL);
            assert_eq!(encode_key_event(&ev, false), vec![expected]);
        }
    }

    #[test]
    fn encode_key_event_with_mode_supports_kitty_and_modify_other_keys() {
        let kitty1 = TerminalKeyboardMode {
            app_cursor: true,
            kitty_flags: KITTY_FLAG_DISAMBIGUATE,
        };
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL),
                kitty1,
            ),
            b"\x1b[47;5u"
        );
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(
                    KeyCode::Char('/'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                kitty1,
            ),
            b"\x1b[47;6u"
        );
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::Char('7'), KeyModifiers::CONTROL),
                kitty1,
            ),
            b"\x1b[55;5u"
        );
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(
                    KeyCode::Char('6'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                kitty1,
            ),
            b"\x1b[54;6u"
        );
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(
                    KeyCode::Char('A'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                kitty1,
            ),
            b"\x1b[97;6u"
        );
        // Non-US layout unshifted punctuation (e.g. AZERTY '&' with Ctrl+Shift) preserves code point 38
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(
                    KeyCode::Char('&'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                kitty1,
            ),
            b"\x1b[38;6u"
        );
        assert_eq!(
            encode_key_event_with_mode(&KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), kitty1),
            b"\x1b[27u"
        );
        assert_eq!(
            encode_key_event_with_mode(&KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT), kitty1),
            b"\x1b[13;2u"
        );
        assert_eq!(
            encode_key_event_with_mode(&KeyEvent::new(KeyCode::Tab, KeyModifiers::ALT), kitty1),
            b"\x1b[9;3u"
        );
        assert_eq!(
            encode_key_event_with_mode(&KeyEvent::new(KeyCode::Up, KeyModifiers::NONE), kitty1),
            b"\x1b[A"
        );
        assert_eq!(
            encode_key_event_with_mode(&KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE), kitty1),
            b"\x1b[P"
        );
        assert_eq!(
            encode_key_event_with_mode(&KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE), kitty1),
            b"\x1b[13~"
        );
        assert_eq!(
            encode_key_event_with_mode(&KeyEvent::new(KeyCode::F(3), KeyModifiers::SHIFT), kitty1),
            b"\x1b[13;2~"
        );
        assert_eq!(
            encode_key_event_with_mode(&KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT), kitty1),
            b"\x1b[Z"
        );

        // Alt+Shift+A arriving natively as Char('A')+ALT (legacy outer) or Char('a')+ALT|SHIFT (disambiguated outer)
        let legacy = TerminalKeyboardMode::default();
        for ev in [
            KeyEvent::new(KeyCode::Char('A'), KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT | KeyModifiers::SHIFT),
        ] {
            assert_eq!(encode_key_event_with_mode(&ev, legacy), b"\x1bA");
            assert_eq!(encode_key_event_with_mode(&ev, kitty1), b"\x1b[97;4u");
        }
        // Native legacy outer Alt+Shift+/ (e.g. ESC ?) preserves shifted punctuation
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::Char('?'), KeyModifiers::ALT),
                legacy
            ),
            b"\x1b?"
        );

        // Ctrl+Shift+A arriving as Char('A')+CONTROL
        let ctrl_shift_a = KeyEvent::new(KeyCode::Char('A'), KeyModifiers::CONTROL);
        assert_eq!(
            encode_key_event_with_mode(&ctrl_shift_a, kitty1),
            b"\x1b[97;6u"
        );

        // Mode-aware prefix forwarding for ctrl+b and ctrl+/
        assert_eq!(prefix_bytes_with_mode("ctrl+b", legacy), b"\x02");
        assert_eq!(prefix_bytes_with_mode("ctrl+b", kitty1), b"\x1b[98;5u");
        assert_eq!(prefix_bytes_with_mode("ctrl+/", legacy), b"\x1f");
        assert_eq!(prefix_bytes_with_mode("ctrl+/", kitty1), b"\x1b[47;5u");

        // Keypad and extended functional keys preserve dedicated Kitty codes under disambiguation
        let keypad_enter = KeyEvent::new_with_kind_and_state(
            KeyCode::Enter,
            KeyModifiers::NONE,
            crossterm::event::KeyEventKind::Press,
            KeyEventState::KEYPAD,
        );
        assert_eq!(
            encode_key_event_with_mode(&keypad_enter, kitty1),
            b"\x1b[57414u"
        );
        assert_eq!(encode_key_event_with_mode(&keypad_enter, legacy), b"\r");
        let shift_keypad_enter = KeyEvent::new_with_kind_and_state(
            KeyCode::Enter,
            KeyModifiers::SHIFT,
            crossterm::event::KeyEventKind::Press,
            KeyEventState::KEYPAD,
        );
        assert_eq!(
            encode_key_event_with_mode(&shift_keypad_enter, kitty1),
            b"\x1b[57414;2u"
        );
        let keypad_left = KeyEvent::new_with_kind_and_state(
            KeyCode::Left,
            KeyModifiers::NONE,
            crossterm::event::KeyEventKind::Press,
            KeyEventState::KEYPAD,
        );
        assert_eq!(
            encode_key_event_with_mode(&keypad_left, kitty1),
            b"\x1b[57417u"
        );
        let ctrl_keypad_left = KeyEvent::new_with_kind_and_state(
            KeyCode::Left,
            KeyModifiers::CONTROL,
            crossterm::event::KeyEventKind::Press,
            KeyEventState::KEYPAD,
        );
        assert_eq!(
            encode_key_event_with_mode(&ctrl_keypad_left, kitty1),
            b"\x1b[57417;5u"
        );
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::KeypadBegin, KeyModifiers::NONE),
                kitty1,
            ),
            b"\x1b[57427u"
        );
        let ctrl_keypad_5 = KeyEvent::new_with_kind_and_state(
            KeyCode::Char('5'),
            KeyModifiers::CONTROL,
            crossterm::event::KeyEventKind::Press,
            KeyEventState::KEYPAD,
        );
        assert_eq!(
            encode_key_event_with_mode(&ctrl_keypad_5, kitty1),
            b"\x1b[57404;5u"
        );
        let ctrl_keypad_slash = KeyEvent::new_with_kind_and_state(
            KeyCode::Char('/'),
            KeyModifiers::CONTROL,
            crossterm::event::KeyEventKind::Press,
            KeyEventState::KEYPAD,
        );
        assert_eq!(
            encode_key_event_with_mode(&ctrl_keypad_slash, kitty1),
            b"\x1b[57410;5u"
        );
        assert_eq!(
            encode_key_event_with_mode(&KeyEvent::new(KeyCode::F(13), KeyModifiers::NONE), kitty1),
            b"\x1b[57376u"
        );
    }

    #[test]
    fn upsert_ui_bool_preserves_comments_unknown_keys_and_handles_toml_forms() {
        // 1. Empty config creates clean [ui] table
        assert_eq!(
            upsert_ui_bool_in_toml("", "bottom_bar", false).unwrap(),
            "[ui]\nbottom_bar = false\n"
        );

        // 2. Existing [ui] with comments, inline comments, unknown keys, and other tables
        let src = "\
# Global comment
[keys]
prefix = \"ctrl+a\"

[ui]
# keep this comment
eink = true
  bottom_bar = true   # user note
custom_extra = 42

[quota]
claude_5h_messages = 100
";
        let updated = upsert_ui_bool_in_toml(src, "bottom_bar", false).unwrap();
        assert!(updated.contains("# Global comment"));
        assert!(updated.contains("prefix = \"ctrl+a\""));
        assert!(updated.contains("# keep this comment"));
        assert!(updated.contains("  bottom_bar = false   # user note"));
        assert!(updated.contains("custom_extra = 42"));
        assert!(updated.contains("claude_5h_messages = 100"));
        let parsed: FileConfig = toml::from_str(&updated).unwrap();
        assert_eq!(parsed.ui.bottom_bar, Some(false));
        assert_eq!(parsed.ui.eink, Some(true));
        assert_eq!(parsed.keys.prefix.as_deref(), Some("ctrl+a"));

        // 3. Insert into [ui] that only has a commented-out bottom_bar line
        let with_commented = "\
[ui]
eink = false
# bottom_bar = true

[keys]
prefix = \"ctrl+b\"
";
        let inserted = upsert_ui_bool_in_toml(with_commented, "bottom_bar", false).unwrap();
        assert!(inserted.contains("# bottom_bar = true"));
        assert!(inserted.contains("\nbottom_bar = false\n\n[keys]"));
        assert_eq!(
            toml::from_str::<FileConfig>(&inserted)
                .unwrap()
                .ui
                .bottom_bar,
            Some(false)
        );

        // 4. Dotted root key updated in-place
        let dotted = "ui.bottom_bar = true # inline\n";
        let dotted_upd = upsert_ui_bool_in_toml(dotted, "bottom_bar", false).unwrap();
        assert_eq!(dotted_upd, "ui.bottom_bar = false # inline\n");

        // 5. Inline table (update + insert) and implicit dotted table preserve comments in-place
        let inline = "# top note\nui = { eink = true, bottom_bar = true } # inline note\n";
        let inline_upd = upsert_ui_bool_in_toml(inline, "bottom_bar", false).unwrap();
        assert_eq!(
            inline_upd,
            "# top note\nui = { eink = true, bottom_bar = false } # inline note\n"
        );
        let inline_cfg: FileConfig = toml::from_str(&inline_upd).unwrap();
        assert_eq!(inline_cfg.ui.eink, Some(true));
        assert_eq!(inline_cfg.ui.bottom_bar, Some(false));

        let inline_insert = "# keep header\nui = { eink = true } # keep tail\n";
        let inline_ins_upd = upsert_ui_bool_in_toml(inline_insert, "bottom_bar", false).unwrap();
        assert_eq!(
            inline_ins_upd,
            "# keep header\nui = { eink = true, bottom_bar = false } # keep tail\n"
        );
        let inline_empty = "# empty inline\nui = {} # note\n";
        assert_eq!(
            upsert_ui_bool_in_toml(inline_empty, "bottom_bar", false).unwrap(),
            "# empty inline\nui = { bottom_bar = false } # note\n"
        );

        let implicit = "# keep dotted note\nui.eink = true # eink comment\n";
        let implicit_upd = upsert_ui_bool_in_toml(implicit, "bottom_bar", false).unwrap();
        assert_eq!(
            implicit_upd,
            "# keep dotted note\nui.eink = true # eink comment\nui.bottom_bar = false\n"
        );
        let implicit_cfg: FileConfig = toml::from_str(&implicit_upd).unwrap();
        assert_eq!(implicit_cfg.ui.eink, Some(true));
        assert_eq!(implicit_cfg.ui.bottom_bar, Some(false));

        // 6. Multiline strings containing fake [ui] / bottom_bar lines are ignored
        let multiline = "\
[notes]
text = \"\"\"
[ui]
bottom_bar = true
\"\"\"
";
        let ml_upd = upsert_ui_bool_in_toml(multiline, "bottom_bar", false).unwrap();
        assert!(ml_upd.contains("text = \"\"\"\n[ui]\nbottom_bar = true\n\"\"\""));
        assert_eq!(
            toml::from_str::<FileConfig>(&ml_upd).unwrap().ui.bottom_bar,
            Some(false)
        );

        // 7. Invalid TOML is refused so broken user files are never clobbered
        assert!(upsert_ui_bool_in_toml("[ui\nbroken =", "bottom_bar", false).is_err());
    }

    #[test]
    fn save_bottom_bar_in_dir_persists_seeds_from_legacy_and_preserves_symlinks() {
        let base = std::env::temp_dir().join(format!(
            "herdr-tui-cfg-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&base);

        // 1. Fresh directory: creates herdr-tui/config.toml and round-trips false -> true
        let fresh = base.join("fresh");
        FileConfig::save_bottom_bar_in_dir(&fresh, false).unwrap();
        assert_eq!(FileConfig::load_from_dir(&fresh).ui.bottom_bar, Some(false));
        FileConfig::save_bottom_bar_in_dir(&fresh, true).unwrap();
        assert_eq!(FileConfig::load_from_dir(&fresh).ui.bottom_bar, Some(true));

        // 2. Legacy herdr/config.toml present: seeds herdr-tui/config.toml without mutating legacy
        let legacy_dir = base.join("legacy");
        let legacy_file = legacy_dir.join("herdr/config.toml");
        std::fs::create_dir_all(legacy_file.parent().unwrap()).unwrap();
        let legacy_src = "# classic config\n[keys]\nprefix = \"ctrl+a\"\n";
        std::fs::write(&legacy_file, legacy_src).unwrap();

        FileConfig::save_bottom_bar_in_dir(&legacy_dir, false).unwrap();
        let loaded = FileConfig::load_from_dir(&legacy_dir);
        assert_eq!(loaded.keys.prefix.as_deref(), Some("ctrl+a"));
        assert_eq!(loaded.ui.bottom_bar, Some(false));
        assert_eq!(std::fs::read_to_string(&legacy_file).unwrap(), legacy_src);

        // 3. Corrupt primary config.toml returns error and is NOT overwritten
        let broken_dir = base.join("broken");
        let broken_file = broken_dir.join("herdr-tui/config.toml");
        std::fs::create_dir_all(broken_file.parent().unwrap()).unwrap();
        std::fs::write(&broken_file, "[ui\nbroken =").unwrap();
        assert!(FileConfig::save_bottom_bar_in_dir(&broken_dir, false).is_err());
        assert_eq!(
            std::fs::read_to_string(&broken_file).unwrap(),
            "[ui\nbroken ="
        );

        // 4. Writable symlink is preserved while canonical target is updated atomically
        #[cfg(unix)]
        {
            let sym_dir = base.join("sym");
            let dotfiles = base.join("dotfiles");
            std::fs::create_dir_all(sym_dir.join("herdr-tui")).unwrap();
            std::fs::create_dir_all(&dotfiles).unwrap();
            let real_cfg = dotfiles.join("config.toml");
            std::fs::write(&real_cfg, "[ui]\nbottom_bar = true\n").unwrap();
            let link_cfg = sym_dir.join("herdr-tui/config.toml");
            std::os::unix::fs::symlink(&real_cfg, &link_cfg).unwrap();

            FileConfig::save_bottom_bar_in_dir(&sym_dir, false).unwrap();
            assert!(std::fs::symlink_metadata(&link_cfg)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(
                FileConfig::load_from_dir(&sym_dir).ui.bottom_bar,
                Some(false)
            );
            assert!(std::fs::read_to_string(&real_cfg)
                .unwrap()
                .contains("bottom_bar = false"));
        }

        let _ = std::fs::remove_dir_all(&base);
    }
}
