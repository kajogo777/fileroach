# Sync with a Vercel Sandbox

Use the same Bash session for these commands. Have a signed-in Vercel Sandbox CLI session, Node.js 24, and Fileroach on your PATH. [Sandbox CLI authentication](https://vercel.com/docs/sandbox/sdk/cli#authentication)

## Create a disposable sandbox

Set the team scope and project for your own project.

```bash
scope='your-team'
project='your-project'
name="fileroach-demo-$(date +%s)"
local_dir=$(mktemp -d)
remote_dir=/tmp/fileroach-demo
```

```bash
npx --yes sandbox@5.0.0 create --scope "$scope" --project "$project" \
  --name "$name" --non-persistent --timeout 15m --vcpus 1 --publish-port 8080
```

```bash
npx --yes sandbox@5.0.0 exec --scope "$scope" --project "$project" \
  "$name" -- mkdir "$remote_dir"
```

## Bootstrap the peer

Fileroach selects and verifies the release binary for the sandbox's architecture, then uses the signed-in Sandbox CLI to install it and provision the peer's identity. The local config is written inside the local directory. For a source build or a pinned local artifact, add `--peer-binary /absolute/path/to/fileroach-linux`.

```bash
fileroach bootstrap vercel "$name" --scope "$scope" --project "$project" \
  --local-dir "$local_dir" --remote-dir "$remote_dir"
```

For a checkout and a separate reports directory on the same sandbox, [pair multiple roots](../../docs/cli.md#one-config-for-several-peers-and-roots) in the same command with `--config "$local_dir/fileroach.toml" --add-root reports ./reports /work/reports`. Both reports directories must already exist.

Run the printed peer command to launch `fileroach sync` inside the sandbox. Bootstrap also prints the local sync command. With `--json`, the commands are argument arrays in `remote_start` and `local_start`. The sandbox keeps its key across peer process restarts. Bootstrap again when replacing the sandbox.

## Sync a file in each direction

```bash
printf 'Hello from the laptop\n' > "$local_dir/local.txt"
```

```bash
npx --yes sandbox@5.0.0 exec --scope "$scope" --project "$project" \
  "$name" -- sh -c 'printf "Hello from the sandbox\n" > "$1/remote.txt"' -- "$remote_dir"
```

```bash
fileroach sync --config "$local_dir/fileroach.toml" --once
```

```bash
cat "$local_dir/remote.txt"
npx --yes sandbox@5.0.0 exec --scope "$scope" --project "$project" \
  "$name" -- cat "$remote_dir/local.txt"
```

## Stop the sandbox

```bash
npx --yes sandbox@5.0.0 stop --scope "$scope" --project "$project" "$name"
npx --yes sandbox@5.0.0 remove --scope "$scope" --project "$project" "$name"
```
