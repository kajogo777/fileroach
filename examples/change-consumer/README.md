# Watch files sync between two directories

Use Bash with `fileroach` on your PATH. You'll start sync in one terminal, then make an edit in another and watch it arrive.

## 1. Create two directories

In Terminal 1, make a temporary local directory and a separate directory to act as the remote. Copy the path printed by the last command. You'll need it in Terminal 2.

```bash
demo=$(mktemp -d)
mkdir "$demo/local" "$demo/remote"
echo "$demo"
```

## 2. Pair the directories

```bash
cd "$demo/local"
```

Give the pair the name `demo`. The `local:` endpoint tells Fileroach to reach the remote directory on this machine.

```bash
cat > fileroach.toml <<EOF
[roots.demo]
local = "."
remote = "."
remote_endpoint = "local:$demo/remote"
EOF
```

## 3. Start watching

```bash
FILEROACH_STATE_DIR="$demo/state" fileroach sync --json --capture
```

Fileroach finds `fileroach.toml` in the current directory. Wait for the `ready` event and leave this terminal running.

## 4. Make an edit and wait for it to sync

In Terminal 2, paste the path from step 1 at the prompt.

```bash
read -r -p 'Demo path: ' demo
cd "$demo/local"
```

Check that the `demo` root is connected.

```bash
fileroach status
```

Create a file.

```bash
echo 'Hello from Fileroach' > hello.txt
```

Wait for the remote to acknowledge the change.

```bash
fileroach flush
```

Terminal 1 shows a `change` event for `hello.txt` and a `barrier` event for the durable acknowledgment. With `--capture`, the change event also includes the verified small-file contents in hexadecimal.

## 5. Read the file on the remote

```bash
cat ../remote/hello.txt
```

You should see `Hello from Fileroach`. Press Ctrl+C in Terminal 1 to stop the session. Then remove the temporary directories from Terminal 1.

```bash
cd "$demo/.."
rm -r -- "$demo"
```
