#!/bin/sh
# secretary-sync: uploads this computer's changed Claude Code transcripts to the secretary hub, and,
# if the secretary binary and Claude Code are installed here, refreshes and uploads project summaries.
# Settings can be overridden in ~/.config/secretary-sync/env (SERVER, SECRETARY_BIN, CLAUDE_PROJECTS_DIR).
set -u
SERVER='__SERVER__'
CONF="$HOME/.config/secretary-sync"
ROOT="${CLAUDE_PROJECTS_DIR:-$HOME/.claude/projects}"
SECRETARY_BIN="${SECRETARY_BIN:-}"
[ -f "$CONF/env" ] && . "$CONF/env"
HOST="$(hostname -s 2>/dev/null || hostname)"
HOST="$(printf %s "$HOST" | tr -c 'A-Za-z0-9._-' '-')"

up() {
    if [ -s "$CONF/ca.pem" ]; then
        curl -fsS --retry 2 --max-time 600 --cacert "$CONF/ca.pem" "$@"
    else
        curl -fsS --retry 2 --max-time 600 "$@"
    fi
}

[ -d "$ROOT" ] || { echo "no transcripts at $ROOT"; exit 0; }
cd "$ROOT" || exit 1

# Mark the start time first, so files that change during the upload are picked up next run.
touch "$CONF/last-sync.next"
if [ -f "$CONF/last-sync" ]; then
    find . -type f -name '*.jsonl' -newer "$CONF/last-sync" > "$CONF/pending"
else
    find . -type f -name '*.jsonl' > "$CONF/pending"
fi

fail=0
sent=0
while IFS= read -r f; do
    rel="${f#./}"
    case "$rel" in -private-*|*secretary-summarizer-workdir/*) continue ;; esac
    if up --data-binary "@$rel" -H 'Content-Type: application/octet-stream' \
        "$SERVER/api/upload/$HOST/$rel" > /dev/null; then
        sent=$((sent + 1))
    else
        echo "upload failed: $rel" >&2
        fail=1
    fi
done < "$CONF/pending"
[ "$fail" = 0 ] && mv -f "$CONF/last-sync.next" "$CONF/last-sync"
echo "$(date '+%F %T') uploaded $sent transcript file(s) from $HOST"

# Summaries need the project folders and a Claude login, so they are made here, not on the hub.
[ -n "$SECRETARY_BIN" ] || SECRETARY_BIN="$(command -v secretary || true)"
if [ -n "$SECRETARY_BIN" ] && command -v claude > /dev/null 2>&1; then
    "$SECRETARY_BIN" ingest > /dev/null
    "$SECRETARY_BIN" summarize --jobs 3 || echo "summarize failed" >&2
    "$SECRETARY_BIN" export-summaries |
        up -X POST -H 'Content-Type: application/json' --data-binary @- "$SERVER/api/summaries" &&
        echo "summaries uploaded"
    # Sort untyped projects into the types defined on the hub (does nothing if there are none to sort).
    if up "$SERVER/api/categorize" > "$CONF/categorize-in.json" &&
        "$SECRETARY_BIN" categorize < "$CONF/categorize-in.json" > "$CONF/categorize-out.json" &&
        [ -s "$CONF/categorize-out.json" ]; then
        up -X POST -H 'Content-Type: application/json' --data-binary "@$CONF/categorize-out.json" \
            "$SERVER/api/categorize" || echo "categorize upload failed" >&2
    fi
fi
[ "$fail" = 0 ]
