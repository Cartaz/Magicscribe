#!/usr/bin/env bash
# install.sh — build & installazione nativa Rust di MagicScribe per KDE/Wayland.

set -Eeuo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
APP_NAME="magicscribe"

CONFIG_HOME="${XDG_CONFIG_HOME:-$HOME/.config}"
STATE_HOME="${XDG_STATE_HOME:-$HOME/.local/state}"
DATA_HOME="${XDG_DATA_HOME:-$HOME/.local/share}"
BIN_DIR="${HOME}/.local/bin"

APP_CONFIG_DIR="${CONFIG_HOME}/${APP_NAME}"
APP_STATE_DIR="${STATE_HOME}/${APP_NAME}"
DESKTOP_FILE="${DATA_HOME}/applications/${APP_NAME}.desktop"
ICON_THEME_DIR="${DATA_HOME}/icons/hicolor"
BIN_DEST="${BIN_DIR}/${APP_NAME}"

export PATH="${HOME}/.cargo/bin:${PATH}"

echo "=== MagicScribe (Rust) — Installazione locale ==="

if ! command -v cargo >/dev/null 2>&1; then
    echo "ERRORE: toolchain Rust (cargo) non trovata." >&2
    exit 1
fi

# 1. Compilazione release
echo "[1/3] Compilazione binario --release..."
(cd "${SCRIPT_DIR}" && cargo build --release --locked -p ms-wayland --target-dir target)
BIN_SRC="${SCRIPT_DIR}/target/release/${APP_NAME}"
if [[ ! -x "${BIN_SRC}" ]]; then
    echo "ERRORE: binario release non trovato in ${BIN_SRC}" >&2
    exit 1
fi

# 2. Installazione binario e icona SVG
echo "[2/3] Installazione binario e integrazione desktop..."
mkdir -p "${BIN_DIR}" "${APP_CONFIG_DIR}" "${APP_STATE_DIR}"
install -m 0755 "${BIN_SRC}" "${BIN_DEST}"

SVG_SRC="${SCRIPT_DIR}/assets/icons/magicscribe.svg"
if [[ ! -f "${SVG_SRC}" ]]; then
    echo "ERRORE: icona canonica non trovata: ${SVG_SRC}" >&2
    exit 1
fi
mkdir -p "${ICON_THEME_DIR}/scalable/apps"
cp -f "${SVG_SRC}" "${ICON_THEME_DIR}/scalable/apps/magicscribe.svg"
rm -f "${ICON_THEME_DIR}"/*x*/apps/magicscribe.png
gtk-update-icon-cache "${ICON_THEME_DIR}" 2>/dev/null || true

# 3. File .desktop
# Escape richiesto dalla chiave Exec (e, per la barra rovesciata, dal formato del file).
desktop_exec_quote() {
    local value="$1"
    if [[ "${value}" == *[[:cntrl:]=]* ]]; then
        echo "ERRORE: percorso non rappresentabile nel file .desktop: ${value}" >&2
        return 1
    fi
    printf '"%s"' "$(printf '%s' "${value}" \
        | sed -e 's/\\/\\\\\\\\/g' -e 's/["`$]/\\\\&/g' -e 's/%/%%/g')"
}
EXEC_PATH="$(desktop_exec_quote "${BIN_DEST}")"
mkdir -p "$(dirname "${DESKTOP_FILE}")"
cat > "${DESKTOP_FILE}" << EOF
[Desktop Entry]
Type=Application
Version=1.5
Name=MagicScribe
Name[it]=MagicScribe
Comment=On-screen annotation tool
Comment[it]=Strumento di annotazione sullo schermo
Icon=magicscribe
Exec=${EXEC_PATH}
Terminal=false
Categories=Graphics;Utility;
Keywords=annotation;drawing;screenshot;presentation;
EOF

if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "${DESKTOP_FILE}"
fi
update-desktop-database "$(dirname "${DESKTOP_FILE}")" 2>/dev/null || true

echo "[3/3] Installazione completata."
echo "Binario: ${BIN_DEST} ($(du -h "${BIN_DEST}" | cut -f1))"
echo "Avvio:   ${BIN_DEST}"
