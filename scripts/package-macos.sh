#!/usr/bin/env bash
set -euo pipefail
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}"

UNIVERSAL=0
SKIP_TESTS=0

for arg in "$@"; do
  case "$arg" in
    --universal)
      UNIVERSAL=1
      ;;
    --skip-tests)
      SKIP_TESTS=1
      ;;
    *)
      echo "Unknown option: $arg" >&2
      echo "Usage: $0 [--universal] [--skip-tests]" >&2
      exit 1
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$ROOT"

VERSION="$(awk '
  /^\[workspace\.package\]/ { in_section = 1; next }
  /^\[/ { in_section = 0 }
  in_section && /^version[[:space:]]*=/ {
    split($0, fields, "\"")
    print fields[2]
    exit
  }
' "$ROOT/Cargo.toml")"

if [[ -z "$VERSION" ]]; then
  echo "Failed to determine workspace version from Cargo.toml" >&2
  exit 1
fi

if [[ "$SKIP_TESTS" -eq 0 ]]; then
  echo "[1/4] Checking workspace targets..."
  cargo check --workspace --all-targets --locked

  echo "[2/4] Running workspace tests..."
  cargo test --workspace --locked

  echo "[3/4] Testing browser modules..."
  node --test crates/lizi-web/tests/usage-history.test.cjs
else
  echo "[1-3/4] Skipping checks and tests (--skip-tests)."
fi

TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"
DIST_DIR="$ROOT/dist"
RELEASE_DIR="$DIST_DIR/release"
APP_DIR="$DIST_DIR/Lizi Studio.app"
mkdir -p "$RELEASE_DIR"

echo "[4/4] Building macOS binaries and DMG..."
if [[ "$UNIVERSAL" -eq 1 ]]; then
  cargo build --release -p lizi-cli --bins --locked --target aarch64-apple-darwin
  cargo build --release -p lizi-cli --bins --locked --target x86_64-apple-darwin
  ARCH_LABEL="universal"
else
  cargo build --release -p lizi-cli --bins --locked
  HOST_ARCH="$(uname -m)"
  if [[ "$HOST_ARCH" == "arm64" ]]; then
    ARCH_LABEL="arm64"
  else
    ARCH_LABEL="x64"
  fi
fi

rm -rf "$APP_DIR"
mkdir -p "$APP_DIR/Contents/MacOS" "$APP_DIR/Contents/Resources"

if [[ "$UNIVERSAL" -eq 1 ]]; then
  lipo -create \
    "$TARGET_DIR/aarch64-apple-darwin/release/lizi-studio" \
    "$TARGET_DIR/x86_64-apple-darwin/release/lizi-studio" \
    -output "$APP_DIR/Contents/MacOS/lizi-studio"
  lipo -create \
    "$TARGET_DIR/aarch64-apple-darwin/release/lizi" \
    "$TARGET_DIR/x86_64-apple-darwin/release/lizi" \
    -output "$APP_DIR/Contents/MacOS/lizi"
else
  cp "$TARGET_DIR/release/lizi-studio" "$APP_DIR/Contents/MacOS/lizi-studio"
  cp "$TARGET_DIR/release/lizi" "$APP_DIR/Contents/MacOS/lizi"
fi
chmod +x "$APP_DIR/Contents/MacOS/lizi-studio" "$APP_DIR/Contents/MacOS/lizi"

sed "s/__VERSION__/$VERSION/g" "$ROOT/packaging/macos/Info.plist.template" > "$APP_DIR/Contents/Info.plist"

TMP_ICONSET="$(mktemp -d)"
TMP_DMG_STAGE="$(mktemp -d)"
trap 'rm -rf "$TMP_ICONSET" "$TMP_DMG_STAGE"' EXIT

ICONSET_DIR="$TMP_ICONSET/AppIcon.iconset"
mkdir -p "$ICONSET_DIR"
SRC_ICON="$ROOT/packaging/icon.png"

sips -z 16 16     "$SRC_ICON" --out "$ICONSET_DIR/icon_16x16.png" >/dev/null
sips -z 32 32     "$SRC_ICON" --out "$ICONSET_DIR/icon_16x16@2x.png" >/dev/null
sips -z 32 32     "$SRC_ICON" --out "$ICONSET_DIR/icon_32x32.png" >/dev/null
sips -z 64 64     "$SRC_ICON" --out "$ICONSET_DIR/icon_32x32@2x.png" >/dev/null
sips -z 128 128   "$SRC_ICON" --out "$ICONSET_DIR/icon_128x128.png" >/dev/null
sips -z 256 256   "$SRC_ICON" --out "$ICONSET_DIR/icon_128x128@2x.png" >/dev/null
sips -z 256 256   "$SRC_ICON" --out "$ICONSET_DIR/icon_256x256.png" >/dev/null
sips -z 512 512   "$SRC_ICON" --out "$ICONSET_DIR/icon_256x256@2x.png" >/dev/null
sips -z 512 512   "$SRC_ICON" --out "$ICONSET_DIR/icon_512x512.png" >/dev/null
sips -z 1024 1024 "$SRC_ICON" --out "$ICONSET_DIR/icon_512x512@2x.png" >/dev/null

iconutil -c icns "$ICONSET_DIR" -o "$APP_DIR/Contents/Resources/AppIcon.icns"

codesign --force --deep --sign - "$APP_DIR"

cp -R "$APP_DIR" "$TMP_DMG_STAGE/Lizi Studio.app"
ln -s /Applications "$TMP_DMG_STAGE/Applications"
cp "$ROOT/README.md" "$ROOT/README.en.md" "$ROOT/LICENSE" "$ROOT/LIZI.md" "$TMP_DMG_STAGE/"
cp -R "$ROOT/docs" "$TMP_DMG_STAGE/docs"
mkdir -p "$TMP_DMG_STAGE/clients/remote"
cp "$ROOT/clients/remote/relay.py" "$TMP_DMG_STAGE/clients/remote/"
mkdir -p "$TMP_DMG_STAGE/scripts" "$TMP_DMG_STAGE/evals" "$TMP_DMG_STAGE/sdk" "$TMP_DMG_STAGE/extensions/examples/review-workflow" "$TMP_DMG_STAGE/editors/vscode"
cp "$ROOT/scripts/verify-evals.py" "$TMP_DMG_STAGE/scripts/"
cp "$ROOT/evals/run.py" "$ROOT/evals/cases.py" "$TMP_DMG_STAGE/evals/"
cp "$ROOT/sdk/lizi-extension.schema.json" "$TMP_DMG_STAGE/sdk/"
cp "$ROOT/extensions/examples/review-workflow/lizi-extension.json" "$TMP_DMG_STAGE/extensions/examples/review-workflow/"
cp "$ROOT/editors/vscode/README.md" "$TMP_DMG_STAGE/editors/vscode/"
cp "$ROOT/packaging/macos/首次打开说明.txt" "$TMP_DMG_STAGE/首次打开说明.txt"
cp "$ROOT/packaging/macos/首次打开-允许运行.command" "$TMP_DMG_STAGE/首次打开-允许运行.command"
chmod +x "$TMP_DMG_STAGE/首次打开-允许运行.command"

DMG_PATH="$RELEASE_DIR/Lizi-Studio-v${VERSION}-macos-${ARCH_LABEL}.dmg"
rm -f "$DMG_PATH"
hdiutil create \
  -volname "Lizi Studio v${VERSION}" \
  -srcfolder "$TMP_DMG_STAGE" \
  -ov \
  -format UDZO \
  "$DMG_PATH"

echo "[macOS Package] Created DMG: $DMG_PATH"
