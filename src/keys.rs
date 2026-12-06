//! Keybinding configuration (compatible with classic `herdr`) and VT key encoder.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::Deserialize;
use std::path::PathBuf;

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
}

#[derive(Clone, Debug, Deserialize, Default)]
pub struct KeysFileConfig {
    pub prefix: Option<String>,
}

impl FileConfig {
    pub fn load() -> Self {
        let mut paths = Vec::new();
        if let Some(cfg_dir) = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        {
            paths.push(cfg_dir.join("herdr-tui/config.toml"));
            paths.push(cfg_dir.join("herdr/config.toml"));
        }
        for p in paths {
            if let Ok(text) = std::fs::read_to_string(&p) {
                if let Ok(cfg) = toml::from_str::<FileConfig>(&text) {
                    return cfg;
                }
            }
        }
        Self::default()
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
pub const KITTY_FLAG_REPORT_ALTERNATE_KEYS: u8 = 4;
pub const KITTY_SUPPORTED_MASK: u8 = KITTY_FLAG_DISAMBIGUATE | KITTY_FLAG_REPORT_ALTERNATE_KEYS;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalKeyboardMode {
    pub app_cursor: bool,
    pub kitty_flags: u8,
    pub modify_other_keys: u8,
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
        KeyCode::Char('?') => Some(Action::ToggleHelp),
        KeyCode::Char('e') => Some(Action::ToggleEink),
        KeyCode::Char('E') => Some(Action::ToggleEinkColor),
        KeyCode::Char('z') => Some(Action::ToggleCompact),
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

/// Encode a `crossterm` `KeyEvent` honoring the child PTY's negotiated Kitty / `modifyOtherKeys` mode.
pub fn encode_key_event_with_mode(ev: &KeyEvent, mode: TerminalKeyboardMode) -> Vec<u8> {
    let ctrl = ev.modifiers.contains(KeyModifiers::CONTROL);
    let alt = ev.modifiers.contains(KeyModifiers::ALT);
    let shift = ev.modifiers.contains(KeyModifiers::SHIFT);
    let super_mod = ev.modifiers.contains(KeyModifiers::SUPER);
    let xterm_mod = modifier_param(shift, alt, ctrl, super_mod);
    let kitty_disambiguate = (mode.kitty_flags & KITTY_FLAG_DISAMBIGUATE) != 0;
    let kitty_alt_keys = (mode.kitty_flags & KITTY_FLAG_REPORT_ALTERNATE_KEYS) != 0;
    let mok = mode.modify_other_keys;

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
            if mok >= 1 && xterm_mod > 1 {
                return format!("\x1b[27;{xterm_mod};27~").into_bytes();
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
        if effective_mod > 1 {
            if kitty_disambiguate {
                return if is_shift_only_tab {
                    b"\x1b[Z".to_vec()
                } else {
                    format!("\x1b[{special_code};{effective_mod}u").into_bytes()
                };
            }
            if mok >= 2 || (mok == 1 && !is_shift_only_tab) {
                return format!("\x1b[27;{effective_mod};{special_code}~").into_bytes();
            }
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
            let (base, effective_shift, shifted) = if c.is_ascii_uppercase() {
                (c.to_ascii_lowercase(), true, Some(c))
            } else {
                (c, shift, None)
            };
            let effective_mod = modifier_param(effective_shift, alt, ctrl, super_mod);
            if kitty_alt_keys {
                if let Some(alt_ch) = shifted.filter(|&s| s != base) {
                    return format!("\x1b[{}:{};{}u", base as u32, alt_ch as u32, effective_mod)
                        .into_bytes();
                }
            }
            return format!("\x1b[{};{}u", base as u32, effective_mod).into_bytes();
        }
        let effective_shift = shift || c.is_ascii_uppercase();
        let mok_mod = modifier_param(effective_shift, alt, ctrl, super_mod);
        let mok_char = if shift && c.is_ascii_lowercase() {
            c.to_ascii_uppercase()
        } else {
            c
        };
        let ctrl_legacy_mok1_exempt = ctrl
            && !alt
            && !effective_shift
            && !super_mod
            && (c.is_ascii_lowercase()
                || matches!(
                    c,
                    ' ' | '@' | '[' | '\\' | ']' | '^' | '_' | '2' | '3' | '4' | '5' | '6' | '8'
                ));
        let mok_applies = (mok >= 2 && ((shift && c == ' ') || has_non_shift))
            || (mok == 1 && has_non_shift && !ctrl_legacy_mok1_exempt);
        if !kitty_disambiguate && mok_applies {
            return format!("\x1b[27;{};{}~", mok_mod, mok_char as u32).into_bytes();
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
            modify_other_keys: 0,
        };
        let kitty5 = TerminalKeyboardMode {
            app_cursor: false,
            kitty_flags: KITTY_FLAG_DISAMBIGUATE | KITTY_FLAG_REPORT_ALTERNATE_KEYS,
            modify_other_keys: 0,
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
        // Omit alternate key for shifted digits/punctuation rather than guessing from a US layout table
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(
                    KeyCode::Char('6'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                kitty5,
            ),
            b"\x1b[54;6u"
        );
        // Preserve genuinely reported shifted uppercase letter as alternate key when Kitty flag 4 is active
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(
                    KeyCode::Char('A'),
                    KeyModifiers::CONTROL | KeyModifiers::SHIFT
                ),
                kitty5,
            ),
            b"\x1b[97:65;6u"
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
                kitty5,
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

        let mok2 = TerminalKeyboardMode {
            app_cursor: false,
            kitty_flags: 0,
            modify_other_keys: 2,
        };
        let mok1 = TerminalKeyboardMode {
            app_cursor: false,
            kitty_flags: 0,
            modify_other_keys: 1,
        };
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL),
                mok2,
            ),
            b"\x1b[27;5;47~"
        );
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::Char(' '), KeyModifiers::SHIFT),
                mok2,
            ),
            b"\x1b[27;2;32~"
        );
        assert_eq!(
            encode_key_event_with_mode(&KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT), mok2),
            b"\x1b[27;2;9~"
        );
        assert_eq!(
            encode_key_event_with_mode(&KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT), mok1),
            b"\x1b[Z"
        );
        assert_eq!(
            encode_key_event_with_mode(&KeyEvent::new(KeyCode::Tab, KeyModifiers::ALT), mok1),
            b"\x1b[27;3;9~"
        );
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
                mok1,
            ),
            b"\x00"
        );
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::Char('3'), KeyModifiers::CONTROL),
                mok1,
            ),
            b"\x1b"
        );
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::Char('/'), KeyModifiers::CONTROL),
                mok1,
            ),
            b"\x1b[27;5;47~"
        );
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
                mok1,
            ),
            b"\x01"
        );
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL),
                mok2,
            ),
            b"\x1b[27;5;97~"
        );
        // Plain shifted letter under modifyOtherKeys=2 emits literal character while Shift+Space uses CSI 27
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT),
                mok2,
            ),
            b"A"
        );
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::Char(' '), KeyModifiers::SHIFT),
                mok2,
            ),
            b"\x1b[27;2;32~"
        );

        // Alt+Shift+A arriving with REPORT_ALTERNATE_KEYS (Char('A')+ALT) or DISAMBIGUATE-only (Char('a')+ALT|SHIFT)
        let legacy = TerminalKeyboardMode::default();
        for ev in [
            KeyEvent::new(KeyCode::Char('A'), KeyModifiers::ALT),
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT | KeyModifiers::SHIFT),
        ] {
            assert_eq!(encode_key_event_with_mode(&ev, legacy), b"\x1bA");
            assert_eq!(encode_key_event_with_mode(&ev, kitty1), b"\x1b[97;4u");
            assert_eq!(encode_key_event_with_mode(&ev, mok1), b"\x1b[27;4;65~");
            assert_eq!(encode_key_event_with_mode(&ev, mok2), b"\x1b[27;4;65~");
        }
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::Char('A'), KeyModifiers::ALT),
                kitty5
            ),
            b"\x1b[97:65;4u"
        );
        assert_eq!(
            encode_key_event_with_mode(
                &KeyEvent::new(KeyCode::Char('a'), KeyModifiers::ALT | KeyModifiers::SHIFT),
                kitty5,
            ),
            b"\x1b[97;4u"
        );

        // Ctrl+Shift+A arriving as Char('A')+CONTROL from REPORT_ALTERNATE_KEYS
        let ctrl_shift_a = KeyEvent::new(KeyCode::Char('A'), KeyModifiers::CONTROL);
        assert_eq!(
            encode_key_event_with_mode(&ctrl_shift_a, kitty1),
            b"\x1b[97;6u"
        );
        assert_eq!(
            encode_key_event_with_mode(&ctrl_shift_a, kitty5),
            b"\x1b[97:65;6u"
        );
        assert_eq!(
            encode_key_event_with_mode(&ctrl_shift_a, mok1),
            b"\x1b[27;6;65~"
        );
        assert_eq!(
            encode_key_event_with_mode(&ctrl_shift_a, mok2),
            b"\x1b[27;6;65~"
        );

        // Mode-aware prefix forwarding for ctrl+b and ctrl+/
        assert_eq!(prefix_bytes_with_mode("ctrl+b", legacy), b"\x02");
        assert_eq!(prefix_bytes_with_mode("ctrl+b", kitty1), b"\x1b[98;5u");
        assert_eq!(prefix_bytes_with_mode("ctrl+b", mok1), b"\x02");
        assert_eq!(prefix_bytes_with_mode("ctrl+b", mok2), b"\x1b[27;5;98~");
        assert_eq!(prefix_bytes_with_mode("ctrl+/", legacy), b"\x1f");
        assert_eq!(prefix_bytes_with_mode("ctrl+/", kitty1), b"\x1b[47;5u");
        assert_eq!(prefix_bytes_with_mode("ctrl+/", mok1), b"\x1b[27;5;47~");
    }
}
