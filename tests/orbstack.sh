#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 3 ]]; then
    echo 'usage: tests/orbstack.sh HOST_FILEROACH LINUX_FILEROACH SSH_HOST' >&2
    exit 1
fi
host_fileroach=$1
linux_fileroach=$2
vm=$3
fixture_config=$(dirname "$0")/fixtures.py
export DOCKER_CONTEXT=orbstack
scratch=$(mktemp -d)
export FILEROACH_STATE_DIR="$scratch/state"
container="fileroach-sync-test-$$"
ssh_command=(ssh -T -o BatchMode=yes -o StrictHostKeyChecking=yes "$vm")
container_created=
vm_root=
vm_install=
watch_pid=

cleanup() {
    local status=$?
    if [[ "$status" != 0 ]]; then
        local watch_log
        for watch_log in "$scratch"/*-watch "$scratch/container-reconnect"; do
            if [[ -f "$watch_log" ]]; then
                tail -30 "$watch_log" >&2
            fi
        done
    fi
    if [[ -n "$watch_pid" ]]; then
        kill "$watch_pid" 2>/dev/null || true
        wait "$watch_pid" 2>/dev/null || true
    fi
    if [[ -n "$container_created" ]]; then
        docker rm -f "$container" >/dev/null || true
    fi
    if [[ -n "$vm_install" ]]; then
        "${ssh_command[@]}" 'rm -f "$HOME/.local/bin/fileroach"' || true
    fi
    if [[ -n "$vm_root" ]]; then
        "${ssh_command[@]}" "rm -rf '$vm_root'" || true
    fi
    rm -rf "$scratch"
}
trap cleanup EXIT

vm_root=$("${ssh_command[@]}" 'mktemp -d /tmp/fileroach-sync-test.XXXXXXXX')
[[ "$vm_root" =~ ^/tmp/fileroach-sync-test\.[[:alnum:]]+$ ]]
"${ssh_command[@]}" "cat > '$vm_root/fileroach' && chmod 755 '$vm_root/fileroach'" < "$linux_fileroach"
if "${ssh_command[@]}" "mkdir -p \"\$HOME/.local/bin\" &&
    ln -s '$vm_root/fileroach' \"\$HOME/.local/bin/fileroach\""; then
    vm_install=1
else
    echo 'The VM test needs an unused ~/.local/bin/fileroach path for the test binary.' >&2
    exit 1
fi

start_container() {
    docker run -d --name "$container" --user 1000:1000 \
        --tmpfs /limited:rw,nosuid,size=1m,mode=1777 rust:1.93-bookworm sleep infinity >/dev/null
    container_created=1
    docker cp "$linux_fileroach" "$container:/usr/local/bin/fileroach"
}

start_container
docker exec "$container" id
"${ssh_command[@]}" id

remote() {
    if [[ "$target" == vm ]]; then
        "${ssh_command[@]}" "$1"
    else
        docker exec "$container" sh -ec "$1"
    fi
}

configure_root() { python3 "$fixture_config" "$@"; }
sync_once() { "$host_fileroach" sync --config "$local_root/fileroach.toml" --once "$@"; }
sync_target() {
    local directory=$1 endpoint=$2
    shift 2
    configure_root "$directory" "$endpoint"
    "$host_fileroach" sync --config "$directory/fileroach.toml" "$@"
}

run_suite() {
    local target=$1
    local remote_dir=$2
    local endpoint=$3
    local local_root="$scratch/$target"
    mkdir -p "$local_root/sub"
    remote "mkdir '$remote_dir'; printf 'remote\n' > '$remote_dir/from-guest'; findmnt -T '$remote_dir' -no FSTYPE"
    printf 'local\n' > "$local_root/sub/from-host"
    printf 'test ignored data\n' > "$local_root/.env"
    configure_root --ignore "*.ignored" "$local_root" "$endpoint"
    printf 'ignored\n' > "$local_root/custom.ignored"
    printf '#!/bin/sh\nprintf ok\n' > "$local_root/script"
    chmod +x "$local_root/script"
    dd if=/dev/urandom of="$local_root/sub/binary" bs=65536 count=32 2>/dev/null

    sync_once
    test "$(cat "$local_root/from-guest")" = remote
    remote "test -x '$remote_dir/script'; test ! -e '$remote_dir/.env'; test ! -e '$remote_dir/custom.ignored'"
    for path in sub/from-host sub/binary script; do
        remote "cat '$remote_dir/$path'" | cmp "$local_root/$path" -
    done
    remote "mkdir '$remote_dir/guest-batch'; for i in \$(seq 1 260); do printf 'guest file %s\\n' \"\$i\" > '$remote_dir/guest-batch/'\"\$i\"; done"
    sync_once > /dev/null
    for i in $(seq 1 260); do
        test "$(cat "$local_root/guest-batch/$i")" = "guest file $i"
    done
    mkdir "$local_root/empty"
    ln -s ../script "$local_root/sub/link"
    sync_once
    remote "test -d '$remote_dir/empty'; test \"\$(readlink '$remote_dir/sub/link')\" = ../script"
    rmdir "$local_root/empty"
    ln -sfn ../from-guest "$local_root/sub/link"
    sync_once
    remote "test ! -e '$remote_dir/empty'; test \"\$(readlink '$remote_dir/sub/link')\" = ../from-guest"
    printf 'rename fixture\n' > "$local_root/old-name"
    sync_once
    mv "$local_root/old-name" "$local_root/new-name"
    sync_once
    remote "test ! -e '$remote_dir/old-name'; test \"\$(cat '$remote_dir/new-name')\" = 'rename fixture'"
    test "$(sync_once)" = 'Selected roots synchronized.'
    test -z "$(sync_once --json)"
    echo "$target initial merge, byte fidelity, executable bit and exclusions passed"

    printf 'local edit\n' > "$local_root/sub/from-host"
    remote "printf 'guest edit\n' > '$remote_dir/from-guest'"
    "$host_fileroach" diff --config "$local_root/fileroach.toml" | grep 'send "project:sub/from-host"'
    test "$(remote "cat '$remote_dir/sub/from-host'")" = local
    sync_once
    test "$(remote "cat '$remote_dir/sub/from-host'")" = 'local edit'
    test "$(cat "$local_root/from-guest")" = 'guest edit'
    rm "$local_root/sub/from-host"
    remote "rm '$remote_dir/from-guest'"
    sync_once
    remote "test ! -e '$remote_dir/sub/from-host'"
    test ! -e "$local_root/from-guest"
    printf 'append-only\n' >> "$local_root/sub/binary"
    sync_once
    remote "cat '$remote_dir/sub/binary'" | cmp "$local_root/sub/binary" -
    remote "printf 'in-place modification' | dd of='$remote_dir/sub/binary' bs=1 seek=150000 conv=notrunc status=none"
    sync_once
    remote "cat '$remote_dir/sub/binary'" | cmp "$local_root/sub/binary" -
    mkdir "$local_root/transition"
    printf 'inside\n' > "$local_root/transition/child"
    sync_once
    rm "$local_root/transition/child"
    rmdir "$local_root/transition"
    printf 'now a file\n' > "$local_root/transition"
    sync_once
    test "$(remote "cat '$remote_dir/transition'")" = 'now a file'
    remote "rm '$remote_dir/transition'; mkdir '$remote_dir/transition'; printf 'new child\n' > '$remote_dir/transition/child'"
    sync_once
    test "$(cat "$local_root/transition/child")" = 'new child'
    echo "$target preview, bidirectional edits and deletes passed"

    printf 'local conflict\n' > "$local_root/script"
    remote "printf 'remote conflict\n' > '$remote_dir/script'"
    local status=0
    sync_once > "$scratch/$target-conflicts" || status=$?
    test "$status" -eq 2
    grep 'conflict "project:script"' "$scratch/$target-conflicts"
    test "$(cat "$local_root/script")" = 'local conflict'
    test "$(remote "cat '$remote_dir/script'")" = 'remote conflict'
    printf 'remote conflict\n' > "$local_root/script"
    sync_once

    "$host_fileroach" sync --config "$local_root/fileroach.toml" > "$scratch/$target-watch" &
    watch_pid=$!
    await_check grep -q 'Watching for changes' "$scratch/$target-watch"
    printf 'live local\n' > "$local_root/live-local"
    remote "printf 'live remote\n' > '$remote_dir/live-remote'"
    await_check test -f "$local_root/live-remote"
    await_check remote "test -f '$remote_dir/live-local'"
    test "$(cat "$local_root/live-remote")" = 'live remote'
    test "$(remote "cat '$remote_dir/live-local'")" = 'live local'
    remote "cp -a '$remote_dir/guest-batch' '$remote_dir/../$target-next';
        mv '$remote_dir/guest-batch' '$remote_dir/../$target-old';
        sleep 0.01;
        mv '$remote_dir/../$target-next' '$remote_dir/guest-batch';
        printf 'replacement ready\\n' > '$remote_dir/replacement-ready'"
    await_check test -f "$local_root/replacement-ready"
    remote "printf 'watch survived\\n' > '$remote_dir/guest-batch/1'"
    await_content() { test "$(cat "$local_root/guest-batch/1")" = 'watch survived'; }
    await_check await_content
    if grep -F 'delete locally "guest-batch' "$scratch/$target-watch"; then
        echo "$target exposed a transient directory removal" >&2
        return 1
    fi
    dd if=/dev/zero of="$scratch/$target-bulk" bs=1048576 count=12 2>/dev/null
    mv "$scratch/$target-bulk" "$local_root/bulk"
    remote "dd if=/dev/zero of='$remote_dir/../$target-bulk' bs=1048576 count=12 status=none;
        mv '$remote_dir/../$target-bulk' '$remote_dir/bulk-from-guest'"
    printf 'quick\n' > "$local_root/while-bulk"
    await_check remote "test -f '$remote_dir/while-bulk'"
    await_check test -f "$local_root/bulk-from-guest"
    await_check remote "test -f '$remote_dir/bulk'"
    local_hash=$(shasum -a 256 "$local_root/bulk" | awk '{print $1}')
    guest_hash=$(remote "sha256sum '$remote_dir/bulk'" | awk '{print $1}')
    if [[ "$local_hash" != "$guest_hash" ]]; then
        wc -c "$local_root/bulk"
        remote "wc -c '$remote_dir/bulk'"
        tail -30 "$scratch/$target-watch"
        echo "bulk checksum mismatch between macOS and $target" >&2
        exit 1
    fi
    test "$(wc -c < "$local_root/bulk-from-guest" | tr -d ' ')" = 12582912
    kill "$watch_pid"
    wait "$watch_pid" 2>/dev/null || true
    watch_pid=
    await_check sync_once > /dev/null
    echo "$target conflict preservation and live sync passed"

    remote "mv '$remote_dir' '$remote_dir-old'; mkdir '$remote_dir'"
    sync_once
    remote "cat '$remote_dir/sub/binary'" | cmp "$local_root/sub/binary" -
    test "$(cat "$local_root/live-remote")" = 'live remote'
    test "$(remote "cat '$remote_dir/live-remote'")" = 'live remote'
    echo "$target replacement replica recovery passed"
    configure_root --ignore "*.ignored" --direction receive "$local_root" "$endpoint"
    sync_once
    printf 'unexpected local edit\n' > "$local_root/script"
    remote "printf 'receive me\n' > '$remote_dir/new-output'"
    status=0
    sync_once > "$scratch/$target-receive" || status=$?
    test "$status" -eq 2
    grep 'conflict "project:script"' "$scratch/$target-receive"
    test "$(cat "$local_root/new-output")" = 'receive me'
    test "$(remote "cat '$remote_dir/script'")" = 'remote conflict'
    echo "$target receive-only sync and conflict passed"

    if [[ "$target" == container ]]; then
        configure_root --ignore "*.ignored" "$local_root" "$endpoint"
        printf 'remote conflict\n' > "$local_root/script"
        "$host_fileroach" sync --config "$local_root/fileroach.toml" > "$scratch/container-reconnect" &
        watch_pid=$!
        await_check grep -q 'Watching for changes' "$scratch/container-reconnect"
        docker rm -f "$container" >/dev/null
        container_created=
        start_container
        remote "mkdir '$remote_dir'"
        await_check remote "test -f '$remote_dir/live-local'"
        test "$(remote "cat '$remote_dir/live-local'")" = 'live local'
        remote "printf 'new container\n' > '$remote_dir/new-container'"
        await_check test -f "$local_root/new-container"
        test "$(cat "$local_root/new-container")" = 'new container'
        kill "$watch_pid"
        wait "$watch_pid" 2>/dev/null || true
        watch_pid=
        echo "$target live reconnect to a replacement container passed"
    fi
}

run_named_roots() {
    local target=$1
    local remote_dir=$2
    local endpoint=$3
    local local_root="$scratch/$target-named"
    mkdir -p "$local_root/code" "$local_root/output"
    remote "mkdir -p '$remote_dir/project' '$remote_dir/output'"
    printf 'workspace code\n' > "$local_root/code/main"
    remote "printf 'generated\n' > '$remote_dir/output/generated'"
    cat > "$local_root/fileroach.toml" <<CONFIG
ignore = ["*.secret"]
[roots.code]
local = "code"
remote = "project"
remote_endpoint = "$endpoint"
[roots.output]
local = "output"
remote = "output"
remote_endpoint = "$endpoint"
direction = "receive"
CONFIG
    "$host_fileroach" config --config "$local_root/fileroach.toml" | grep 'built_in_ignore'
    "$host_fileroach" sync --config "$local_root/fileroach.toml" --json > "$scratch/$target-json" &
    watch_pid=$!
    await_check grep -q '"type":"ready"' "$scratch/$target-json"
    "$host_fileroach" status --config "$local_root/fileroach.toml" --json | grep '"connected":true'
    "$host_fileroach" flush --config "$local_root/fileroach.toml"
    test "$(cat "$local_root/output/generated")" = generated
    test "$(remote "cat '$remote_dir/project/main'")" = 'workspace code'

    # Put each version in place while the client is suspended so neither change
    # can arrive before the other version has been written.
    kill -STOP "$watch_pid"
    printf 'local winner\n' > "$local_root/code/main"
    remote "printf 'other edit\n' > '$remote_dir/project/main'"
    kill -CONT "$watch_pid"
    await_check grep -q '"action":"conflict"' "$scratch/$target-json"
    local status=0
    "$host_fileroach" flush --config "$local_root/fileroach.toml" || status=$?
    test "$status" -eq 2
    "$host_fileroach" conflict list --config "$local_root/fileroach.toml" --path code:main --json | python3 -c '
import json, sys
item, = json.load(sys.stdin)["items"]
assert item["root"] == "code" and item["path"] == "main" and item["reason"] == "divergent_edits"
'
    local review="$scratch/$target-review"
    "$host_fileroach" conflict review code:main --config "$local_root/fileroach.toml" --output "$review"
    test "$(cat "$review/remote")" = 'other edit'
    if [[ "$target" == vm ]]; then
        "$host_fileroach" conflict resolve --review "$review" --keep local --config "$local_root/fileroach.toml"
    else
        printf 'local winner\n' | "$host_fileroach" conflict resolve --review "$review" --from-file - --config "$local_root/fileroach.toml"
    fi
    "$host_fileroach" flush --config "$local_root/fileroach.toml"
    test "$(remote "cat '$remote_dir/project/main'")" = 'local winner'
    kill "$watch_pid"
    wait "$watch_pid"
    watch_pid=

    printf '\n[roots.overlap]\nlocal = "code"\nremote = "other"\nremote_endpoint = "%s"\n' "$endpoint" >> "$local_root/fileroach.toml"
    if "$host_fileroach" sync --config "$local_root/fileroach.toml" --once; then
        echo 'overlapping roots were accepted' >&2
        exit 1
    fi
    echo "$target named roots, JSON status, flush, conflict resolution and root validation passed"
}

await_check() {
    for attempt in {1..50}; do
        if "$@"; then return 0; fi
        sleep 0.2
    done
    printf 'Timed out waiting for sync while running %s\n' "$*" >&2
    return 1
}

run_suite vm "$vm_root/workspace" "ssh://$vm$vm_root/workspace"
run_suite container /tmp/workspace "docker:$container/tmp/workspace"

# Run both guest transports in one session and replace the container while SSH stays live.
mkdir -p "$scratch/multi-config" "$scratch/multi-source" "$scratch/multi-results"
printf 'surviving source\n' > "$scratch/multi-source/source"
printf 'surviving result\n' > "$scratch/multi-results/result"
"${ssh_command[@]}" "mkdir '$vm_root/multi'"
docker exec "$container" mkdir /tmp/multi
multi="$scratch/multi-config/fileroach.toml"
cat > "$multi" <<CONFIG
[roots.source]
local = "$scratch/multi-source"
remote = "."
remote_endpoint = "ssh://$vm$vm_root/multi"
[roots.results]
local = "$scratch/multi-results"
remote = "."
remote_endpoint = "docker:$container/tmp/multi"
CONFIG
"$host_fileroach" sync --config "$multi" --json > "$scratch/multi-watch" 2>&1 &
watch_pid=$!
await_check grep -q '"type":"ready"' "$scratch/multi-watch"
docker rm -f "$container" >/dev/null
container_created=
await_check grep -q '"root":"results","type":"disconnected"' "$scratch/multi-watch"
printf 'SSH update during container outage\n' > "$scratch/multi-source/during-outage"
"$host_fileroach" flush --config "$multi" --root source --timeout 5
test "$("${ssh_command[@]}" "cat '$vm_root/multi/during-outage'")" = 'SSH update during container outage'
if "$host_fileroach" flush --config "$multi" --timeout 5; then
    echo 'whole-config flush succeeded with a disconnected root' >&2
    exit 1
fi
start_container
docker exec "$container" mkdir /tmp/multi
await_check docker exec "$container" test -f /tmp/multi/result
"$host_fileroach" flush --config "$multi" --timeout 5
test "$(docker exec "$container" cat /tmp/multi/result)" = 'surviving result'
kill "$watch_pid"
wait "$watch_pid"
watch_pid=
echo 'One config synchronized SSH and Docker independently through a replacement'

run_named_roots vm "$vm_root/named" "ssh://$vm$vm_root/named"
run_named_roots container /tmp/named "docker:$container/tmp/named"

mkdir "$scratch/low-fd"
"${ssh_command[@]}" "mkdir '$vm_root/low-fd'"
for index in {1..180}; do
    mkdir "$scratch/low-fd/$index"
    printf 'first %s\n' "$index" > "$scratch/low-fd/$index/file"
done
configure_root "$scratch/low-fd" "ssh://$vm$vm_root/low-fd"
(ulimit -n 64; exec "$host_fileroach" sync --config "$scratch/low-fd/fileroach.toml") > "$scratch/low-fd-watch" &
watch_pid=$!
await_check grep -q 'Selected roots synchronized. Watching for changes' "$scratch/low-fd-watch"
"${ssh_command[@]}" "cd '$vm_root/low-fd'; for index in \$(seq 180); do test \"\$(cat \$index/file)\" = \"first \$index\" || exit 1; done"
kill "$watch_pid"
wait "$watch_pid"
watch_pid=
for index in {1..180}; do
    printf 'second %s\n' "$index" > "$scratch/low-fd/$index/file"
done
(ulimit -n 64; exec "$host_fileroach" sync --config "$scratch/low-fd/fileroach.toml" --once) > "$scratch/low-fd-watch"
"${ssh_command[@]}" "cd '$vm_root/low-fd'; for index in \$(seq 180); do test \"\$(cat \$index/file)\" = \"second \$index\" || exit 1; done"
echo 'VM seed and replacement converged with 64 client file descriptors'

mkdir "$scratch/filesystem"
docker exec "$container" sh -ec 'mkdir /tmp/filesystem; printf "utf8 filename\n" > /tmp/filesystem/café'
sync_target "$scratch/filesystem" "docker:$container/tmp/filesystem" --once
test "$(cat "$scratch/filesystem/café")" = 'utf8 filename'
mkdir "$scratch/case-probe"
touch "$scratch/case-probe/Probe"
if [[ -e "$scratch/case-probe/probe" ]]; then
    printf 'local case spelling\n' > "$scratch/filesystem/Collision"
    docker exec "$container" sh -ec 'printf "guest case spelling\n" > /tmp/filesystem/collision'
    if sync_target "$scratch/filesystem" "docker:$container/tmp/filesystem" --once; then
        echo 'case-colliding destination was accepted' >&2
        exit 1
    fi
    test "$(cat "$scratch/filesystem/Collision")" = 'local case spelling'
    test "$(docker exec "$container" cat /tmp/filesystem/collision)" = 'guest case spelling'
    echo 'cross-platform case collision preserved both versions'
fi
echo 'Unicode filename round trip passed'

mkdir "$scratch/permission"
docker exec "$container" sh -ec 'mkdir -p /tmp/permission/locked; printf private >/tmp/permission/locked/file; chmod 000 /tmp/permission/locked'
if sync_target "$scratch/permission" "docker:$container/tmp/permission" --once; then
    echo 'unreadable path was not reported' >&2
    exit 1
fi
docker exec "$container" chmod 700 /tmp/permission/locked
sync_target "$scratch/permission" "docker:$container/tmp/permission" --once
test "$(cat "$scratch/permission/locked/file")" = private
echo 'permission failure reported and recovered'

mkdir "$scratch/full-disk"
printf 'complete previous contents\n' > "$scratch/full-disk/object"
sync_target "$scratch/full-disk" "docker:$container/limited" --once
dd if=/dev/zero of="$scratch/full-disk/object" bs=1048576 count=2 2>/dev/null
if sync_target "$scratch/full-disk" "docker:$container/limited" --once; then
    echo 'disk exhaustion was not reported' >&2
    exit 1
fi
test "$(docker exec "$container" cat /limited/object)" = 'complete previous contents'
printf 'complete previous contents\n' > "$scratch/full-disk/object"
sync_target "$scratch/full-disk" "docker:$container/limited" --once
printf 'complete new contents\n' > "$scratch/full-disk/object"
sync_target "$scratch/full-disk" "docker:$container/limited" --once
test "$(docker exec "$container" cat /limited/object)" = 'complete new contents'
echo 'container disk exhaustion preserved the prior file and recovered'

mkdir "$scratch/staging-budget"
printf 'acknowledged contents\n' > "$scratch/staging-budget/object"
docker exec "$container" mkdir /tmp/staging-budget
configure_root --process "$scratch/staging-budget" \
    docker exec -i -e FILEROACH_MAX_STAGING_BYTES=65536 "$container" \
    /usr/local/bin/fileroach agent --stdio /tmp/staging-budget
staging_sync() {
    "$host_fileroach" sync --config "$scratch/staging-budget/fileroach.toml" --once
}
staging_sync
dd if=/dev/zero of="$scratch/staging-budget/object" bs=131072 count=1 2>/dev/null
if staging_sync > "$scratch/staging-budget.log" 2>&1; then
    echo 'staging quota was not enforced' >&2
    exit 1
fi
grep 'transfer exceeds FILEROACH_MAX_STAGING_BYTES' "$scratch/staging-budget.log"
test "$(docker exec "$container" cat /tmp/staging-budget/object)" = 'acknowledged contents'
docker exec "$container" sh -ec 'set -- /tmp/staging-budget/.fileroach/stage-*; test ! -e "$1"'

# Exercise provisioning on both guests with the test-installed binaries removed.
"${ssh_command[@]}" 'rm -f "$HOME/.local/bin/fileroach"'
vm_install=
docker exec --user 0 "$container" rm /usr/local/bin/fileroach
mkdir -p "$scratch/agents" "$scratch/provision"
cp "$linux_fileroach" "$scratch/agents/fileroach-linux-aarch64"
export FILEROACH_AGENT_DIR="$scratch/agents"
printf 'verified sidecar\n' > "$scratch/provision/synthetic"
"${ssh_command[@]}" "mkdir '$vm_root/provision'"
docker exec "$container" mkdir /tmp/provision
sync_target "$scratch/provision" "ssh://$vm$vm_root/provision" --once
sync_target "$scratch/provision" "docker:$container/tmp/provision" --once
"${ssh_command[@]}" "cat '$vm_root/provision/synthetic'" | cmp "$scratch/provision/synthetic" -
docker exec "$container" cat /tmp/provision/synthetic | cmp "$scratch/provision/synthetic" -
echo 'OrbStack VM and container automatic provisioning passed'
