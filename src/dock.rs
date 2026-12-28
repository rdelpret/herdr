//! The dock: a strip under the panes of every tab, drawn by the server into each client's pane
//! surface, showing the local model at work (a port of rdelpret/lltop): what Ollama has loaded,
//! GPU and memory, the OpenCode sessions working now and their recent replies.
//!
//! The tabs give up the dock's rows in the server's geometry (`Dock::split`), so every pane, on
//! screen or not, is sized to the space above it. Its top border is reported to clients as a
//! split with a path no layout can have (`DOCK_SPLIT_PATH`), so dragging it reuses the client's
//! split drag and arrives as `layout.set_split_ratio`, which `Dock::set_ratio` turns into rows.
//! A collector thread gathers the numbers once a second and asks for a redraw; rendering only
//! reads them.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use unicode_width::UnicodeWidthStr;

/// Rows the dock starts with, its border included.
pub(crate) const DEFAULT_ROWS: u16 = 12;
const MIN_ROWS: u16 = 5;
/// Blank rows between the panes above and the dock's border, so a pane's last line (an
/// agent's status bar) does not sit against it.
pub(crate) const GAP_ROWS: u16 = 1;
/// Rows always left to the tabs above the dock.
const MIN_TAB_ROWS: u16 = 6;
/// The split path the dock's border is reported under. Layout paths are a split tree's depth
/// long, and no tab nests 24 splits on one side.
pub(crate) const DOCK_SPLIT_PATH: [bool; 24] = [true; 24];
const GPU_HISTORY: usize = 600;
const MAX_SESSIONS: usize = 4;

pub(crate) fn is_dock_split_path(path: &[bool]) -> bool {
    path == DOCK_SPLIT_PATH
}

#[derive(Debug, Default)]
pub(crate) struct Dock {
    pub(crate) enabled: bool,
    /// The dock's background: the theme's sidebar color, so the two side panels match.
    pub(crate) bg: Option<Color>,
    /// The dock's height, its border included.
    pub(crate) rows: u16,
    /// Whether the dock draws the built-in dashboard; when a program runs in the dock's plugin
    /// slot (`ui.dock_terminal`) the dock only keeps its rows and border, and clients draw
    /// that program's terminal below the border.
    pub(crate) native: bool,
    /// The full pane area's width the last time the dock was laid out, for the slot's size.
    last_area_width: AtomicU16,
    /// The full pane area's height the last time the dock was laid out, so a drag ratio can be
    /// turned into rows.
    last_area_height: AtomicU16,
    data: Arc<Mutex<DockData>>,
    started: AtomicBool,
}

