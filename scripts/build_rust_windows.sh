#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$DIR"

source "$DIR/scripts/version.sh"

NO_FRONTEND=0
TARGET="${RUST_TARGET:-x86_64-pc-windows-gnu}"
for arg in "$@"; do
  case "$arg" in
    --no-frontend) NO_FRONTEND=1 ;;
    --target=*) TARGET="${arg#--target=}" ;;
  esac
done

if [ "$NO_FRONTEND" -eq 0 ]; then
  echo "Building frontend assets (13-language React dashboard)..."
  (cd web && npm run check:i18n && npm run build)
fi

if [ ! -f "$DIR/web/dist/index.html" ]; then
  echo "ERROR: web/dist/index.html missing; run without --no-frontend or build web/ first." >&2
  exit 1
fi

echo "Building Rust lapwingd.exe for Windows ($TARGET, v$VERSION, bundled-sqlite + embed-ui)..."
OUT_DIR="$DIR/dist/windows-rust"
rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

if [ "$TARGET" = "x86_64-pc-windows-gnu" ]; then
  if command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then
    export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="${CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER:-x86_64-w64-mingw32-gcc}"
    export CC_x86_64_pc_windows_gnu="${CC_x86_64_pc_windows_gnu:-x86_64-w64-mingw32-gcc}"
    export AR_x86_64_pc_windows_gnu="${AR_x86_64_pc_windows_gnu:-x86_64-w64-mingw32-ar}"
  else
    echo "ERROR: x86_64-w64-mingw32-gcc not found (install mingw-w64 or use --target=x86_64-pc-windows-msvc on Windows)." >&2
    exit 1
  fi
fi

cargo build --release --manifest-path rust/Cargo.toml --target "$TARGET" --features bundled-sqlite,embed-ui
cp "rust/target/$TARGET/release/lapwingd.exe" "$OUT_DIR/lapwingd.exe"

if [ -f "build/test.ico" ]; then
  cp "build/test.ico" "$OUT_DIR/openlapwing.ico"
elif [ -f "build/icons/icon.ico" ]; then
  cp "build/icons/icon.ico" "$OUT_DIR/openlapwing.ico"
fi

echo "Windows Rust build complete: $OUT_DIR/lapwingd.exe"
ls -lh "$OUT_DIR/lapwingd.exe"
