//! Focused-agent quota & usage tracker for the 1-row read-only bottom status bar.
//! Collects 5h / 7d / daily quota usage strictly from local agent logs, databases, and files
//! in a background worker thread so TUI rendering never blocks and no OAuth credentials,
//! system keyrings, binaries, or external network endpoints are accessed.

use crate::keys::QuotaFileConfig;
use crate::model::{AgentState, TerminalInfo, World};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CACHE_TTL: Duration = Duration::from_secs(10);
const EMPTY_RETRY_TTL: Duration = Duration::from_secs(5);
const QUOTA_LOCAL_HELPER_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_HELPER_STDOUT_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentKind {
    Codex,
    Claude,
    OpenCode,
    Antigravity,
    Freebuff,
}

impl AgentKind {
    pub fn display_name(self) -> &'static str {
        match self {
            AgentKind::Codex => "Codex",
            AgentKind::Claude => "Claude",
            AgentKind::OpenCode => "OpenCode",
            AgentKind::Antigravity => "Antigravity",
            AgentKind::Freebuff => "Freebuff",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct QuotaMetric {
    pub window_label: String,
    /// Remaining percentage (`0.0..=100.0`).
    pub remaining_percent: f64,
    /// Optional usage-only display text (e.g. `"21.1M"` or `"559步"`).
    /// When present, the bottom bar renders this value directly without a progress bar or `%`.
    pub value_text: Option<String>,
    /// Optional compact suffix such as reset countdown (`"2h14m"`) or count (`"28/200 · 142k"`).
    pub detail: Option<String>,
}

impl QuotaMetric {
    pub fn usage(
        window_label: impl Into<String>,
        value_text: impl Into<String>,
        detail: Option<String>,
    ) -> Self {
        Self {
            window_label: window_label.into(),
            remaining_percent: 0.0,
            value_text: Some(value_text.into()),
            detail,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextUsage {
    pub tokens: u64,
    pub window: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentQuota {
    pub agent: AgentKind,
    pub metrics: Vec<QuotaMetric>,
    pub context: Option<ContextUsage>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct AgySessionHint {
    pub conversation_id: Option<String>,
    pub pinned_session_id: Option<String>,
    pub terminal_id: Option<String>,
    pub session_scope: Option<String>,
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub status_secs: Option<u64>,
    pub working_since_secs: Option<u64>,
    pub is_working: bool,
}

type CacheKey = (AgentKind, Option<String>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct PinnedSession {
    session_id: String,
    cwd: Option<PathBuf>,
    fg_argv: Vec<String>,
    fg_pid: Option<u32>,
    last_turn: u64,
}

#[derive(Clone, Debug)]
struct QuotaRequest {
    cache_key: CacheKey,
    kind: AgentKind,
    agy_hint: Option<AgySessionHint>,
    generation: u64,
    cwd_path: Option<PathBuf>,
    fg_argv: Vec<String>,
    fg_pid: Option<u32>,
    turn: u64,
    was_settled: bool,
    had_explicit_id: bool,
}

#[derive(Clone, Debug, PartialEq)]
enum QuotaFetchOutcome {
    /// Definitive quota snapshot (possibly empty when credentials/files are absent or a session
    /// such as Freebuff has expired and must clear any previously cached metrics).
    Authoritative {
        metrics: Vec<QuotaMetric>,
        context: Option<ContextUsage>,
        resolved_session_id: Option<String>,
    },
    /// Local SQLite helper timed out or transiently failed; retain last-known-good cached metrics
    /// if present and retry shortly.
    TransientError,
}

struct CacheEntry {
    fetched_at: Instant,
    ttl: Duration,
    quota: AgentQuota,
}

#[derive(Default)]
struct TrackerState {
    cache: HashMap<CacheKey, CacheEntry>,
    in_flight: HashSet<CacheKey>,
    generations: HashMap<CacheKey, u64>,
    pinned_sessions: HashMap<CacheKey, PinnedSession>,
}

fn effective_terminal_cwd(info: &TerminalInfo) -> Option<&str> {
    info.fg_cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let c = info.cwd.trim();
            (!c.is_empty()).then_some(c)
        })
}

fn sync_terminal_pin_locked(guard: &mut TrackerState, addr: &str, info: Option<&TerminalInfo>) {
    let cur_kind = info.and_then(detect_agent_from_terminal);
    let is_exited = info.is_some_and(|i| {
        i.state.eq_ignore_ascii_case("finished")
            || i.state.eq_ignore_ascii_case("exited")
            || i.state.eq_ignore_ascii_case("dead")
    });
    let cur_cwd = info
        .and_then(effective_terminal_cwd)
        .map(canonicalize_or_normalize_path);

    let stale_keys: Vec<CacheKey> = guard
        .pinned_sessions
        .iter()
        .filter_map(|(key, pinned)| {
            if key.1.as_deref() != Some(addr) {
                return None;
            }
            let invalid = info.is_none()
                || is_exited
                || cur_kind != Some(key.0)
                || pinned.cwd != cur_cwd
                || info.is_some_and(|i| {
                    i.turn < pinned.last_turn
                        || i.fg_argv != pinned.fg_argv
                        || i.fg_pid != pinned.fg_pid
                });
            invalid.then(|| key.clone())
        })
        .collect();

    for key in stale_keys {
        guard.pinned_sessions.remove(&key);
        let next_gen = guard.generations.get(&key).copied().unwrap_or(0) + 1;
        guard.generations.insert(key.clone(), next_gen);
        if let Some(entry) = guard.cache.get_mut(&key) {
            entry.ttl = Duration::ZERO;
            entry.quota.context = None;
        }
    }
}

pub struct UsageTracker {
    state: Arc<Mutex<TrackerState>>,
    revision: Arc<AtomicU64>,
    req_tx: SyncSender<QuotaRequest>,
    session_scope: String,
}

impl UsageTracker {
    #[allow(dead_code)]
    pub fn new(cfg: QuotaFileConfig) -> Self {
        Self::new_with_waker(cfg, || {})
    }

    pub fn new_with_waker<F>(cfg: QuotaFileConfig, waker: F) -> Self
    where
        F: Fn() + Send + 'static,
    {
        Self::new_with_waker_and_session(cfg, None, waker)
    }

    pub fn new_with_waker_and_session<F>(
        cfg: QuotaFileConfig,
        session_scope: Option<String>,
        waker: F,
    ) -> Self
    where
        F: Fn() + Send + 'static,
    {
        let mut tracker = Self::new_with_collector(
            move |kind, agy_hint, claude_cache, agy_cache| {
                collect_quota_for_agent(kind, agy_hint, &cfg, claude_cache, agy_cache)
            },
            waker,
        );
        if let Some(scope) = session_scope
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            tracker.session_scope = scope;
        }
        tracker
    }

    fn new_with_collector<C, F>(mut collector: C, waker: F) -> Self
    where
        C: FnMut(
                AgentKind,
                Option<&AgySessionHint>,
                &mut ClaudeFileCache,
                &mut AgyFileCache,
            ) -> QuotaFetchOutcome
            + Send
            + 'static,
        F: Fn() + Send + 'static,
    {
        let state = Arc::new(Mutex::new(TrackerState::default()));
        let revision = Arc::new(AtomicU64::new(0));
        let (req_tx, req_rx) = mpsc::sync_channel::<QuotaRequest>(16);
        let state_bg = Arc::clone(&state);
        let rev_bg = Arc::clone(&revision);

        std::thread::spawn(move || {
            let mut claude_cache = ClaudeFileCache::default();
            let mut agy_cache = AgyFileCache::default();
            while let Ok(req) = req_rx.recv() {
                let should_collect = {
                    let guard = state_bg.lock().unwrap();
                    guard
                        .cache
                        .get(&req.cache_key)
                        .is_none_or(|entry| entry.fetched_at.elapsed() >= entry.ttl)
                };
                if !should_collect {
                    let mut guard = state_bg.lock().unwrap();
                    guard.in_flight.remove(&req.cache_key);
                    continue;
                }
                let outcome = collector(
                    req.kind,
                    req.agy_hint.as_ref(),
                    &mut claude_cache,
                    &mut agy_cache,
                );
                let normal_ttl = CACHE_TTL;
                {
                    let mut guard = state_bg.lock().unwrap();
                    guard.in_flight.remove(&req.cache_key);
                    let now = Instant::now();
                    let cur_gen = guard.generations.get(&req.cache_key).copied().unwrap_or(0);
                    let invalidated_midflight = cur_gen != req.generation;
                    let next_entry = match outcome {
                        QuotaFetchOutcome::Authoritative {
                            metrics,
                            context,
                            resolved_session_id,
                        } => {
                            let ttl = if invalidated_midflight {
                                Duration::ZERO
                            } else if metrics.is_empty() && context.is_none() {
                                EMPTY_RETRY_TTL
                            } else {
                                normal_ttl
                            };
                            if !invalidated_midflight && !req.had_explicit_id {
                                if let Some(sid) = resolved_session_id {
                                    let should_pin = req.was_settled
                                        || guard.pinned_sessions.get(&req.cache_key).is_none_or(
                                            |prev| {
                                                prev.cwd == req.cwd_path
                                                    && prev.fg_argv == req.fg_argv
                                                    && prev.fg_pid == req.fg_pid
                                                    && req.turn >= prev.last_turn
                                            },
                                        );
                                    if should_pin {
                                        guard.pinned_sessions.insert(
                                            req.cache_key.clone(),
                                            PinnedSession {
                                                session_id: sid,
                                                cwd: req.cwd_path.clone(),
                                                fg_argv: req.fg_argv.clone(),
                                                fg_pid: req.fg_pid,
                                                last_turn: req.turn,
                                            },
                                        );
                                    }
                                } else if req.was_settled {
                                    guard.pinned_sessions.remove(&req.cache_key);
                                }
                            }
                            CacheEntry {
                                fetched_at: now,
                                ttl,
                                quota: AgentQuota {
                                    agent: req.kind,
                                    metrics,
                                    context: if invalidated_midflight { None } else { context },
                                },
                            }
                        }
                        QuotaFetchOutcome::TransientError => {
                            if let Some(prev) = guard
                                .cache
                                .get(&req.cache_key)
                                .filter(|e| !e.quota.metrics.is_empty())
                            {
                                CacheEntry {
                                    fetched_at: now,
                                    ttl: if invalidated_midflight {
                                        Duration::ZERO
                                    } else {
                                        EMPTY_RETRY_TTL
                                    },
                                    quota: AgentQuota {
                                        agent: prev.quota.agent,
                                        metrics: prev.quota.metrics.clone(),
                                        context: if invalidated_midflight {
                                            None
                                        } else {
                                            prev.quota.context
                                        },
                                    },
                                }
                            } else {
                                CacheEntry {
                                    fetched_at: now,
                                    ttl: if invalidated_midflight {
                                        Duration::ZERO
                                    } else {
                                        EMPTY_RETRY_TTL
                                    },
                                    quota: AgentQuota {
                                        agent: req.kind,
                                        metrics: Vec::new(),
                                        context: None,
                                    },
                                }
                            }
                        }
                    };
                    if guard.cache.len() > 64 {
                        let st = &mut *guard;
                        st.cache.retain(|_, entry| {
                            entry.fetched_at.elapsed() < Duration::from_secs(600)
                        });
                        st.generations
                            .retain(|k, _| st.cache.contains_key(k) || st.in_flight.contains(k));
                        st.pinned_sessions
                            .retain(|k, _| st.cache.contains_key(k) || st.in_flight.contains(k));
                    }
                    guard.cache.insert(req.cache_key, next_entry);
                }
                rev_bg.fetch_add(1, Ordering::Release);
                waker();
            }
        });

        Self {
            state,
            revision,
            req_tx,
            session_scope: "default".to_string(),
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Expires cached usage/quota for `addr` immediately so the next turn refresh runs promptly
    /// without flickering away existing metrics, while clearing any stale `context` snapshot.
    pub fn invalidate_terminal(&self, addr: &str) {
        let mut guard = self.state.lock().unwrap();
        let keys: HashSet<CacheKey> = guard
            .cache
            .keys()
            .chain(guard.in_flight.iter())
            .filter(|k| k.1.as_deref() == Some(addr))
            .cloned()
            .collect();
        for key in keys {
            let next_gen = guard.generations.get(&key).copied().unwrap_or(0) + 1;
            guard.generations.insert(key.clone(), next_gen);
            if let Some(entry) = guard.cache.get_mut(&key) {
                entry.ttl = Duration::ZERO;
                entry.quota.context = None;
            }
        }
    }

    /// Drops pinned session associations when terminals exit, change agent identity/command,
    /// change working directory, or reset turn counters, including for unfocused terminals.
    pub fn observe_world(&self, world: &World) {
        let mut guard = self.state.lock().unwrap();
        if guard.pinned_sessions.is_empty() {
            return;
        }
        let addrs: Vec<String> = guard
            .pinned_sessions
            .keys()
            .filter_map(|k| k.1.clone())
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        for addr in addrs {
            sync_terminal_pin_locked(&mut guard, &addr, world.terminals.get(&addr));
        }
    }

    pub fn focused_quota(&self, world: &World) -> Option<AgentQuota> {
        let addr = world.active_terminal_address_ref()?;
        let Some(info) = world.terminals.get(addr) else {
            let mut guard = self.state.lock().unwrap();
            sync_terminal_pin_locked(&mut guard, addr, None);
            return None;
        };
        let Some(kind) = detect_agent_from_terminal(info) else {
            let mut guard = self.state.lock().unwrap();
            sync_terminal_pin_locked(&mut guard, addr, Some(info));
            return None;
        };
        let cache_key = (kind, Some(info.address.clone()));
        let mut agy_hint = extract_session_hint(kind, info);
        agy_hint.terminal_id = Some(info.address.clone());
        agy_hint.session_scope = Some(self.session_scope.clone());
        let cwd_path = agy_hint.cwd.as_deref().map(canonicalize_or_normalize_path);
        let had_explicit_id = agy_hint.conversation_id.is_some();
        let was_settled = agy_hint.status_secs.is_some();

        let mut enqueue = false;
        let mut generation = 0u64;
        let cached = {
            let mut guard = self.state.lock().unwrap();
            sync_terminal_pin_locked(&mut guard, addr, Some(info));
            if agy_hint.conversation_id.is_none()
                && agy_hint.is_working
                && agy_hint.status_secs.is_none()
            {
                if let Some(pinned) = guard.pinned_sessions.get(&cache_key) {
                    agy_hint.pinned_session_id = Some(pinned.session_id.clone());
                }
            }
            let (entry_opt, expired) = match guard.cache.get(&cache_key) {
                Some(entry) => (
                    Some(entry.quota.clone()),
                    entry.fetched_at.elapsed() >= entry.ttl,
                ),
                None => (None, true),
            };
            if expired && !guard.in_flight.contains(&cache_key) {
                guard.in_flight.insert(cache_key.clone());
                generation = guard.generations.get(&cache_key).copied().unwrap_or(0);
                enqueue = true;
            }
            entry_opt
        };

        if enqueue {
            let req = QuotaRequest {
                cache_key: cache_key.clone(),
                kind,
                agy_hint: Some(agy_hint),
                generation,
                cwd_path,
                fg_argv: info.fg_argv.clone(),
                fg_pid: info.fg_pid,
                turn: info.turn,
                was_settled,
                had_explicit_id,
            };
            if self.req_tx.try_send(req).is_err() {
                let mut guard = self.state.lock().unwrap();
                guard.in_flight.remove(&cache_key);
            }
        }

        Some(cached.unwrap_or_else(|| AgentQuota {
            agent: kind,
            metrics: Vec::new(),
            context: None,
        }))
    }
}

fn extract_flag_value_from_argv(argv: &[String], flags: &[&str]) -> Option<String> {
    let mut iter = argv.iter();
    while let Some(arg) = iter.next() {
        let trimmed = arg.trim();
        for flag in flags {
            if let Some(id) = trimmed
                .strip_prefix(flag)
                .and_then(|rest| rest.strip_prefix('='))
                .map(str::trim)
                .filter(|id| !id.is_empty() && !id.starts_with('-'))
            {
                return Some(id.to_string());
            }
        }
        if flags.contains(&trimmed) {
            if let Some(id) = iter
                .next()
                .map(|s| s.trim())
                .filter(|id| !id.is_empty() && !id.starts_with('-'))
            {
                return Some(id.to_string());
            }
        }
    }
    None
}

fn extract_codex_resume_subcommand_id(argv: &[String]) -> Option<String> {
    let mut iter = argv.iter().enumerate();
    while let Some((idx, arg)) = iter.next() {
        if idx > 0 && arg.trim() == "resume" {
            if let Some((_, next)) = iter.next() {
                let id = next.trim();
                if !id.is_empty() && !id.starts_with('-') {
                    return Some(id.to_string());
                }
            }
        }
    }
    None
}

pub fn extract_conversation_id_from_argv(argv: &[String]) -> Option<String> {
    extract_flag_value_from_argv(argv, &["--conversation"])
}

fn extract_session_id_from_argv(kind: AgentKind, argv: &[String]) -> Option<String> {
    match kind {
        AgentKind::Antigravity => extract_conversation_id_from_argv(argv),
        AgentKind::Claude => {
            extract_flag_value_from_argv(argv, &["--resume", "-r", "--session-id"])
        }
        AgentKind::Codex => extract_flag_value_from_argv(argv, &["--session", "--session-id"])
            .or_else(|| extract_codex_resume_subcommand_id(argv)),
        AgentKind::OpenCode => extract_flag_value_from_argv(argv, &["--session", "-s"]),
        AgentKind::Freebuff => None,
    }
}

fn extract_session_hint(kind: AgentKind, info: &TerminalInfo) -> AgySessionHint {
    let conversation_id = extract_session_id_from_argv(kind, &info.fg_argv);
    let cwd = effective_terminal_cwd(info).map(String::from);
    let is_working = matches!(
        info.agent_state(),
        AgentState::Working | AgentState::Blocked
    );
    let mut title_candidates: Vec<String> = Vec::new();
    let mut push_title = |raw: Option<&str>, max_chars: usize| {
        if let Some(t) = raw.map(str::trim).filter(|s| !s.is_empty()) {
            if t.chars().count() <= max_chars && !title_candidates.iter().any(|x| x == t) {
                title_candidates.push(t.to_string());
            }
        }
    };
    push_title(info.status_title.as_deref(), 200);
    if kind == AgentKind::Antigravity && is_working {
        push_title(info.status_msg.as_deref(), 160);
    }
    push_title(Some(info.title.as_str()), 240);
    let title = (!title_candidates.is_empty()).then(|| title_candidates.join("\n"));

    let raw_status_secs = info.status_ms.map(|ms| ms / 1000).filter(|&s| s > 0);
    let settled = !is_working && info.turn > 0;
    let status_secs = settled.then_some(raw_status_secs).flatten();
    let working_since_secs = is_working.then_some(raw_status_secs).flatten();
    AgySessionHint {
        conversation_id,
        pinned_session_id: None,
        terminal_id: None,
        session_scope: None,
        cwd,
        title,
        status_secs,
        working_since_secs,
        is_working,
    }
}

#[cfg(test)]
fn extract_agy_session_hint(info: &TerminalInfo) -> AgySessionHint {
    extract_session_hint(
        detect_agent_from_terminal(info).unwrap_or(AgentKind::Antigravity),
        info,
    )
}

#[cfg(test)]
pub fn detect_focused_agent(world: &World) -> Option<AgentKind> {
    let addr = world.active_terminal_address_ref()?;
    let info = world.terminals.get(addr)?;
    detect_agent_from_terminal(info)
}

pub fn detect_agent_from_terminal(info: &TerminalInfo) -> Option<AgentKind> {
    if let Some(kind) = info.status_app.as_deref().and_then(detect_agent_from_str) {
        return Some(kind);
    }
    if let Some(kind) = info.fg_name.as_deref().and_then(detect_agent_from_str) {
        return Some(kind);
    }
    let has_live_fg = info
        .fg_name
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || info.fg_argv.iter().any(|s| !s.trim().is_empty());
    if has_live_fg && !info.is_agent() {
        return None;
    }
    for arg in info.fg_argv.iter().take(2) {
        if let Some(kind) = detect_agent_from_str(arg) {
            return Some(kind);
        }
    }
    for candidate in [info.name.as_deref(), Some(info.title.as_str())]
        .into_iter()
        .flatten()
    {
        if let Some(kind) = detect_agent_from_str(candidate) {
            return Some(kind);
        }
    }
    None
}

pub fn detect_agent_from_str(s: &str) -> Option<AgentKind> {
    let lower = s.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("codex") {
        Some(AgentKind::Codex)
    } else if lower.contains("claude") {
        Some(AgentKind::Claude)
    } else if lower.contains("opencode") {
        Some(AgentKind::OpenCode)
    } else if lower.contains("antigravity")
        || lower == "agy"
        || lower.starts_with("agy ")
        || lower.contains("/agy")
        || lower.contains("gemini")
    {
        Some(AgentKind::Antigravity)
    } else if lower.contains("freebuff") {
        Some(AgentKind::Freebuff)
    } else {
        None
    }
}

pub fn render_progress_bar(percent: f64, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let clamped = percent.clamp(0.0, 100.0);
    let total_eighths = ((clamped / 100.0) * (width as f64) * 8.0).round() as usize;
    let full_cells = (total_eighths / 8).min(width);
    let rem_eighth = total_eighths % 8;
    const PARTIALS: [char; 8] = ['░', '▏', '▎', '▍', '▌', '▋', '▊', '▉'];

    let mut out = String::with_capacity(width * 3);
    for i in 0..width {
        if i < full_cells {
            out.push('█');
        } else if i == full_cells && rem_eighth > 0 {
            out.push(PARTIALS[rem_eighth]);
        } else {
            out.push('░');
        }
    }
    out
}

/// Dither-free solid-block progress bar (`█` / `─`) for 300 PPI monochrome E-Ink panels.
pub fn render_eink_progress_bar(percent: f64, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let clamped = percent.clamp(0.0, 100.0);
    let filled = (((clamped / 100.0) * (width as f64)).round() as usize).min(width);
    let mut out = String::with_capacity(width * 3);
    for i in 0..width {
        out.push(if i < filled { '█' } else { '─' });
    }
    out
}

pub fn format_duration_short(secs: u64) -> String {
    if secs == 0 {
        return "0m".to_string();
    }
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        if hours > 0 {
            format!("{days}d{hours}h")
        } else {
            format!("{days}d")
        }
    } else if hours > 0 {
        if mins > 0 {
            format!("{hours}h{mins:02}m")
        } else {
            format!("{hours}h")
        }
    } else {
        format!("{}m", mins.max(1))
    }
}

pub fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000_000 {
        format!("{:.1}B", tokens as f64 / 1_000_000_000.0)
    } else if tokens >= 1_000_000 {
        format!("{:.1}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{}k", (tokens + 500) / 1_000)
    } else {
        format!("{tokens}")
    }
}

pub fn format_steps_compact(steps: u64) -> String {
    if steps >= 10_000 {
        format!("{:.1}k步", steps as f64 / 1_000.0)
    } else {
        format!("{steps}步")
    }
}

pub(crate) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

pub fn parse_utc_iso8601_secs(s: &str) -> Option<u64> {
    let s = s.trim();
    let (date_part, rest) = s.split_once('T').or_else(|| s.split_once(' '))?;
    let (time_part, offset_secs): (&str, i64) =
        if let Some(t) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
            (t, 0)
        } else {
            let idx = rest.rfind(['+', '-'])?;
            let (t, off_str) = rest.split_at(idx);
            let sign: i64 = if off_str.starts_with('-') { -1 } else { 1 };
            let off_body = &off_str[1..];
            let (oh, om) = if let Some((h, m)) = off_body.split_once(':') {
                (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
            } else if off_body.len() == 4 {
                (
                    off_body[..2].parse::<i64>().ok()?,
                    off_body[2..].parse::<i64>().ok()?,
                )
            } else {
                return None;
            };
            (t, sign * (oh * 3_600 + om * 60))
        };

    let mut d_it = date_part.split('-');
    let year: i64 = d_it.next()?.parse().ok()?;
    let month: i64 = d_it.next()?.parse().ok()?;
    let day: i64 = d_it.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut t_it = time_part.split(':');
    let hour: i64 = t_it.next()?.parse().ok()?;
    let min: i64 = t_it.next()?.parse().ok()?;
    let sec_str = t_it.next()?;
    let sec_int_str = sec_str.split('.').next().unwrap_or(sec_str);
    let sec: i64 = sec_int_str.parse().ok()?;

    // Howard Hinnant's days_from_civil algorithm
    let y = year - if month <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let utc_secs = days * 86_400 + hour * 3_600 + min * 60 + sec - offset_secs;
    u64::try_from(utc_secs).ok()
}

fn kill_helper_process_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        const SIGKILL: i32 = 9;
        if let Ok(pgid) = i32::try_from(child.id()) {
            if pgid > 0 {
                // SAFETY: `child` was spawned with `process_group(0)` so `pgid` is its isolated
                // process group ID (`> 0`). Sending `SIGKILL` to `-pgid` terminates both the
                // helper and any descendants holding open the stdout pipe.
                unsafe {
                    let _ = kill(-pgid, SIGKILL);
                }
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn run_command_stdout_with_timeout<I, S>(prog: &str, args: I, timeout: Duration) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let res = stdout
            .take(MAX_HELPER_STDOUT_BYTES)
            .read_to_end(&mut buf)
            .map(|_| buf);
        let _ = tx.send(res);
    });

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    kill_helper_process_group(&mut child);
                    return None;
                }
                let rem = deadline
                    .saturating_duration_since(Instant::now())
                    .clamp(Duration::from_millis(20), Duration::from_millis(250));
                let Ok(read_res) = rx.recv_timeout(rem) else {
                    kill_helper_process_group(&mut child);
                    return None;
                };
                let buf = read_res.ok()?;
                return Some(String::from_utf8_lossy(&buf).into_owned());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_helper_process_group(&mut child);
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                kill_helper_process_group(&mut child);
                return None;
            }
        }
    }
}

