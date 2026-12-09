# Sync with a Vercel Sandbox

Send a file to a sandbox over HTTPS and receive a file back. Run the commands in Bash from a directory linked to a Vercel project. You'll need a signed-in `sandbox` CLI, `openssl`, and `fileroach` on your PATH. Have the matching static Linux x86-64 Fileroach binary extracted and ready to copy. [Link a Vercel project](https://vercel.com/docs/cli/link) · [Sign in to the Sandbox CLI](https://vercel.com/docs/sandbox/sdk/cli#authentication)

## 1. Create a sandbox

Give the demo a unique name, then publish port 8080 for the Fileroach agent. The sandbox stops automatically after 15 minutes.

```bash
name="fileroach-demo-$(openssl rand -hex 4)"
sandbox create --name "$name" --non-persistent --timeout 15m --vcpus 1 --publish-port 8080
```

## 2. Copy Fileroach to the sandbox

Create a private directory for the binary and the session token, with a separate workspace for files you want to sync.

```bash
sandbox exec "$name" -- mkdir -m 700 /tmp/fileroach-demo
sandbox exec "$name" -- mkdir /tmp/fileroach-demo/work
```

Enter the path to the Linux binary when prompted.

```bash
read -r -p 'Path to the Linux x86-64 Fileroach binary: ' linux_binary
sandbox copy "$linux_binary" "$name:/tmp/fileroach-demo/fileroach"
sandbox exec "$name" -- chmod 700 /tmp/fileroach-demo/fileroach
```

## 3. Start the agent

Generate a fresh token that the local Fileroach command and the sandbox agent will share.

```bash
demo=$(mktemp -d)
mkdir "$demo/local"
openssl rand -hex 32 > "$demo/token"
sandbox copy "$demo/token" "$name:/tmp/fileroach-demo/token"
```

Start `fileroach agent` behind Vercel's HTTPS ingress. The launcher loads the token into the agent's environment and removes the sandbox copy.

```bash
sandbox exec --detach "$name" -- sh -ec '
  cd /tmp/fileroach-demo
  export FILEROACH_PEER_TOKEN="$(cat token)"
  rm token
  exec ./fileroach agent --listen 0.0.0.0:8080 --tls-proxy work
'
```

## 4. Pair your local directory with the sandbox

Get the public address of the agent and use it as the `remote_endpoint` in `fileroach.toml`. The `token_env` entry tells Fileroach where to read its credential.

```bash
domain=$(sandbox domain "$name" 8080)
cat > "$demo/local/fileroach.toml" <<EOF
[roots.demo]
local = "."
remote = "."
remote_endpoint = "https://${domain#https://}"
token_env = "FILEROACH_PEER_TOKEN"
EOF
```

## 5. Sync and check both files

Create one file on each side.

```bash
echo 'Hello from the local computer' > "$demo/local/local.txt"
```

```bash
sandbox exec "$name" -- sh -c 'echo "Hello from the sandbox" > /tmp/fileroach-demo/work/remote.txt'
```

Use `--once` to reconcile the pair and exit. An HTTPS endpoint needs an explicit `--config`.

```bash
FILEROACH_PEER_TOKEN="$(cat "$demo/token")" FILEROACH_STATE_DIR="$demo/state" \
  fileroach sync --config "$demo/local/fileroach.toml" --once
```

Read the sandbox's file locally.

```bash
cat "$demo/local/remote.txt"
```

Read the local file in the sandbox.

```bash
sandbox exec "$name" -- cat /tmp/fileroach-demo/work/local.txt
```

## 6. Clean up

```bash
sandbox stop "$name"
sandbox remove "$name"
rm -r -- "$demo"
```
