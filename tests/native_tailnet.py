"""Verify native sync over direct and DERP-relayed Tailscale routes in a private Docker tailnet."""

import argparse
from contextlib import ExitStack
import json
from pathlib import Path
import subprocess
import tempfile
import time
import uuid


CONTROL = "control.fixture.test"
ZONE = "peers.fixture.test"


def run(args, *, input=None, timeout=45, check=True):
    return subprocess.run(args, input=input, text=True, timeout=timeout, check=check, capture_output=True)


def wait_for(action):
    deadline = time.monotonic() + 25
    while time.monotonic() < deadline:
        value = action()
        if value is not None:
            return value
        time.sleep(.12)
    raise RuntimeError("private tailnet did not become ready")


def prepare(directory):
    cert = directory / "openssl.cnf"
    cert.write_text(f"""[req]
prompt = no
distinguished_name = name
x509_extensions = extensions
[name]
CN = {CONTROL}
[extensions]
basicConstraints = critical,CA:TRUE
subjectAltName = DNS:{CONTROL}
""")
    run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
         "-config", cert, "-out", directory / "cert.pem", "-keyout", directory / "key.pem"])
    (directory / "headscale.yaml").write_text(f"""server_url: https://{CONTROL}:8443
listen_addr: 0.0.0.0:8443
unix_socket: /state/headscale.sock
noise:
  private_key_path: /state/noise.key
prefixes:
  v4: 100.64.0.0/10
derp:
  server:
    enabled: true
    region_id: 999
    region_code: fixture
    region_name: Fixture relay
    stun_listen_addr: 0.0.0.0:3478
    private_key_path: /state/derp.key
    automatically_add_embedded_derp_region: true
  urls: []
  auto_update_enabled: false
disable_check_updates: true
database:
  type: sqlite
  sqlite:
    path: /state/headscale.sqlite
tls_cert_path: /fixture/cert.pem
tls_key_path: /fixture/key.pem
dns:
  magic_dns: true
  base_domain: {ZONE}
  override_local_dns: false
""")


def fixture_config(key, *, address=None, endpoint=None):
    settings = (f"listen = {json.dumps(address)}\n" if address else "")
    settings += f'[peers.other]\npublic_key = "{key}"\n'
    if endpoint:
        settings += f'endpoint = "{endpoint}"\n'
    return settings + '[roots.project]\nlocal = "/work"\npeer = "other"\n'


