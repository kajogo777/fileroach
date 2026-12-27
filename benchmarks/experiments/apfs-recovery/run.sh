#!/bin/bash
# Run from the repository root on an APFS Mac with diskutil image and Python 3.11+.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p benchmark-results
out=$(mktemp -d "$PWD/benchmark-results/apfs-XXXXXX")
echo "Saving results in $out"
work="$out/work"
mkdir "$work"
git archive v0.9.0 Cargo.lock Cargo.toml crates examples README.md | tar -xf - -C "$work"
cp "$here"/*.py "$work/"
build_variant() {
    cargo build --manifest-path "$work/Cargo.toml" --locked --release -p fileroach-cli --features fault-injection
    cp "$work/target/release/fileroach" "$work/$1"
}
build_variant baseline
git diff --binary v0.9.0 HEAD -- Cargo.toml Cargo.lock crates examples | (cd "$work" && git apply)
build_variant candidate
(cd "$work" && git apply "$here/stop-test.patch")
build_variant stop
(cd "$work" && shasum -a 256 baseline candidate stop) > "$out/binary-hashes.txt"
python3 "$work/disk_cut.py" 2 | tee "$out/cuts.jsonl"
python3 "$work/contention.py" 2048 idle baseline candidate candidate baseline idle | tee "$out/load.jsonl"
python3 "$work/busy_cut.py" | tee "$out/busy.jsonl"
python3 "$work/summarize.py" "$out"
rm -rf "$work/target"
