#!/usr/bin/env bash
# Build the Drivecap MSI installer (per-machine; ADR-0004).
#
# Prerequisites (one-time):
#   dotnet tool install --global wix --version 7.0.0
#   wix eula accept wix7
#   wix extension add --global WixToolset.Util.wixext/7.0.0 WixToolset.UI.wixext/7.0.0
#
# Usage: ./scripts/build-msi.sh

set -euo pipefail

export PATH="$HOME/.cargo/bin:$PATH"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

VERSION=$(grep '^version = ' "$REPO_ROOT/crates/drivecap-cli/Cargo.toml" | head -1 | sed 's/.*"\(.*\)".*/\1/')
OUT="$REPO_ROOT/target/wix/drivecap-${VERSION}-x64.msi"

# Both exes, release, with NO features: the dev-only switches
# (drivecap-cli `dev-helper`, drivecap-investigate `dev`) must never ship.
echo "Building drivecap ${VERSION} release binaries..."
cargo build --release -p drivecap-cli -p drivecap-investigate --manifest-path "$REPO_ROOT/Cargo.toml"

# The shipped helper must reject the dev-helper flags: clap exits 2 on an
# unknown argument. Anything else means a dev build is about to be packaged.
echo "Checking that the release helper rejects dev-only flags..."
set +e
"$REPO_ROOT/target/release/drivecap.exe" helper --once 'C:\' >/dev/null 2>&1
rc=$?
set -e
if [ "$rc" -ne 2 ]; then
  echo "ERROR: 'drivecap.exe helper --once C:\\' exited $rc, expected 2 (rejected). Refusing to package a dev-helper build." >&2
  exit 1
fi
set +e
"$REPO_ROOT/target/release/drivecap-investigate.exe" --demo >/dev/null 2>&1
rc=$?
set -e
if [ "$rc" -ne 2 ]; then
  echo "ERROR: 'drivecap-investigate.exe --demo' exited $rc, expected 2 (rejected). Refusing to package a dev build." >&2
  exit 1
fi

echo "Building MSI at ${OUT}..."
mkdir -p "$REPO_ROOT/target/wix"
wix build -arch x64 \
  -d "Version=${VERSION}" \
  -d "CargoTargetBinDir=$REPO_ROOT/target/release" \
  -b "$REPO_ROOT/crates/drivecap-cli/wix" \
  "$REPO_ROOT/crates/drivecap-cli/wix/main.wxs" \
  -o "${OUT}" \
  -ext WixToolset.Util.wixext \
  -ext WixToolset.UI.wixext

echo "Done. MSI: ${OUT}"
