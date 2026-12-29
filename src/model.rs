//! Shared Space/Tab document (`doc("herdr-app")`) and live terminal state model.
//! Bidirectionally compatible with official Herdr Desktop & Android clients.

use crate::core::CoreClient;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::hash::{BuildHasher, Hasher};

const DOC_CAS_MAX_ATTEMPTS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AgentState {
    None = 0,
    Idle = 1,
    Working = 2,
    Done = 3,
    Blocked = 4,
}

impl AgentState {
    pub fn symbol(self) -> &'static str {
        match self {
            AgentState::Blocked => "◉",
            AgentState::Working => "●",
            AgentState::Done => "✓",
            AgentState::Idle => "○",
            AgentState::None => "·",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AgentState::Blocked => "blocked",
            AgentState::Working => "working",
            AgentState::Done => "done",
            AgentState::Idle => "idle",
            AgentState::None => "shell",
        }
    }
}

#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub struct TerminalInfo {
    pub address: String,
    pub name: Option<String>,
    pub state: String,
    pub cwd: String,
    pub fg_cwd: Option<String>,
    pub fg_name: Option<String>,
    pub fg_argv: Vec<String>,
    pub fg_pid: Option<u32>,
    pub title: String,
    pub status_word: Option<String>,
    pub status_app: Option<String>,
    pub status_title: Option<String>,
    pub status_msg: Option<String>,
    pub status_ms: Option<u64>,
    pub turn: u64,
    pub seen_turn: Option<u64>,
    pub pinned: bool,
    pub parent: Option<String>,
    pub cols: u16,
    pub rows: u16,
}

fn parse_fg_argv(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn exe_stem(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let bin = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let lower = bin.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    (!stem.is_empty()).then(|| stem.to_string())
}

fn extract_fg_command_exe(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "";
    }
    if let Some(quote) = trimmed.chars().next().filter(|&c| c == '"' || c == '\'') {
        let rest = &trimmed[quote.len_utf8()..];
        return match rest.find(quote) {
            Some(end) => &rest[..end],
            None => rest,
        };
    }
    let Some(ws_idx) = trimmed.find(char::is_whitespace) else {
        return trimmed;
    };
    let first_tok = &trimmed[..ws_idx];
    if first_tok.contains(':') || first_tok.starts_with("\\\\") {
        let bytes = trimmed.as_bytes();
        for (idx, win) in bytes.windows(4).enumerate() {
            let end = idx + 4;
            if win.eq_ignore_ascii_case(b".exe")
                && trimmed.is_char_boundary(idx)
                && trimmed.is_char_boundary(end)
                && (end == trimmed.len()
                    || trimmed[end..]
                        .chars()
                        .next()
                        .is_some_and(char::is_whitespace))
            {
                return &trimmed[..end];
            }
        }
    }
    first_tok
}

fn is_known_agent_stem(stem: &str) -> bool {
    matches!(
        stem,
        "codex"
            | "codex-cli"
            | "claude"
            | "claude-code"
            | "opencode"
            | "antigravity"
            | "antigravity-cli"
            | "agy"
            | "gemini"
            | "gemini-cli"
            | "freebuff"
            | "freebuff-cli"
    )
}

fn is_script_runtime_stem(stem: &str) -> bool {
    matches!(
        stem,
        "node" | "nodejs" | "bun" | "deno" | "python" | "python3" | "npx" | "uvx"
    )
}

fn fg_name_stem(raw: &str) -> Option<String> {
    exe_stem(extract_fg_command_exe(raw))
}

pub(crate) fn fg_name_is_agent(raw: &str) -> bool {
    fg_name_stem(raw)
        .as_deref()
        .is_some_and(is_known_agent_stem)
}

impl TerminalInfo {
    pub fn from_json(v: &Value) -> Option<Self> {
        let address = v.get("address")?.as_str()?.to_string();
        let state = v
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("live")
            .to_string();
        let name = v.get("name").and_then(Value::as_str).map(String::from);
        let cwd = v
            .get("cwd")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let fg_cwd = v
            .get("foreground")
            .and_then(|f| f.get("cwd"))
            .and_then(Value::as_str)
            .map(String::from);
        let fg_name = v
            .get("foreground")
            .and_then(|f| f.get("name"))
            .and_then(Value::as_str)
            .map(String::from);
        let fg_argv = parse_fg_argv(v.get("foreground").and_then(|f| f.get("argv")));
        let fg_pid = v
            .get("foreground")
            .and_then(|f| f.get("pid"))
            .and_then(Value::as_u64)
            .and_then(|p| u32::try_from(p).ok())
            .filter(|&p| p > 0);
        let title = v
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let status_word = v
            .get("status")
            .and_then(|s| s.get("state"))
            .and_then(Value::as_str)
            .map(String::from);
        let status_app = v
            .get("status")
            .and_then(|s| s.get("app"))
            .and_then(Value::as_str)
            .map(String::from);
        let status_title = v
            .get("status")
            .and_then(|s| s.get("title"))
            .and_then(Value::as_str)
            .map(String::from);
        let status_msg = v
            .get("status")
            .and_then(|s| s.get("msg"))
            .and_then(Value::as_str)
            .map(String::from);
        let status_ms = v
            .get("status_ms")
            .and_then(Value::as_u64)
            .filter(|&ms| ms > 0);
        let turn = v.get("turn").and_then(Value::as_u64).unwrap_or(0);
        let seen_turn = v
            .get("labels")
            .and_then(|l| l.get("herdr.seen"))
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<u64>().ok());
        let pinned = v
            .get("labels")
            .and_then(|l| l.get("herdr.pinned"))
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let parent = v.get("parent").and_then(Value::as_str).map(String::from);
        let cols = v
            .get("cols")
            .and_then(Value::as_u64)
            .and_then(|n| u16::try_from(n).ok())
            .unwrap_or(0);
        let rows = v
            .get("rows")
            .and_then(Value::as_u64)
            .and_then(|n| u16::try_from(n).ok())
            .unwrap_or(0);

        Some(Self {
            address,
            name,
            state,
            cwd,
            fg_cwd,
            fg_name,
            fg_argv,
            fg_pid,
            title,
            status_word,
            status_app,
            status_title,
            status_msg,
            status_ms,
            turn,
            seen_turn,
            pinned,
            parent,
            cols,
            rows,
        })
    }

    pub fn is_agent(&self) -> bool {
        // 1. Primary (`herdr-core` native OSC 7501 status): permissive across OSC 7501 reporters
        // and cleared automatically by `hc` when exiting back to a shell even if `turn > 0`.
        if self
            .status_word
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self
                .status_app
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            return true;
        }
        // 2. Secondary: live OS foreground executable (`fg_name` or OS-split `fg_argv[0]`,
        // plus `fg_argv[1]` under script runtimes).
        let argv0_stem = self.fg_argv.first().and_then(|p| exe_stem(p));
        if self.fg_name.as_deref().is_some_and(fg_name_is_agent)
            || argv0_stem.as_deref().is_some_and(is_known_agent_stem)
        {
            return true;
        }
        let runtime = argv0_stem.as_deref().is_some_and(is_script_runtime_stem)
            || self
                .fg_name
                .as_deref()
                .and_then(fg_name_stem)
                .as_deref()
                .is_some_and(is_script_runtime_stem);
        runtime
            && self
                .fg_argv
                .iter()
                .skip(1)
                .find(|s| !s.trim().is_empty())
                .and_then(|p| exe_stem(p))
                .is_some_and(|stem| is_known_agent_stem(&stem))
    }

    pub fn effective_cwd(&self) -> &str {
        self.fg_cwd
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.cwd)
    }

    pub fn agent_state(&self) -> AgentState {
        match self.status_word.as_deref() {
            Some("blocked" | "error") => AgentState::Blocked,
            Some("working") => AgentState::Working,
            Some(_) => {
                if self.turn > 0 && self.seen_turn.is_none_or(|seen| self.turn > seen) {
                    AgentState::Done
                } else {
                    AgentState::Idle
                }
            }
            None => {
                if self.turn > 0 && self.seen_turn.is_none_or(|seen| self.turn > seen) {
                    AgentState::Done
                } else {
                    AgentState::None
                }
            }
        }
    }

    pub fn short_label(&self) -> String {
        if let Some(name) = &self.name {
            if !name.is_empty() {
                return name.clone();
            }
        }
        if let Some(app) = &self.status_app {
            if !app.is_empty() {
                return app.clone();
            }
        }
        if let Some(fg) = &self.fg_name {
            if !fg.is_empty() {
                return fg.clone();
            }
        }
        if !self.title.is_empty() {
            return self.title.chars().take(20).collect();
        }
        self.address.clone()
    }
}

/// Official `doc("herdr-app")` JSON structure
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AppDocument {
    #[serde(default)]
    pub spaces: Vec<SharedSpace>,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SharedSpace {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub folder: String,
    #[serde(default)]
    pub tabs: Vec<SharedTab>,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SharedTab {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub root: Value,
    #[serde(flatten)]
    pub rest: Map<String, Value>,
}

pub fn fresh_id(prefix: &str) -> String {
    let r1 = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    let r2 = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    format!("{prefix}{r1:016x}{r2:016x}")
}

pub fn make_single_terminal_tab(tab_id: &str, name: &str, terminal_addr: &str) -> SharedTab {
    let pane_id = fresh_id("p");
    SharedTab {
        id: tab_id.to_string(),
        name: name.to_string(),
        root: json!({
            "id": tab_id,
            "type": "row",
            "children": [
                {
                    "id": pane_id,
                    "type": "block",
                    "content": {
                        "terminal": terminal_addr
                    }
                }
            ]
        }),
        rest: Map::new(),
    }
}

/// Visit all terminal address slices referenced inside a `SharedTab.root` layout node without allocating.
pub fn visit_terminals<'a, F: FnMut(&'a str)>(node: &'a Value, f: &mut F) {
    if let Some(term) = node
        .get("content")
        .and_then(|c| c.get("terminal"))
        .and_then(Value::as_str)
    {
        if !term.is_empty() {
            f(term);
        }
    }
    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for child in children {
            visit_terminals(child, f);
        }
    }
}

/// Extract all terminal addresses referenced inside a `SharedTab.root` layout node.
pub fn extract_terminals(node: &Value, out: &mut Vec<String>) {
    visit_terminals(node, &mut |term| {
        if !out.iter().any(|t| t == term) {
            out.push(term.to_string());
        }
    });
}

/// Remove dead terminal blocks from a `root` node while keeping live ones.
pub fn prune_dead_terminals_in_node(node: &mut Value, live: &BTreeMap<String, TerminalInfo>) {
    if let Some(children) = node.get_mut("children").and_then(Value::as_array_mut) {
        for child in children.iter_mut() {
            prune_dead_terminals_in_node(child, live);
        }
        children.retain(|child| {
            if let Some(term) = child
                .get("content")
                .and_then(|c| c.get("terminal"))
                .and_then(Value::as_str)
            {
                live.contains_key(term)
            } else if let Some(grand) = child.get("children").and_then(Value::as_array) {
                !grand.is_empty()
            } else {
                true
            }
        });
    }
}

/// Find and remove an existing `SharedTab` referencing `addr` outside `keep_space_id`
/// so it can be relocated intact (preserving its `id`, `name`, `root` layout/panes, and `rest` metadata).
fn take_relocated_tab_for_terminal(
    spaces: &mut Vec<SharedSpace>,
    addr: &str,
    keep_space_id: Option<&str>,
    fallback_tab: &SharedTab,
) -> SharedTab {
    let mut relocated: Option<SharedTab> = None;
    for s in spaces.iter_mut() {
        if keep_space_id.is_some_and(|kid| s.id == kid) {
            continue;
        }
        if let Some(pos) = s.tabs.iter().position(|t| {
            let mut terms = Vec::new();
            extract_terminals(&t.root, &mut terms);
            terms.iter().any(|a| a == addr)
        }) {
            let removed = s.tabs.remove(pos);
            if relocated.is_none() {
                relocated = Some(removed);
            }
        }
    }
    if spaces.len() > 1 {
        spaces.retain(|s| !s.tabs.is_empty() || keep_space_id.is_some_and(|kid| s.id == kid));
    }
    relocated.unwrap_or_else(|| fallback_tab.clone())
}

pub fn folder_basename(folder: &str) -> String {
    let trimmed = folder.trim_end_matches('/');
    if trimmed.is_empty() {
        return "root".to_string();
    }
    trimmed
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

fn normalize_dir_path(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        return Some(&trimmed[..1]);
    }
    if stripped.len() == 2
        && stripped.as_bytes()[0].is_ascii_alphabetic()
        && stripped.as_bytes()[1] == b':'
    {
        return Some(&trimmed[..trimmed.len().min(3)]);
    }
    Some(stripped)
}

fn dir_short_label(norm_path: &str, home_dir: Option<&str>) -> String {
    if home_dir.and_then(normalize_dir_path) == Some(norm_path) {
        return "~".to_string();
    }
    if norm_path == "/" || norm_path == "\\" {
        return norm_path.to_string();
    }
    if norm_path.len() <= 3
        && norm_path.as_bytes().get(1) == Some(&b':')
        && norm_path
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
    {
        return norm_path.to_string();
    }
    norm_path
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or(norm_path)
        .to_string()
}

fn dir_disambiguated_label(norm_path: &str, home_dir: Option<&str>) -> String {
    let base = dir_short_label(norm_path, home_dir);
    if base == "~" || base == norm_path {
        return base;
    }
    let Some(sep_idx) = norm_path.rfind(['/', '\\']) else {
        return base;
    };
    let parent_raw = &norm_path[..sep_idx];
    let Some(parent_norm) = normalize_dir_path(parent_raw) else {
        return norm_path.to_string();
    };
    let parent = dir_short_label(parent_norm, home_dir);
    if parent.ends_with(['/', '\\']) {
        format!("{parent}{base}")
    } else {
        format!("{parent}/{base}")
    }
}

