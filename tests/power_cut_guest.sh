#!/bin/sh
set -eu

mount -t devtmpfs none /dev
mount -t proc none /proc
mount -t sysfs none /sys
modprobe virtio_mmio
modprobe virtio_blk
modprobe ext4
mount -t ext4 /dev/vda /work
mkdir -p /peer
mount -t ext4 /dev/vdb /peer
mkdir -p /tmp

phase=
for arg in $(cat /proc/cmdline); do
    case "$arg" in fileroach_phase=*) phase=${arg#fileroach_phase=} ;; esac
done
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

case "$phase" in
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
