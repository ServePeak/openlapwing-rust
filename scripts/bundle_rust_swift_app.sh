#!/usr/bin/env bash
# Build and assemble dist/OpenLapwing.app (Rust daemon + AppKit tray + SwiftUI UI).
# Uses SwiftPM when available; falls back to a direct swiftc build (CLT only)
# when SwiftPM cannot run in a sandboxed environment.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DEST="${1:-$ROOT/dist/OpenLapwing.app}"
STAGE="${DEST}.new"

export HOME="${HOME:-$(cd ~ && pwd)}"

echo "[bundle] building rust daemon"
cargo build --release --manifest-path "$ROOT/rust/Cargo.toml"

TRAY_BIN=""
UI_BIN=""
BUILD_DIR="$ROOT/macos/.build/release"

echo "[bundle] building swift tray & UI"
if (cd "$ROOT/macos" && swift build -c release >/tmp/lapwing-swift-build.log 2>&1); then
  TRAY_BIN="$BUILD_DIR/OpenLapwingTray"
  UI_BIN="$BUILD_DIR/OpenLapwingUI"
else
  echo "[bundle] swift build failed:" >&2
  cat /tmp/lapwing-swift-build.log >&2
  if grep -qE "error:|cannot find|no such module" /tmp/lapwing-swift-build.log; then
    exit 1
  fi
  echo "[bundle] swift build unavailable; using direct swiftc build"
  SWIFT_OUT="${TMPDIR:-/tmp}/lapwing-swift-build"
  mkdir -p "$SWIFT_OUT"
  MODULE_CACHE="${CLANG_MODULE_CACHE_PATH:-$SWIFT_OUT/module-cache}"
  mkdir -p "$MODULE_CACHE"
  SWIFTC_FLAGS=(-O -target x86_64-apple-macosx14.0 -module-cache-path "$MODULE_CACHE")
  (cd "$ROOT/macos" && swiftc "${SWIFTC_FLAGS[@]}" \
    -whole-module-optimization -emit-module -emit-object \
    -module-name LapwingClient \
    -emit-module-path "$SWIFT_OUT/LapwingClient.swiftmodule" \
    -o "$SWIFT_OUT/LapwingClient.o" \
    Sources/LapwingClient/*.swift)
  ar rcs "$SWIFT_OUT/libLapwingClient.a" "$SWIFT_OUT/LapwingClient.o"
  (cd "$ROOT/macos" && swiftc "${SWIFTC_FLAGS[@]}" \
    -I "$SWIFT_OUT" -L "$SWIFT_OUT" -lLapwingClient \
    -o "$SWIFT_OUT/OpenLapwingTray" Sources/OpenLapwingTray/main.swift)
  (cd "$ROOT/macos" && swiftc "${SWIFTC_FLAGS[@]}" \
    -I "$SWIFT_OUT" -L "$SWIFT_OUT" -lLapwingClient \
    -o "$SWIFT_OUT/OpenLapwingUI" Sources/OpenLapwingUI/*.swift)
  TRAY_BIN="$SWIFT_OUT/OpenLapwingTray"
  UI_BIN="$SWIFT_OUT/OpenLapwingUI"
fi

echo "[bundle] staging $STAGE"
rm -rf "$STAGE"
mkdir -p "$STAGE/Contents/MacOS" "$STAGE/Contents/Helpers" "$STAGE/Contents/Resources/locales"

cp "$ROOT/rust/target/release/lapwingd" "$STAGE/Contents/Helpers/lapwingd"
cp "$TRAY_BIN" "$STAGE/Contents/MacOS/OpenLapwing"
cp "$UI_BIN" "$STAGE/Contents/Helpers/OpenLapwingUI"
chmod 755 "$STAGE/Contents/Helpers/lapwingd" "$STAGE/Contents/MacOS/OpenLapwing" "$STAGE/Contents/Helpers/OpenLapwingUI"

# App icon (same asset the Go desktop bundle uses).
if [ -f "$ROOT/build/AppIcon.icns" ]; then
  cp "$ROOT/build/AppIcon.icns" "$STAGE/Contents/Resources/AppIcon.icns"
fi
# Sidebar app icon PNG (same asset the Go web UI renders).
if [ -f "$ROOT/web/public/icon.png" ]; then
  cp "$ROOT/web/public/icon.png" "$STAGE/Contents/Resources/app_icon.png"
fi
# Menu-bar tray icon (template PNG, same asset the Go desktop app embeds).
if [ -f "$ROOT/cmd/desktop/assets/tray_icon_32.png" ]; then
  cp "$ROOT/cmd/desktop/assets/tray_icon_32.png" "$STAGE/Contents/Resources/tray_icon.png"
fi

cat > "$STAGE/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>OpenLapwing</string>
  <key>CFBundleDisplayName</key><string>OpenLapwing</string>
  <key>CFBundleIdentifier</key><string>dev.openlapwing.app</string>
  <key>CFBundleExecutable</key><string>OpenLapwing</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.18</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST

python3 - "$ROOT" "$STAGE/Contents/Resources/locales" <<'PY'
import json, sys
from pathlib import Path

root = Path(sys.argv[1])
out = Path(sys.argv[2])
locales = ["en", "zh", "zh-TW", "ru", "fr", "pt", "es", "ja", "tr", "de", "nl", "id", "fi"]
desktop = {}
desktop_path = root / "cmd/desktop/locales.json"
if desktop_path.exists():
    desktop = json.loads(desktop_path.read_text(encoding="utf-8"))

for lang in locales:
    web_path = root / "web/src/i18n/locales" / f"{lang}.json"
    data = {}
    if web_path.exists():
        data = json.loads(web_path.read_text(encoding="utf-8"))
    tray = desktop.get(lang)
    if isinstance(tray, dict):
        for key, value in tray.items():
            if key not in data:
                data[key] = value
    (out / f"{lang}.json").write_text(json.dumps(data, ensure_ascii=False, indent=2), encoding="utf-8")
PY

echo "[bundle] signing"
codesign --force --sign - --deep "$STAGE"
if [ -e "$DEST" ]; then
  rm -rf "${DEST}.old"
  mv "$DEST" "${DEST}.old"
fi
mv -f "$STAGE" "$DEST"
rm -rf "${DEST}.old"

codesign --verify --deep --strict "$DEST"
echo "[bundle] verified $DEST"