impl Dock {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            rows: DEFAULT_ROWS,
            native: true,
            ..Self::default()
        }
    }

    /// The size of the dock's plugin slot below its border (cols, rows), from the last layout.
    pub(crate) fn terminal_size(&self) -> Option<(u16, u16)> {
        if !self.enabled || self.native {
            return None;
        }
        let height = self.last_area_height.load(Ordering::Relaxed);
        let width = self.last_area_width.load(Ordering::Relaxed);
        if height < MIN_ROWS + MIN_TAB_ROWS || width == 0 {
            return None;
        }
        let rows = self.rows.clamp(MIN_ROWS, height - MIN_TAB_ROWS);
        let content = rows.saturating_sub(GAP_ROWS + 1);
        (content > 0).then_some((width, content))
    }

    /// A dock with the height last dragged to, kept in the session data directory.
    pub(crate) fn load(enabled: bool) -> Self {
        let rows = std::fs::read_to_string(rows_path())
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(DEFAULT_ROWS);
        Self {
            rows,
            ..Self::new(enabled)
        }
    }

    /// The theme color the dock takes as its background (`theme.custom.sidebar_bg`).
    pub(crate) fn theme_bg(config: &crate::config::Config) -> Option<Color> {
        config
            .theme
            .custom
            .as_ref()?
            .sidebar_bg
            .as_deref()
            .map(crate::config::parse_color)
    }

    /// Keeps the height for the next start.
    pub(crate) fn save_rows(&self) {
        let _ = std::fs::write(rows_path(), self.rows.to_string());
    }

    /// Splits a pane area into the tabs' part and the dock's, or leaves it whole when the dock
    /// is off or the area too short for both.
    pub(crate) fn split(&self, area: Rect) -> (Rect, Option<Rect>) {
        if !self.enabled || area.height < MIN_ROWS + MIN_TAB_ROWS {
            return (area, None);
        }
        self.last_area_height.store(area.height, Ordering::Relaxed);
        self.last_area_width.store(area.width, Ordering::Relaxed);
        let rows = self.rows.clamp(MIN_ROWS, area.height - MIN_TAB_ROWS);
        let tabs = Rect::new(area.x, area.y, area.width, area.height - rows);
        let dock = Rect::new(area.x, area.y + tabs.height, area.width, rows);
        (tabs, Some(dock))
    }

    /// Takes a drag of the dock's border: `ratio` is where the border now sits, as a share of
    /// the pane area's height (the client clamps it to 0.1..0.9).
    pub(crate) fn set_ratio(&mut self, ratio: f32) -> bool {
        let height = self.last_area_height.load(Ordering::Relaxed);
        if height == 0 || !ratio.is_finite() {
            return false;
        }
        // The border sits GAP_ROWS below the dock's top.
        let rows = ((1.0 - ratio) * f32::from(height)).round() as u16 + GAP_ROWS;
        let rows = rows.clamp(MIN_ROWS, height.saturating_sub(MIN_TAB_ROWS).max(MIN_ROWS));
        let changed = rows != self.rows;
        self.rows = rows;
        changed
    }

    /// Starts the collector once; it asks for a redraw after every reading.
    pub(crate) fn start(&self, render: Arc<crate::render_signal::RenderSignal>) {
        if !self.enabled || !self.native || self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let data = self.data.clone();
        let spawned = crate::thread_spawn::spawn_named("herdr-dock", move || {
            let mut tick: u64 = 0;
            let mut windows = None;
            let mut transcripts = ClaudeTranscripts::default();
            loop {
                if tick % 3 == 0 {
                    windows = open_windows();
                    transcripts.scan();
                }
                let mut snapshot = collect(windows.clone());
                if tick % 2 == 0 {
                    transcripts.read_new();
                }
                snapshot.merge_claude(&transcripts);
                {
                    let mut data = data
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(gpu) = snapshot.gpu {
                        data.gpu_history.push_back(f32::from(gpu));
                        while data.gpu_history.len() > GPU_HISTORY {
                            data.gpu_history.pop_front();
                        }
                    }
                    data.snapshot = Some(snapshot);
                }
                render.request_generic();
                tick += 1;
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        if spawned.is_err() {
            self.started.store(false, Ordering::Release);
        }
    }

    /// Draws the dock into `rect` of `buf`.
    pub(crate) fn render(&self, buf: &mut Buffer, rect: Rect) {
        if self.native {
            let data = self
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            render_dock(buf, rect, &data, now_ms());
        } else {
            render_slot_frame(buf, rect);
        }
        // Fill only what has no background of its own, so the title badge keeps its color.
        if let Some(bg) = self.bg {
            for y in rect.y..rect.bottom() {
                for x in rect.x..rect.right() {
                    if buf[(x, y)].bg == Color::Reset {
                        buf[(x, y)].set_bg(bg);
                    }
                }
            }
        }
    }
}

#[derive(Debug, Default)]
struct DockData {
    snapshot: Option<Snapshot>,
    gpu_history: VecDeque<f32>,
}

#[derive(Debug, Default, Clone)]
struct Snapshot {
    models: Vec<Loaded>,
    ollama_err: Option<String>,
    turns: Vec<Turn>,
    db_err: Option<String>,
    windows: Option<HashMap<String, usize>>,
    /// Claude Code sessions open now, by session id (`~/.claude/sessions`).
    claude_open: HashSet<String>,
    gpu: Option<u8>,
    mem: Option<(u64, u64)>,
}

impl Snapshot {
    /// Adds the local model's replies from Claude Code (`claude-local`) to OpenCode's, newest
    /// first.
    fn merge_claude(&mut self, transcripts: &ClaudeTranscripts) {
        self.turns.extend(transcripts.turns());
        self.turns.sort_by_key(|t| std::cmp::Reverse(t.created()));
        self.turns.truncate(400);
        self.claude_open = claude_open_sessions();
        if !self.turns.is_empty() {
            self.db_err = None; // one source is enough to show
        }
    }
}

#[derive(Debug, Default, Clone, serde::Deserialize)]
struct Loaded {
    #[serde(default)]
    name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    size_vram: u64,
    #[serde(default)]
    context_length: u64,
    #[serde(default)]
    runner: String,
    #[serde(default)]
    expires_at: String,
}

/// Which agent made a reply.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Via {
    #[default]
    OpenCode,
    /// Claude Code pointed at the local model (the `claude-local` wrapper).
    ClaudeLocal,
}

/// One assistant reply, with its timings (ms since the epoch): OpenCode stamps them in its
/// database; for Claude Code they come from its transcript.
#[derive(Debug, Default, Clone, serde::Deserialize)]
struct Turn {
    #[serde(skip)]
    via: Via,
    #[serde(default)]
    sid: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    dir: String,
    #[serde(default)]
    created: Option<i64>,
    #[serde(default)]
    first: Option<i64>,
    #[serde(default)]
    streamed: Option<i64>,
    #[serde(default)]
    completed: Option<i64>,
    #[serde(default)]
    model: String,
    #[serde(default)]
    finish: String,
    #[serde(default)]
    input: Option<u64>,
    #[serde(default)]
    output: Option<u64>,
    #[serde(default)]
    reasoning: Option<u64>,
    #[serde(default)]
    cache: Option<u64>,
}

impl Turn {
    fn done(&self) -> bool {
        self.completed.unwrap_or(0) > 0
    }
    fn created(&self) -> i64 {
        self.created.unwrap_or(0)
    }
    fn first(&self) -> i64 {
        self.first.unwrap_or(0)
    }
    /// Prefill time: request sent to first token back.
    fn ttft_ms(&self) -> i64 {
        if self.first() == 0 {
            0
        } else {
            self.first() - self.created()
        }
    }
    fn gen_ms(&self) -> i64 {
        let end = self.streamed.or(self.completed).unwrap_or(0);
        if self.first() == 0 || end <= self.first() {
            0
        } else {
            end - self.first()
        }
    }
    /// Tokens per second while streaming; none for a reply too short to time.
    fn tps(&self) -> Option<f64> {
        let gen = self.gen_ms();
        (gen >= 1000).then(|| {
            (self.output.unwrap_or(0) + self.reasoning.unwrap_or(0)) as f64 / (gen as f64 / 1000.0)
        })
    }
    fn context(&self) -> u64 {
        self.input.unwrap_or(0) + self.cache.unwrap_or(0)
    }
    fn place(&self) -> &str {
        if self.title.is_empty() {
            self.dir.rsplit('/').next().unwrap_or(&self.dir)
        } else {
            &self.title
        }
    }
}

/// Claude Code's transcripts (`~/.claude/projects/<dir>/<session>.jsonl`), read a few new lines
/// at a time, kept as the replies the local model gave. A reply is an `api-request` line (when
/// it was sent) and the `assistant` lines after it (each output block as it finishes, with the
/// model, usage and stop reason), so its timings are per block rather than per token.
#[derive(Default)]
struct ClaudeTranscripts {
    files: HashMap<std::path::PathBuf, TranscriptState>,
}

#[derive(Default)]
struct TranscriptState {
    offset: u64,
    partial: String,
    cwd: String,
    turns: VecDeque<Turn>,
    pending: Option<Turn>,
    /// The pending reply turned out to be from a Claude model, not the local one.
    pending_remote: bool,
}

/// Transcripts untouched for longer are left alone.
const TRANSCRIPT_MAX_AGE: Duration = Duration::from_secs(6 * 3600);
const TRANSCRIPT_TURNS: usize = 200;

impl ClaudeTranscripts {
    /// Finds the transcripts written to lately and forgets the rest.
    fn scan(&mut self) {
        let root = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
            .join(".claude/projects");
        let Ok(dirs) = std::fs::read_dir(root) else {
            return;
        };
        let mut seen = HashSet::new();
        for dir in dirs.flatten() {
            let Ok(entries) = std::fs::read_dir(dir.path()) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                let fresh = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age < TRANSCRIPT_MAX_AGE);
                if fresh {
                    seen.insert(path.clone());
                    self.files.entry(path).or_default();
                }
            }
        }
        self.files.retain(|path, _| seen.contains(path));
    }

    /// Reads what was appended to each transcript since the last call.
    fn read_new(&mut self) {
        for (path, state) in &mut self.files {
            let Ok(mut file) = std::fs::File::open(path) else {
                continue;
            };
            let len = file.metadata().map(|m| m.len()).unwrap_or(0);
            if len < state.offset {
                *state = TranscriptState::default(); // rewritten: start over
            }
            if len == state.offset {
                continue;
            }
            use std::io::Seek;
            if file.seek(std::io::SeekFrom::Start(state.offset)).is_err() {
                continue;
            }
            let mut chunk = Vec::new();
            if file.read_to_end(&mut chunk).is_err() {
                continue;
            }
            state.offset += chunk.len() as u64;
            state.partial.push_str(&String::from_utf8_lossy(&chunk));
            let text = std::mem::take(&mut state.partial);
            let mut lines = text.split('\n').peekable();
            while let Some(line) = lines.next() {
                if lines.peek().is_none() {
                    state.partial = line.to_string(); // an unfinished last line waits
                    break;
                }
                state.read_line(line);
            }
        }
    }

    fn turns(&self) -> Vec<Turn> {
        self.files
            .values()
            .flat_map(|state| state.turns.iter().chain(state.pending_local()).cloned())
            .collect()
    }
}

