#!/bin/sh
set -eu

mount -t devtmpfs none /dev
mount -t proc none /proc
mount -t sysfs none /sys
modprobe virtio_mmio
modprobe virtio_blk
filesystem=ext4
phase=
for arg in $(cat /proc/cmdline); do
    case "$arg" in
        fileroach_phase=*) phase=${arg#fileroach_phase=} ;;
        fixture_fs=btrfs) filesystem=btrfs ;;
    esac
done
if test "$filesystem" = btrfs; then
    modprobe crc32c_cryptoapi
fi
modprobe "$filesystem"
mount -t "$filesystem" /dev/vda /work
mkdir -p /peer
mount -t "$filesystem" /dev/vdb /peer
mkdir -p /tmp

export FILEROACH_STATE_DIR=/work/state

edit() {
    printf 'new a\n' > /work/local/a/file
    printf 'new b\n' > /work/local/b/file
    chmod 700 /work/local/a/file
}

check_old() {
    test "$(cat /peer/a/file)" = 'old a'
    test "$(cat /peer/b/file)" = 'old b'
    test ! -x /peer/a/file
}

check_new() {
    test "$(cat /peer/a/file)" = 'new a'
    test "$(cat /peer/b/file)" = 'new b'
    test -x /peer/a/file
}

configure_sync() {
    cat > /fileroach.toml <<EOF
[roots.project]
local = "$1"
remote = "."
remote_endpoint = "local:$2"
EOF
}

sync_once() {
    configure_sync /work/local /peer
    /fileroach sync --config /fileroach.toml --once
}

seed_files() {
    mkdir -p /work/local/c
    i=0
    while test "$i" -lt 300; do
        printf 'seed %s\n' "$i" > "/work/local/c/file-$i"
        i=$((i + 1))
    done
    chmod 700 /work/local/c/file-0
}

medium_seed_files() {
    mkdir /work/medium /peer/medium
    i=0
    while test "$i" -lt 8; do
        /bin/busybox dd if=/dev/zero of="/work/medium/file-$i" bs=1024 count=768 2>/dev/null
        printf '%s\n' "$i" >> "/work/medium/file-$i"
        i=$((i + 1))
    done
    chmod 700 /work/medium/file-0
    # Persist the source fixture before testing the receiver's durability.
    sync
    configure_sync /work/medium /peer/medium
}

native_config() {
    if test "$3" = listen; then
        printf 'listen = "127.0.0.1:40441"\n'
    fi
    printf '[peers.other]\npublic_key = "%s"\n' "$2"
    if test "$3" = dial; then
        printf 'endpoint = "fileroach://127.0.0.1:40441"\n'
    fi
    printf '[roots.project]\nlocal = "%s"\npeer = "other"\nhistory = true\n' "$1"
}

native_setup() {
    /bin/busybox ip link set lo up
    # The initramfs has no systemd. Use raw synthetic identity bytes inside this
    # disposable VM so each replica has the same identity after the power cut.
    printf '#!/bin/sh\nexec /bin/cat\n' > /bin/systemd-creds
    chmod 700 /bin/systemd-creds
    local_key=$(FILEROACH_STATE_DIR=/work/native-state /fileroach identity)
    peer_key=$(FILEROACH_STATE_DIR=/peer/native-state /fileroach identity)
    native_config "${3:-/work/native}" "$peer_key" "$1" > /local.toml
    native_config "${4:-/peer/native}" "$local_key" "$2" > /peer.toml
}

native_wait() {
    until grep -q "$1" "$2"; do
        kill -0 "$3" || { cat "$2"; exit 1; }
        sleep .02
    done
}

native_listen() {
    FILEROACH_STATE_DIR="$1" FILEROACH_TEST_CRASH_AT="${3:-}" \
        FILEROACH_TEST_CRASH_MARKER=/native-crash \
        /fileroach sync --config "$2" --json >/native-listener.log 2>&1 &
    listener=$!
    native_wait '"type":"listening"' /native-listener.log "$listener"
}

native_once() {
    FILEROACH_STATE_DIR="$1" /fileroach sync --config "$2" --once
}

native_replace() {
    printf 'replacement\n' > /work/native-update
    /bin/busybox dd if=/dev/zero bs=1024 count=96 >> /work/native-update 2>/dev/null
    mv /work/native-update /work/native/file
}

# Exercise both file and directory sync workers on a large replacement.
batch_names="a b c d"
i=0
while test "$i" -lt 36; do
    batch_names="$batch_names extra-$i/item"
    i=$((i + 1))
done

