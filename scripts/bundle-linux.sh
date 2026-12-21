#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

HOST_OS="$(uname -s)"
HOST_ARCH="$(uname -m)"
if [[ "${HOST_OS}" != "Linux" ]]; then
    echo "Error: scripts/bundle-linux.sh must run on Linux (got ${HOST_OS})" >&2
    exit 1
fi
if [[ "${HOST_ARCH}" != "x86_64" ]]; then
    echo "Error: scripts/bundle-linux.sh targets x86_64 (got ${HOST_ARCH})" >&2
    exit 1
fi

if [[ ! -f "assets/icon.png" ]]; then
    echo "Error: missing required icon asset assets/icon.png" >&2
    exit 1
fi

CARGO_VERSION="$(awk -F'"' '/^version =/{print $2; exit}' Cargo.toml)"
CARGO_VERSION="${CARGO_VERSION:-0.2.0}"
VERSION="${TEABLOOM_BUILD_VERSION:-$CARGO_VERSION}"
if [[ -n "${TEABLOOM_BUILD_VERSION:-}" ]]; then
    export TEABLOOM_BUILD_VERSION
fi

echo "Building Linux x86_64 release binaries (teabloom + teabloom-mcp) v${VERSION}..."
cargo build --release -p teabloom-app -p teabloom-mcp

TARGET_DIR="${CARGO_TARGET_DIR:-target}"
APP_BIN="${TARGET_DIR}/release/teabloom"
MCP_BIN="${TARGET_DIR}/release/teabloom-mcp"
for required in "${APP_BIN}" "${MCP_BIN}"; do
    if [[ ! -x "${required}" ]]; then
        echo "Error: expected built executable not found: ${required}" >&2
        exit 1
    fi
done

MCP_VER="$("${MCP_BIN}" --version)"
EXPECTED_MCP_VER="teabloom-mcp ${VERSION}"
if [[ "${MCP_VER}" != "${EXPECTED_MCP_VER}" ]]; then
    echo "Error: built teabloom-mcp version mismatch: got '${MCP_VER}', expected '${EXPECTED_MCP_VER}'" >&2
    exit 1
fi

BUNDLE_DIR_NAME="Teabloom-v${VERSION}-linux-x86_64"
ARCHIVE_NAME="${BUNDLE_DIR_NAME}.tar.gz"
STAGE_PARENT="target/release/bundle-linux"
STAGE_DIR="${STAGE_PARENT}/${BUNDLE_DIR_NAME}"

rm -rf "${STAGE_DIR}"
mkdir -p "${STAGE_DIR}/assets" dist

install -m 0755 "${APP_BIN}" "${STAGE_DIR}/teabloom"
install -m 0755 "${MCP_BIN}" "${STAGE_DIR}/teabloom-mcp"
install -m 0644 "assets/icon.png" "${STAGE_DIR}/assets/icon.png"

cat > "${STAGE_DIR}/teabloom.desktop" <<'EOF'
[Desktop Entry]
Version=1.0
Type=Application
Name=Teabloom
GenericName=Structured TreeGrid & PostgreSQL Workspace
Comment=High-performance native TreeGrid, QuickJS formulas, and MCP workspace for PostgreSQL
Exec=teabloom
Icon=teabloom
Terminal=false
Categories=Office;Database;Utility;
StartupNotify=true
StartupWMClass=teabloom
EOF
chmod 0644 "${STAGE_DIR}/teabloom.desktop"

cat > "${STAGE_DIR}/install.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [[ -z "${PREFIX:-}" ]]; then
    if [[ -z "${HOME:-}" ]]; then
        echo "Error: neither PREFIX nor HOME is set." >&2
        exit 1
    fi
    PREFIX="${HOME}/.local"
fi

BIN_DIR="${PREFIX}/bin"
DATA_DIR="${PREFIX}/share"
DESKTOP_DIR="${DATA_DIR}/applications"
ICON_DIR="${DATA_DIR}/icons/hicolor/512x512/apps"

for required in \
    "${SCRIPT_DIR}/teabloom" \
    "${SCRIPT_DIR}/teabloom-mcp" \
    "${SCRIPT_DIR}/assets/icon.png" \
    "${SCRIPT_DIR}/teabloom.desktop"; do
    if [[ ! -f "${required}" ]]; then
        echo "Error: missing bundle file: ${required}" >&2
        exit 1
    fi
done

mkdir -p "${BIN_DIR}" "${DESKTOP_DIR}" "${ICON_DIR}"

install -m 0755 "${SCRIPT_DIR}/teabloom" "${BIN_DIR}/teabloom"
install -m 0755 "${SCRIPT_DIR}/teabloom-mcp" "${BIN_DIR}/teabloom-mcp"
install -m 0644 "${SCRIPT_DIR}/assets/icon.png" "${ICON_DIR}/teabloom.png"

EXEC_PATH="${BIN_DIR}/teabloom"
case "${EXEC_PATH}" in
    *[[:space:]]*) EXEC_LINE="Exec=\"${EXEC_PATH}\"" ;;
    *)             EXEC_LINE="Exec=${EXEC_PATH}" ;;
esac

TMP_DESKTOP="${DESKTOP_DIR}/teabloom.desktop.tmp.$$"
awk -v exec_line="${EXEC_LINE}" '
    /^Exec=/ { print exec_line; next }
    { print }
' "${SCRIPT_DIR}/teabloom.desktop" > "${TMP_DESKTOP}"
chmod 0644 "${TMP_DESKTOP}"
mv -f "${TMP_DESKTOP}" "${DESKTOP_DIR}/teabloom.desktop"

if command -v update-desktop-database >/dev/null 2>&1; then
    update-desktop-database "${DESKTOP_DIR}" >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    gtk-update-icon-cache -f -t "${DATA_DIR}/icons/hicolor" >/dev/null 2>&1 || true
fi

echo "Installed Teabloom to ${PREFIX}:"
echo "  - ${BIN_DIR}/teabloom"
echo "  - ${BIN_DIR}/teabloom-mcp"
echo "  - ${ICON_DIR}/teabloom.png"
echo "  - ${DESKTOP_DIR}/teabloom.desktop"
case ":${PATH:-}:" in
    *":${BIN_DIR}:"*) ;;
    *)
        echo "Note: add ${BIN_DIR} to your PATH to launch 'teabloom' or 'teabloom-mcp' directly."
        ;;
esac
EOF
chmod 0755 "${STAGE_DIR}/install.sh"

rm -f "dist/${ARCHIVE_NAME}"
tar -C "${STAGE_PARENT}" -czf "dist/${ARCHIVE_NAME}" "${BUNDLE_DIR_NAME}"

echo "Bundled dist/${ARCHIVE_NAME} (v${VERSION})"
ls -lh "dist/${ARCHIVE_NAME}"
