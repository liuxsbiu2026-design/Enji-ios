#!/usr/bin/env bash
set -euo pipefail

# One-click macOS environment setup & iOS (.ipa) build script for Enji Music.
# Requirements: macOS with Xcode 26+ (iOS SDK installed).

if [[ "$(uname -s)" != "Darwin" ]]; then
  echo "Error: iOS (.ipa) packaging with Bern requires macOS with Xcode." >&2
  exit 1
fi

if ! command -v xcodebuild >/dev/null 2>&1; then
  echo "Error: Xcode is not installed or xcode-select is not configured." >&2
  exit 1
fi

if ! command -v rustup >/dev/null 2>&1; then
  echo "Installing rustup..."
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none --profile minimal
  export PATH="$HOME/.cargo/bin:$PATH"
fi

echo "Installing Rust targets (wasm32 + iOS device/simulator)..."
rustup target add wasm32-unknown-unknown aarch64-apple-ios aarch64-apple-ios-sim

echo "Running enji-core unit tests..."
cargo test -p enji-core --lib

rev="$(sed -n '/^bern = /s/.*rev = "\([^"]*\)".*/\1/p' Cargo.toml)"
if [[ -z "$rev" ]]; then
  echo "Error: Could not extract pinned Bern commit from Cargo.toml." >&2
  exit 1
fi

echo "Installing bern-cli @ ${rev}..."
cargo install --locked --force --git https://github.com/AimesSoft/Bern.git --rev "$rev" bern-cli

echo "Checking environment with bern doctor..."
bern doctor || true

echo "Building iOS IPA..."
bern package --target ios

echo "Done! Generated package(s):"
ls -lh target/bern/dist/
