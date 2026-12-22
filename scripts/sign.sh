#!/bin/bash
# Signs an app: scripts/sign.sh <app> <identity, or - for ad hoc> [--timestamp]
set -euo pipefail
cd "$(dirname "$0")/.."
# The hardened runtime is what Apple asks for. The entitlements let plugins of other developers load.
codesign --force --sign "$2" --identifier io.github.hollarob.lowline --options runtime \
    --entitlements assets/Lowline.entitlements "${3:---timestamp=none}" "$1"
codesign --verify --strict "$1"
