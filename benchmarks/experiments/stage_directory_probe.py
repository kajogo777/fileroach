"""Cut a Linux VM and inspect the results of alternative staging barriers."""

import argparse
import importlib.util
import json
from pathlib import Path
import re
import shutil
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("kernel", type=Path)
    parser.add_argument("initramfs", type=Path, help="initramfs with this experiment's init and ARM binary")
    parser.add_argument("btrfs_template", type=Path)
    parser.add_argument("ext4_template", type=Path)
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--qemu", default="qemu-system-aarch64")
    parser.add_argument("--accel", default="hvf")
    parser.add_argument("--cpu", default="host")
    args = parser.parse_args()

    repo = Path(__file__).resolve().parents[2]
    module = importlib.util.spec_from_file_location("power_cut", repo / "tests/power_cut.py")
    power_cut = importlib.util.module_from_spec(module)
    module.loader.exec_module(power_cut)
    modes = ("stage-directory-once", "stage-directory-twice", "file-and-directory")
    for filesystem, template in (("btrfs", args.btrfs_template), ("ext4", args.ext4_template)):
        args.filesystem = filesystem
        with tempfile.TemporaryDirectory(prefix="fr-dir-barrier.") as temporary:
            tmp = Path(temporary)
            prepared = tmp / "prepared.img"
            attached = tmp / "attached.img"
            shutil.copyfile(template, prepared)
            shutil.copyfile(template, attached)
            power_cut.boot(args, prepared, attached, "prepare")
            for trial in range(args.trials):
                for mode in modes[trial % len(modes):] + modes[:trial % len(modes)]:
                    first = tmp / f"{mode}.img"
                    second = tmp / f"{mode}.peer.img"
                    # The guest sees both copies. Reset both before each cut.
                    shutil.copyfile(prepared, first)
                    shutil.copyfile(attached, second)
                    power_cut.boot(args, first, second, f"cut-{mode}")
                    power_cut.boot(args, first, second, f"check-{mode}")
                    serial = first.with_suffix(".serial").read_text()
                    result = json.loads(re.search(r"RESULT (\{.*\})", serial).group(1))
                    assert sum(result.values()) == 100, result
                    print(json.dumps({"filesystem": filesystem, "mode": mode, "trial": trial, **result}),
                          flush=True)
                    first.unlink()
                    second.unlink()


if __name__ == "__main__":
    main()