def verify_route(docker, network, image, directory, binary, mode):
    def command(node, *args, **kwargs):
        interactive = ["-i"] if kwargs.get("input") is not None else []
        return run([*docker, "exec", *interactive, node, *args], **kwargs)

    with ExitStack() as cleanup:
        nodes = []
        for side in ("left", "right"):
            node = f"{network}-{side}-{mode}"
            nodes.append(node)
            env = ["-e", "SSL_CERT_FILE=/ca.pem", "-e", "FILEROACH_STATE_DIR=/state"]
            if mode == "relay":
                env += ["-e", "TS_DEBUG_ALWAYS_USE_DERP=1"]
            run([*docker, "run", "-d", "--rm", "--name", node, "--network", network,
                 "--device", "/dev/net/tun", "--cap-add", "NET_ADMIN", *env,
                 "--mount", f"type=bind,src={directory / 'cert.pem'},dst=/ca.pem,readonly",
                 "--mount", f"type=bind,src={directory / 'authkey'},dst=/authkey,readonly",
                 "--mount", f"type=bind,src={binary},dst=/fileroach,readonly", image,
                 "sh", "-ec", "mkdir /work; systemd-machine-id-setup; systemd-creds setup; exec tailscaled --state=mem:"])
            cleanup.callback(run, [*docker, "stop", "--time", "2", node], check=False)

        def socket_ready(node):
            result = command(node, "test", "-S", "/var/run/tailscale/tailscaled.sock", check=False)
            return True if result.returncode == 0 else None

        for side, node in zip(("left", "right"), nodes):
            wait_for(lambda: socket_ready(node))
            result = command(node, "tailscale", "up", f"--login-server=https://{CONTROL}:8443",
                             "--auth-key=file:/authkey", f"--hostname={side}-{mode}",
                             "--accept-dns=true", "--netfilter-mode=off", "--timeout=20s", check=False)
            if result.returncode:
                raise RuntimeError(result.stderr)
        left, right = nodes
        target = command(right, "tailscale", "ip", "-4").stdout.strip()
        peer_dns = f"right-{mode}.{ZONE}"

        def confirm_path():
            args = ["tailscale", "ping", "-c", "8", "--timeout=2s"]
            if mode == "relay":
                args += ["--until-direct=false"]
            ping = command(left, *args, target).stdout
            lines = [line for line in ping.splitlines() if line.startswith("pong") and " via " in line]
            assert lines, ping
            if mode == "relay":
                assert all("DERP(fixture)" in line for line in lines), ping
            else:
                assert any("DERP" not in line for line in lines), ping

        confirm_path()
        left_key, right_key = (command(node, "/fileroach", "identity").stdout.strip()
                               for node in nodes)
        command(left, "sh", "-c", 'cat > /peer.toml; printf "source" > /work/source',
                input=fixture_config(right_key, endpoint=f"fileroach://{peer_dns}:40441"))
        command(right, "sh", "-c", 'cat > /peer.toml; printf "artifact" > /work/artifact',
                input=fixture_config(left_key, address=f"{target}:40441"))
        run([*docker, "exec", "-d", right, "sh", "-c",
             'exec /fileroach sync --config /peer.toml --json >/events 2>&1'])

        def listener():
            result = command(right, "cat", "/events", check=False)
            return True if '"type":"listening"' in result.stdout else None

        try:
            wait_for(listener)
        except RuntimeError as error:
            log = command(right, "cat", "/events", check=False)
            raise RuntimeError(log.stdout or log.stderr) from error
        assert target in command(left, "getent", "ahostsv4", peer_dns).stdout
        result = command(left, "/fileroach", "sync", "--config", "/peer.toml", "--once", check=False)
        assert result.returncode == 0, (result.stdout, result.stderr)
        assert command(left, "cat", "/work/artifact").stdout == "artifact"
        assert command(right, "cat", "/work/source").stdout == "source"
        confirm_path()
        print(json.dumps({"route": mode, "magic_dns": True, "bidirectional": True}))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, help="Linux arm64 Fileroach")
    parser.add_argument("--context", default="orbstack")
    args = parser.parse_args()
    docker = ["docker", "--context", args.context]
    binary = args.binary.resolve(strict=True)
    network = "fileroach-tailnet-" + uuid.uuid4().hex[:8]
    image = network
    control = network + "-control"
    with tempfile.TemporaryDirectory(prefix="fileroach-tailnet.") as temporary, ExitStack() as cleanup:
        directory = Path(temporary).resolve()
        prepare(directory)
        dockerfile = """FROM tailscale/tailscale:v1.92.3 AS tailscale
FROM debian:trixie
RUN apt-get update -qq && apt-get install -yqq --no-install-recommends systemd && rm -rf /var/lib/apt/lists/*
COPY --from=tailscale /usr/local/bin/tailscale /usr/local/bin/tailscaled /usr/local/bin/
"""
        build = run([*docker, "build", "-t", image, "-"], input=dockerfile, timeout=180, check=False)
        assert build.returncode == 0, build.stderr
        cleanup.callback(run, [*docker, "image", "rm", image], check=False)
        run([*docker, "network", "create", "--internal", network])
        cleanup.callback(run, [*docker, "network", "rm", network], check=False)
        run([*docker, "run", "-d", "--rm", "--name", control, "--network", network, "--network-alias", CONTROL,
             "--user", "0", "--tmpfs", "/state",
             "--mount", f"type=bind,src={directory},dst=/fixture,readonly", "headscale/headscale:0.27.1",
             "--config", "/fixture/headscale.yaml", "serve"])
        cleanup.callback(run, [*docker, "stop", "--time", "2", control], check=False)
        cli = [*docker, "exec", control, "headscale", "--config", "/fixture/headscale.yaml"]

        def ready():
            result = run([*cli, "users", "list"], check=False)
            return True if result.returncode == 0 else None

        wait_for(ready)
        user = json.loads(run([*cli, "users", "create", "fixture", "--output", "json"]).stdout)
        key = run([*cli, "preauthkeys", "create", "--user", str(user["id"]), "--ephemeral",
                   "--reusable", "--expiration", "10m"]).stdout.strip()
        assert len(key) >= 40
        with (directory / "authkey").open("x") as credential:
            (directory / "authkey").chmod(0o600)
            credential.write(key)
        for mode in ("direct", "relay"):
            verify_route(docker, network, image, directory, binary, mode)


if __name__ == "__main__":
    main()
