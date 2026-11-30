use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Gauge, Paragraph, Row, Table};
use sysinfo::{Disks, Pid, ProcessesToUpdate, System};

/// Model runtimes and ML libraries; `AI_PROCESS_KEYWORDS` from the machine settings adds the agents.
const BUILT_IN_AI_KEYWORDS: &[&str] = &[
    "ollama",
    "llama",
    "lm studio",
    "lmstudio",
    "mlx",
    "whisper",
    "stable-diffusion",
    "diffusion",
    "comfyui",
    "vllm",
    "koboldcpp",
    "huggingface",
    "torch",
    "tensorflow",
    "onnx",
    "langchain",
    "llm",
];
/// Only these add their argv to the AI match, so a shell started from an AI tool's folder stays unmatched.
const INTERPRETERS: &[&str] = &[
    "python", "node", "bun", "deno", "uv", "ruby", "java", "electron",
];

type NetRates = HashMap<u32, (f64, f64)>; // pid -> (bytes_in/s, bytes_out/s)
type DirUsage = Vec<(String, u64)>; // project -> bytes, biggest first
type Sessions = Vec<Session>;

struct Session {
    age: i64, // seconds since the log last grew
    tokens: u64,
    cwd: String,
    label: String, // first thing the user asked for
}

/// The values that differ per machine, read once from `~/context/machine.env`.
struct MachineSettings {
    session_logs_glob: String,
    ai_process_keywords: Vec<String>,
    project_root: String,
}

/// Width of the bouncing-ball track, in cells.
const TRACK: usize = 8;
/// Milliseconds per animation frame (~2.5 fps).
const FRAME_MS: u128 = 400;
/// Session logs touched within this window count as live.
const SESSION_WINDOW_SECS: u64 = 1800;

/// Set once at startup: did `caffeinate` actually start?
static AWAKE: OnceLock<bool> = OnceLock::new();

fn main() -> std::io::Result<()> {
    let settings = read_machine_settings();
    caffeinate();

    let net: Arc<Mutex<NetRates>> = Arc::default();
    {
        let net = net.clone();
        std::thread::spawn(move || net_loop(&net));
    }

    let dirs: Arc<Mutex<DirUsage>> = Arc::default();
    {
        let dirs = dirs.clone();
        let root = home_path(&settings.project_root);
        std::thread::spawn(move || du_loop(&dirs, &root));
    }

    let sessions: Arc<Mutex<Sessions>> = Arc::default();
    if sessions_configured(&settings) {
        let sessions = sessions.clone();
        let logs_glob = settings.session_logs_glob.clone();
        std::thread::spawn(move || session_loop(&sessions, &logs_glob));
    }

    let mut sys = System::new_all();
    let mut disks = Disks::new_with_refreshed_list();
    let mut last = Instant::now() - Duration::from_secs(1);
    let start = Instant::now();

    ratatui::run(|terminal| {
        loop {
            if last.elapsed() >= Duration::from_millis(1000) {
                sys.refresh_cpu_all();
                sys.refresh_memory();
                sys.refresh_processes(ProcessesToUpdate::All, true);
                disks.refresh(true);
                last = Instant::now();
            }
            let rates = lock(&net).clone();
            let dirs = lock(&dirs).clone();
            let sessions = lock(&sessions);
            let tick = (start.elapsed().as_millis() / FRAME_MS) as usize;
            terminal.draw(|f| draw(f, &settings, &sys, &disks, &rates, &dirs, &sessions, tick))?;
            drop(sessions);
            if event::poll(Duration::from_millis(250))?
                && let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
                && matches!(key.code, KeyCode::Char('q') | KeyCode::Esc)
            {
                break Ok(());
            }
        }
    })
}

/// A worker that panicked mid-write leaves its last value, which is still worth drawing.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn home_path(relative: &str) -> String {
    format!(
        "{}/{relative}",
        std::env::var("HOME").unwrap_or_else(|_| "/".into())
    )
}