impl TranscriptState {
    fn pending_local(&self) -> Option<&Turn> {
        self.pending
            .as_ref()
            .filter(|t| !self.pending_remote && !t.model.is_empty())
    }

    fn finish_pending(&mut self) {
        if let Some(turn) = self.pending.take() {
            if !self.pending_remote && !turn.model.is_empty() {
                self.turns.push_back(turn);
                while self.turns.len() > TRANSCRIPT_TURNS {
                    self.turns.pop_front();
                }
            }
        }
        self.pending_remote = false;
    }

    fn read_line(&mut self, line: &str) {
        // Lines run to megabytes (an api-request carries the whole request, a user line the tool
        // results), so skip the kinds we do not read before decoding anything, and decode only
        // the few fields we use.
        let kind = if line.contains(r#""type":"assistant""#) {
            "assistant"
        } else if line.contains(r#""type":"api-request""#) {
            "api-request"
        } else {
            return;
        };
        #[derive(serde::Deserialize)]
        struct Row {
            #[serde(default)]
            cwd: Option<String>,
            #[serde(default)]
            timestamp: Option<String>,
            #[serde(default, rename = "sessionId")]
            session_id: Option<String>,
            #[serde(default)]
            message: Option<Message>,
        }
        #[derive(serde::Deserialize)]
        struct Message {
            #[serde(default)]
            model: Option<String>,
            #[serde(default)]
            stop_reason: Option<String>,
            #[serde(default)]
            usage: Option<Usage>,
        }
        #[derive(serde::Deserialize)]
        struct Usage {
            #[serde(default)]
            input_tokens: Option<u64>,
            #[serde(default)]
            output_tokens: Option<u64>,
            #[serde(default)]
            cache_read_input_tokens: Option<u64>,
            #[serde(default)]
            cache_creation_input_tokens: Option<u64>,
        }
        let Ok(row) = serde_json::from_str::<Row>(line) else {
            return;
        };
        if let Some(cwd) = row.cwd {
            self.cwd = cwd;
        }
        let at = row.timestamp.as_deref().and_then(parse_rfc3339_ms);
        let sid = row.session_id.unwrap_or_default();
        match Some(kind) {
            Some("api-request") => {
                self.finish_pending();
                self.pending = Some(Turn {
                    via: Via::ClaudeLocal,
                    sid,
                    dir: self.cwd.clone(),
                    created: at,
                    ..Turn::default()
                });
            }
            Some("assistant") => {
                let Some(message) = row.message else {
                    return;
                };
                let model = message.model.unwrap_or_default();
                let pending = self.pending.get_or_insert_with(|| Turn {
                    via: Via::ClaudeLocal,
                    sid,
                    dir: self.cwd.clone(),
                    created: at,
                    ..Turn::default()
                });
                if model.starts_with("claude") || model.starts_with('<') {
                    self.pending_remote = true;
                    return;
                }
                pending.model = model;
                if pending.dir.is_empty() {
                    pending.dir = self.cwd.clone();
                }
                pending.first = pending.first.or(at);
                if let Some(usage) = message.usage {
                    if let Some(out) = usage.output_tokens {
                        pending.output = Some(pending.output.unwrap_or(0).max(out));
                    }
                    if let Some(input) = usage.input_tokens {
                        pending.input = Some(input);
                    }
                    let cache = usage.cache_read_input_tokens.unwrap_or(0)
                        + usage.cache_creation_input_tokens.unwrap_or(0);
                    if cache > 0 {
                        pending.cache = Some(cache);
                    }
                }
                if let Some(stop) = message.stop_reason {
                    pending.finish = match stop.as_str() {
                        "end_turn" | "stop_sequence" => "stop",
                        "tool_use" => "tool-calls",
                        "max_tokens" => "length",
                        other => other,
                    }
                    .to_string();
                    pending.completed = at;
                    pending.streamed = at;
                }
            }
            _ => {}
        }
    }
}

/// Claude Code sessions whose process is alive, from `~/.claude/sessions/<pid>.json`.
fn claude_open_sessions() -> HashSet<String> {
    let dir = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default())
        .join(".claude/sessions");
    let mut open = HashSet::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return open;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(session) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let pid = session.get("pid").and_then(|v| v.as_i64()).unwrap_or(0) as libc::pid_t;
        // SAFETY: kill with signal 0 only checks that the process exists.
        let alive = pid > 0 && unsafe { libc::kill(pid, 0) } == 0;
        if let (true, Some(sid)) = (alive, session.get("sessionId").and_then(|v| v.as_str())) {
            open.insert(sid.to_string());
        }
    }
    open
}

fn rows_path() -> std::path::PathBuf {
    crate::session::data_dir().join("dock-rows")
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn collect(windows: Option<HashMap<String, usize>>) -> Snapshot {
    let mut s = Snapshot {
        windows,
        ..Snapshot::default()
    };
    match fetch_ollama() {
        Ok(models) => s.models = models,
        Err(err) => s.ollama_err = Some(err),
    }
    match fetch_turns(300) {
        Ok(turns) => s.turns = turns,
        Err(err) => s.db_err = Some(err),
    }
    s.gpu = gpu_util();
    s.mem = memory();
    s
}

fn ollama_host() -> (String, String) {
    let raw = std::env::var("OLLAMA_HOST").unwrap_or_default();
    let raw = raw
        .trim_start_matches("http://")
        .trim_start_matches("https://")
        .trim_end_matches('/');
    let raw = if raw.is_empty() {
        "localhost:11434"
    } else {
        raw
    };
    let hostport = if raw.contains(':') {
        raw.to_string()
    } else {
        format!("{raw}:11434")
    };
    let host = hostport
        .split(':')
        .next()
        .unwrap_or("localhost")
        .to_string();
    (hostport, host)
}

/// GET /api/ps over a plain HTTP/1.0 request: Ollama is local, so no client library.
fn fetch_ollama() -> Result<Vec<Loaded>, String> {
    let (hostport, host) = ollama_host();
    let unreachable = || format!("ollama not reachable at {hostport}");
    // localhost resolves to ::1 first and Ollama listens on IPv4 by default, so try each.
    let mut stream = hostport
        .to_socket_addrs()
        .map_err(|_| unreachable())?
        .find_map(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(500)).ok())
        .ok_or_else(unreachable)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    write!(
        stream,
        "GET /api/ps HTTP/1.0\r\nHost: {host}\r\nAccept: application/json\r\n\r\n"
    )
    .map_err(|_| unreachable())?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|_| unreachable())?;
    let text = String::from_utf8_lossy(&response);
    let body = text.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    #[derive(serde::Deserialize)]
    struct Ps {
        #[serde(default)]
        models: Vec<Loaded>,
    }
    serde_json::from_str::<Ps>(body)
        .map(|ps| ps.models)
        .map_err(|_| "ollama answered with something unexpected".to_string())
}

