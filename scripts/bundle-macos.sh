#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

if [[ ! -f "assets/AppIcon.icns" || ! -f "assets/icon.png" ]]; then
    echo "Generating Teabloom icon assets..."
    swift scripts/generate-icon.swift
fi

CARGO_VERSION="$(awk -F'"' '/^version =/{print $2; exit}' Cargo.toml)"
CARGO_VERSION="${CARGO_VERSION:-0.2.0}"
VERSION="${TEABLOOM_BUILD_VERSION:-$CARGO_VERSION}"
if [[ -n "${TEABLOOM_BUILD_VERSION:-}" ]]; then
    export TEABLOOM_BUILD_VERSION
fi

MIN_MACOS="${MACOSX_DEPLOYMENT_TARGET:-13.0}"
export MACOSX_DEPLOYMENT_TARGET="$MIN_MACOS"

echo "Building release binaries (teabloom + teabloom-mcp) v${VERSION} (macOS ${MIN_MACOS}+)..."
cargo build --release -p teabloom-app -p teabloom-mcp

APP_DIR="target/release/Teabloom.app"
rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

cp "target/release/teabloom" "$APP_DIR/Contents/MacOS/teabloom"
cp "target/release/teabloom-mcp" "$APP_DIR/Contents/MacOS/teabloom-mcp"
cp "assets/AppIcon.icns" "$APP_DIR/Contents/Resources/AppIcon.icns"

cat > "$APP_DIR/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>Teabloom</string>
    <key>CFBundleDisplayName</key>
    <string>Teabloom</string>
    <key>CFBundleIdentifier</key>
    <string>com.teabloom.app</string>
    <key>CFBundleVersion</key>
    <string>${VERSION}</string>
    <key>CFBundleShortVersionString</key>
    <string>${VERSION}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleExecutable</key>
    <string>teabloom</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>LSMinimumSystemVersion</key>
    <string>${MIN_MACOS}</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
EOF

echo "Bundled $APP_DIR (v${VERSION})"
echo "Launch with: open \"$APP_DIR\""