/// macOS: hold the machine (and display) awake for as long as we run. `-w <pid>` makes
/// caffeinate exit with us, so there is nothing to clean up.
fn caffeinate() {
    let started = Command::new("caffeinate")
        .args(["-dimsu", "-w", &std::process::id().to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok();
    let _ = AWAKE.set(started);
}

// ---------- machine settings (`~/context/machine.env`) ----------

fn read_machine_settings() -> MachineSettings {
    let raw = std::fs::read_to_string(home_path("context/machine.env")).unwrap_or_default();
    let settings = parse_machine_settings(&raw);
    MachineSettings {
        session_logs_glob: setting_or(&settings, "SESSION_LOGS_GLOB", ""),
        ai_process_keywords: setting_or(&settings, "AI_PROCESS_KEYWORDS", "")
            .split_whitespace()
            .map(str::to_lowercase)
            .collect(),
        project_root: setting_or(&settings, "PROJECT_ROOT", "code"),
    }
}

/// The file is bash; only `NAME="value"` and `NAME='value'` lines are taken, everything
/// else (comments, arrays, bare values) is skipped.
fn parse_machine_settings(raw: &str) -> HashMap<String, String> {
    raw.lines()
        .filter_map(|line| {
            let (name, quoted) = line.trim().split_once('=')?;
            let is_name = !name.is_empty()
                && name
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || character == '_');
            let quote = quoted
                .chars()
                .next()
                .filter(|first| *first == '"' || *first == '\'')?;
            let value = quoted.strip_prefix(quote)?.strip_suffix(quote)?;
            is_name.then(|| (name.to_string(), value.to_string()))
        })
        .collect()
}

fn setting_or(settings: &HashMap<String, String>, name: &str, default: &str) -> String {
    settings
        .get(name)
        .cloned()
        .unwrap_or_else(|| default.to_string())
}

// ---------- network sampling (macOS `nettop`) ----------

fn net_loop(shared: &Mutex<NetRates>) {
    let mut prev: HashMap<u32, (u64, u64)> = HashMap::new();
    let mut last = Instant::now();
    loop {
        let sample = nettop_sample();
        let dt = last.elapsed().as_secs_f64().max(0.001);
        if !prev.is_empty() && !sample.is_empty() {
            let rates = sample
                .iter()
                .filter_map(|(pid, (bytes_in, bytes_out))| {
                    let (previous_in, previous_out) = prev.get(pid)?;
                    Some((
                        *pid,
                        (
                            bytes_in.saturating_sub(*previous_in) as f64 / dt,
                            bytes_out.saturating_sub(*previous_out) as f64 / dt,
                        ),
                    ))
                })
                .collect();
            *lock(shared) = rates;
        }
        if !sample.is_empty() {
            prev = sample;
            last = Instant::now();
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

fn nettop_sample() -> HashMap<u32, (u64, u64)> {
    let out = Command::new("nettop")
        .args(["-P", "-L", "1", "-x", "-J", "bytes_in,bytes_out"])
        .output();
    match out {
        Ok(o) => parse_nettop(&String::from_utf8_lossy(&o.stdout)),
        Err(_) => HashMap::new(),
    }
}

/// Rows look like `Google Chrome H.1804,34156099,1198683,`
fn parse_nettop(s: &str) -> HashMap<u32, (u64, u64)> {
    s.lines()
        .filter_map(|l| {
            let mut f = l.split(',');
            let pid = f.next()?.rsplit('.').next()?.parse().ok()?;
            let (bi, bo) = (
                f.next()?.trim().parse().ok()?,
                f.next()?.trim().parse().ok()?,
            );
            Some((pid, (bi, bo)))
        })
        .collect()
}

// ---------- agent sessions (`SESSION_LOGS_GLOB`) ----------

/// Claude Code's session logs: one JSON object per line, each carrying `cwd`. The first
/// `type: "user"` line holds the prompt (`message.content` is a string or a list of
/// blocks); the last `type: "assistant"` line's `message.usage` holds the context size.
/// Logs run to many MB, so only the head and the last 64 KB are read.
const SESSION_READER_PY: &str = r"
import json, os, sys, time
now = time.time()
for path in sys.argv[1:]:
    try:
        age = now - os.path.getmtime(path)
        size = os.path.getsize(path)
        fh = open(path, errors='replace')
    except OSError:
        continue
    with fh:
        label, cwd = '', ''
        for _ in range(40):
            line = fh.readline()
            if not line:
                break
            try:
                d = json.loads(line)
            except ValueError:
                continue
            cwd = cwd or d.get('cwd') or ''
            if d.get('type') != 'user':
                continue
            c = (d.get('message') or {}).get('content')
            t = c if isinstance(c, str) else ' '.join(
                x.get('text', '') for x in c or [] if isinstance(x, dict) and x.get('type') == 'text')
            t = ' '.join(t.split())
            if t and not t.startswith('<'):          # skip injected wrappers like <command-name>
                label = t[:150]
                break
        ctx = 0
        fh.seek(max(0, size - 65536))
        for line in reversed(fh.read().splitlines()[1:]):
            try:
                d = json.loads(line)
            except ValueError:
                continue
            if d.get('type') != 'assistant':
                continue
            u = (d.get('message') or {}).get('usage')
            if not u:
                continue
            ctx = sum(u.get(k) or 0 for k in
                      ('input_tokens', 'cache_creation_input_tokens', 'cache_read_input_tokens'))
            cwd = d.get('cwd') or cwd
            break
    print('\t'.join(str(x).replace('\t', ' ') for x in (int(age), ctx, cwd, label)))
";

/// std has no glob, so python3's recursive one expands `SESSION_LOGS_GLOB` under `$HOME`.
const GLOB_EXPANDER_PY: &str = r"
import glob, os, sys
for path in glob.glob(os.path.join(os.path.expanduser('~'), sys.argv[1]), recursive=True):
    print(path)
";

#[allow(clippy::const_is_empty)]
fn sessions_configured(settings: &MachineSettings) -> bool {
    !settings.session_logs_glob.is_empty() && !SESSION_READER_PY.trim().is_empty()
}

fn session_loop(shared: &Mutex<Sessions>, logs_glob: &str) {
    loop {
        let live_logs = live_session_logs(logs_glob);
        if live_logs.is_empty() {
            lock(shared).clear();
        } else if let Ok(output) = Command::new("python3")
            .args(["-c", SESSION_READER_PY])
            .args(&live_logs)
            .output()
        {
            *lock(shared) = parse_sessions(&String::from_utf8_lossy(&output.stdout));
        }
        std::thread::sleep(Duration::from_secs(15));
    }
}

fn live_session_logs(logs_glob: &str) -> Vec<String> {
    let Ok(output) = Command::new("python3")
        .args(["-c", GLOB_EXPANDER_PY, logs_glob])
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|path| {
            std::fs::metadata(path)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age.as_secs() <= SESSION_WINDOW_SECS)
        })
        .map(str::to_string)
        .collect()
}

/// One row per session: `<age secs>\t<context tokens>\t<cwd>\t<what they asked for>`
fn parse_sessions(out: &str) -> Sessions {
    let mut sessions: Sessions = out
        .lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split('\t').collect();
            match fields.as_slice() {
                [age, tokens, cwd, label, ..] => Some(Session {
                    age: age.parse().ok()?,
                    tokens: tokens.parse().ok()?,
                    cwd: cwd.to_string(),
                    label: label.to_string(),
                }),
                _ => None,
            }
        })
        .collect();
    sessions.sort_by_key(|session| session.age);
    sessions
}

