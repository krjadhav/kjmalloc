#!/usr/bin/env bash
# One-shot: clone kjmalloc + mimalloc-bench, build every comparison allocator,
# register kjmalloc as "kj" in mimalloc-bench's bench.sh, run the full
# benchmark suite, and tee the entire log to a single results file.
#
# Usage (from an empty working directory, Ubuntu/Debian/WSL2):
#   curl -sSL https://raw.githubusercontent.com/krjadhav/kjmalloc/main/bench/full-bench.sh | bash
# or:
#   git clone https://github.com/krjadhav/kjmalloc && kjmalloc/bench/full-bench.sh
#
# What it does (idempotent — safe to re-run):
#   1. apt-install build deps
#   2. git-clone kjmalloc (if missing) and mimalloc-bench (if missing) side-by-side
#   3. patch mimalloc-bench/bench.sh to register "kj" as a first-class allocator
#   4. run mimalloc-bench/build-bench-env.sh all          (~30–60 min, 25 GB)
#   5. cargo build --release --features preload           (kjmalloc)
#   6. cd mimalloc-bench/out/bench && ../../bench.sh --procs=$(nproc) --repeats=3 allt sys mi je tc kj
#   7. tee the log to kjmalloc-full-bench-<host>-<date>.log
set -euo pipefail

STAGE() { printf '\n\033[1;36m[%s] %s\033[0m\n' "$(date +%H:%M:%S)" "$*"; }

if [ "$(uname -s)" != "Linux" ]; then
  echo "This script is Linux-only. On macOS use bench/setup.sh + bench/run.sh." >&2
  exit 2
fi

