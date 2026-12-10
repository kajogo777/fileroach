"""Exercise the piped installer with a terminal, no terminal, and corrupt assets."""

import errno
import gzip
import hashlib
import io
import os
from pathlib import Path
import platform
import pty
import re
import select
import shlex
import shutil
import subprocess
import tarfile
import tempfile
import time


INSTALLER = Path(__file__).resolve().parents[1] / "docs/site/install.sh"
PROMPT = b"? [y/N] "


def interactive_install(command, env, response):
    pid, terminal = pty.fork()
    if pid == 0:
        os.execvpe("sh", command, env)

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
        signing_key = fixture / "fixture-signer.pem"
        subprocess.run(["openssl", "genpkey", "-algorithm", "RSA", "-pkeyopt",
                        "rsa_keygen_bits:2048", "-out", signing_key], check=True, capture_output=True)
        public_key = subprocess.check_output(["openssl", "pkey", "-in", signing_key, "-pubout"], text=True)
        installer = fixture / "install.sh"
        installer_body, replacements = re.subn(
            r"-----BEGIN PUBLIC KEY-----\n.*?-----END PUBLIC KEY-----",
            public_key.rstrip(), INSTALLER.read_text(), flags=re.DOTALL,
        )
        assert replacements == 1
        installer.write_text(installer_body.replace("sleep 120 &", "sleep 1 &"))
        command = ["sh", "-c", 'script=$1; shift; cat "$script" | sh -s -- "$@"',
                   "installer-test", str(installer)]

        def sign_release():
            subprocess.run(["openssl", "dgst", "-sha256", "-sign", signing_key,
                            "-out", fixture / "SHA256SUMS.sig", fixture / "SHA256SUMS"], check=True)

        curl = fixture / "curl"
        curl.write_text('''#!/bin/sh
set -eu
while [ "$#" -gt 1 ]; do
    if [ "$1" = --output ]; then output=$2; shift; fi
    shift
done
asset=${1##*/}
if [ "$INSTALLER_RECORD_REQUESTS" = yes ]; then
    printf '%s\\n' "$asset" >> "$INSTALLER_FIXTURE/requests"
fi
if [ "$INSTALLER_MODE" != public ]; then printf 404; exit; fi
cp "$INSTALLER_FIXTURE/$asset" "$output"
printf 200
''')
        curl.chmod(0o755)
        gh = fixture / "gh"
        gh.write_text('''#!/bin/sh
set -eu
while [ "$#" -gt 1 ]; do
    if [ "$1" = --pattern ]; then asset=$2; shift; fi
    shift
done
case "$INSTALLER_MODE" in
    slow) exec sleep 5 ;;
    slow-with-child)
        (sleep 2; touch "$INSTALLER_FIXTURE/orphaned-child") &
        wait
        ;;
    exits-with-child)
        (sleep 2; touch "$INSTALLER_FIXTURE/orphaned-child") &
        exit 1
        ;;
    large) exec dd if=/dev/zero bs=65536 count=8 ;;
    *) exec cat "$INSTALLER_FIXTURE/$asset" ;;
esac
''')
        gh.chmod(0o755)
        decompress = fixture / "gzip"
        system_gzip = shlex.quote(shutil.which("gzip"))
        decompress.write_text(f'''#!/bin/sh
if [ "$INSTALLER_MODE" = slow-decompression ]; then exec sleep 5; fi
exec {system_gzip} "$@"
''')
        decompress.chmod(0o755)
        env = os.environ | {
            "INSTALLER_FIXTURE": tmp,
            "INSTALLER_MODE": "public",
            "INSTALLER_RECORD_REQUESTS": "yes",
            "FILEROACH_INSTALL_DIR": str(install_dir),
            "PATH": f"{fixture}{os.pathsep}{os.environ['PATH']}",
        }
        binary = make_release(archive, "1.2.3")
        sign_release()
        headless = subprocess.run(command, env=env, start_new_session=True, capture_output=True, timeout=10)
        assert headless.returncode != 0 and b"terminal for approval" in headless.stderr, headless
        assert not (fixture / "requests").exists()

        status, output = interactive_install(command, env, b"\n")
        assert status == 0 and PROMPT in output and b"Installation cancelled" in output, output
        assert str(executable).encode() in output and b"1.2.3" in output, output
        assert not install_dir.exists()
        assert (fixture / "requests").read_text().splitlines() == ["SHA256SUMS", "SHA256SUMS.sig"]
        env["INSTALLER_RECORD_REQUESTS"] = "no"

        status, output = interactive_install(command, env, b"yes\n")
        assert status == 0 and b"Verified and installed" in output, output
        assert executable.read_bytes() == binary and os.access(executable, os.X_OK)

        def unattended_install(mode="public"):
            return subprocess.run([*command, "--yes"], env=env | {"INSTALLER_MODE": mode}, start_new_session=True,
                                  capture_output=True, timeout=10)

        archive.write_bytes(b"corrupt archive")
        corrupt = unattended_install()
        assert corrupt.returncode != 0 and b"Checksum mismatch" in corrupt.stderr, corrupt
        assert executable.read_bytes() == binary

        make_release(archive, "1.2.4")
        tampered = unattended_install()
        assert tampered.returncode != 0 and b"manifest signature" in tampered.stderr, tampered
        assert executable.read_bytes() == binary
        sign_release()
        wrong_version = unattended_install()
        assert wrong_version.returncode != 0 and b"does not match v1.2.3" in wrong_version.stderr, wrong_version
        assert list(install_dir.iterdir()) == [executable] and executable.read_bytes() == binary

        make_release(archive, "1.2.3")
        sign_release()
        signature = fixture / "SHA256SUMS.sig"
        signature.unlink()
        missing = unattended_install()
        assert missing.returncode != 0 and b"SHA256SUMS.sig" in missing.stderr, missing
        assert executable.read_bytes() == binary
        sign_release()
        unattended = unattended_install()
        assert unattended.returncode == 0 and b"Verified and installed" in unattended.stdout, unattended
        private = unattended_install("private")
        assert private.returncode == 0 and b"Verified and installed" in private.stdout, private
        oversized = unattended_install("large")
        assert oversized.returncode != 0 and b"Could not download" in oversized.stderr, oversized
        started = time.monotonic()
        stalled = unattended_install("slow")
        assert stalled.returncode != 0 and b"Could not download" in stalled.stderr, stalled
        assert time.monotonic() - started < 4 and executable.read_bytes() == binary

        stalled = unattended_install("slow-with-child")
        assert stalled.returncode != 0 and b"Could not download" in stalled.stderr, stalled
        early_exit = unattended_install("exits-with-child")
        assert early_exit.returncode != 0 and b"Could not download" in early_exit.stderr, early_exit
        time.sleep(2.25)
        assert not (fixture / "orphaned-child").exists()

        started = time.monotonic()
        stalled = unattended_install("slow-decompression")
        assert stalled.returncode != 0 and b"Could not decompress" in stalled.stderr, stalled
        assert time.monotonic() - started < 4 and executable.read_bytes() == binary

        with gzip.open(archive, "wb", compresslevel=1) as packed:
            chunk = bytes(1024 * 1024)
            for _ in range(66):
                packed.write(chunk)
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        (fixture / "SHA256SUMS").write_text(f"{digest}  {archive.name}\n")
        sign_release()
        oversized_archive = unattended_install()
        assert oversized_archive.returncode != 0 and b"Could not decompress" in oversized_archive.stderr, oversized_archive
        assert list(install_dir.iterdir()) == [executable] and executable.read_bytes() == binary
    print("Installer requires approval, verifies the release, and preserves the installed binary on failure.")


if __name__ == "__main__":
    main()
