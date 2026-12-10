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
/dir_barrier "$phase"
case "$phase" in
    cut-*) printf 'FILEROACH_VM_CUT %s\n' "$phase"; while :; do sleep 1; done ;;
    *) printf 'FILEROACH_VM_OK %s\n' "$phase"; poweroff -f ;;
esac
