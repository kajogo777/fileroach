# Fileroach benchmark results

The [raw JSONL results](../benchmarks/results) include the individual latency samples and seed trials. Measurements collected on December 6–7, 2026 cover several builds during development. The tables identify the relevant build where it affects comparison. The [optimization results](performance-progress.md) cover the subsequent constrained download, paired seed, memory, and append improvements.

## Setup

The client was a Mac15,8 with arm64, 64 GiB RAM, macOS 27.0.1 and APFS. The primary peer was an arm64 OrbStack Ubuntu 25.10 VM running kernel 7.2.12-orbstack. SSH benchmarks used the guest's tmpfs under `/tmp`. The Docker acceptance target used an overlay filesystem and a separate size-limited tmpfs for the disk-exhaustion test. Linux-only localhost benchmarks ran both peers inside the VM. macOS localhost benchmarks ran both peers on APFS. Fileroach used Rust 1.93.1, the locked dependency set and the stripped Cargo release profile.

The SSH comparison used a deterministic 20,000-file tree of 10,240-byte files in 200 directories, or 195.3 MiB before edits. Each seed ran three times against a new empty target. Live tests started with identical trees and used 1,000 individual 4 KiB appends and ten bursts of 100 appends. A separate guest monitor checked arrival and verified original payload hashes. The local benchmark used atomic editor-style saves, and the applied event measured the durable acknowledgment independently of arrival. Warm live runs allowed the initial reconciliation to settle. The fixture and monitor used OS page caches, so the empty-target seed times do not represent a cold disk cache. The checkout workload used the [ripgrep 15.1.0 source tree](https://github.com/BurntSushi/ripgrep/tree/af60c2de9d85e7f3d81c78601669468cf02dabab).

The benchmark used ordinary files and no repository history or dependency directories. Fileroach's default exclusions and durable commits were active. Tomo used the stock foreground `--plain` setting, with its bundled history behavior. Synx and Mutagen used their standard live modes. Syncthing used direct TCP with discovery, relays, GUI, upgrades, and file versioning disabled. Its watcher delay was configured to 0.1 s. rsync used `-a` over the same SSH route with no compression. Tools differ in their durability, history, and transport, so the table describes measured workflows.

## Latest comparison with Tomo and rsync

Fileroach `5fad948` overlaps the seed journal commit with private receiver staging. Each seed median below uses five fresh targets on the same Mac-to-OrbStack SSH route. Live results measure peer visibility across 100 individual appends and 25 bursts of 100 appends. [Raw samples](../benchmarks/results/comparison-staged-seed-v19.jsonl)

| Tool | 20k seed p50 | Single edit p50 / p95 | 100-edit burst p50 / p95 |
| --- | ---: | ---: | ---: |
| **Fileroach** | **1.471 s** | 22.8 / 25.9 ms | 48.0 / 96.2 ms |
| Tomo 0.2.9 | 1.719 s | 17.4 / 25.2 ms | 24.6 / 62.4 ms |
| rsync 3.4.1 | 1.273 s | — | — |

The Fileroach seed was 14% faster than Tomo and took 1.16× rsync's time. Some Fileroach seed trials overlapped QEMU verification. A separate three-trial seed-only run without concurrent validation measured **1.452 s for Fileroach, 1.667 s for Tomo and 1.326 s for rsync**. Tomo took about half the time for the median live burst. The [stage breakdown](performance-progress.md#overlapping-the-seed-journal-with-private-staging) separates seed-ready and durable completion from peer visibility.

## Six-tool comparison before staged seeding

The December 7, 2026 run used Fileroach `9f7418a` with ARM SHA-256 acceleration and 64 KiB upload buffering. All tools used the same Mac and OrbStack Ubuntu VM with a tmpfs destination. Each seed median uses three fresh targets. Live results measure peer visibility across 100 individual appends and 25 bursts of 100 appends. Syncthing used tuned direct TCP, and parts of its run overlapped separate validation on the same machine. [Raw comparison](../benchmarks/results/comparison-arm-v19.jsonl)

| Tool | 20k seed p50 | Single edit p50 / p95 | 100-edit burst p50 |
| --- | ---: | ---: | ---: |
| Fileroach, protocol 19 | 1.934 s | 23.6 / 28.6 ms | 44.1 ms |
| Tomo 0.2.9 | 1.786 s | 18.2 / 25.6 ms | 21.9 ms |
| Mutagen 0.18.1 | 4.063 s | 68.3 / 86.3 ms | 93.5 ms |
| Synx 0.2.0 | 1.821 s | 289.3 / 300.9 ms | 292.9 ms |
| Syncthing 2.1.6, tuned | 49.963 s | 1,417.2 / 1,429.0 ms | 1,544.8 ms |
| rsync 3.4.1 | 1.345 s | — | — |

Fileroach took 1.44× rsync's seed time and was within 8.3% of Tomo's seed time. Tomo took about half the time on the median burst. Syncthing's first edit sample took 38.2 s while the initial reconciliation was still settling. The separate [durable completion and CPU measurements](performance-progress.md#arm-hashing-and-buffered-uploads) describe the tradeoffs between Fileroach's builds.

## Cross-tool resilience suite

**Every tool kept the old file intact when its receiver was killed mid-transfer.** The differences were what happened to independent edits, whether an empty replacement could delete the source, and what the operator had to do to recover.

| Tool | Both sides edit offline | Peer comes back empty | Local delete meets a peer edit | After a receiver kill |
| --- | --- | --- | --- | --- |
| **Fileroach** | **Both edits kept in place** | **Source kept and peer reseeded** | **Deletion and edit kept. Conflict flagged.** | **Choose a version** |
| Tomo | Peer edit wins. Local edit absent from both histories. | Source kept and peer reseeded | Edit restored on both sides | Restart sync |
| Mutagen | **Both edits kept in place** | **Source file deleted** | Edit restored on both sides | Resume session |
| Synx | Peer edit wins. Local edit absent from live files and conflict copies. | **Source file deleted** | Edit restored on both sides | Restart sync |
| Syncthing | Both edits kept. One moved to a conflict copy. | Source kept. Missing folder marker blocks reseed. | Edit kept in place or as a conflict copy | Restart sync |
| rsync `-a` | Source edit overwrites the peer edit | Source kept and peer reseeded | Peer edit stays. `--delete` was off. | Rerun copy |

The table covers the tested versions and settings. Each tool ran three offline edit pairs, four delete-versus-edit trials, and one empty replacement at the same path. The receiver kill ran during a 16 MiB replacement after at least 4 MiB of receiver reads. All six tools eventually produced the expected SHA-256. A separate 128 MiB trial reproduced recovery for five tools. The Synx transfer did not reach the observed cut threshold in that trial. [Raw resilience results](../benchmarks/results/resilience-all-v19.jsonl)

The head-to-head receiver kill simulates process loss on tmpfs. Fileroach's separate ext4 QEMU power-cut fixtures check files before the agent starts after reboot. Equivalent power-cut outcomes for the other tools are unmeasured. [Fileroach durability results](performance-progress.md#arm-hashing-and-buffered-uploads)

## Protocol 19 head-to-head

The December 7, 2026 run used Fileroach `b3415fa` and the same Mac-to-OrbStack SSH route with a tmpfs destination for all five tools. It used three new targets per 20,000-file seed, 100 individual 4 KiB appends per live tool, and 25 bursts of 100 appends. These timings measure when the data appears at the peer. The [protocol 19 durability measurements](performance-progress.md#durable-protocol-19) time Fileroach's durable completion separately. [Raw performance samples](../benchmarks/results/comparison-v19.jsonl)

| Tool | 20k seed p50 | Single p50 | Single p95 | Single p99 | 100-edit burst p50 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Fileroach, protocol 19 | 2.222 s | 20.6 ms | 24.3 ms | 25.5 ms | 43.2 ms |
| Tomo 0.2.9 | 1.673 s | 15.1 ms | 20.4 ms | 29.5 ms | 21.0 ms |
| Mutagen 0.18.1 | 3.225 s | 75.3 ms | 89.2 ms | 99.2 ms | 95.2 ms |
| Synx 0.2.0 | 1.778 s | 291.1 ms | 302.5 ms | 305.6 ms | 292.5 ms |
| rsync 3.4.1 | 1.333 s | — | — | — | — |

Fileroach met the 3× seed target at 1.67× rsync's time. Against Tomo, Fileroach took 1.33× as long to seed and 2.06× as long for the median 100-edit burst. The p99 estimates come from 100 samples per live tool. rsync ran as a one-shot copy.

## Matched reliability checks

The [comparison runner](../benchmarks/reliability_compare.py) exercised Fileroach protocol 19, Tomo 0.2.9, and rsync 3.4.1 over SSH into disposable OrbStack Ubuntu workspaces. Each tool ran one receiver interruption, three offline divergences, and one empty peer replacement. It killed the receiving process during a 128 MiB replacement after observing at least 8 MiB of receiver reads. It compared the prior bytes immediately after the kill and checked the full replacement digest after recovery. [Raw reliability outcomes](../benchmarks/results/reliability-v19.jsonl)

| Scenario | Fileroach | Tomo | rsync `-a` |
| --- | --- | --- | --- |
| Receiver killed during replacement | Prior file intact. Restart surfaced a conflict. A keep-local resolution completed the transfer. | Prior file intact. Restart converged automatically. | Prior file intact. Rerunning the copy completed the transfer. |
| Independent edits while disconnected | Reported conflict and preserved both live edits in 3/3 trials. | Both live paths converged to the peer edit in 3/3 trials. History on both endpoints could restore the baseline and peer edit. The independent source edit was unrecoverable through those histories. | Copied source edit over the peer edit in 3/3 trials, as expected for one-way copy. |
| Empty replacement at the same peer path | Source preserved, replacement reseeded. | Source preserved, replacement reseeded. | Source preserved, replacement reseeded. |

The offline fixture writes a same-size source edit followed by a different-size peer edit with the session stopped. The runner restores every listed Tomo history version through the public CLI. The interrupted-transfer check is process loss on tmpfs. Fileroach separately passed 26 process-boundary and race checks per platform on macOS and Linux and six abrupt QEMU ext4 guest power cuts, with the target checked before Fileroach reopened the workspace. Comparative power-cut coverage and reliability results for Mutagen, Synx, and Syncthing are unmeasured here. [Fileroach durability checks](performance-progress.md#durable-protocol-19)

## Protocol 18 head-to-head

The December 7, 2026 rerun used Fileroach `1bec76e`. Fileroach and the two competing tools ran in separate invocations of the same harness on the same Mac and OrbStack VM. Each seed median uses three fresh targets. Live latency measures visibility after 1,000 individual 4 KiB appends and ten 100-edit bursts. [Raw results](../benchmarks/results/comparison-v18.jsonl)

| Tool | 20k seed arrival p50 | Single p50 | Single p95 | Single p99 | 100-edit burst p50 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Fileroach, protocol 18 | 3.161 s | 22.7 ms | 26.3 ms | 28.2 ms | 52.6 ms |
| Tomo 0.2.9 | 1.655 s | 18.4 ms | 46.9 ms | 73.1 ms | 25.1 ms |
| rsync 3.4.1 | 1.301 s | — | — | — | — |

Fileroach seeded in 2.43× the rsync time, within the 3× target. Tomo recorded the fastest seed among the live tools and the fastest 100-edit burst. Fileroach recorded the lowest single-edit p95.

## Protocol 17 head-to-head

Measured on December 7, 2026 with the protocol 17 Fileroach binary built from `a242c4e`. Each seed median uses three fresh targets. Live latency is save-to-peer visibility for 1,000 individual 4 KiB appends and ten 100-edit bursts. Syncthing used tuned direct TCP with a 0.1 s watcher delay. [Raw protocol 17 results](../benchmarks/results/comparison-current.jsonl)

| Tool | 20k seed median | Single p50 | Single p95 | Single p99 | 100-edit burst median |
| --- | ---: | ---: | ---: | ---: | ---: |
| Fileroach, protocol 17 | 3.228 s | 21.3 ms | 25.2 ms | 27.4 ms | 86.7 ms |
| Tomo 0.2.9 | 1.669 s | 17.4 ms | 45.9 ms | 67.0 ms | 17.8 ms |
| Mutagen 0.18.1 | 4.949 s | 71.9 ms | 87.6 ms | 92.7 ms | 86.8 ms |
| Synx 0.2.0 | 1.815 s | 292.4 ms | 307.8 ms | 314.6 ms | 290.1 ms |
| Syncthing 2.1.6, tuned | 49.002 s | 1,427.0 ms | 1,436.1 ms | 1,447.9 ms | 1,573.2 ms |
| rsync 3.4.1 | 1.287 s | — | — | — | — |

Fileroach recorded the lowest single-edit p95 and p99 and seeded in 2.51× the rsync time. Tomo led the live median and the 100-edit burst and had the fastest seed among the live sync tools.

## Earlier head-to-head runs

| Tool | 20k seed median | Single p50 | Single p95 | Single p99 | 100-edit burst median |
| --- | ---: | ---: | ---: | ---: | ---: |
| Fileroach, packaged protocol 14 build | 4.636 s | 21.6 ms | 46.2 ms | 92.0 ms | 107.2 ms |
| Fileroach, protocol 13 with grouped installs | 4.637 s | 20.8 ms | 29.3 ms | 39.6 ms | 89.7 ms |
| Fileroach, earlier comparison build | 6.533 s | 25.2 ms | 33.9 ms | 38.4 ms | 102.5 ms |
| Tomo 0.2.9 | 1.740 s | 18.9 ms | 49.4 ms | 61.7 ms | 38.5 ms |
| Mutagen 0.18.1 | 5.102 s | 73.0 ms | 91.6 ms | 101.9 ms | 99.8 ms |
| Synx 0.2.0 | 1.910 s | 299.9 ms | 316.9 ms | 333.3 ms | 417.6 ms |
| Syncthing 2.1.6, tuned | 50.091 s | 1,418.4 ms | 1,433.4 ms | 1,456.2 ms | 1,557.9 ms |
| rsync 3.4.1, grouped comparison run | 1.115 s | — | — | — | — |
| rsync 3.4.1, packaged comparison run | 1.296 s | — | — | — | — |

Fileroach recorded the lowest live p95 of the tested configurations. Tomo recorded the fastest live median and burst. The packaged build seeded the standard tree in 3.58× the matched rsync time, above the 3× target. Its three trials took 4.636 s, 4.962 s, and 4.185 s. Other benchmark jobs overlapped the packaged run on the same machine. The earlier grouped run and the packaged run show the tail latency range observed across those sessions. Read the Syncthing measurement as specific to this tuned direct-TCP run.

A short Syncthing check at its documented 10 s watcher setting produced five single-edit arrivals with a median of 9.98 s and one 100-file burst at 10.16 s. Those samples are recorded separately from the 1,000-edit tuned distribution. [Syncthing configuration](https://docs.syncthing.net/users/config?version=v2.1.6)

## Latency and capacity

| Protocol 14 workload | Arrival p50 | Arrival p95 | Arrival p99 | Durable p95 |
| --- | ---: | ---: | ---: | ---: |
| Linux localhost, 4 KiB edit | 2.32 ms | 5.34 ms | 9.46 ms | 5.44 ms |
| macOS localhost, 4 KiB edit | 34.23 ms | 48.69 ms | 65.46 ms | 99.82 ms |
| macOS localhost, packaged 4 KiB replacement | 34.82 ms | 44.57 ms | 50.03 ms | 88.62 ms |
| SSH, 20 ms added RTT at 100 Mbps | 41.7 ms | 55.5 ms | 58.3 ms | — |
| SSH, 50 ms added RTT at 100 Mbps | 79.7 ms | 99.8 ms | 113.3 ms | — |
| SSH, 150 ms added RTT at 50 Mbps, 200 ms pause after each arrival | 103.7 ms | 111.2 ms | 116.8 ms | — |
| SSH, 150 ms added RTT at 50 Mbps, packaged build, 7–25 ms pause | 180.4 ms | 216.9 ms | 275.2 ms | — |
| SSH, 150 ms added RTT at 50 Mbps, grouped protocol 13 | 183.0 ms | 226.9 ms | 364.8 ms | — |

Linux localhost met both single-edit latency thresholds. The median of a 100-file burst was 22.8 ms on Linux and 567.0 ms on macOS. The median of a 1,000-file burst was 210.3 ms on Linux and 4.208 s on macOS. The regional run improved from 143.9 ms p95 to 99.8 ms, meeting the 100 ms threshold with little margin. The isolated distant run met the 200 ms threshold. Closely spaced distant edits exceeded it by 16.9 ms at p95. The shaper adds latency to the host-to-VM route, so the measured route includes the unshaped local transport time.

On APFS, grouping stage persistence and destination directory barriers cut the initial median burst measurements from 2.210 s to 505 ms for 100 files and from 23.644 s to 4.406 s for 1,000 files. A 1 ms sampling profile of the grouped client collected 8,240 main-thread stacks, including 5,676 blocked in `read`. Across all threads, the dominant active syscall sample was `fcntl` at 2,351 samples, with 57 `openat` and 16 `pwrite` samples. The read stacks include waiting for the peer and the surrounding synchronous transfer loop. Next, split timing across filesystem observation, journal preparation, staging, apply, and acknowledgment. Use those timings to pipeline verified writes and journal group commits while retaining crash-recovery guarantees. Run the same timed stages across shaped network profiles to quantify queued edits waiting on the previous acknowledgment.

The 100,000-file pre-seeded test exercised roughly 977 MiB of data per peer. Avoiding unused initial patch copies reduced sampled Mac startup peak from 144.9 MiB to 110.3 MiB. The guest's high-water mark was 76.6 MiB. The Mac remains above the 100 MiB target. Initial reconciliation still holds the local and remote manifests and the baseline in memory concurrently. Streaming bounded pages during initial reconciliation and consolidating the manifest and fingerprint path keys are the next changes to measure. The redb file was 33,689,600 bytes, or 337 bytes per ordinary file in the same fixture.

### Idle resources

Over 1,800.09 seconds with 10,000 files, Fileroach averaged 0.071% of one logical core on macOS and 0.014% in Ubuntu, excluding SSH processes. Both met the 0.1% limit. CPU samples were flat between the scheduled five-minute verification sweeps. The Mac's sampled RSS stabilized at 26.1 MiB after the first sweep and exceeded the 20 MiB target. Linux stayed between 11.4 and 11.6 MiB. The earlier one-minute sweep build averaged 0.416% on macOS and 0.089% on Linux. Reusing manifest allocations during scheduled verification is the next memory change to measure.

Stripped packaged binaries measured 6.31 MiB for macOS arm64, 6.50 MiB for Linux arm64, and 7.72 MiB for static Linux x86-64.

## Transfer efficiency

| Workload | Measured result |
| --- | --- |
| Rewrite 1 MiB within 1 GiB | 2,803,701 protocol bytes in both directions, 0.261% of file size, 15.61 s, verified SHA-256 |
| Insert 4 KiB near the start of 100 MiB | 205,542 protocol bytes in both directions, 1.97 s, verified SHA-256 |
| 100 × 2 KiB append to a 50 MiB file | 204,800 new bytes and 275,402 protocol bytes in both directions, 88.76 s including reconnections and repeated prefix verification |
| 500 MiB upload on 100 ms RTT and 10 Mbps | Complete in 447.13 s, 9.38 Mbps effective throughput, verified SHA-256 |
| Interactive edits during that upload | 434.19 ms loaded p95 and 420.69 ms unloaded p95, 1.032× |
| Identical pre-seeded replica and unchanged reconnect | Zero applied changes and only control traffic in both cases |
| Rename an existing 16 MiB file | Reused bytes on the peer with 607 bytes sent to it and a 125,063-byte return stream including its manifest |

The differential and fairness runs used earlier protocol builds with the same tested payload algorithms. Append traffic meets the transfer budget. The elapsed time includes whole-prefix verification and a fresh process for each save. A raw 32 MiB stream across the same shaped SSH route achieved 9.92 Mbps. Fileroach's constrained upload achieved 94.5% of that observed rate. The [performance follow-up](performance-followup.md) adds reverse throughput and fairness, persistent-session append I/O, cache residency measurements and macOS stage timings.

The optional change consumer was also timed on Linux using 1,000 actual 4 KiB replacements and verified captures. Arrival p95 was 5.10 ms with capture disabled and 5.39 ms enabled. Durable event p95 was 5.17 ms and 6.31 ms, respectively. The slow-reader test separately verified a bounded queue, an explicit gap, and a new flush boundary.

## Reproduce

Use the build commands in the [README](../README.md). Pass the path to each installed comparison executable and its matching Linux peer binary where required. Use an SSH host configured for batch-mode access and normal host verification. Additional harness options are available through `--help`.

```sh
python3 benchmarks/ssh_compare.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --work-dir benchmark-results --tomo /path/to/tomo --mutagen /path/to/mutagen \
  --synx /path/to/synx --synx-agent /path/to/linux/synx \
  --syncthing /path/to/syncthing --syncthing-agent /path/to/linux/syncthing \
  --syncthing-host ubuntu.orb.local --rsync /path/to/rsync --rsync-agent-command rsync
python3 benchmarks/ssh_compare.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --work-dir benchmark-results --iterations 100 --burst-runs 25 --seed-runs 3 \
  --tomo /path/to/tomo-fat --mutagen /path/to/mutagen --synx /path/to/synx \
  --synx-agent /path/to/linux/synx --rsync /path/to/rsync --rsync-agent-command rsync
python3 benchmarks/reliability_compare.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --replacement-mib 16 --tomo /path/to/tomo-fat --mutagen /path/to/mutagen \
  --synx /path/to/synx --synx-agent /path/to/linux/synx \
  --syncthing /path/to/syncthing --syncthing-agent /path/to/linux/syncthing \
  --syncthing-host ubuntu.orb.local --rsync /path/to/rsync --rsync-agent rsync
python3 benchmarks/ssh_compare.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --work-dir benchmark-results --seed-runs 0 --rtt-ms 50 --mbps 100
python3 benchmarks/ssh_compare.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --work-dir benchmark-results --seed-runs 0 --rtt-ms 150 --mbps 50 --spacing-ms 200
python3 benchmarks/local_latency.py target/release/fileroach --ack
python3 benchmarks/local_latency.py target/release/fileroach --ack --replace --capture
python3 benchmarks/idle.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb
python3 benchmarks/idle.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb --files 100000 --seconds 5
python3 benchmarks/fairness.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb
python3 benchmarks/link_capacity.py ubuntu@orb --mebibytes 32
python3 benchmarks/differential.py target/release/fileroach
python3 benchmarks/reconnect.py target/release/fileroach
```
