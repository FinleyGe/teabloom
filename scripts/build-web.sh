#!/usr/bin/env bash
# Build Teabloom GPUI WASM Web bundle into dist/web/ with:
# - cargo release build (wasm32-unknown-unknown)
# - wasm-bindgen (--target web)
# - wasm-opt -Oz
# - content-hashed filenames for immutable 1-year caching
# - pre-compressed .br (Brotli -q 11) and .gz (Gzip -9) siblings
# - bundled Latin subset font + streaming progress loader index.html
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUT_DIR="${TEABLOOM_WEB_OUT_DIR:-${ROOT_DIR}/dist/web}"
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/teabloom-web-build.XXXXXX")"
trap 'rm -rf "${WORK_DIR}"' EXIT

require_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "Error: required tool '$1' not found in PATH." >&2
    if [[ -n "${2:-}" ]]; then
      echo "Hint: $2" >&2
    fi
    exit 1
  fi
}

require_cmd cargo
require_cmd rustc
require_cmd wasm-bindgen "Install matching version with: cargo install wasm-bindgen-cli --version 0.2.130"
require_cmd wasm-opt "Install binaryen (wasm-opt) from https://github.com/WebAssembly/binaryen/releases"
require_cmd brotli "Install brotli (e.g. pacman -S brotli / apt install brotli / brew install brotli)"
require_cmd gzip

# Detect custom wasm32 sysroot when system rustc lacks wasm32-unknown-unknown stdlib
SYSROOT_DIR="$(rustc --print sysroot)"
WASM_STD_DIR="${SYSROOT_DIR}/lib/rustlib/wasm32-unknown-unknown"
EXTRA_RUSTFLAGS=""
if [[ ! -d "${WASM_STD_DIR}" ]]; then
  CANDIDATE_SYSROOT="${TEABLOOM_WASM_SYSROOT:-${HOME}/.local/share/rust-wasm-sysroot}"
  if [[ -d "${CANDIDATE_SYSROOT}/lib/rustlib/wasm32-unknown-unknown" ]]; then
    EXTRA_RUSTFLAGS="--sysroot ${CANDIDATE_SYSROOT}"
    echo "==> Using custom wasm32 sysroot: ${CANDIDATE_SYSROOT}"
  else
    echo "Error: wasm32-unknown-unknown target stdlib not found in ${SYSROOT_DIR}." >&2
    echo "Hint: run 'rustup target add wasm32-unknown-unknown' or set TEABLOOM_WASM_SYSROOT." >&2
    exit 1
  fi
fi

BUILD_RUSTFLAGS="${RUSTFLAGS:-}"
if [[ -n "${EXTRA_RUSTFLAGS}" ]]; then
  BUILD_RUSTFLAGS="${EXTRA_RUSTFLAGS}${BUILD_RUSTFLAGS:+ ${BUILD_RUSTFLAGS}}"
fi

TARGET_DIR="${CARGO_TARGET_DIR:-${ROOT_DIR}/target}"
VERSION="$(awk -F'"' '/^version =/{print $2; exit}' "${ROOT_DIR}/Cargo.toml")"
VERSION="${VERSION:-0.2.0}"

echo "==> [1/6] Building teabloom-app (wasm32-unknown-unknown, release)..."
(
  cd "${ROOT_DIR}"
  if [[ -n "${BUILD_RUSTFLAGS}" ]]; then
    RUSTFLAGS="${BUILD_RUSTFLAGS}" cargo build -p teabloom-app --lib --target wasm32-unknown-unknown --release
  else
    cargo build -p teabloom-app --lib --target wasm32-unknown-unknown --release
  fi
)

RAW_WASM="${TARGET_DIR}/wasm32-unknown-unknown/release/teabloom_app.wasm"
if [[ ! -f "${RAW_WASM}" ]]; then
  echo "Error: expected compiled WASM artifact not found at ${RAW_WASM}" >&2
  exit 1
fi

echo "==> [2/6] Running wasm-bindgen (--target web)..."
BINDGEN_DIR="${WORK_DIR}/bindgen"
mkdir -p "${BINDGEN_DIR}"
wasm-bindgen \
  --target web \
  --no-typescript \
  --out-dir "${BINDGEN_DIR}" \
  --out-name teabloom_app \
  "${RAW_WASM}"

BG_WASM="${BINDGEN_DIR}/teabloom_app_bg.wasm"
BG_JS="${BINDGEN_DIR}/teabloom_app.js"

echo "==> [3/6] Optimizing WASM with wasm-opt -Oz..."
OPT_WASM="${WORK_DIR}/teabloom_app_opt.wasm"
wasm-opt -Oz \
  --enable-bulk-memory \
  --enable-bulk-memory-opt \
  --enable-nontrapping-float-to-int \
  --enable-sign-ext \
  --enable-mutable-globals \
  --enable-reference-types \
  --enable-multivalue \
  --enable-simd \
  "${BG_WASM}" -o "${OPT_WASM}"

echo "==> [4/6] Hashing assets & preparing Latin subset font..."
sha10() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print substr($1, 1, 10)}'
  else
    shasum -a 256 "$1" | awk '{print substr($1, 1, 10)}'
  fi
}

