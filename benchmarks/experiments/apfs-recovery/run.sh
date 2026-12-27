#!/bin/bash
# Run from the repository root on an APFS Mac with diskutil image and Python 3.11+.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p benchmark-results
out=$(mktemp -d "$PWD/benchmark-results/apfs-XXXXXX")
echo "Saving results in $out"
work="$out/work"
mkdir -p "$work/base" "$work/current"
git archive v0.9.0 Cargo.lock Cargo.toml crates examples README.md | tar -xf - -C "$work/base"
git archive HEAD Cargo.lock Cargo.toml crates examples README.md | tar -xf - -C "$work/current"
cp "$here"/*.py "$work/"
build_variant() {
    cargo build --manifest-path "$work/$1/Cargo.toml" --target-dir "$work/$1/target" \
        --locked --release -p fileroach-cli --features fault-injection
    cp "$work/$1/target/release/fileroach" "$work/$2"
}
build_variant base baseline
build_variant current candidate
(cd "$work/current" && patch -s -p1 < "$here/stop-test.patch")
build_variant current stop
if cmp -s "$work/baseline" "$work/candidate" || cmp -s "$work/candidate" "$work/stop"; then
    echo "Expected distinct baseline, candidate and instrumented binaries" >&2
    exit 1
fi
(cd "$work" && shasum -a 256 baseline candidate stop) > "$out/binary-hashes.txt"
python3 "$work/disk_cut.py" 2 | tee "$out/cuts.jsonl"
python3 "$work/contention.py" 2048 idle baseline candidate candidate baseline idle | tee "$out/load.jsonl"
python3 "$work/busy_cut.py" | tee "$out/busy.jsonl"
python3 "$work/summarize.py" "$out"
rm -rf "$work/base/target" "$work/current/target"
