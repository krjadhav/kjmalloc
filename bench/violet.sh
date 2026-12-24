#!/usr/bin/env bash
# Compare both fixed-region heaps with the same host compiler and harness.
set -euo pipefail
cd "$(dirname "$0")/.."
os=${1:-../VioletOS}
runtime="$os/runtime/open/heap.rs"
if [[ ! -r "$runtime" ]]; then
    echo "Usage: $0 /path/to/VioletOS" >&2
    exit 1
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# The host harness needs its system allocator for pool storage and printing.
# Leave the explicit HEAP instance and enable the manager's byte counter.
sed '/^#\[global_allocator\]$/d' "$runtime" > "$work/runtime.rs"
cp src/violet.rs "$work/kjmalloc.rs"
rustc --version
git -C "$os" rev-parse --short HEAD 2>/dev/null || true
for heap in runtime kjmalloc; do
    printf '#[path = "%s.rs"] pub mod violet;\n' "$heap" > "$work/lib.rs"
    rustc --edition 2021 -O --cfg heap_free --crate-name kjmalloc --crate-type rlib \
        "$work/lib.rs" -o "$work/libkjmalloc.rlib"
    rustc --edition 2021 -O --extern kjmalloc="$work/libkjmalloc.rlib" \
        examples/violet_metrics.rs -o "$work/metrics"
    echo "$heap"
    "$work/metrics"
done