case "$phase" in
    prepare-native)
        mkdir -p /work/native/batch /peer/native
        native_setup dial listen
        printf 'original\n' > /work/native/file
        for name in $batch_names; do
            case "$name" in */*) mkdir -p "/work/native/batch/${name%/*}" ;; esac
            printf 'before %s\n' "$name" > "/work/native/batch/$name"
        done
        native_listen /peer/native-state /peer.toml
        native_once /work/native-state /local.toml
        test "$(cat /peer/native/file)" = original
        ;;
    cut-native-history-delete)
        native_setup dial listen
        /bin/busybox rm /work/native/file
        native_listen /peer/native-state /peer.toml
        native_once /work/native-state /local.toml
        test ! -e /peer/native/file
        ;;
    check-native-history-delete)
        test ! -e /peer/native/file
        native_setup dial listen
        FILEROACH_STATE_DIR=/peer/native-state /fileroach restore --config /peer.toml --deleted -- file
        test "$(cat /peer/native/file)" = original
        ;;
    cut-native-flushed)
        native_setup dial listen
        native_listen /peer/native-state /peer.toml
        FILEROACH_STATE_DIR=/work/native-state /fileroach sync --config /local.toml --json >/native-client.log 2>&1 &
        client=$!
        native_wait '"type":"root_ready"' /native-client.log "$client"
        kill -STOP "$client"
        native_replace
        sync
        kill -CONT "$client"
        /fileroach flush --config /local.toml --timeout 10
        ;;
    cut-native-batch-receipt|cut-native-partial-batch)
        native_setup dial listen
        for name in $batch_names; do
            printf 'installed %s\n' "$name" > "/work/native/batch/$name"
        done
        sync
        fault=receiver.before_ack
        if test "$phase" = cut-native-partial-batch; then fault=receiver.after_batch_swap; fi
        native_listen /peer/native-state /peer.toml "$fault"
        if native_once /work/native-state /local.toml; then exit 1; fi
        test "$(cat /native-crash)" = "$fault"
        ;;
    cut-native-before-send)
        native_setup dial listen
        native_replace
        sync
        native_listen /peer/native-state /peer.toml
        if FILEROACH_TEST_CRASH_AT=checkpoint.before_send FILEROACH_TEST_CRASH_MARKER=/native-crash \
            native_once /work/native-state /local.toml; then exit 1; fi
        test "$(cat /native-crash)" = checkpoint.before_send
        ;;
    cut-native-fresh-batch|cut-native-delete)
        native_setup dial listen
        if test "$phase" = cut-native-fresh-batch; then
            printf 'fresh a\n' > /work/native/fresh-a
            printf 'fresh b\n' > /work/native/fresh-b
            fault=receiver.after_batch_create
        else
            /bin/busybox rm /work/native/file
            fault=receiver.after_delete_rename
        fi
        sync
        native_listen /peer/native-state /peer.toml "$fault"
        if native_once /work/native-state /local.toml; then exit 1; fi
        test "$(cat /native-crash)" = "$fault"
        ;;
    cut-native-seed-data)
        mkdir -p /work/seed /peer/seed
        native_setup dial listen /work/seed /peer/seed
        i=0
        while test "$i" -lt 300; do
            printf 'seed %s\n' "$i" > "/work/seed/file-$i"
            i=$((i + 1))
        done
        sync
        native_listen /peer/native-state /peer.toml receiver.after_seed_data_sync
        FILEROACH_STATE_DIR=/work/native-state /fileroach sync --config /local.toml --json >/native-client.log 2>&1 &
        client=$!
        until test -s /native-crash; do
            kill -0 "$client" || { cat /native-client.log; exit 1; }
            sleep .02
        done
        test "$(cat /native-crash)" = receiver.after_seed_data_sync
        kill "$client"
        ;;
    cut-native-receipt|cut-native-before-mirror|cut-native-after-mirror)
        native_setup dial listen
        case "$phase" in
            cut-native-receipt) fault=receiver.before_ack ;;
            cut-native-before-mirror) fault=checkpoint.before_mirror_commit ;;
            cut-native-after-mirror) fault=checkpoint.after_mirror_commit ;;
        esac
        native_replace
        sync
        native_listen /peer/native-state /peer.toml "$fault"
        if native_once /work/native-state /local.toml; then exit 1; fi
        test "$(cat /native-crash)" = "$fault"
        ;;
    check-native-batch-receipt)
        for name in $batch_names; do
            test "$(cat "/peer/native/batch/$name")" = "installed $name"
        done
        /bin/busybox rm /work/native/batch/a /work/native/batch/d
        native_setup listen dial
        native_listen /work/native-state /local.toml
        native_once /peer/native-state /peer.toml
        test ! -e /peer/native/batch/a
        test ! -e /peer/native/batch/d
        test "$(cat /peer/native/batch/b)" = "installed b"
        test "$(cat /peer/native/batch/c)" = "installed c"
        ;;
    check-native-partial-batch)
        # A power cut may lose the un-fsynced exchange. Recover only a
        # replacement that actually appears on the recovered filesystem.
        installed="$(cat /peer/native/batch/a)"
        case "$installed" in "before a"|"installed a") ;; *) exit 1 ;; esac
        test "$(cat /peer/native/batch/b)" = "before b"
        /bin/busybox rm /work/native/batch/a
        native_setup listen dial
        native_listen /work/native-state /local.toml
        native_once /peer/native-state /peer.toml
        test ! -e /peer/native/batch/a
        test "$(cat /peer/native/batch/b)" = "installed b"
        ;;
    check-native-fresh-batch|check-native-delete)
        if test "$phase" = check-native-fresh-batch; then
            if test -e /peer/native/fresh-a; then test "$(cat /peer/native/fresh-a)" = 'fresh a'; fi
            test ! -e /peer/native/fresh-b
            /bin/busybox rm /work/native/fresh-a
        else
            if test -e /peer/native/file; then test "$(cat /peer/native/file)" = original; fi
            printf 'later revision\n' > /work/native/file
        fi
        printf 'peer edit\n' > /peer/native/untouched
        native_setup listen dial
        native_listen /work/native-state /local.toml
        native_once /peer/native-state /peer.toml
        if test "$phase" = check-native-fresh-batch; then
            test ! -e /peer/native/fresh-a
            test "$(cat /peer/native/fresh-b)" = 'fresh b'
        else
            test "$(cat /peer/native/file)" = 'later revision'
        fi
        test "$(cat /work/native/untouched)" = 'peer edit'
        ;;
    check-native-seed-data)
        set -- /peer/seed/file-*
        test ! -e "$1"
        native_setup listen dial /work/seed /peer/seed
        native_listen /work/native-state /local.toml
        native_once /peer/native-state /peer.toml
        for file in /work/seed/file-*; do
            /bin/busybox cmp "$file" "/peer/seed/${file##*/}"
        done
        ;;
    check-native-*)
        test "$(/bin/busybox head -n 1 /peer/native/file)" = replacement
        test "$(/bin/busybox wc -c < /peer/native/file)" -eq 98316
        /bin/busybox cmp /work/native/file /peer/native/file
        /bin/busybox rm /work/native/file
        native_setup listen dial
        native_listen /work/native-state /local.toml
        native_once /peer/native-state /peer.toml
        test ! -e /work/native/file
        test ! -e /peer/native/file
        ;;
    prepare)
        mkdir -p /work/local/a /work/local/b
        printf 'old a\n' > /work/local/a/file
        printf 'old b\n' > /work/local/b/file
        sync_once
        check_old
        ;;
    cut-unauthorized|cut-partial)
        edit
        export FILEROACH_TEST_CRASH_MARKER=/crash
        if test "$phase" = cut-unauthorized; then
            export FILEROACH_TEST_CRASH_AT=sender.before_batch_install
        else
            export FILEROACH_TEST_CRASH_AT=receiver.after_batch_swap
        fi
        if sync_once; then exit 1; fi
        test "$(cat /crash)" = "$FILEROACH_TEST_CRASH_AT"
        ;;
    cut-flushed)
        configure_sync /work/local /peer
        /fileroach sync --config /fileroach.toml --json > /events 2>&1 &
        client=$!
        until grep -q '"type":"ready"' /events; do
            kill -0 "$client" || { cat /events; exit 1; }
            sleep .02
        done
        kill -STOP "$client"
        printf 'new a\n' > /work/new-a
        printf 'new b\n' > /work/new-b
        chmod 700 /work/new-a
        mv /work/new-a /work/local/a/file
        mv /work/new-b /work/local/b/file
        kill -CONT "$client"
        /fileroach flush --config /fileroach.toml || { cat /events; exit 1; }
        ;;
    check-unauthorized) check_old ;;
    check-partial)
        first=$(cat /peer/a/file)
        case "$first" in
            'old a') test ! -x /peer/a/file ;;
            'new a') test -x /peer/a/file ;;
            *) exit 1 ;;
        esac
        test "$(cat /peer/b/file)" = 'old b'
        ;;
    check-flushed) check_new ;;
    cut-seed-data)
        seed_files
        export FILEROACH_TEST_CRASH_AT=receiver.after_seed_data_sync FILEROACH_TEST_CRASH_MARKER=/crash
        if sync_once; then exit 1; fi
        test "$(cat /crash)" = "$FILEROACH_TEST_CRASH_AT"
        ;;
    check-seed-data)
        check_old
        set -- /peer/c/file-*
        test ! -e "$1"
        ;;
    cut-seeded)
        seed_files
        sync_once
        ;;
    check-seeded)
        check_old
        i=0
        while test "$i" -lt 300; do
            test "$(cat "/peer/c/file-$i")" = "seed $i"
            i=$((i + 1))
        done
        test -x /peer/c/file-0
        ;;
    cut-seed-roll|cut-seed-gate)
        mkdir /work/rolling /peer/rolling
        i=0
        while test "$i" -lt 600; do
            printf 'roll %s\n' "$i" > "/work/rolling/file-$i"
            i=$((i + 1))
        done
        export FILEROACH_TEST_CRASH_MARKER=/crash
        if test "$phase" = cut-seed-gate; then
            # End the client itself so it cannot reconnect between the process
            # fault and the subsequent guest power cut.
            export FILEROACH_TEST_CRASH_AT=sender.before_seed_install
        else
            export FILEROACH_TEST_CRASH_AT=journal.after_seed_roll_commit
        fi
        configure_sync /work/rolling /peer/rolling
        if /fileroach sync --config /fileroach.toml; then exit 1; fi
        test "$(cat /crash)" = "$FILEROACH_TEST_CRASH_AT"
        ;;
    check-seed-roll)
        check_old
        count=0
        for file in /peer/rolling/file-*; do
            name=${file##*/}
            test "$(cat "$file")" = "roll ${name#file-}"
            count=$((count + 1))
        done
        test "$count" -eq 512
        ;;
    check-seed-gate)
        check_old
        set -- /peer/rolling/file-*
        test ! -e "$1"
        ;;
    cut-medium-seed-gate)
        medium_seed_files
        export FILEROACH_TEST_CRASH_AT=sender.before_seed_install FILEROACH_TEST_CRASH_MARKER=/crash
        if /fileroach sync --config /fileroach.toml; then exit 1; fi
        test "$(cat /crash)" = "$FILEROACH_TEST_CRASH_AT"
        ;;
    check-medium-seed-gate)
        set -- /peer/medium/file-*
        test ! -e "$1"
        ;;
    cut-medium-seed-ack)
        medium_seed_files
        /fileroach sync --config /fileroach.toml --json > /events 2>&1 &
        client=$!
        until grep -q '"type":"root_ready"' /events; do
            kill -0 "$client" || { cat /events; exit 1; }
            sleep .02
        done
        /fileroach flush --config /fileroach.toml || { cat /events; exit 1; }
        ;;
    check-medium-seed-ack)
        i=0
        while test "$i" -lt 8; do
            test "$(/bin/busybox wc -c < "/peer/medium/file-$i")" -eq 786434
            /bin/busybox cmp "/work/medium/file-$i" "/peer/medium/file-$i"
            i=$((i + 1))
        done
        test -x /peer/medium/file-0
        test ! -x /peer/medium/file-1
        ;;
    cut-large-replacement-private)
        /bin/busybox dd if=/dev/zero of=/work/local/a/file bs=1024 count=512
        chmod 700 /work/local/a/file
        export FILEROACH_TEST_CRASH_AT=receiver.after_verification FILEROACH_TEST_CRASH_MARKER=/crash
        if sync_once; then exit 1; fi
        test "$(cat /crash)" = "$FILEROACH_TEST_CRASH_AT"
        ;;
    check-large-replacement-private)
        check_old
        ;;
    cut-download-installed)
        /bin/busybox dd if=/dev/zero of=/peer/download bs=1M count=9
        printf 'verify the end of the download\n' >> /peer/download
        chmod 700 /peer/download
        sync
        export FILEROACH_TEST_CRASH_AT=client.after_bulk_download_install FILEROACH_TEST_CRASH_MARKER=/crash
        configure_sync /work/local /peer
        if /fileroach sync --config /fileroach.toml; then exit 1; fi
        test "$(cat /crash)" = "$FILEROACH_TEST_CRASH_AT"
        ;;
    check-download-installed)
        check_old
        /bin/busybox cmp /work/local/download /peer/download
        test -x /work/local/download
        sync_once
        /bin/busybox cmp /work/local/download /peer/download
        test -x /work/local/download
        set -- /work/local/.fileroach/stage-*
        test ! -e "$1"
        ;;
    *) exit 1 ;;
esac

case "$phase" in
    cut-*)
        printf '%s\n' "FILEROACH_VM_CUT $phase"
        while :; do sleep 1; done
        ;;
    *)
        sync
        printf '%s\n' "FILEROACH_VM_OK $phase"
        poweroff -f
        ;;
esac
