"""Create Fileroach configs for disposable test and benchmark directories."""

import argparse
import json
import os
from pathlib import Path


def write_config(path, roots, *, ignore=()):
    def encode(value):
        if isinstance(value, (list, tuple)):
            value = [os.fspath(item) for item in value]
        elif isinstance(value, Path):
            value = os.fspath(value)
        return json.dumps(value, ensure_ascii=False)

    lines = [f"ignore = {encode(ignore)}"] if ignore else []
    for name, root in roots.items():
        lines += [f"[roots.{encode(name)}]"]
        lines += [f"{field} = {encode(value)}" for field, value in root.items()]
    contents = "\n".join(lines) + "\n"
    if not path.is_file() or path.read_text() != contents:
        path.write_text(contents)
    return path


def root(local, endpoint, remote=".", **options):
    return dict(local=local, remote=remote, remote_endpoint=endpoint, **options)


def local_config(local, endpoint, **options):
    local = Path(local)
    return write_config(local / "fileroach.toml", {"project": root(".", endpoint, **options)})


def sync_command(binary, local, endpoint, *options):
    local = Path(local)
    config = (write_config(local.parent / f".{local.name}-transport.toml",
                           {"project": root(local.resolve(), endpoint)})
              if isinstance(endpoint, (list, tuple)) else local_config(local, endpoint))
    return [binary, "sync", "--config", config, *options]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("local", type=Path)
    parser.add_argument("endpoint", nargs=argparse.REMAINDER)
    parser.add_argument("--direction", choices=("both", "send", "receive"), default="both")
    parser.add_argument("--ignore", action="append", default=[])
    parser.add_argument("--process", action="store_true")
    args = parser.parse_args()
    endpoint = args.endpoint if args.process else args.endpoint[0]
    local_config(args.local, endpoint, direction=args.direction, ignore=args.ignore)
