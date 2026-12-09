# Sync with a Vercel Sandbox

Copy a static Linux x86-64 Fileroach binary into a disposable Vercel Sandbox and sync over HTTPS. Use Bash with Node.js 24, `npx`, `openssl`, and a local `fileroach` executable on your PATH. Use a static Linux x86-64 binary from the same Fileroach version as the local executable and a Vercel account with access to a Sandbox-enabled project. Sign in to the Sandbox CLI before starting. [Sandbox CLI authentication](https://vercel.com/docs/sandbox/sdk/cli#authentication)

## Create the sandbox

Enter your Vercel team slug, project name, and the absolute path to the extracted Linux binary. Run each block in the same terminal. Vercel stops the sandbox after five minutes.

```bash
read -r -p 'Vercel team slug: ' team
read -r -p 'Vercel project name: ' project
read -r -p 'Absolute path to the Linux x86-64 Fileroach binary: ' linux_binary

sandbox=(npx --yes sandbox@5.0.0)
scope=(--scope "$team" --project "$project")
name="fileroach-demo-$(openssl rand -hex 4)"
demo=$(mktemp -d)
mkdir "$demo/local"
printf 'Hello from the local computer\n' > "$demo/local/local.txt"
(umask 077; openssl rand -hex 32 > "$demo/token")

"${sandbox[@]}" create "${scope[@]}" --name "$name" \
  --non-persistent --timeout 5m --vcpus 1 --publish-port 8080
```

## Start Fileroach in the sandbox

The agent reads the session token from a private file, removes the file, and listens behind Vercel's HTTPS ingress.

```bash
"${sandbox[@]}" exec "${scope[@]}" "$name" -- mkdir -m 700 /tmp/fileroach-demo
"${sandbox[@]}" exec "${scope[@]}" "$name" -- mkdir /tmp/fileroach-demo/work
"${sandbox[@]}" copy "${scope[@]}" "$linux_binary" "$name:/tmp/fileroach-demo/fileroach"
"${sandbox[@]}" copy "${scope[@]}" "$demo/token" "$name:/tmp/fileroach-demo/token"
"${sandbox[@]}" exec "${scope[@]}" "$name" -- chmod 700 /tmp/fileroach-demo/fileroach
"${sandbox[@]}" exec --detach "${scope[@]}" "$name" -- sh -ec '
  cd /tmp/fileroach-demo
  FILEROACH_PEER_TOKEN=$(cat token)
  export FILEROACH_PEER_TOKEN
  rm token
  exec ./fileroach agent --listen 0.0.0.0:8080 --tls-proxy work
'
```

## Verify both directions

Create a file in the sandbox, sync once, then read the file that arrived on each side.

```bash
"${sandbox[@]}" exec "${scope[@]}" "$name" -- sh -c \
  'printf "Hello from the sandbox\n" > /tmp/fileroach-demo/work/remote.txt'
domain=$("${sandbox[@]}" domain "${scope[@]}" "$name" 8080)
cat > "$demo/local/fileroach.toml" <<EOF
[roots.demo]
local = "."
remote = "."
remote_endpoint = "https://${domain#https://}"
token_env = "FILEROACH_PEER_TOKEN"
EOF

FILEROACH_PEER_TOKEN="$(cat "$demo/token")" FILEROACH_STATE_DIR="$demo/state" \
  fileroach sync --config "$demo/local/fileroach.toml" --once
cat "$demo/local/remote.txt"
"${sandbox[@]}" exec "${scope[@]}" "$name" -- cat /tmp/fileroach-demo/work/local.txt
```

The local `cat` prints `Hello from the sandbox`. The sandbox `cat` prints `Hello from the local computer`.

## Clean up

```bash
"${sandbox[@]}" stop "${scope[@]}" "$name"
"${sandbox[@]}" remove "${scope[@]}" "$name"
rm -rf -- "$demo"
```