pub(crate) fn local_utc_offset_secs() -> i64 {
    static OFFSET: OnceLock<i64> = OnceLock::new();
    *OFFSET.get_or_init(|| {
        let Some(s) = run_command_stdout_with_timeout("date", ["+%z"], Duration::from_secs(2))
        else {
            return 0;
        };
        let trimmed = s.trim();
        if trimmed.len() >= 5 {
            let sign: i64 = if trimmed.starts_with('-') { -1 } else { 1 };
            let hh = trimmed[1..3].parse::<i64>().unwrap_or(0);
            let mm = trimmed[3..5].parse::<i64>().unwrap_or(0);
            sign * (hh * 3_600 + mm * 60)
        } else {
            0
        }
    })
}

pub fn today_midnight_unix_secs(now_secs: u64, utc_offset_secs: i64) -> u64 {
    let local_secs = (now_secs as i64).saturating_add(utc_offset_secs);
    let local_midnight = local_secs - local_secs.rem_euclid(86_400);
    local_midnight.saturating_sub(utc_offset_secs).max(0) as u64
}

fn collect_quota_for_agent(
    kind: AgentKind,
    hint: Option<&AgySessionHint>,
    cfg: &QuotaFileConfig,
    claude_cache: &mut ClaudeFileCache,
    agy_cache: &mut AgyFileCache,
) -> QuotaFetchOutcome {
    let now_secs = now_unix_secs();
    match kind {
        AgentKind::Codex => {
            let (metrics, context, resolved_session_id) =
                collect_codex_metrics_and_context(now_secs, hint);
            QuotaFetchOutcome::Authoritative {
                metrics,
                context,
                resolved_session_id,
            }
        }
        AgentKind::Claude => {
            let (metrics, context, resolved_session_id) =
                collect_claude_metrics_and_context(now_secs, cfg, claude_cache, hint);
            QuotaFetchOutcome::Authoritative {
                metrics,
                context,
                resolved_session_id,
            }
        }
        AgentKind::OpenCode => collect_opencode_metrics(now_secs, cfg, hint),
        AgentKind::Antigravity => {
            let (metrics, context, resolved_session_id) =
                collect_antigravity_metrics_and_context(now_secs, hint, agy_cache);
            QuotaFetchOutcome::Authoritative {
                metrics,
                context,
                resolved_session_id,
            }
        }
        AgentKind::Freebuff => QuotaFetchOutcome::Authoritative {
            metrics: collect_freebuff_metrics(now_secs),
            context: None,
            resolved_session_id: None,
        },
    }
}

fn canonicalize_or_normalize_path(p: &str) -> PathBuf {
    let trimmed = p.trim();
    fs::canonicalize(trimmed).unwrap_or_else(|_| {
        let stripped = trimmed.trim_end_matches(['/', '\\']);
        if stripped.is_empty() && !trimmed.is_empty() {
            PathBuf::from("/")
        } else {
            PathBuf::from(stripped)
        }
    })
}

const SETTLED_CONTEXT_MATCH_MAX_DIFF_SECS: u64 = 180;
const SETTLED_CONTEXT_AMBIGUITY_MARGIN_SECS: u64 = 30;
const WORKING_PIN_MAX_SKEW_SECS: u64 = 5;

enum ContextResolutionMode<'a> {
    Explicit(&'a str),
    Settled(u64),
    WorkingPin {
        session_id: &'a str,
        working_since_secs: u64,
    },
}

fn resolve_context_mode<'a>(
    explicit_session_id: Option<&'a str>,
    pinned_session_id: Option<&'a str>,
    status_secs: Option<u64>,
    working_since_secs: Option<u64>,
) -> Option<ContextResolutionMode<'a>> {
    if let Some(sid) = explicit_session_id.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(ContextResolutionMode::Explicit(sid));
    }
    if let Some(target) = status_secs {
        return Some(ContextResolutionMode::Settled(target));
    }
    if let (Some(pid), Some(work_start)) = (
        pinned_session_id.map(str::trim).filter(|s| !s.is_empty()),
        working_since_secs,
    ) {
        return Some(ContextResolutionMode::WorkingPin {
            session_id: pid,
            working_since_secs: work_start,
        });
    }
    None
}

struct SettledContextCandidate {
    diff: u64,
    eff_ts: u64,
    mtime: SystemTime,
    context: ContextUsage,
    session_id: Option<String>,
}

fn select_unambiguous_settled_context(
    mut candidates: Vec<SettledContextCandidate>,
) -> (Option<ContextUsage>, Option<String>) {
    candidates.sort_by_key(|c| {
        (
            c.diff,
            std::cmp::Reverse(c.eff_ts),
            std::cmp::Reverse(c.mtime),
        )
    });
    let Some(best) = candidates.first() else {
        return (None, None);
    };
    if let Some(second) = candidates.get(1) {
        if second.diff
            <= best
                .diff
                .saturating_add(SETTLED_CONTEXT_AMBIGUITY_MARGIN_SECS)
        {
            return (None, None);
        }
    }
    (Some(best.context), best.session_id.clone())
}

fn collect_recursive_files(
    dir: &Path,
    ext: &str,
    min_mtime: Option<SystemTime>,
    out: &mut Vec<(SystemTime, PathBuf)>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_dir() {
            collect_recursive_files(&path, ext, min_mtime, out);
        } else if path.extension().and_then(|s| s.to_str()) == Some(ext) {
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            if min_mtime.is_none_or(|min_t| mtime >= min_t) {
                out.push((mtime, path));
            }
        }
    }
}

fn read_tail_string(path: &Path, max_bytes: u64) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    if len > max_bytes {
        let _ = f.seek(SeekFrom::Start(len - max_bytes));
    }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    Some(String::from_utf8_lossy(&buf).into_owned())
}

pub fn parse_codex_rate_limits_snapshot_from_jsonl(
    text: &str,
    now_secs: u64,
) -> Option<(Option<u64>, Vec<QuotaMetric>)> {
    let mut best: Option<(Option<u64>, usize, Vec<QuotaMetric>)> = None;
    for (idx, line) in text.lines().enumerate() {
        if !line.contains("\"rate_limits\"") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(rl) = val
            .get("payload")
            .and_then(|p| p.get("rate_limits"))
            .or_else(|| val.get("rate_limits"))
        else {
            continue;
        };
        if rl.is_null() {
            continue;
        }
        let event_ts = val
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_utc_iso8601_secs)
            .or_else(|| val.get("timestamp").and_then(Value::as_u64));
        let mut metrics = Vec::new();
        for (key, default_lbl) in [("primary", "5h"), ("secondary", "7d")] {
            let Some(win) = rl.get(key).filter(|v| v.is_object()) else {
                continue;
            };
            let Some(raw_used_pct) = win
                .get("used_percent")
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite())
            else {
                continue;
            };
            let win_mins = win
                .get("window_minutes")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let lbl = match win_mins {
                300 => "5h".to_string(),
                10080 => "7d".to_string(),
                1440 => "1d".to_string(),
                m if m > 0 && m % 60 == 0 => format!("{}h", m / 60),
                _ => default_lbl.to_string(),
            };
            let raw_rem_pct = (100.0 - raw_used_pct).clamp(0.0, 100.0);
            let resets_at = win.get("resets_at").and_then(Value::as_u64).unwrap_or(0);
            let (rem_pct, detail) = if resets_at > 0 && now_secs >= resets_at {
                (100.0, None)
            } else if resets_at > now_secs {
                (
                    raw_rem_pct,
                    Some(format_duration_short(resets_at - now_secs)),
                )
            } else {
                (raw_rem_pct, None)
            };
            metrics.push(QuotaMetric {
                window_label: lbl,
                remaining_percent: rem_pct,
                value_text: None,
                detail,
            });
        }
        if !metrics.is_empty() {
            let replace = match &best {
                None => true,
                Some((prev_ts, prev_idx, _)) => {
                    (event_ts.unwrap_or(0), idx) >= (prev_ts.unwrap_or(0), *prev_idx)
                }
            };
            if replace {
                best = Some((event_ts, idx, metrics));
            }
        }
    }
    best.map(|(ts, _, m)| (ts, m))
}

#[cfg(test)]
pub fn parse_codex_rate_limits_from_jsonl(text: &str, now_secs: u64) -> Option<Vec<QuotaMetric>> {
    parse_codex_rate_limits_snapshot_from_jsonl(text, now_secs).map(|(_, m)| m)
}

pub fn collect_codex_metrics_from_sessions_dir(
    sessions_dir: &Path,
    now_secs: u64,
) -> Vec<QuotaMetric> {
    let mut files = Vec::new();
    let min_mtime = UNIX_EPOCH + Duration::from_secs(now_secs.saturating_sub(7 * 86_400));
    collect_recursive_files(sessions_dir, "jsonl", Some(min_mtime), &mut files);
    files.sort_by_key(|a| std::cmp::Reverse(a.0));

    let mut best: Option<((u64, SystemTime), Vec<QuotaMetric>)> = None;
    for (mtime, path) in files.into_iter().take(12) {
        if let Some(tail) = read_tail_string(&path, 256 * 1024) {
            if let Some((event_ts, metrics)) =
                parse_codex_rate_limits_snapshot_from_jsonl(&tail, now_secs)
            {
                let rank = (event_ts.unwrap_or(0), mtime);
                if best.as_ref().is_none_or(|(prev_rank, _)| rank > *prev_rank) {
                    best = Some((rank, metrics));
                }
            }
        }
    }
    best.map(|(_, m)| m).unwrap_or_default()
}

fn codex_home_dir() -> Option<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home_dir().map(|h| h.join(".codex")))
}

struct CodexSessionMeta {
    session_id: Option<String>,
    cwd: PathBuf,
    context_window: Option<u64>,
}

fn read_codex_session_meta(path: &Path) -> Option<CodexSessionMeta> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file.take(64 * 1024));
    let mut line = String::new();
    reader.read_line(&mut line).ok()?;
    let val: Value = serde_json::from_str(line.trim()).ok()?;
    let payload = val.get("payload").unwrap_or(&val);
    let is_subagent = payload.get("source").is_some_and(|src| match src {
        Value::String(s) => s.to_ascii_lowercase().contains("subagent"),
        Value::Object(map) => map.contains_key("subagent"),
        _ => false,
    }) || payload
        .get("parent_thread_id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if is_subagent {
        return None;
    }
    let cwd = payload
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())?;
    let context_window = payload
        .get("context_window")
        .and_then(Value::as_u64)
        .filter(|&w| w > 0);
    let session_id = payload
        .get("id")
        .or_else(|| payload.get("session_id"))
        .or_else(|| val.get("session_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
        });
    Some(CodexSessionMeta {
        session_id,
        cwd: canonicalize_or_normalize_path(cwd),
        context_window,
    })
}

fn read_codex_latest_token_count_in_tail(
    path: &Path,
    meta_window: Option<u64>,
    mtime_secs: u64,
) -> Option<(u64, ContextUsage)> {
    let tail = read_tail_string(path, 256 * 1024)?;
    for line in tail.lines().rev() {
        if !line.contains("\"token_count\"") && !line.contains("\"last_token_usage\"") {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(payload) = val.get("payload") else {
            continue;
        };
        let is_tc = payload.get("type").and_then(Value::as_str) == Some("token_count")
            || payload.get("info").is_some();
        if !is_tc {
            continue;
        }
        let Some(info) = payload.get("info").filter(|v| v.is_object()) else {
            continue;
        };
        let Some(tokens) = info
            .get("last_token_usage")
            .and_then(|l| l.get("input_tokens"))
            .and_then(Value::as_u64)
            .filter(|&t| t > 0)
        else {
            continue;
        };
        let window = info
            .get("model_context_window")
            .and_then(Value::as_u64)
            .filter(|&w| w > 0)
            .or(meta_window);
        let event_ts = val
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_utc_iso8601_secs)
            .or_else(|| val.get("timestamp").and_then(Value::as_u64));
        return Some((
            event_ts.unwrap_or(mtime_secs),
            ContextUsage { tokens, window },
        ));
    }
    None
}

fn collect_codex_context_and_session_from_sessions_dir(
    sessions_dir: &Path,
    cwd: &str,
    explicit_session_id: Option<&str>,
    pinned_session_id: Option<&str>,
    status_secs: Option<u64>,
    working_since_secs: Option<u64>,
    now_secs: u64,
) -> (Option<ContextUsage>, Option<String>) {
    let Some(mode) = resolve_context_mode(
        explicit_session_id,
        pinned_session_id,
        status_secs,
        working_since_secs,
    ) else {
        return (None, None);
    };
    if !sessions_dir.is_dir() || cwd.trim().is_empty() {
        return (None, None);
    }
    let target_cwd = canonicalize_or_normalize_path(cwd);
    let min_mtime = UNIX_EPOCH + Duration::from_secs(now_secs.saturating_sub(7 * 86_400));
    let mut files = Vec::new();
    collect_recursive_files(sessions_dir, "jsonl", Some(min_mtime), &mut files);
    files.sort_by_key(|a| std::cmp::Reverse(a.0));

    let mut direct_best: Option<(u64, SystemTime, ContextUsage, Option<String>)> = None;
    let mut settled_candidates = Vec::new();
    let mut scanned_cwd_matches = 0usize;

    for (mtime, path) in files.into_iter().take(256) {
        let Some(meta) = read_codex_session_meta(&path) else {
            continue;
        };
        if meta.cwd != target_cwd {
            continue;
        }
        scanned_cwd_matches += 1;
        if scanned_cwd_matches > 64 {
            break;
        }
        match mode {
            ContextResolutionMode::Explicit(sid)
            | ContextResolutionMode::WorkingPin {
                session_id: sid, ..
            } if meta.session_id.as_deref() != Some(sid) => {
                continue;
            }
            _ => {}
        }
        let mtime_secs = mtime
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let Some((eff_ts, ctx)) =
            read_codex_latest_token_count_in_tail(&path, meta.context_window, mtime_secs)
        else {
            continue;
        };
        match mode {
            ContextResolutionMode::Explicit(_) => {
                if direct_best
                    .as_ref()
                    .is_none_or(|(prev_ts, prev_m, _, _)| (eff_ts, mtime) > (*prev_ts, *prev_m))
                {
                    direct_best = Some((eff_ts, mtime, ctx, meta.session_id));
                }
            }
            ContextResolutionMode::WorkingPin {
                working_since_secs: work_start,
                ..
            } => {
                if eff_ts >= work_start.saturating_sub(WORKING_PIN_MAX_SKEW_SECS)
                    && direct_best
                        .as_ref()
                        .is_none_or(|(prev_ts, prev_m, _, _)| (eff_ts, mtime) > (*prev_ts, *prev_m))
                {
                    direct_best = Some((eff_ts, mtime, ctx, meta.session_id));
                }
            }
            ContextResolutionMode::Settled(target) => {
                let diff = eff_ts.abs_diff(target);
                if diff <= SETTLED_CONTEXT_MATCH_MAX_DIFF_SECS {
                    settled_candidates.push(SettledContextCandidate {
                        diff,
                        eff_ts,
                        mtime,
                        context: ctx,
                        session_id: meta.session_id,
                    });
                }
            }
        }
    }

    match mode {
        ContextResolutionMode::Explicit(_) | ContextResolutionMode::WorkingPin { .. } => {
            match direct_best {
                Some((_, _, ctx, sid)) => (Some(ctx), sid),
                None => (None, None),
            }
        }
        ContextResolutionMode::Settled(_) => select_unambiguous_settled_context(settled_candidates),
    }
}

#[cfg(test)]
pub fn collect_codex_context_from_sessions_dir(
    sessions_dir: &Path,
    cwd: &str,
    status_secs: Option<u64>,
    now_secs: u64,
) -> Option<ContextUsage> {
    collect_codex_context_and_session_from_sessions_dir(
        sessions_dir,
        cwd,
        None,
        None,
        status_secs,
        None,
        now_secs,
    )
    .0
}

fn collect_codex_metrics_and_context(
    now_secs: u64,
    hint: Option<&AgySessionHint>,
) -> (Vec<QuotaMetric>, Option<ContextUsage>, Option<String>) {
    let Some(codex_home) = codex_home_dir() else {
        return (Vec::new(), None, None);
    };
    let sessions_dir = codex_home.join("sessions");
    let metrics = collect_codex_metrics_from_sessions_dir(&sessions_dir, now_secs);
    let (context, resolved_sid) = hint
        .and_then(|h| h.cwd.as_deref())
        .map(|cwd| {
            collect_codex_context_and_session_from_sessions_dir(
                &sessions_dir,
                cwd,
                hint.and_then(|h| h.conversation_id.as_deref()),
                hint.and_then(|h| h.pinned_session_id.as_deref()),
                hint.and_then(|h| h.status_secs),
                hint.and_then(|h| h.working_since_secs),
                now_secs,
            )
        })
        .unwrap_or((None, None));
    (metrics, context, resolved_sid)
}

fn collect_opencode_metrics(
    now_secs: u64,
    cfg: &QuotaFileConfig,
    hint: Option<&AgySessionHint>,
) -> QuotaFetchOutcome {
    let Some(home) = home_dir() else {
        return QuotaFetchOutcome::Authoritative {
            metrics: Vec::new(),
            context: None,
            resolved_session_id: None,
        };
    };
    let db_path = home.join(".local/share/opencode/opencode.db");
    if !db_path.is_file() {
        return QuotaFetchOutcome::Authoritative {
            metrics: Vec::new(),
            context: None,
            resolved_session_id: None,
        };
    }
    collect_opencode_metrics_from_db(&db_path, now_secs, cfg, hint)
}

fn collect_opencode_metrics_from_db(
    db_path: &Path,
    _now_secs: u64,
    cfg: &QuotaFileConfig,
    hint: Option<&AgySessionHint>,
) -> QuotaFetchOutcome {
    if !db_path.is_file() {
        return QuotaFetchOutcome::Authoritative {
            metrics: Vec::new(),
            context: None,
            resolved_session_id: None,
        };
    }
    let daily_limit = cfg.opencode_daily_requests.unwrap_or(200).max(1);
    let limit_5h = cfg.opencode_5h_requests.unwrap_or(80).max(1);

    let script = r#"
import sqlite3, json, sys, time, datetime, os
db_path = sys.argv[1]
cwd_arg = sys.argv[2] if len(sys.argv) > 2 else ""
session_id_arg = sys.argv[3] if len(sys.argv) > 3 else ""
status_secs_arg = sys.argv[4] if len(sys.argv) > 4 else ""
pinned_id_arg = sys.argv[5] if len(sys.argv) > 5 else ""
working_since_secs_arg = sys.argv[6] if len(sys.argv) > 6 else ""
now_ms = int(time.time() * 1000)
now_dt = datetime.datetime.now()
midnight_dt = now_dt.replace(hour=0, minute=0, second=0, microsecond=0)
midnight_ms = int(midnight_dt.timestamp() * 1000)
five_h_ms = now_ms - 5 * 3600 * 1000
conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=1.0)
rows = conn.execute(
    "SELECT time_created, data FROM session_message WHERE type='assistant' AND time_created >= ?",
    (min(midnight_ms, five_h_ms),)
).fetchall()
day_reqs = 0
day_toks = 0
five_reqs = 0
five_toks = 0
for ts, raw in rows:
    try:
        d = json.loads(raw)
    except Exception:
        continue
    toks_obj = d.get("tokens") or {}
    t = int(toks_obj.get("input") or 0) + int(toks_obj.get("output") or 0) + int(toks_obj.get("reasoning") or 0)
    if ts >= midnight_ms:
        day_reqs += 1
        day_toks += t
    if ts >= five_h_ms:
        five_reqs += 1
        five_toks += t

context_tokens = None
resolved_sid = None
explicit_sid = session_id_arg.strip()
pinned_sid = pinned_id_arg.strip()
target_secs = None
if status_secs_arg.strip():
    try:
        target_secs = int(status_secs_arg.strip())
    except ValueError:
        target_secs = None
work_start_secs = None
if working_since_secs_arg.strip():
    try:
        work_start_secs = int(working_since_secs_arg.strip())
    except ValueError:
        work_start_secs = None

