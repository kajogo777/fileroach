"""Exercise the piped installer with a terminal, no terminal, and corrupt assets."""

import errno
import hashlib
import io
import os
from pathlib import Path
import platform
import pty
import select
import subprocess
import tarfile
import tempfile
import time


INSTALLER = Path(__file__).resolve().parents[1] / "docs/site/install.sh"
COMMAND = ["sh", "-c", 'script=$1; shift; cat "$script" | sh -s -- "$@"', "installer-test", str(INSTALLER)]
PROMPT = b"? [y/N] "


def interactive_install(env, response):
    pid, terminal = pty.fork()
    if pid == 0:
        os.execvpe("sh", COMMAND, env)

    output = bytearray()
    deadline = time.monotonic() + 10
    try:
        while select.select([terminal], [], [], max(0, deadline - time.monotonic()))[0]:
            try:
                data = os.read(terminal, 4096)
            except OSError as error:
                if error.errno == errno.EIO:
                    break
                raise
            if not data:
                break
            output.extend(data)
            if response is not None and PROMPT in output:
                os.write(terminal, response)
                response = None
        else:
            raise AssertionError(bytes(output))
    finally:
        os.close(terminal)
        _, status = os.waitpid(pid, 0)
    return os.waitstatus_to_exitcode(status), bytes(output)


def make_release(archive, version):
    binary = f"#!/bin/sh\nprintf '%s\\n' 'fileroach {version}'\n".encode()
    member = tarfile.TarInfo("fileroach")
    member.mode = 0o755
    member.size = len(binary)
    with tarfile.open(archive, "w:gz") as bundle:
        bundle.addfile(member, io.BytesIO(binary))
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    (archive.parent / "SHA256SUMS").write_text(f"{digest}  {archive.name}\n")
    return binary


def main():
    operating_system = {"Darwin": "macos", "Linux": "linux"}[platform.system()]
    architecture = {"arm64": "aarch64", "aarch64": "aarch64", "x86_64": "x86_64"}[platform.machine()]
    with tempfile.TemporaryDirectory(prefix="fileroach-installer-test.") as tmp:
        fixture = Path(tmp)
        archive = fixture / f"fileroach-v1.2.3-{operating_system}-{architecture}.tar.gz"
        install_dir = fixture / "install dir"
        executable = install_dir / "fileroach"
        curl = fixture / "curl"
        curl.write_text('''#!/bin/sh
set -eu
while [ "$#" -gt 1 ]; do
    if [ "$1" = --output ]; then output=$2; shift; fi
    shift
done
asset=${1##*/}
printf '%s\\n' "$asset" >> "$INSTALLER_FIXTURE/requests"
cp "$INSTALLER_FIXTURE/$asset" "$output"
printf 200
''')
        curl.chmod(0o755)
        env = os.environ | {
            "INSTALLER_FIXTURE": tmp,
            "FILEROACH_INSTALL_DIR": str(install_dir),
            "PATH": f"{fixture}{os.pathsep}{os.environ['PATH']}",
        }
        binary = make_release(archive, "1.2.3")
        headless = subprocess.run(COMMAND, env=env, start_new_session=True, capture_output=True, timeout=10)
        assert headless.returncode != 0 and b"terminal for approval" in headless.stderr, headless
        assert not (fixture / "requests").exists()

        status, output = interactive_install(env, b"\n")
        assert status == 0 and PROMPT in output and b"Installation cancelled" in output, output
        assert str(executable).encode() in output and b"1.2.3" in output, output
        assert not install_dir.exists()
        assert (fixture / "requests").read_text().splitlines() == ["SHA256SUMS"]

        status, output = interactive_install(env, b"yes\n")
        assert status == 0 and b"Verified and installed" in output, output
        assert executable.read_bytes() == binary and os.access(executable, os.X_OK)

        def unattended_install():
            return subprocess.run([*COMMAND, "--yes"], env=env, start_new_session=True,
                                  capture_output=True, timeout=10)

        archive.write_bytes(b"corrupt archive")
        corrupt = unattended_install()
        assert corrupt.returncode != 0 and b"Checksum mismatch" in corrupt.stderr, corrupt
        assert executable.read_bytes() == binary

        make_release(archive, "1.2.4")
        wrong_version = unattended_install()
        assert wrong_version.returncode != 0 and b"does not match v1.2.3" in wrong_version.stderr, wrong_version
        assert list(install_dir.iterdir()) == [executable] and executable.read_bytes() == binary

        make_release(archive, "1.2.3")
        unattended = unattended_install()
        assert unattended.returncode == 0 and b"Verified and installed" in unattended.stdout, unattended
    print("Installer requires approval, verifies the release, and preserves the installed binary on failure.")


if __name__ == "__main__":
    main()
