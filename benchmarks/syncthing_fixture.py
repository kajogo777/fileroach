"""Create an isolated direct-TCP Syncthing pair for comparison runs."""

import os
import shlex
import socket
import subprocess
import xml.etree.ElementTree as ET


def syncthing_pair(executable, ssh, remote, root, local, endpoint, guest_host, watch_delay, trial):
    host_dir = local.parent / f"syncthing-host-{local.name}"
    guest_dir = f"{root}/syncthing-home-{local.name}"
    host_dir.mkdir()
    remote(f"mkdir {guest_dir}")
    subprocess.run([executable, "generate", "--home", host_dir, "--no-port-probing"],
                   check=True, capture_output=True)
    remote(f"{root}/syncthing generate --home {guest_dir} --no-port-probing", capture_output=True)
    host_config = host_dir / "config.xml"
    guest_xml = remote(f"cat {guest_dir}/config.xml", capture_output=True).stdout
    host_xml = ET.fromstring(host_config.read_bytes())
    guest_xml = ET.fromstring(guest_xml)

    def identifier(config):
        return config.find("device").attrib["id"]

    local_id = identifier(host_xml)
    guest_id = identifier(guest_xml)
    port = 32000 + ((os.getpid() + trial) % 20000)
    guest_address = socket.gethostbyname(guest_host)
    folder = "fileroach-comparison"

    def configure(config, own, peer, path, local_listen, peer_address):
        for original in config.findall("folder"):
            config.remove(original)
        device = ET.SubElement(config, "device", {"id": peer, "name": "benchmark-peer",
                                                "compression": "metadata", "introducer": "false"})
        ET.SubElement(device, "address").text = peer_address
        shared = ET.SubElement(config, "folder", {"id": folder, "path": str(path), "type": "sendreceive",
                                                   "rescanIntervalS": "3600", "fsWatcherEnabled": "true",
                                                   "fsWatcherDelayS": str(watch_delay)})
        ET.SubElement(shared, "filesystemType").text = "basic"
        ET.SubElement(shared, "minDiskFree", {"unit": "MiB"}).text = "100"
        ET.SubElement(shared, "device", {"id": own})
        ET.SubElement(shared, "device", {"id": peer})
        service = config.find("gui")
        service.set("enabled", "false")
        settings = config.find("options")
        for tag in ("globalAnnounceEnabled", "localAnnounceEnabled", "relaysEnabled", "natEnabled", "crashReportingEnabled"):
            value = settings.find(tag)
            if value is None:
                value = ET.SubElement(settings, tag)
            value.text = "false"
        for tag in ("listenAddress", "urAccepted"):
            for value in settings.findall(tag):
                settings.remove(value)
        ET.SubElement(settings, "listenAddress").text = local_listen
        ET.SubElement(settings, "urAccepted").text = "-1"
        minimum = settings.find("minHomeDiskFree")
        if minimum is None:
            minimum = ET.SubElement(settings, "minHomeDiskFree")
        minimum.set("unit", "MiB")
        minimum.text = "100"

    configure(host_xml, local_id, guest_id, local, "tcp://127.0.0.1:0",
              f"tcp://{guest_address}:{port}")
    configure(guest_xml, guest_id, local_id, endpoint, f"tcp://0.0.0.0:{port}",
              "tcp://127.0.0.1:1")
    host_config.write_bytes(ET.tostring(host_xml))
    remote(f"cat > {guest_dir}/config.xml", input=ET.tostring(guest_xml))
    return [executable, "serve", "--no-browser", "--no-restart", "--no-upgrade", "--home", host_dir], (
        ssh + [f"exec {root}/syncthing serve --no-browser --no-restart --no-upgrade --home {guest_dir}"]
    )


def stop_syncthing_guest(remote, home):
    # Syncthing can have a supervisor and a worker with the same exact home.
    stop = """
import os, pathlib, signal, sys
expected_home = os.fsencode(sys.argv[1])
for process in pathlib.Path('/proc').glob('[0-9]*'):
    try:
        args = (process / 'cmdline').read_bytes().split(b'\\0')
        if b'serve' in args and expected_home in args:
            os.kill(int(process.name), signal.SIGTERM)
    except (FileNotFoundError, ProcessLookupError, PermissionError):
        continue
"""
    remote(f"python3 -c {shlex.quote(stop)} {shlex.quote(home)}", capture_output=True)
