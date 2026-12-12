#!/usr/bin/env bash
# Runs a subset of mimalloc-bench benchmarks against kjmalloc, system malloc,
# mimalloc, and jemalloc. Cross-platform: Linux uses LD_PRELOAD, macOS uses
# DYLD_INSERT_LIBRARIES (interposers wired in src/cffi.rs).
#
# Requires `bench/setup.sh` to have been run.
#
# Env:
#   REPEATS  number of repeats per (bench, alloc) pair (default 3)
#   OUT      output log file (default .local/bench_results/<date>-<host>.txt)
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BUILD="$ROOT/../mimalloc-bench/build"
REPEATS=${REPEATS:-3}

case "$OSTYPE" in
  darwin*)
    EXT=dylib
    PRELOAD_VAR=DYLD_INSERT_LIBRARIES
    MI_LIB=$(ls /opt/homebrew/lib/libmimalloc.dylib 2>/dev/null || true)
    JE_LIB=$(ls /opt/homebrew/lib/libjemalloc.dylib 2>/dev/null || true)
    TIME=/usr/bin/time
    HOST=$(hostname -s)
    ;;
  linux*)
    EXT=so
    PRELOAD_VAR=LD_PRELOAD
    MI_LIB=$(ldconfig -p | awk '/libmimalloc\.so/ {print $NF; exit}')
    JE_LIB=$(ldconfig -p | awk '/libjemalloc\.so/ {print $NF; exit}')
    TC_LIB=$(ldconfig -p | awk '/libtcmalloc_minimal\.so/ {print $NF; exit}')
    TIME=$(command -v /usr/bin/time)
    HOST=$(hostname)
    ;;
  *) echo "unsupported OS: $OSTYPE" >&2; exit 2 ;;
esac

KJ="$ROOT/target/release/libkjmalloc.$EXT"
[ -f "$KJ" ] || { echo "missing $KJ — run bench/setup.sh first" >&2; exit 2; }

OUT="${OUT:-$ROOT/.local/bench_results/$(date +%F)-$HOST.txt}"
mkdir -p "$(dirname "$OUT")"

run() {                                    # <label> <libpath-or-empty> <cmd...>
  local label=$1 lib=$2; shift 2
  local env=""
  [ -n "$lib" ] && env="$PRELOAD_VAR=$lib"
  printf "%-6s " "$label"
  env $env $TIME "$@" 2>&1 \
    | awk '
        /real/              {t=$1}
        /Throughput/        {tp=$3}
        /free\/sec/         {rs=$0}
        /peak memory/       {peak=$1}
        END {
          if (tp)      printf "throughput=%s ops/s  real=%ss  peak=%sB\n", tp, t, peak;
          else if (rs) printf "%s  real=%ss\n", rs, t;
          else         printf "real=%ss  peak=%sB\n", t, peak;
        }'
}

bench() {
  echo; echo "=== $* ==="
  for _ in $(seq 1 $REPEATS); do
    run sys "" "$@"
    run kj  "$KJ" "$@"
    [ -n "${MI_LIB:-}" ] && run mi "$MI_LIB" "$@"
    [ -n "${JE_LIB:-}" ] && run je "$JE_LIB" "$@"
    [ -n "${TC_LIB:-}" ] && run tc "$TC_LIB" "$@"
  done
}

{
  echo "# kjmalloc bench run"
  echo "# host:    $HOST"
  echo "# date:    $(date -u +%FT%TZ)"
  echo "# os:      $(uname -a)"
  echo "# cpu:     $(uname -m)"
  if [ "$EXT" = so ]; then
    grep -m1 'model name' /proc/cpuinfo 2>/dev/null || true
    echo "# cores:   $(nproc)"
  else
    sysctl -n machdep.cpu.brand_string 2>/dev/null || true
    echo "# cores:   $(sysctl -n hw.physicalcpu) physical / $(sysctl -n hw.logicalcpu) logical"
  fi
  echo "# repeats: $REPEATS"
  echo "# mi:      ${MI_LIB:-not-found}"
  echo "# je:      ${JE_LIB:-not-found}"
  [ -n "${TC_LIB:-}" ] && echo "# tc:      $TC_LIB"

  cd "$BUILD" || { echo "build dir missing: $BUILD" >&2; exit 1; }

  bench ./cfrac 17545186520507317056371138836327483792789528
  bench ./mstress 8 400 50
  bench ./xmalloc-test -w 4 -t 5 -s 64
  bench ./alloc-test 4
  bench ./larson 5 8 1000 1000 50 1 4
  bench ./malloc-large
  bench ./cache-thrash 4 1000 1 2000000
} | tee "$OUT"

echo
echo "wrote $OUT"