file_bytes() {
  if stat -c%s "$1" >/dev/null 2>&1; then
    stat -c%s "$1"
  else
    stat -f%z "$1"
  fi
}

FONT_SRC="${TEABLOOM_WEB_FONT:-${ROOT_DIR}/web/fonts/noto-sans-latin-regular.ttf}"
if [[ ! -f "${FONT_SRC}" ]]; then
  echo "Error: Latin subset font not found at ${FONT_SRC}" >&2
  exit 1
fi

ICON_SRC="${ROOT_DIR}/website/public/icon.png"
if [[ ! -f "${ICON_SRC}" ]]; then
  ICON_SRC="${ROOT_DIR}/assets/icon.png"
fi

WASM_HASH="$(sha10 "${OPT_WASM}")"
JS_HASH="$(sha10 "${BG_JS}")"
FONT_HASH="$(sha10 "${FONT_SRC}")"

WASM_NAME="teabloom.${WASM_HASH}.wasm"
JS_NAME="teabloom.${JS_HASH}.js"
FONT_NAME="noto-sans-latin.${FONT_HASH}.ttf"

WASM_BYTES="$(file_bytes "${OPT_WASM}")"
FONT_BYTES="$(file_bytes "${FONT_SRC}")"

rm -rf "${OUT_DIR}"
mkdir -p "${OUT_DIR}/assets"

cp "${OPT_WASM}" "${OUT_DIR}/assets/${WASM_NAME}"
cp "${BG_JS}" "${OUT_DIR}/assets/${JS_NAME}"
cp "${FONT_SRC}" "${OUT_DIR}/assets/${FONT_NAME}"

ICON_PATH="/favicon.png"
if [[ -f "${ICON_SRC}" ]]; then
  ICON_HASH="$(sha10 "${ICON_SRC}")"
  ICON_NAME="icon.${ICON_HASH}.png"
  cp "${ICON_SRC}" "${OUT_DIR}/assets/${ICON_NAME}"
  ICON_PATH="/assets/${ICON_NAME}"
fi

echo "==> [5/6] Rendering index.html..."
TEMPLATE_HTML="${ROOT_DIR}/web/index.html"
if [[ ! -f "${TEMPLATE_HTML}" ]]; then
  echo "Error: web template not found at ${TEMPLATE_HTML}" >&2
  exit 1
fi

python3 - "${TEMPLATE_HTML}" "${OUT_DIR}/index.html" \
  "/assets/${JS_NAME}" "/assets/${WASM_NAME}" "/assets/${FONT_NAME}" \
  "${ICON_PATH}" "${WASM_BYTES}" "${FONT_BYTES}" "${VERSION}" <<'PY'
import sys

(
    src_path,
    dst_path,
    js_url,
    wasm_url,
    font_url,
    icon_url,
    wasm_bytes,
    font_bytes,
    version,
) = sys.argv[1:]

with open(src_path, "r", encoding="utf-8") as f:
    html = f.read()

replacements = {
    "__TEABLOOM_JS__": js_url,
    "__TEABLOOM_WASM__": wasm_url,
    "__TEABLOOM_FONT__": font_url,
    "__TEABLOOM_ICON__": icon_url,
    "__TEABLOOM_WASM_BYTES__": wasm_bytes,
    "__TEABLOOM_FONT_BYTES__": font_bytes,
    "__TEABLOOM_VERSION__": version,
}
for k, v in replacements.items():
    html = html.replace(k, v)

with open(dst_path, "w", encoding="utf-8") as f:
    f.write(html)
PY

echo "==> [6/6] Pre-compressing assets (.br quality 11 + .gz level 9)..."
for asset in \
  "${OUT_DIR}/index.html" \
  "${OUT_DIR}/assets/${JS_NAME}" \
  "${OUT_DIR}/assets/${WASM_NAME}" \
  "${OUT_DIR}/assets/${FONT_NAME}"; do
  brotli -q 11 -k -f "${asset}"
  gzip -9 -k -f "${asset}"
done

echo ""
echo "Teabloom Web build complete -> ${OUT_DIR}"
printf "%-38s %10s %10s %10s\n" "Asset" "Raw" "Gzip" "Brotli"
printf "%-38s %10s %10s %10s\n" "--------------------------------------" "----------" "----------" "----------"
for rel in \
  "index.html" \
  "assets/${JS_NAME}" \
  "assets/${WASM_NAME}" \
  "assets/${FONT_NAME}"; do
  p="${OUT_DIR}/${rel}"
  raw_sz="$(file_bytes "${p}")"
  gz_sz="$(file_bytes "${p}.gz")"
  br_sz="$(file_bytes "${p}.br")"
  printf "%-38s %10s %10s %10s\n" \
    "${rel}" \
    "$(awk -v b="${raw_sz}" 'BEGIN{printf "%.1f KB", b/1024}')" \
    "$(awk -v b="${gz_sz}" 'BEGIN{printf "%.1f KB", b/1024}')" \
    "$(awk -v b="${br_sz}" 'BEGIN{printf "%.1f KB", b/1024}')"
done
