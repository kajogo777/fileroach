# Acceptance status

The greenfield Rust executable implements the v0.1 replication engine. The core operates on ordinary files using local filesystem notifications, two-peer reconciliation, and a compactable recovery journal. The foreground CLI can establish a session with an existing SSH or Docker endpoint using one command. An application can consume applied changes, verified small-file captures, and a durable flush boundary. History and provider integration use these interfaces outside the replication engine.

| Area | Verified in this branch |
| --- | --- |
| Platform and tooling | Stripped macOS arm64, Linux arm64, and static Linux x86-64 executables. Cargo tests and Clippy on macOS and Linux arm64. A Mac client with a 64-descriptor soft limit seeded 180 directories to the Linux VM and subsequently replaced their files. |
| Local targets | Real OrbStack Ubuntu over SSH and a disposable OrbStack Docker container. Byte-for-byte reads and an independent filesystem for each target. |
| Vercel transport | HTTPS WebSocket through Sandbox ingress on two disposable x86-64 Sandboxes. Authentication failure, bidirectional transfer, verified append and replacement from surviving files. The acceptance script stopped and removed both sandboxes. |
| Correctness | Bidirectional creates, edits and deletes, batched reverse seed, editor-style saves, regular files, mode bits, relative symlinks, empty directories, type transitions, directory inode replacement, Unicode filenames, case-folding collisions, ignore policy, conflicts, resolution, directional roots, overlapping-root rejection, and VM/container rehydration. |
| Filesystem observation | The Linux VM converged after filling the inotify queue while the observing client was stopped. Fault injection returned ENOSPC from inotify and exercised the verification fallback. A real unreadable container directory produced a diagnostic and recovered after access was restored. |
| Offline model | Independent deterministic randomized offline edit/reconnect runs. Workspace identity and durable generation tests cover copied markers and restored peer generations. |
| Interruption and disk failure | Black-box transport cut before install and lost acknowledgment after install, targeted process kills around transfer, install, journal commits, and acknowledgment on macOS and Linux, two macOS batch-directory barrier process kills, partial batch exchange recovery, and a size-limited container test that refused a replacement with the previous file intact. Nine abrupt ext4 guest shutdown cases passed, including a download published locally before journal completion. |
| Validation | Real stdio executable rejected a bad version, malformed and oversized frames, forbidden roots, escaping paths, duplicate operation identifiers and invalid digests. The receiver refused a directory replaced by an external symlink while the new file was still transferring. Tests also exercised bounded decompression. |
| Composability | CLI JSON status, explicit flush, safe resolution, capture identity and availability, and a slow consumer that detected missed events and obtained a fresh durable boundary. A flush during a throttled OrbStack download waited beyond 15 seconds and returned after the durable barrier. |
| Session resource limits | A local authenticated listener served two independent workspace roots concurrently. Manifest accounting tests cover replacements, deletions, and the cumulative limit. The OrbStack container refused a replacement over its staging quota and retained the acknowledged file. |
| Performance | Raw measured comparisons with Tomo, Mutagen, Synx, Syncthing and rsync. Linux localhost met the measured interactive thresholds. Differential transfer and constrained upload fairness met their byte and latency-ratio targets. |

## Open release gates

The optimized builds met the measured 100,000-file peak RSS, 30-minute idle CPU and RSS, paired rsync seed ratio, constrained download throughput, 500 MiB download fairness, regional and closely spaced distant latency, and both APFS burst targets. APFS median save latency remains above target. APFS single-edit p95 has shown run-to-run variation. [Benchmark report](benchmarks.md) · [Optimization results](performance-progress.md)

The fault injection build kills a single operation at specific durability boundaries. A complete power-loss filesystem campaign and an independently moderated first-use UX session remain outstanding. The independent model covers randomized offline mutations and renames with reconnects, while directed tests cover crashes and transport failure.

An install that detects a concurrent destination write restores the displaced entry when the just-installed version is still intact. Reconnection can then report the conflict using the ordinary path. If the installed entry changed again during recovery, Fileroach preserves the displaced bytes in an excluded `.bento/recovery-*` or `.bento/batch-*` file for manual inspection.

Conflict resolution follow-up. Review what the CLI shows after independent edits and genuinely uncertain publication. Make it easy to inspect both versions and any recovered payload, understand why Fileroach paused, and confirm the result after choosing a version. The large-file receiver-kill fixture now checks that a transfer interrupted during private staging recovers without an explicit resolution.

Plaintext proxy backends depend on deployment isolation. Synchronized symlink targets receive lexical checks, and downstream applications have their own link-following behavior. Staging space checks are local to each workspace. Operators can use filesystem quotas to enforce a reserve across concurrent workspaces. [Trust model](security.md)
