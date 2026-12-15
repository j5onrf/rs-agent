#!/usr/bin/env bash
set -euo pipefail

PLUGIN_DIR="$HOME/.config/rs-agent/plugins/railbot"
ICON_SRC="$PLUGIN_DIR/../../assets/railbot.svg"
[ -f "$ICON_SRC" ] || ICON_SRC="$PLUGIN_DIR/../../assets/rs-rail.svg"

DESKTOP_DIR="$HOME/.local/share/applications"
ICON_DIR="$HOME/.local/share/icons/hicolor/scalable/apps"
mkdir -p "$DESKTOP_DIR" "$ICON_DIR"
rm -f "$DESKTOP_DIR/rs-rail.desktop"

if [ ! -f "$DESKTOP_DIR/railbot.desktop" ] || ! grep -q "$PLUGIN_DIR" "$DESKTOP_DIR/railbot.desktop" 2>/dev/null; then
    cat <<DESKTOP > "$DESKTOP_DIR/railbot.desktop"
[Desktop Entry]
Version=1.0
Type=Application
Name=RailBot
GenericName=AI Agent Surface
Comment=Native Rust web and desktop surface for rs-agent
Exec=$PLUGIN_DIR/launch.sh
Icon=$ICON_SRC
Terminal=false
StartupNotify=true
Categories=Development;IDE;Utility;
Keywords=ai;agent;llm;rust;rs-agent;railbot;
DESKTOP
    [ -f "$ICON_SRC" ] && ln -sf "$ICON_SRC" "$ICON_DIR/railbot.svg"
    update-desktop-database "$DESKTOP_DIR" >/dev/null 2>&1 || true
fi

BIN="$PLUGIN_DIR/target/release/railbot"
PORT="${RAILBOT_PORT:-${RS_RAIL_PORT:-24243}}"
MODE="app"
TARGET_PATH="$PWD"

for arg in "$@"; do
    case "$arg" in
        web|--web) MODE="web" ;;
        *) [ -d "$arg" ] && TARGET_PATH="$arg" ;;
    esac
done

if [ ! -f "$BIN" ]; then
    cargo build --release --manifest-path "$PLUGIN_DIR/Cargo.toml"
fi

LOG_FILE="${XDG_RUNTIME_DIR:-/tmp}/railbot-$(id -u).log"
if ! curl -sf --noproxy '*' "http://127.0.0.1:$PORT/api/health" >/dev/null 2>&1; then
    SRV_PID=""
    if command -v systemd-run >/dev/null 2>&1 && [ -n "${XDG_RUNTIME_DIR:-}" ] \
        && systemd-run --user --quiet --collect sh -c 'exec "$1" >"$2" 2>&1 </dev/null' _ "$BIN" "$LOG_FILE"; then
        :
    else
        nohup setsid "$BIN" >"$LOG_FILE" 2>&1 </dev/null &
        SRV_PID=$!
        disown "$SRV_PID" 2>/dev/null || true
    fi
    ready=0
    for _ in $(seq 1 100); do
        if curl -sf --noproxy '*' "http://127.0.0.1:$PORT/api/health" >/dev/null 2>&1; then
            ready=1
            break
        fi
        if [ -n "$SRV_PID" ]; then
            kill -0 "$SRV_PID" 2>/dev/null || break
        fi
        sleep 0.05
    done
    if [ "$ready" -ne 1 ]; then
        tail -n 20 "$LOG_FILE" >&2 || true
        exit 1
    fi
fi

PROJ=""
case "$TARGET_PATH" in
    "$HOME/.config/rs-agent/projects/"*)
        PROJ="${TARGET_PATH#$HOME/.config/rs-agent/projects/}"
        PROJ="${PROJ%%/*}"
        ;;
esac

URL="http://127.0.0.1:$PORT/${PROJ:+?project=$PROJ}"

if [ "$MODE" = "app" ]; then
    if command -v omarchy-launch-webapp >/dev/null 2>&1; then
        nohup setsid omarchy-launch-webapp "$URL" >/dev/null 2>&1 </dev/null &
        disown -a 2>/dev/null || true
        exit 0
    fi
    launch_detached_gui() {
        if command -v uwsm >/dev/null 2>&1; then
            uwsm app -- "$@" >/dev/null 2>&1 </dev/null &
        elif command -v systemd-run >/dev/null 2>&1 && [ -n "${XDG_RUNTIME_DIR:-}" ]; then
            systemd-run --user --quiet --collect "$@" >/dev/null 2>&1 </dev/null || nohup setsid "$@" >/dev/null 2>&1 </dev/null &
        else
            nohup setsid "$@" >/dev/null 2>&1 </dev/null &
        fi
        disown -a 2>/dev/null || true
    }
    if command -v xdg-settings >/dev/null 2>&1; then
        DESKTOP=$(xdg-settings get default-web-browser 2>/dev/null || true)
        if [ -n "$DESKTOP" ]; then
            BIN_CMD=$(grep -hm1 '^Exec=' "$HOME/.local/share/applications/$DESKTOP" "/usr/share/applications/$DESKTOP" 2>/dev/null | head -n1 | sed 's/^Exec=//; s/ *%[a-zA-Z].*//; s/"//g' | awk '{print $1}' || true)
            case "${BIN_CMD##*/}" in
                *chrom*|*brave*|*vivaldi*|*edge*|*thorium*|*helium*|*opera*)
                    if command -v "$BIN_CMD" >/dev/null 2>&1; then
                        launch_detached_gui "$BIN_CMD" --app="$URL" --new-window
                        exit 0
                    fi
                    ;;
            esac
        fi
    fi
    for browser in chromium chromium-browser google-chrome google-chrome-stable brave brave-bin brave-browser brave-origin brave-origin-bin vivaldi vivaldi-stable microsoft-edge thorium-browser ungoogled-chromium; do
        if command -v "$browser" >/dev/null 2>&1; then
            launch_detached_gui "$browser" --app="$URL" --new-window
            exit 0
        fi
    done
fi

if command -v uwsm >/dev/null 2>&1 && command -v xdg-open >/dev/null 2>&1; then
    uwsm app -- xdg-open "$URL" >/dev/null 2>&1 </dev/null &
    disown -a 2>/dev/null || true
elif command -v systemd-run >/dev/null 2>&1 && [ -n "${XDG_RUNTIME_DIR:-}" ] && command -v xdg-open >/dev/null 2>&1; then
    systemd-run --user --quiet --collect xdg-open "$URL" >/dev/null 2>&1 </dev/null || nohup setsid xdg-open "$URL" >/dev/null 2>&1 </dev/null &
    disown -a 2>/dev/null || true
elif command -v xdg-open >/dev/null 2>&1; then
    nohup setsid xdg-open "$URL" >/dev/null 2>&1 </dev/null &
    disown -a 2>/dev/null || true
elif command -v open >/dev/null 2>&1; then
    open "$URL"
else
    echo "Open: $URL"
fi
