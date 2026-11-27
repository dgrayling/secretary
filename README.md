# secretary

Keeps a searchable SQLite database of all your Claude Code chats and uses Claude to tell you what
each project is for and where it stands. You can use it from the CLI, a local web dashboard, or as an
MCP server you query from inside Claude.

## Setup

```sh
cargo build --release
./target/release/secretary ingest        # import ~/.claude/projects/**/*.jsonl (incremental)
./target/release/secretary summarize     # summarize projects whose evidence has changed
./target/release/secretary hook-config   # prints the hook + MCP registration to automate it
```

The database lives in `~/Library/Application Support/secretary/secretary.db` (override with `SECRETARY_DB`).

## Commands

| Command | What it does |
|---|---|
| `status [project]` | All projects with state and purpose, or one project's full summary and recent sessions |
| `search <words…> [-p project] [--tools]` | Full-text search (FTS5, stemmed). Append `*` for a prefix match |
| `show <session-id-prefix> [--tools]` | Print a conversation |
| `summarize [project] [--force] [--jobs N]` | Refresh summaries. Skips a project if its inputs are unchanged |
| `categorize` | Reads the JSON from a hub's `/api/categorize` on stdin and prints a type for each project (used by secretary-sync) |
| `serve [--port 7777]` | Dashboard at http://127.0.0.1:7777. Re-ingests every 60s |
| `mcp` | MCP server on stdio: `list_projects`, `project_status`, `search_chats`, `get_session`, `refresh` |

## How summaries are made

For each project, secretary collects:

- the README/CLAUDE.md, manifests (Cargo.toml, package.json, …) and the top-level file list
- the last 15 commits and uncommitted changes
- the prompts and final reply from the last 5 sessions

It hashes that evidence and calls Claude only when the hash changes.

The backend is `claude -p` by default, which uses your Claude Code login. These runs happen in a
dedicated folder, so they are excluded from ingestion. Set `SECRETARY_BACKEND=api` and
`ANTHROPIC_API_KEY` to use the API instead. The model is set by `SECRETARY_MODEL` (default
`claude-sonnet-5-5`).

## What gets stored

Each content block becomes one row, with `kind` set to `prompt`, `response`, `tool_use` or
`tool_result`. Thinking blocks and `isMeta` records are dropped. Tool output is truncated to 4 KB and
tool input to 2 KB. Subagent transcripts are attached to their parent session as sidechain messages.
Sessions in `/private/tmp` scratch directories are skipped.

## Hub mode: one dashboard for several computers (e.g. on a Raspberry Pi)

Run the server with `SECRETARY_HUB_DIR` set and it accepts uploads from other computers:

```sh
SECRETARY_HUB_DIR=/var/lib/secretary/hosts SECRETARY_CA_FILE=/etc/secretary/ca.pem \
  secretary serve --host 127.0.0.1 --port 7777 --no-ingest     # behind an HTTPS proxy such as Caddy
```

- Transcripts are stored as `<hub>/<host>/<slug>/….jsonl` and ingested as they arrive.
- **Add a computer** (`/connect`) shows the one-line installer. Run `curl -fsSk https://pi.local/install.sh | sh`
  to install `~/.local/bin/secretary-sync`. It runs every 15 minutes under launchd on macOS, or under
  a systemd user timer or cron on Linux, and uploads changed transcripts. If `secretary` and `claude`
  are also installed on that computer (set `SECRETARY_BIN` in `~/.config/secretary-sync/env` if
  `secretary` isn't on PATH), it also runs `summarize` locally and uploads the results with
  `export-summaries`. Summaries need the project folders, so they are never made on the hub.
- **Project types** (`/types`) are stored on the hub. On each run, the same computers also fetch the
  untyped projects from `GET /api/categorize`, pipe them through `secretary categorize`, which asks
  `claude -p` to pick one of the types from each project's description, and POST the answers back.
  No API key is needed. Only untyped projects are touched. Choices made this way are marked *auto*,
  and a type chosen by hand is never overwritten. A project is looked at again when its summary
  changes or when the list of types changes. "Redo automatic sorting" clears every auto choice.
- **Tags** (`/tags`): define a tag type with a fixed list of options (e.g. *Status: Idea, In progress,
  Done*). Each project gets at most one option per tag type. Tags show on the project cards and can
  filter the home page together with the type chips. Tags are set by hand and are stored on the hub only.
- `SECRETARY_CA_FILE` is the public certificate of the CA that signed the proxy's certificate. It is
  bundled into the installer so uploads verify the server. `-k` is only used to fetch the installer.
- `SECRETARY_PASSWORD` turns on HTTP Basic auth. Without it, anyone who can reach the server can read
  every chat and upload to it.

Cross-compile for a 64-bit Pi with `cargo zigbuild --release --target aarch64-unknown-linux-gnu.2.36`.