// ---------- project disk usage (`du`) ----------

/// Telltale signs of a project root.
const MARKERS: [&str; 4] = [".git", "context", "docs", "AGENTS.md"];

// ponytail: re-walk + `du -sk` every 30 min, no incremental watching. A cold scan of
// ~26 projects (~500G, Rust target dirs) takes ~2.5 min, so don't shorten this without
// swapping in fsevents or skipping build dirs.
fn du_loop(shared: &Mutex<DirUsage>, root: &str) {
    loop {
        let mut projects = Vec::new();
        find_projects(Path::new(root), 0, &mut projects);
        let mut sizes = du_sizes(&projects, root);
        sizes.sort_by_key(|(_, size)| std::cmp::Reverse(*size));
        if !sizes.is_empty() {
            *lock(shared) = sizes;
        }
        std::thread::sleep(Duration::from_secs(1800));
    }
}

/// Descending stops at the first match, so a repo's own `docs/` or a nested `.git`
/// never splits off as its own project. Plain container folders are walked through.
fn find_projects(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        if !path.is_dir() || e.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        if MARKERS.iter().any(|m| path.join(m).exists()) {
            out.push(path);
        } else {
            find_projects(&path, depth + 1, out);
        }
    }
}

fn du_sizes(projects: &[PathBuf], root: &str) -> DirUsage {
    if projects.is_empty() {
        return DirUsage::new();
    }
    let out = Command::new("du")
        .args(["-s", "-k"])
        .args(projects.iter().map(|p| p.as_os_str()))
        .output();
    match out {
        Ok(o) => parse_du(&String::from_utf8_lossy(&o.stdout), root),
        Err(_) => DirUsage::new(),
    }
}

/// Rows look like `12345<TAB>/Users/me/Documents/Lhava/clockwork` in KB blocks;
/// paths are labelled relative to `root`.
fn parse_du(s: &str, root: &str) -> DirUsage {
    let root = format!("{}/", root.trim_end_matches('/'));
    s.lines()
        .filter_map(|l| {
            let (kb, path) = l.split_once('\t')?;
            let label = path.strip_prefix(&root).unwrap_or(path);
            Some((label.to_string(), kb.trim().parse::<u64>().ok()? * 1024))
        })
        .collect()
}

// ---------- rendering ----------

