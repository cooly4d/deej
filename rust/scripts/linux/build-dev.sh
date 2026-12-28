#!/bin/sh
# Builds deej with debug logs on stderr. Output: rust/dist/deej-dev
set -e
cd "$(dirname "$0")/../.."

echo 'Building deej (Rust, development)...'
DEEJ_BUILD_TYPE=dev cargo build --release --locked --bin deej --target-dir target
mkdir -p dist
cp target/release/deej dist/deej-dev
echo 'Done.'
