#!/bin/sh
# Build disposable ARM64 power-cut fixtures around a fault-injection Fileroach binary.
set -eu

if [ "$#" -lt 1 ] || [ "$#" -gt 2 ]; then
    printf '%s\n' 'Usage: sh tests/prepare_power_cut.sh LINUX_ARM64_FAULT_BINARY [ext4|btrfs]' >&2
    exit 2
fi
binary=$(python3 -c 'import pathlib, sys; print(pathlib.Path(sys.argv[1]).resolve(strict=True))' "$1")
test -x "$binary"
tests=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
mkdir -p target
output=$(mktemp -d "$(pwd)/target/fileroach-power-cut.XXXXXXXX")
context=${DOCKER_CONTEXT:-orbstack}
filesystem=${2:-ext4}
case "$filesystem" in ext4|btrfs) ;; *) exit 2 ;; esac

docker --context "$context" run --rm --platform linux/arm64 \
    --mount "type=bind,src=$output,dst=/output" -e "FIXTURE_FILESYSTEM=$filesystem" alpine:3.23 sh -ec '
        apk add --no-cache linux-virt busybox-static cpio e2fsprogs >&2
        mkdir -p /output/initrd/bin /output/initrd/dev /output/initrd/proc \
                 /output/initrd/sys /output/initrd/work /output/initrd/lib
        cp /boot/vmlinuz-virt /output/kernel
        cp -a /lib/modules /output/initrd/lib/
        cp /bin/busybox.static /output/initrd/bin/busybox
        for command in sh mount cat chmod mkdir grep sleep sync poweroff modprobe mv; do
            ln -s busybox "/output/initrd/bin/$command"
        done
        if test "$FIXTURE_FILESYSTEM" = btrfs; then
            apk add --no-cache btrfs-progs >&2
            truncate -s 256M /output/template.btrfs
            mkfs.btrfs -q -f /output/template.btrfs
        else
            truncate -s 128M /output/template.ext4
            mkfs.ext4 -q -F /output/template.ext4
        fi
    '

docker --context "$context" run --rm --platform linux/arm64 \
    --mount "type=bind,src=$output,dst=/output" \
    --mount "type=bind,src=$binary,dst=/fileroach,readonly" \
    --mount "type=bind,src=$tests/power_cut_guest.sh,dst=/init-script,readonly" \
    debian:bookworm-slim sh -ec '
        # Stream into the bind mount so coreutils does not try to punch sparse holes there.
        cat /fileroach > /output/initrd/fileroach
        chmod 755 /output/initrd/fileroach
        install -m 755 /init-script /output/initrd/init
        if ldd /fileroach > /tmp/fileroach-libraries 2>&1; then
            while read -r library; do
                install -D -m 755 "$library" "/output/initrd$library"
            done <<EOF
$(awk '\''$3 ~ /^\// {print $3} $1 ~ /^\// {print $1}'\'' /tmp/fileroach-libraries)
EOF
        elif ! grep -Eq "not a dynamic executable|statically linked" /tmp/fileroach-libraries; then
            cat /tmp/fileroach-libraries >&2
            exit 1
        fi
    '

(cd "$output/initrd"; find . -print | cpio -o -H newc 2>/dev/null | gzip -1 > "$output/initrd.gz")
printf '%s\n' "$output"
