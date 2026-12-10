#!/bin/sh
set -eu

fail() {
    printf 'fileroach: %s\n' "$*" >&2
    exit 1
}

download() {
    release=$1
    asset=$2
    limit=$3
    case "$release" in
        latest) release_path=latest/download ;;
        *) release_path=download/$release ;;
    esac
    file="$scratch/$asset"
    status=$(curl --disable --silent --show-error --location --proto '=https' --proto-redir '=https' \
        --max-time 120 --max-filesize "$limit" --output "$file" --write-out '%{http_code}' \
        "https://github.com/$repo/releases/$release_path/$asset") ||
        fail "Could not download $asset."
    case "$status" in
        200) ;;
        404)
            command -v gh >/dev/null 2>&1 ||
                fail 'Release access requires the GitHub CLI. Install gh and run gh auth login.'
            rm -f "$file"
            set -- release download
            if [ "$release" != latest ]; then
                set -- "$@" "$release"
            fi
            gh "$@" --repo "$repo" --pattern "$asset" --dir "$scratch" ||
                fail "Could not download $asset. Check your GitHub login and repository access."
            ;;
        *) fail "Could not download $asset (HTTP $status)." ;;
    esac
    [ -f "$file" ] && [ "$(wc -c < "$file")" -le "$limit" ] ||
        fail "Missing or oversized release asset $asset."
}

confirm_install() {
    action=Install
    if [ -f "$destination" ]; then
        action='Replace the existing binary with'
    fi
    printf '%s Fileroach %s (%s) at %s? [y/N] ' \
        "$action" "${tag#v}" "$platform" "$destination" >/dev/tty
    IFS= read -r answer </dev/tty || answer=
    case "$answer" in
        y | Y | [yY][eE][sS]) ;;
        *) printf 'Installation cancelled.\n'; exit 0 ;;
    esac
}

install_fileroach() {
    assume_yes=false
    case "$#:${1:-}" in
        0:) ;;
        1:--yes) assume_yes=true ;;
        *) fail 'Usage: sh install.sh [--yes]' ;;
    esac
    if [ "$assume_yes" = false ] && ! ( : </dev/tty ) 2>/dev/null; then
        fail 'Installation needs a terminal for approval. For automation, pass --yes to the installer.'
    fi
    repo=kajogo777/fileroach
    case "$(uname -s):$(uname -m)" in
        Darwin:arm64) platform=macos-aarch64 ;;
        Darwin:x86_64) platform=macos-x86_64 ;;
        Linux:aarch64 | Linux:arm64) platform=linux-aarch64 ;;
        Linux:x86_64) platform=linux-x86_64 ;;
        *) fail 'Choose a release for macOS or Linux on ARM64 or x86-64.' ;;
    esac
    command -v curl >/dev/null 2>&1 || fail 'Install curl and try again.'

    install_dir=${FILEROACH_INSTALL_DIR:-"$HOME/.local/bin"}
    case "$install_dir" in
        /*) ;;
        *) install_dir="$(pwd -P)/$install_dir" ;;
    esac
    destination="$install_dir/fileroach"
    if [ -L "$destination" ] || { [ -e "$destination" ] && [ ! -f "$destination" ]; }; then
        fail "Choose an install directory without a link or directory at $destination."
    fi
    umask 077
    scratch=$(mktemp -d "${TMPDIR:-/tmp}/fileroach-install.XXXXXXXX")
    staged=
    trap 'if [ -n "$staged" ]; then rm -f "$staged"; fi; rm -rf "$scratch"' 0
    trap 'exit 1' HUP INT TERM

    download latest SHA256SUMS 65536
    selection=$(awk -v platform="$platform" '
        $2 ~ ("^fileroach-v(0|[1-9][0-9]*)[.](0|[1-9][0-9]*)[.](0|[1-9][0-9]*)-" platform "[.]tar[.]gz$") {
            if (length($1) != 64 || $1 ~ /[^[:xdigit:]]/) exit 1
            checksum = tolower($1)
            archive = $2
            matches++
        }
        END {
            if (matches != 1) exit 1
            print checksum, archive
        }
    ' "$scratch/SHA256SUMS") || fail "The latest release needs one verified archive for $platform."
    expected=${selection%% *}
    archive=${selection#* }
    tag=${archive#fileroach-}
    tag=${tag%-"$platform".tar.gz}
    if [ "$assume_yes" = false ]; then
        confirm_install
    fi
    download "$tag" "$archive" 67108864

    if command -v sha256sum >/dev/null 2>&1; then
        digest=$(sha256sum < "$scratch/$archive")
    elif command -v shasum >/dev/null 2>&1; then
        digest=$(shasum -a 256 < "$scratch/$archive")
    else
        fail 'Install sha256sum or shasum and try again.'
    fi
    [ "${digest%% *}" = "$expected" ] || fail "Checksum mismatch for $archive."
    member=$(tar -tvzf "$scratch/$archive" fileroach) || fail "Missing fileroach from $archive."
    printf '%s\n' "$member" | awk 'NR == 1 && /^-/ { regular = 1 } END { exit !(NR == 1 && regular) }' ||
        fail "Expected one regular fileroach executable in $archive."

    mkdir -p "$install_dir"
    staged=$(mktemp "$install_dir/.fileroach.XXXXXXXX")
    tar -xOzf "$scratch/$archive" fileroach > "$staged" ||
        fail "Could not extract fileroach from $archive."
    chmod 755 "$staged"
    actual_version=$("$staged" --version) || fail "Could not run the binary from $archive."
    [ "$actual_version" = "fileroach ${tag#v}" ] ||
        fail "The downloaded binary does not match $tag."
    mv -f "$staged" "$destination"
    staged=
    printf 'Verified and installed Fileroach %s at %s\n' "${tag#v}" "$destination"
    if [ "$(command -v fileroach 2>/dev/null || true)" != "$destination" ]; then
        printf 'Put %s first on PATH to use this installation.\n' "$install_dir"
    fi
}

install_fileroach "$@"