fn opencode_db() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("OPENCODE_DB") {
        if !path.is_empty() {
            return path.into();
        }
    }
    let base = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".local/share")
        });
    base.join("opencode/opencode.db")
}

/// The newest assistant replies, newest first, read through the system sqlite3 in read-only
/// JSON mode (no SQLite library in herdr).
fn fetch_turns(limit: usize) -> Result<Vec<Turn>, String> {
    let db = opencode_db();
    if !db.exists() {
        return Err(format!("no OpenCode database at {}", db.display()));
    }
    let query = format!(
        "select m.session_id sid, coalesce(s.title, '') title, s.directory dir, \
         json_extract(m.data, '$.time.created') created, \
         json_extract(m.data, '$.time.firstToken') first, \
         json_extract(m.data, '$.time.streamed') streamed, \
         json_extract(m.data, '$.time.completed') completed, \
         coalesce(json_extract(m.data, '$.model.id'), '') model, \
         coalesce(json_extract(m.data, '$.finish'), '') finish, \
         json_extract(m.data, '$.tokens.input') input, \
         json_extract(m.data, '$.tokens.output') output, \
         json_extract(m.data, '$.tokens.reasoning') reasoning, \
         json_extract(m.data, '$.tokens.cache.read') cache \
         from session_message m join session_v2 s on s.id = m.session_id \
         where m.type = 'assistant' order by m.time_created desc limit {limit}"
    );
    let out = Command::new("sqlite3")
        .args(["-readonly", "-json", "-cmd", ".timeout 2000"])
        .arg(&db)
        .arg(query)
        .output()
        .map_err(|err| format!("sqlite3: {err}"))?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&text).map_err(|err| format!("opencode database: {err}"))
}

/// OpenCode windows (TUI clients and `opencode run`) open per directory. OpenCode records
/// nothing when one closes, so the processes are the only sign.
fn open_windows() -> Option<HashMap<String, usize>> {
    let ps = Command::new("ps")
        .args(["-axo", "pid=,args="])
        .output()
        .ok()?;
    let pids: Vec<String> = String::from_utf8_lossy(&ps.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?;
            let exe = fields.next()?;
            if exe.rsplit('/').next()? != "opencode" {
                return None;
            }
            if matches!(fields.next(), Some("serve" | "service")) {
                return None; // the background server itself
            }
            Some(pid.to_string())
        })
        .collect();
    let mut windows = HashMap::new();
    if pids.is_empty() {
        return Some(windows);
    }
    let lsof = Command::new("lsof")
        .args(["-a", "-p", &pids.join(","), "-d", "cwd", "-Fn"])
        .output()
        .ok()?;
    for line in String::from_utf8_lossy(&lsof.stdout).lines() {
        if let Some(dir) = line.strip_prefix('n') {
            *windows.entry(dir.to_string()).or_insert(0) += 1;
        }
    }
    Some(windows)
}

