#!/usr/bin/env bash
set -euo pipefail

CALLS="${1:-100,500,1000,5000}"
MODE="${2:-media}"
OUT="${3:-loadtest-results.json}"

cargo run --release -p pbx-loadtest -- --calls "$CALLS" --mode "$MODE" --json-out "$OUT"
