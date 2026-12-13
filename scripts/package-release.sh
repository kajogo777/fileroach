#!/usr/bin/env bash
set -euo pipefail

if [[ $# -ne 3 ]]; then
    echo 'Usage: scripts/package-release.sh PLATFORM TAG OUTPUT_DIR' >&2
    exit 2
fi

platform=$1
tag=$2
if [[ ! $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Expected a version tag such as v0.1.0, got $tag" >&2
    exit 2
fi

mkdir -p "$3"
output=$(cd "$3" && pwd -P)
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)
scratch=$(mktemp -d)
scratch=$(cd "$scratch" && pwd -P)
trap 'rm -rf "$scratch"' EXIT
stage="$scratch/bundle"
mkdir -p "$stage"
archive="fileroach-$tag-$platform.tar.gz"
smoke_key="AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE="
build_cache=${FILEROACH_RELEASE_CACHE:-"$scratch/cache"}
mkdir -p "$build_cache/cargo"
build_cache=$(cd "$build_cache" && pwd -P)

case "$platform" in
    linux-x86_64 | linux-aarch64)
        case "$platform" in
            linux-x86_64)
                docker_platform=linux/amd64
                target=x86_64-unknown-linux-musl
                digest=sha256:2249050332b405613b17fa96bef438b9b92569d76b3e1f64cbb7fb603abb713d
                ;;
            linux-aarch64)
                docker_platform=linux/arm64
                target=aarch64-unknown-linux-musl
                digest=sha256:df077ff90e524c878cb6d0fec884856af9ebda7512988db2f4211b8ed8131107
                ;;
        esac
        image="docker.io/library/rust:1.93.1-alpine@$digest"
        docker run --rm --platform "$docker_platform" \
            --user "$(id -u):$(id -g)" \
            --mount "type=bind,src=$repo,dst=/src,readonly" \
            --mount "type=bind,src=$scratch,dst=/out" \
            --mount "type=bind,src=$build_cache,dst=/cache" \
            --env CARGO_HOME=/cache/cargo \
            --env RUSTFLAGS='-C target-feature=+crt-static' \
            --workdir /src "$image" sh -eu -c '
                cargo build --locked -p fileroach-cli --release --target "$2" --target-dir /cache/target
                binary="/cache/target/$2/release/fileroach"
                readelf -l "$binary" >/out/program-headers
                if grep -q "^[[:space:]]*INTERP" /out/program-headers; then
                    echo "The Linux release binary requires a dynamic loader" >&2
                    exit 1
                fi
                readelf -d "$binary" >/out/dynamic-section
                if grep -q "(NEEDED)" /out/dynamic-section; then
                    echo "The Linux release binary requires shared libraries" >&2
                    exit 1
                fi
                if [ "$("$binary" --version)" != "fileroach ${1#v}" ]; then
                    echo "Executable version does not match $1" >&2
                    exit 1
                fi
                mkdir -p /out/local
                printf "[peers.smoke]\npublic_key = \"%s\"\nendpoint = \"fileroach://localhost:40441\"\n[roots.smoke]\nlocal = \".\"\npeer = \"smoke\"\n" "$3" >/out/local/fileroach.toml
                "$binary" config --config /out/local/fileroach.toml --root smoke >/dev/null
                cp "$binary" /out/bundle/fileroach
            ' -- "$tag" "$target" "$smoke_key"
        ;;
    macos-x86_64 | macos-aarch64)
        case "$platform" in
            macos-x86_64) arch=x86_64 ;;
            macos-aarch64) arch=arm64 ;;
        esac
        if [[ "$(uname -s)-$(uname -m)" != "Darwin-$arch" ]]; then
            echo "$platform requires a matching macOS host" >&2
            exit 2
        fi
        if [[ -n ${FILEROACH_RELEASE_CACHE:-} ]]; then
            export CARGO_HOME="$build_cache/cargo"
        fi
        cargo build -p fileroach-cli --manifest-path "$repo/Cargo.toml" --locked --release --target-dir "$build_cache/target"
        binary="$build_cache/target/release/fileroach"
        if [[ "$("$binary" --version)" != "fileroach ${tag#v}" ]]; then
            echo "Executable version does not match $tag" >&2
            exit 1
        fi
        mkdir -p "$scratch/local"
        printf '[peers.smoke]\npublic_key = "%s"\nendpoint = "fileroach://localhost:40441"\n[roots.smoke]\nlocal = "."\npeer = "smoke"\n' "$smoke_key" >"$scratch/local/fileroach.toml"
        "$binary" config --config "$scratch/local/fileroach.toml" --root smoke >/dev/null
        cp "$binary" "$stage/fileroach"
        ;;
    *)
        echo "Unsupported release platform $platform" >&2
        exit 2
        ;;
esac

cp "$repo/LICENSE" "$repo/README.md" "$stage"
tar -C "$stage" -czf "$scratch/$archive" fileroach LICENSE README.md
mv "$scratch/$archive" "$output/$archive"
