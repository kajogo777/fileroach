# Acceptance status

## Symmetric peer branch

| Check | Result |
| --- | --- |
| Native TCP, SSH forwarding, Vercel HTTPS | Bidirectional verified transfers with enrolled public keys and the same inner encryption. SSH enrollment created both configs on a known host. The packaged macOS arm64 and Linux x86-64 candidate passed the Vercel Sandbox check. The disposable sandbox rejected a wrong key, verified the upload and download, and was removed. [Raw outcomes](../benchmarks/results/optimization/release-blockers-recovery.jsonl) |
| Private tailnet | Both peers used Tailscale and MagicDNS in an isolated Headscale network. Sync passed over a verified direct path and over the fixture's DERP relay with direct UDP disabled. [Raw outcomes](../benchmarks/results/optimization/release-blockers-recovery.jsonl) · [Local tailnet fixture](../tests/native_tailnet.py) |
| OrbStack Ubuntu Btrfs and Docker | Native CLI suites passed with simultaneous dials, role reversal, local direction and ignore policy, and fault injection. The Mac also synced files in both directions with a disposable Docker container through its published port. |
| Interrupted transfers | Both roles recovered fresh files, deletions, and partially installed batches from durable intent or complete receipt history. Reconnection preserved independent edits. An admitted `flush` can wait across a peer reconnect. |
| ext4 and Btrfs guest power loss | Nineteen VM cuts covered flush, receipts, partial publication, a deletion, checkpoints, and the Btrfs cold-seed data barrier. The checks inspected files before restarting Fileroach and reversing the dial. [Raw outcomes](../benchmarks/results/optimization/release-blockers-recovery.jsonl) |
| Conflict workflow | A Codex CLI agent used default text commands to inspect and resolve from the listening peer. A saved review survived dial reversal in the CLI regression suite. |
| Change events and offline previews | Both peers emitted locally oriented change events with verified captures. A Codex CLI agent used default text output to identify a local edit while disconnected. |
| Foreground saves during 500 MiB transfers | On a shaped SSH route, save p95 stayed within 2× unloaded in both directions. Both verified transfers kept progressing during 48 foreground saves. [Performance results](performance-progress.md#saves-during-a-constrained-transfer) |
| 20,000-file cold seed | Within the 3× target on the matched OrbStack Btrfs fixture. The benchmark distinguishes the shared durable checkpoint from plain rsync's file visibility. [Cold seed results](performance-progress.md#release-candidate-with-recoverable-creates-and-deletes) |

Vercel enrollment targets an existing sandbox and requires a Linux binary for its architecture. SSH enrollment uses an already installed peer executable. [Symmetric peer behavior](peer-sync.md)

## Prior replication engine

The greenfield Rust executable implements the v0.1 replication engine. The core operates on ordinary files using local filesystem notifications, two-peer reconciliation, and a compactable recovery journal. The foreground CLI can establish a session with an existing SSH or Docker endpoint using one command. An application can consume applied changes, verified small-file captures, and a durable flush boundary. History and provider integration use these interfaces outside the replication engine.

| Area | Verified in this branch |
| --- | --- |
| Platform and tooling | Stripped macOS arm64, Linux arm64, and static Linux x86-64 executables. Cargo tests and Clippy on macOS and Linux arm64. A Mac client with a 64-descriptor soft limit seeded 180 directories to the Linux VM and subsequently replaced their files. |
| Local targets | Real OrbStack Ubuntu over SSH and a disposable OrbStack Docker container. Byte-for-byte reads and an independent filesystem for each target. |
| Multi-remote config | A single config ran SSH and Docker roots together. The SSH root flushed while the container was down, and the replacement container was rehydrated. Local tests also stalled a transport to verify the other root could flush independently. |
| Vercel transport | HTTPS WebSocket through Sandbox ingress on two disposable x86-64 Sandboxes. Authentication failure, bidirectional transfer, verified append and replacement from surviving files. The [acceptance test](../tests/vercel_acceptance.py) stopped and removed both sandboxes. |
| Correctness | Bidirectional creates, edits and deletes, batched reverse seed, editor-style saves, regular files, mode bits, relative symlinks, empty directories, type transitions, directory inode replacement, Unicode filenames, case-folding collisions, ignore policy, conflicts, resolution, directional roots, overlapping-root rejection, and VM/container rehydration. |
| Filesystem observation | The Linux VM converged after filling the inotify queue while the observing client was stopped. Fault injection returned ENOSPC from inotify and exercised the verification fallback. A real unreadable container directory produced a diagnostic and recovered after access was restored. |
| Offline model | Independent deterministic randomized offline edit/reconnect runs. Workspace identity and durable generation tests cover copied markers and restored peer generations. |
| Interruption and disk failure | Black-box transport cut before install and lost acknowledgment after install, targeted process kills around transfer, install, journal commits, and acknowledgment on macOS and Linux, two macOS batch-directory barrier process kills, partial batch exchange recovery, and a size-limited container test that refused a replacement with the previous file intact. Nine abrupt ext4 guest shutdown cases passed, including a download published locally before journal completion. |
| Validation | Real stdio executable rejected a bad version, malformed and oversized frames, forbidden roots, escaping paths, duplicate operation identifiers and invalid digests. The receiver refused a directory replaced by an external symlink while the new file was still transferring. Tests also exercised bounded decompression. |
| Composability | CLI JSON status, explicit flush, safe resolution, capture identity and availability, and a slow consumer that detected missed events and obtained a fresh durable boundary. A flush during a throttled OrbStack download waited beyond 15 seconds and returned after the durable barrier. |
| Text CLI workflows | Codex CLI agents used built-in help and default text to preview and start sync, work from a configured subdirectory, flush and stop, reconnect into a replacement peer over a custom transport, and connect to an authenticated loopback listener. Separate agent trials exercised conflict review, side selection, merging, and stale rejection. [Workflow tests](../README.md#cli-workflow-tests) |
| Session resource limits | A local authenticated listener served two independent workspace roots concurrently. Manifest accounting tests cover replacements, deletions, and the cumulative limit. The OrbStack container refused a replacement over its staging quota and retained the acknowledged file. |
| Performance | Raw measured comparisons with Tomo, Mutagen, Synx, Syncthing and rsync. Linux localhost met the measured interactive thresholds. Differential transfer and constrained upload fairness met their byte and latency-ratio targets. |

## Open release gates

The optimized builds met the measured 100,000-file peak RSS, 30-minute idle CPU and RSS, paired rsync seed ratio, constrained download throughput, 500 MiB download fairness, regional and closely spaced distant latency, and both APFS burst targets. A native APFS loopback check on the symmetric candidate measured 47.4 ms p50 and 57.9 ms p95 for 150 atomic 4 KiB saves. The localhost targets are 10 ms p50 and 30 ms p95. [Benchmark report](benchmarks.md) · [Optimization results](performance-progress.md)

The fault injection build kills a single operation at specific durability boundaries. A complete power-loss filesystem campaign and an independently moderated first-use UX session remain outstanding. The independent model covers randomized offline mutations and renames with reconnects, while directed tests cover crashes and transport failure.

An install that detects a concurrent destination write restores the displaced entry when the just-installed version is still intact. Reconnection can then report the conflict using the ordinary path. If the installed entry changed again during recovery, Fileroach preserves the displaced bytes in an excluded `.fileroach/recovery-*` or `.fileroach/batch-*` file for manual inspection.

The regular-file conflict workflow supports paged human and JSON listings, verified version previews, revision-checked side selection and merged content, and recovery of interrupted decisions. Filesystem type conflicts and displaced recovery payloads still require manual inspection and handling. [Conflict CLI](../README.md#resolve-a-conflict)

The feature-gated prior engine's plaintext proxy backend depends on deployment isolation. The symmetric peer protocol retains inner encryption through a proxy. Synchronized symlink targets receive lexical checks, and downstream applications have their own link-following behavior. Staging space checks are local to each workspace. Operators can use filesystem quotas to enforce a reserve across concurrent workspaces. [Trust model](security.md)
