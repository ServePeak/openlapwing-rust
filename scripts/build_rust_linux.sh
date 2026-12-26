#!/usr/bin/env bash
set -euo pipefail

DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$DIR"

source "$DIR/scripts/version.sh"

NO_FRONTEND=0
TARGET="${RUST_TARGET:-x86_64-unknown-linux-gnu}"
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

echo "Building Rust lapwingd for Linux ($TARGET, v$VERSION, bundled-sqlite + embed-ui)..."
OUT_DIR="$DIR/dist/linux-rust"
rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

HOST_ARCH="$(uname -s)-$(uname -m)"
if [ "$TARGET" = "x86_64-unknown-linux-gnu" ] && [ "$HOST_ARCH" = "Linux-x86_64" ]; then
  cargo build --release --manifest-path rust/Cargo.toml --features bundled-sqlite,embed-ui
  cp "rust/target/release/lapwingd" "$OUT_DIR/lapwingd"
else
  cargo build --release --manifest-path rust/Cargo.toml --target "$TARGET" --features bundled-sqlite,embed-ui
  cp "rust/target/$TARGET/release/lapwingd" "$OUT_DIR/lapwingd"
fi
chmod 0755 "$OUT_DIR/lapwingd"

if [ -f "build/app_icon_linux_512.png" ]; then
  cp "build/app_icon_linux_512.png" "$OUT_DIR/lapwing.png"
elif [ -f "build/app_icon_512.png" ]; then
  cp "build/app_icon_512.png" "$OUT_DIR/lapwing.png"
fi

cp "packaging/lapwing-rust.desktop" "$OUT_DIR/lapwing.desktop"

cat << 'EOF' > "$OUT_DIR/install.sh"
#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
echo "Installing OpenLapwing (Rust lapwingd + embedded dashboard)..."
sudo install -m 0755 lapwingd /usr/local/bin/lapwingd
if [ -f lapwing.png ]; then
  sudo mkdir -p /usr/share/icons/hicolor/512x512/apps/
  sudo install -m 0644 lapwing.png /usr/share/icons/hicolor/512x512/apps/lapwing.png
fi
sudo sed 's|/usr/bin/lapwingd|/usr/local/bin/lapwingd|g' lapwing.desktop | sudo tee /usr/share/applications/lapwing.desktop >/dev/null
sudo update-desktop-database 2>/dev/null || true
echo "Installation complete. Run 'lapwingd --open' or launch 'OpenLapwing' from your application menu."
EOF
chmod +x "$OUT_DIR/install.sh"

echo "Linux Rust build complete: $OUT_DIR/lapwingd"
ls -lh "$OUT_DIR/lapwingd"