def to_secs(ts):
    if not ts:
        return 0
    return int(ts // 1000) if ts > 10_000_000_000 else int(ts)

def latest_session_ctx(sid):
    msg_rows = conn.execute(
        "SELECT time_created, data FROM session_message WHERE session_id = ? AND type = 'assistant' ORDER BY time_created DESC LIMIT 5",
        (sid,),
    ).fetchall()
    for msg_ts, raw in msg_rows:
        try:
            d = json.loads(raw)
        except Exception:
            continue
        toks_obj = d.get("tokens") or {}
        if not isinstance(toks_obj, dict):
            continue
        cache = toks_obj.get("cache") if isinstance(toks_obj.get("cache"), dict) else {}
        ctx = int(toks_obj.get("input") or 0) + int(cache.get("read") or toks_obj.get("cache_read") or 0) + int(cache.get("write") or toks_obj.get("cache_write") or 0)
        if ctx > 0:
            return ctx, to_secs(msg_ts)
    return None, 0

if explicit_sid or (cwd_arg.strip() and target_secs is not None) or (pinned_sid and cwd_arg.strip() and work_start_secs is not None):
    try:
        norm_cwd = os.path.realpath(cwd_arg.strip()) if cwd_arg.strip() else ""
        sess_cols = {r[1] for r in conn.execute("PRAGMA table_info(session)").fetchall()}
        msg_cols = {r[1] for r in conn.execute("PRAGMA table_info(session_message)").fetchall()}
        if {"id", "directory"}.issubset(sess_cols) and {"session_id", "type", "time_created", "data"}.issubset(msg_cols):
            has_parent = "parent_id" in sess_cols
            parent_cond = "(parent_id IS NULL OR parent_id = '')" if has_parent else "1=1"
            if explicit_sid:
                srow = conn.execute(
                    f"SELECT id, directory FROM session WHERE id = ? AND {parent_cond}",
                    (explicit_sid,),
                ).fetchone()
                if srow:
                    s_dir = srow[1]
                    cwd_ok = (not norm_cwd) or (isinstance(s_dir, str) and s_dir.strip() and os.path.realpath(s_dir.strip()) == norm_cwd)
                    if cwd_ok:
                        ctx, _ = latest_session_ctx(explicit_sid)
                        if ctx:
                            context_tokens = ctx
                            resolved_sid = explicit_sid
            elif norm_cwd and target_secs is not None:
                order_col = "time_updated" if "time_updated" in sess_cols else ("time_created" if "time_created" in sess_cols else "id")
                parent_sids = [
                    sid for sid, d in conn.execute(f"SELECT id, directory FROM session WHERE {parent_cond} ORDER BY {order_col} DESC").fetchall()
                    if isinstance(d, str) and d.strip() and os.path.realpath(d.strip()) == norm_cwd
                ]
                candidates = []
                for sid in parent_sids[:32]:
                    ctx, ts_s = latest_session_ctx(sid)
                    if ctx and ts_s > 0:
                        diff = abs(ts_s - target_secs)
                        if diff <= 180:
                            candidates.append((diff, -ts_s, sid, ctx))
                candidates.sort()
                if len(candidates) == 1 or (len(candidates) >= 2 and candidates[1][0] > candidates[0][0] + 30):
                    context_tokens = candidates[0][3]
                    resolved_sid = candidates[0][2]
            elif norm_cwd and pinned_sid and work_start_secs is not None:
                srow = conn.execute(
                    f"SELECT id, directory FROM session WHERE id = ? AND {parent_cond}",
                    (pinned_sid,),
                ).fetchone()
                if srow:
                    s_dir = srow[1]
                    cwd_ok = isinstance(s_dir, str) and s_dir.strip() and os.path.realpath(s_dir.strip()) == norm_cwd
                    if cwd_ok:
                        ctx, ts_s = latest_session_ctx(pinned_sid)
                        if ctx and ts_s > 0 and ts_s >= max(0, work_start_secs - 5):
                            context_tokens = ctx
                            resolved_sid = pinned_sid
    except Exception:
        pass

print(json.dumps({"day_reqs": day_reqs, "day_toks": day_toks, "five_reqs": five_reqs, "five_toks": five_toks, "context_tokens": context_tokens, "context_session_id": resolved_sid}))
"#;

    let cwd_arg = hint.and_then(|h| h.cwd.as_deref()).unwrap_or("");
    let session_id_arg = hint
        .and_then(|h| h.conversation_id.as_deref())
        .unwrap_or("");
    let status_secs_arg = hint
        .and_then(|h| h.status_secs)
        .map(|s| s.to_string())
        .unwrap_or_default();
    let pinned_id_arg = hint
        .and_then(|h| h.pinned_session_id.as_deref())
        .unwrap_or("");
    let working_since_secs_arg = hint
        .and_then(|h| h.working_since_secs)
        .map(|s| s.to_string())
        .unwrap_or_default();
    let Some(stdout) = run_command_stdout_with_timeout(
        "python3",
        [
            OsStr::new("-c"),
            OsStr::new(script),
            db_path.as_os_str(),
            OsStr::new(cwd_arg),
            OsStr::new(session_id_arg),
            OsStr::new(&status_secs_arg),
            OsStr::new(pinned_id_arg),
            OsStr::new(&working_since_secs_arg),
        ],
        QUOTA_LOCAL_HELPER_TIMEOUT,
    ) else {
        return QuotaFetchOutcome::TransientError;
    };
    let Ok(val) = serde_json::from_str::<Value>(&stdout) else {
        return QuotaFetchOutcome::TransientError;
    };
    let day_reqs = val.get("day_reqs").and_then(Value::as_u64).unwrap_or(0);
    let day_toks = val.get("day_toks").and_then(Value::as_u64).unwrap_or(0);
    let five_reqs = val.get("five_reqs").and_then(Value::as_u64).unwrap_or(0);
    let five_toks = val.get("five_toks").and_then(Value::as_u64).unwrap_or(0);
    let context = val
        .get("context_tokens")
        .and_then(Value::as_u64)
        .filter(|&t| t > 0)
        .map(|tokens| ContextUsage {
            tokens,
            window: None,
        });
    let resolved_session_id = val
        .get("context_session_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);

    let day_used_pct = ((day_reqs as f64 / daily_limit as f64) * 100.0).clamp(0.0, 100.0);
    let five_used_pct = ((five_reqs as f64 / limit_5h as f64) * 100.0).clamp(0.0, 100.0);

    QuotaFetchOutcome::Authoritative {
        metrics: vec![
            QuotaMetric {
                window_label: "今日".to_string(),
                remaining_percent: (100.0 - day_used_pct).clamp(0.0, 100.0),
                value_text: None,
                detail: Some(format!(
                    "{day_reqs}/{daily_limit} · {}",
                    format_tokens(day_toks)
                )),
            },
            QuotaMetric {
                window_label: "5h".to_string(),
                remaining_percent: (100.0 - five_used_pct).clamp(0.0, 100.0),
                value_text: None,
                detail: Some(format!(
                    "{five_reqs}/{limit_5h} · {}",
                    format_tokens(five_toks)
                )),
            },
        ],
        context,
        resolved_session_id,
    }
}

type ClaudeFileEntry = (SystemTime, u64, Vec<(String, u64, u64)>);

#[derive(Default)]
pub struct ClaudeFileCache {
    entries: HashMap<PathBuf, ClaudeFileEntry>,
}

fn parse_claude_file_records(
    path: &Path,
    mtime_secs: u64,
    cut_7d: u64,
) -> Option<Vec<(String, u64, u64)>> {
    let bytes = fs::read(path).ok()?;
    let content = String::from_utf8_lossy(&bytes);
    let path_tag = path.to_string_lossy();
    let mut file_responses: HashMap<String, (u64, u64)> = HashMap::new();

    for (line_idx, line) in content.lines().enumerate() {
        if !line.contains("\"usage\"") {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let msg = obj.get("message");
        let Some(u) = msg
            .and_then(|m| m.get("usage"))
            .or_else(|| obj.get("usage"))
        else {
            continue;
        };
        if !u.is_object() {
            continue;
        }
        let ts = obj
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_utc_iso8601_secs)
            .or_else(|| obj.get("timestamp").and_then(Value::as_u64))
            .unwrap_or(mtime_secs);
        if ts < cut_7d {
            continue;
        }
        let t = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0)
            + u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0)
            + u.get("cache_creation_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);

        let msg_id = msg
            .and_then(|m| m.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let req_id = obj
            .get("requestId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let resp_key = if !msg_id.is_empty() || !req_id.is_empty() {
            format!("resp:{msg_id}:{req_id}")
        } else if let Some(uuid) = obj
            .get("uuid")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            format!("uuid:{uuid}")
        } else {
            format!("anon:{path_tag}:{line_idx}")
        };

        file_responses
            .entry(resp_key)
            .and_modify(|(prev_ts, prev_toks)| {
                *prev_ts = (*prev_ts).min(ts);
                *prev_toks = (*prev_toks).max(t);
            })
            .or_insert((ts, t));
    }

    Some(
        file_responses
            .into_iter()
            .map(|(k, (ts, t))| (k, ts, t))
            .collect(),
    )
}

fn is_claude_subagent_transcript_path(path: &Path) -> bool {
    if path.components().any(|c| {
        c.as_os_str()
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("subagents"))
    }) {
        return true;
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.starts_with("agent-"))
}

fn read_claude_head_cwd(path: &Path) -> Option<PathBuf> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file.take(64 * 1024));
    let mut line = String::new();
    for _ in 0..16 {
        line.clear();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            break;
        }
        if !line.contains("\"cwd\"") {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(&line) {
            if let Some(cwd) = val
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                return Some(canonicalize_or_normalize_path(cwd));
            }
        }
    }
    None
}

fn parse_claude_file_tail_context(
    path: &Path,
    target_cwd: &Path,
    mtime_secs: u64,
) -> Option<(Option<String>, u64, ContextUsage)> {
    let tail = read_tail_string(path, 256 * 1024)?;
    let mut head_cwd_loaded = false;
    let mut head_cwd: Option<PathBuf> = None;

    for line in tail.lines().rev() {
        if !line.contains("\"usage\"") {
            continue;
        }
        let Ok(obj) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let is_sidechain = obj
            .get("isSidechain")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || obj
                .get("agentId")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
        if is_sidechain {
            continue;
        }
        let line_cwd = obj
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(canonicalize_or_normalize_path);
        let matches_cwd = if let Some(ref lc) = line_cwd {
            lc == target_cwd
        } else {
            if !head_cwd_loaded {
                head_cwd = read_claude_head_cwd(path);
                head_cwd_loaded = true;
            }
            head_cwd.as_deref() == Some(target_cwd)
        };
        if !matches_cwd {
            continue;
        }
        let msg = obj.get("message");
        let Some(u) = msg
            .and_then(|m| m.get("usage"))
            .or_else(|| obj.get("usage"))
            .filter(|v| v.is_object())
        else {
            continue;
        };
        let tokens = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0)
            + u.get("cache_creation_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0)
            + u.get("cache_read_input_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
        if tokens == 0 {
            continue;
        }
        let session_id = obj
            .get("sessionId")
            .or_else(|| obj.get("session_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .or_else(|| {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(String::from)
            });
        let ts = obj
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_utc_iso8601_secs)
            .or_else(|| obj.get("timestamp").and_then(Value::as_u64))
            .unwrap_or(mtime_secs);
        return Some((
            session_id,
            ts,
            ContextUsage {
                tokens,
                window: None,
            },
        ));
    }
    None
}

#[allow(dead_code)]
pub fn collect_claude_metrics_from_dir(
    projects_dir: &Path,
    now_secs: u64,
    cfg: &QuotaFileConfig,
) -> Vec<QuotaMetric> {
    let mut cache = ClaudeFileCache::default();
    collect_claude_metrics_from_dir_cached(projects_dir, now_secs, cfg, &mut cache)
}

pub fn collect_claude_metrics_from_dir_cached(
    projects_dir: &Path,
    now_secs: u64,
    cfg: &QuotaFileConfig,
    cache: &mut ClaudeFileCache,
) -> Vec<QuotaMetric> {
    if !projects_dir.is_dir() {
        return Vec::new();
    }
    let limit_5h_toks = cfg.claude_5h_tokens.unwrap_or(2_500_000).max(1);
    let limit_5h_msgs = cfg.claude_5h_messages.unwrap_or(45).max(1);
    let limit_7d_toks = cfg.claude_7d_tokens.unwrap_or(25_000_000).max(1);
    let limit_7d_msgs = cfg.claude_7d_messages.unwrap_or(450).max(1);

    let cut_7d = now_secs.saturating_sub(7 * 86_400);
    let cut_5h = now_secs.saturating_sub(5 * 3_600);
    let min_mtime = UNIX_EPOCH + Duration::from_secs(cut_7d);

    let mut files = Vec::new();
    collect_recursive_files(projects_dir, "jsonl", Some(min_mtime), &mut files);

    if cache.entries.len() > 512 {
        cache.entries.retain(|_, (mt, _, _)| *mt >= min_mtime);
    }

    // Map response identity (`message.id` / `requestId`) -> (earliest_ts, cumulative_tokens)
    let mut responses: HashMap<String, (u64, u64)> = HashMap::new();
    for (mtime, path) in files {
        let mtime_secs = mtime
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(now_secs);
        let Ok(file_len) = fs::metadata(&path).map(|m| m.len()) else {
            continue;
        };
        let records = match cache.entries.get(&path) {
            Some((cached_mtime, cached_len, recs))
                if *cached_mtime == mtime && *cached_len == file_len =>
            {
                recs.as_slice()
            }
            _ => {
                let Some(parsed) = parse_claude_file_records(&path, mtime_secs, cut_7d) else {
                    continue;
                };
                cache
                    .entries
                    .insert(path.clone(), (mtime, file_len, parsed));
                cache.entries.get(&path).unwrap().2.as_slice()
            }
        };

        for (resp_key, ts, t) in records {
            if *ts < cut_7d {
                continue;
            }
            responses
                .entry(resp_key.clone())
                .and_modify(|(prev_ts, prev_toks)| {
                    *prev_ts = (*prev_ts).min(*ts);
                    *prev_toks = (*prev_toks).max(*t);
                })
                .or_insert((*ts, *t));
        }
    }

    let mut tok_7d = 0u64;
    let mut msg_7d = 0u64;
    let mut tok_5h = 0u64;
    let mut msg_5h = 0u64;
    let mut oldest_5h: Option<u64> = None;

    for &(ts, t) in responses.values() {
        if ts < cut_7d {
            continue;
        }
        tok_7d += t;
        msg_7d += 1;
        if ts >= cut_5h {
            tok_5h += t;
            msg_5h += 1;
            oldest_5h = Some(oldest_5h.map_or(ts, |old| old.min(ts)));
        }
    }

    let reset_5h = oldest_5h
        .map(|oldest| (oldest + 5 * 3_600).saturating_sub(now_secs))
        .unwrap_or(0);

    let used_5h =
        ((tok_5h as f64 / limit_5h_toks as f64).max(msg_5h as f64 / limit_5h_msgs as f64) * 100.0)
            .clamp(0.0, 100.0);
    let used_7d =
        ((tok_7d as f64 / limit_7d_toks as f64).max(msg_7d as f64 / limit_7d_msgs as f64) * 100.0)
            .clamp(0.0, 100.0);

    let detail_5h = if reset_5h > 0 {
        format!(
            "{} · {}",
            format_tokens(tok_5h),
            format_duration_short(reset_5h)
        )
    } else {
        format_tokens(tok_5h)
    };

    vec![
        QuotaMetric {
            window_label: "5h".to_string(),
            remaining_percent: (100.0 - used_5h).clamp(0.0, 100.0),
            value_text: None,
            detail: Some(detail_5h),
        },
        QuotaMetric {
            window_label: "7d".to_string(),
            remaining_percent: (100.0 - used_7d).clamp(0.0, 100.0),
            value_text: None,
            detail: Some(format_tokens(tok_7d)),
        },
    ]
}

fn collect_claude_context_and_session_from_dir(
    projects_dir: &Path,
    cwd: &str,
    explicit_session_id: Option<&str>,
    pinned_session_id: Option<&str>,
    status_secs: Option<u64>,
    working_since_secs: Option<u64>,
    now_secs: u64,
) -> (Option<ContextUsage>, Option<String>) {
    let Some(mode) = resolve_context_mode(
        explicit_session_id,
        pinned_session_id,
        status_secs,
        working_since_secs,
    ) else {
        return (None, None);
    };
    if !projects_dir.is_dir() || cwd.trim().is_empty() {
        return (None, None);
    }
    let target_cwd = canonicalize_or_normalize_path(cwd);
    let min_mtime = UNIX_EPOCH + Duration::from_secs(now_secs.saturating_sub(7 * 86_400));
    let mut files = Vec::new();
    collect_recursive_files(projects_dir, "jsonl", Some(min_mtime), &mut files);
    files.retain(|(_, path)| !is_claude_subagent_transcript_path(path));
    files.sort_by_key(|a| std::cmp::Reverse(a.0));

    let mut direct_best: Option<(u64, SystemTime, ContextUsage, Option<String>)> = None;
    let mut settled_candidates = Vec::new();
    let mut scanned_cwd_matches = 0usize;

    for (mtime, path) in files.into_iter().take(256) {
        if let Some(hc) = read_claude_head_cwd(&path) {
            if hc != target_cwd {
                continue;
            }
            scanned_cwd_matches += 1;
            if scanned_cwd_matches > 32 {
                break;
            }
        }
        let mtime_secs = mtime
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(now_secs);
        let Some((sess_id, eff_ts, ctx)) =
            parse_claude_file_tail_context(&path, &target_cwd, mtime_secs)
        else {
            continue;
        };
        match mode {
            ContextResolutionMode::Explicit(target_sid) => {
                let matches_sid = sess_id.as_deref() == Some(target_sid)
                    || path.file_stem().and_then(|s| s.to_str()) == Some(target_sid);
                if matches_sid
                    && direct_best
                        .as_ref()
                        .is_none_or(|(prev_ts, prev_m, _, _)| (eff_ts, mtime) > (*prev_ts, *prev_m))
                {
                    direct_best = Some((
                        eff_ts,
                        mtime,
                        ctx,
                        sess_id.or_else(|| Some(target_sid.to_string())),
                    ));
                }
            }
            ContextResolutionMode::WorkingPin {
                session_id: pid,
                working_since_secs: work_start,
            } => {
                let matches_sid = sess_id.as_deref() == Some(pid)
                    || path.file_stem().and_then(|s| s.to_str()) == Some(pid);
                if matches_sid
                    && eff_ts >= work_start.saturating_sub(WORKING_PIN_MAX_SKEW_SECS)
                    && direct_best
                        .as_ref()
                        .is_none_or(|(prev_ts, prev_m, _, _)| (eff_ts, mtime) > (*prev_ts, *prev_m))
                {
                    direct_best = Some((
                        eff_ts,
                        mtime,
                        ctx,
                        sess_id.or_else(|| Some(pid.to_string())),
                    ));
                }
            }
            ContextResolutionMode::Settled(target) => {
                let diff = eff_ts.abs_diff(target);
                if diff <= SETTLED_CONTEXT_MATCH_MAX_DIFF_SECS {
                    settled_candidates.push(SettledContextCandidate {
                        diff,
                        eff_ts,
                        mtime,
                        context: ctx,
                        session_id: sess_id,
                    });
                }
            }
        }
    }

    match mode {
        ContextResolutionMode::Explicit(_) | ContextResolutionMode::WorkingPin { .. } => {
            match direct_best {
                Some((_, _, ctx, sid)) => (Some(ctx), sid),
                None => (None, None),
            }
        }
        ContextResolutionMode::Settled(_) => select_unambiguous_settled_context(settled_candidates),
    }
}

#[cfg(test)]
pub fn collect_claude_context_from_dir(
    projects_dir: &Path,
    cwd: &str,
    status_secs: Option<u64>,
    now_secs: u64,
) -> Option<ContextUsage> {
    collect_claude_context_and_session_from_dir(
        projects_dir,
        cwd,
        None,
        None,
        status_secs,
        None,
        now_secs,
    )
    .0
}

fn collect_claude_metrics_and_context(
    now_secs: u64,
    cfg: &QuotaFileConfig,
    cache: &mut ClaudeFileCache,
    hint: Option<&AgySessionHint>,
) -> (Vec<QuotaMetric>, Option<ContextUsage>, Option<String>) {
    let Some(home) = home_dir() else {
        return (Vec::new(), None, None);
    };
    let projects_dir = home.join(".claude/projects");
    let metrics = collect_claude_metrics_from_dir_cached(&projects_dir, now_secs, cfg, cache);
    let (context, resolved_sid) = hint
        .and_then(|h| h.cwd.as_deref())
        .map(|cwd| {
            collect_claude_context_and_session_from_dir(
                &projects_dir,
                cwd,
                hint.and_then(|h| h.conversation_id.as_deref()),
                hint.and_then(|h| h.pinned_session_id.as_deref()),
                hint.and_then(|h| h.status_secs),
                hint.and_then(|h| h.working_since_secs),
                now_secs,
            )
        })
        .unwrap_or((None, None));
    (metrics, context, resolved_sid)
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum AgyTimestamp<'a> {
    Str(#[serde(borrow)] std::borrow::Cow<'a, str>),
    Num(u64),
}

#[derive(serde::Deserialize)]
struct AgyTranscriptLine<'a> {
    #[serde(rename = "type", borrow)]
    kind: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow)]
    created_at: Option<AgyTimestamp<'a>>,
    #[serde(borrow)]
    timestamp: Option<AgyTimestamp<'a>>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
}

fn extract_agy_timestamp(ts: Option<AgyTimestamp<'_>>) -> Option<u64> {
    match ts? {
        AgyTimestamp::Str(s) => parse_utc_iso8601_secs(&s),
        AgyTimestamp::Num(n) => Some(n),
    }
}

fn parse_antigravity_transcript_step(line: &str) -> Option<(u64, u64, u64)> {
    if !line.contains("\"PLANNER_RESPONSE\"") {
        return None;
    }
    let parsed = serde_json::from_str::<AgyTranscriptLine<'_>>(line).ok()?;
    if parsed.kind.as_deref() != Some("PLANNER_RESPONSE") {
        return None;
    }
    let ts = extract_agy_timestamp(parsed.created_at)
        .or_else(|| extract_agy_timestamp(parsed.timestamp))?;
    let in_toks = parsed.input_tokens.unwrap_or(0);
    let out_toks = parsed.output_tokens.unwrap_or(0);
    let cache_read = parsed.cache_read_tokens.unwrap_or(0);
    let billable = in_toks.saturating_add(out_toks);
    let context = in_toks.saturating_add(cache_read);
    Some((ts, billable, context))
}

#[cfg(test)]
pub fn count_antigravity_transcript_steps_in_str(
    text: &str,
    cutoff_5h: u64,
    midnight_secs: u64,
) -> (u64, u64) {
    let mut steps_5h = 0u64;
    let mut steps_day = 0u64;
    for line in text.lines() {
        let Some((ts, _, _)) = parse_antigravity_transcript_step(line) else {
            continue;
        };
        if ts >= midnight_secs {
            steps_day += 1;
        }
        if ts >= cutoff_5h {
            steps_5h += 1;
        }
    }
    (steps_5h, steps_day)
}

type AgyFileEntry = (SystemTime, u64, Vec<(u64, u64, u64)>);

#[derive(Default)]
pub struct AgyFileCache {
    entries: HashMap<PathBuf, AgyFileEntry>,
}

fn parse_antigravity_transcript_file_records(path: &Path) -> Option<Vec<(u64, u64, u64)>> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut buf = Vec::new();
    let mut records = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                let line = String::from_utf8_lossy(&buf);
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if let Some(rec) = parse_antigravity_transcript_step(trimmed) {
                    records.push(rec);
                }
            }
            Err(_) => return None,
        }
    }
    Some(records)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedAgySession {
    pub root_id: Option<String>,
    pub all_ids: HashSet<String>,
    pub context_ambiguous: bool,
}

