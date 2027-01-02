#!/usr/bin/env bash
# Builds and signs "Ladder AI Helper.app" into <target>/bundle/.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
if [[ -z "${CODESIGN_IDENTITY:-}" || "${CODESIGN_IDENTITY}" == "-" ]]; then
  echo "error: set CODESIGN_IDENTITY to a stable identity, e.g." >&2
  echo "  CODESIGN_IDENTITY='ByteBoy Local Signing' $0" >&2
  echo "Create one with scripts/create-codesign-identity.sh." >&2
  exit 1
fi
cd "$ROOT"
# Ask cargo where the binary landed: a configured build target or target-dir moves it.
BIN="$(cargo build --release -p ladder --message-format=json-render-diagnostics | /usr/bin/python3 -I -c '
import json,sys
for line in sys.stdin:
    m=json.loads(line)
    if m.get("reason")=="compiler-artifact" and m.get("target",{}).get("name")=="ladder" and m.get("executable"):
        print(m["executable"])
')"
TARGET="$(cargo metadata --format-version 1 --no-deps | /usr/bin/python3 -I -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])')"
APP="$TARGET/bundle/Ladder AI Helper.app"
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp "$BIN" "$APP/Contents/MacOS/ladder"
cp app/AppIcon.icns "$APP/Contents/Resources/AppIcon.icns"
cp app/Info.plist "$APP/Contents/Info.plist"
# The local identity lives in a keychain that is unlocked only to sign.
KEYCHAIN="$HOME/Library/Keychains/byteboy-signing.keychain-db"
if [[ "$CODESIGN_IDENTITY" == "ByteBoy Local Signing" && -f "$KEYCHAIN" ]]; then
  trap 'security lock-keychain "$KEYCHAIN"' EXIT
  security unlock-keychain "$KEYCHAIN" >&2
fi
codesign --force --sign "$CODESIGN_IDENTITY" --options runtime --timestamp=none "$APP"
codesign --verify --deep --strict "$APP"
echo "$APP"