# Warn (hard) when run from a Windows mount under WSL. /mnt/c and friends
# are NTFS backthrough — 10-100x slower, drop exec bits, and will make
# build-bench-env.sh take hours or fail.
case "$(pwd)" in
  /mnt/[a-z]/*)
    echo "ERROR: running from a Windows mount ($(pwd))." >&2
    echo "Move to a WSL-native path first:" >&2
    echo "  mkdir -p ~/kjbench && cd ~/kjbench && curl -sSL https://raw.githubusercontent.com/krjadhav/kjmalloc/main/bench/full-bench.sh | bash" >&2
    exit 3
    ;;
esac

# ---- 0. Locate working parent dir ---------------------------------------
# Script might be run via curl|bash (no repo yet) or from inside the repo.
if [ -f "$(dirname "$0")/../Cargo.toml" ] 2>/dev/null; then
  KJ_DIR="$(cd "$(dirname "$0")/.." && pwd)"
  PARENT="$(dirname "$KJ_DIR")"
else
  PARENT="$(pwd)"
  KJ_DIR="$PARENT/kjmalloc"
fi
BENCH_DIR="$PARENT/mimalloc-bench"
HOST="$(hostname)"
DATE="$(date +%F)"
LOG="$PARENT/kjmalloc-full-bench-${HOST}-${DATE}.log"

STAGE "parent dir:       $PARENT"
STAGE "kjmalloc:         $KJ_DIR"
STAGE "mimalloc-bench:   $BENCH_DIR"
STAGE "output log:       $LOG"

# ---- 1. apt deps --------------------------------------------------------
STAGE "installing apt dependencies (sudo)"
sudo -v
# apt-get update may print warnings about third-party PPAs with stale keys
# (gh cli, apt-fast, etc). Those are warnings, not errors; the main Ubuntu
# repos still update and apt-get install still succeeds.
sudo apt-get update || true
sudo apt-get install -y -qq --no-install-recommends \
  build-essential cmake ninja-build git curl wget time pkg-config \
  python3 python3-pip \
  libc6-dev linux-libc-dev \
  bison flex autoconf automake libtool \
  ca-certificates unzip zip

# ---- 2. Clone repos -----------------------------------------------------
if [ ! -d "$KJ_DIR" ]; then
  STAGE "cloning kjmalloc"
  git clone https://github.com/krjadhav/kjmalloc "$KJ_DIR"
else
  STAGE "kjmalloc exists, pulling latest"
  git -C "$KJ_DIR" pull --ff-only || true
fi

if [ ! -d "$BENCH_DIR" ]; then
  STAGE "cloning mimalloc-bench"
  git clone https://github.com/daanx/mimalloc-bench "$BENCH_DIR"
fi

# ---- 3. Rust toolchain --------------------------------------------------
if ! command -v cargo >/dev/null; then
  STAGE "installing rustup"
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi

# ---- 4. Build kjmalloc --------------------------------------------------
STAGE "building kjmalloc (release, preload)"
( cd "$KJ_DIR" && cargo build --release --features preload )
KJ_LIB="$KJ_DIR/target/release/libkjmalloc.so"
[ -f "$KJ_LIB" ] || { echo "missing $KJ_LIB" >&2; exit 3; }

# ---- 5. Patch mimalloc-bench/bench.sh to register "kj" ------------------
STAGE "patching bench.sh to register kj"
BS="$BENCH_DIR/bench.sh"
if ! grep -q '"kj"' "$BS"; then
  cp "$BS" "$BS.orig"
  # (a) add "kj" to the readonly alloc_all list
  sed -i -E 's/^(readonly alloc_all="sys)/\1 kj/' "$BS"
  # (b) register the library path right after the mi3-dbg line
  sed -i "/alloc_lib_add \"mi3-dbg\"/a alloc_lib_add \"kj\"     \"$KJ_LIB\"" "$BS"
  STAGE "patch applied; diff:"
  diff "$BS.orig" "$BS" || true
else
  STAGE "kj already registered in bench.sh"
fi

# ---- 6. Build every allocator + every benchmark -------------------------
if [ ! -d "$BENCH_DIR/extern" ]; then
  STAGE "running build-bench-env.sh all (slow: 30-60 min, writes ~25 GB)"
  ( cd "$BENCH_DIR" && ./build-bench-env.sh all ) 2>&1 | tee -a "$LOG"
else
  STAGE "mimalloc-bench extern/ exists; skipping build-bench-env.sh (delete it to force rebuild)"
fi

# ---- 7. System tuning for repeatable numbers ----------------------------
STAGE "locking cpu governor + disabling boost (best-effort, needs sudo)"
echo performance | sudo tee /sys/devices/system/cpu/cpu*/cpufreq/scaling_governor >/dev/null 2>&1 || true
echo 0           | sudo tee /sys/devices/system/cpu/cpufreq/boost                  >/dev/null 2>&1 || true
# Disable ASLR for stable layout (micro-bench only, re-enabled at end)
ASLR_PREV=$(cat /proc/sys/kernel/randomize_va_space 2>/dev/null || echo 2)
echo 0 | sudo tee /proc/sys/kernel/randomize_va_space >/dev/null 2>&1 || true
trap 'echo $ASLR_PREV | sudo tee /proc/sys/kernel/randomize_va_space >/dev/null 2>&1 || true' EXIT

# ---- 8. Run the full bench ---------------------------------------------
cd "$BENCH_DIR"
# bench.sh must be invoked from out/bench
mkdir -p out/bench
pushd out/bench >/dev/null
PROCS=$(nproc)
STAGE "running bench.sh --procs=$PROCS --repeats=3 allt sys mi je tc kj"
STAGE "this is the big one: expect 30-90 min depending on machine"
../../bench.sh --procs="$PROCS" --repeats=3 allt sys mi je tc kj 2>&1 | tee -a "$LOG"
popd >/dev/null

# ---- 9. Summary ---------------------------------------------------------
STAGE "done."
echo
echo "   log:    $LOG"
echo "   raw:    $BENCH_DIR/out/bench/*.csv"
echo
echo "Share with the author:  cat '$LOG' | gzip > bench.log.gz  &&  send bench.log.gz"