#[derive(Default)]
pub struct World {
    pub doc: AppDocument,
    pub doc_version: u64,
    pub terminals: BTreeMap<String, TerminalInfo>,
    pub active_space_idx: usize,
    /// Per-space active tab ID
    pub active_tab_by_space: BTreeMap<String, String>,
    /// Per-tab selected terminal address (when a tab from desktop app has multiple panes)
    pub active_term_by_tab: BTreeMap<String, String>,
    /// Spaces whose secondary tab lists are collapsed in the left sidebar
    pub collapsed_spaces: HashSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventDisposition {
    /// Event had no effect on local state (e.g. echoed label/doc version or irrelevant event).
    Unchanged,
    /// Event was applied in-place in `O(1)` without needing any RPC.
    AppliedInPlace,
    /// Shared PTY size changed for a known terminal; attached VT parsers should reconcile.
    TerminalResized,
    /// Needs a coalesced `refresh_terminals` RPC after draining the current event batch.
    NeedsTerminalRefresh,
    /// Needs `refresh_terminals` + `reconcile_and_sync` (`created` / `started` / `finished`).
    NeedsLifecycleSync,
    /// Needs `fetch_doc` + `refresh_terminals` + `reconcile_and_sync` (`missed` or external `doc`).
    NeedsDocSync,
}

impl World {
    pub fn load_initial(&mut self, core: &CoreClient, snapshot: &Value) -> Result<()> {
        self.apply_terminals_snapshot(snapshot);
        self.fetch_doc(core)?;
        self.reconcile_and_sync_initial(core)?;
        Ok(())
    }

    pub fn apply_terminals_snapshot(&mut self, snapshot: &Value) {
        if let Some(arr) = snapshot.get("terminals").and_then(Value::as_array) {
            self.terminals.clear();
            for item in arr {
                if let Some(info) = TerminalInfo::from_json(item) {
                    if matches!(info.state.as_str(), "live" | "starting" | "created") {
                        self.terminals.insert(info.address.clone(), info);
                    }
                }
            }
        }
    }

    /// Apply a `herdr-core` event incrementally in memory when possible, or classify which
    /// coalesced RPC refresh is needed after draining the current event batch.
    pub fn apply_core_event(&mut self, ev: &Value) -> EventDisposition {
        let method = ev.get("method").and_then(Value::as_str).unwrap_or("");
        let params = ev.get("params").unwrap_or(ev);
        let ev_type = params.get("type").and_then(Value::as_str).unwrap_or("");

        if method == "missed" || ev_type == "missed" {
            return EventDisposition::NeedsDocSync;
        }
        if ev_type == "doc" {
            if let Some(data) = params.get("data") {
                if let Some(name) = data.get("name").and_then(Value::as_str) {
                    if name != "herdr-app" {
                        return EventDisposition::Unchanged;
                    }
                }
                if self.doc_version > 0
                    && data.get("version").and_then(Value::as_u64) == Some(self.doc_version)
                {
                    return EventDisposition::Unchanged;
                }
            }
            return EventDisposition::NeedsDocSync;
        }

        match ev_type {
            "finished" => {
                if let Some(addr) = params.get("terminal").and_then(Value::as_str) {
                    self.terminals.remove(addr);
                }
                EventDisposition::NeedsLifecycleSync
            }
            "created" | "started" => EventDisposition::NeedsLifecycleSync,
            "foreground" | "title" | "renamed" | "turn" | "labels" | "status" => {
                let Some(addr) = params.get("terminal").and_then(Value::as_str) else {
                    return EventDisposition::NeedsTerminalRefresh;
                };
                let Some(info) = self.terminals.get_mut(addr) else {
                    return EventDisposition::NeedsTerminalRefresh;
                };
                let Some(data) = params.get("data") else {
                    return EventDisposition::NeedsTerminalRefresh;
                };

                match ev_type {
                    "foreground" => {
                        if data.is_null() {
                            let had_argv = !info.fg_argv.is_empty();
                            info.fg_argv.clear();
                            let changed = info.fg_cwd.take().is_some()
                                | info.fg_name.take().is_some()
                                | info.fg_pid.take().is_some()
                                | had_argv;
                            if changed {
                                EventDisposition::AppliedInPlace
                            } else {
                                EventDisposition::Unchanged
                            }
                        } else if data.is_object() {
                            let new_cwd = data.get("cwd").and_then(Value::as_str).map(String::from);
                            let new_name =
                                data.get("name").and_then(Value::as_str).map(String::from);
                            let new_argv = parse_fg_argv(data.get("argv"));
                            let new_pid = data
                                .get("pid")
                                .and_then(Value::as_u64)
                                .and_then(|p| u32::try_from(p).ok())
                                .filter(|&p| p > 0);
                            let mut changed = false;
                            if info.fg_cwd != new_cwd {
                                info.fg_cwd = new_cwd;
                                changed = true;
                            }
                            if info.fg_name != new_name {
                                info.fg_name = new_name;
                                changed = true;
                            }
                            if info.fg_argv != new_argv {
                                info.fg_argv = new_argv;
                                changed = true;
                            }
                            if info.fg_pid != new_pid {
                                info.fg_pid = new_pid;
                                changed = true;
                            }
                            if changed {
                                EventDisposition::AppliedInPlace
                            } else {
                                EventDisposition::Unchanged
                            }
                        } else {
                            EventDisposition::NeedsTerminalRefresh
                        }
                    }
                    "title" => {
                        let new_title = data
                            .as_str()
                            .or_else(|| data.get("title").and_then(Value::as_str));
                        if let Some(t) = new_title {
                            if info.title == t {
                                EventDisposition::Unchanged
                            } else {
                                info.title = t.to_string();
                                EventDisposition::AppliedInPlace
                            }
                        } else {
                            EventDisposition::NeedsTerminalRefresh
                        }
                    }
                    "renamed" => {
                        let parsed_name = if data.is_null() {
                            Some(None)
                        } else if let Some(s) = data.as_str() {
                            Some(Some(s.to_string()))
                        } else if data.is_object() && data.get("name").is_some() {
                            Some(data.get("name").and_then(Value::as_str).map(String::from))
                        } else {
                            None
                        };
                        if let Some(new_name) = parsed_name {
                            if info.name == new_name {
                                EventDisposition::Unchanged
                            } else {
                                info.name = new_name;
                                EventDisposition::AppliedInPlace
                            }
                        } else {
                            EventDisposition::NeedsTerminalRefresh
                        }
                    }
                    "turn" => {
                        let new_turn = data
                            .as_u64()
                            .or_else(|| data.get("turn").and_then(Value::as_u64));
                        if let Some(t) = new_turn {
                            if info.turn == t {
                                EventDisposition::Unchanged
                            } else {
                                info.turn = t;
                                EventDisposition::AppliedInPlace
                            }
                        } else {
                            EventDisposition::NeedsTerminalRefresh
                        }
                    }
                    "labels" => {
                        let labels_obj = data
                            .get("labels")
                            .and_then(Value::as_object)
                            .or_else(|| data.as_object());
                        if let Some(obj) = labels_obj {
                            if !info.pinned && obj.len() == 1 {
                                if let Some(seen) = obj
                                    .get("herdr.seen")
                                    .and_then(Value::as_str)
                                    .and_then(|s| s.parse::<u64>().ok())
                                {
                                    if info.seen_turn == Some(seen) {
                                        return EventDisposition::Unchanged;
                                    }
                                    info.seen_turn = Some(seen);
                                    return EventDisposition::AppliedInPlace;
                                }
                            }
                        }
                        EventDisposition::NeedsTerminalRefresh
                    }
                    "status" => {
                        if data.is_null() || data.get("status").is_some_and(Value::is_null) {
                            let changed = info.status_word.take().is_some()
                                | info.status_app.take().is_some()
                                | info.status_title.take().is_some()
                                | info.status_msg.take().is_some()
                                | info.status_ms.take().is_some();
                            if changed {
                                EventDisposition::AppliedInPlace
                            } else {
                                EventDisposition::Unchanged
                            }
                        } else if let Some(st_obj) = data
                            .get("status")
                            .and_then(Value::as_object)
                            .or_else(|| data.as_object())
                        {
                            if st_obj.contains_key("state")
                                || st_obj.contains_key("app")
                                || st_obj.contains_key("title")
                                || st_obj.contains_key("msg")
                            {
                                let new_word = st_obj
                                    .get("state")
                                    .and_then(Value::as_str)
                                    .map(String::from);
                                let new_app =
                                    st_obj.get("app").and_then(Value::as_str).map(String::from);
                                let new_status_title = st_obj
                                    .get("title")
                                    .and_then(Value::as_str)
                                    .map(String::from);
                                let new_msg =
                                    st_obj.get("msg").and_then(Value::as_str).map(String::from);
                                let event_status_ms = data
                                    .get("status_ms")
                                    .or_else(|| st_obj.get("status_ms"))
                                    .and_then(Value::as_u64)
                                    .filter(|&ms| ms > 0);
                                let mut changed = false;
                                if info.status_word != new_word {
                                    info.status_word = new_word;
                                    info.status_ms = event_status_ms;
                                    changed = true;
                                } else if event_status_ms.is_some()
                                    && info.status_ms != event_status_ms
                                {
                                    info.status_ms = event_status_ms;
                                    changed = true;
                                }
                                if info.status_app != new_app {
                                    info.status_app = new_app;
                                    changed = true;
                                }
                                if info.status_title != new_status_title {
                                    info.status_title = new_status_title;
                                    changed = true;
                                }
                                if info.status_msg != new_msg {
                                    info.status_msg = new_msg;
                                    changed = true;
                                }
                                if changed {
                                    EventDisposition::AppliedInPlace
                                } else {
                                    EventDisposition::Unchanged
                                }
                            } else if data.as_object().is_some_and(|o| {
                                o.contains_key("reported") || o.contains_key("records")
                            }) {
                                EventDisposition::Unchanged
                            } else {
                                EventDisposition::NeedsTerminalRefresh
                            }
                        } else {
                            EventDisposition::NeedsTerminalRefresh
                        }
                    }
                    _ => EventDisposition::NeedsTerminalRefresh,
                }
            }
            "size" => {
                let Some(addr) = params.get("terminal").and_then(Value::as_str) else {
                    return EventDisposition::NeedsTerminalRefresh;
                };
                let Some(info) = self.terminals.get_mut(addr) else {
                    return EventDisposition::NeedsTerminalRefresh;
                };
                let Some(data) = params.get("data") else {
                    return EventDisposition::Unchanged;
                };
                let new_cols = data
                    .get("cols")
                    .and_then(Value::as_u64)
                    .and_then(|n| u16::try_from(n).ok())
                    .filter(|&n| n > 0);
                let new_rows = data
                    .get("rows")
                    .and_then(Value::as_u64)
                    .and_then(|n| u16::try_from(n).ok())
                    .filter(|&n| n > 0);
                let (Some(new_cols), Some(new_rows)) = (new_cols, new_rows) else {
                    return EventDisposition::Unchanged;
                };
                if info.cols == new_cols && info.rows == new_rows {
                    EventDisposition::Unchanged
                } else {
                    info.cols = new_cols;
                    info.rows = new_rows;
                    EventDisposition::TerminalResized
                }
            }
            _ => EventDisposition::Unchanged,
        }
    }

    pub fn refresh_terminals(&mut self, core: &CoreClient) -> Result<()> {
        let list = core.call("terminal.list", json!({}))?;
        self.apply_terminals_snapshot(&list);
        Ok(())
    }

    pub fn doc_has_unseen_terminals(&self) -> bool {
        for space in &self.doc.spaces {
            for tab in &space.tabs {
                let mut missing = false;
                visit_terminals(&tab.root, &mut |t| {
                    if !self.terminals.contains_key(t) {
                        missing = true;
                    }
                });
                if missing {
                    return true;
                }
            }
        }
        false
    }

    pub fn fetch_doc(&mut self, core: &CoreClient) -> Result<()> {
        let prev_space_id = self.active_space().map(|s| s.id.clone());
        let res = core.call("doc.get", json!({ "name": "herdr-app" }))?;
        let new_version = res.get("version").and_then(Value::as_u64).unwrap_or(0);
        let new_doc = match res.get("value") {
            Some(val) if !val.is_null() => serde_json::from_value::<AppDocument>(val.clone())
                .context("failed to decode doc(\"herdr-app\")")?,
            _ => AppDocument::default(),
        };
        self.doc = new_doc;
        self.doc_version = new_version;
        if let Some(sid) = prev_space_id {
            if let Some(pos) = self.doc.spaces.iter().position(|s| s.id == sid) {
                self.active_space_idx = pos;
            }
        }
        // If the fetched document references any terminal address absent from our
        // local snapshot (e.g. created by another client after our last `terminal.list`),
        // refresh `self.terminals` before reconciling so we never mistake a newly
        // created remote terminal for a dead one.
        if self.doc_has_unseen_terminals() {
            self.refresh_terminals(core)?;
        }
        self.clamp_selection();
        Ok(())
    }

    /// Apply a local document mutation and persist via `doc.set` with CAS retry.
    /// On conflict, fetches the latest remote document (`self.doc` + `self.doc_version`)
    /// and reapplies `mutate` onto the refreshed document so other clients' edits are preserved.
    pub fn mutate_doc<F>(&mut self, core: &CoreClient, mut mutate: F) -> Result<()>
    where
        F: FnMut(&mut Self),
    {
        let mut last_err = None;
        for _ in 0..DOC_CAS_MAX_ATTEMPTS {
            mutate(self);
            self.clamp_selection();
            let val = serde_json::to_value(&self.doc)?;
            match core.call(
                "doc.set",
                json!({
                    "name": "herdr-app",
                    "version": self.doc_version,
                    "value": val,
                }),
            ) {
                Ok(res) => {
                    if let Some(v) = res.get("version").and_then(Value::as_u64) {
                        self.doc_version = v;
                    }
                    return Ok(());
                }
                Err(e) if e.to_string().starts_with("conflict:") => {
                    last_err = Some(e);
                    self.fetch_doc(core)?;
                }
                Err(e) => return Err(e),
            }
        }
        if let Some(err) = last_err {
            return Err(err);
        }
        Ok(())
    }