/// The Apple GPU's utilization from the IOAccelerator statistics, which need no sudo.
fn gpu_util() -> Option<u8> {
    let out = Command::new("ioreg")
        .args(["-r", "-d", "1", "-c", "IOAccelerator"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let rest = text.split("\"Device Utilization %\"=").nth(1)?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Used and total RAM in bytes, counting used the way Activity Monitor does: active + wired +
/// compressed.
fn memory() -> Option<(u64, u64)> {
    let total = Command::new("sysctl")
        .args(["-n", "hw.memsize"])
        .output()
        .ok()?;
    let total: u64 = String::from_utf8_lossy(&total.stdout).trim().parse().ok()?;
    let vm = Command::new("vm_stat").output().ok()?;
    let text = String::from_utf8_lossy(&vm.stdout);
    let mut page = 16384_u64;
    let mut pages: HashMap<&str, u64> = HashMap::new();
    for (index, line) in text.lines().enumerate() {
        if index == 0 {
            if let Some(size) = line
                .split("page size of ")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|n| n.parse().ok())
            {
                page = size;
            }
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            if let Ok(n) = value.trim().trim_end_matches('.').parse() {
                pages.insert(key.trim(), n);
            }
        }
    }
    let used = (pages.get("Pages active").copied().unwrap_or(0)
        + pages.get("Pages wired down").copied().unwrap_or(0)
        + pages
            .get("Pages occupied by compressor")
            .copied()
            .unwrap_or(0))
        * page;
    Some((used, total))
}

// ── rendering ────────────────────────────────────────────────────────────────

const ACCENT: Color = Color::Rgb(0xA7, 0x8B, 0xFA);
const GREEN: Color = Color::Rgb(0x4A, 0xDE, 0x80);
const YELLOW: Color = Color::Rgb(0xFB, 0xBF, 0x24);
const RED: Color = Color::Rgb(0xF8, 0x71, 0x71);
const DIM: Color = Color::Rgb(0x7F, 0x84, 0x8E);
const BORDER: Color = Color::Rgb(0x4B, 0x50, 0x5C);

type Line = Vec<(String, Style)>;

fn dim() -> Style {
    Style::default().fg(DIM)
}
fn fg(color: Color) -> Style {
    Style::default().fg(color)
}

/// Writes `spans` into one row of `buf`, clipped to `width` cells from `x`.
fn put(buf: &mut Buffer, x: u16, y: u16, width: u16, spans: &[(String, Style)]) {
    let mut col = x;
    let end = x.saturating_add(width);
    for (text, style) in spans {
        if col >= end {
            break;
        }
        let (next, _) = buf.set_stringn(col, y, text, usize::from(end - col), *style);
        col = next;
    }
}

/// The dock around its plugin slot: blank rows, the gap, and the border, which is the drag
/// handle; the client draws the slot's terminal over the rows below it.
fn render_slot_frame(buf: &mut Buffer, rect: Rect) {
    for y in rect.y..rect.bottom() {
        for x in rect.x..rect.right() {
            buf[(x, y)].reset();
        }
    }
    if rect.height > GAP_ROWS {
        let line = "─".repeat(usize::from(rect.width));
        buf.set_stringn(
            rect.x,
            rect.y + GAP_ROWS,
            line,
            usize::from(rect.width),
            fg(BORDER),
        );
    }
}

fn render_dock(buf: &mut Buffer, rect: Rect, data: &DockData, now: i64) {
    if rect.width < 20 || rect.height < GAP_ROWS + 2 {
        return;
    }
    for y in rect.y..rect.bottom() {
        for x in rect.x..rect.right() {
            buf[(x, y)].reset();
        }
    }
    let (hostport, _) = ollama_host();
    let clock = local_hms(now / 1000);
    // The top border, which is also the drag handle.
    let mut border: Line = vec![
        ("── ".into(), fg(BORDER)),
        (
            " lltop ".into(),
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        (format!(" ollama {hostport} · {clock} "), dim()),
    ];
    let used: usize = border.iter().map(|(t, _)| t.width()).sum();
    border.push((
        "─".repeat(usize::from(rect.width).saturating_sub(used)),
        fg(BORDER),
    ));
    let border_y = rect.y + GAP_ROWS;
    put(buf, rect.x, border_y, rect.width, &border);

    let body = Rect::new(rect.x, border_y + 1, rect.width, rect.height - GAP_ROWS - 1);
    let Some(snap) = data.snapshot.as_ref() else {
        put(
            buf,
            body.x + 1,
            body.y,
            body.width - 1,
            &[("starting…".into(), dim())],
        );
        return;
    };
    // Three columns: the model, then the sessions and their replies, then GPU and memory with
    // the load history filling the rest of its column. A narrow dock folds the last into the
    // first and leaves the history out.
    let model_w = 34.min(body.width);
    let wide = body.width >= 110;
    let gpu_w = if wide {
        (body.width / 4).clamp(30, 64)
    } else {
        0
    };
    let mid_x = body.x + model_w + 1;
    let gpu_x = body.right().saturating_sub(gpu_w);
    let mid_w = gpu_x.saturating_sub(mid_x + u16::from(wide));

    let mut left = model_lines(snap);
    if !wide {
        left.extend(gpu_lines(snap, usize::from(model_w).saturating_sub(1)));
    }
    for (i, line) in left.iter().take(usize::from(body.height)).enumerate() {
        put(
            buf,
            body.x + 1,
            body.y + i as u16,
            model_w.saturating_sub(1),
            line,
        );
    }
    let rule = |buf: &mut Buffer, x: u16| {
        for y in body.y..body.bottom() {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol("│").set_style(fg(BORDER));
            }
        }
    };
    rule(buf, body.x + model_w);

    if wide {
        rule(buf, gpu_x - 1);
        // One column of padding each side of the rule and the dock's edge.
        let inner = gpu_w.saturating_sub(2);
        let lines = gpu_lines(snap, usize::from(inner));
        for (i, line) in lines.iter().take(usize::from(body.height)).enumerate() {
            put(buf, gpu_x + 1, body.y + i as u16, inner, line);
        }
        let chart_rows = usize::from(body.height).saturating_sub(lines.len() + 2);
        if chart_rows > 0 {
            let label_y = body.bottom() - chart_rows as u16 - 1;
            let window = span((usize::from(inner) * CHART_BUCKET_SECS) as i64);
            put(
                buf,
                gpu_x + 1,
                label_y,
                inner,
                &[(format!("gpu load · last {window}"), dim())],
            );
            let rows = sparkline(&data.gpu_history, usize::from(inner), chart_rows);
            for (i, line) in rows.iter().enumerate() {
                put(buf, gpu_x + 1, label_y + 1 + i as u16, inner, line);
            }
        }
    }

    if mid_w < 10 {
        return;
    }
    let mut mid = now_lines(snap, now, usize::from(mid_w));
    let room = usize::from(body.height).saturating_sub(mid.len() + 1);
    if room >= 2 {
        mid.push(Vec::new());
        mid.extend(replies_lines(snap, usize::from(mid_w), room));
    }
    for (i, line) in mid.iter().take(usize::from(body.height)).enumerate() {
        put(
            buf,
            mid_x + 1,
            body.y + i as u16,
            mid_w.saturating_sub(1),
            line,
        );
    }
}

fn model_lines(snap: &Snapshot) -> Vec<Line> {
    if let Some(err) = &snap.ollama_err {
        return vec![vec![(err.clone(), fg(RED))]];
    }
    if snap.models.is_empty() {
        return vec![vec![("nothing loaded".into(), dim())]];
    }
    let mut out = Vec::new();
    for m in &snap.models {
        let gpu_pct = (m.size > 0)
            .then(|| 100 * m.size_vram / m.size)
            .unwrap_or(0);
        out.push(vec![
            (
                m.name.clone(),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            (format!("  {}", m.runner), dim()),
        ]);
        out.push(kv(
            "memory",
            vec![(format!("{}  {gpu_pct}% GPU", gb(m.size)), Style::default())],
        ));
        out.push(kv(
            "context",
            vec![(
                format!("{} tokens", thousands(m.context_length)),
                Style::default(),
            )],
        ));
        out.push(kv(
            "idle",
            vec![(unload_in(&m.expires_at), Style::default())],
        ));
    }
    out
}

fn unload_in(expires_at: &str) -> String {
    let Some(at) = parse_rfc3339(expires_at) else {
        return "?".into();
    };
    let left = at - now_ms() / 1000;
    if left <= 0 {
        "unloading".into()
    } else {
        format!("unloads in {}", span(left))
    }
}

fn gpu_lines(snap: &Snapshot, width: usize) -> Vec<Line> {
    let bar_w = width.saturating_sub(9 + 9).max(4); // the label, then " 137.4 GB"
    let gpu = match snap.gpu {
        Some(g) => {
            let mut line = bar(f64::from(g) / 100.0, bar_w);
            line.push((format!(" {g:>3}%"), Style::default()));
            line
        }
        None => vec![("unavailable".into(), dim())],
    };
    let ram = match snap.mem {
        Some((used, total)) if total > 0 => {
            let mut line = bar(used as f64 / total as f64, bar_w);
            line.push((format!(" {}", gb(used)), Style::default()));
            line
        }
        _ => vec![("unavailable".into(), dim())],
    };
    vec![kv("gpu", gpu), kv("ram", ram)]
}

/// Seconds of GPU samples averaged into one column of the history chart.
const CHART_BUCKET_SECS: usize = 5;

/// GPU load history as vertical bars, `height` rows tall, newest at the right: each column is
/// the mean of CHART_BUCKET_SECS one-second samples, and an idle column shows as a dim baseline
/// rather than nothing.
fn sparkline(history: &VecDeque<f32>, width: usize, height: usize) -> Vec<Line> {
    const BLOCKS: [&str; 9] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
    let samples: Vec<f32> = history.iter().copied().collect();
    // Buckets end at the newest sample, so the rightmost column is always the latest.
    let mut buckets: Vec<f32> = samples
        .rchunks(CHART_BUCKET_SECS)
        .take(width)
        .map(|chunk| chunk.iter().sum::<f32>() / chunk.len() as f32)
        .collect();
    buckets.reverse();
    let pad = width.saturating_sub(buckets.len());
    (0..height)
        .map(|r| {
            let from_bottom = (height - 1 - r) as f32;
            let bottom = r == height - 1;
            let mut line: Line = vec![(
                if bottom {
                    "·".repeat(pad)
                } else {
                    " ".repeat(pad)
                },
                fg(BORDER),
            )];
            for v in &buckets {
                let eighths = (v / 100.0 * height as f32 * 8.0).round() - from_bottom * 8.0;
                let idx = eighths.clamp(0.0, 8.0) as usize;
                if idx == 0 && bottom {
                    line.push(("▁".into(), fg(BORDER)));
                } else {
                    line.push((BLOCKS[idx].into(), fg(ACCENT)));
                }
            }
            line
        })
        .collect()
}

/// Sessions with an OpenCode window open, and any whose agent still works after its window
/// closed, newest first. A directory with n windows open shows its n newest sessions; without
/// the process list, sessions active in the last 15 minutes.
fn active_sessions(snap: &Snapshot, now: i64) -> Vec<(Turn, bool)> {
    let cutoff = now - 15 * 60 * 1000;
    let mut windows = snap.windows.clone();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for t in &snap.turns {
        if !seen.insert(t.sid.clone()) {
            continue;
        }
        let open = if t.via == Via::ClaudeLocal {
            snap.claude_open.contains(&t.sid)
        } else {
            match windows.as_mut() {
                Some(windows) => match windows.get_mut(&t.dir) {
                    Some(n) if *n > 0 => {
                        *n -= 1;
                        true
                    }
                    _ => false,
                },
                None => t.completed.unwrap_or(0) >= cutoff,
            }
        };
        if open || !t.done() {
            out.push((t.clone(), open));
        }
        if out.len() == MAX_SESSIONS {
            break;
        }
    }
    out
}

fn context_limit(snap: &Snapshot, model: &str) -> u64 {
    snap.models
        .iter()
        .find(|m| m.name == model)
        .map_or(0, |m| m.context_length)
}

fn now_lines(snap: &Snapshot, now: i64, width: usize) -> Vec<Line> {
    if let Some(err) = &snap.db_err {
        return vec![vec![(err.clone(), fg(RED))]];
    }
    let sessions = active_sessions(snap, now);
    if sessions.is_empty() {
        let line = match snap.turns.first() {
            None => "no OpenCode replies yet".to_string(),
            Some(t) => format!(
                "no OpenCode sessions open · last one was {}, {} ago",
                t.place(),
                ago(now - t.completed.unwrap_or(0).max(t.created()))
            ),
        };
        return vec![vec![(line, dim())]];
    }
    let working = sessions.iter().filter(|(t, _)| !t.done()).count();
    let mut out = Vec::new();
    for (t, open) in &sessions {
        let state: Line = if !t.done() && t.first() == 0 {
            vec![
                ("● reading the prompt".into(), fg(YELLOW)),
                (format!(" {}", ms(now - t.created())), dim()),
            ]
        } else if !t.done() {
            vec![
                ("● generating".into(), fg(GREEN)),
                (
                    format!(" {} · 1st token {}", ms(now - t.first()), ms(t.ttft_ms())),
                    dim(),
                ),
            ]
        } else {
            vec![
                ("○ idle".into(), dim()),
                (
                    format!(" last reply {} ago", ago(now - t.completed.unwrap_or(0))),
                    dim(),
                ),
            ]
        };
        // A Claude Code session says so; OpenCode's are the default.
        let via = match t.via {
            Via::ClaudeLocal => " · claude-local",
            Via::OpenCode => "",
        };
        // The session's name gives way to its state when the column is narrow.
        let room = width.saturating_sub(1 + 2 + via.width() + line_width(&state));
        let mut head: Line = vec![
            (
                truncate(t.place(), room.max(8)),
                Style::default().add_modifier(Modifier::BOLD),
            ),
            (via.into(), dim()),
            ("  ".into(), Style::default()),
        ];
        head.extend(state);
        out.push(head);

        let mut detail: Line = Vec::new();
        if let Some(f) = last_finished(snap, &t.sid) {
            let limit = context_limit(snap, &f.model);
            if limit > 0 && f.context() > 0 {
                let frac = f.context() as f64 / limit as f64;
                detail.push(("  context ".into(), dim()));
                detail.extend(bar(frac, width.saturating_sub(60).clamp(6, 20)));
                detail.push((
                    format!(
                        " {} / {} ({:.0}%)",
                        compact(f.context()),
                        compact(limit),
                        100.0 * frac
                    ),
                    Style::default(),
                ));
            } else if f.context() > 0 {
                // Without Ollama there is no window size, only how much the prompt filled.
                detail.push((format!("  context {} tokens", compact(f.context())), dim()));
            }
        }
        let note = health(snap, t, *open, now, working);
        // The note goes beside the context when it fits, on its own line when it does not.
        let beside = note.as_ref().is_some_and(|(text, _)| {
            line_width(&detail) + 2 + text.width() < width.saturating_sub(1)
        });
        if let (Some(note), true) = (note.clone(), beside) {
            detail.push(("  ".into(), Style::default()));
            detail.push(note);
        }
        if !detail.is_empty() {
            out.push(detail);
        }
        if let (Some((text, style)), false) = (note, beside) {
            out.push(vec![(
                format!("  {}", truncate(&text, width.saturating_sub(3))),
                style,
            )]);
        }
    }
    out
}

fn last_finished<'a>(snap: &'a Snapshot, sid: &str) -> Option<&'a Turn> {
    snap.turns
        .iter()
        .find(|t| t.sid == sid && t.done() && t.first() > 0)
}

/// The first thing that looks wrong with a session, in plain words.
fn health(
    snap: &Snapshot,
    t: &Turn,
    open: bool,
    now: i64,
    working: usize,
) -> Option<(String, Style)> {
    if !t.done() && t.first() > 0 && now - t.first() > 4 * 60 * 1000 {
        return Some((
            format!(
                "⚠ writing one reply for {}: often a thinking loop",
                ago(now - t.first())
            ),
            fg(YELLOW),
        ));
    }
    if let Some(f) = last_finished(snap, &t.sid) {
        if f.finish == "length" {
            return Some(("⚠ last reply hit the output limit".into(), fg(RED)));
        }
        let limit = context_limit(snap, &f.model);
        if limit > 0 && f.context() as f64 / limit as f64 > 0.8 {
            return Some((
                "⚠ context nearly full: OpenCode will compact soon".into(),
                fg(YELLOW),
            ));
        }
    }
    if !open {
        return Some(("window closed, agent still working".into(), fg(YELLOW)));
    }
    if !t.done() && working > 1 {
        return Some(("sharing the GPU with another session".into(), fg(YELLOW)));
    }
    None
}

fn replies_lines(snap: &Snapshot, width: usize, rows: usize) -> Vec<Line> {
    let done: Vec<&Turn> = snap.turns.iter().filter(|t| t.done()).collect();
    if done.is_empty() {
        return vec![vec![("no finished replies yet".into(), dim())]];
    }
    let speeds: Vec<f64> = done.iter().filter_map(|t| t.tps()).collect();
    let avg = if speeds.is_empty() {
        0.0
    } else {
        speeds.iter().sum::<f64>() / speeds.len() as f64
    };
    let shown: Vec<&&Turn> = done.iter().take(rows.saturating_sub(1)).collect();
    // The session column only tells rows apart when they come from more than one session.
    let many = shown
        .iter()
        .map(|t| t.sid.as_str())
        .collect::<HashSet<_>>()
        .len()
        > 1;
    let mut out: Vec<Line> = vec![vec![(
        format!(
            "{:<8}  {:>7}  {:>7}  {:>7}  {:>7}  {:<6}  {}",
            "when",
            "tok/s",
            "1st tok",
            "wrote",
            "context",
            "result",
            if many { "session" } else { "" }
        ),
        dim(),
    )]];
    let fixed = 8 + 2 + 7 + 2 + 7 + 2 + 7 + 2 + 7 + 2 + 6 + 2;
    for t in shown {
        let when = local_hms(t.created() / 1000);
        let speed = match t.tps() {
            Some(v) => {
                let color = if avg > 0.0 && v < avg * 0.7 {
                    YELLOW
                } else if avg > 0.0 && v > avg * 1.15 {
                    GREEN
                } else {
                    Color::Reset
                };
                (format!("{v:>7.1}"), fg(color))
            }
            None => (format!("{:>7}", "–"), dim()),
        };
        let (result, result_style) = match t.finish.as_str() {
            "stop" => ("done", Style::default()),
            "tool-calls" => ("tools", Style::default()),
            "length" => ("limit", fg(RED)),
            "" => ("–", dim()),
            other => (other, fg(YELLOW)),
        };
        out.push(vec![
            (format!("{when:<8}  "), Style::default()),
            speed,
            (
                format!(
                    "  {:>7}  {:>7}  {:>7}  ",
                    ms(t.ttft_ms()),
                    compact(t.output.unwrap_or(0) + t.reasoning.unwrap_or(0)),
                    compact(t.context())
                ),
                Style::default(),
            ),
            (format!("{result:<6}  "), result_style),
            if many {
                (truncate(t.place(), width.saturating_sub(fixed)), dim())
            } else {
                (String::new(), dim())
            },
        ]);
    }
    out
}

/// HH:MM:SS in local time. The time crate will not read the local offset in a threaded
/// process, so this asks libc.
fn local_hms(unix: i64) -> String {
    let t = unix as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r writes only into `tm`, which outlives the call.
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return String::new();
    }
    format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

/// Milliseconds since the epoch from an RFC 3339 time, keeping its fraction.
fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let secs = parse_rfc3339(s)?;
    let frac: String = s
        .get(19..)
        .and_then(|rest| rest.strip_prefix('.'))
        .map(|rest| {
            rest.chars()
                .take_while(char::is_ascii_digit)
                .take(3)
                .collect()
        })
        .unwrap_or_default();
    let ms = format!("{frac:0<3}").parse::<i64>().unwrap_or(0);
    Some(secs * 1000 + ms)
}

