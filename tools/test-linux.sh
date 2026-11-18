#!/bin/bash
# Unit tests on Linux (WSL), where the libc-backed code paths (threads, mmap,
# mallinfo) actually run. Target dir on the Linux filesystem for speed.
set -uo pipefail
[ -f "$HOME/.cargo/env" ] && . "$HOME/.cargo/env"
cd "$(dirname "$0")/.."
# The static C libraries (tools/build-deps.sh host) on the Linux filesystem too.
export SONIX_DEPS="${SONIX_DEPS:-$HOME/sonix-deps}"
CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/sonix-rust-host}" cargo test -q --workspace "$@" 2>&1 |
	grep -E "test result|error|panicked|FAILED|warning|-->"
exit "${PIPESTATUS[0]}"
