# WireGuard design audit and performance follow-up

The architecture follows the WireGuard analogy in how a user configures and composes it. The initial tests used the packaged protocol 14 binaries and explicitly labeled experimental builds. The [optimization results](performance-progress.md) track the work since this audit. [Raw results](../benchmarks/results/followup)

## WireGuard-inspired philosophy

| Principle | Fileroach assessment |
| --- | --- |
| A small conceptual surface and predictable configuration | One command pairs a workspace with a peer. Optional configuration expresses named roots, direction, and ignores. Replica replacement uses the same workflow. A newly provisioned sandbox may still require the caller to supply its new endpoint. |
| Native abstractions and clear responsibility | Files stay on the ordinary filesystem. The replication engine handles reconciliation and recovery. The launcher handles SSH, Docker, and generic process transport. The Vercel example owns provisioning. The user decides which paths to share. |
| Composable, independently useful core | The foreground CLI, structured changes, and durable flush are useful on their own. External tools can build on them. Recovery metadata belongs to sync and historical content retention belongs to an optional consumer. |
| Secure defaults and a reviewable surface | OpenSSH verifies hosts. HTTPS validates the certificate and authenticates the client with a token. Workspace access is scoped to an authorized root. The custom sync protocol still needs independent review. Its 64 MiB control-frame ceiling deserves reduction alongside manifest pagination. |
| Excellent performance and minimal resource use | Linux localhost and idle CPU meet their targets. macOS save latency and RSS, initial seed time, and downloads on constrained links still need work. |

