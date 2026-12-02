#!/usr/bin/env bash
# smoke_kwin.sh — prova end-to-end in un KWin virtuale, isolata dalla sessione dell'utente.
# Richiede kwin_wayland e dbus-daemon.

set -Eeuo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cargo build --release --locked --manifest-path "${ROOT}/Cargo.toml" \
    --target-dir "${ROOT}/target" \
    -p ms-wayland --bin magicscribe --example fake_input
APP="${ROOT}/target/release/magicscribe"
DRIVER="${ROOT}/target/release/examples/fake_input"

WORK="$(mktemp -d)"
RUNTIME="$(mktemp -d "${XDG_RUNTIME_DIR:?}/magicscribe-smoke.XXXXXX")"
PIDS=()
cleanup() {
    for pid in "${PIDS[@]}"; do
        kill "${pid}" 2>/dev/null || true
    done
    wait 2>/dev/null || true
    rm -rf -- "${WORK:?}" "${RUNTIME:?}"
}
trap cleanup EXIT

fail() {
    echo "FALLITO: $*" >&2
    tail -n 20 "${WORK}/app.log" >&2 || true
    exit 1
}
ok() { echo "ok: $*"; }

export XDG_RUNTIME_DIR="${RUNTIME}" DBUS_SESSION_BUS_ADDRESS="unix:path=${RUNTIME}/bus"
export XDG_CONFIG_HOME="${WORK}/config" XDG_STATE_HOME="${WORK}/state"
export XDG_DATA_HOME="${WORK}/data" XDG_CACHE_HOME="${WORK}/cache"
export XDG_SESSION_TYPE=wayland KWIN_WAYLAND_NO_PERMISSION_CHECKS=1
unset DISPLAY WAYLAND_DISPLAY

# Nessun servizio attivabile: portale e tray mancano di proposito.
cat > "${WORK}/bus.conf" << EOF
<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN"
 "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig><type>session</type><listen>${DBUS_SESSION_BUS_ADDRESS}</listen><auth>EXTERNAL</auth>
<policy context="default"><allow send_destination="*" eavesdrop="true"/>
<allow eavesdrop="true"/><allow own="*"/></policy></busconfig>
EOF
dbus-daemon --config-file="${WORK}/bus.conf" --nofork > "${WORK}/dbus.log" 2>&1 &
PIDS+=($!)
sleep 0.5
kwin_wayland --virtual --socket smoke-0 --width 1920 --height 1080 \
    --no-lockscreen --no-global-shortcuts > "${WORK}/kwin.log" 2>&1 &
KWIN=$!
PIDS+=("${KWIN}")
for _ in {1..50}; do
    [[ -S "${RUNTIME}/smoke-0" ]] && break
    sleep 0.2
done
[[ -S "${RUNTIME}/smoke-0" ]] || fail "KWin non si è avviato"
export WAYLAND_DISPLAY=smoke-0
sleep 1

start_app() {
    "${APP}" > "${WORK}/app.log" 2>&1 &
    APP_PID=$!
    PIDS+=("${APP_PID}")
    sleep 2
}
expect_exit() {
    local code=0
    wait "${APP_PID}" || code=$?
    [[ "${code}" == "$1" ]] || fail "$2: codice ${code}"
    ok "$2"
}

start_app
kill -0 "${APP_PID}" || fail "l'app non resta in esecuzione"
ok "avvio"

# Attiva il disegno dalla barra, poi 2500 punti a 500 Hz: senza il controllo dei frame l'app
# superava 1 GB e veniva disconnessa dal compositor.
peak_kb() { awk '/^VmHWM/ {print $2}' "/proc/${APP_PID}/status"; }
idle_kb="$(peak_kb)"
"${DRIVER}" << 'EOF'
move 72 111
sleep 400
press
release
sleep 300
move 300 300
sleep 400
press
sleep 50
stroke 300 300 1800 800 2500 2000
release
sleep 500
EOF
kill -0 "${APP_PID}" || fail "l'app è terminata durante un tratto lungo"
rss_kb="$(peak_kb)"
((rss_kb < 150000)) || fail "picco di memoria ${rss_kb} kB"
# Un monitor 1920x1080 con inchiostro occupa almeno un buffer da 8 MB.
((rss_kb - idle_kb > 8000)) || fail "il tratto non è stato disegnato"
ok "tratto lungo (picco ${rss_kb} kB)"

"${APP}" > /dev/null 2>&1 || fail "il secondo avvio non esce con 0"
sleep 0.3
kill -0 "${APP_PID}" || fail "il secondo avvio ha chiuso il primo"
grep -q "Richiamato da un altro avvio" "${XDG_STATE_HOME}/magicscribe/magicscribe.log" \
    || fail "il secondo avvio non ha richiamato il primo"
ok "istanza singola"

kill -TERM "${APP_PID}"
expect_exit 0 "chiusura ordinata con SIGTERM"

start_app
kill -KILL "${KWIN}"
expect_exit 1 "perdita del compositor segnalata"
