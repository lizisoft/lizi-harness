#!/usr/bin/env bash
set -euo pipefail
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}"

UNIVERSAL=0
SKIP_TESTS=0

for arg in "$@"; do
  case "$arg" in
    --universal) UNIVERSAL=1 ;;
    --skip-tests) SKIP_TESTS=1 ;;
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
VERIFY="$SCRIPT_DIR/verify-distribution.py"

VERSION="$(python3 -I -B -X utf8 "$VERIFY" version)"
export LIZI_BUILD_SOURCE_SHA256="$(python3 -I -B -X utf8 "$VERIFY" fingerprint)"
if [[ ! "$LIZI_BUILD_SOURCE_SHA256" =~ ^[a-f0-9]{64}$ ]]; then
  echo "Failed to fingerprint current build inputs" >&2
  exit 1
fi

if [[ "$SKIP_TESTS" -eq 0 ]]; then
  echo "[1/4] Checking workspace targets..."
  cargo check --workspace --all-targets --locked

  echo "[2/4] Running workspace tests..."
  cargo test --workspace --locked

  echo "[3/4] Testing browser modules..."
  node --test crates/lizi-web/tests/usage-history.test.cjs scripts/verify-engineering.cjs
else
  echo "[1-3/4] Skipping checks and tests (--skip-tests)."
fi

TARGET_DIR="$(cargo metadata --format-version 1 --no-deps --locked | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')"
DIST_DIR="$ROOT/dist"
RELEASE_DIR="$DIST_DIR/release"
APP_DIR="$DIST_DIR/Lizi Studio.app"
mkdir -p "$DIST_DIR"
STAGE_ROOT="$(mktemp -d "$DIST_DIR/.stage-macos-XXXXXXXX")"
STAGED_APP="$STAGE_ROOT/Lizi Studio.app"
DMG_STAGE="$STAGE_ROOT/dmg"
ASSETS_DIR="$STAGE_ROOT/assets"
ICONSET_DIR="$STAGE_ROOT/AppIcon.iconset"
MOUNT_DIR="$STAGE_ROOT/mount"
APP_BACKUP="$STAGE_ROOT/previous.app"
APP_BACKED_UP=0
APP_INSTALLED=0
PUBLISH_COMPLETE=0
MOUNTED=0

cleanup() {
  if [[ "$MOUNTED" -eq 1 ]]; then
    hdiutil detach "$MOUNT_DIR" || hdiutil detach -force "$MOUNT_DIR" || {
      echo "Mounted staging directory retained: $STAGE_ROOT" >&2
      return
    }
  fi
  if [[ "$PUBLISH_COMPLETE" -eq 0 ]]; then
    if [[ "$APP_INSTALLED" -eq 1 ]]; then
      mv "$APP_DIR" "$STAGE_ROOT/failed.app" || {
        echo "Could not roll back app; stage retained: $STAGE_ROOT" >&2
        return
      }
    fi
    if [[ "$APP_BACKED_UP" -eq 1 ]]; then
      mv "$APP_BACKUP" "$APP_DIR" || {
        echo "Could not restore previous app; backup retained: $APP_BACKUP" >&2
        return
      }
    fi
  fi
  rm -rf "$STAGE_ROOT"
}
trap cleanup EXIT

echo "[4/4] Building macOS binaries and DMG..."
mkdir -p "$STAGED_APP/Contents/MacOS" "$STAGED_APP/Contents/Resources" \
  "$DMG_STAGE" "$ASSETS_DIR" "$ICONSET_DIR" "$MOUNT_DIR"
if [[ "$UNIVERSAL" -eq 1 ]]; then
  cargo build --release -p lizi-cli --bins --locked --target aarch64-apple-darwin
  cargo build --release -p lizi-cli --bins --locked --target x86_64-apple-darwin
  ARCH_LABEL="universal"
  for bin in lizi lizi-studio; do
    arm="$TARGET_DIR/aarch64-apple-darwin/release/$bin"
    intel="$TARGET_DIR/x86_64-apple-darwin/release/$bin"
    LC_ALL=C grep -aFq "$LIZI_BUILD_SOURCE_SHA256" "$arm"
    LC_ALL=C grep -aFq "$LIZI_BUILD_SOURCE_SHA256" "$intel"
    lipo -create "$arm" "$intel" -output "$STAGED_APP/Contents/MacOS/$bin"
    lipo -verify_arch arm64 x86_64 "$STAGED_APP/Contents/MacOS/$bin"
  done