/// Unix seconds from an RFC 3339 time such as Ollama's `2026-12-27T20:36:47.338726-07:00`.
fn parse_rfc3339(s: &str) -> Option<i64> {
    let num = |range: std::ops::Range<usize>| s.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let rest = s.get(19..)?;
    let rest = rest
        .strip_prefix('.')
        .map_or(rest, |r| r.trim_start_matches(|c: char| c.is_ascii_digit()));
    let offset = match rest {
        "Z" | "z" => 0,
        _ => {
            let sign = match rest.chars().next()? {
                '+' => 1,
                '-' => -1,
                _ => return None,
            };
            let h: i64 = rest.get(1..3)?.parse().ok()?;
            let m: i64 = rest.get(4..6)?.parse().ok()?;
            sign * (h * 3600 + m * 60)
        }
    };
    // Days from 1970-01-01 to the civil date (Howard Hinnant's days_from_civil).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset)
}

fn line_width(line: &Line) -> usize {
    line.iter().map(|(text, _)| text.width()).sum()
}

fn kv(key: &str, mut value: Line) -> Line {
    let mut line: Line = vec![(format!("{key:<8} "), dim())];
    line.append(&mut value);
    line
}

fn bar(frac: f64, width: usize) -> Line {
    let frac = frac.clamp(0.0, 1.0);
    let filled = (frac * width as f64).round() as usize;
    let color = if frac > 0.85 {
        RED
    } else if frac > 0.6 {
        YELLOW
    } else {
        GREEN
    };
    vec![
        ("█".repeat(filled), fg(color)),
        ("░".repeat(width.saturating_sub(filled)), fg(BORDER)),
    ]
}

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

