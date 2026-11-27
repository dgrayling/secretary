#!/bin/sh
# Installs secretary-sync, which uploads this computer's Claude Code chats to __SERVER__ every 15 minutes.
# Uninstall: run this script with "uninstall" as its argument.
set -eu
SERVER='__SERVER__'
CONF="$HOME/.config/secretary-sync"
BIN="$HOME/.local/bin/secretary-sync"
LABEL=com.secretary.sync
PLIST="$HOME/Library/LaunchAgents/$LABEL.plist"
UNITS="$HOME/.config/systemd/user"

if [ "${1:-}" = uninstall ]; then
    case "$(uname -s)" in
    Darwin) launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true; rm -f "$PLIST" ;;
    *)
        systemctl --user disable --now secretary-sync.timer 2>/dev/null || true
        rm -f "$UNITS/secretary-sync.service" "$UNITS/secretary-sync.timer"
        (crontab -l 2>/dev/null | grep -v secretary-sync) | crontab - 2>/dev/null || true ;;
    esac
    rm -f "$BIN"
    echo "secretary-sync removed (settings kept in $CONF)"
    exit 0
fi

command -v curl > /dev/null || { echo "curl is required" >&2; exit 1; }
mkdir -p "$CONF" "$HOME/.local/bin"

cat > "$CONF/ca.pem" <<'PEM'
__CA__
PEM

cat > "$BIN" <<'SYNC'
__SYNC__
SYNC
chmod +x "$BIN"

# Let the timer find `claude` and `secretary` (for summaries) even though it doesn't run a login shell.
P="$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
for tool in claude secretary; do
    d="$(dirname "$(command -v "$tool" 2>/dev/null || echo /usr/bin/x)")"
    case ":$P:" in *":$d:"*) ;; *) P="$d:$P" ;; esac
done

case "$(uname -s)" in
Darwin)
    mkdir -p "$HOME/Library/LaunchAgents" "$HOME/Library/Logs"
    cat > "$PLIST" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key><array><string>$BIN</string></array>
  <key>EnvironmentVariables</key><dict><key>PATH</key><string>$P</string></dict>
  <key>StartInterval</key><integer>900</integer>
  <key>RunAtLoad</key><true/>
  <key>StandardOutPath</key><string>$HOME/Library/Logs/secretary-sync.log</string>
  <key>StandardErrorPath</key><string>$HOME/Library/Logs/secretary-sync.log</string>
</dict></plist>
EOF
    launchctl bootout "gui/$(id -u)/$LABEL" 2>/dev/null || true
    launchctl bootstrap "gui/$(id -u)" "$PLIST"
    echo "Installed. It runs every 15 minutes; log: ~/Library/Logs/secretary-sync.log"
    ;;
*)
    if command -v systemctl > /dev/null && systemctl --user show-environment > /dev/null 2>&1; then
        mkdir -p "$UNITS"
        printf '[Unit]\nDescription=Upload Claude Code chats to secretary\n\n[Service]\nType=oneshot\nEnvironment=PATH=%s\nExecStart=%s\n' "$P" "$BIN" > "$UNITS/secretary-sync.service"
        printf '[Unit]\nDescription=Run secretary-sync every 15 minutes\n\n[Timer]\nOnBootSec=2min\nOnUnitActiveSec=15min\n\n[Install]\nWantedBy=timers.target\n' > "$UNITS/secretary-sync.timer"
        systemctl --user daemon-reload
        systemctl --user enable --now secretary-sync.timer
        echo "Installed. It runs every 15 minutes; log: journalctl --user -u secretary-sync"
    else
        (crontab -l 2>/dev/null | grep -v secretary-sync; echo "*/15 * * * * PATH=$P $BIN >> $CONF/sync.log 2>&1") | crontab -
        echo "Installed in crontab. It runs every 15 minutes; log: $CONF/sync.log"
    fi
    echo "Running the first upload now…"
    "$BIN" || true
    ;;
esac
