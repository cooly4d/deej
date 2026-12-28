#!/bin/sh
# Builds deej for releases, logging to logs/. Output: rust/dist/deej-release
set -e
cd "$(dirname "$0")/../.."

echo 'Building deej (Rust, release)...'
DEEJ_BUILD_TYPE=release cargo build --release --locked --bin deej --target-dir target
mkdir -p dist
cp target/release/deej dist/deej-release
echo 'Done.'