The closest WireGuard parallel is a narrow mechanism that reuses ordinary operating-system interfaces and leaves orchestration to the caller. WireGuard also treats protocol size, bounded work, and auditability as design properties. Fileroach should judge a performance change by whether it preserves those properties, recovery invariants, and the one-command experience. [WireGuard design](https://www.wireguard.com/) · [WireGuard paper](https://www.wireguard.com/papers/wireguard.pdf)

## Where to spend engineering time

| Priority | Measured evidence | Change to prototype and tradeoff |
| --- | --- | --- |
| Constrained downloads | The 64 KiB stop-and-wait path reached 3.17 Mbps in isolation on a 9.95 Mbps raw route. Raising the range to 512 KiB reached 7.60 Mbps in isolation. Under concurrent edits the wider range pushed interactive p95 from 2.31× to 5.23× the unloaded baseline. | Keep small wire chunks and try a bounded window with a receiver-side priority scheduler. Control and small edits need a chance to run ahead of bulk bytes. This adds explicit in-flight state and replay tests. The fixed larger range is a useful experiment and does not satisfy fairness. |
| macOS save latency and burst | A native notification probe measured 12.54 ms median for FSEvents and 0.84 ms for a directory kqueue notification after an atomic rename. Disabling file barriers and durable journal commits lowered full-sync arrival to 15.56 ms median. That diagnostic still missed the 10 ms median target. | Prototype a bounded directory kqueue hint for editor-style saves with FSEvents covering ordinary writes and the rest of the tree. The directory hint provides no filename and will cost descriptor budget and rescans. Also shorten the pre-install persistence path and coalesce safe barriers. Preserve verified staging, recovery, and durable `flush`. |
| Seed time | The packaged build needs roughly 0.75 s off its 4.64 s seed to match 3× its paired rsync result. In a profiled seed trial, the client spent 0.88 s observing and planning, 0.06 s preparing the journal, and 2.92 s in the transfer loop. | Profile per-batch sender and receiver work before choosing an optimization. Try reusing a small worker pool and overlapping the next batch's preparation with the current batch's install. This can avoid per-batch thread churn and serial waits. Bound staged bytes and maintain deterministic application order. |
| macOS RSS | Idle holds at 26.1 MiB, 6.1 MiB above target. Sampled startup peak at 100,000 files was 110.3 MiB, 10.3 MiB above target. Linux isolated-edit p95 stayed around 5.5 ms from 1,000 to 100,000 files. | Start by sharing the local path and fingerprint records with the manifest. Follow with paged reconciliation and bounded control frames if needed. Smaller indexes reduce memory, while fetching each edit's baseline from disk could hurt the measured hot path. |
| Append and binary I/O | On a persistent session, 100 × 2 KiB appends took 62.53 s. The sender read 9.78 GiB through system calls and the receiver accounted for 4.93 GiB of storage writes. The earlier wire run transferred only 275,402 bytes in both directions. | Compute the append-prefix check during the existing source scan, then evaluate reflink staging with a normal portable copy fallback. This saves duplicate work. Arbitrary rewrites, truncations, and concurrent changes still require verification. A reflink reduces copy I/O only where the filesystem supports it. |

The first two priorities address failures tied directly to the design goals. A single automatic policy should choose window sizes and use available filesystem capabilities. New user-facing performance modes would make configuration harder to predict. Apple documents the difference between its filesystem sync calls and storage-cache guarantees. The process-kill results do not justify weakening the power-loss contract. [Apple fsync documentation](https://developer.apple.com/library/archive/documentation/System/Conceptual/ManPages_iPhoneOS/man2/fsync.2.html)

## Verified figures

### Reverse throughput and fairness

The shaped profile added 100 ms RTT and capped each direction at 10 Mbps. The raw reverse SSH stream delivered 32 MiB at **9.95 Mbps**. The sequential gate therefore requires **6.96 Mbps**. An unshaped SSH stream staged the data in the VM before measurement. Every Fileroach transfer reconstructed the complete SHA-256-verified file.

| Build | 32 MiB with no interactive workload | 64 MiB with 60 interactive edits | Unloaded → loaded interactive p95 |
| --- | ---: | ---: | ---: |
| Packaged Fileroach, 64 KiB requested ranges | 3.17 Mbps, 32% of the measured line | 3.11 Mbps | 122.85 → 283.85 ms, 2.31× |
| Experiment, 512 KiB requested ranges | 7.60 Mbps, 76% of the measured line | 6.87 Mbps | 136.27 → 712.74 ms, 5.23× |

The shorter 64 MiB fairness diagnostic demonstrates the regression and does not replace the prescribed 500 MiB run. The existing 500 MiB upload result remains 94.5% of measured upload capacity with 1.032× interactive p95. On a separate 50 ms RTT run with ±10 ms jitter per leg, 1,000 saves reached 124.3 ms p95 and 171.5 ms p99. That run exceeded 100 ms. The earlier fixed-delay p95 was 99.8 ms.

### macOS stage timing and notification latency

The 1,000-edit timed release build measured 33.56 ms median arrival and 72.35 ms median durable acknowledgment on APFS. The main stage medians were 0.34 ms observing and planning after wake-up, 5.06 ms preparing the sender's journal, 4.36 ms syncing the receiver's staged file, 24.67 ms for the full receiver install, 9.88 ms persisting the receiver generation, and 14.70 ms for the sender's work after the peer acknowledgment. Receiver install includes work before and after the file becomes visible. The individual medians come from distributions rather than a single common trace.

The independent watcher probe used 1,000 atomic renames in one directory. FSEvents reached **12.54 ms p50 / 14.65 ms p95**. The kqueue directory hint reached **0.84 ms p50 / 4.34 ms p95**. Those are notification times. The faster result does not include discovering which file changed, handling in-place writes, or persistence. The diagnostic build that disabled durability reached **15.56 ms p50 / 17.77 ms p95** end to end. Use it to locate time in the critical path. Its applied event does not establish durability.

### Cache state, scale, and recovery

- On the OrbStack VM's Btrfs volume, three 20,000-file empty-destination runs with 100% sampled warm source page residency had a median of **11.99 s**. Three runs with 0% sampled source page residency had a median of **9.54 s**. The observations overlap in range under VM and host load. The residency check covers Linux data pages, while directory metadata, VM backing storage, and host caches remain separate. These results do not replace the matched Mac-to-VM rsync comparison.
- Across 1,000 atomic replacements per tree on the Ubuntu VM's tmpfs, p95 arrival was **5.52 ms at 1,000 files** and **5.48 ms at 100,000**. Durable p95 was **5.71 ms** and **6.24 ms**, respectively.
- The directed macOS crash tests took **61–141 ms** on restart to reconcile or return an explicit conflict. Those times include CLI and peer startup. They exclude disconnect detection and manual conflict resolution. Five scenarios intentionally returned a conflict to preserve both copies.

### Differential and append resource cost

The 1 GiB interior rewrite on Btrfs took **14.50 s** to acknowledge and consumed **5.10 CPU s** at the sender plus **10.35 CPU s** at the receiver. Peak RSS was **9.2 / 8.7 MiB**. System-call read counters rose by **2.00 / 4.00 GiB** and receiver storage-accounted writes by about **1.00 GiB**. The guest's physical-read accounting was near zero because the file pages were warm. These I/O counters include control reads and represent guest accounting.

In the same persistent-session harness, 100 appends to an initially 50 MiB file had **614 ms median** and **686 ms p95** durable latency. Sender and receiver used **22.88 / 47.35 CPU s**, and system-call read counters rose by **9.78 / 19.52 GiB**. Fileroach is economical on the wire for this workload. Full-prefix verification and full-file reconstruction dominate the work inside the endpoints.

In the instrumented append run, the sender spent a median of **112.65 ms** rechecking the old prefix after **114.31 ms** observing and planning. The receiver's full install step took **236.84 ms median**, after it had already rebuilt the staged file. Both runs verified the final SHA-256.

For the 4 KiB shifted insert in a 100 MiB file, local rsync 3.4.1 with rolling checksums sent **127,125 bytes** in total and reconstructed the expected hash on all three trials. It took **0.246 s** at the median. Fileroach's earlier FastCDC run used **205,542 protocol bytes** and took **1.97 s** including its own integrity and durability workflow. The results compare the two tools' end-to-end workflows. They do not isolate the two chunking strategies from the tools that use them.

## Reproduce

Use the packaged builds for the standard measurements. Run the cache and process-I/O commands inside Linux. Use matching experimental client and agent builds for the download experiment. Start experiments from `0d7eeea` in a disposable checkout and use `git apply --unidiff-zero` with the corresponding patch from [`benchmarks/experiments`](../benchmarks/experiments). The no-durability experiment belongs on synthetic fixtures only. Copy `watcher_probe.rs` into the scratch checkout's `examples` directory. Run `cargo run --release --example watcher_probe` for FSEvents, or append `-- kqueue` for the directory hint.

```sh
python3 benchmarks/link_capacity.py ubuntu@orb --download --mebibytes 32
python3 benchmarks/fairness.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --download --edits 0 --mebibytes 32
python3 benchmarks/fairness.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --download --mebibytes 64
python3 benchmarks/local_latency.py LINUX_FILEROACH --files 100000 --replace --ack --singles-only
python3 benchmarks/cache_seed.py LINUX_FILEROACH
python3 benchmarks/live_io.py LINUX_FILEROACH
python3 benchmarks/live_io.py INSTRUMENTED_LINUX_FILEROACH --appends-only --stages
cargo build --locked --features fault-injection
python3 tests/fault_boundaries.py target/debug/fileroach --timings
```

For the APFS stage profile, run the local latency harness included in the stage-profile patch with `--replace --ack` and set `FILEROACH_PROFILE_LOG` to a writable output path. For the jitter run use `ssh_compare.py` with `--seed-runs 0 --rtt-ms 50 --mbps 100 --jitter-ms 10`.
