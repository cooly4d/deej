#!/bin/sh
set -e
scripts=$(dirname "$0")

echo 'Building deej (Rust, all)...'
"$scripts/build-dev.sh"
"$scripts/build-release.sh"