#[allow(clippy::too_many_arguments)]
fn draw(
    f: &mut Frame,
    settings: &MachineSettings,
    sys: &System,
    disks: &Disks,
    rates: &NetRates,
    dirs: &DirUsage,
    sessions: &Sessions,
    tick: usize,
) {
    let [body, bottom, footer] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(10),
        Constraint::Length(1),
    ])
    .areas(f.area());
    let [left, right] = Layout::horizontal([Constraint::Percentage(50); 2]).areas(body);
    let cores = sys.cpus().len() as u16;
    let [cpu, mem, memtop] = Layout::vertical([
        Constraint::Length(cores + 4),
        Constraint::Length(5),
        Constraint::Min(4),
    ])
    .areas(left);
    let [sess, net] = Layout::vertical([Constraint::Percentage(50); 2]).areas(right);
    let [storage, hogs, usage] = Layout::horizontal([Constraint::Ratio(1, 3); 3]).areas(bottom);
    let [hint, clock] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(21)]).areas(footer);

    draw_cpu(f, cpu, sys);
    draw_mem(f, mem, sys);
    draw_memtop(f, memtop, sys);
    draw_storage(f, storage, disks);
    draw_hogs(f, hogs, dirs, &settings.project_root);
    if sessions_configured(settings) {
        draw_sessions(f, sess, sessions);
    } else {
        draw_message(f, sess, " AGENT SESSIONS ", "no session logs configured");
    }
    draw_net(f, net, sys, rates, &settings.ai_process_keywords);
    draw_usage(f, usage);

    let awake = if *AWAKE.get().unwrap_or(&false) {
        format!(" · ☕ awake {}", dur(tick as u64 * FRAME_MS as u64 / 1000))
    } else {
        String::new()
    };
    f.render_widget(
        Line::from(format!(
            " q/esc quit · cpu+mem 1s · network 2s (nettop) · du 30m{awake} "
        ))
        .dark_gray(),
        hint,
    );
    f.render_widget(
        Line::from(format!("{} {} ", bounce(tick), now_local()))
            .cyan()
            .right_aligned(),
        clock,
    );
}

/// Plan usage, as cached by the statusline.
fn draw_usage(f: &mut Frame, area: Rect) {
    let usage = cached_usage();
    let age = usage.as_ref().map_or(0, |usage| epoch() - usage.epoch);
    let title = if age > 300 {
        format!(" AGENT USAGE  (stale {}m) ", age / 60)
    } else {
        " AGENT USAGE ".to_string()
    };
    let Some(usage) = usage else {
        let why = if Path::new(&usage_path()).exists() {
            "usage row unreadable - statusline format changed?"
        } else {
            "no usage cached - needs the statusline in a live session"
        };
        draw_message(f, area, &title, why);
        return;
    };
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(area);
    f.render_widget(block, area);

    let [five_hour, seven_day, _, pace] = Layout::vertical([Constraint::Length(1); 4]).areas(inner);
    f.render_widget(window_gauge("5h", &usage.five_hour), five_hour);
    f.render_widget(window_gauge("7d", &usage.seven_day), seven_day);

    let Some(pace_percent) = usage.pace else {
        f.render_widget(Paragraph::new("pace --"), pace);
        return;
    };
    // Ahead of the even-burn line is slack, behind it is a bonfire.
    let (mood, color) = match pace_percent {
        p if p >= 5 => ("\u{1f634} coasting", Color::Green),
        p if p > -5 => ("\u{1f44c} on pace", Color::Green),
        p if p > -15 => ("\u{1f525} burning fast", Color::Yellow),
        _ => ("\u{1f525}\u{1f525} torching it", Color::Red),
    };
    f.render_widget(
        Paragraph::new(Line::from(vec![
            Span::raw("pace "),
            Span::styled(format!("{pace_percent:+}%"), Style::default().fg(color)),
            Span::raw(format!("  {mood}")),
        ])),
        pace,
    );
}

fn window_gauge<'a>(name: &str, window: &Window) -> Gauge<'a> {
    let Some(percent) = window.percent else {
        return gauge(0.0, &format!("{name}  --"));
    };
    let reset = window
        .reset
        .as_ref()
        .map_or(String::new(), |reset| format!("   \u{21ba}{reset}"));
    gauge(percent, &format!("{name}  {percent:.0}%{reset}"))
}

fn draw_message(f: &mut Frame, area: Rect, title: &str, message: &str) {
    f.render_widget(
        Paragraph::new(message.to_string().dark_gray()).block(
            Block::default()
                .borders(Borders::ALL)
                .title(title.to_string()),
        ),
        area,
    );
}