fn thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn compact(n: u64) -> String {
    match n {
        0 => "–".into(),
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 10_000 => format!("{}k", n / 1000),
        n if n >= 1_000 => format!("{:.1}k", n as f64 / 1e3),
        n => n.to_string(),
    }
}

fn ms(n: i64) -> String {
    if n <= 0 {
        return "–".into();
    }
    if n < 1000 {
        format!("{n}ms")
    } else if n < 60_000 {
        format!("{:.1}s", n as f64 / 1000.0)
    } else {
        span(n / 1000)
    }
}

fn ago(n: i64) -> String {
    span(n.max(0) / 1000)
}

fn span(seconds: i64) -> String {
    match seconds {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m{:02}s", s / 60, s % 60),
        s if s < 86_400 => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
        s => format!("{}d", s / 86_400),
    }
}

fn truncate(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_string();
    }
    let mut out = String::new();
    for c in s.chars() {
        if out.width() + 1 >= width {
            break;
        }
        out.push(c);
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_gives_the_dock_its_rows_and_leaves_short_areas_whole() {
        let dock = Dock::new(true);
        let (tabs, strip) = dock.split(Rect::new(0, 0, 100, 40));
        assert_eq!(tabs, Rect::new(0, 0, 100, 28));
        assert_eq!(strip, Some(Rect::new(0, 28, 100, 12)));
        assert_eq!(
            dock.split(Rect::new(0, 0, 100, 9)),
            (Rect::new(0, 0, 100, 9), None)
        );
        assert_eq!(Dock::new(false).split(Rect::new(0, 0, 100, 40)).1, None);
    }

    #[test]
    fn a_border_drag_ratio_becomes_rows() {
        let mut dock = Dock::new(true);
        dock.split(Rect::new(0, 0, 100, 40));
        assert!(dock.set_ratio(0.5));
        assert_eq!(dock.rows, 20 + GAP_ROWS);
        assert!(dock.set_ratio(0.9)); // the client's lowest border: the smallest dock
        assert_eq!(dock.rows, MIN_ROWS);
        assert!(!dock.set_ratio(f32::NAN));
    }

    #[test]
    fn rfc3339_times_parse_with_fractions_and_offsets() {
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_rfc3339("2026-12-28T03:36:47Z"), Some(1_798_429_007));
        assert_eq!(
            parse_rfc3339("2026-12-27T20:36:47.338726-07:00"),
            Some(1_798_429_007)
        );
        assert_eq!(parse_rfc3339("nope"), None);
    }

    #[test]
    fn a_claude_transcript_becomes_local_replies_and_skips_claude_models() {
        let mut state = TranscriptState::default();
        for line in [
            r#"{"type":"user","cwd":"/w/rea-ga","sessionId":"s1","timestamp":"2026-12-28T05:04:07.525Z"}"#,
            r#"{"type":"api-request","sessionId":"s1","timestamp":"2026-12-28T05:04:07.548Z"}"#,
            r#"{"type":"assistant","cwd":"/w/rea-ga","sessionId":"s1","timestamp":"2026-12-28T05:04:10.000Z","message":{"model":"qwen4:35b-a3b","stop_reason":null,"usage":{"input_tokens":4,"output_tokens":5,"cache_read_input_tokens":11996}}}"#,
            r#"{"type":"assistant","sessionId":"s1","timestamp":"2026-12-28T05:04:20.906Z","message":{"model":"qwen4:35b-a3b","stop_reason":"tool_use","usage":{"input_tokens":4,"output_tokens":120,"cache_read_input_tokens":11996}}}"#,
            r#"{"type":"api-request","sessionId":"s1","timestamp":"2026-12-28T05:05:00.000Z"}"#,
            r#"{"type":"assistant","sessionId":"s1","timestamp":"2026-12-28T05:05:02.000Z","message":{"model":"claude-opus-5-5","stop_reason":"end_turn","usage":{"output_tokens":9}}}"#,
            r#"{"type":"api-request","sessionId":"s1","timestamp":"2026-12-28T05:06:00.000Z"}"#,
        ] {
            state.read_line(line);
        }
        let turn = &state.turns[0];
        assert_eq!(state.turns.len(), 1, "the Claude model's reply is left out");
        assert_eq!(turn.via, Via::ClaudeLocal);
        assert_eq!(turn.place(), "rea-ga");
        assert_eq!(turn.finish, "tool-calls");
        assert_eq!(turn.ttft_ms(), 2452);
        assert_eq!(turn.output, Some(120));
        assert_eq!(turn.context(), 12000);
        // The request still waiting has no model yet, so it is not shown.
        assert!(state.pending_local().is_none());
    }

    #[test]
    fn a_turn_without_stream_time_has_no_speed() {
        let turn = Turn {
            created: Some(0),
            first: Some(500),
            completed: Some(900),
            output: Some(10),
            ..Turn::default()
        };
        assert_eq!(turn.tps(), None);
        let timed = Turn {
            streamed: Some(2500),
            ..turn
        };
        assert_eq!(timed.tps(), Some(5.0));
    }

    /// Collects real numbers and prints the dock as text: `cargo test dock::tests::print_live
    /// -- --ignored --nocapture`.
    #[test]
    #[ignore = "reads this machine's Ollama, OpenCode and GPU"]
    fn print_live() {
        let mut transcripts = ClaudeTranscripts::default();
        transcripts.scan();
        transcripts.read_new();
        let mut snapshot = collect(open_windows());
        snapshot.merge_claude(&transcripts);
        let claude = snapshot
            .turns
            .iter()
            .filter(|t| t.via == Via::ClaudeLocal)
            .count();
        println!("claude-local replies: {claude} of {}", snapshot.turns.len());
        let mut data = DockData {
            snapshot: Some(snapshot),
            ..DockData::default()
        };
        data.gpu_history = (0..90)
            .map(|i| if i < 40 { 0.0 } else { ((i * 7) % 100) as f32 })
            .collect();
        let rect = Rect::new(0, 0, 200, 8);
        let mut buf = Buffer::empty(rect);
        render_dock(&mut buf, rect, &data, now_ms());
        for y in 0..rect.height {
            let line: String = (0..rect.width).map(|x| buf[(x, y)].symbol()).collect();
            println!("{line}");
        }
    }

    #[test]
    fn render_fits_a_small_strip_without_panicking() {
        let data = DockData {
            snapshot: Some(Snapshot {
                models: vec![Loaded {
                    name: "qwen".into(),
                    size: 60_000_000_000,
                    size_vram: 60_000_000_000,
                    context_length: 262_144,
                    runner: "mlx".into(),
                    expires_at: "2026-12-27T20:36:47.338726-07:00".into(),
                }],
                turns: vec![Turn {
                    sid: "s".into(),
                    title: "a session".into(),
                    created: Some(1),
                    first: Some(2),
                    ..Turn::default()
                }],
                gpu: Some(40),
                mem: Some((1, 2)),
                ..Snapshot::default()
            }),
            gpu_history: [10.0, 50.0, 90.0].into_iter().collect(),
        };
        for (w, h) in [(20, 2), (80, 4), (200, 12), (60, 30)] {
            let rect = Rect::new(0, 0, w, h);
            let mut buf = Buffer::empty(rect);
            render_dock(&mut buf, rect, &data, 10_000);
        }
    }
}
