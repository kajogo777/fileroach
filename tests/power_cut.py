"""Cut a disposable ARM Linux guest and verify its disk before restarting Fileroach."""

import argparse
import json
from pathlib import Path
import shutil
import subprocess
import tempfile
import time


def boot(args, disk, peer, phase):
    cut = phase.startswith("cut-")
    marker = f"FILEROACH_VM_{'CUT' if cut else 'OK'} {phase}".encode()
    serial = disk.with_suffix(".serial")
    errors = disk.with_suffix(".stderr")
    command = [
        args.qemu, "-machine", "virt", "-accel", args.accel, "-cpu", args.cpu,
        "-m", "512", "-smp", "1", "-display", "none", "-monitor", "none", "-nic", "none", "-no-reboot",
        "-serial", f"file:{serial}",
        "-kernel", args.kernel, "-initrd", args.initramfs,
        "-append", f"console=ttyAMA0 loglevel=4 rdinit=/init panic=1 fileroach_phase={phase} fixture_fs={args.filesystem}",
        "-drive", f"file={disk},format=raw,if=none,id=workspace,cache=writeback",
        "-device", "virtio-blk-device,drive=workspace",
        "-drive", f"file={peer},format=raw,if=none,id=peer,cache=writeback",
        "-device", "virtio-blk-device,drive=peer",
    ]
    serial.write_bytes(b"")
    with errors.open("wb") as stderr:
        with subprocess.Popen(command, stdin=subprocess.DEVNULL, stderr=stderr) as vm:
            try:
                deadline = time.monotonic() + 30
                while marker not in serial.read_bytes():
                    if vm.poll() is not None or time.monotonic() >= deadline:
                        raise RuntimeError(f"{phase}\n{serial.read_text(errors='replace')[-4000:]}\n"
                                           f"{errors.read_text(errors='replace')[-2000:]}")
                    time.sleep(.01)
                if cut:
                    vm.kill()
                vm.wait(timeout=10)
                if not cut and vm.returncode:
                    raise RuntimeError(serial.read_text(errors="replace")[-4000:])
            finally:
                if vm.poll() is None:
                    vm.kill()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("kernel", type=Path)
    parser.add_argument("initramfs", type=Path)
    parser.add_argument("template", type=Path)
    parser.add_argument("--filesystem", choices=("ext4", "btrfs"), default="ext4")
    parser.add_argument("--qemu", default="qemu-system-aarch64")
    parser.add_argument("--accel", default="hvf")
    parser.add_argument("--cpu", default="host")
    parser.add_argument("--native", action="store_true", help="test encrypted peers and their shared checkpoints")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="fileroach-vm-power.") as directory:
        root = Path(directory)
        template = root / "prepared.ext4"
        peer_template = root / "prepared-peer.ext4"
        shutil.copyfile(args.template, template)
        shutil.copyfile(args.template, peer_template)
        boot(args, template, peer_template, "prepare-native" if args.native else "prepare")
        scenarios = (
            ("native-history-delete", "native-flushed", "native-receipt", "native-batch-receipt", "native-partial-batch", "native-before-send",
             "native-before-mirror", "native-after-mirror", "native-fresh-batch", "native-delete")
            if args.native else
            ("unauthorized", "partial", "flushed", "seed-data", "seeded", "seed-roll",
             "seed-gate", "medium-seed-gate", "medium-seed-ack",
             "large-replacement-private", "download-installed")
        )
        if args.native and args.filesystem == "btrfs":
            scenarios += ("native-seed-data",)
        for scenario in scenarios:
            disk = root / f"{scenario}.ext4"
            peer = root / f"{scenario}-peer.ext4"
            shutil.copyfile(template, disk)
            shutil.copyfile(peer_template, peer)
            boot(args, disk, peer, f"cut-{scenario}")
            boot(args, disk, peer, f"check-{scenario}")
            result = {"guest_power_cut": scenario, "verified_before_fileroach": True}
            if scenario == "download-installed":
                result["ordinary_restart_verified"] = True
            if scenario == "native-history-delete":
                result["offline_undelete_verified"] = True
            elif scenario.startswith("native-"):
                result["dial_reversal_verified"] = True
            print(json.dumps(result), flush=True)
            disk.unlink()
            peer.unlink()


if __name__ == "__main__":
    main()