pub fn resolve_antigravity_session_with_root(
    agy_root: &Path,
    hint: &AgySessionHint,
) -> ResolvedAgySession {
    let fallback = || {
        let mut all_ids = HashSet::new();
        let mut root_id = None;
        if let Some(id) = hint
            .conversation_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            root_id = Some(id.to_string());
            all_ids.insert(id.to_string());
        }
        let context_ambiguous = root_id.is_none();
        ResolvedAgySession {
            root_id,
            all_ids,
            context_ambiguous,
        }
    };

    let db_path = agy_root.join("conversation_summaries.db");
    if !db_path.is_file() {
        return fallback();
    }

    let script = r#"
import datetime, json, os, re, sqlite3, sys, urllib.parse

db_path, explicit_id, cwd_arg, title_arg, target_secs_arg, is_working_arg, pinned_id_arg = sys.argv[1:8]
is_working = is_working_arg.strip() == "1"
pinned_id = pinned_id_arg.strip()
target_secs = None
if target_secs_arg.strip():
    try:
        target_secs = int(target_secs_arg.strip())
    except ValueError:
        target_secs = None

def parse_ts_secs(s):
    if not s:
        return 0
    txt = str(s).strip().replace("Z", "+00:00")
    txt = re.sub(r"\.\d+", "", txt)
    try:
        dt = datetime.datetime.fromisoformat(txt)
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=datetime.timezone.utc)
        return int(dt.timestamp())
    except Exception:
        return 0

def read_last_event_ts(tp):
    try:
        sz = os.path.getsize(tp)
        with open(tp, "rb") as f:
            if sz > 65536:
                f.seek(sz - 65536)
            chunk = f.read().decode("utf-8", "replace")
        for line in reversed(chunk.splitlines()):
            s = line.strip()
            if not s.startswith("{"):
                continue
            try:
                obj = json.loads(s)
            except Exception:
                continue
            val = obj.get("created_at") if obj.get("created_at") is not None else obj.get("timestamp")
            if isinstance(val, (int, float)) and val > 0:
                return int(val)
            if isinstance(val, str):
                ts = parse_ts_secs(val)
                if ts > 0:
                    return ts
    except OSError:
        pass
    return 0

conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True, timeout=1.0)
rows = conn.execute(
    "SELECT conversation_id, title, workspace_uris, parent_conversation_id, not_fully_idle, last_modified_time "
    "FROM conversation_summaries"
).fetchall()
parents = {}
try:
    for cid, pid in conn.execute("SELECT conversation_id, parent_id FROM conversation_parents").fetchall():
        if cid and pid:
            parents[cid] = pid
except sqlite3.OperationalError:
    pass

children = {}
top_rows = []
for cid, row_title, wuri, pid, active, lmt in rows:
    if not cid:
        continue
    eff_pid = (pid or "").strip() or parents.get(cid, "")
    if eff_pid:
        children.setdefault(eff_pid, []).append(cid)
    else:
        top_rows.append((cid, row_title or "", wuri or "", int(bool(active)), str(lmt or "")))

target_id = explicit_id.strip() or None
context_ambiguous = False
if target_id is None:
    norm_cwd = os.path.realpath(cwd_arg.strip()) if cwd_arg.strip() else ""
    title_candidates = [t.strip().lower() for t in title_arg.splitlines() if t.strip()]
    best = None
    candidates = []
    for cid, row_title, wuri, active, lmt in top_rows:
        paths = []
        try:
            uris = json.loads(wuri) if wuri else []
        except Exception:
            uris = []
        if isinstance(uris, list):
            for u in uris:
                if isinstance(u, str) and u.startswith("file://"):
                    p = urllib.parse.unquote(urllib.parse.urlparse(u).path)
                    if p:
                        paths.append(os.path.realpath(p))
        cwd_exact = bool(norm_cwd) and norm_cwd in paths
        cwd_prefix = False
        if bool(norm_cwd) and not cwd_exact:
            for wp in paths:
                pref = wp.rstrip(os.sep)
                if pref and norm_cwd.startswith(pref + os.sep):
                    cwd_prefix = True
                    break
        rt = row_title.strip().lower()
        title_exact = len(rt) >= 3 and any(rt == tc for tc in title_candidates)
        title_sub = len(rt) >= 3 and any(rt in tc for tc in title_candidates)
        if cwd_exact and title_exact:
            tier = 5
        elif cwd_exact and title_sub:
            tier = 4
        elif cwd_exact:
            tier = 3
        elif title_exact or title_sub:
            tier = 2
        elif cwd_prefix:
            tier = 1
        else:
            continue
        if target_secs is not None:
            tp = os.path.join(os.path.dirname(db_path), "brain", cid, ".system_generated", "logs", "transcript.jsonl")
            ev_ts = read_last_event_ts(tp)
            if ev_ts == 0:
                try:
                    ev_ts = int(os.path.getmtime(tp))
                except OSError:
                    ev_ts = 0
            eff_ts = max(parse_ts_secs(lmt), ev_ts)
            diff = abs(eff_ts - target_secs) if eff_ts > 0 else 10**12
            close = 1 if diff <= 3600 else 0
            score = (tier, close, -diff, active, lmt, cid)
            candidates.append((score, cid, tier, active, diff, close))
        else:
            score = (tier, active, lmt, cid)
            candidates.append((score, cid, tier, active, None, 0))
        if best is None or score > best[0]:
            best = (score, cid)
    if best is None:
        context_ambiguous = True
    else:
        target_id = best[1]
        best_score = best[0]
        best_tier = best_score[0]
        winning_tier = [c for c in candidates if c[2] == best_tier]
        if target_secs is not None:
            best_close = best_score[1]
            best_diff = -best_score[2]
            if best_close == 0 or (best_tier < 4 and best_diff > 180):
                context_ambiguous = True
            else:
                close_diffs = sorted(c[4] for c in winning_tier if c[5] == 1)
                if len(close_diffs) >= 2 and close_diffs[1] <= close_diffs[0] + 30:
                    context_ambiguous = True
        else:
            active_in_tier = [c for c in winning_tier if c[3] == 1]
            if best_tier >= 4:
                if len(winning_tier) > 1 and len(active_in_tier) != 1:
                    context_ambiguous = True
            elif is_working:
                if pinned_id and any(c[1] == pinned_id for c in active_in_tier):
                    target_id = pinned_id
                    context_ambiguous = False
                elif len(active_in_tier) == 1:
                    target_id = active_in_tier[0][1]
                    context_ambiguous = False
                else:
                    context_ambiguous = True
            else:
                context_ambiguous = True

out = []
if target_id:
    seen = {target_id}
    queue = [target_id]
    while queue:
        cur = queue.pop()
        out.append(cur)
        for ch in children.get(cur, []):
            if ch not in seen:
                seen.add(ch)
                queue.append(ch)
print(json.dumps({"root": target_id, "ids": out, "context_ambiguous": context_ambiguous}))
"#;

    let explicit_arg = hint.conversation_id.as_deref().unwrap_or("");
    let cwd_arg = hint.cwd.as_deref().unwrap_or("");
    let title_arg = hint.title.as_deref().unwrap_or("");
    let target_secs_arg = hint.status_secs.map(|s| s.to_string()).unwrap_or_default();
    let is_working_arg = if hint.is_working { "1" } else { "0" };
    let pinned_id_arg = hint.pinned_session_id.as_deref().unwrap_or("");
    let Some(stdout) = run_command_stdout_with_timeout(
        "python3",
        [
            OsStr::new("-c"),
            OsStr::new(script),
            db_path.as_os_str(),
            OsStr::new(explicit_arg),
            OsStr::new(cwd_arg),
            OsStr::new(title_arg),
            OsStr::new(&target_secs_arg),
            OsStr::new(is_working_arg),
            OsStr::new(pinned_id_arg),
        ],
        QUOTA_LOCAL_HELPER_TIMEOUT,
    ) else {
        return fallback();
    };
    let Ok(val) = serde_json::from_str::<Value>(stdout.trim()) else {
        return fallback();
    };
    let root_id = val
        .get("root")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let all_ids = val
        .get("ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    let context_ambiguous = val
        .get("context_ambiguous")
        .and_then(Value::as_bool)
        .unwrap_or(root_id.is_none());
    ResolvedAgySession {
        root_id,
        all_ids,
        context_ambiguous,
    }
}

#[cfg(test)]
pub fn resolve_antigravity_session_ids(agy_root: &Path, hint: &AgySessionHint) -> HashSet<String> {
    resolve_antigravity_session_with_root(agy_root, hint).all_ids
}

fn antigravity_window_metric(label: &str, steps: u64, tokens: u64) -> QuotaMetric {
    if tokens > 0 {
        QuotaMetric::usage(
            label,
            format_tokens(tokens),
            (steps > 0).then(|| format_steps_compact(steps)),
        )
    } else if steps > 0 {
        QuotaMetric::usage(label, format_steps_compact(steps), None)
    } else {
        QuotaMetric::usage(label, "0", None)
    }
}

pub fn collect_antigravity_metrics_and_context_from_brain_dir_cached(
    brain_dir: &Path,
    now_secs: u64,
    utc_offset_secs: i64,
    root_id: Option<&str>,
    session_ids: &HashSet<String>,
    cache: &mut AgyFileCache,
) -> (Vec<QuotaMetric>, Option<ContextUsage>) {
    if !brain_dir.is_dir() {
        return (Vec::new(), None);
    }

    let cut_5h = now_secs.saturating_sub(5 * 3_600);
    let midnight_secs = today_midnight_unix_secs(now_secs, utc_offset_secs);
    let cut_7d = now_secs.saturating_sub(7 * 86_400);
    let cut_30d = now_secs.saturating_sub(30 * 86_400);
    let min_cutoff_secs = cut_30d.min(cut_7d).min(midnight_secs).min(cut_5h);
    let min_mtime = UNIX_EPOCH.checked_add(Duration::from_secs(min_cutoff_secs));

    if cache.entries.len() > 1024 {
        cache
            .entries
            .retain(|_, (mt, _, _)| min_mtime.is_none_or(|m| *mt >= m));
    }

    let mut sess_steps = 0u64;
    let mut sess_toks = 0u64;
    let mut steps_5h = 0u64;
    let mut toks_5h = 0u64;
    let mut steps_day = 0u64;
    let mut toks_day = 0u64;
    let mut steps_7d = 0u64;
    let mut toks_7d = 0u64;
    let mut steps_30d = 0u64;
    let mut toks_30d = 0u64;
    let mut root_context_tokens: Option<u64> = None;

    if let Ok(entries) = fs::read_dir(brain_dir) {
        for entry in entries.flatten() {
            let conv_id = entry.file_name();
            let conv_id_str = conv_id.to_string_lossy();
            let is_session = session_ids.contains(conv_id_str.as_ref());
            let is_root = root_id.is_some_and(|r| r == conv_id_str.as_ref());
            let log_path = entry.path().join(".system_generated/logs/transcript.jsonl");
            let Ok(meta) = fs::metadata(&log_path) else {
                continue;
            };
            let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
            let file_len = meta.len();
            if !(is_session || is_root) && min_mtime.is_some_and(|m| mtime < m) {
                continue;
            }
            let records = match cache.entries.get(&log_path) {
                Some((cached_mtime, cached_len, recs))
                    if *cached_mtime == mtime && *cached_len == file_len =>
                {
                    recs.as_slice()
                }
                _ => {
                    let Some(parsed) = parse_antigravity_transcript_file_records(&log_path) else {
                        continue;
                    };
                    cache
                        .entries
                        .insert(log_path.clone(), (mtime, file_len, parsed));
                    cache.entries.get(&log_path).unwrap().2.as_slice()
                }
            };

            if is_root {
                if let Some(ctx) = records
                    .iter()
                    .rev()
                    .find_map(|&(_, _, c)| (c > 0).then_some(c))
                {
                    root_context_tokens = Some(ctx);
                }
            }

            for &(ts, toks, _ctx) in records {
                if is_session {
                    sess_steps += 1;
                    sess_toks = sess_toks.saturating_add(toks);
                }
                if ts >= cut_30d {
                    steps_30d += 1;
                    toks_30d = toks_30d.saturating_add(toks);
                    if ts >= cut_7d {
                        steps_7d += 1;
                        toks_7d = toks_7d.saturating_add(toks);
                    }
                    if ts >= midnight_secs {
                        steps_day += 1;
                        toks_day = toks_day.saturating_add(toks);
                    }
                    if ts >= cut_5h {
                        steps_5h += 1;
                        toks_5h = toks_5h.saturating_add(toks);
                    }
                }
            }
        }
    }

    let mut out = Vec::with_capacity(5);
    if !session_ids.is_empty() {
        out.push(antigravity_window_metric("会话", sess_steps, sess_toks));
    }
    out.push(antigravity_window_metric("5h", steps_5h, toks_5h));
    out.push(antigravity_window_metric("今日", steps_day, toks_day));
    out.push(antigravity_window_metric("7d", steps_7d, toks_7d));
    out.push(antigravity_window_metric("30d", steps_30d, toks_30d));
    let context = root_context_tokens.map(|tokens| ContextUsage {
        tokens,
        window: None,
    });
    (out, context)
}

#[cfg(test)]
pub fn collect_antigravity_metrics_from_brain_dir_cached(
    brain_dir: &Path,
    now_secs: u64,
    utc_offset_secs: i64,
    session_ids: &HashSet<String>,
    cache: &mut AgyFileCache,
) -> Vec<QuotaMetric> {
    collect_antigravity_metrics_and_context_from_brain_dir_cached(
        brain_dir,
        now_secs,
        utc_offset_secs,
        None,
        session_ids,
        cache,
    )
    .0
}

fn collect_antigravity_metrics_and_context_with_dirs(
    agy_root: Option<&Path>,
    bridge_cache_dir: Option<&Path>,
    now_secs: u64,
    utc_offset_secs: i64,
    hint: Option<&AgySessionHint>,
    cache: &mut AgyFileCache,
) -> (Vec<QuotaMetric>, Option<ContextUsage>, Option<String>) {
    let bridge = bridge_cache_dir
        .map(|dir| crate::agy_bridge::read_antigravity_bridge_state(dir, now_secs, hint))
        .unwrap_or_default();

    if let (Some(bridge_metrics), true) = (bridge.metrics.clone(), bridge.session_matched) {
        return (bridge_metrics, bridge.context, bridge.conversation_id);
    }

    let (fallback_metrics, fallback_context, fallback_sid) = match agy_root {
        Some(root) => {
            let brain_dir = root.join("brain");
            if brain_dir.is_dir() {
                let resolved = hint
                    .map(|h| resolve_antigravity_session_with_root(root, h))
                    .unwrap_or_default();
                let context_root = (!resolved.context_ambiguous)
                    .then_some(resolved.root_id.as_deref())
                    .flatten();
                let (metrics, context) =
                    collect_antigravity_metrics_and_context_from_brain_dir_cached(
                        &brain_dir,
                        now_secs,
                        utc_offset_secs,
                        context_root,
                        &resolved.all_ids,
                        cache,
                    );
                (metrics, context, context_root.map(str::to_string))
            } else {
                (Vec::new(), None, None)
            }
        }
        None => (Vec::new(), None, None),
    };

    let metrics = bridge.metrics.unwrap_or(fallback_metrics);
    let (context, resolved_sid) = if bridge.session_matched {
        (bridge.context, bridge.conversation_id)
    } else {
        (fallback_context, fallback_sid)
    };
    (metrics, context, resolved_sid)
}

fn collect_antigravity_metrics_and_context(
    now_secs: u64,
    hint: Option<&AgySessionHint>,
    cache: &mut AgyFileCache,
) -> (Vec<QuotaMetric>, Option<ContextUsage>, Option<String>) {
    let agy_root = home_dir().map(|h| h.join(".gemini/antigravity-cli"));
    let bridge_dir = crate::agy_bridge::default_bridge_cache_dir();
    collect_antigravity_metrics_and_context_with_dirs(
        agy_root.as_deref(),
        bridge_dir.as_deref(),
        now_secs,
        local_utc_offset_secs(),
        hint,
        cache,
    )
}

