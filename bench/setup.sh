#!/usr/bin/env bash
# One-time setup: clone mimalloc-bench next to this repo, install the comparison
# allocators (mimalloc, jemalloc, tcmalloc), and build the benchmark binaries
# we exercise. Idempotent: skips work that is already done.
#
# Works on:
#   - Ubuntu / Debian / WSL2 Ubuntu (apt)
#   - macOS (brew)
#
# Usage:
#   bench/setup.sh           # subset (cfrac mstress xmalloc-test alloc-test larson malloc-large cache-scratch)
#   bench/setup.sh --full    # delegate to ./build-bench-env.sh all (installs Redis, rocksdb, bazel, every allocator)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
PARENT="$(dirname "$ROOT")"
BENCH="$PARENT/mimalloc-bench"
MODE="${1:-subset}"

echo "[setup] repo root:          $ROOT"
echo "[setup] mimalloc-bench dir: $BENCH"
echo "[setup] mode:               $MODE"

# ---- OS detection -------------------------------------------------------
case "$OSTYPE" in
  darwin*) OS=mac ;;
  linux*)  OS=linux ;;
  *) echo "[setup] unsupported OS: $OSTYPE" >&2; exit 2 ;;
esac

# ---- Dependencies -------------------------------------------------------
if [ "$OS" = linux ]; then
  echo "[setup] installing apt deps (sudo required)..."
  sudo apt-get update -qq
  sudo apt-get install -y -qq \
    build-essential cmake ninja-build git curl time \
    libmimalloc-dev libjemalloc-dev libtcmalloc-minimal4 \
    python3
elif [ "$OS" = mac ]; then
  echo "[setup] installing brew deps..."
  brew install -q cmake ninja mimalloc jemalloc coreutils gnu-time || true
fi

# ---- Rust toolchain -----------------------------------------------------
if ! command -v cargo >/dev/null; then
  echo "[setup] installing rustup..."
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi

# ---- Clone mimalloc-bench ------------------------------------------------
if [ ! -d "$BENCH" ]; then
  echo "[setup] cloning mimalloc-bench into $BENCH..."
  git clone --depth 1 https://github.com/daanx/mimalloc-bench "$BENCH"
fi

# ---- Build benchmark binaries -------------------------------------------
if [ "$MODE" = "--full" ]; then
  echo "[setup] running mimalloc-bench build-bench-env.sh all (slow: 30-60 min)..."
  ( cd "$BENCH" && ./build-bench-env.sh all )
else
  echo "[setup] cmake-building bench subset..."
  mkdir -p "$BENCH/build"
  ( cd "$BENCH/build" \
    && cmake -GNinja -DCMAKE_BUILD_TYPE=Release ../bench \
    && ninja cfrac mstress xmalloc-test alloc-test larson cache-scratch cache-thrash malloc-large rptest )
fi

# ---- Build kjmalloc cdylib ----------------------------------------------
echo "[setup] building kjmalloc (release, preload feature)..."
( cd "$ROOT" && cargo build --release --features preload )

cat <<EOF

[setup] done.
Next:  REPEATS=5 bench/run.sh
Raw logs:  .local/bench_results/
EOF