    /// Pure in-memory reconciliation of `self.doc` against `self.terminals`:
    /// 1. Prunes dead terminals from tabs and drops tabs that have zero live terminals.
    /// 2. Adopts any live orphan terminals into a matching Space (by cwd) or a default Space.
    /// 3. Removes empty spaces when non-empty spaces exist.
    pub fn reconcile_doc_in_place(&mut self) -> bool {
        let mut changed = false;

        // 1. Prune dead terminals from existing tabs
        for space in &mut self.doc.spaces {
            for tab in &mut space.tabs {
                let mut before = Vec::new();
                extract_terminals(&tab.root, &mut before);
                if before.iter().any(|t| !self.terminals.contains_key(t)) {
                    prune_dead_terminals_in_node(&mut tab.root, &self.terminals);
                    changed = true;
                }
            }
            let prev_len = space.tabs.len();
            space.tabs.retain(|tab| {
                let mut terms = Vec::new();
                extract_terminals(&tab.root, &mut terms);
                terms.iter().any(|t| self.terminals.contains_key(t))
            });
            if space.tabs.len() != prev_len {
                changed = true;
            }
        }

        // Collect all terminal addresses currently in `doc.spaces`
        let mut assigned: HashSet<String> = HashSet::new();
        for space in &self.doc.spaces {
            for tab in &space.tabs {
                let mut terms = Vec::new();
                extract_terminals(&tab.root, &mut terms);
                for t in terms {
                    assigned.insert(t);
                }
            }
        }

        // 2. Adopt live terminals that are not yet in any tab
        let mut orphans: Vec<TerminalInfo> = self
            .terminals
            .values()
            .filter(|t| !assigned.contains(&t.address))
            .cloned()
            .collect();
        // Sort by numeric terminal ID (`t1`, `t2`, ...)
        orphans.sort_by_key(|t| {
            t.address
                .strip_prefix('t')
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(u64::MAX)
        });

        for orphan in orphans {
            let tab_id = fresh_id("tb");
            let tab_name = orphan.name.clone().unwrap_or_default();
            let tab = make_single_terminal_tab(&tab_id, &tab_name, &orphan.address);

            // Prefer the currently active Space when its folder matches `orphan.cwd`
            // (e.g. a newly created Space sharing the same directory as an earlier Space),
            // then any Space with a matching folder, then the currently active Space.
            let active_idx = (!self.doc.spaces.is_empty())
                .then(|| self.active_space_idx.min(self.doc.spaces.len() - 1));
            let space_idx = active_idx
                .filter(|&idx| {
                    let s = &self.doc.spaces[idx];
                    !s.folder.is_empty() && s.folder == orphan.cwd
                })
                .or_else(|| {
                    self.doc
                        .spaces
                        .iter()
                        .position(|s| !s.folder.is_empty() && s.folder == orphan.cwd)
                })
                .or(active_idx);

            if let Some(idx) = space_idx {
                self.doc.spaces[idx].tabs.push(tab);
            } else {
                let cwd = if orphan.cwd.is_empty() {
                    std::env::current_dir()
                        .ok()
                        .and_then(|p| p.to_str().map(String::from))
                        .unwrap_or_else(|| "/".to_string())
                } else {
                    orphan.cwd.clone()
                };
                self.doc.spaces.push(SharedSpace {
                    id: fresh_id("sp"),
                    name: String::new(),
                    folder: cwd,
                    tabs: vec![tab],
                    rest: Map::new(),
                });
            }
            changed = true;
        }

        // 3. Remove empty spaces when non-empty spaces exist
        if self.doc.spaces.len() > 1 && self.doc.spaces.iter().any(|s| !s.tabs.is_empty()) {
            let prev_space_id = self.active_space().map(|s| s.id.clone());
            let before = self.doc.spaces.len();
            self.doc.spaces.retain(|s| !s.tabs.is_empty());
            if self.doc.spaces.len() != before {
                changed = true;
            }
            if let Some(sid) = prev_space_id {
                if let Some(pos) = self.doc.spaces.iter().position(|s| s.id == sid) {
                    self.active_space_idx = pos;
                }
            }
        }

        self.clamp_selection();
        changed
    }

    pub fn has_live_tabs(&self) -> bool {
        self.doc.spaces.iter().any(|s| {
            s.tabs.iter().any(|tab| {
                let mut has_live = false;
                visit_terminals(&tab.root, &mut |t| {
                    if self.terminals.contains_key(t) {
                        has_live = true;
                    }
                });
                has_live
            })
        })
    }

    pub fn should_exit_when_empty(&self) -> bool {
        self.terminals.is_empty() && !self.has_live_tabs()
    }

    /// Reconcile `doc("herdr-app")` with live terminals during runtime without respawning
    /// replacement shells when the last live tab exits or closes.
    pub fn reconcile_and_sync(&mut self, core: &CoreClient) -> Result<bool> {
        self.reconcile_and_sync_inner(core, false)
    }

    /// Reconcile `doc("herdr-app")` on initial `hct` startup, spawning a single background
    /// shell only if the session currently has zero live terminals.
    pub fn reconcile_and_sync_initial(&mut self, core: &CoreClient) -> Result<bool> {
        self.reconcile_and_sync_inner(core, true)
    }

    fn reconcile_and_sync_inner(
        &mut self,
        core: &CoreClient,
        spawn_if_empty: bool,
    ) -> Result<bool> {
        if self.doc_has_unseen_terminals() {
            self.refresh_terminals(core)?;
        }
        let mut any_changed = self.reconcile_doc_in_place();

        // Only spawn an initial shell on startup (`spawn_if_empty == true`) when the session
        // genuinely has zero live terminals; never respawn during runtime when the user exits
        // or closes the last remaining tab.
        if spawn_if_empty && self.should_exit_when_empty() {
            self.refresh_terminals(core)?;
            if self.reconcile_doc_in_place() {
                any_changed = true;
            }
            if self.should_exit_when_empty() {
                let cwd = self
                    .doc
                    .spaces
                    .first()
                    .map(|s| s.folder.clone())
                    .filter(|f| !f.is_empty())
                    .unwrap_or_else(|| {
                        std::env::current_dir()
                            .ok()
                            .and_then(|p| p.to_str().map(String::from))
                            .unwrap_or_else(|| "/".to_string())
                    });
                let run_params =
                    build_terminal_run_params(&cwd, None, collect_forwarded_terminal_env());
                let run_res = core.call("terminal.run", run_params)?;
                if let Some(info) = TerminalInfo::from_json(&run_res) {
                    self.terminals.insert(info.address.clone(), info);
                    if self.reconcile_doc_in_place() {
                        any_changed = true;
                    }
                }
            }
        }

        if !any_changed {
            return Ok(false);
        }

        // Save with CAS conflict rebase: if another client updated `doc("herdr-app")`,
        // fetch the latest remote document and re-run `reconcile_doc_in_place` on top of it.
        // Skip writing if the fetched remote document is already reconciled.
        for attempt in 0..DOC_CAS_MAX_ATTEMPTS {
            if attempt > 0 && !self.reconcile_doc_in_place() {
                return Ok(false);
            }
            let val = serde_json::to_value(&self.doc)?;
            match core.call(
                "doc.set",
                json!({
                    "name": "herdr-app",
                    "version": self.doc_version,
                    "value": val,
                }),
            ) {
                Ok(res) => {
                    if let Some(v) = res.get("version").and_then(Value::as_u64) {
                        self.doc_version = v;
                    }
                    return Ok(true);
                }
                Err(e) if e.to_string().starts_with("conflict:") => {
                    self.fetch_doc(core)?;
                    if attempt + 1 == DOC_CAS_MAX_ATTEMPTS {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }

        Ok(any_changed)
    }

    pub fn clamp_selection(&mut self) {
        if self.doc.spaces.is_empty() {
            self.active_space_idx = 0;
            return;
        }
        if self.active_space_idx >= self.doc.spaces.len() {
            self.active_space_idx = self.doc.spaces.len() - 1;
        }
        for space in &self.doc.spaces {
            let valid = self
                .active_tab_by_space
                .get(&space.id)
                .is_some_and(|tid| space.tabs.iter().any(|t| &t.id == tid));
            if !valid {
                if let Some(first) = space.tabs.first() {
                    self.active_tab_by_space
                        .insert(space.id.clone(), first.id.clone());
                }
            }
        }
    }

    pub fn active_space(&self) -> Option<&SharedSpace> {
        self.doc.spaces.get(self.active_space_idx)
    }

    pub fn active_tab_index(&self) -> usize {
        let Some(space) = self.active_space() else {
            return 0;
        };
        let Some(tid) = self.active_tab_by_space.get(&space.id) else {
            return 0;
        };
        space.tabs.iter().position(|t| &t.id == tid).unwrap_or(0)
    }

    pub fn active_tab(&self) -> Option<&SharedTab> {
        let space = self.active_space()?;
        let idx = self.active_tab_index();
        space.tabs.get(idx)
    }

    pub fn tab_terminals(&self, tab: &SharedTab) -> Vec<String> {
        let mut terms = Vec::new();
        visit_terminals(&tab.root, &mut |t| {
            if self.terminals.contains_key(t) && !terms.iter().any(|existing| existing == t) {
                terms.push(t.to_string());
            }
        });
        terms
    }

    pub fn active_terminal_for_tab_ref<'a>(&'a self, tab: &'a SharedTab) -> Option<&'a str> {
        let chosen = self.active_term_by_tab.get(&tab.id).map(String::as_str);
        let mut first_live: Option<&'a str> = None;
        let mut matched_chosen: Option<&'a str> = None;
        visit_terminals(&tab.root, &mut |t| {
            if self.terminals.contains_key(t) {
                if first_live.is_none() {
                    first_live = Some(t);
                }
                if chosen == Some(t) {
                    matched_chosen = Some(t);
                }
            }
        });
        matched_chosen.or(first_live)
    }

    pub fn active_terminal_for_tab(&self, tab: &SharedTab) -> Option<String> {
        self.active_terminal_for_tab_ref(tab).map(String::from)
    }

    pub fn active_terminal_address_ref(&self) -> Option<&str> {
        let tab = self.active_tab()?;
        self.active_terminal_for_tab_ref(tab)
    }

    pub fn active_terminal_address(&self) -> Option<String> {
        self.active_terminal_address_ref().map(String::from)
    }

    pub fn space_display_name(&self, space: &SharedSpace) -> String {
        if !space.name.is_empty() {
            return space.name.clone();
        }
        if !space.folder.is_empty() {
            return folder_basename(&space.folder);
        }
        if let Some(first_tab) = space.tabs.first() {
            if let Some(addr) = self.active_terminal_for_tab_ref(first_tab) {
                if let Some(info) = self.terminals.get(addr) {
                    return folder_basename(info.effective_cwd());
                }
            }
        }
        "space".to_string()
    }

    /// Resolve the Space's reference working directory for smart tab labeling.
    ///
    /// Returns `Some(norm_path)` when the Space represents a single reference directory:
    /// - `space.folder` whenever non-empty;
    /// - otherwise the first tab's `effective_cwd()` when `space.name` is empty (matching
    ///   `space_display_name`) or when all tabs in the Space share a single working directory.
    ///
    /// Returns `None` for custom-named Spaces with no `space.folder` whose tabs span multiple
    /// distinct directories, so each tab displays its own directory label.
    fn space_reference_cwd<'a>(&'a self, space: &'a SharedSpace) -> Option<&'a str> {
        if let Some(folder) = normalize_dir_path(&space.folder) {
            return Some(folder);
        }
        let mut first_cwd: Option<&str> = None;
        let mut has_multiple_cwds = false;
        for tab in &space.tabs {
            let Some(addr) = self.active_terminal_for_tab_ref(tab) else {
                continue;
            };
            let Some(cwd) = self
                .terminals
                .get(addr)
                .and_then(|info| normalize_dir_path(info.effective_cwd()))
            else {
                continue;
            };
            match first_cwd {
                None => first_cwd = Some(cwd),
                Some(prev) if prev != cwd => {
                    has_multiple_cwds = true;
                    break;
                }
                _ => {}
            }
        }
        if space.name.trim().is_empty() || !has_multiple_cwds {
            first_cwd
        } else {
            None
        }
    }

    fn tab_smart_dir_path<'a>(
        &'a self,
        tab: &SharedTab,
        space_ref: Option<&str>,
    ) -> Option<&'a str> {
        if !tab.name.is_empty() {
            return None;
        }
        let addr = self.active_terminal_for_tab_ref(tab)?;
        let info = self.terminals.get(addr)?;
        if info.name.as_deref().is_some_and(|n| !n.is_empty()) {
            return None;
        }
        let tab_cwd = normalize_dir_path(info.effective_cwd())?;
        if space_ref == Some(tab_cwd) {
            return None;
        }
        Some(tab_cwd)
    }

    fn tab_display_name_with_home(
        &self,
        space: &SharedSpace,
        tab_idx: usize,
        home_dir: Option<&str>,
    ) -> String {
        let Some(tab) = space.tabs.get(tab_idx) else {
            return (tab_idx + 1).to_string();
        };
        if !tab.name.is_empty() {
            return tab.name.clone();
        }
        let Some(addr) = self.active_terminal_for_tab_ref(tab) else {
            return (tab_idx + 1).to_string();
        };
        let Some(info) = self.terminals.get(addr) else {
            return (tab_idx + 1).to_string();
        };
        // An explicit terminal name (set via a `renamed` event) still wins,
        // ahead of the agent session title below, as it did before.
        if let Some(name) = info.name.as_deref().filter(|n| !n.is_empty()) {
            return name.to_string();
        }
        // Agent session titles beat the directory short name and the program-name
        // fallback, via `status.title` (OSC 7501) only. The terminal's raw OSC
        // `title` is deliberately not used: it often just echoes the binary name
        // (`agy`) or a path, which is exactly the label this change avoids.
        // Non-agent shells keep the old behaviour even when they carry an OSC title.
        if info.is_agent() {
            if let Some(status_title) = info
                .status_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                // Two tabs reporting the same session title (templates, resumed
                // sessions) would be indistinguishable, so fall through to the
                // directory / short-label logic below instead. Only siblings that
                // would actually render the title count: skip manually named tabs
                // and explicitly named terminals (they show their name instead),
                // and require the sibling to be an agent.
                let duplicate = space.tabs.iter().enumerate().any(|(other_idx, other_tab)| {
                    other_idx != tab_idx
                        && other_tab.name.is_empty()
                        && self
                            .active_terminal_for_tab_ref(other_tab)
                            .and_then(|other_addr| self.terminals.get(other_addr))
                            .is_some_and(|other| {
                                other.is_agent()
                                    && other.name.as_deref().is_none_or(str::is_empty)
                                    && other
                                        .status_title
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        == Some(status_title)
                            })
                });
                if !duplicate {
                    return status_title.to_string();
                }
            }
        }
        let space_ref = self.space_reference_cwd(space);
        if let Some(tab_cwd) = self.tab_smart_dir_path(tab, space_ref) {
            let base = dir_short_label(tab_cwd, home_dir);
            let collides_with_space = space.name.trim().is_empty()
                && space_ref
                    .is_some_and(|sref| sref != tab_cwd && dir_short_label(sref, home_dir) == base);
            let collides_with_sibling = !collides_with_space
                && space.tabs.iter().enumerate().any(|(other_idx, other_tab)| {
                    other_idx != tab_idx
                        && self
                            .tab_smart_dir_path(other_tab, space_ref)
                            .is_some_and(|other_cwd| {
                                other_cwd != tab_cwd && dir_short_label(other_cwd, home_dir) == base
                            })
                });
            return if collides_with_space || collides_with_sibling {
                dir_disambiguated_label(tab_cwd, home_dir)
            } else {
                base
            };
        }
        info.short_label()
    }

