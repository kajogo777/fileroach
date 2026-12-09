# Watch sync events

Use `fileroach sync --json` to watch events as they happen. This walkthrough uses two temporary directories on the same machine and requires `fileroach` on your PATH.

In the first Bash terminal, start a live session and note the printed demo directory.

```bash
(
  set -e
  demo=$(mktemp -d)
  trap 'rm -rf -- "$demo"' EXIT
  mkdir "$demo/local" "$demo/peer"
  cat > "$demo/local/fileroach.toml" <<EOF
[roots.demo]
local = "."
remote = "."
remote_endpoint = "local:$demo/peer"
EOF

  printf 'Demo directory: %s\n' "$demo"
  FILEROACH_STATE_DIR="$demo/state" fileroach sync \
    --config "$demo/local/fileroach.toml" --json --capture
)
```

Wait for the `ready` event. In a second Bash terminal, paste the printed directory at the prompt, create a file, and wait for the peer to acknowledge it.

```bash
read -r -p 'Demo directory: ' demo
printf 'Hello from Fileroach\n' > "$demo/local/hello.txt"
FILEROACH_STATE_DIR="$demo/state" fileroach flush \
  --config "$demo/local/fileroach.toml" --root demo
cat "$demo/peer/hello.txt"
```

The first terminal prints a `change` event for `hello.txt` and a `barrier` event for `demo`. `--capture` includes the verified content of eligible small files as hexadecimal. If the stream reports a `gap`, run `fileroach status --config "$demo/local/fileroach.toml"` in the second terminal and repeat the flush to establish a new durable boundary.

Press Ctrl+C in the first terminal to stop sync and remove the demo directories.
