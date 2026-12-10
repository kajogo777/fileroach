#!/bin/sh
set -eu

fail() {
    printf 'fileroach: %s\n' "$*" >&2
    exit 1
}

kill_task() {
    kill -KILL "-$1" 2>/dev/null || kill -KILL "$1" 2>/dev/null || :
}

stop_child() {
    if [ -n "$timer_pid" ]; then
        kill "$timer_pid" 2>/dev/null || :
        wait "$timer_pid" 2>/dev/null || :
        timer_pid=
    fi
    if [ -n "$child_pid" ]; then
        kill_task "$child_pid"
        wait "$child_pid" 2>/dev/null || :
        child_pid=
    fi
}

bounded_output() {
    output=$1
    bytes=$2
    shift 2
    completion="$scratch/task-status"
    : >"$completion"
    set -- sh -c '
        completion=$1
        bytes=$2
        shift 2
        # sh uses file-size blocks of 512 or 1024 bytes, depending on the OS.
        ulimit -f "$((bytes / 1024))" || exit 1
        exit_status=0
        "$@" || exit_status=$?
        printf "%s\n" "$exit_status" >"$completion"
        # Retain the group leader until any descendants have been stopped.
        kill -KILL "-$$"
    ' sh "$completion" "$bytes" "$@"
    if [ "$job_control" = true ]; then
        set -m
    else
        set -- setsid "$@"
    fi
    "$@" </dev/null >"$output" 2>/dev/null &
    child_pid=$!
    if [ "$job_control" = true ]; then set +m; fi
    (
        sleep 120 &
        sleeper=$!
        trap 'kill "$sleeper" 2>/dev/null || :; wait "$sleeper" 2>/dev/null || :; exit 0' HUP INT TERM
        wait "$sleeper" || exit 0
        kill_task "$child_pid"
    ) &
    timer_pid=$!
    wait "$child_pid" 2>/dev/null || :
    child_pid=
    stop_child
    IFS= read -r exit_status <"$completion" || exit_status=1
    return "$exit_status"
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
    status=$(ulimit -f "$((limit / 1024))" &&
        exec curl --disable --silent --show-error --location --proto '=https' --proto-redir '=https' \
        --max-time 120 --max-filesize "$limit" --output "$file" --write-out '%{http_code}' \
        "https://github.com/$repo/releases/$release_path/$asset") ||
        fail "Could not download $asset."
    case "$status" in
        200) ;;
        401 | 403 | 404 | 5??)
            command -v gh >/dev/null 2>&1 ||
                fail 'Release access requires the GitHub CLI. Install gh and run gh auth login.'
            rm -f "$file"
            set -- release download
            if [ "$release" != latest ]; then
                set -- "$@" "$release"
            fi
            bounded_output "$file" "$limit" gh "$@" --repo "$repo" --pattern "$asset" --output - ||
                fail "Could not download $asset. Check your GitHub login, release access, and asset size."
            ;;
        *) fail "Could not download $asset (HTTP $status)." ;;
    esac
    [ -f "$file" ] && [ "$(wc -c < "$file")" -le "$limit" ] ||
        fail "Missing or oversized release asset $asset."
}

verify_manifest() {
    cat >"$scratch/release-key.pem" <<'PEM'
-----BEGIN PUBLIC KEY-----
MIIBojANBgkqhkiG9w0BAQEFAAOCAY8AMIIBigKCAYEAz9BF9GenFE47F6g2G8or
ZKplnftB6cE+V9tv7Xo43vajosr13i3QwqkqT7uBaD1/WNjqq6Zzw7zisNX7Zd1m
kNziZ2rekeXTuyzH/Npz9H+hQoiQCWeF5B3gZiqRIzgF9J0CKMHG5GYF0lsS2zUK
Tslc8ULxjAcspCucYNg+ZhzpsKdUXsHVpv8eKumN6Ip/nQh8i2D9a0p0UIxq2BnH
iHPVPmJI8Jsp7M7E2bk9OlfAcOESBAYbveHJpg9SJ4oWdZUuaslTNHhthuUk98lA
qI332wZOm4EgLJENEyDGcbQEbw298zRhd4inx5lnuCfIGRB3sgKksGUokX+PjFH1
yyY5WoLSxVt7++g0w8QRxKiC/TIJWVkmiAjT+afLZP8RlXDaQdqJm97sghrRKgrj
KtFdaXFE8R8D42bKt7ksIgL2nViWwejvTmjFhGfPivC0QiC7IPmq6DsqUkSbCmvF
JqIO0wGN0AfNDbu2xBnPSSS4U6mbaCssINKWIOGJ39drAgMBAAE=
-----END PUBLIC KEY-----
PEM
    openssl dgst -sha256 -verify "$scratch/release-key.pem" \
        -signature "$scratch/SHA256SUMS.sig" "$scratch/SHA256SUMS" >/dev/null 2>&1 ||
        fail 'The release manifest signature does not match the trusted Fileroach key.'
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
    job_control=false
    if [ "$(uname -s)" = Darwin ]; then
        # macOS sh can launch a separate process group without a controlling tty.
        job_control=true
    else
        command -v setsid >/dev/null 2>&1 || fail 'Install setsid to safely run the installer on Linux.'
        set +m
    fi
    command -v curl >/dev/null 2>&1 || fail 'Install curl and try again.'
    command -v openssl >/dev/null 2>&1 || fail 'Install openssl to verify Fileroach releases.'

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
    child_pid=
    timer_pid=
    trap 'stop_child; if [ -n "$staged" ]; then rm -f "$staged"; fi; rm -rf "$scratch"' 0
    trap 'exit 1' HUP INT TERM

    download latest SHA256SUMS 65536
    download latest SHA256SUMS.sig 1024
    verify_manifest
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
    bounded_output "$scratch/release.tar" 68157440 gzip -dc "$scratch/$archive" ||
        fail "Could not decompress $archive within the size and time limits."
    bounded_output "$scratch/listing" 8192 tar -tvf "$scratch/release.tar" fileroach ||
        fail "Invalid fileroach archive $archive."
    awk 'NR == 1 && /^-/ { regular = 1 } END { exit !(NR == 1 && regular) }' "$scratch/listing" ||
        fail "Expected one regular fileroach executable in $archive."

    mkdir -p "$install_dir"
    staged=$(mktemp "$install_dir/.fileroach.XXXXXXXX")
    bounded_output "$staged" 67108864 tar -xOf "$scratch/release.tar" fileroach ||
        fail "Could not extract fileroach from $archive."
    [ "$(wc -c < "$staged")" -le 67108864 ] || fail "Fileroach executable is too large."
    chmod 755 "$staged"
    bounded_output "$scratch/version" 1024 "$staged" --version ||
        fail "Could not run the binary from $archive."
    actual_version=$(cat "$scratch/version")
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