    pub fn tab_display_name(&self, space: &SharedSpace, tab_idx: usize) -> String {
        let home = std::env::var("HOME").ok();
        self.tab_display_name_with_home(space, tab_idx, home.as_deref())
    }

    pub fn tab_state(&self, tab: &SharedTab) -> AgentState {
        let mut best = AgentState::None;
        visit_terminals(&tab.root, &mut |addr| {
            if let Some(info) = self.terminals.get(addr) {
                let st = info.agent_state();
                if st > best {
                    best = st;
                }
            }
        });
        best
    }

    pub fn space_state(&self, space: &SharedSpace) -> AgentState {
        space
            .tabs
            .iter()
            .map(|t| self.tab_state(t))
            .max()
            .unwrap_or(AgentState::None)
    }

    /// Mark the currently focused terminal as seen (`herdr.seen=<turn>`) without blocking the UI thread.
    pub fn mark_active_seen(&mut self, core: &CoreClient) {
        let Some(addr) = self.active_terminal_address() else {
            return;
        };
        let Some(info) = self.terminals.get_mut(&addr) else {
            return;
        };
        if info.turn > 0 && info.seen_turn.is_none_or(|seen| info.turn > seen) {
            let turn = info.turn;
            info.seen_turn = Some(turn);
            core.call_async(
                "terminal.label",
                json!({
                    "terminal": addr,
                    "labels": {
                        "herdr.seen": turn.to_string(),
                    },
                }),
            );
        }
    }

    pub fn select_tab_index(&mut self, idx: usize) {
        let Some(space) = self.doc.spaces.get(self.active_space_idx) else {
            return;
        };
        if let Some(tab) = space.tabs.get(idx) {
            self.active_tab_by_space
                .insert(space.id.clone(), tab.id.clone());
        }
    }

    #[allow(dead_code)]
    pub fn is_space_collapsed(&self, space_id: &str) -> bool {
        self.collapsed_spaces.contains(space_id)
    }

    pub fn toggle_space_collapsed(&mut self, space_id: &str) {
        if !self.collapsed_spaces.remove(space_id) {
            self.collapsed_spaces.insert(space_id.to_string());
        }
    }

    pub fn select_space_by_id(&mut self, space_id: &str) -> bool {
        if let Some(si) = self.doc.spaces.iter().position(|s| s.id == space_id) {
            if self.active_space_idx == si {
                self.toggle_space_collapsed(space_id);
            } else {
                self.active_space_idx = si;
                self.collapsed_spaces.remove(space_id);
            }
            return true;
        }
        false
    }

    pub fn select_tab_by_id(&mut self, space_id: &str, tab_id: &str) -> bool {
        if let Some(si) = self.doc.spaces.iter().position(|s| s.id == space_id) {
            if self.doc.spaces[si].tabs.iter().any(|t| t.id == tab_id) {
                self.active_space_idx = si;
                self.collapsed_spaces.remove(space_id);
                self.active_tab_by_space
                    .insert(space_id.to_string(), tab_id.to_string());
                return true;
            }
        }
        false
    }

    pub fn next_space(&mut self) {
        if self.doc.spaces.is_empty() {
            return;
        }
        self.active_space_idx = (self.active_space_idx + 1) % self.doc.spaces.len();
    }

    pub fn prev_space(&mut self) {
        if self.doc.spaces.is_empty() {
            return;
        }
        self.active_space_idx = if self.active_space_idx == 0 {
            self.doc.spaces.len() - 1
        } else {
            self.active_space_idx - 1
        };
    }

    /// Cycle through terminals inside the current tab (if a desktop tab was split into multiple panes).
    pub fn cycle_pane_in_tab(&mut self) {
        let Some(tab) = self.active_tab().cloned() else {
            return;
        };
        let terms = self.tab_terminals(&tab);
        if terms.len() <= 1 {
            return;
        }
        let cur = self
            .active_terminal_for_tab(&tab)
            .and_then(|c| terms.iter().position(|t| t == &c))
            .unwrap_or(0);
        let next = &terms[(cur + 1) % terms.len()];
        self.active_term_by_tab.insert(tab.id, next.clone());
    }

    /// Create a new Tab in the active Space, inheriting the current terminal's CWD (or Space folder).
    pub fn create_new_tab(&mut self, core: &CoreClient) -> Result<()> {
        let _ = self.refresh_terminals(core);
        let cwd = self
            .active_terminal_address()
            .and_then(|addr| self.terminals.get(&addr))
            .map(|info| info.effective_cwd().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.active_space()
                    .map(|s| s.folder.clone())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .ok()
                    .and_then(|p| p.to_str().map(String::from))
                    .unwrap_or_else(|| "/".to_string())
            });

        let run_params = build_terminal_run_params(
            &cwd,
            Some(json!({
                "herdr.seen": "0",
            })),
            collect_forwarded_terminal_env(),
        );
        let run_res = core.call("terminal.run", run_params)?;
        let Some(info) = TerminalInfo::from_json(&run_res) else {
            return Ok(());
        };
        let addr = info.address.clone();
        self.terminals.insert(addr.clone(), info);

        let tab_id = fresh_id("tb");
        let tab = make_single_terminal_tab(&tab_id, "", &addr);
        let cur_tab_idx = self.active_tab_index();
        let anchor_tab_id = self.active_tab().map(|t| t.id.clone());
        let target_space_id = self.active_space().map(|s| s.id.clone());
        let fallback_space_id = fresh_id("sp");

        self.mutate_doc(core, |world| {
            let resolved_sid = target_space_id
                .as_ref()
                .filter(|sid| world.doc.spaces.iter().any(|s| &s.id == *sid))
                .cloned()
                .or_else(|| {
                    world
                        .doc
                        .spaces
                        .get(world.active_space_idx)
                        .map(|s| s.id.clone())
                });

            let candidate_tab = take_relocated_tab_for_terminal(
                &mut world.doc.spaces,
                &addr,
                resolved_sid.as_deref(),
                &tab,
            );

            let idx = if world.doc.spaces.is_empty() {
                None
            } else {
                Some(
                    resolved_sid
                        .as_ref()
                        .and_then(|sid| world.doc.spaces.iter().position(|s| &s.id == sid))
                        .unwrap_or_else(|| world.active_space_idx.min(world.doc.spaces.len() - 1)),
                )
            };
            if let Some(idx) = idx {
                let space = &mut world.doc.spaces[idx];
                let existing_id = space
                    .tabs
                    .iter()
                    .find(|t| {
                        let mut terms = Vec::new();
                        extract_terminals(&t.root, &mut terms);
                        terms.iter().any(|a| a == &addr)
                    })
                    .map(|t| t.id.clone());

                let chosen_tab_id = if let Some(eid) = existing_id {
                    eid
                } else {
                    let cid = candidate_tab.id.clone();
                    let anchor_idx = anchor_tab_id
                        .as_deref()
                        .and_then(|tid| space.tabs.iter().position(|t| t.id == tid))
                        .or_else(|| {
                            world
                                .active_tab_by_space
                                .get(&space.id)
                                .and_then(|tid| space.tabs.iter().position(|t| &t.id == tid))
                        })
                        .unwrap_or(cur_tab_idx);
                    let insert_at = (anchor_idx + 1).min(space.tabs.len());
                    space.tabs.insert(insert_at, candidate_tab);
                    cid
                };
                let space_id = space.id.clone();
                world.active_space_idx = idx;
                world.collapsed_spaces.remove(&space_id);
                world.active_tab_by_space.insert(space_id, chosen_tab_id);
            } else {
                let chosen_tab_id = candidate_tab.id.clone();
                world.doc.spaces.push(SharedSpace {
                    id: fallback_space_id.clone(),
                    name: String::new(),
                    folder: cwd.clone(),
                    tabs: vec![candidate_tab],
                    rest: Map::new(),
                });
                world.active_space_idx = 0;
                world.collapsed_spaces.remove(&fallback_space_id);
                world
                    .active_tab_by_space
                    .insert(fallback_space_id.clone(), chosen_tab_id);
            }
        })?;
        Ok(())
    }

    /// Create a new Space with a name and folder, plus its first Tab.
    pub fn create_new_space(&mut self, core: &CoreClient, name: &str) -> Result<()> {
        let _ = self.refresh_terminals(core);
        let cwd = self
            .active_terminal_address()
            .and_then(|addr| self.terminals.get(&addr))
            .map(|info| info.effective_cwd().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                std::env::current_dir()
                    .ok()
                    .and_then(|p| p.to_str().map(String::from))
                    .unwrap_or_else(|| "/".to_string())
            });

        let run_params = build_terminal_run_params(
            &cwd,
            Some(json!({
                "herdr.seen": "0",
            })),
            collect_forwarded_terminal_env(),
        );
        let run_res = core.call("terminal.run", run_params)?;
        let Some(info) = TerminalInfo::from_json(&run_res) else {
            return Ok(());
        };
        let addr = info.address.clone();
        self.terminals.insert(addr.clone(), info);

        let tab_id = fresh_id("tb");
        let tab = make_single_terminal_tab(&tab_id, "", &addr);
        let space_id = fresh_id("sp");
        let space_name = name.trim().to_string();

        self.mutate_doc(core, |world| {
            let candidate_tab = take_relocated_tab_for_terminal(
                &mut world.doc.spaces,
                &addr,
                Some(&space_id),
                &tab,
            );
            let chosen_tab_id = candidate_tab.id.clone();

            if !world.doc.spaces.iter().any(|s| s.id == space_id) {
                world.doc.spaces.push(SharedSpace {
                    id: space_id.clone(),
                    name: space_name.clone(),
                    folder: cwd.clone(),
                    tabs: vec![candidate_tab],
                    rest: Map::new(),
                });
            }
            if let Some(pos) = world.doc.spaces.iter().position(|s| s.id == space_id) {
                world.active_space_idx = pos;
                world.collapsed_spaces.remove(&space_id);
                let active_tid = world.doc.spaces[pos]
                    .tabs
                    .first()
                    .map(|t| t.id.clone())
                    .unwrap_or(chosen_tab_id);
                world
                    .active_tab_by_space
                    .insert(space_id.clone(), active_tid);
            }
        })?;
        Ok(())
    }

    pub fn has_tab(&self, tab_id: &str) -> bool {
        self.doc
            .spaces
            .iter()
            .any(|s| s.tabs.iter().any(|t| t.id == tab_id))
    }

    /// Close a specific Tab by ID (and kill its underlying terminal(s)).
    pub fn close_tab_by_id(&mut self, core: &CoreClient, tab_id: &str) -> Result<()> {
        let Some(tab) = self
            .doc
            .spaces
            .iter()
            .flat_map(|s| s.tabs.iter())
            .find(|t| t.id == tab_id)
            .cloned()
        else {
            return Ok(());
        };
        let closed_tab_id = tab.id.clone();
        let terms = self.tab_terminals(&tab);
        for addr in terms {
            let _ = core.call("terminal.kill", json!({ "terminal": addr }));
            self.terminals.remove(&addr);
        }
        self.mutate_doc(core, |world| {
            for s in &mut world.doc.spaces {
                s.tabs.retain(|t| t.id != closed_tab_id);
            }
        })?;
        self.reconcile_and_sync(core)?;
        Ok(())
    }

    pub fn rename_tab_by_id(
        &mut self,
        core: &CoreClient,
        tab_id: &str,
        new_name: &str,
    ) -> Result<()> {
        let target_id = tab_id.to_string();
        let trimmed = new_name.trim().to_string();
        self.mutate_doc(core, |world| {
            for space in &mut world.doc.spaces {
                if let Some(tab) = space.tabs.iter_mut().find(|t| t.id == target_id) {
                    tab.name = trimmed.clone();
                }
            }
        })?;
        Ok(())
    }

    pub fn rename_space_by_id(
        &mut self,
        core: &CoreClient,
        space_id: &str,
        new_name: &str,
    ) -> Result<()> {
        let target_id = space_id.to_string();
        let trimmed = new_name.trim().to_string();
        self.mutate_doc(core, |world| {
            if let Some(space) = world.doc.spaces.iter_mut().find(|s| s.id == target_id) {
                space.name = trimmed.clone();
            }
        })?;
        Ok(())
    }

    /// Jump to the next Tab across all Spaces that has an Agent in `Blocked` or `Done` state.
    pub fn jump_next_alert_agent(&mut self) -> bool {
        if self.doc.spaces.is_empty() {
            return false;
        }
        let mut flat: Vec<(usize, String, AgentState)> = Vec::new();
        for (si, space) in self.doc.spaces.iter().enumerate() {
            for tab in &space.tabs {
                flat.push((si, tab.id.clone(), self.tab_state(tab)));
            }
        }
        if flat.is_empty() {
            return false;
        }
        let cur_space = self.active_space_idx;
        let cur_tab_id = self.active_tab().map(|t| t.id.clone()).unwrap_or_default();
        let start = flat
            .iter()
            .position(|(si, tid, _)| *si == cur_space && *tid == cur_tab_id)
            .unwrap_or(0);

        for offset in 1..=flat.len() {
            let (si, ref tid, state) = flat[(start + offset) % flat.len()];
            if matches!(state, AgentState::Blocked | AgentState::Done) {
                self.active_space_idx = si;
                let space_id = self.doc.spaces[si].id.clone();
                self.active_tab_by_space.insert(space_id, tid.clone());
                return true;
            }
        }
        false
    }
}

/// Strictly allowlisted non-sensitive outer environment variables forwarded when `hct` spawns a
/// new `herdr-core` terminal via `terminal.run`.
///
/// Limited to Antigravity CLI's documented remote microphone loopback address (`ANTIGRAVITY_MIC`)
/// so `/record` dictation over SSH works inside newly created `hct` tabs across Linux and macOS.
const FORWARDED_TERMINAL_ENV_KEYS: &[&str] = &["ANTIGRAVITY_MIC"];