fn draw_cpu(f: &mut Frame, area: Rect, sys: &System) {
    let block = Block::default().borders(Borders::ALL).title(" CPU ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [total, per_core] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);

    let g = sys.global_cpu_usage();
    f.render_widget(gauge(g, &format!("{g:5.1}% total")), total);

    let lines: Vec<Line> = sys
        .cpus()
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let u = c.cpu_usage();
            Line::from(vec![
                Span::raw(format!("{i:>3} ")),
                Span::styled(bar(u, 20), Style::default().fg(load_color(u))),
                Span::raw(format!(" {u:5.1}%")),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), per_core);
}

fn draw_mem(f: &mut Frame, area: Rect, sys: &System) {
    let block = Block::default().borders(Borders::ALL).title(" MEMORY ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [ram, swap] = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).areas(inner);

    let used = pct(sys.used_memory(), sys.total_memory());
    f.render_widget(
        gauge(
            used,
            &format!(
                "RAM  {} / {}",
                bytes(sys.used_memory()),
                bytes(sys.total_memory())
            ),
        ),
        ram,
    );
    let spct = pct(sys.used_swap(), sys.total_swap());
    f.render_widget(
        gauge(
            spct,
            &format!(
                "SWAP {} / {}",
                bytes(sys.used_swap()),
                bytes(sys.total_swap())
            ),
        ),
        swap,
    );
}

// ponytail: per-process RSS summed by name, so shared pages are double counted. Good
// enough to answer "who is eating the RAM"; use `footprint`/vmmap for exact numbers.
fn draw_memtop(f: &mut Frame, area: Rect, sys: &System) {
    let total = sys.total_memory();
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" MEMORY BY PROCESS  (of {}) ", bytes(total)));
    let inner = block.inner(area);
    f.render_widget(block, area);

    let mut by_name: HashMap<String, u64> = HashMap::new();
    for p in sys.processes().values() {
        *by_name.entry(name_of(p)).or_default() += p.memory();
    }
    let mut top: Vec<_> = by_name.into_iter().collect();
    top.sort_by_key(|(_, m)| std::cmp::Reverse(*m));

    let lines: Vec<Line> = top
        .iter()
        .take(inner.height as usize)
        .map(|(n, m)| {
            let p = pct(*m, total);
            Line::from(vec![
                Span::raw(format!("{n:<20.20} ")),
                Span::styled(bar(p * 3.0, 12), Style::default().fg(load_color(p * 3.0))),
                Span::raw(format!(" {:>8} {p:4.1}%", bytes(*m))),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_hogs(f: &mut Frame, area: Rect, dirs: &DirUsage, project_root: &str) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" DISK BY PROJECT  (~/{project_root}) "));
    let inner = block.inner(area);
    f.render_widget(block, area);
    let Some((_, biggest)) = dirs.first() else {
        f.render_widget(Paragraph::new("scanning\u{2026}".dark_gray()), inner);
        return;
    };
    let lines: Vec<Line> = dirs
        .iter()
        .take(inner.height as usize)
        .map(|(n, b)| {
            Line::from(vec![
                Span::raw(format!("{n:<20.20} ")),
                Span::styled(bar(pct(*b, *biggest), 12), Style::default().fg(Color::Blue)),
                Span::raw(format!(" {:>8}", bytes(*b))),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), inner);
}

fn draw_storage(f: &mut Frame, area: Rect, disks: &Disks) {
    let block = Block::default().borders(Borders::ALL).title(" STORAGE ");
    let inner = block.inner(area);
    f.render_widget(block, area);

    let mut seen = Vec::new();
    let mut y = inner.y;
    for d in disks.list() {
        if d.total_space() == 0 || seen.contains(&d.mount_point().to_owned()) || y >= inner.bottom()
        {
            continue;
        }
        seen.push(d.mount_point().to_owned());
        let used = d.total_space().saturating_sub(d.available_space());
        let label = format!(
            "{:<22} {} / {}",
            d.mount_point()
                .display()
                .to_string()
                .chars()
                .take(22)
                .collect::<String>(),
            bytes(used),
            bytes(d.total_space())
        );
        f.render_widget(
            gauge(pct(used, d.total_space()), &label),
            Rect::new(inner.x, y, inner.width, 1),
        );
        y += 1;
    }
}

fn draw_sessions(f: &mut Frame, area: Rect, sessions: &Sessions) {
    let rows = sessions.iter().map(|s| {
        Row::new(vec![
            Cell::from(s.cwd.rsplit('/').next().unwrap_or("?").to_string()).magenta(),
            Cell::from(ktok(s.tokens)),
            Cell::from(dur(s.age as u64)),
            Cell::from(s.label.clone()),
        ])
    });
    let title = format!(" AGENT SESSIONS  {} active (30m) ", sessions.len());
    f.render_widget(
        Table::new(
            rows,
            [
                Constraint::Length(16),
                Constraint::Length(6),
                Constraint::Length(5),
                Constraint::Min(10),
            ],
        )
        .header(
            Row::new(["WHERE", "CTX", "AGE", "WORKING ON"]).style(
                Style::default()
                    .add_modifier(Modifier::BOLD)
                    .fg(Color::Cyan),
            ),
        )
        .block(Block::default().borders(Borders::ALL).title(title)),
        area,
    );
}

fn draw_net(f: &mut Frame, area: Rect, sys: &System, rates: &NetRates, ai_keywords: &[String]) {
    let mut procs: Vec<_> = sys
        .processes()
        .values()
        .map(|p| (p, rate_of(rates, p.pid())))
        .filter(|(_, (i, o))| i + o > 512.0)
        .collect();
    procs.sort_by(|a, b| (b.1.0 + b.1.1).total_cmp(&(a.1.0 + a.1.1)));

    let (ti, to) = rates
        .values()
        .fold((0.0, 0.0), |a, r| (a.0 + r.0, a.1 + r.1));
    let title = format!(" NETWORK  ↓{}  ↑{} ", rate(ti), rate(to));

    let rows = procs.iter().map(|(p, (i, o))| {
        let name = Cell::from(name_of(p));
        Row::new(vec![
            if is_ai(p, ai_keywords) {
                name.magenta()
            } else {
                name
            },
            Cell::from(p.pid().to_string()),
            Cell::from(format!("{:.1}", p.cpu_usage())),
            Cell::from(bytes(p.memory())),
            Cell::from(rate(*i)),
            Cell::from(rate(*o)),
        ])
    });
    f.render_widget(proc_table(rows, &title), area);
}

fn proc_table<'a>(rows: impl IntoIterator<Item = Row<'a>>, title: &'a str) -> Table<'a> {
    Table::new(
        rows,
        [
            Constraint::Min(10),
            Constraint::Length(7),
            Constraint::Length(6),
            Constraint::Length(9),
            Constraint::Length(11),
            Constraint::Length(11),
        ],
    )
    .header(
        Row::new(["PROCESS", "PID", "CPU%", "MEM", "NET IN", "NET OUT"]).style(
            Style::default()
                .add_modifier(Modifier::BOLD)
                .fg(Color::Cyan),
        ),
    )
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(title.to_string()),
    )
}

// ---------- helpers ----------

fn is_ai(p: &sysinfo::Process, ai_keywords: &[String]) -> bool {
    let name = p.name().to_string_lossy().to_lowercase();
    let mut hay = name.clone();
    if let Some(e) = p.exe() {
        hay.push_str(&e.to_string_lossy().to_lowercase());
    }
    // argv only for interpreters/launchers, else every shell run from an AI dir matches
    if INTERPRETERS
        .iter()
        .any(|interpreter| name.contains(interpreter))
    {
        for a in p.cmd().iter().take(6) {
            hay.push_str(&a.to_string_lossy().to_lowercase());
        }
    }
    BUILT_IN_AI_KEYWORDS
        .iter()
        .any(|keyword| hay.contains(keyword))
        || ai_keywords
            .iter()
            .any(|keyword| hay.contains(keyword.as_str()))
}

fn name_of(p: &sysinfo::Process) -> String {
    p.name().to_string_lossy().chars().take(24).collect()
}

fn rate_of(rates: &NetRates, pid: Pid) -> (f64, f64) {
    rates.get(&(pid.as_u32())).copied().unwrap_or((0.0, 0.0))
}

fn gauge<'a>(pct: f32, label: &str) -> Gauge<'a> {
    Gauge::default()
        .gauge_style(Style::default().fg(load_color(pct)))
        .ratio((pct as f64 / 100.0).clamp(0.0, 1.0))
        .label(label.to_string())
}

fn load_color(pct: f32) -> Color {
    match pct {
        p if p < 60.0 => Color::Green,
        p if p < 85.0 => Color::Yellow,
        _ => Color::Red,
    }
}

fn bar(pct: f32, width: usize) -> String {
    let filled = ((pct / 100.0 * width as f32).round() as usize).min(width);
    format!("{}{}", "█".repeat(filled), "·".repeat(width - filled))
}

fn pct(used: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        used as f32 / total as f32 * 100.0
    }
}

/// Ball bouncing across a `TRACK`-wide track, one cell per frame.
fn bounce(tick: usize) -> String {
    let span = TRACK * 2 - 2;
    let i = tick % span;
    let pos = if i < TRACK { i } else { span - i };
    format!("[{}●{}]", " ".repeat(pos), " ".repeat(TRACK - 1 - pos))
}

/// One plan window; a blank cache field reads as missing.
#[derive(Clone, Debug, PartialEq)]
struct Window {
    percent: Option<f32>,
    reset: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Usage {
    epoch: i64,
    five_hour: Window,
    seven_day: Window,
    pace: Option<i32>,
}

/// The statusline rewrites the row on its own schedule, so poll every 10s and keep the
/// last good row until a new one parses.
fn cached_usage() -> Option<Usage> {
    static LAST: Mutex<(i64, Option<Usage>)> = Mutex::new((0, None));
    let now = epoch();
    let mut last = lock(&LAST);
    if now - last.0 >= 10 {
        last.0 = now;
        if let Some(usage) = std::fs::read_to_string(usage_path())
            .ok()
            .as_deref()
            .and_then(parse_usage)
        {
            last.1 = Some(usage);
        }
    }
    last.1.clone()
}

fn usage_path() -> String {
    home_path("context/cache/usage.txt")
}

/// One row written by the statusline:
/// `<epoch>\t<5h %>\t<5h reset>\t<7d %>\t<7d reset>\t<pace>`. Only the line end is
/// trimmed - trailing tabs are blank fields, not whitespace.
fn parse_usage(raw: &str) -> Option<Usage> {
    let fields: Vec<&str> = raw.trim_end_matches(['\n', '\r']).split('\t').collect();
    let [
        epoch,
        five_percent,
        five_reset,
        seven_percent,
        seven_reset,
        pace,
        ..,
    ] = fields.as_slice()
    else {
        return None;
    };
    Some(Usage {
        epoch: epoch.parse().ok()?,
        five_hour: Window {
            percent: optional_field(five_percent),
            reset: optional_field(five_reset),
        },
        seven_day: Window {
            percent: optional_field(seven_percent),
            reset: optional_field(seven_reset),
        },
        pace: optional_field(pace),
    })
}

/// Blank or unparseable reads as missing, so one bad field greys out one gauge, not the panel.
fn optional_field<T: std::str::FromStr>(field: &str) -> Option<T> {
    Some(field.trim()).filter(|trimmed| !trimmed.is_empty())?.parse().ok()
}

fn epoch() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_local() -> String {
    clock_str(epoch() + tz_offset())
}

fn clock_str(secs: i64) -> String {
    let s = secs.rem_euclid(86_400);
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

/// Local UTC offset, read once at startup (a DST flip mid-session is not tracked).
fn tz_offset() -> i64 {
    static OFF: OnceLock<i64> = OnceLock::new();
    *OFF.get_or_init(|| {
        Command::new("date")
            .arg("+%z")
            .output()
            .ok()
            .and_then(|o| parse_tz(String::from_utf8_lossy(&o.stdout).trim()))
            .unwrap_or(0)
    })
}

/// `-0500` -> -18000
fn parse_tz(s: &str) -> Option<i64> {
    let (sign, hm) = s.split_at(s.len().checked_sub(4)?);
    let secs = hm.get(..2)?.parse::<i64>().ok()? * 3600 + hm.get(2..4)?.parse::<i64>().ok()? * 60;
    Some(if sign.starts_with('-') { -secs } else { secs })
}

/// 149032 -> `149k`
fn ktok(n: u64) -> String {
    if n >= 1000 {
        format!("{}k", n / 1000)
    } else {
        n.to_string()
    }
}

/// `93s` / `12m` / `1h23m` / `2d4h`
fn dur(secs: u64) -> String {
    match (secs / 86400, secs / 3600 % 24, secs / 60 % 60) {
        (0, 0, 0) => format!("{secs}s"),
        (0, 0, m) => format!("{m}m"),
        (0, h, m) => format!("{h}h{m:02}m"),
        (d, h, _) => format!("{d}d{h}h"),
    }
}

fn bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b}B")
    } else {
        format!("{v:.1}{}", U[i])
    }
}

fn rate(bps: f64) -> String {
    if bps < 1.0 {
        "-".into()
    } else {
        format!("{}/s", bytes(bps as u64))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn parses_nettop_and_skips_header_and_junk() {
        let sample = ",bytes_in,bytes_out,\nGoogle Chrome H.1804,34156099,1198683,\nbogus line\n";
        let rates = parse_nettop(sample);
        assert_eq!(rates.len(), 1);
        assert_eq!(rates.get(&1804), Some(&(34156099, 1198683)));
    }

    #[test]
    fn parses_du_relative_to_root() {
        let rows = parse_du(
            "48\t/home/me/Tickets/Babylon\n4096\t/home/me/clockwork\nbogus\n",
            "/home/me",
        );
        assert_eq!(
            rows,
            vec![
                ("Tickets/Babylon".to_string(), 48 * 1024),
                ("clockwork".to_string(), 4096 * 1024),
            ]
        );
    }

    #[test]
    fn parses_timezone_offset() {
        assert_eq!(parse_tz("-0530"), Some(-19_800));
        assert_eq!(parse_tz("+0200"), Some(7_200));
        assert_eq!(parse_tz("nope"), None);
    }

    #[test]
    fn clock_wraps_past_midnight() {
        assert_eq!(clock_str(0), "00:00:00");
        assert_eq!(clock_str(-1), "23:59:59");
        assert_eq!(clock_str(86_399 + 86_400), "23:59:59");
    }

    #[test]
    fn ball_bounces() {
        assert_eq!(bounce(0), "[●       ]");
        assert_eq!(bounce(7), "[       ●]");
        assert_eq!(bounce(13), "[ ●      ]");
        assert_eq!(bounce(14), bounce(0));
        assert!((0..40).all(|tick| bounce(tick).chars().count() == TRACK + 2));
    }

    #[test]
    fn finds_projects_but_not_their_insides() -> TestResult {
        let root =
            std::env::temp_dir().join(format!("monitor-project-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("Tickets/Babylon/docs"))?;
        std::fs::create_dir_all(root.join("Tickets/Babylon/context"))?;
        std::fs::create_dir_all(root.join("Notes/system-tui/.git"))?;
        std::fs::create_dir_all(root.join("Notes/empty-container/sub"))?;
        std::fs::create_dir_all(root.join("Notes/agent-notes"))?;
        std::fs::write(root.join("Notes/agent-notes/AGENTS.md"), "")?;
        std::fs::create_dir_all(root.join(".hidden/.git"))?;

        let mut found = Vec::new();
        find_projects(&root, 0, &mut found);
        let mut labels = found
            .iter()
            .map(|path| {
                path.strip_prefix(&root)
                    .map(|relative| relative.display().to_string())
            })
            .collect::<Result<Vec<String>, _>>()?;
        labels.sort();
        std::fs::remove_dir_all(&root)?;
        assert_eq!(
            labels,
            ["Notes/agent-notes", "Notes/system-tui", "Tickets/Babylon"]
        );
        Ok(())
    }

    #[test]
    fn usage_row_with_six_fields_parses() {
        let usage = parse_usage("100\t27\t1h31m\t18\t6d5h\t-7\n");
        assert_eq!(
            usage,
            Some(Usage {
                epoch: 100,
                five_hour: Window {
                    percent: Some(27.0),
                    reset: Some("1h31m".to_string())
                },
                seven_day: Window {
                    percent: Some(18.0),
                    reset: Some("6d5h".to_string())
                },
                pace: Some(-7),
            })
        );
    }

    #[test]
    fn usage_row_blank_fields_read_as_missing() {
        let usage = parse_usage("100\t\t\t18\t6d5h\t\n");
        assert_eq!(
            usage,
            Some(Usage {
                epoch: 100,
                five_hour: Window {
                    percent: None,
                    reset: None
                },
                seven_day: Window {
                    percent: Some(18.0),
                    reset: Some("6d5h".to_string())
                },
                pace: None,
            })
        );
    }

    #[test]
    fn usage_row_short_or_bad_epoch_rejected() {
        assert_eq!(parse_usage("100\t27\t1h31m\n"), None);
        assert_eq!(parse_usage("soon\t27\t1h31m\t18\t6d5h\t-7\n"), None);
        assert_eq!(parse_usage("\t27\t1h31m\t18\t6d5h\t-7\n"), None);
    }

    #[test]
    fn machine_settings_read_quoted_lines_only() {
        let settings = parse_machine_settings(
            "# a comment\nPROJECT_ROOT='src'\nSESSION_LOGS_GLOB=\".claude/projects/*/*.jsonl\"\nAGENT_COMMAND=(claude)\n# AI_PROCESS_KEYWORDS='nope'\nBARE=value\n",
        );
        assert_eq!(
            settings.get("PROJECT_ROOT").map(String::as_str),
            Some("src")
        );
        assert_eq!(
            settings.get("SESSION_LOGS_GLOB").map(String::as_str),
            Some(".claude/projects/*/*.jsonl")
        );
        assert_eq!(settings.get("AGENT_COMMAND"), None);
        assert_eq!(settings.get("AI_PROCESS_KEYWORDS"), None);
        assert_eq!(settings.get("BARE"), None);
        assert_eq!(setting_or(&settings, "PROJECT_ROOT", "code"), "src");
        assert_eq!(setting_or(&settings, "MISSING", "code"), "code");
    }

    #[test]
    fn session_rows_drop_short_and_unparseable() {
        let sessions = parse_sessions(
            "90\t149032\t/a/system-tui\tadd a clock\nshort\nlate\t5\t/a/b\tlabel\n30\tmany\t/a/b\tlabel\n10\t5\t/a/fresh\t\n",
        );
        let summary: Vec<(i64, u64, &str, &str)> = sessions
            .iter()
            .map(|session| {
                (
                    session.age,
                    session.tokens,
                    session.cwd.as_str(),
                    session.label.as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (10, 5, "/a/fresh", ""),
                (90, 149_032, "/a/system-tui", "add a clock")
            ]
        );
    }

    #[test]
    fn formats_bytes_rates_durations_and_tokens() {
        assert_eq!([bytes(512), bytes(2048)], ["512B", "2.0K"]);
        assert_eq!(rate(0.4), "-");
        assert_eq!(bar(50.0, 4), "██··");
        assert_eq!(pct(1, 4), 25.0);
        assert_eq!(
            [dur(9), dur(600), dur(4980), dur(180_000)],
            ["9s", "10m", "1h23m", "2d2h"]
        );
        assert_eq!([ktok(999), ktok(149_032)], ["999", "149k"]);
    }
}