pub fn parse_freebuff_session_quota_json(text: &str, now_secs: u64) -> Option<Vec<QuotaMetric>> {
    let val: Value = serde_json::from_str(text.trim()).ok()?;
    if let Some(exp) = val
        .get("expires_at")
        .or_else(|| val.get("resets_at"))
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(parse_utc_iso8601_secs))
        })
    {
        if exp > 0 && now_secs >= exp {
            return None;
        }
    }
    let rem_pct = if let Some(rem) = val.get("remaining_percent").and_then(Value::as_f64) {
        rem.clamp(0.0, 100.0)
    } else if let Some(used_pct) = val.get("used_percent").and_then(Value::as_f64) {
        (100.0 - used_pct).clamp(0.0, 100.0)
    } else {
        let used = val
            .get("used")
            .or_else(|| val.get("requests_used"))
            .and_then(Value::as_u64)?;
        let limit = val
            .get("limit")
            .or_else(|| val.get("requests_limit"))
            .and_then(Value::as_u64)
            .filter(|&l| l > 0)?;
        let used_pct = ((used as f64 / limit as f64) * 100.0).clamp(0.0, 100.0);
        (100.0 - used_pct).clamp(0.0, 100.0)
    };
    let label = val
        .get("window_label")
        .or_else(|| val.get("window"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("会话")
        .to_string();
    let detail = val
        .get("detail")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(ToString::to_string)
        .or_else(|| {
            let used = val
                .get("used")
                .or_else(|| val.get("requests_used"))
                .and_then(Value::as_u64)?;
            let limit = val
                .get("limit")
                .or_else(|| val.get("requests_limit"))
                .and_then(Value::as_u64)?;
            Some(format!("{used}/{limit}"))
        });
    Some(vec![QuotaMetric {
        window_label: label,
        remaining_percent: rem_pct,
        value_text: None,
        detail,
    }])
}

fn collect_freebuff_metrics(now_secs: u64) -> Vec<QuotaMetric> {
    let Some(home) = home_dir() else {
        return Vec::new();
    };
    for rel in [
        ".cache/herdr-freebuff/session_quota.json",
        ".config/freebuff/session_quota.json",
    ] {
        let path = home.join(rel);
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        if let Some(metrics) = parse_freebuff_session_quota_json(&text, now_secs) {
            return metrics;
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_focused_agent_from_terminal_fields_and_ignores_plain_shell() {
        let mut info = TerminalInfo {
            address: "t1".to_string(),
            title: "zsh".to_string(),
            fg_name: Some("zsh".to_string()),
            ..Default::default()
        };
        assert_eq!(detect_agent_from_terminal(&info), None);

        info.fg_name = Some("codex".to_string());
        assert_eq!(detect_agent_from_terminal(&info), Some(AgentKind::Codex));

        info.fg_name = None;
        info.status_app = Some("antigravity".to_string());
        assert_eq!(
            detect_agent_from_terminal(&info),
            Some(AgentKind::Antigravity)
        );

        info.status_app = None;
        info.title = "opencode ~/project".to_string();
        assert_eq!(detect_agent_from_terminal(&info), Some(AgentKind::OpenCode));

        info.title = "claude --resume".to_string();
        assert_eq!(detect_agent_from_terminal(&info), Some(AgentKind::Claude));
    }

    #[test]
    fn renders_8_step_unicode_progress_bar_accurately() {
        assert_eq!(render_progress_bar(0.0, 8), "░░░░░░░░");
        assert_eq!(render_progress_bar(50.0, 8), "████░░░░");
        assert_eq!(render_progress_bar(100.0, 8), "████████");
        let bar_49 = render_progress_bar(49.0, 8);
        assert_eq!(bar_49.chars().count(), 8);
        assert!(bar_49.starts_with("███▉"));
    }

    #[test]
    fn parses_codex_rate_limits_as_remaining_percentage_and_resets_expired_windows() {
        let sample = r#"{"timestamp":"2026-11-11T04:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":17.0,"window_minutes":300,"resets_at":2000},"secondary":{"used_percent":84.0,"window_minutes":10080,"resets_at":500000}}}}"#;

        // Before `resets_at`: 5h has 83% remaining (100 - 17), 7d has 16% remaining (100 - 84)
        let metrics = parse_codex_rate_limits_from_jsonl(sample, 1000).unwrap();
        assert_eq!(metrics.len(), 2);
        assert_eq!(metrics[0].window_label, "5h");
        assert_eq!(metrics[0].remaining_percent, 83.0);
        assert_eq!(metrics[0].detail.as_deref(), Some("16m"));
        assert_eq!(metrics[1].window_label, "7d");
        assert_eq!(metrics[1].remaining_percent, 16.0);

        // After primary `resets_at` (2500 >= 2000): 5h window restores to 100% remaining
        let expired = parse_codex_rate_limits_from_jsonl(sample, 2500).unwrap();
        assert_eq!(expired[0].remaining_percent, 100.0);
        assert_eq!(expired[0].detail, None);
        assert_eq!(expired[1].remaining_percent, 16.0);

        // Null or incomplete window objects are skipped instead of emitting fake 100% bars
        let partial = r#"{"timestamp":"2026-11-11T04:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":25.0,"window_minutes":300,"resets_at":2000},"secondary":null}}}"#;
        let partial_metrics = parse_codex_rate_limits_from_jsonl(partial, 1000).unwrap();
        assert_eq!(partial_metrics.len(), 1);
        assert_eq!(partial_metrics[0].window_label, "5h");
        assert_eq!(partial_metrics[0].remaining_percent, 75.0);

        let missing_used = r#"{"timestamp":"2026-11-11T04:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"window_minutes":300},"secondary":null}}}"#;
        assert!(parse_codex_rate_limits_from_jsonl(missing_used, 1000).is_none());
    }

    #[test]
    fn collects_antigravity_metrics_locally_from_brain_dir_and_handles_missing_dir() {
        use std::io::Write;

        assert_eq!(format_tokens(1_500_000_000), "1.5B");
        assert_eq!(format_steps_compact(559), "559步");
        assert_eq!(format_steps_compact(12_300), "12.3k步");

        let tmp_dir =
            std::env::temp_dir().join(format!("hct_test_agy_brain_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);

        let now_secs = now_unix_secs().max(40 * 86_400);
        let utc_offset_secs = 12 * 3_600 - (now_secs % 86_400) as i64;
        let mut cache = AgyFileCache::default();
        let mut session_ids = HashSet::new();
        session_ids.insert("conv_main".to_string());
        session_ids.insert("conv_sub".to_string());

        // Missing brain directory returns empty metrics rather than bogus zero counters
        assert!(collect_antigravity_metrics_from_brain_dir_cached(
            &tmp_dir,
            now_secs,
            utc_offset_secs,
            &session_ids,
            &mut cache,
        )
        .is_empty());

        let write_conv = |id: &str| {
            let log_dir = tmp_dir.join(id).join(".system_generated/logs");
            fs::create_dir_all(&log_dir).unwrap();
            log_dir.join("transcript.jsonl")
        };

        let main_log = write_conv("conv_main");
        let mut f = File::create(&main_log).unwrap();
        // Event A: within 5h/today/7d/30d/session, placed before >600 KiB filler to verify full-file streaming
        writeln!(
            f,
            "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":{},\"input_tokens\":1000,\"output_tokens\":500}}",
            now_secs - 3_600
        )
        .unwrap();
        let filler_line = format!(
            "{{\"type\":\"USER_INPUT\",\"created_at\":{},\"content\":\"{}\"}}\n",
            now_secs - 3_500,
            "x".repeat(2048)
        );
        for _ in 0..320 {
            f.write_all(filler_line.as_bytes()).unwrap();
        }
        // Event B: >30d old (counted in current session only, excluded from 30d/7d/today/5h)
        writeln!(
            f,
            "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":{},\"input_tokens\":10000,\"output_tokens\":0}}",
            now_secs - 35 * 86_400
        )
        .unwrap();
        // Event C: earlier today (midnight is now_secs - 12h), outside 5h
        writeln!(
            f,
            "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":{},\"input_tokens\":2000,\"output_tokens\":500}}",
            now_secs - 8 * 3_600
        )
        .unwrap();
        // Invalid UTF-8 and malformed JSON lines should be skipped cleanly
        f.write_all(b"{\"type\":\"PLANNER_RESPONSE\",\"bad\":\xff}\n")
            .unwrap();
        f.write_all(b"{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\n")
            .unwrap();
        // Event D: recent within 5h; `cache_read_tokens` must not inflate uncached+output count
        writeln!(
            f,
            "{{\"type\":\"PLANNER_RESPONSE\",\"timestamp\":{},\"input_tokens\":500,\"output_tokens\":500,\"cache_read_tokens\":99999}}",
            now_secs - 600
        )
        .unwrap();
        drop(f);

        // Subagent belonging to current session, 3 days ago (7d & 30d & session)
        let sub_log = write_conv("conv_sub");
        fs::write(
            &sub_log,
            format!(
                "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":{},\"input_tokens\":4000,\"output_tokens\":1000}}\n",
                now_secs - 3 * 86_400
            ),
        )
        .unwrap();

        // Unrelated conversation with 15d and 2h events
        let other_log = write_conv("conv_other");
        fs::write(
            &other_log,
            format!(
                "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":{},\"input_tokens\":20000,\"output_tokens\":0}}\n{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":{},\"input_tokens\":3000,\"output_tokens\":0}}\n",
                now_secs - 15 * 86_400,
                now_secs - 2 * 3_600
            ),
        )
        .unwrap();

        let metrics = collect_antigravity_metrics_from_brain_dir_cached(
            &tmp_dir,
            now_secs,
            utc_offset_secs,
            &session_ids,
            &mut cache,
        );
        assert_eq!(metrics.len(), 5);
        assert_eq!(metrics[0].window_label, "会话");
        assert_eq!(metrics[0].value_text.as_deref(), Some("20k"));
        assert_eq!(metrics[0].detail.as_deref(), Some("5步"));
        assert_eq!(metrics[1].window_label, "5h");
        assert_eq!(metrics[1].value_text.as_deref(), Some("6k"));
        assert_eq!(metrics[1].detail.as_deref(), Some("3步"));
        assert_eq!(metrics[2].window_label, "今日");
        assert_eq!(metrics[2].value_text.as_deref(), Some("8k"));
        assert_eq!(metrics[2].detail.as_deref(), Some("4步"));
        assert_eq!(metrics[3].window_label, "7d");
        assert_eq!(metrics[3].value_text.as_deref(), Some("13k"));
        assert_eq!(metrics[3].detail.as_deref(), Some("5步"));
        assert_eq!(metrics[4].window_label, "30d");
        assert_eq!(metrics[4].value_text.as_deref(), Some("33k"));
        assert_eq!(metrics[4].detail.as_deref(), Some("6步"));

        // Appending invalidates the cached `conv_main` entry and updates counts immediately
        let mut f = fs::OpenOptions::new().append(true).open(&main_log).unwrap();
        writeln!(
            f,
            "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":{},\"input_tokens\":1000000,\"output_tokens\":0}}",
            now_secs - 100
        )
        .unwrap();
        drop(f);

        let updated = collect_antigravity_metrics_from_brain_dir_cached(
            &tmp_dir,
            now_secs,
            utc_offset_secs,
            &session_ids,
            &mut cache,
        );
        assert_eq!(updated[0].value_text.as_deref(), Some("1.0M"));
        assert_eq!(updated[0].detail.as_deref(), Some("6步"));
        assert_eq!(updated[1].value_text.as_deref(), Some("1.0M"));
        assert_eq!(updated[1].detail.as_deref(), Some("4步"));

        // When no current session matches, omit `会话` and return the 4 global time windows
        let no_sess = collect_antigravity_metrics_from_brain_dir_cached(
            &tmp_dir,
            now_secs,
            utc_offset_secs,
            &HashSet::new(),
            &mut cache,
        );
        let _ = fs::remove_dir_all(&tmp_dir);

        assert_eq!(no_sess.len(), 4);
        assert_eq!(no_sess[0].window_label, "5h");
        assert_eq!(no_sess[1].window_label, "今日");
        assert_eq!(no_sess[2].window_label, "7d");
        assert_eq!(no_sess[3].window_label, "30d");
    }

    #[test]
    fn resolves_antigravity_session_ids_from_argv_and_sqlite_summaries() {
        assert_eq!(
            extract_conversation_id_from_argv(&[
                "agy".to_string(),
                "--conversation".to_string(),
                "conv-1".to_string()
            ]),
            Some("conv-1".to_string())
        );
        assert_eq!(
            extract_conversation_id_from_argv(&[
                "agy".to_string(),
                "--conversation=conv-2".to_string()
            ]),
            Some("conv-2".to_string())
        );
        assert_eq!(
            extract_conversation_id_from_argv(&["agy".to_string(), "--continue".to_string()]),
            None
        );

        let tmp_dir = std::env::temp_dir().join(format!("hct_test_agy_db_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        let proj_a = tmp_dir.join("proj_a");
        let proj_a_sub = proj_a.join("nested");
        let proj_b = tmp_dir.join("proj_b");
        let unrelated = tmp_dir.join("unrelated");
        fs::create_dir_all(&proj_a_sub).unwrap();
        fs::create_dir_all(&proj_b).unwrap();
        fs::create_dir_all(&unrelated).unwrap();

        let db_path = tmp_dir.join("conversation_summaries.db");
        let py_setup = r#"
import json, sqlite3, sys
db_path, proj_a, proj_b = sys.argv[1:4]
conn = sqlite3.connect(db_path)
conn.execute(
    "CREATE TABLE conversation_summaries ("
    "conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT, "
    "parent_conversation_id TEXT, not_fully_idle INTEGER, last_modified_time TEXT)"
)
conn.execute(
    "CREATE TABLE conversation_parents (conversation_id TEXT PRIMARY KEY, parent_id TEXT)"
)
uri_a = json.dumps(["file://" + proj_a])
uri_b = json.dumps(["file://" + proj_b])
rows = [
    ("conv_active_a", "Refactor Usage Bar", uri_a, "", 1, "2026-11-26T10:00:00Z"),
    ("conv_idle_a", "Old Session", uri_a, "", 0, "2026-11-26T12:00:00Z"),
    ("conv_sub_col", "", uri_a, "conv_active_a", 0, "2026-11-26T10:01:00Z"),
    ("conv_sub_tbl", "", uri_a, "", 0, "2026-11-26T10:02:00Z"),
    ("conv_grandchild", "", uri_a, "conv_sub_tbl", 0, "2026-11-26T10:03:00Z"),
    ("conv_other", "Other Work", uri_b, "", 1, "2026-11-26T13:00:00Z"),
]
conn.executemany("INSERT INTO conversation_summaries VALUES (?,?,?,?,?,?)", rows)
conn.execute("INSERT INTO conversation_parents VALUES (?,?)", ("conv_sub_tbl", "conv_active_a"))
conn.commit()
"#;
        let setup_out = run_command_stdout_with_timeout(
            "python3",
            [
                OsStr::new("-c"),
                OsStr::new(py_setup),
                db_path.as_os_str(),
                proj_a.as_os_str(),
                proj_b.as_os_str(),
            ],
            Duration::from_secs(3),
        );
        assert!(setup_out.is_some());

        // 1. cwd + title tiebreaker prefers exact matching title over active conversation in same dir
        let title_hint = AgySessionHint {
            conversation_id: None,
            cwd: Some(proj_a.to_string_lossy().into_owned()),
            title: Some("✳ Old Session · agy".to_string()),
            status_secs: None,
            is_working: false,
            ..Default::default()
        };
        let ids_title = resolve_antigravity_session_ids(&tmp_dir, &title_hint);
        assert_eq!(ids_title, HashSet::from(["conv_idle_a".to_string()]));

        // 2. cwd alone prefers active (`not_fully_idle = 1`) and gathers full subagent tree
        let cwd_hint = AgySessionHint {
            conversation_id: None,
            cwd: Some(proj_a.to_string_lossy().into_owned()),
            title: Some("agy".to_string()),
            status_secs: None,
            is_working: false,
            ..Default::default()
        };
        let ids_cwd = resolve_antigravity_session_ids(&tmp_dir, &cwd_hint);
        assert_eq!(
            ids_cwd,
            HashSet::from([
                "conv_active_a".to_string(),
                "conv_sub_col".to_string(),
                "conv_sub_tbl".to_string(),
                "conv_grandchild".to_string(),
            ])
        );

        // 3. Nested subdir matches via cwd_prefix fallback
        let sub_hint = AgySessionHint {
            conversation_id: None,
            cwd: Some(proj_a_sub.to_string_lossy().into_owned()),
            title: None,
            status_secs: None,
            is_working: false,
            ..Default::default()
        };
        let ids_sub = resolve_antigravity_session_ids(&tmp_dir, &sub_hint);
        assert!(ids_sub.contains("conv_active_a"));

        // 4. Unrelated workspace returns empty set
        let none_hint = AgySessionHint {
            conversation_id: None,
            cwd: Some(unrelated.to_string_lossy().into_owned()),
            title: Some("zsh".to_string()),
            status_secs: None,
            is_working: false,
            ..Default::default()
        };
        assert!(resolve_antigravity_session_ids(&tmp_dir, &none_hint).is_empty());

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn detect_focused_agent_stops_at_selected_pane_without_falling_back_to_tab_or_sibling_pane() {
        use crate::model::{SharedSpace, SharedTab};

        let mut world = World::default();
        world.terminals.insert(
            "t_codex".to_string(),
            TerminalInfo {
                address: "t_codex".to_string(),
                title: "codex".to_string(),
                fg_name: Some("codex".to_string()),
                ..Default::default()
            },
        );
        world.terminals.insert(
            "t_shell".to_string(),
            TerminalInfo {
                address: "t_shell".to_string(),
                title: "zsh".to_string(),
                fg_name: Some("zsh".to_string()),
                ..Default::default()
            },
        );
        world.doc.spaces.push(SharedSpace {
            id: "s1".to_string(),
            name: "Main".to_string(),
            folder: String::new(),
            tabs: vec![SharedTab {
                id: "tab1".to_string(),
                name: "codex".to_string(),
                root: serde_json::json!({
                    "type": "row",
                    "children": [
                        { "type": "block", "content": { "terminal": "t_codex" } },
                        { "type": "block", "content": { "terminal": "t_shell" } }
                    ]
                }),
                rest: Default::default(),
            }],
            rest: Default::default(),
        });
        world.active_space_idx = 0;
        world
            .active_tab_by_space
            .insert("s1".to_string(), "tab1".to_string());
        world
            .active_term_by_tab
            .insert("tab1".to_string(), "t_shell".to_string());

        assert_eq!(detect_focused_agent(&world), None);

        world
            .active_term_by_tab
            .insert("tab1".to_string(), "t_codex".to_string());
        assert_eq!(detect_focused_agent(&world), Some(AgentKind::Codex));
    }

    #[test]
    fn filters_antigravity_transcript_steps_by_individual_event_timestamps() {
        let transcript = concat!(
            r#"{"type":"PLANNER_RESPONSE","created_at":"2026-11-09T10:00:00Z"}"#,
            "\n",
            r#"{"type":"PLANNER_RESPONSE","created_at":"2026-11-11T01:00:00Z"}"#,
            "\n",
            r#"{"type":"PLANNER_RESPONSE","created_at":"2026-11-11T08:00:00Z"}"#,
            "\n",
        );
        let now_secs = parse_utc_iso8601_secs("2026-11-11T10:00:00Z").unwrap();
        let cutoff_5h = now_secs - 5 * 3_600; // 05:00:00Z
        let midnight_secs = today_midnight_unix_secs(now_secs, 0); // 00:00:00Z

        let (steps_5h, steps_day) =
            count_antigravity_transcript_steps_in_str(transcript, cutoff_5h, midnight_secs);
        assert_eq!(steps_5h, 1);
        assert_eq!(steps_day, 2);
    }

    #[test]
    fn selects_newest_codex_rate_limit_snapshot_across_session_files() {
        let tmp_dir =
            std::env::temp_dir().join(format!("hct_test_codex_sessions_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let older_snapshot_newer_file = tmp_dir.join("session_a.jsonl");
        let newer_snapshot_older_file = tmp_dir.join("session_b.jsonl");

        let line_newer = r#"{"timestamp":"2026-11-11T10:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":40.0,"window_minutes":300,"resets_at":2000000000}}}}"#;
        let line_older = r#"{"timestamp":"2026-11-11T08:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":10.0,"window_minutes":300,"resets_at":2000000000}}}}"#;

        fs::write(&newer_snapshot_older_file, format!("{line_newer}\n")).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        fs::write(
            &older_snapshot_newer_file,
            format!(
                "{line_older}\n{{\"timestamp\":\"2026-11-11T10:05:00Z\",\"type\":\"other\"}}\n"
            ),
        )
        .unwrap();

        let now_secs = parse_utc_iso8601_secs("2026-11-11T10:06:00Z").unwrap();
        let metrics = collect_codex_metrics_from_sessions_dir(&tmp_dir, now_secs);
        let _ = fs::remove_dir_all(&tmp_dir);

        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].remaining_percent, 60.0);
    }

    #[test]
    fn claude_collector_deduplicates_multi_block_responses_and_skips_malformed_lines() {
        let tmp_dir =
            std::env::temp_dir().join(format!("hct_test_claude_projects_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let now_secs = parse_utc_iso8601_secs("2026-11-11T10:00:00Z").unwrap();
        let transcript = concat!(
            r#"{"timestamp":"2026-11-11T09:00:00Z","requestId":"req_1","message":{"id":"msg_1","usage":{"input_tokens":100,"output_tokens":50}}}"#,
            "\n",
            r#"{"timestamp":"2026-11-11T09:00:01Z","requestId":"req_1","message":{"id":"msg_1","usage":{"input_tokens":100,"output_tokens":50}}}"#,
            "\n",
            r#"{"timestamp":"2026-11-11T09:00:02Z","requestId":"req_1","message":{"id":"msg_1","usage":{"input_tokens":100,"output_tokens":50}}}"#,
            "\n",
            r#"{"timestamp":"2026-11-11T09:05:00Z","message":{"usage":{"input_tokens":999"#,
            "\n",
            r#"{"timestamp":"2026-11-11T09:10:00Z","requestId":"req_2","message":{"id":"msg_2","usage":{"input_tokens":120,"output_tokens":30}}}"#,
            "\n",
        );
        fs::write(tmp_dir.join("conv.jsonl"), transcript).unwrap();

        let cfg = QuotaFileConfig {
            claude_5h_tokens: Some(1_000),
            claude_5h_messages: Some(10),
            claude_7d_tokens: Some(10_000),
            claude_7d_messages: Some(100),
            ..Default::default()
        };
        let metrics = collect_claude_metrics_from_dir(&tmp_dir, now_secs, &cfg);
        let _ = fs::remove_dir_all(&tmp_dir);

        assert_eq!(metrics.len(), 2);
        // 2 unique responses (300 tokens total, 2 messages):
        // 5h used = max(300/1000, 2/10) = 30% -> 70% remaining
        assert!((metrics[0].remaining_percent - 70.0).abs() < 1e-4);
        assert!(metrics[0].detail.as_deref().unwrap().starts_with("300 · "));
        // 7d used = max(300/10000, 2/100) = 3% -> 97% remaining
        assert!((metrics[1].remaining_percent - 97.0).abs() < 1e-4);
        assert_eq!(metrics[1].detail.as_deref(), Some("300"));
    }

    #[test]
    fn parses_freebuff_session_quota_and_rejects_expired_or_missing() {
        let sample = r#"{"window_label":"会话","used":12,"limit":60,"expires_at":2000}"#;
        let metrics = parse_freebuff_session_quota_json(sample, 1000).unwrap();
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].window_label, "会话");
        assert!((metrics[0].remaining_percent - 80.0).abs() < 1e-4);
        assert_eq!(metrics[0].detail.as_deref(), Some("12/60"));

        assert!(parse_freebuff_session_quota_json(sample, 2500).is_none());
        assert!(parse_freebuff_session_quota_json("{}", 1000).is_none());
    }

    #[test]
    fn claude_file_cache_reuses_unchanged_files_and_invalidates_on_append() {
        let tmp_dir =
            std::env::temp_dir().join(format!("hct_test_claude_cache_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let now_secs = parse_utc_iso8601_secs("2026-11-11T10:00:00Z").unwrap();
        let conv_path = tmp_dir.join("conv.jsonl");
        fs::write(
            &conv_path,
            "{\"timestamp\":\"2026-11-11T09:00:00Z\",\"requestId\":\"r1\",\"message\":{\"id\":\"m1\",\"usage\":{\"input_tokens\":100,\"output_tokens\":100}}}\n",
        )
        .unwrap();

        let cfg = QuotaFileConfig {
            claude_5h_tokens: Some(1_000),
            claude_5h_messages: Some(100),
            claude_7d_tokens: Some(10_000),
            claude_7d_messages: Some(1000),
            ..Default::default()
        };
        let mut cache = ClaudeFileCache::default();
        let m1 = collect_claude_metrics_from_dir_cached(&tmp_dir, now_secs, &cfg, &mut cache);
        assert!((m1[0].remaining_percent - 80.0).abs() < 1e-4);
        assert_eq!(cache.entries.len(), 1);

        // Appending a second turn changes file length and invalidates the cached entry immediately
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(&conv_path)
            .unwrap();
        use std::io::Write;
        writeln!(
            f,
            "{{\"timestamp\":\"2026-11-11T09:10:00Z\",\"requestId\":\"r2\",\"message\":{{\"id\":\"m2\",\"usage\":{{\"input_tokens\":200,\"output_tokens\":100}}}}}}"
        )
        .unwrap();
        drop(f);

        let m2 = collect_claude_metrics_from_dir_cached(&tmp_dir, now_secs, &cfg, &mut cache);
        let _ = fs::remove_dir_all(&tmp_dir);
        assert!((m2[0].remaining_percent - 50.0).abs() < 1e-4);
    }

    #[test]
    fn run_command_stdout_with_timeout_captures_output_and_kills_hung_process_group() {
        let out = run_command_stdout_with_timeout(
            "sh",
            ["-c", "printf 'quota-ok'"],
            Duration::from_secs(2),
        );
        assert_eq!(out.as_deref(), Some("quota-ok"));

        let failed =
            run_command_stdout_with_timeout("sh", ["-c", "exit 3"], Duration::from_secs(2));
        assert!(failed.is_none());

        let pid_file =
            std::env::temp_dir().join(format!("hct_test_pgkill_{}.pid", std::process::id()));
        let _ = fs::remove_file(&pid_file);

        let t0 = Instant::now();
        let hung = run_command_stdout_with_timeout(
            "sh",
            [
                OsStr::new("-c"),
                OsStr::new("sleep 30 & echo $! > \"$1\"; wait"),
                OsStr::new("_"),
                pid_file.as_os_str(),
            ],
            Duration::from_millis(150),
        );
        assert!(hung.is_none());
        assert!(t0.elapsed() < Duration::from_secs(3));

        #[cfg(unix)]
        if let Ok(raw_pid) = fs::read_to_string(&pid_file) {
            let _ = fs::remove_file(&pid_file);
            if let Ok(desc_pid) = raw_pid.trim().parse::<i32>() {
                extern "C" {
                    fn kill(pid: i32, sig: i32) -> i32;
                }
                let is_terminated = |pid: i32| -> bool {
                    if unsafe { kill(pid, 0) } != 0 {
                        return true;
                    }
                    // In containers where PID 1 does not reap orphaned grandchildren, a killed
                    // descendant remains in zombie (`Z`) / dead (`X`) state even though `kill(pid, 0)`
                    // still returns 0.
                    if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
                        if let Some((_, after_comm)) = stat.rfind(')').map(|i| stat.split_at(i + 1))
                        {
                            if let Some(state_ch) = after_comm.trim_start().chars().next() {
                                return matches!(state_ch, 'Z' | 'X' | 'x');
                            }
                        }
                    }
                    false
                };
                let wait_deadline = Instant::now() + Duration::from_millis(500);
                let mut alive = true;
                while Instant::now() < wait_deadline {
                    if is_terminated(desc_pid) {
                        alive = false;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(
                    !alive,
                    "descendant pid {desc_pid} survived process-group timeout kill"
                );
            }
        }
        let _ = fs::remove_file(&pid_file);
    }

    #[test]
    fn usage_tracker_deduplicates_inflight_retains_transient_errors_and_clears_expired() {
        use crate::model::{SharedSpace, SharedTab};
        use std::sync::atomic::AtomicUsize;

        fn world_for_agent_with_argv(addr: &str, name: &str, fg_argv: Vec<String>) -> World {
            let mut world = World::default();
            world.terminals.insert(
                addr.to_string(),
                TerminalInfo {
                    address: addr.to_string(),
                    title: name.to_string(),
                    fg_name: Some(name.to_string()),
                    fg_argv,
                    ..Default::default()
                },
            );
            world.doc.spaces.push(SharedSpace {
                id: "s1".to_string(),
                name: "Main".to_string(),
                folder: String::new(),
                tabs: vec![SharedTab {
                    id: "tab1".to_string(),
                    name: name.to_string(),
                    root: serde_json::json!({
                        "type": "block",
                        "content": { "terminal": addr }
                    }),
                    rest: Default::default(),
                }],
                rest: Default::default(),
            });
            world.active_space_idx = 0;
            world
                .active_tab_by_space
                .insert("s1".to_string(), "tab1".to_string());
            world
                .active_term_by_tab
                .insert("tab1".to_string(), addr.to_string());
            world
        }

        let world_agy = world_for_agent_with_argv(
            "t_agy",
            "antigravity",
            vec!["agy".into(), "--conversation=conv-a".into()],
        );
        let world_agy_b = world_for_agent_with_argv(
            "t_agy_2",
            "antigravity",
            vec!["agy".into(), "--conversation=conv-b".into()],
        );
        let world_codex = world_for_agent_with_argv("t_codex", "codex", Vec::new());
        let world_freebuff = world_for_agent_with_argv("t_fb", "freebuff", Vec::new());

        let (agy_started_tx, agy_started_rx) = mpsc::channel();
        let (unblock_agy_tx, unblock_agy_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let codex_calls = Arc::new(AtomicUsize::new(0));
        let codex_calls_bg = Arc::clone(&codex_calls);
        let fb_calls = Arc::new(AtomicUsize::new(0));
        let fb_calls_bg = Arc::clone(&fb_calls);

        let tracker = UsageTracker::new_with_collector(
            move |kind, hint, _, _| match kind {
                AgentKind::Antigravity => {
                    let conv = hint
                        .and_then(|h| h.conversation_id.as_deref())
                        .unwrap_or("none");
                    if conv == "conv-a" {
                        let _ = agy_started_tx.send(());
                        let _ = unblock_agy_rx.recv_timeout(Duration::from_secs(3));
                        QuotaFetchOutcome::Authoritative {
                            metrics: vec![QuotaMetric::usage("会话", "10M", None)],
                            context: Some(ContextUsage {
                                tokens: 120_000,
                                window: None,
                            }),
                            resolved_session_id: None,
                        }
                    } else {
                        QuotaFetchOutcome::Authoritative {
                            metrics: vec![QuotaMetric::usage("会话", "25M", None)],
                            context: None,
                            resolved_session_id: None,
                        }
                    }
                }
                AgentKind::Codex => {
                    let n = codex_calls_bg.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        QuotaFetchOutcome::Authoritative {
                            metrics: vec![QuotaMetric {
                                window_label: "5h".to_string(),
                                remaining_percent: 83.0,
                                value_text: None,
                                detail: None,
                            }],
                            context: Some(ContextUsage {
                                tokens: 22_000,
                                window: Some(475_000),
                            }),
                            resolved_session_id: None,
                        }
                    } else {
                        QuotaFetchOutcome::TransientError
                    }
                }
                AgentKind::Freebuff => {
                    let n = fb_calls_bg.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        QuotaFetchOutcome::Authoritative {
                            metrics: vec![QuotaMetric {
                                window_label: "会话".to_string(),
                                remaining_percent: 75.0,
                                value_text: None,
                                detail: None,
                            }],
                            context: None,
                            resolved_session_id: None,
                        }
                    } else {
                        // Session expired -> authoritative empty result must clear cached metrics
                        QuotaFetchOutcome::Authoritative {
                            metrics: Vec::new(),
                            context: None,
                            resolved_session_id: None,
                        }
                    }
                }
                _ => QuotaFetchOutcome::Authoritative {
                    metrics: Vec::new(),
                    context: None,
                    resolved_session_id: None,
                },
            },
            move || {
                let _ = done_tx.send(());
            },
        );

        // Simulate 32 rapid render frames while Antigravity is still in flight;
        // in-flight deduplication must keep channel space free for Codex.
        for _ in 0..32 {
            let q = tracker.focused_quota(&world_agy).unwrap();
            assert_eq!(q.agent, AgentKind::Antigravity);
        }
        agy_started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Switch focus to Codex while Antigravity is blocked; Codex must still enqueue cleanly.
        let initial_codex = tracker.focused_quota(&world_codex).unwrap();
        assert!(initial_codex.metrics.is_empty());

        unblock_agy_tx.send(()).unwrap();
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let populated_agy = tracker.focused_quota(&world_agy).unwrap();
        assert_eq!(populated_agy.metrics.len(), 1);
        assert_eq!(populated_agy.metrics[0].value_text.as_deref(), Some("10M"));
        assert_eq!(
            populated_agy.context,
            Some(ContextUsage {
                tokens: 120_000,
                window: None
            })
        );

        // invalidate_terminal clears stale context immediately while retaining metrics and triggering refresh
        tracker.invalidate_terminal("t_codex");
        let invalidated_codex = tracker.focused_quota(&world_codex).unwrap();
        assert_eq!(invalidated_codex.metrics.len(), 1);
        assert_eq!(invalidated_codex.metrics[0].remaining_percent, 83.0);
        assert_eq!(invalidated_codex.context, None);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(codex_calls.load(Ordering::SeqCst), 2);
        let retained_codex = tracker.focused_quota(&world_codex).unwrap();
        assert_eq!(retained_codex.metrics.len(), 1);
        assert_eq!(retained_codex.metrics[0].remaining_percent, 83.0);

        // Second Antigravity pane caches independently by terminal address
        let _ = tracker.focused_quota(&world_agy_b);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            tracker.focused_quota(&world_agy_b).unwrap().metrics[0]
                .value_text
                .as_deref(),
            Some("25M")
        );
        assert_eq!(
            tracker.focused_quota(&world_agy).unwrap().metrics[0]
                .value_text
                .as_deref(),
            Some("10M")
        );

        // Authoritative empty on Freebuff (expired session) clears cached metrics immediately
        let _ = tracker.focused_quota(&world_freebuff);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            tracker.focused_quota(&world_freebuff).unwrap().metrics[0].remaining_percent,
            75.0
        );
        {
            let mut guard = tracker.state.lock().unwrap();
            if let Some(entry) = guard
                .cache
                .get_mut(&(AgentKind::Freebuff, Some("t_fb".to_string())))
            {
                entry.ttl = Duration::ZERO;
            }
        }
        let _ = tracker.focused_quota(&world_freebuff);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(fb_calls.load(Ordering::SeqCst), 2);
        assert!(tracker
            .focused_quota(&world_freebuff)
            .unwrap()
            .metrics
            .is_empty());
    }

    #[test]
    fn eink_progress_bar_avoids_dithered_blocks() {
        assert_eq!(render_eink_progress_bar(83.0, 0), "");
        assert_eq!(render_eink_progress_bar(0.0, 8), "────────");
        assert_eq!(render_eink_progress_bar(50.0, 8), "████────");
        assert_eq!(render_eink_progress_bar(83.0, 8), "███████─");
        assert_eq!(render_eink_progress_bar(100.0, 8), "████████");
        assert_eq!(render_eink_progress_bar(140.0, 4), "████");
        assert_eq!(render_eink_progress_bar(-10.0, 4), "────");
    }

    #[test]
    fn collects_local_context_usage_for_antigravity_codex_and_claude_strictly_by_cwd_and_root() {
        use std::io::Write;

        let now_secs = now_unix_secs().max(40 * 86_400);
        let tmp_dir = std::env::temp_dir().join(format!("hct_test_ctx_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        let proj_a = tmp_dir.join("proj_a");
        let proj_b = tmp_dir.join("proj_b");
        fs::create_dir_all(&proj_a).unwrap();
        fs::create_dir_all(&proj_b).unwrap();

        // 1. Antigravity: root context = input + cache_read, ignoring subagent & using status_secs tie-break
        let agy_root = tmp_dir.join("agy_root");
        let agy_brain = agy_root.join("brain");
        fs::create_dir_all(agy_brain.join("conv_near/.system_generated/logs")).unwrap();
        fs::create_dir_all(agy_brain.join("conv_far/.system_generated/logs")).unwrap();
        fs::create_dir_all(agy_brain.join("conv_sub/.system_generated/logs")).unwrap();
        fs::write(
            agy_brain.join("conv_near/.system_generated/logs/transcript.jsonl"),
            format!(
                "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":{},\"input_tokens\":2800,\"output_tokens\":500,\"cache_read_tokens\":145200}}\n",
                now_secs - 30
            ),
        )
        .unwrap();
        fs::write(
            agy_brain.join("conv_sub/.system_generated/logs/transcript.jsonl"),
            format!(
                "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":{},\"input_tokens\":1000,\"output_tokens\":100,\"cache_read_tokens\":999999}}\n",
                now_secs - 20
            ),
        )
        .unwrap();
        fs::write(
            agy_brain.join("conv_far/.system_generated/logs/transcript.jsonl"),
            format!(
                "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":{},\"input_tokens\":500,\"output_tokens\":50,\"cache_read_tokens\":500}}\n",
                now_secs - 7200
            ),
        )
        .unwrap();
        let agy_db = agy_root.join("conversation_summaries.db");
        let py_agy = r#"
import datetime, json, sqlite3, sys
db_path, proj_a, near_ts, far_ts = sys.argv[1:5]
conn = sqlite3.connect(db_path)
conn.execute(
    "CREATE TABLE conversation_summaries ("
    "conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT, "
    "parent_conversation_id TEXT, not_fully_idle INTEGER, last_modified_time TEXT)"
)
uri_a = json.dumps(["file://" + proj_a])
fmt = lambda sec: datetime.datetime.fromtimestamp(int(sec), datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
rows = [
    ("conv_far", "Old Tab", uri_a, "", 1, fmt(far_ts)),
    ("conv_near", "Current Tab", uri_a, "", 0, fmt(near_ts)),
    ("conv_sub", "", uri_a, "conv_near", 0, fmt(near_ts)),
]
conn.executemany("INSERT INTO conversation_summaries VALUES (?,?,?,?,?,?)", rows)
conn.commit()
"#;
        let near_s = (now_secs - 30).to_string();
        let far_s = (now_secs - 7200).to_string();
        assert!(run_command_stdout_with_timeout(
            "python3",
            [
                OsStr::new("-c"),
                OsStr::new(py_agy),
                agy_db.as_os_str(),
                proj_a.as_os_str(),
                OsStr::new(&near_s),
                OsStr::new(&far_s),
            ],
            Duration::from_secs(3),
        )
        .is_some());

        let resolved = resolve_antigravity_session_with_root(
            &agy_root,
            &AgySessionHint {
                conversation_id: None,
                cwd: Some(proj_a.to_string_lossy().into_owned()),
                title: None,
                status_secs: Some(now_secs - 25),
                is_working: false,
                ..Default::default()
            },
        );
        assert_eq!(resolved.root_id.as_deref(), Some("conv_near"));
        let mut agy_cache = AgyFileCache::default();
        let (_metrics, agy_ctx) = collect_antigravity_metrics_and_context_from_brain_dir_cached(
            &agy_brain,
            now_secs,
            0,
            resolved.root_id.as_deref(),
            &resolved.all_ids,
            &mut agy_cache,
        );
        assert_eq!(
            agy_ctx,
            Some(ContextUsage {
                tokens: 148_000,
                window: None
            })
        );

        // 2. Codex: matches cwd strictly & uses last_token_usage.input_tokens (without adding cached_input_tokens)
        let codex_dir = tmp_dir.join("codex_sessions");
        fs::create_dir_all(&codex_dir).unwrap();
        let mut cf_a = File::create(codex_dir.join("sess_a.jsonl")).unwrap();
        writeln!(
            cf_a,
            "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":{:?},\"context_window\":400000}}}}",
            proj_a.to_string_lossy()
        )
        .unwrap();
        writeln!(
            cf_a,
            "{{\"timestamp\":{},\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"model_context_window\":475000,\"last_token_usage\":{{\"input_tokens\":22431,\"cached_input_tokens\":13696,\"output_tokens\":13}}}}}}}}",
            now_secs - 20
        )
        .unwrap();
        let mut cf_b = File::create(codex_dir.join("sess_b.jsonl")).unwrap();
        writeln!(
            cf_b,
            "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":{:?}}}}}",
            proj_b.to_string_lossy()
        )
        .unwrap();
        writeln!(
            cf_b,
            "{{\"timestamp\":{},\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"model_context_window\":200000,\"last_token_usage\":{{\"input_tokens\":99000}}}}}}}}",
            now_secs - 5
        )
        .unwrap();
        assert_eq!(
            collect_codex_context_from_sessions_dir(
                &codex_dir,
                &proj_a.to_string_lossy(),
                Some(now_secs - 20),
                now_secs,
            ),
            Some(ContextUsage {
                tokens: 22_431,
                window: Some(475_000),
            })
        );
        assert_eq!(
            collect_codex_context_from_sessions_dir(
                &codex_dir,
                tmp_dir.join("unmatched").to_string_lossy().as_ref(),
                None,
                now_secs,
            ),
            None
        );

        // 3. Claude Code: matches cwd strictly & sums input + cache_creation + cache_read tokens
        let claude_dir = tmp_dir.join("claude_projects");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("claude_a.jsonl"),
            format!(
                "{{\"cwd\":{:?},\"timestamp\":{},\"message\":{{\"usage\":{{\"input_tokens\":1200,\"cache_creation_input_tokens\":800,\"cache_read_input_tokens\":152000,\"output_tokens\":400}}}}}}\n",
                proj_a.to_string_lossy(),
                now_secs - 10
            ),
        )
        .unwrap();
        fs::write(
            claude_dir.join("claude_b.jsonl"),
            format!(
                "{{\"cwd\":{:?},\"timestamp\":{},\"message\":{{\"usage\":{{\"input_tokens\":500000,\"output_tokens\":50}}}}}}\n",
                proj_b.to_string_lossy(),
                now_secs - 2
            ),
        )
        .unwrap();
        assert_eq!(
            collect_claude_context_from_dir(
                &claude_dir,
                &proj_a.to_string_lossy(),
                Some(now_secs - 10),
                now_secs,
            ),
            Some(ContextUsage {
                tokens: 154_000,
                window: None,
            })
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn working_terminal_omits_status_secs_and_keeps_active_antigravity_conversation() {
        let now_secs = now_unix_secs().max(40 * 86_400);
        let working_started_secs = now_secs - 7_200;
        let idle_ended_secs = working_started_secs - 10;

        let tmp_dir = std::env::temp_dir().join(format!(
            "hct_test_working_status_secs_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        let proj = tmp_dir.join("proj");
        fs::create_dir_all(&proj).unwrap();

        let mk_info = |status: &str, turn: u64, status_ms: u64| TerminalInfo {
            address: "t_agy".to_string(),
            cwd: proj.to_string_lossy().into_owned(),
            status_app: Some("antigravity".to_string()),
            status_word: Some(status.to_string()),
            status_ms: Some(status_ms),
            turn,
            ..Default::default()
        };

        // 1. status_secs is omitted while working, blocked, or turn == 0; populated when settled with turn > 0.
        assert_eq!(
            extract_agy_session_hint(&mk_info("working", 5, working_started_secs * 1000))
                .status_secs,
            None
        );
        assert_eq!(
            extract_agy_session_hint(&mk_info("blocked", 5, working_started_secs * 1000))
                .status_secs,
            None
        );
        assert_eq!(
            extract_agy_session_hint(&mk_info("done", 0, idle_ended_secs * 1000)).status_secs,
            None
        );
        assert_eq!(
            extract_agy_session_hint(&mk_info("done", 3, idle_ended_secs * 1000)).status_secs,
            Some(idle_ended_secs)
        );

        // 2. Database scenario from Codex finding: working conv has active=1 and latest event 2h after
        //    working_started_secs, while older idle conv ended 10s before working_started_secs.
        let agy_root = tmp_dir.join("agy_root");
        let agy_brain = agy_root.join("brain");
        fs::create_dir_all(agy_brain.join("conv_working/.system_generated/logs")).unwrap();
        fs::create_dir_all(agy_brain.join("conv_idle/.system_generated/logs")).unwrap();
        fs::write(
            agy_brain.join("conv_working/.system_generated/logs/transcript.jsonl"),
            format!(
                "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":{},\"input_tokens\":5000,\"output_tokens\":200,\"cache_read_tokens\":100000}}\n",
                now_secs
            ),
        )
        .unwrap();
        fs::write(
            agy_brain.join("conv_idle/.system_generated/logs/transcript.jsonl"),
            format!(
                "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":{},\"input_tokens\":1000,\"output_tokens\":100,\"cache_read_tokens\":20000}}\n",
                idle_ended_secs
            ),
        )
        .unwrap();

        let agy_db = agy_root.join("conversation_summaries.db");
        let py_agy = r#"
import datetime, json, sqlite3, sys
db_path, proj, work_ts, idle_ts = sys.argv[1:5]
conn = sqlite3.connect(db_path)
conn.execute(
    "CREATE TABLE conversation_summaries ("
    "conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT, "
    "parent_conversation_id TEXT, not_fully_idle INTEGER, last_modified_time TEXT)"
)
uri = json.dumps(["file://" + proj])
fmt = lambda sec: datetime.datetime.fromtimestamp(int(sec), datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
rows = [
    ("conv_idle", "Old Session", uri, "", 0, fmt(idle_ts)),
    ("conv_working", "Active Session", uri, "", 1, fmt(work_ts)),
]
conn.executemany("INSERT INTO conversation_summaries VALUES (?,?,?,?,?,?)", rows)
conn.commit()
"#;
        let work_s = now_secs.to_string();
        let idle_s = idle_ended_secs.to_string();
        assert!(run_command_stdout_with_timeout(
            "python3",
            [
                OsStr::new("-c"),
                OsStr::new(py_agy),
                agy_db.as_os_str(),
                proj.as_os_str(),
                OsStr::new(&work_s),
                OsStr::new(&idle_s),
            ],
            Duration::from_secs(3),
        )
        .is_some());

        // While working, resolver preserves the active conversation rather than matching idle_ended_secs.
        let working_hint =
            extract_agy_session_hint(&mk_info("working", 5, working_started_secs * 1000));
        let resolved_working = resolve_antigravity_session_with_root(&agy_root, &working_hint);
        assert_eq!(resolved_working.root_id.as_deref(), Some("conv_working"));

        // Once settled at `idle_ended_secs`, completion-time tiebreaker picks `conv_idle`.
        let settled_hint = extract_agy_session_hint(&mk_info("done", 3, idle_ended_secs * 1000));
        let resolved_settled = resolve_antigravity_session_with_root(&agy_root, &settled_hint);
        assert_eq!(resolved_settled.root_id.as_deref(), Some("conv_idle"));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn excludes_subagent_and_sidechain_transcripts_from_claude_and_codex_context() {
        use std::io::Write;

        let now_secs = now_unix_secs().max(40 * 86_400);
        let tmp_dir =
            std::env::temp_dir().join(format!("hct_test_subagent_filter_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        let proj = tmp_dir.join("proj");
        fs::create_dir_all(&proj).unwrap();

        // 1. Claude: parent transcript vs 3 newer subagent/sidechain transcripts in the same cwd
        let claude_dir = tmp_dir.join("claude_projects/proj_slug");
        fs::create_dir_all(claude_dir.join("parent-uuid/subagents")).unwrap();
        fs::write(
            claude_dir.join("parent-uuid.jsonl"),
            format!(
                "{{\"cwd\":{:?},\"timestamp\":{},\"isSidechain\":false,\"message\":{{\"usage\":{{\"input_tokens\":4000,\"cache_read_input_tokens\":150000}}}}}}\n",
                proj.to_string_lossy(),
                now_secs - 20
            ),
        )
        .unwrap();
        // Flat agent-*.jsonl subagent
        fs::write(
            claude_dir.join("agent-sub1.jsonl"),
            format!(
                "{{\"cwd\":{:?},\"timestamp\":{},\"isSidechain\":true,\"agentId\":\"sub1\",\"message\":{{\"usage\":{{\"input_tokens\":2000,\"cache_read_input_tokens\":10000}}}}}}\n",
                proj.to_string_lossy(),
                now_secs - 2
            ),
        )
        .unwrap();
        // Nested subagents/ directory file (even if isSidechain flag is omitted)
        fs::write(
            claude_dir.join("parent-uuid/subagents/agent-sub2.jsonl"),
            format!(
                "{{\"cwd\":{:?},\"timestamp\":{},\"message\":{{\"usage\":{{\"input_tokens\":8000}}}}}}\n",
                proj.to_string_lossy(),
                now_secs - 1
            ),
        )
        .unwrap();
        // Non-`agent-` filename marked with `isSidechain: true`
        fs::write(
            claude_dir.join("sidechain.jsonl"),
            format!(
                "{{\"cwd\":{:?},\"timestamp\":{},\"isSidechain\":true,\"message\":{{\"usage\":{{\"input_tokens\":9000}}}}}}\n",
                proj.to_string_lossy(),
                now_secs
            ),
        )
        .unwrap();

        assert_eq!(
            collect_claude_context_from_dir(
                tmp_dir.join("claude_projects").as_path(),
                &proj.to_string_lossy(),
                None,
                now_secs,
            ),
            None
        );
        assert_eq!(
            collect_claude_context_from_dir(
                tmp_dir.join("claude_projects").as_path(),
                &proj.to_string_lossy(),
                Some(now_secs - 20),
                now_secs,
            ),
            Some(ContextUsage {
                tokens: 154_000,
                window: None,
            })
        );

        // 2. Codex: parent session vs newer subagent thread_spawn session in same cwd
        let codex_dir = tmp_dir.join("codex_sessions");
        fs::create_dir_all(&codex_dir).unwrap();
        let mut f_main = File::create(codex_dir.join("main.jsonl")).unwrap();
        writeln!(
            f_main,
            "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":{:?},\"source\":\"cli\"}}}}",
            proj.to_string_lossy()
        )
        .unwrap();
        writeln!(
            f_main,
            "{{\"timestamp\":{},\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"model_context_window\":475000,\"last_token_usage\":{{\"input_tokens\":22431}}}}}}}}",
            now_secs - 20
        )
        .unwrap();

        let mut f_sub = File::create(codex_dir.join("sub.jsonl")).unwrap();
        writeln!(
            f_sub,
            "{{\"type\":\"session_meta\",\"payload\":{{\"cwd\":{:?},\"source\":{{\"subagent\":{{\"thread_spawn\":{{\"depth\":1,\"parent_thread_id\":\"p1\"}}}}}}}}}}",
            proj.to_string_lossy()
        )
        .unwrap();
        writeln!(
            f_sub,
            "{{\"timestamp\":{},\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"model_context_window\":475000,\"last_token_usage\":{{\"input_tokens\":9000}}}}}}}}",
            now_secs - 1
        )
        .unwrap();

        assert_eq!(
            collect_codex_context_from_sessions_dir(
                &codex_dir,
                &proj.to_string_lossy(),
                None,
                now_secs,
            ),
            None
        );
        assert_eq!(
            collect_codex_context_from_sessions_dir(
                &codex_dir,
                &proj.to_string_lossy(),
                Some(now_secs - 20),
                now_secs,
            ),
            Some(ContextUsage {
                tokens: 22_431,
                window: Some(475_000),
            })
        );

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn disambiguates_same_cwd_sessions_via_explicit_id_pinning_and_fails_closed_when_ambiguous() {
        use crate::model::{SharedSpace, SharedTab};
        use std::io::Write;
        use std::sync::{mpsc, Arc, Mutex};

        let now_secs = now_unix_secs().max(40 * 86_400);
        let tmp_dir =
            std::env::temp_dir().join(format!("hct_test_session_disambig_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        let proj = tmp_dir.join("proj");
        let proj_other = tmp_dir.join("proj_other");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&proj_other).unwrap();

        // 1. Argv session-ID extraction across Antigravity, Claude, Codex, and OpenCode
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Antigravity,
                &["agy".into(), "--conversation=agy-1".into()],
            )
            .as_deref(),
            Some("agy-1")
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Claude,
                &["claude".into(), "--resume".into(), "claude-u1".into()],
            )
            .as_deref(),
            Some("claude-u1")
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Claude,
                &["claude".into(), "-r=claude-u2".into()],
            )
            .as_deref(),
            Some("claude-u2")
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Claude,
                &["claude".into(), "--session-id".into(), "claude-u3".into()],
            )
            .as_deref(),
            Some("claude-u3")
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Claude,
                &[
                    "claude".into(),
                    "--resume".into(),
                    "--model".into(),
                    "sonnet".into()
                ],
            ),
            None
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Codex,
                &["codex".into(), "resume".into(), "codex-u1".into()],
            )
            .as_deref(),
            Some("codex-u1")
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Codex,
                &[
                    "node".into(),
                    "/usr/local/bin/codex".into(),
                    "resume".into(),
                    "codex-u2".into(),
                ],
            )
            .as_deref(),
            Some("codex-u2")
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Codex,
                &["codex".into(), "--session=codex-u3".into()],
            )
            .as_deref(),
            Some("codex-u3")
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::Codex,
                &["codex".into(), "resume".into(), "--last".into()],
            ),
            None
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::OpenCode,
                &["opencode".into(), "--session".into(), "ses_oc1".into()],
            )
            .as_deref(),
            Some("ses_oc1")
        );
        assert_eq!(
            extract_session_id_from_argv(
                AgentKind::OpenCode,
                &["opencode".into(), "-s=ses_oc2".into()],
            )
            .as_deref(),
            Some("ses_oc2")
        );

        // 2. Codex: 2 parent sessions in same cwd within 30s -> ambiguous fail-closed; explicit ID wins
        let codex_dir = tmp_dir.join("codex_sessions");
        fs::create_dir_all(&codex_dir).unwrap();
        let mut cf1 = File::create(codex_dir.join("c1.jsonl")).unwrap();
        writeln!(
            cf1,
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"codex-s1\",\"cwd\":{:?},\"source\":\"cli\"}}}}",
            proj.to_string_lossy()
        )
        .unwrap();
        writeln!(
            cf1,
            "{{\"timestamp\":{},\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"model_context_window\":400000,\"last_token_usage\":{{\"input_tokens\":18000}}}}}}}}",
            now_secs - 50
        )
        .unwrap();
        let mut cf2 = File::create(codex_dir.join("c2.jsonl")).unwrap();
        writeln!(
            cf2,
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"codex-s2\",\"cwd\":{:?},\"source\":\"cli\"}}}}",
            proj.to_string_lossy()
        )
        .unwrap();
        writeln!(
            cf2,
            "{{\"timestamp\":{},\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"model_context_window\":400000,\"last_token_usage\":{{\"input_tokens\":95000}}}}}}}}",
            now_secs - 35
        )
        .unwrap();
        let mut cf3 = File::create(codex_dir.join("c3.jsonl")).unwrap();
        writeln!(
            cf3,
            "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"codex-s3\",\"cwd\":{:?},\"source\":\"cli\"}}}}",
            proj.to_string_lossy()
        )
        .unwrap();
        writeln!(
            cf3,
            "{{\"timestamp\":{},\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"model_context_window\":400000,\"last_token_usage\":{{\"input_tokens\":44000}}}}}}}}",
            now_secs - 200
        )
        .unwrap();

        assert_eq!(
            collect_codex_context_and_session_from_sessions_dir(
                &codex_dir,
                &proj.to_string_lossy(),
                None,
                None,
                None,
                None,
                now_secs,
            ),
            (None, None)
        );
        assert_eq!(
            collect_codex_context_and_session_from_sessions_dir(
                &codex_dir,
                &proj.to_string_lossy(),
                None,
                None,
                Some(now_secs - 42),
                None,
                now_secs,
            ),
            (None, None)
        );
        assert_eq!(
            collect_codex_context_and_session_from_sessions_dir(
                &codex_dir,
                &proj.to_string_lossy(),
                Some("codex-s1"),
                None,
                None,
                None,
                now_secs,
            ),
            (
                Some(ContextUsage {
                    tokens: 18_000,
                    window: Some(400_000),
                }),
                Some("codex-s1".to_string()),
            )
        );
        assert_eq!(
            collect_codex_context_and_session_from_sessions_dir(
                &codex_dir,
                &proj.to_string_lossy(),
                None,
                None,
                Some(now_secs - 200),
                None,
                now_secs,
            ),
            (
                Some(ContextUsage {
                    tokens: 44_000,
                    window: Some(400_000),
                }),
                Some("codex-s3".to_string()),
            )
        );

        // 3. Claude: 2 parent sessions in same cwd within 30s -> fail closed; explicit ID wins
        let claude_dir = tmp_dir.join("claude_projects/proj");
        fs::create_dir_all(&claude_dir).unwrap();
        fs::write(
            claude_dir.join("claude-s1.jsonl"),
            format!(
                "{{\"sessionId\":\"claude-s1\",\"cwd\":{:?},\"timestamp\":{},\"isSidechain\":false,\"message\":{{\"usage\":{{\"input_tokens\":40000}}}}}}\n",
                proj.to_string_lossy(),
                now_secs - 60
            ),
        )
        .unwrap();
        fs::write(
            claude_dir.join("claude-s2.jsonl"),
            format!(
                "{{\"sessionId\":\"claude-s2\",\"cwd\":{:?},\"timestamp\":{},\"isSidechain\":false,\"message\":{{\"usage\":{{\"input_tokens\":120000}}}}}}\n",
                proj.to_string_lossy(),
                now_secs - 45
            ),
        )
        .unwrap();
        assert_eq!(
            collect_claude_context_and_session_from_dir(
                tmp_dir.join("claude_projects").as_path(),
                &proj.to_string_lossy(),
                None,
                None,
                Some(now_secs - 52),
                None,
                now_secs,
            ),
            (None, None)
        );
        assert_eq!(
            collect_claude_context_and_session_from_dir(
                tmp_dir.join("claude_projects").as_path(),
                &proj.to_string_lossy(),
                Some("claude-s1"),
                None,
                None,
                None,
                now_secs,
            ),
            (
                Some(ContextUsage {
                    tokens: 40_000,
                    window: None,
                }),
                Some("claude-s1".to_string()),
            )
        );

        // 4. OpenCode: SQLite disambiguation + subagent exclusion + fail-closed working/ambiguous
        let oc_db = tmp_dir.join("opencode.db");
        let py_oc = r#"
import json, sqlite3, sys
db_path, proj, now_s = sys.argv[1:4]
now_s = int(now_s)
conn = sqlite3.connect(db_path)
conn.execute(
    "CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, parent_id TEXT, time_updated INTEGER, time_created INTEGER)"
)
conn.execute(
    "CREATE TABLE session_message (session_id TEXT, type TEXT, time_created INTEGER, data TEXT)"
)
conn.executemany(
    "INSERT INTO session VALUES (?,?,?,?,?)",
    [
        ("oc_1", proj, None, (now_s - 50) * 1000, (now_s - 500) * 1000),
        ("oc_2", proj, None, (now_s - 35) * 1000, (now_s - 400) * 1000),
        ("oc_3", proj, None, (now_s - 180) * 1000, (now_s - 600) * 1000),
        ("oc_sub", proj, "oc_1", (now_s - 2) * 1000, (now_s - 5) * 1000),
    ],
)
conn.executemany(
    "INSERT INTO session_message VALUES (?,?,?,?)",
    [
        ("oc_1", "assistant", (now_s - 50) * 1000, json.dumps({"tokens": {"input": 11000, "output": 50}})),
        ("oc_2", "assistant", (now_s - 35) * 1000, json.dumps({"tokens": {"input": 77000, "output": 50}})),
        ("oc_3", "assistant", (now_s - 180) * 1000, json.dumps({"tokens": {"input": 33000, "output": 50}})),
        ("oc_sub", "assistant", (now_s - 2) * 1000, json.dumps({"tokens": {"input": 5000, "output": 10}})),
    ],
)
conn.commit()
"#;
        let now_s_str = now_secs.to_string();
        assert!(run_command_stdout_with_timeout(
            "python3",
            [
                OsStr::new("-c"),
                OsStr::new(py_oc),
                oc_db.as_os_str(),
                proj.as_os_str(),
                OsStr::new(&now_s_str),
            ],
            Duration::from_secs(3),
        )
        .is_some());

        let cfg = QuotaFileConfig::default();
        let oc_working = collect_opencode_metrics_from_db(
            &oc_db,
            now_secs,
            &cfg,
            Some(&AgySessionHint {
                conversation_id: None,
                cwd: Some(proj.to_string_lossy().into_owned()),
                title: None,
                status_secs: None,
                is_working: true,
                ..Default::default()
            }),
        );
        assert!(matches!(
            oc_working,
            QuotaFetchOutcome::Authoritative {
                context: None,
                resolved_session_id: None,
                ..
            }
        ));
        let oc_ambiguous = collect_opencode_metrics_from_db(
            &oc_db,
            now_secs,
            &cfg,
            Some(&AgySessionHint {
                conversation_id: None,
                cwd: Some(proj.to_string_lossy().into_owned()),
                title: None,
                status_secs: Some(now_secs - 42),
                is_working: false,
                ..Default::default()
            }),
        );
        assert!(matches!(
            oc_ambiguous,
            QuotaFetchOutcome::Authoritative {
                context: None,
                resolved_session_id: None,
                ..
            }
        ));
        let oc_settled = collect_opencode_metrics_from_db(
            &oc_db,
            now_secs,
            &cfg,
            Some(&AgySessionHint {
                conversation_id: None,
                cwd: Some(proj.to_string_lossy().into_owned()),
                title: None,
                status_secs: Some(now_secs - 180),
                is_working: false,
                ..Default::default()
            }),
        );
        assert!(matches!(
            oc_settled,
            QuotaFetchOutcome::Authoritative {
                context: Some(ContextUsage {
                    tokens: 33_000,
                    window: None
                }),
                resolved_session_id: Some(ref sid),
                ..
            } if sid == "oc_3"
        ));
        let oc_explicit = collect_opencode_metrics_from_db(
            &oc_db,
            now_secs,
            &cfg,
            Some(&AgySessionHint {
                conversation_id: Some("oc_1".to_string()),
                cwd: Some(proj.to_string_lossy().into_owned()),
                title: None,
                status_secs: None,
                is_working: true,
                ..Default::default()
            }),
        );
        assert!(matches!(
            oc_explicit,
            QuotaFetchOutcome::Authoritative {
                context: Some(ContextUsage {
                    tokens: 11_000,
                    window: None
                }),
                resolved_session_id: Some(ref sid),
                ..
            } if sid == "oc_1"
        ));

        // 5. Antigravity: 2 concurrent active parent conversations in same cwd -> context_ambiguous
        let agy_root = tmp_dir.join("agy_root");
        fs::create_dir_all(&agy_root).unwrap();
        let agy_db = agy_root.join("conversation_summaries.db");
        let py_agy = r#"
import json, sqlite3, sys
db_path, proj = sys.argv[1:3]
conn = sqlite3.connect(db_path)
conn.execute(
    "CREATE TABLE conversation_summaries ("
    "conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT, "
    "parent_conversation_id TEXT, not_fully_idle INTEGER, last_modified_time TEXT)"
)
uri = json.dumps(["file://" + proj])
rows = [
    ("conv_a1", "Task One", uri, "", 1, "2026-12-01T10:00:00Z"),
    ("conv_a2", "Task Two", uri, "", 1, "2026-12-01T10:00:05Z"),
]
conn.executemany("INSERT INTO conversation_summaries VALUES (?,?,?,?,?,?)", rows)
conn.commit()
"#;
        assert!(run_command_stdout_with_timeout(
            "python3",
            [
                OsStr::new("-c"),
                OsStr::new(py_agy),
                agy_db.as_os_str(),
                proj.as_os_str(),
            ],
            Duration::from_secs(3),
        )
        .is_some());

        let agy_ambig = resolve_antigravity_session_with_root(
            &agy_root,
            &AgySessionHint {
                conversation_id: None,
                cwd: Some(proj.to_string_lossy().into_owned()),
                title: None,
                status_secs: None,
                is_working: true,
                ..Default::default()
            },
        );
        assert!(agy_ambig.context_ambiguous);

        let agy_explicit = resolve_antigravity_session_with_root(
            &agy_root,
            &AgySessionHint {
                conversation_id: Some("conv_a1".to_string()),
                cwd: Some(proj.to_string_lossy().into_owned()),
                title: None,
                status_secs: None,
                is_working: true,
                ..Default::default()
            },
        );
        assert!(!agy_explicit.context_ambiguous);
        assert_eq!(agy_explicit.root_id.as_deref(), Some("conv_a1"));

        // 6. UsageTracker pinning across turns & reset on cwd/turn decrease
        let observed_hints: Arc<Mutex<Vec<AgySessionHint>>> = Arc::new(Mutex::new(Vec::new()));
        let observed_hints_bg = Arc::clone(&observed_hints);
        let (done_tx, done_rx) = mpsc::channel();
        let tracker = UsageTracker::new_with_collector(
            move |_, hint, _, _| {
                if let Some(h) = hint {
                    observed_hints_bg.lock().unwrap().push(h.clone());
                }
                QuotaFetchOutcome::Authoritative {
                    metrics: vec![QuotaMetric {
                        window_label: "5h".to_string(),
                        remaining_percent: 80.0,
                        value_text: None,
                        detail: None,
                    }],
                    context: Some(ContextUsage {
                        tokens: 50_000,
                        window: Some(400_000),
                    }),
                    resolved_session_id: Some("pinned-s1".to_string()),
                }
            },
            move || {
                let _ = done_tx.send(());
            },
        );

        let mut world = World::default();
        world.terminals.insert(
            "t_pin".to_string(),
            TerminalInfo {
                address: "t_pin".to_string(),
                title: "codex".to_string(),
                cwd: proj.to_string_lossy().into_owned(),
                fg_name: Some("codex".to_string()),
                status_app: Some("codex".to_string()),
                status_word: Some("done".to_string()),
                status_ms: Some((now_secs - 10) * 1000),
                turn: 2,
                ..Default::default()
            },
        );
        world.doc.spaces.push(SharedSpace {
            id: "s1".to_string(),
            name: "Main".to_string(),
            folder: String::new(),
            tabs: vec![SharedTab {
                id: "tab1".to_string(),
                name: "codex".to_string(),
                root: serde_json::json!({
                    "type": "block",
                    "content": { "terminal": "t_pin" }
                }),
                rest: Default::default(),
            }],
            rest: Default::default(),
        });
        world.active_space_idx = 0;
        world
            .active_tab_by_space
            .insert("s1".to_string(), "tab1".to_string());
        world
            .active_term_by_tab
            .insert("tab1".to_string(), "t_pin".to_string());

        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(observed_hints.lock().unwrap()[0].conversation_id, None);
        assert_eq!(observed_hints.lock().unwrap()[0].pinned_session_id, None);

        // Next turn working: inferred pin populates pinned_session_id (leaving explicit conversation_id None)
        tracker.invalidate_terminal("t_pin");
        {
            let term = world.terminals.get_mut("t_pin").unwrap();
            term.status_word = Some("working".to_string());
            term.status_ms = Some((now_secs - 5) * 1000);
        }
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(observed_hints.lock().unwrap()[1].conversation_id, None);
        assert_eq!(
            observed_hints.lock().unwrap()[1]
                .pinned_session_id
                .as_deref(),
            Some("pinned-s1")
        );
        assert!(observed_hints.lock().unwrap()[1].is_working);

        // Turn reset (< last_turn): pin drops & cached context clears
        {
            let term = world.terminals.get_mut("t_pin").unwrap();
            term.turn = 0;
        }
        let after_reset = tracker.focused_quota(&world).unwrap();
        assert_eq!(after_reset.context, None);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(observed_hints.lock().unwrap()[2].conversation_id, None);
        assert_eq!(observed_hints.lock().unwrap()[2].pinned_session_id, None);

        // Settled Turn 1 pins before working Turn 2, then cwd change drops pin synchronously
        {
            let term = world.terminals.get_mut("t_pin").unwrap();
            term.status_word = Some("done".to_string());
            term.turn = 1;
        }
        tracker.invalidate_terminal("t_pin");
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        {
            let term = world.terminals.get_mut("t_pin").unwrap();
            term.status_word = Some("working".to_string());
            term.cwd = proj_other.to_string_lossy().into_owned();
        }
        let after_cwd = tracker.focused_quota(&world).unwrap();
        assert_eq!(after_cwd.context, None);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(observed_hints.lock().unwrap()[4].conversation_id, None);
        assert_eq!(observed_hints.lock().unwrap()[4].pinned_session_id, None);

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn revalidates_inferred_pins_on_settled_turns_and_clears_on_lifecycle_changes() {
        use crate::model::{SharedSpace, SharedTab};
        use std::collections::VecDeque;
        use std::io::Write;
        use std::sync::{mpsc, Arc, Mutex};

        let now_secs = now_unix_secs().max(40 * 86_400);
        let tmp_dir =
            std::env::temp_dir().join(format!("hct_test_pin_revalidation_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        let proj = tmp_dir.join("proj");
        let proj_noise = tmp_dir.join("proj_noise");
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&proj_noise).unwrap();

        // 1. UsageTracker settled revalidation + plain-shell / unfocused lifecycle invalidation
        let observed: Arc<Mutex<Vec<AgySessionHint>>> = Arc::new(Mutex::new(Vec::new()));
        let observed_bg = Arc::clone(&observed);
        let scripted_sids: Arc<Mutex<VecDeque<Option<String>>>> =
            Arc::new(Mutex::new(VecDeque::from([
                Some("sess-1".to_string()), // settled turn 2 -> pin sess-1
                Some("sess-1".to_string()), // working turn 3 -> confirm sess-1
                Some("sess-2".to_string()), // settled turn 3 -> revalidate & switch pin to sess-2
                Some("sess-2".to_string()), // working turn 4 -> confirm sess-2
                None,                       // settled turn 4 (ambiguous) -> clear pin
                None,                       // working turn 5 -> pin remains None
                Some("sess-3".to_string()), // settled turn 5 -> pin sess-3
            ])));
        let scripted_bg = Arc::clone(&scripted_sids);
        let (done_tx, done_rx) = mpsc::channel();

        let tracker = UsageTracker::new_with_collector(
            move |kind, hint, _, _| {
                if let Some(h) = hint {
                    observed_bg.lock().unwrap().push(h.clone());
                }
                let sid = scripted_bg
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(Some("fallback-sid".to_string()));
                let tokens = if sid.is_some() { 50_000 } else { 0 };
                QuotaFetchOutcome::Authoritative {
                    metrics: vec![QuotaMetric {
                        window_label: if kind == AgentKind::Claude {
                            "5h".to_string()
                        } else {
                            "7d".to_string()
                        },
                        remaining_percent: 80.0,
                        value_text: None,
                        detail: None,
                    }],
                    context: (tokens > 0).then_some(ContextUsage {
                        tokens,
                        window: None,
                    }),
                    resolved_session_id: sid,
                }
            },
            move || {
                let _ = done_tx.send(());
            },
        );

        let mut world = World::default();
        world.terminals.insert(
            "t_main".to_string(),
            TerminalInfo {
                address: "t_main".to_string(),
                title: "codex".to_string(),
                cwd: proj.to_string_lossy().into_owned(),
                fg_name: Some("codex".to_string()),
                fg_argv: vec!["codex".into()],
                status_app: Some("codex".to_string()),
                status_word: Some("done".to_string()),
                status_ms: Some((now_secs - 100) * 1000),
                turn: 2,
                ..Default::default()
            },
        );
        world.terminals.insert(
            "t_other".to_string(),
            TerminalInfo {
                address: "t_other".to_string(),
                title: "zsh".to_string(),
                cwd: proj.to_string_lossy().into_owned(),
                fg_name: Some("zsh".to_string()),
                ..Default::default()
            },
        );
        world.doc.spaces.push(SharedSpace {
            id: "s1".to_string(),
            name: "Main".to_string(),
            folder: String::new(),
            tabs: vec![
                SharedTab {
                    id: "tab1".to_string(),
                    name: "main".to_string(),
                    root: serde_json::json!({
                        "type": "block",
                        "content": { "terminal": "t_main" }
                    }),
                    rest: Default::default(),
                },
                SharedTab {
                    id: "tab2".to_string(),
                    name: "other".to_string(),
                    root: serde_json::json!({
                        "type": "block",
                        "content": { "terminal": "t_other" }
                    }),
                    rest: Default::default(),
                },
            ],
            rest: Default::default(),
        });
        world.active_space_idx = 0;
        world
            .active_tab_by_space
            .insert("s1".to_string(), "tab1".to_string());
        world
            .active_term_by_tab
            .insert("tab1".to_string(), "t_main".to_string());
        world
            .active_term_by_tab
            .insert("tab2".to_string(), "t_other".to_string());

        // Settled turn 2 -> pins "sess-1"
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Working turn 3 -> sends pinned_session_id = Some("sess-1"), conversation_id = None
        tracker.invalidate_terminal("t_main");
        {
            let t = world.terminals.get_mut("t_main").unwrap();
            t.status_word = Some("working".to_string());
            t.status_ms = Some((now_secs - 50) * 1000);
        }
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(observed.lock().unwrap()[1].conversation_id, None);
        assert_eq!(
            observed.lock().unwrap()[1].pinned_session_id.as_deref(),
            Some("sess-1")
        );

        // Settled turn 3 -> must NOT send pinned_session_id; collector returns "sess-2" (/new!)
        tracker.invalidate_terminal("t_main");
        {
            let t = world.terminals.get_mut("t_main").unwrap();
            t.status_word = Some("done".to_string());
            t.status_ms = Some((now_secs - 20) * 1000);
            t.turn = 3;
        }
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(observed.lock().unwrap()[2].pinned_session_id, None);
        assert_eq!(observed.lock().unwrap()[2].status_secs, Some(now_secs - 20));

        // Working turn 4 -> sends updated pinned_session_id = Some("sess-2")
        tracker.invalidate_terminal("t_main");
        {
            let t = world.terminals.get_mut("t_main").unwrap();
            t.status_word = Some("working".to_string());
            t.status_ms = Some((now_secs - 10) * 1000);
        }
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            observed.lock().unwrap()[3].pinned_session_id.as_deref(),
            Some("sess-2")
        );

        // Settled turn 4 returning resolved_session_id = None clears prior "sess-2" pin
        tracker.invalidate_terminal("t_main");
        {
            let t = world.terminals.get_mut("t_main").unwrap();
            t.status_word = Some("done".to_string());
            t.turn = 4;
        }
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Next working turn has pinned_session_id == None (cannot resurrect cleared pin!)
        tracker.invalidate_terminal("t_main");
        {
            let t = world.terminals.get_mut("t_main").unwrap();
            t.status_word = Some("working".to_string());
            t.status_ms = Some((now_secs - 8) * 1000);
        }
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            observed.lock().unwrap().last().unwrap().pinned_session_id,
            None
        );

        // Settled turn 5 -> pin "sess-3", then bounce through plain shell synchronously inside focused_quota
        {
            let t = world.terminals.get_mut("t_main").unwrap();
            t.status_word = Some("done".to_string());
            t.turn = 5;
            t.status_ms = Some((now_secs - 5) * 1000);
        }
        tracker.invalidate_terminal("t_main");
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap(); // pops Some("sess-3")

        // Focused terminal exits to plain shell -> focused_quota returns None and clears pin synchronously
        {
            let t = world.terminals.get_mut("t_main").unwrap();
            t.fg_name = Some("zsh".to_string());
            t.fg_argv = vec!["zsh".into()];
            t.status_app = None;
            t.status_word = None;
        }
        assert!(tracker.focused_quota(&world).is_none());

        // Agent restarts in same terminal at SAME turn & SAME cwd -> pin must be None
        {
            let t = world.terminals.get_mut("t_main").unwrap();
            t.fg_name = Some("codex".to_string());
            t.fg_argv = vec!["codex".into()];
            t.status_app = Some("codex".to_string());
            t.status_word = Some("working".to_string());
            t.status_ms = Some((now_secs - 2) * 1000);
        }
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            observed.lock().unwrap().last().unwrap().pinned_session_id,
            None
        );

        // Unfocused terminal lifecycle clearing via observe_world (fg_argv change & exited state)
        {
            let t = world.terminals.get_mut("t_main").unwrap();
            t.status_word = Some("done".to_string());
            t.turn = 6;
        }
        tracker.invalidate_terminal("t_main");
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // Switch focus away to tab2 ("t_other"), mutate t_main.fg_argv while unfocused, call observe_world
        world
            .active_tab_by_space
            .insert("s1".to_string(), "tab2".to_string());
        {
            let t = world.terminals.get_mut("t_main").unwrap();
            t.fg_argv = vec!["codex".into(), "--continue".into()];
        }
        tracker.observe_world(&world);
        // Switch back to tab1 while working -> pin was cleared while unfocused
        world
            .active_tab_by_space
            .insert("s1".to_string(), "tab1".to_string());
        {
            let t = world.terminals.get_mut("t_main").unwrap();
            t.status_word = Some("working".to_string());
        }
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            observed.lock().unwrap().last().unwrap().pinned_session_id,
            None
        );

        // Unfocused terminal transitioning to state = "exited" clears pin via observe_world
        {
            let t = world.terminals.get_mut("t_main").unwrap();
            t.status_word = Some("done".to_string());
            t.turn = 7;
        }
        tracker.invalidate_terminal("t_main");
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        world
            .active_tab_by_space
            .insert("s1".to_string(), "tab2".to_string());
        {
            let t = world.terminals.get_mut("t_main").unwrap();
            t.state = "exited".to_string();
        }
        tracker.observe_world(&world);
        {
            let t = world.terminals.get_mut("t_main").unwrap();
            t.state = "running".to_string();
            t.status_word = Some("working".to_string());
        }
        world
            .active_tab_by_space
            .insert("s1".to_string(), "tab1".to_string());
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            observed.lock().unwrap().last().unwrap().pinned_session_id,
            None
        );

        // 2. Codex / Claude / OpenCode working-pin timestamp gate + cwd-before-cap scan order
        let codex_dir = tmp_dir.join("codex_gate");
        fs::create_dir_all(&codex_dir).unwrap();
        let target_codex = codex_dir.join("target.jsonl");
        {
            let mut f = File::create(&target_codex).unwrap();
            writeln!(
                f,
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"codex-old\",\"cwd\":{:?},\"source\":\"cli\"}}}}",
                proj.to_string_lossy()
            )
            .unwrap();
            writeln!(
                f,
                "{{\"timestamp\":{},\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"info\":{{\"model_context_window\":400000,\"last_token_usage\":{{\"input_tokens\":31000}}}}}}}}",
                now_secs - 200
            )
            .unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(300))
                .unwrap();
        }
        // Stale pin (eff_ts = now - 200 < work_start(now - 50) - 5) fails closed; active & explicit succeed
        assert_eq!(
            collect_codex_context_and_session_from_sessions_dir(
                &codex_dir,
                &proj.to_string_lossy(),
                None,
                Some("codex-old"),
                None,
                Some(now_secs - 50),
                now_secs,
            ),
            (None, None)
        );
        assert_eq!(
            collect_codex_context_and_session_from_sessions_dir(
                &codex_dir,
                &proj.to_string_lossy(),
                None,
                Some("codex-old"),
                None,
                Some(now_secs - 196),
                now_secs,
            ),
            (
                Some(ContextUsage {
                    tokens: 31_000,
                    window: Some(400_000),
                }),
                Some("codex-old".to_string()),
            )
        );
        assert_eq!(
            collect_codex_context_and_session_from_sessions_dir(
                &codex_dir,
                &proj.to_string_lossy(),
                Some("codex-old"),
                None,
                None,
                Some(now_secs - 50),
                now_secs,
            ),
            (
                Some(ContextUsage {
                    tokens: 31_000,
                    window: Some(400_000),
                }),
                Some("codex-old".to_string()),
            )
        );

        // Populate 70 newer Codex noise files in another directory -> target still found past 64 noise files
        for idx in 0..70 {
            let p = codex_dir.join(format!("noise_{idx:03}.jsonl"));
            let mut f = File::create(&p).unwrap();
            writeln!(
                f,
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"noise-{idx}\",\"cwd\":{:?},\"source\":\"cli\"}}}}",
                proj_noise.to_string_lossy()
            )
            .unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(10))
                .unwrap();
        }
        assert_eq!(
            collect_codex_context_and_session_from_sessions_dir(
                &codex_dir,
                &proj.to_string_lossy(),
                None,
                Some("codex-old"),
                None,
                Some(now_secs - 196),
                now_secs,
            ),
            (
                Some(ContextUsage {
                    tokens: 31_000,
                    window: Some(400_000),
                }),
                Some("codex-old".to_string()),
            )
        );

        // Claude working-pin timestamp gate + cwd-before-cap past 36 newer noise files
        let claude_root = tmp_dir.join("claude_gate");
        fs::create_dir_all(claude_root.join("proj")).unwrap();
        fs::create_dir_all(claude_root.join("noise")).unwrap();
        let target_claude = claude_root.join("proj/claude-old.jsonl");
        {
            let mut f = File::create(&target_claude).unwrap();
            writeln!(
                f,
                "{{\"sessionId\":\"claude-old\",\"cwd\":{:?},\"timestamp\":{},\"isSidechain\":false,\"message\":{{\"usage\":{{\"input_tokens\":62000}}}}}}",
                proj.to_string_lossy(),
                now_secs - 200
            )
            .unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(300))
                .unwrap();
        }
        for idx in 0..36 {
            let p = claude_root.join(format!("noise/noise_{idx:02}.jsonl"));
            let mut f = File::create(&p).unwrap();
            writeln!(
                f,
                "{{\"sessionId\":\"cn-{idx}\",\"cwd\":{:?},\"timestamp\":{},\"isSidechain\":false,\"message\":{{\"usage\":{{\"input_tokens\":500}}}}}}",
                proj_noise.to_string_lossy(),
                now_secs - 10
            )
            .unwrap();
            f.set_modified(SystemTime::now() - Duration::from_secs(10))
                .unwrap();
        }
        assert_eq!(
            collect_claude_context_and_session_from_dir(
                &claude_root,
                &proj.to_string_lossy(),
                None,
                Some("claude-old"),
                None,
                Some(now_secs - 50),
                now_secs,
            ),
            (None, None)
        );
        assert_eq!(
            collect_claude_context_and_session_from_dir(
                &claude_root,
                &proj.to_string_lossy(),
                None,
                Some("claude-old"),
                None,
                Some(now_secs - 196),
                now_secs,
            ),
            (
                Some(ContextUsage {
                    tokens: 62_000,
                    window: None,
                }),
                Some("claude-old".to_string()),
            )
        );

        // OpenCode working-pin timestamp gate
        let oc_db = tmp_dir.join("oc_gate.db");
        let py_oc = r#"
import json, sqlite3, sys
db_path, proj, msg_ts = sys.argv[1:4]
msg_ms = int(msg_ts) * 1000
conn = sqlite3.connect(db_path)
conn.execute(
    "CREATE TABLE session (id TEXT PRIMARY KEY, directory TEXT, parent_id TEXT, time_updated INTEGER, time_created INTEGER)"
)
conn.execute(
    "CREATE TABLE session_message (session_id TEXT, type TEXT, time_created INTEGER, data TEXT)"
)
conn.execute("INSERT INTO session VALUES (?,?,?,?,?)", ("oc_pin", proj, None, msg_ms, msg_ms))
conn.execute(
    "INSERT INTO session_message VALUES (?,?,?,?)",
    ("oc_pin", "assistant", msg_ms, json.dumps({"tokens": {"input": 27000, "output": 20}})),
)
conn.commit()
"#;
        let old_ts_s = (now_secs - 200).to_string();
        assert!(run_command_stdout_with_timeout(
            "python3",
            [
                OsStr::new("-c"),
                OsStr::new(py_oc),
                oc_db.as_os_str(),
                proj.as_os_str(),
                OsStr::new(&old_ts_s),
            ],
            Duration::from_secs(3),
        )
        .is_some());
        let cfg = QuotaFileConfig::default();
        assert!(matches!(
            collect_opencode_metrics_from_db(
                &oc_db,
                now_secs,
                &cfg,
                Some(&AgySessionHint {
                    pinned_session_id: Some("oc_pin".to_string()),
                    cwd: Some(proj.to_string_lossy().into_owned()),
                    working_since_secs: Some(now_secs - 50),
                    is_working: true,
                    ..Default::default()
                }),
            ),
            QuotaFetchOutcome::Authoritative {
                context: None,
                resolved_session_id: None,
                ..
            }
        ));
        assert!(matches!(
            collect_opencode_metrics_from_db(
                &oc_db,
                now_secs,
                &cfg,
                Some(&AgySessionHint {
                    pinned_session_id: Some("oc_pin".to_string()),
                    cwd: Some(proj.to_string_lossy().into_owned()),
                    working_since_secs: Some(now_secs - 196),
                    is_working: true,
                    ..Default::default()
                }),
            ),
            QuotaFetchOutcome::Authoritative {
                context: Some(ContextUsage {
                    tokens: 27_000,
                    window: None
                }),
                resolved_session_id: Some(ref sid),
                ..
            } if sid == "oc_pin"
        ));
        assert!(matches!(
            collect_opencode_metrics_from_db(
                &oc_db,
                now_secs,
                &cfg,
                Some(&AgySessionHint {
                    conversation_id: Some("oc_pin".to_string()),
                    cwd: Some(proj.to_string_lossy().into_owned()),
                    working_since_secs: Some(now_secs - 50),
                    is_working: true,
                    ..Default::default()
                }),
            ),
            QuotaFetchOutcome::Authoritative {
                context: Some(ContextUsage {
                    tokens: 27_000,
                    window: None
                }),
                resolved_session_id: Some(ref sid),
                ..
            } if sid == "oc_pin"
        ));

        // 3. Antigravity working-pin DB revalidation
        let agy_root = tmp_dir.join("agy_gate");
        fs::create_dir_all(agy_root.join("brain")).unwrap();
        let agy_db = agy_root.join("conversation_summaries.db");
        let py_agy = r#"
import datetime, json, sqlite3, sys
db_path, proj, idle_s, active_s = sys.argv[1:5]
conn = sqlite3.connect(db_path)
conn.execute(
    "CREATE TABLE conversation_summaries ("
    "conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT, "
    "parent_conversation_id TEXT, not_fully_idle INTEGER, last_modified_time TEXT)"
)
uri = json.dumps(["file://" + proj])
fmt = lambda sec: datetime.datetime.fromtimestamp(int(sec), datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
conn.executemany(
    "INSERT INTO conversation_summaries VALUES (?,?,?,?,?,?)",
    [
        ("conv_old_idle", "Older", uri, "", 0, fmt(idle_s)),
        ("conv_a1", "Active One", uri, "", 1, fmt(active_s)),
        ("conv_a2", "Active Two", uri, "", 1, fmt(active_s)),
    ],
)
conn.commit()
"#;
        let idle_s = (now_secs - 500).to_string();
        let active_s = (now_secs - 10).to_string();
        assert!(run_command_stdout_with_timeout(
            "python3",
            [
                OsStr::new("-c"),
                OsStr::new(py_agy),
                agy_db.as_os_str(),
                proj.as_os_str(),
                OsStr::new(&idle_s),
                OsStr::new(&active_s),
            ],
            Duration::from_secs(3),
        )
        .is_some());

        // Active pin disambiguates 2 concurrent active conversations
        let agy_pinned_active = resolve_antigravity_session_with_root(
            &agy_root,
            &AgySessionHint {
                pinned_session_id: Some("conv_a1".to_string()),
                cwd: Some(proj.to_string_lossy().into_owned()),
                is_working: true,
                ..Default::default()
            },
        );
        assert!(!agy_pinned_active.context_ambiguous);
        assert_eq!(agy_pinned_active.root_id.as_deref(), Some("conv_a1"));

        // Settled turn ignores stale pinned_session_id and picks conv_old_idle by status_secs
        let agy_settled = resolve_antigravity_session_with_root(
            &agy_root,
            &AgySessionHint {
                pinned_session_id: Some("conv_a1".to_string()),
                cwd: Some(proj.to_string_lossy().into_owned()),
                status_secs: Some(now_secs - 500),
                is_working: false,
                ..Default::default()
            },
        );
        assert!(!agy_settled.context_ambiguous);
        assert_eq!(agy_settled.root_id.as_deref(), Some("conv_old_idle"));

        // Idle stale pin is rejected in favor of a single newly active conversation
        let py_agy_single = r#"
import sqlite3, sys
conn = sqlite3.connect(sys.argv[1])
conn.execute("DELETE FROM conversation_summaries WHERE conversation_id = 'conv_a2'")
conn.commit()
"#;
        assert!(run_command_stdout_with_timeout(
            "python3",
            [
                OsStr::new("-c"),
                OsStr::new(py_agy_single),
                agy_db.as_os_str()
            ],
            Duration::from_secs(3),
        )
        .is_some());
        let agy_idle_pin = resolve_antigravity_session_with_root(
            &agy_root,
            &AgySessionHint {
                pinned_session_id: Some("conv_old_idle".to_string()),
                cwd: Some(proj.to_string_lossy().into_owned()),
                is_working: true,
                ..Default::default()
            },
        );
        assert!(!agy_idle_pin.context_ambiguous);
        assert_eq!(agy_idle_pin.root_id.as_deref(), Some("conv_a1"));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn uses_fg_pid_finished_state_and_status_title_disambiguation() {
        use crate::model::{SharedSpace, SharedTab};
        use std::sync::{mpsc, Arc, Mutex};

        let now_secs = now_unix_secs().max(40 * 86_400);
        let tmp_dir =
            std::env::temp_dir().join(format!("hct_test_core_fields_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp_dir);
        let proj = tmp_dir.join("proj");
        fs::create_dir_all(&proj).unwrap();

        // 1. `fg_pid` change clears pin synchronously; `state == "finished"` clears via `observe_world`
        let observed: Arc<Mutex<Vec<AgySessionHint>>> = Arc::new(Mutex::new(Vec::new()));
        let observed_bg = Arc::clone(&observed);
        let (done_tx, done_rx) = mpsc::channel();
        let tracker = UsageTracker::new_with_collector(
            move |_, hint, _, _| {
                if let Some(h) = hint {
                    observed_bg.lock().unwrap().push(h.clone());
                }
                QuotaFetchOutcome::Authoritative {
                    metrics: vec![QuotaMetric {
                        window_label: "5h".to_string(),
                        remaining_percent: 80.0,
                        value_text: None,
                        detail: None,
                    }],
                    context: Some(ContextUsage {
                        tokens: 45_000,
                        window: None,
                    }),
                    resolved_session_id: Some("sess-pid-1".to_string()),
                }
            },
            move || {
                let _ = done_tx.send(());
            },
        );

        let mut world = World::default();
        world.terminals.insert(
            "t_fg".to_string(),
            TerminalInfo {
                address: "t_fg".to_string(),
                state: "live".to_string(),
                title: "agy".to_string(),
                cwd: proj.to_string_lossy().into_owned(),
                fg_name: Some("agy".to_string()),
                fg_argv: vec!["agy".into()],
                fg_pid: Some(1001),
                status_app: Some("antigravity".to_string()),
                status_word: Some("done".to_string()),
                status_ms: Some((now_secs - 10) * 1000),
                turn: 4,
                ..Default::default()
            },
        );
        world.terminals.insert(
            "t_other".to_string(),
            TerminalInfo {
                address: "t_other".to_string(),
                state: "live".to_string(),
                title: "zsh".to_string(),
                cwd: proj.to_string_lossy().into_owned(),
                fg_name: Some("zsh".to_string()),
                ..Default::default()
            },
        );
        world.doc.spaces.push(SharedSpace {
            id: "s1".to_string(),
            name: "Main".to_string(),
            folder: String::new(),
            tabs: vec![
                SharedTab {
                    id: "tab1".to_string(),
                    name: "agy".to_string(),
                    root: serde_json::json!({
                        "type": "block",
                        "content": { "terminal": "t_fg" }
                    }),
                    rest: Default::default(),
                },
                SharedTab {
                    id: "tab2".to_string(),
                    name: "other".to_string(),
                    root: serde_json::json!({
                        "type": "block",
                        "content": { "terminal": "t_other" }
                    }),
                    rest: Default::default(),
                },
            ],
            rest: Default::default(),
        });
        world.active_space_idx = 0;
        world
            .active_tab_by_space
            .insert("s1".to_string(), "tab1".to_string());
        world
            .active_term_by_tab
            .insert("tab1".to_string(), "t_fg".to_string());
        world
            .active_term_by_tab
            .insert("tab2".to_string(), "t_other".to_string());

        // Settled turn pins with fg_pid = Some(1001)
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Changing ONLY fg_pid (same cwd, argv, turn) clears pin synchronously
        {
            let t = world.terminals.get_mut("t_fg").unwrap();
            t.status_word = Some("working".to_string());
            t.status_ms = Some((now_secs - 2) * 1000);
            t.fg_pid = Some(2002);
        }
        let after_pid = tracker.focused_quota(&world).unwrap();
        assert_eq!(after_pid.context, None);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            observed.lock().unwrap().last().unwrap().pinned_session_id,
            None
        );

        // Re-pin on settled turn, switch focus away, transition to `state = "finished"`
        {
            let t = world.terminals.get_mut("t_fg").unwrap();
            t.status_word = Some("done".to_string());
            t.turn = 5;
        }
        tracker.invalidate_terminal("t_fg");
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        world
            .active_tab_by_space
            .insert("s1".to_string(), "tab2".to_string());
        {
            let t = world.terminals.get_mut("t_fg").unwrap();
            t.state = "finished".to_string();
        }
        tracker.observe_world(&world);
        {
            let t = world.terminals.get_mut("t_fg").unwrap();
            t.state = "live".to_string();
            t.status_word = Some("working".to_string());
        }
        world
            .active_tab_by_space
            .insert("s1".to_string(), "tab1".to_string());
        let _ = tracker.focused_quota(&world);
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            observed.lock().unwrap().last().unwrap().pinned_session_id,
            None
        );

        // 2. `status.title` / working `status.msg` tier-5 exact match beats substring `"Fix"` and `done` msg is ignored
        let done_info = TerminalInfo {
            address: "t_done".to_string(),
            cwd: proj.to_string_lossy().into_owned(),
            title: "agy".to_string(),
            status_app: Some("antigravity".to_string()),
            status_word: Some("done".to_string()),
            status_title: Some("Primary Title".to_string()),
            status_msg: Some("Final answer summary should not match".to_string()),
            turn: 2,
            ..Default::default()
        };
        let done_hint = extract_session_hint(AgentKind::Antigravity, &done_info);
        assert_eq!(done_hint.title.as_deref(), Some("Primary Title\nagy"));

        let work_info = TerminalInfo {
            address: "t_work".to_string(),
            cwd: proj.to_string_lossy().into_owned(),
            title: "agy --dangerously-skip-permissions".to_string(),
            status_app: Some("antigravity".to_string()),
            status_word: Some("working".to_string()),
            status_msg: Some("Real Bug Fix".to_string()),
            turn: 3,
            ..Default::default()
        };
        let work_hint = extract_session_hint(AgentKind::Antigravity, &work_info);
        assert_eq!(
            work_hint.title.as_deref(),
            Some("Real Bug Fix\nagy --dangerously-skip-permissions")
        );

        let agy_root = tmp_dir.join("agy_title_root");
        fs::create_dir_all(&agy_root).unwrap();
        let agy_db = agy_root.join("conversation_summaries.db");
        let py_agy = r#"
import json, sqlite3, sys
db_path, proj = sys.argv[1:3]
conn = sqlite3.connect(db_path)
conn.execute(
    "CREATE TABLE conversation_summaries ("
    "conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT, "
    "parent_conversation_id TEXT, not_fully_idle INTEGER, last_modified_time TEXT)"
)
uri = json.dumps(["file://" + proj])
rows = [
    ("conv_short", "Fix", uri, "", 1, "2026-12-01T10:00:10Z"),
    ("conv_exact", "Real Bug Fix", uri, "", 1, "2026-12-01T10:00:05Z"),
]
conn.executemany("INSERT INTO conversation_summaries VALUES (?,?,?,?,?,?)", rows)
conn.commit()
"#;
        assert!(run_command_stdout_with_timeout(
            "python3",
            [
                OsStr::new("-c"),
                OsStr::new(py_agy),
                agy_db.as_os_str(),
                proj.as_os_str(),
            ],
            Duration::from_secs(3),
        )
        .is_some());

        let resolved = resolve_antigravity_session_with_root(&agy_root, &work_hint);
        assert!(!resolved.context_ambiguous);
        assert_eq!(resolved.root_id.as_deref(), Some("conv_exact"));

        let _ = fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn antigravity_prefers_fresh_bridge_and_falls_back_to_local_transcripts() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "herdr-tui-agy-bridge-fallback-{}-{nanos}",
            std::process::id()
        ));
        let agy_root = root.join("agy");
        let bridge_dir = root.join("bridge");
        let conv_log = agy_root.join("brain/conv-local/.system_generated/logs/transcript.jsonl");
        fs::create_dir_all(conv_log.parent().unwrap()).unwrap();
        let now = 1_780_000_000u64;
        fs::write(
            &conv_log,
            format!(
                r#"{{"type":"PLANNER_RESPONSE","created_at":{},"input_tokens":4000,"output_tokens":500,"cache_read_tokens":1000}}"#,
                now - 30
            ),
        )
        .unwrap();

        let hint = AgySessionHint {
            conversation_id: Some("conv-local".to_string()),
            terminal_id: Some("t42".to_string()),
            session_scope: Some("default".to_string()),
            ..Default::default()
        };
        let mut cache = AgyFileCache::default();

        // 1. No bridge files yet -> falls back to local transcript usage & context without window cap
        let (metrics, ctx, sid) = collect_antigravity_metrics_and_context_with_dirs(
            Some(&agy_root),
            Some(&bridge_dir),
            now,
            0,
            Some(&hint),
            &mut cache,
        );
        assert!(metrics.iter().any(|m| m.value_text.is_some()));
        assert_eq!(
            ctx,
            Some(ContextUsage {
                tokens: 5_000,
                window: None
            })
        );
        assert_eq!(sid.as_deref(), Some("conv-local"));

        // 2. Write fresh bridge snapshot -> switches to authoritative progress-bar quota & exact window cap
        let payload = r#"{
            "conversation_id": "conv-bridge",
            "context_window": { "context_window_size": 1048576, "used_percentage": 25.0 },
            "quota": { "gemini-weekly": { "remaining_fraction": 0.90, "reset_in_seconds": 3600 } }
        }"#;
        let (snap, _) = crate::agy_bridge::parse_agy_payload(payload, now - 5).unwrap();
        crate::agy_bridge::write_ingested_snapshot(&bridge_dir, "default", Some("t42"), &snap)
            .unwrap();

        let (metrics, ctx, sid) = collect_antigravity_metrics_and_context_with_dirs(
            Some(&agy_root),
            Some(&bridge_dir),
            now,
            0,
            Some(&hint),
            &mut cache,
        );
        assert_eq!(metrics.len(), 1);
        assert_eq!(metrics[0].window_label, "7d");
        assert!(metrics[0].value_text.is_none());
        assert!((metrics[0].remaining_percent - 90.0).abs() < 1e-6);
        assert_eq!(
            ctx,
            Some(ContextUsage {
                tokens: 262_144,
                window: Some(1_048_576)
            })
        );
        assert_eq!(sid.as_deref(), Some("conv-bridge"));

        // 3. Quota becomes stale while session snapshot is still fresh -> falls back to local quota metrics
        //    while retaining accurate bridge context.
        let (metrics, ctx, _) = collect_antigravity_metrics_and_context_with_dirs(
            Some(&agy_root),
            Some(&bridge_dir),
            now + crate::agy_bridge::BRIDGE_QUOTA_MAX_AGE_SECS + 10,
            0,
            Some(&hint),
            &mut cache,
        );
        assert!(metrics.iter().any(|m| m.value_text.is_some()));
        assert_eq!(
            ctx,
            Some(ContextUsage {
                tokens: 262_144,
                window: Some(1_048_576)
            })
        );

        let _ = fs::remove_dir_all(&root);
    }
}