fn collect_forwarded_terminal_env() -> serde_json::Map<String, Value> {
    collect_forwarded_terminal_env_from(|key| std::env::var(key).ok())
}

fn collect_forwarded_terminal_env_from<F>(lookup: F) -> serde_json::Map<String, Value>
where
    F: Fn(&str) -> Option<String>,
{
    let mut env = serde_json::Map::new();
    for &key in FORWARDED_TERMINAL_ENV_KEYS {
        if let Some(raw) = lookup(key) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
                env.insert(key.to_string(), Value::String(trimmed.to_string()));
            }
        }
    }
    env
}

fn build_terminal_run_params(
    cwd: &str,
    labels: Option<Value>,
    forwarded_env: serde_json::Map<String, Value>,
) -> Value {
    let mut params = serde_json::Map::new();
    params.insert("cwd".to_string(), Value::String(cwd.to_string()));
    params.insert("bg".to_string(), Value::Bool(true));
    if let Some(lbls) = labels {
        params.insert("labels".to_string(), lbls);
    }
    if !forwarded_env.is_empty() {
        params.insert("env".to_string(), Value::Object(forwarded_env));
    }
    Value::Object(params)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_and_prune_terminals_in_layout_tree() {
        let mut root = json!({
            "id": "tb1",
            "type": "row",
            "children": [
                { "id": "p1", "type": "block", "content": { "terminal": "t1" } },
                { "id": "p2", "type": "block", "content": { "terminal": "t2" } }
            ]
        });
        let mut terms = Vec::new();
        extract_terminals(&root, &mut terms);
        assert_eq!(terms, vec!["t1".to_string(), "t2".to_string()]);

        let mut live = BTreeMap::new();
        live.insert(
            "t2".to_string(),
            TerminalInfo {
                address: "t2".to_string(),
                state: "live".to_string(),
                ..Default::default()
            },
        );
        prune_dead_terminals_in_node(&mut root, &live);
        let mut after = Vec::new();
        extract_terminals(&root, &mut after);
        assert_eq!(after, vec!["t2".to_string()]);
    }

    #[test]
    fn seen_turn_controls_done_vs_idle_state() {
        let mut info = TerminalInfo {
            address: "t3".to_string(),
            state: "live".to_string(),
            status_word: Some("idle".to_string()),
            turn: 2,
            seen_turn: Some(1),
            ..Default::default()
        };
        assert_eq!(info.agent_state(), AgentState::Done);
        info.seen_turn = Some(2);
        assert_eq!(info.agent_state(), AgentState::Idle);
    }

    #[test]
    fn preserves_unknown_fields_in_app_document() {
        let raw = json!({
            "spaces": [
                {
                    "id": "sp1",
                    "name": "workspace",
                    "folder": "/srv/app",
                    "future_space_field": 42,
                    "tabs": [
                        {
                            "id": "tb1",
                            "name": "main",
                            "future_tab_field": true,
                            "root": { "id": "tb1", "type": "row", "children": [] }
                        }
                    ]
                }
            ],
            "future_doc_field": "kept"
        });
        let doc: AppDocument = serde_json::from_value(raw.clone()).unwrap();
        let round_trip = serde_json::to_value(&doc).unwrap();
        assert_eq!(round_trip["future_doc_field"], "kept");
        assert_eq!(round_trip["spaces"][0]["future_space_field"], 42);
        assert_eq!(round_trip["spaces"][0]["tabs"][0]["future_tab_field"], true);
    }

    #[test]
    fn apply_core_event_updates_live_terminal_in_place_and_suppresses_echoed_noop_events() {
        let mut world = World {
            doc_version: 7,
            ..Default::default()
        };
        world.terminals.insert(
            "t1".to_string(),
            TerminalInfo {
                address: "t1".to_string(),
                state: "live".to_string(),
                cwd: "/work/repo".to_string(),
                turn: 3,
                seen_turn: Some(3),
                ..Default::default()
            },
        );

        // Foreground update mutates in-place without RPC; identical repeat is Unchanged
        let fg_ev = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "type": "foreground",
                "terminal": "t1",
                "data": { "cwd": "/work/repo/sub", "name": "codex" }
            }
        });
        assert_eq!(
            world.apply_core_event(&fg_ev),
            EventDisposition::AppliedInPlace
        );
        assert_eq!(
            world.terminals["t1"].fg_cwd.as_deref(),
            Some("/work/repo/sub")
        );
        assert_eq!(world.terminals["t1"].fg_name.as_deref(), Some("codex"));
        assert_eq!(world.apply_core_event(&fg_ev), EventDisposition::Unchanged);

        // Title and status updates mutate in-place
        let title_ev = json!({
            "params": { "type": "title", "terminal": "t1", "data": "codex · working" }
        });
        assert_eq!(
            world.apply_core_event(&title_ev),
            EventDisposition::AppliedInPlace
        );
        assert_eq!(world.terminals["t1"].title, "codex · working");

        let status_ev = json!({
            "params": {
                "type": "status",
                "terminal": "t1",
                "data": { "state": "working", "app": "codex", "msg": "thinking" }
            }
        });
        assert_eq!(
            world.apply_core_event(&status_ev),
            EventDisposition::AppliedInPlace
        );
        assert_eq!(world.terminals["t1"].agent_state(), AgentState::Working);

        // Echoed `herdr.seen` label matching local `seen_turn` is suppressed as Unchanged
        let seen_echo = json!({
            "params": {
                "type": "labels",
                "terminal": "t1",
                "data": { "herdr.seen": "3" }
            }
        });
        assert_eq!(
            world.apply_core_event(&seen_echo),
            EventDisposition::Unchanged
        );

        // Self-authored `doc` event at current version is skipped; newer version requests sync
        let own_doc_ev = json!({
            "params": {
                "type": "doc",
                "data": { "name": "herdr-app", "version": 7 }
            }
        });
        assert_eq!(
            world.apply_core_event(&own_doc_ev),
            EventDisposition::Unchanged
        );
        let remote_doc_ev = json!({
            "params": {
                "type": "doc",
                "data": { "name": "herdr-app", "version": 8 }
            }
        });
        assert_eq!(
            world.apply_core_event(&remote_doc_ev),
            EventDisposition::NeedsDocSync
        );
    }

    #[test]
    fn finishing_last_terminal_marks_world_empty_instead_of_respawning() {
        let mut world = World::default();
        world.terminals.insert(
            "t1".to_string(),
            TerminalInfo {
                address: "t1".to_string(),
                state: "live".to_string(),
                cwd: "/work/app".to_string(),
                ..Default::default()
            },
        );
        world.terminals.insert(
            "t2".to_string(),
            TerminalInfo {
                address: "t2".to_string(),
                state: "live".to_string(),
                cwd: "/work/app".to_string(),
                ..Default::default()
            },
        );
        world.doc.spaces.push(SharedSpace {
            id: "sp1".to_string(),
            name: "work".to_string(),
            folder: "/work/app".to_string(),
            tabs: vec![
                make_single_terminal_tab("tb1", "", "t1"),
                make_single_terminal_tab("tb2", "", "t2"),
            ],
            rest: Map::new(),
        });
        world.clamp_selection();
        assert!(world.has_live_tabs());
        assert!(!world.should_exit_when_empty());

        // First tab exits: session stays active with 1 live tab
        let fin_t1 = json!({
            "params": { "type": "finished", "terminal": "t1" }
        });
        assert_eq!(
            world.apply_core_event(&fin_t1),
            EventDisposition::NeedsLifecycleSync
        );
        assert!(!world.terminals.contains_key("t1"));
        assert!(world.reconcile_doc_in_place());
        assert_eq!(world.doc.spaces[0].tabs.len(), 1);
        assert_eq!(world.doc.spaces[0].tabs[0].id, "tb2");
        assert!(!world.should_exit_when_empty());

        // Last remaining tab exits (e.g. Ctrl+D): world becomes empty so hct exits cleanly
        let fin_t2 = json!({
            "params": { "type": "finished", "terminal": "t2" }
        });
        assert_eq!(
            world.apply_core_event(&fin_t2),
            EventDisposition::NeedsLifecycleSync
        );
        assert!(world.terminals.is_empty());
        assert!(world.reconcile_doc_in_place());
        assert!(world.doc.spaces[0].tabs.is_empty());
        assert!(world.should_exit_when_empty());
    }

    #[test]
    fn terminal_info_is_agent_tracks_native_hc_metadata_and_events() {
        // Parses `foreground.argv` from `terminal.list` JSON (ignoring template so post-exit kept shells aren't pinned)
        let full = TerminalInfo::from_json(&json!({
            "address": "t-meta",
            "state": "live",
            "cwd": "/work",
            "reported": true,
            "template": "review",
            "turn": 4,
            "foreground": {
                "cwd": "/work/sub",
                "name": "node",
                "argv": ["node", "/usr/local/bin/claude", "--resume"]
            },
            "status": { "state": "working", "app": "claude", "msg": "reading" }
        }))
        .unwrap();
        assert_eq!(
            full.fg_argv,
            vec!["node", "/usr/local/bin/claude", "--resume"]
        );
        assert!(full.is_agent());

        // Plain shell with OSC title/tab name heuristic traps and whitespace-only status -> false
        let plain_shell = TerminalInfo {
            address: "t-shell".to_string(),
            name: Some("claude-notes".to_string()),
            title: "~/codes/gemini-proxy".to_string(),
            fg_name: Some("zsh".to_string()),
            fg_argv: vec!["zsh".to_string()],
            status_app: Some("   ".to_string()),
            ..Default::default()
        };
        assert!(!plain_shell.is_agent());

        // Non-agent scripts or paths passed as arguments in `fg_name` / `fg_argv` -> false
        let fake_proxy = TerminalInfo {
            address: "t-proxy".to_string(),
            fg_name: Some("claude-notes".to_string()),
            fg_argv: vec![
                "python3".to_string(),
                "server.py".to_string(),
                "--app".to_string(),
                "codex".to_string(),
            ],
            ..Default::default()
        };
        assert!(!fake_proxy.is_agent());
        assert!(!fg_name_is_agent("vim ~/notes/codex"));
        assert!(!fg_name_is_agent("cat /usr/share/doc/agy"));
        assert!(!fg_name_is_agent("/usr/bin/open ~/Downloads/codex.exe"));
        assert!(!fg_name_is_agent("/usr/bin/less ~/x/claude.exe"));
        assert!(!fg_name_is_agent(r"C:\tools\vim.exe C:\notes\codex.exe"));

        // Permissive OSC 7501 reporter (`status_word`/`status_app`) -> true
        let custom_osc = TerminalInfo {
            address: "t-osc".to_string(),
            status_app: Some("aider".to_string()),
            status_word: Some("working".to_string()),
            ..Default::default()
        };
        assert!(custom_osc.is_agent());

        // Quoted, UNC, or drive-letter Windows paths containing spaces + optional arguments
        assert!(fg_name_is_agent(r"C:\Program Files\codex.exe"));
        assert!(fg_name_is_agent(r"C:\Program Files\codex.exe --resume"));
        assert!(fg_name_is_agent(
            r"\\server\share\Program Files\codex.exe --resume"
        ));
        assert!(fg_name_is_agent(r#""C:\Program Files\codex.exe" --resume"#));
        assert!(fg_name_is_agent("agy --resume"));
        let win_spaced = TerminalInfo {
            address: "t-win-spaced".to_string(),
            fg_name: Some(r"C:\Program Files\nodejs\node.exe".to_string()),
            fg_argv: vec![
                r"C:\Program Files\nodejs\node.exe".to_string(),
                r"C:\Program Files\Claude\claude.exe".to_string(),
            ],
            ..Default::default()
        };
        assert!(win_spaced.is_agent());

        // Script runtime wrapping a known coding-agent entrypoint in `fg_argv[1]` -> true
        let wrapped = TerminalInfo {
            address: "t-wrap".to_string(),
            fg_name: Some("node".to_string()),
            fg_argv: vec![
                "/usr/bin/node".to_string(),
                "/usr/local/bin/claude".to_string(),
                "--resume".to_string(),
            ],
            ..Default::default()
        };
        assert!(wrapped.is_agent());

        // `apply_core_event` updates `fg_argv` in-place, and when agent exits back to shell
        // (`status` cleared -> null even with `turn > 0`), `is_agent()` flips to false.
        let mut world = World::default();
        world.terminals.insert(
            "t1".to_string(),
            TerminalInfo {
                address: "t1".to_string(),
                state: "live".to_string(),
                turn: 3,
                ..Default::default()
            },
        );
        // `turn > 0` alone without active status or agent foreground -> false
        assert!(!world.terminals["t1"].is_agent());

        let status_active = json!({
            "params": {
                "type": "status",
                "terminal": "t1",
                "data": { "state": "working", "app": "antigravity" }
            }
        });
        assert_eq!(
            world.apply_core_event(&status_active),
            EventDisposition::AppliedInPlace
        );
        assert!(world.terminals["t1"].is_agent());

        // Foreground becomes script-wrapped claude
        let fg_wrapped = json!({
            "params": {
                "type": "foreground",
                "terminal": "t1",
                "data": { "cwd": "/work", "name": "node", "argv": ["node", "/usr/local/bin/claude", "--resume"] }
            }
        });
        assert_eq!(
            world.apply_core_event(&fg_wrapped),
            EventDisposition::AppliedInPlace
        );
        assert_eq!(
            world.terminals["t1"].fg_argv,
            vec!["node", "/usr/local/bin/claude", "--resume"]
        );

        // Agent exits via `hc` envelope (`{"status": null, "records": ..., "reported": true}`)
        // while `turn > 0`; foreground returns to `zsh` -> `AppliedInPlace` and `is_agent() == false`.
        let status_cleared = json!({
            "params": {
                "type": "status",
                "terminal": "t1",
                "data": { "status": null, "records": {}, "reported": true }
            }
        });
        assert_eq!(
            world.apply_core_event(&status_cleared),
            EventDisposition::AppliedInPlace
        );

        // Metadata-only status envelope (only `reported` / `records`, no `status` fields) -> `Unchanged`
        let status_meta_only = json!({
            "params": {
                "type": "status",
                "terminal": "t1",
                "data": { "records": {}, "reported": true }
            }
        });
        assert_eq!(
            world.apply_core_event(&status_meta_only),
            EventDisposition::Unchanged
        );

        let fg_shell = json!({
            "params": { "type": "foreground", "terminal": "t1", "data": { "cwd": "/work", "name": "zsh", "argv": ["zsh"] } }
        });
        assert_eq!(
            world.apply_core_event(&fg_shell),
            EventDisposition::AppliedInPlace
        );
        assert!(!world.terminals["t1"].is_agent());

        // Also test bare `data: null` status clearing in-place
        world.terminals.get_mut("t1").unwrap().status_app = Some("codex".to_string());
        assert!(world.terminals["t1"].is_agent());
        let status_bare_null = json!({
            "params": { "type": "status", "terminal": "t1", "data": null }
        });
        assert_eq!(
            world.apply_core_event(&status_bare_null),
            EventDisposition::AppliedInPlace
        );
        assert!(!world.terminals["t1"].is_agent());

        // Foreground cleared (`null`) clears `fg_argv` too
        let fg_null = json!({
            "params": { "type": "foreground", "terminal": "t1", "data": null }
        });
        assert_eq!(
            world.apply_core_event(&fg_null),
            EventDisposition::AppliedInPlace
        );
        assert!(world.terminals["t1"].fg_argv.is_empty());
    }

    #[test]
    fn terminal_info_parses_size_and_apply_core_event_handles_size_events() {
        let parsed = TerminalInfo::from_json(&json!({
            "address": "t1",
            "state": "live",
            "cols": 140,
            "rows": 51
        }))
        .unwrap();
        assert_eq!((parsed.cols, parsed.rows), (140, 51));

        let fallback = TerminalInfo::from_json(&json!({
            "address": "t2",
            "state": "live"
        }))
        .unwrap();
        assert_eq!((fallback.cols, fallback.rows), (0, 0));

        let mut world = World::default();
        world.terminals.insert("t1".to_string(), parsed);

        let size_ev = json!({
            "jsonrpc": "2.0",
            "method": "event",
            "params": {
                "type": "size",
                "terminal": "t1",
                "data": { "cols": 68, "rows": 23 }
            }
        });
        assert_eq!(
            world.apply_core_event(&size_ev),
            EventDisposition::TerminalResized
        );
        assert_eq!(
            (world.terminals["t1"].cols, world.terminals["t1"].rows),
            (68, 23)
        );
        // Duplicate size event is suppressed as Unchanged
        assert_eq!(
            world.apply_core_event(&size_ev),
            EventDisposition::Unchanged
        );

        // Zero or malformed size data does not corrupt dimensions
        let invalid_ev = json!({
            "params": {
                "type": "size",
                "terminal": "t1",
                "data": { "cols": 0, "rows": 23 }
            }
        });
        assert_eq!(
            world.apply_core_event(&invalid_ev),
            EventDisposition::Unchanged
        );
        assert_eq!(
            (world.terminals["t1"].cols, world.terminals["t1"].rows),
            (68, 23)
        );

        // Unknown terminal falls back to NeedsTerminalRefresh
        let unknown_ev = json!({
            "params": {
                "type": "size",
                "terminal": "t99",
                "data": { "cols": 80, "rows": 24 }
            }
        });
        assert_eq!(
            world.apply_core_event(&unknown_ev),
            EventDisposition::NeedsTerminalRefresh
        );
    }

    #[test]
    fn terminal_info_parses_status_ms_and_applies_status_event_updates() {
        let mut parsed = TerminalInfo::from_json(&json!({
            "address": "t1",
            "state": "live",
            "foreground": {
                "pid": 4242,
                "name": "agy",
                "argv": ["agy"],
                "cwd": "/work"
            },
            "status": {
                "app": "antigravity",
                "state": "done",
                "title": "Session One"
            },
            "status_ms": 1_796_103_640_344u64,
            "turn": 11
        }))
        .unwrap();
        assert_eq!(parsed.status_ms, Some(1_796_103_640_344));
        assert_eq!(parsed.fg_pid, Some(4242));
        assert_eq!(parsed.status_title.as_deref(), Some("Session One"));

        // Zero status_ms / zero fg_pid are normalized to None
        let zero_ms = TerminalInfo::from_json(&json!({
            "address": "t2",
            "state": "live",
            "foreground": { "pid": 0, "name": "zsh", "argv": ["zsh"], "cwd": "/work" },
            "status_ms": 0
        }))
        .unwrap();
        assert_eq!(zero_ms.status_ms, None);
        assert_eq!(zero_ms.fg_pid, None);

        let mut world = World::default();
        world.terminals.insert("t1".to_string(), parsed.clone());

        // Foreground event updates and clears `fg_pid` in-place
        let ev_fg = json!({
            "params": {
                "type": "foreground",
                "terminal": "t1",
                "data": { "pid": 5252, "name": "agy", "argv": ["agy"], "cwd": "/work" }
            }
        });
        assert_eq!(
            world.apply_core_event(&ev_fg),
            EventDisposition::AppliedInPlace
        );
        assert_eq!(world.terminals["t1"].fg_pid, Some(5252));

        let ev_fg_null = json!({
            "params": {
                "type": "foreground",
                "terminal": "t1",
                "data": null
            }
        });
        assert_eq!(
            world.apply_core_event(&ev_fg_null),
            EventDisposition::AppliedInPlace
        );
        assert_eq!(world.terminals["t1"].fg_pid, None);

        // Transitioning to a new status_word without `status_ms` clears stale timestamp
        let ev_working = json!({
            "params": {
                "type": "status",
                "terminal": "t1",
                "data": { "status": { "app": "antigravity", "state": "working", "title": "Session Two" } }
            }
        });
        assert_eq!(
            world.apply_core_event(&ev_working),
            EventDisposition::AppliedInPlace
        );
        assert_eq!(world.terminals["t1"].status_ms, None);
        assert_eq!(
            world.terminals["t1"].status_title.as_deref(),
            Some("Session Two")
        );

        // Status event carrying updated `status_ms` populates it in-place
        let ev_done = json!({
            "params": {
                "type": "status",
                "terminal": "t1",
                "data": {
                    "status": { "app": "antigravity", "state": "done" },
                    "status_ms": 1_796_103_900_000u64
                }
            }
        });
        assert_eq!(
            world.apply_core_event(&ev_done),
            EventDisposition::AppliedInPlace
        );
        assert_eq!(world.terminals["t1"].status_ms, Some(1_796_103_900_000));

        // Clearing status (`status: null`) clears `status_ms` and `status_title` too
        parsed.status_ms = Some(1_796_103_900_000);
        let ev_clear = json!({
            "params": {
                "type": "status",
                "terminal": "t1",
                "data": { "status": null }
            }
        });
        assert_eq!(
            world.apply_core_event(&ev_clear),
            EventDisposition::AppliedInPlace
        );
        assert_eq!(world.terminals["t1"].status_ms, None);
        assert_eq!(world.terminals["t1"].status_title, None);
    }

    #[test]
    fn smart_tab_display_name_switches_between_program_and_directory_by_space_context() {
        let mut world = World::default();
        let make_term =
            |addr: &str, cwd: &str, fg_cwd: Option<&str>, app: Option<&str>, fg: &str| {
                TerminalInfo {
                    address: addr.to_string(),
                    cwd: cwd.to_string(),
                    fg_cwd: fg_cwd.map(String::from),
                    fg_name: Some(fg.to_string()),
                    status_app: app.map(String::from),
                    ..TerminalInfo::default()
                }
            };

        world.terminals.insert(
            "t1".into(),
            make_term("t1", "/work/demo-app/", None, Some("claude"), "claude"),
        );
        world.terminals.insert(
            "t2".into(),
            make_term("t2", "/work/demo-app", None, Some("codex"), "codex"),
        );
        world.terminals.insert(
            "t3".into(),
            make_term(
                "t3",
                "/work/demo-app",
                Some("/work/other-repo"),
                Some("antigravity"),
                "agy",
            ),
        );
        world.terminals.insert(
            "t4".into(),
            make_term("t4", "/work/demo-app", Some("/home/demo"), None, "zsh"),
        );
        world.terminals.insert(
            "t5".into(),
            make_term("t5", "/work/demo-app", Some("/"), None, "zsh"),
        );
        world.terminals.insert("t6".into(), {
            let mut t = make_term("t6", "/work/other-repo", None, Some("codex"), "codex");
            t.name = Some("build".to_string());
            t
        });
        world.terminals.insert(
            "t7".into(),
            make_term("t7", "/work/other-repo", None, None, "zsh"),
        );

        let space = SharedSpace {
            id: "s1".into(),
            name: String::new(),
            folder: "/work/demo-app".into(),
            tabs: vec![
                make_single_terminal_tab("tab1", "", "t1"),
                make_single_terminal_tab("tab2", "", "t2"),
                make_single_terminal_tab("tab3", "", "t3"),
                make_single_terminal_tab("tab4", "", "t4"),
                make_single_terminal_tab("tab5", "", "t5"),
                make_single_terminal_tab("tab6", "", "t6"),
                make_single_terminal_tab("tab7", "deploy", "t7"),
            ],
            ..SharedSpace::default()
        };

        let home = Some("/home/demo");
        // Same directory as Space (ignoring trailing slash) -> keep agent/program name
        assert_eq!(world.tab_display_name_with_home(&space, 0, home), "claude");
        assert_eq!(world.tab_display_name_with_home(&space, 1, home), "codex");
        // Different directory -> show directory basename
        assert_eq!(
            world.tab_display_name_with_home(&space, 2, home),
            "other-repo"
        );
        // Home directory -> `~`, root directory -> `/`
        assert_eq!(world.tab_display_name_with_home(&space, 3, home), "~");
        assert_eq!(world.tab_display_name_with_home(&space, 4, home), "/");
        // Explicit terminal name and manual tab rename always win
        assert_eq!(world.tab_display_name_with_home(&space, 5, home), "build");
        assert_eq!(world.tab_display_name_with_home(&space, 6, home), "deploy");

        // Clearing `fg_cwd` back to Space folder restores program name dynamically
        world.terminals.get_mut("t4").unwrap().fg_cwd = None;
        assert_eq!(world.tab_display_name_with_home(&space, 3, home), "zsh");
    }

    #[test]
    fn smart_tab_display_name_disambiguates_basename_collisions_and_custom_spaces() {
        let mut world = World::default();
        let make_term = |addr: &str, cwd: &str, fg: &str| TerminalInfo {
            address: addr.to_string(),
            cwd: cwd.to_string(),
            fg_name: Some(fg.to_string()),
            ..TerminalInfo::default()
        };

        world
            .terminals
            .insert("t1".into(), make_term("t1", "/work/frontend/src", "agy"));
        world
            .terminals
            .insert("t2".into(), make_term("t2", "/work/backend/src", "agy"));
        world
            .terminals
            .insert("t3".into(), make_term("t3", "/home/demo/src", "zsh"));
        world
            .terminals
            .insert("t4".into(), make_term("t4", "/work/docs", "claude"));
        world
            .terminals
            .insert("t5".into(), make_term("t5", "/work/docs", "zsh"));

        let space = SharedSpace {
            id: "s1".into(),
            name: String::new(),
            folder: "/work/root".into(),
            tabs: vec![
                make_single_terminal_tab("tab1", "", "t1"),
                make_single_terminal_tab("tab2", "", "t2"),
                make_single_terminal_tab("tab3", "", "t3"),
                make_single_terminal_tab("tab4", "", "t4"),
                make_single_terminal_tab("tab5", "", "t5"),
            ],
            ..SharedSpace::default()
        };
        let home = Some("/home/demo");

        // Different paths sharing basename `src` include parent segment (with `~` for home)
        assert_eq!(
            world.tab_display_name_with_home(&space, 0, home),
            "frontend/src"
        );
        assert_eq!(
            world.tab_display_name_with_home(&space, 1, home),
            "backend/src"
        );
        assert_eq!(world.tab_display_name_with_home(&space, 2, home), "~/src");
        // Two tabs in the exact same non-space directory do NOT falsely disambiguate
        assert_eq!(world.tab_display_name_with_home(&space, 3, home), "docs");
        assert_eq!(world.tab_display_name_with_home(&space, 4, home), "docs");

        // Collision with Space's own displayed folder basename (`src`) disambiguates the tab
        let space_src = SharedSpace {
            id: "s2".into(),
            name: String::new(),
            folder: "/work/main/src".into(),
            tabs: vec![make_single_terminal_tab("tab1", "", "t1")],
            ..SharedSpace::default()
        };
        assert_eq!(
            world.tab_display_name_with_home(&space_src, 0, home),
            "frontend/src"
        );

        // Custom-named Space with empty folder:
        // 1) All tabs in one directory -> keep program names
        let custom_single = SharedSpace {
            id: "s3".into(),
            name: "Work".into(),
            folder: String::new(),
            tabs: vec![
                make_single_terminal_tab("tab4", "", "t4"),
                make_single_terminal_tab("tab5", "", "t5"),
            ],
            ..SharedSpace::default()
        };
        assert_eq!(
            world.tab_display_name_with_home(&custom_single, 0, home),
            "claude"
        );
        assert_eq!(
            world.tab_display_name_with_home(&custom_single, 1, home),
            "zsh"
        );

        // 2) Tabs spanning multiple directories -> every tab displays its directory name
        world
            .terminals
            .insert("t6".into(), make_term("t6", "/work/alpha", "agy"));
        world
            .terminals
            .insert("t7".into(), make_term("t7", "/work/beta", "agy"));
        let custom_multi = SharedSpace {
            id: "s4".into(),
            name: "Work".into(),
            folder: String::new(),
            tabs: vec![
                make_single_terminal_tab("tab6", "", "t6"),
                make_single_terminal_tab("tab7", "", "t7"),
            ],
            ..SharedSpace::default()
        };
        assert_eq!(
            world.tab_display_name_with_home(&custom_multi, 0, home),
            "alpha"
        );
        assert_eq!(
            world.tab_display_name_with_home(&custom_multi, 1, home),
            "beta"
        );

        // Empty space.folder + empty space.name: first tab's cwd is implicit Space reference
        let implicit_space = SharedSpace {
            id: "s5".into(),
            name: String::new(),
            folder: String::new(),
            tabs: vec![
                make_single_terminal_tab("tab6", "", "t6"),
                make_single_terminal_tab("tab7", "", "t7"),
            ],
            ..SharedSpace::default()
        };
        assert_eq!(
            world.tab_display_name_with_home(&implicit_space, 0, home),
            "agy"
        );
        assert_eq!(
            world.tab_display_name_with_home(&implicit_space, 1, home),
            "beta"
        );
    }

    #[test]
    fn smart_tab_display_name_prefers_agent_session_titles() {
        let mut world = World::default();
        let t1 = TerminalInfo {
            address: "t1".to_string(),
            cwd: "/work/demo-app".to_string(),
            fg_cwd: Some("/work/other-repo".to_string()),
            fg_name: Some("agy".to_string()),
            status_word: Some("working".to_string()),
            status_app: Some("antigravity".to_string()),
            status_title: Some("Fix the flaky test".to_string()),
            ..TerminalInfo::default()
        };
        let t2 = TerminalInfo {
            address: "t2".to_string(),
            cwd: "/work/demo-app".to_string(),
            fg_name: Some("agy".to_string()),
            status_app: Some("antigravity".to_string()),
            status_title: Some("Session Two".to_string()),
            ..TerminalInfo::default()
        };
        let t3 = TerminalInfo {
            address: "t3".to_string(),
            cwd: "/work/demo-app".to_string(),
            fg_cwd: Some("/work/backend".to_string()),
            fg_name: Some("codex".to_string()),
            // Raw OSC window title echoing the binary name: must not be shown.
            title: "codex".to_string(),
            ..TerminalInfo::default()
        };
        let t4 = TerminalInfo {
            address: "t4".to_string(),
            cwd: "/work/demo-app".to_string(),
            fg_cwd: Some("/work/docs".to_string()),
            fg_name: Some("zsh".to_string()),
            title: "docs - zsh".to_string(),
            ..TerminalInfo::default()
        };
        let t5 = TerminalInfo {
            address: "t5".to_string(),
            cwd: "/work/demo-app".to_string(),
            fg_cwd: Some("/work/alpha".to_string()),
            fg_name: Some("agy".to_string()),
            status_app: Some("antigravity".to_string()),
            ..TerminalInfo::default()
        };
        let t6 = TerminalInfo {
            address: "t6".to_string(),
            cwd: "/work/demo-app".to_string(),
            fg_name: Some("agy".to_string()),
            status_title: Some("Should not show".to_string()),
            ..TerminalInfo::default()
        };
        let t7 = TerminalInfo {
            address: "t7".to_string(),
            cwd: "/work/demo-app".to_string(),
            fg_cwd: Some("/work/beta".to_string()),
            fg_name: Some("agy".to_string()),
            status_title: Some("   ".to_string()),
            // Raw OSC window title echoing the binary name: must not be shown.
            title: "agy".to_string(),
            ..TerminalInfo::default()
        };
        let t8 = TerminalInfo {
            address: "t8".to_string(),
            cwd: "/work/demo-app".to_string(),
            fg_cwd: Some("/work/gamma".to_string()),
            fg_name: Some("agy".to_string()),
            status_app: Some("antigravity".to_string()),
            status_title: Some("Named session".to_string()),
            name: Some("build".to_string()),
            ..TerminalInfo::default()
        };
        let t9 = TerminalInfo {
            address: "t9".to_string(),
            cwd: "/work/demo-app".to_string(),
            fg_cwd: Some("/work/dup-a".to_string()),
            fg_name: Some("agy".to_string()),
            status_app: Some("antigravity".to_string()),
            status_title: Some("Session One".to_string()),
            ..TerminalInfo::default()
        };
        let t10 = TerminalInfo {
            address: "t10".to_string(),
            cwd: "/work/demo-app".to_string(),
            fg_cwd: Some("/work/dup-b".to_string()),
            fg_name: Some("agy".to_string()),
            status_app: Some("antigravity".to_string()),
            status_title: Some("Session One".to_string()),
            ..TerminalInfo::default()
        };
        let t11 = TerminalInfo {
            address: "t11".to_string(),
            cwd: "/work/demo-app".to_string(),
            fg_name: Some("agy".to_string()),
            status_app: Some("antigravity".to_string()),
            status_title: Some("Session One".to_string()),
            ..TerminalInfo::default()
        };

        for info in [&t1, &t2, &t3, &t4, &t5, &t6, &t7, &t8, &t9, &t10, &t11] {
            world.terminals.insert(info.address.clone(), info.clone());
        }

        let space = SharedSpace {
            id: "s1".into(),
            name: String::new(),
            folder: "/work/demo-app".into(),
            tabs: vec![
                make_single_terminal_tab("tab1", "", "t1"),
                make_single_terminal_tab("tab2", "", "t2"),
                make_single_terminal_tab("tab3", "", "t3"),
                make_single_terminal_tab("tab4", "", "t4"),
                make_single_terminal_tab("tab5", "", "t5"),
                make_single_terminal_tab("tab6", "my-tab", "t6"),
                make_single_terminal_tab("tab7", "", "t7"),
                make_single_terminal_tab("tab8", "", "t8"),
                make_single_terminal_tab("tab9", "", "t9"),
                make_single_terminal_tab("tab10", "", "t10"),
            ],
            ..SharedSpace::default()
        };
        let home = Some("/home/demo");

        // `status.title` beats a different directory's short name
        assert_eq!(
            world.tab_display_name_with_home(&space, 0, home),
            "Fix the flaky test"
        );
        // `status.title` beats the Space-folder program name
        assert_eq!(
            world.tab_display_name_with_home(&space, 1, home),
            "Session Two"
        );
        // Agent without `status.title` ignores a program-name OSC `title`
        assert_eq!(world.tab_display_name_with_home(&space, 2, home), "backend");
        // Plain shell keeps the directory short name, not its OSC title
        assert_eq!(world.tab_display_name_with_home(&space, 3, home), "docs");
        // Agent without any session title keeps the old directory behaviour
        assert_eq!(world.tab_display_name_with_home(&space, 4, home), "alpha");
        // Manual tab rename always wins
        assert_eq!(world.tab_display_name_with_home(&space, 5, home), "my-tab");
        // Whitespace-only `status.title` falls through; OSC `title` still ignored
        assert_eq!(world.tab_display_name_with_home(&space, 6, home), "beta");
        // Explicit terminal name beats the session title
        assert_eq!(world.tab_display_name_with_home(&space, 7, home), "build");
        // Duplicate session titles in one Space fall back to directory names
        assert_eq!(world.tab_display_name_with_home(&space, 8, home), "dup-a");
        assert_eq!(world.tab_display_name_with_home(&space, 9, home), "dup-b");

        // The same session title in a different Space is not a duplicate
        let other_space = SharedSpace {
            id: "s2".into(),
            name: String::new(),
            folder: "/work/demo-app".into(),
            tabs: vec![make_single_terminal_tab("tab11", "", "t11")],
            ..SharedSpace::default()
        };
        assert_eq!(
            world.tab_display_name_with_home(&other_space, 0, home),
            "Session One"
        );

        // Clearing the status title falls back to the directory short name
        world.terminals.get_mut("t1").unwrap().status_title = None;
        assert_eq!(
            world.tab_display_name_with_home(&space, 0, home),
            "other-repo"
        );
    }

    #[test]
    fn smart_tab_display_name_duplicate_check_ignores_siblings_that_do_not_render_the_title() {
        let mut world = World::default();
        let make_agent = |addr: &str, fg_cwd: &str| TerminalInfo {
            address: addr.to_string(),
            cwd: "/work/demo-app".to_string(),
            fg_cwd: Some(fg_cwd.to_string()),
            fg_name: Some("agy".to_string()),
            status_app: Some("antigravity".to_string()),
            status_title: Some("Shared Title".to_string()),
            ..TerminalInfo::default()
        };

        // The only tab that would actually render "Shared Title"
        world
            .terminals
            .insert("t1".into(), make_agent("t1", "/work/uniq-a"));
        // Same title, but the tab is manually renamed, so it never shows the title
        world
            .terminals
            .insert("t2".into(), make_agent("t2", "/work/uniq-b"));
        // Same title, but the terminal has an explicit name, so it never shows the title
        let mut t3 = make_agent("t3", "/work/uniq-c");
        t3.name = Some("named".to_string());
        world.terminals.insert("t3".into(), t3);
        // Stale `status_title` on a plain shell: not an agent, never renders a title
        let t4 = TerminalInfo {
            address: "t4".to_string(),
            cwd: "/work/demo-app".to_string(),
            fg_cwd: Some("/work/uniq-d".to_string()),
            fg_name: Some("zsh".to_string()),
            status_title: Some("Shared Title".to_string()),
            ..TerminalInfo::default()
        };
        world.terminals.insert("t4".into(), t4);
        // A genuine duplicate pair in another Space: both agent, both unnamed
        world
            .terminals
            .insert("t5".into(), make_agent("t5", "/work/dup-c"));
        world
            .terminals
            .insert("t6".into(), make_agent("t6", "/work/dup-d"));

        let space = SharedSpace {
            id: "s1".into(),
            name: String::new(),
            folder: "/work/demo-app".into(),
            tabs: vec![
                make_single_terminal_tab("tab1", "", "t1"),
                make_single_terminal_tab("tab2", "manual", "t2"),
                make_single_terminal_tab("tab3", "", "t3"),
                make_single_terminal_tab("tab4", "", "t4"),
            ],
            ..SharedSpace::default()
        };
        let home = Some("/home/demo");

        // None of the siblings renders the title, so this tab keeps it
        assert_eq!(
            world.tab_display_name_with_home(&space, 0, home),
            "Shared Title"
        );
        assert_eq!(world.tab_display_name_with_home(&space, 1, home), "manual");
        assert_eq!(world.tab_display_name_with_home(&space, 2, home), "named");
        assert_eq!(world.tab_display_name_with_home(&space, 3, home), "uniq-d");

        let dup_space = SharedSpace {
            id: "s2".into(),
            name: String::new(),
            folder: "/work/demo-app".into(),
            tabs: vec![
                make_single_terminal_tab("tab5", "", "t5"),
                make_single_terminal_tab("tab6", "", "t6"),
            ],
            ..SharedSpace::default()
        };
        assert_eq!(
            world.tab_display_name_with_home(&dup_space, 0, home),
            "dup-c"
        );
        assert_eq!(
            world.tab_display_name_with_home(&dup_space, 1, home),
            "dup-d"
        );
    }

    #[test]
    fn forwarded_terminal_env_only_passes_valid_allowlisted_vars() {
        let forwarded = collect_forwarded_terminal_env_from(|key| match key {
            "ANTIGRAVITY_MIC" => Some(" 127.0.0.1:24713 ".to_string()),
            "OPENAI_API_KEY" => Some("secret".to_string()),
            _ => None,
        });
        assert_eq!(forwarded.len(), 1);
        assert_eq!(
            forwarded.get("ANTIGRAVITY_MIC"),
            Some(&Value::String("127.0.0.1:24713".to_string()))
        );
        assert!(!forwarded.contains_key("OPENAI_API_KEY"));

        let blank = collect_forwarded_terminal_env_from(|_| Some("   ".to_string()));
        assert!(blank.is_empty());

        let with_control =
            collect_forwarded_terminal_env_from(|_| Some("127.0.0.1:24713\nfoo".to_string()));
        assert!(with_control.is_empty());
    }

    #[test]
    fn build_terminal_run_params_omits_empty_env_and_includes_forwarded_mic() {
        let plain = build_terminal_run_params("/work/demo", None, serde_json::Map::new());
        assert_eq!(plain, json!({ "cwd": "/work/demo", "bg": true }));

        let forwarded = collect_forwarded_terminal_env_from(|key| {
            (key == "ANTIGRAVITY_MIC").then(|| "127.0.0.1:24713".to_string())
        });
        let with_env =
            build_terminal_run_params("/work/demo", Some(json!({ "herdr.seen": "0" })), forwarded);
        assert_eq!(
            with_env,
            json!({
                "cwd": "/work/demo",
                "bg": true,
                "labels": { "herdr.seen": "0" },
                "env": { "ANTIGRAVITY_MIC": "127.0.0.1:24713" }
            })
        );
    }

    #[test]
    fn create_new_tab_updates_active_space_idx_when_preceding_empty_or_relocated_space_is_pruned() {
        use std::sync::{Arc, Mutex};

        // Case 1: Preceding empty space `sp0` is pruned during `create_new_tab` while `sp1` is active.
        // `active_space_idx` must shift from 1 to 0 so the user stays in `sp1` rather than drifting to `sp2`.
        let saved_doc: Arc<Mutex<Option<Value>>> = Arc::new(Mutex::new(None));
        let saved_doc_cb = Arc::clone(&saved_doc);
        let core = CoreClient::with_mock_rpc(move |method, params| match method {
            "terminal.list" => Ok(json!({
                "terminals": [
                    { "address": "t1", "state": "live", "cwd": "/work/b" },
                    { "address": "t2", "state": "live", "cwd": "/work/c" }
                ]
            })),
            "terminal.run" => Ok(json!({
                "address": "t3",
                "state": "live",
                "cwd": params.get("cwd").and_then(Value::as_str).unwrap_or("/work/b")
            })),
            "doc.set" => {
                *saved_doc_cb.lock().unwrap() = params.get("value").cloned();
                Ok(json!({ "version": 2 }))
            }
            other => anyhow::bail!("unexpected rpc: {other}"),
        });

        let mut world = World {
            doc_version: 1,
            active_space_idx: 1,
            ..Default::default()
        };
        world.terminals.insert(
            "t1".to_string(),
            TerminalInfo {
                address: "t1".to_string(),
                state: "live".to_string(),
                cwd: "/work/b".to_string(),
                ..Default::default()
            },
        );
        world.terminals.insert(
            "t2".to_string(),
            TerminalInfo {
                address: "t2".to_string(),
                state: "live".to_string(),
                cwd: "/work/c".to_string(),
                ..Default::default()
            },
        );
        world.doc.spaces = vec![
            SharedSpace {
                id: "sp0".to_string(),
                name: "empty".to_string(),
                folder: "/work/a".to_string(),
                tabs: vec![],
                rest: Map::new(),
            },
            SharedSpace {
                id: "sp1".to_string(),
                name: "target".to_string(),
                folder: "/work/b".to_string(),
                tabs: vec![make_single_terminal_tab("tb1", "", "t1")],
                rest: Map::new(),
            },
            SharedSpace {
                id: "sp2".to_string(),
                name: "neighbor".to_string(),
                folder: "/work/c".to_string(),
                tabs: vec![make_single_terminal_tab("tb2", "", "t2")],
                rest: Map::new(),
            },
        ];
        world.active_tab_by_space.insert("sp1".into(), "tb1".into());
        world.active_tab_by_space.insert("sp2".into(), "tb2".into());

        world.create_new_tab(&core).unwrap();
        assert_eq!(world.doc.spaces.len(), 2);
        assert_eq!(world.active_space_idx, 0);
        assert_eq!(world.active_space().unwrap().id, "sp1");
        assert_eq!(world.active_terminal_address().as_deref(), Some("t3"));
        assert_eq!(world.doc.spaces[0].tabs.len(), 2);
        assert_eq!(world.doc.spaces[1].id, "sp2");
        assert_eq!(world.doc.spaces[1].tabs.len(), 1);
        assert!(saved_doc.lock().unwrap().is_some());

        // Case 2: CAS conflict where another client auto-adopted `t4` into a temporary preceding space
        // `[sp_auto(t4), sp1(t1), sp2(t2)]`. Relocating `t4` removes `sp_auto`, shifts `sp1` to index 0,
        // and must keep `active_space_idx` pointing to `sp1`.
        let set_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let set_calls_cb = Arc::clone(&set_calls);
        let core_cas = CoreClient::with_mock_rpc(move |method, params| match method {
            "terminal.list" => Ok(json!({
                "terminals": [
                    { "address": "t1", "state": "live", "cwd": "/work/b" },
                    { "address": "t2", "state": "live", "cwd": "/work/c" },
                    { "address": "t4", "state": "live", "cwd": "/work/b" }
                ]
            })),
            "terminal.run" => Ok(json!({
                "address": "t4",
                "state": "live",
                "cwd": "/work/b"
            })),
            "doc.get" => Ok(json!({
                "version": 5,
                "value": {
                    "spaces": [
                        {
                            "id": "sp_auto",
                            "name": "auto",
                            "folder": "/work/b",
                            "tabs": [make_single_terminal_tab("tb_auto", "", "t4")]
                        },
                        {
                            "id": "sp1",
                            "name": "target",
                            "folder": "/work/b",
                            "tabs": [make_single_terminal_tab("tb1", "", "t1")]
                        },
                        {
                            "id": "sp2",
                            "name": "neighbor",
                            "folder": "/work/c",
                            "tabs": [make_single_terminal_tab("tb2", "", "t2")]
                        }
                    ]
                }
            })),
            "doc.set" => {
                let n = set_calls_cb.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if n == 0 {
                    anyhow::bail!("conflict: stale version");
                }
                assert_eq!(params.get("version").and_then(Value::as_u64), Some(5));
                Ok(json!({ "version": 6 }))
            }
            other => anyhow::bail!("unexpected rpc: {other}"),
        });

        let mut world_cas = World {
            doc_version: 4,
            active_space_idx: 0,
            ..Default::default()
        };
        world_cas.terminals.insert(
            "t1".to_string(),
            TerminalInfo {
                address: "t1".to_string(),
                state: "live".to_string(),
                cwd: "/work/b".to_string(),
                ..Default::default()
            },
        );
        world_cas.terminals.insert(
            "t2".to_string(),
            TerminalInfo {
                address: "t2".to_string(),
                state: "live".to_string(),
                cwd: "/work/c".to_string(),
                ..Default::default()
            },
        );
        world_cas.doc.spaces = vec![
            SharedSpace {
                id: "sp1".to_string(),
                name: "target".to_string(),
                folder: "/work/b".to_string(),
                tabs: vec![make_single_terminal_tab("tb1", "", "t1")],
                rest: Map::new(),
            },
            SharedSpace {
                id: "sp2".to_string(),
                name: "neighbor".to_string(),
                folder: "/work/c".to_string(),
                tabs: vec![make_single_terminal_tab("tb2", "", "t2")],
                rest: Map::new(),
            },
        ];
        world_cas
            .active_tab_by_space
            .insert("sp1".into(), "tb1".into());
        world_cas
            .active_tab_by_space
            .insert("sp2".into(), "tb2".into());

        world_cas.create_new_tab(&core_cas).unwrap();
        assert_eq!(set_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(world_cas.doc_version, 6);
        assert_eq!(world_cas.active_space_idx, 0);
        assert_eq!(world_cas.active_space().unwrap().id, "sp1");
        assert_eq!(world_cas.active_terminal_address().as_deref(), Some("t4"));
        assert_eq!(world_cas.doc.spaces.len(), 2);
        assert_eq!(world_cas.doc.spaces[0].tabs.len(), 2);
        assert_eq!(world_cas.doc.spaces[1].id, "sp2");
    }

    #[test]
    fn reconcile_and_sync_prefers_active_space_on_shared_folder_and_skips_noop_cas_write() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        // 1. Orphan adoption prefers the active Space when two Spaces share the same folder,
        //    and also falls back to the active Space when no Space folder matches.
        let mut world = World {
            active_space_idx: 1,
            ..Default::default()
        };
        for (addr, cwd) in [
            ("t1", "/work/shared"),
            ("t2", "/work/shared"),
            ("t3", "/work/shared"),
            ("t4", "/work/unmatched"),
        ] {
            world.terminals.insert(
                addr.to_string(),
                TerminalInfo {
                    address: addr.to_string(),
                    state: "live".to_string(),
                    cwd: cwd.to_string(),
                    ..Default::default()
                },
            );
        }
        world.doc.spaces = vec![
            SharedSpace {
                id: "sp0".to_string(),
                name: "first".to_string(),
                folder: "/work/shared".to_string(),
                tabs: vec![make_single_terminal_tab("tb1", "", "t1")],
                rest: Map::new(),
            },
            SharedSpace {
                id: "sp1".to_string(),
                name: "second".to_string(),
                folder: "/work/shared".to_string(),
                tabs: vec![make_single_terminal_tab("tb2", "", "t2")],
                rest: Map::new(),
            },
        ];
        assert!(world.reconcile_doc_in_place());
        assert_eq!(world.doc.spaces[0].tabs.len(), 1);
        assert_eq!(world.doc.spaces[1].tabs.len(), 3);

        // 2. On CAS conflict during `reconcile_and_sync`, if the fetched remote doc already
        //    assigns the orphan terminal into another space, skip issuing a redundant `doc.set`.
        let doc_set_calls = Arc::new(AtomicUsize::new(0));
        let doc_set_cb = Arc::clone(&doc_set_calls);
        let core = CoreClient::with_mock_rpc(move |method, _params| match method {
            "doc.set" => {
                doc_set_cb.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("conflict: remote already updated");
            }
            "doc.get" => Ok(json!({
                "version": 11,
                "value": {
                    "spaces": [
                        {
                            "id": "sp0",
                            "name": "first",
                            "folder": "/work/shared",
                            "tabs": [make_single_terminal_tab("tb1", "", "t1")]
                        },
                        {
                            "id": "sp1",
                            "name": "second",
                            "folder": "/work/shared",
                            "tabs": [
                                make_single_terminal_tab("tb2", "", "t2"),
                                make_single_terminal_tab("tb9", "", "t9")
                            ]
                        }
                    ]
                }
            })),
            other => anyhow::bail!("unexpected rpc: {other}"),
        });

        let mut bg_world = World {
            doc_version: 10,
            active_space_idx: 0,
            ..Default::default()
        };
        for addr in ["t1", "t2", "t9"] {
            bg_world.terminals.insert(
                addr.to_string(),
                TerminalInfo {
                    address: addr.to_string(),
                    state: "live".to_string(),
                    cwd: "/work/shared".to_string(),
                    ..Default::default()
                },
            );
        }
        bg_world.doc.spaces = vec![
            SharedSpace {
                id: "sp0".to_string(),
                name: "first".to_string(),
                folder: "/work/shared".to_string(),
                tabs: vec![make_single_terminal_tab("tb1", "", "t1")],
                rest: Map::new(),
            },
            SharedSpace {
                id: "sp1".to_string(),
                name: "second".to_string(),
                folder: "/work/shared".to_string(),
                tabs: vec![make_single_terminal_tab("tb2", "", "t2")],
                rest: Map::new(),
            },
        ];

        let synced = bg_world.reconcile_and_sync(&core).unwrap();
        assert!(!synced);
        assert_eq!(doc_set_calls.load(Ordering::SeqCst), 1);
        assert_eq!(bg_world.doc_version, 11);
        assert_eq!(bg_world.doc.spaces[0].tabs.len(), 1);
        assert_eq!(bg_world.doc.spaces[1].tabs.len(), 2);
    }

    #[test]
    fn mutate_doc_cas_exhaustion_keeps_local_doc_consistent_with_remote() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let set_calls = Arc::new(AtomicUsize::new(0));
        let set_calls_cb = Arc::clone(&set_calls);
        let core = CoreClient::with_mock_rpc(move |method, _params| match method {
            "doc.set" => {
                set_calls_cb.fetch_add(1, Ordering::SeqCst);
                anyhow::bail!("conflict: persistent remote contention");
            }
            "doc.get" => Ok(json!({
                "version": 42,
                "value": {
                    "spaces": [
                        {
                            "id": "sp1",
                            "name": "remote-name",
                            "folder": "/work/app",
                            "tabs": [make_single_terminal_tab("tb1", "", "t1")]
                        }
                    ]
                }
            })),
            other => anyhow::bail!("unexpected rpc: {other}"),
        });

        let mut world = World {
            doc_version: 1,
            active_space_idx: 0,
            ..Default::default()
        };
        world.terminals.insert(
            "t1".to_string(),
            TerminalInfo {
                address: "t1".to_string(),
                state: "live".to_string(),
                cwd: "/work/app".to_string(),
                ..Default::default()
            },
        );
        world.doc.spaces = vec![SharedSpace {
            id: "sp1".to_string(),
            name: "local-old".to_string(),
            folder: "/work/app".to_string(),
            tabs: vec![make_single_terminal_tab("tb1", "", "t1")],
            rest: Map::new(),
        }];

        let err = world
            .rename_space_by_id(&core, "sp1", "unpersisted-local-edit")
            .unwrap_err();
        assert!(err.to_string().starts_with("conflict:"));
        assert_eq!(set_calls.load(Ordering::SeqCst), DOC_CAS_MAX_ATTEMPTS);
        assert_eq!(world.doc_version, 42);
        // Local doc must match the persisted remote doc rather than keeping an unpersisted edit.
        assert_eq!(world.doc.spaces[0].name, "remote-name");
    }

    #[test]
    fn create_new_tab_handles_empty_doc_out_of_bounds_idx_and_rebase_anchor_tab() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        // 1. Empty `doc.spaces` creates a fallback Space so the spawned terminal is never dropped.
        let core_empty = CoreClient::with_mock_rpc(move |method, _params| match method {
            "terminal.list" => Ok(json!({ "terminals": [] })),
            "terminal.run" => Ok(json!({
                "address": "t1",
                "state": "live",
                "cwd": "/work/fresh"
            })),
            "doc.set" => Ok(json!({ "version": 2 })),
            other => anyhow::bail!("unexpected rpc: {other}"),
        });
        let mut empty_world = World {
            doc_version: 1,
            active_space_idx: 3,
            ..Default::default()
        };
        empty_world.create_new_tab(&core_empty).unwrap();
        assert_eq!(empty_world.doc.spaces.len(), 1);
        assert_eq!(empty_world.active_space_idx, 0);
        assert_eq!(empty_world.doc.spaces[0].tabs.len(), 1);
        assert_eq!(empty_world.active_terminal_address().as_deref(), Some("t1"));

        // 2. CAS rebase where an earlier tab was inserted before the user's active tab `tb1`:
        //    inserts immediately after `tb1` (at index 2) rather than stale index 1.
        let set_calls = Arc::new(AtomicUsize::new(0));
        let set_calls_cb = Arc::clone(&set_calls);
        let core_anchor = CoreClient::with_mock_rpc(move |method, _params| match method {
            "terminal.list" => Ok(json!({
                "terminals": [
                    { "address": "t0", "state": "live", "cwd": "/work/app" },
                    { "address": "t1", "state": "live", "cwd": "/work/app" },
                    { "address": "t2", "state": "live", "cwd": "/work/app" }
                ]
            })),
            "terminal.run" => Ok(json!({
                "address": "t3",
                "state": "live",
                "cwd": "/work/app"
            })),
            "doc.get" => Ok(json!({
                "version": 9,
                "value": {
                    "spaces": [
                        {
                            "id": "sp1",
                            "name": "app",
                            "folder": "/work/app",
                            "tabs": [
                                make_single_terminal_tab("tb0", "", "t0"),
                                make_single_terminal_tab("tb1", "", "t1"),
                                make_single_terminal_tab("tb2", "", "t2")
                            ]
                        }
                    ]
                }
            })),
            "doc.set" => {
                if set_calls_cb.fetch_add(1, Ordering::SeqCst) == 0 {
                    anyhow::bail!("conflict: remote inserted tab");
                }
                Ok(json!({ "version": 10 }))
            }
            other => anyhow::bail!("unexpected rpc: {other}"),
        });
        let mut world_anchor = World {
            doc_version: 8,
            active_space_idx: 0,
            ..Default::default()
        };
        for addr in ["t0", "t1", "t2"] {
            world_anchor.terminals.insert(
                addr.to_string(),
                TerminalInfo {
                    address: addr.to_string(),
                    state: "live".to_string(),
                    cwd: "/work/app".to_string(),
                    ..Default::default()
                },
            );
        }
        world_anchor.doc.spaces = vec![SharedSpace {
            id: "sp1".to_string(),
            name: "app".to_string(),
            folder: "/work/app".to_string(),
            tabs: vec![
                make_single_terminal_tab("tb1", "", "t1"),
                make_single_terminal_tab("tb2", "", "t2"),
            ],
            rest: Map::new(),
        }];
        world_anchor
            .active_tab_by_space
            .insert("sp1".into(), "tb1".into());

        world_anchor.create_new_tab(&core_anchor).unwrap();
        let tab_terms: Vec<String> = world_anchor.doc.spaces[0]
            .tabs
            .iter()
            .map(|t| world_anchor.active_terminal_for_tab(t).unwrap())
            .collect();
        assert_eq!(tab_terms, vec!["t0", "t1", "t3", "t2"]);
        assert_eq!(
            world_anchor.active_terminal_address().as_deref(),
            Some("t3")
        );
    }
}
