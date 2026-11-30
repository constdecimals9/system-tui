# system-tui

> Spec: `~/context/harness/tools/system-tui/README.md`. Install, Check and Uninstall live there; [INSTALL.md](INSTALL.md) is the short version.

`monitor` (symlinked as `system-tui`) is a ratatui system dashboard: CPU (global + per-core), RAM/swap, memory by process, disks, disk usage by project, agent sessions (context size + what each is working on), per-process network (via `nettop`), agent plan usage and a clock. It keeps the Mac awake while it runs (`caffeinate -dimsu -w <pid>`). `q`/`esc` quits.

Machine settings come from `~/context/machine.env`: `SESSION_LOGS_GLOB` (session logs under `$HOME`), `AI_PROCESS_KEYWORDS` (extra AI process names, shown magenta in NETWORK) and `PROJECT_ROOT` (the tree DISK BY PROJECT scans, default `code`).

Sessions: every log matching `SESSION_LOGS_GLOB` touched in the last 30 min, read every 15s by the embedded `SESSION_READER_PY` (Claude Code's JSONL format). Projects: folders under `~/$PROJECT_ROOT` holding `.git`, `context`, `docs` or `AGENTS.md`, sized by `du -sk` every 30 min. Usage: `~/context/cache/usage.txt`, written by the harness statusline - one tab-separated row `epoch, 5h %, 5h reset, 7d %, 7d reset, pace`, blank fields read as missing.

The old `statusline/` script here is superseded by `~/context/harness/tools/statusline/`.