else
  case "$(uname -m)" in
    arm64)
      TARGET="aarch64-apple-darwin"
      ARCH_LABEL="arm64"
      ;;
    x86_64)
      TARGET="x86_64-apple-darwin"
      ARCH_LABEL="x64"
      ;;
    *) echo "Unsupported macOS architecture" >&2; exit 1 ;;
  esac
  cargo build --release -p lizi-cli --bins --locked --target "$TARGET"
  for bin in lizi lizi-studio; do
    cp "$TARGET_DIR/$TARGET/release/$bin" "$STAGED_APP/Contents/MacOS/$bin"
  done
fi
chmod +x "$STAGED_APP/Contents/MacOS/lizi-studio" "$STAGED_APP/Contents/MacOS/lizi"

sed "s/__VERSION__/$VERSION/g" "$ROOT/packaging/macos/Info.plist.template" > "$STAGED_APP/Contents/Info.plist"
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

iconutil -c icns "$ICONSET_DIR" -o "$STAGED_APP/Contents/Resources/AppIcon.icns"
codesign --force --deep --sign - "$STAGED_APP"
codesign --verify --deep --strict "$STAGED_APP"
python3 -I -B -X utf8 "$VERIFY" macos-app --path "$STAGED_APP"

cp -R "$STAGED_APP" "$DMG_STAGE/Lizi Studio.app"
ln -s /Applications "$DMG_STAGE/Applications"
python3 -I -B -X utf8 "$VERIFY" stage-common --stage "$DMG_STAGE"
cp "$ROOT/packaging/macos/首次打开说明.txt" "$DMG_STAGE/首次打开说明.txt"
cp "$ROOT/packaging/macos/首次打开-允许运行.command" "$DMG_STAGE/首次打开-允许运行.command"
chmod +x "$DMG_STAGE/首次打开-允许运行.command"

DMG_NAME="Lizi-Studio-v${VERSION}-macos-${ARCH_LABEL}.dmg"
DMG_PATH="$ASSETS_DIR/$DMG_NAME"
hdiutil create \
  -volname "Lizi Studio v$VERSION" \
  -srcfolder "$DMG_STAGE" \
  -format UDZO \
  "$DMG_PATH"
hdiutil verify "$DMG_PATH"
hdiutil attach -readonly -nobrowse -mountpoint "$MOUNT_DIR" "$DMG_PATH"
MOUNTED=1
python3 -I -B -X utf8 "$VERIFY" tree --source "$DMG_STAGE" --destination "$MOUNT_DIR"
python3 -I -B -X utf8 "$VERIFY" macos-app --path "$MOUNT_DIR/Lizi Studio.app"
codesign --verify --deep --strict "$MOUNT_DIR/Lizi Studio.app"
hdiutil detach "$MOUNT_DIR"
MOUNTED=0

MANIFEST="SHA256SUMS-macos-${ARCH_LABEL}.txt"
python3 -I -B -X utf8 "$VERIFY" manifest --directory "$ASSETS_DIR" --name "$MANIFEST" "$DMG_NAME"

# The old app and release assets remain available until verification succeeds.
if [[ -e "$APP_DIR" ]]; then
  mv "$APP_DIR" "$APP_BACKUP"
  APP_BACKED_UP=1
fi
mv "$STAGED_APP" "$APP_DIR"
APP_INSTALLED=1
python3 -I -B -X utf8 "$VERIFY" publish --stage "$ASSETS_DIR" --destination "$RELEASE_DIR" --manifest "$MANIFEST"
PUBLISH_COMPLETE=1
echo "[macOS Package] Verified DMG: $RELEASE_DIR/$DMG_NAME"
echo "[macOS Package] Verified checksums: $RELEASE_DIR/$MANIFEST"
