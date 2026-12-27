# Fileroach benchmark results

See the [v0.7.7 landing page comparison](performance-progress.md#landing-page-comparison) and the [v0.7.4 multi-root results](performance-progress.md#receiver-stalls-and-history-polling). For v0.7.2, see the [history and burst measurements](performance-progress.md#history-capture-during-bursts), including the comparison with Tomo. For v0.7.1, see the [200-sandbox comparison](performance-progress.md#release-comparison-on-200-vercel-sandboxes).

The [raw JSONL results](../benchmarks/results) include the individual latency samples and seed trials. Measurements collected on December 6–8, 2026 cover several builds during development. The tables identify the relevant build where it affects comparison. The [optimization results](performance-progress.md) cover the subsequent constrained download, paired seed, memory, and append improvements.

## Offline inbox recovery

### APFS recovery under load

On an M3 Max Mac, the receiver installed 8,192 new 4 KiB files across four roots from a local inbox after the sender was removed. An independent pair of peers synced live edits with history enabled while another writer appended and flushed 4 KiB at a time on the same APFS volume.

| Measurement | No recovery | v0.9.0 | Batched APFS flushes |
| --- | ---: | ---: | ---: |
| Median recovery time | — | 24.49 s | 8.92 s |
| Live 4 KiB replacement through `flush`, p95 | 91 ms | 364 ms | 99 ms |
| Other writer through `F_FULLFSYNC`, p95 | 9.5 ms | 47.0 ms | 11.9 ms |

The timer runs from releasing the first waiting batch to a successful `drain`. It excludes upload, startup and initial staging. Both builds used the same live peers running v0.9.0. The live writer waited 10 ms after checking each edit, and the other writer waited 20 ms after each flush. The two runs per build used opposite orders. The p95 figures pool operations within each condition, including 210 live edits during v0.9.0 recovery and 186 during batched recovery. Each run checked the final files, executable bits and inbox cursors. These local results do not measure cloud downloads.

For new files without receipts, the receiver verifies and syncs each staged file, then requires a full device flush before publishing the batch. Destination directories still sync before acknowledgement. In 18 captures at specific installation steps and seven during four-root recovery, we cloned mounted APFS disk images and inspected the remounted copies before restarting Fileroach. All acknowledged files survived, and every copy passed two drains. The host remained powered throughout, so these tests cannot establish physical SSD power-loss behavior.

[Raw results](../benchmarks/results/optimization/apfs-recovery) · [Test scripts](../benchmarks/experiments/apfs-recovery)

Run `bash benchmarks/experiments/apfs-recovery/run.sh` from the repository root on an APFS Mac with the v0.9.0 tag, Rust, Python 3.11+ and `diskutil image` available. The scripts use disposable local peers and disk images.

### Durable sync protocol 2

The following checks used real CLI peers on arm64 macOS. The [provider tests](inbox-threat-model.md#reproducing-checks) used synthetic files, an isolated versioned MinIO bucket and a private Vercel development store. The sender restarted after its first checkpoint. The receiver recovered a 9 MiB file, verified the final contents and repeated its drain.

| Store | Checkpoints | Result |
| --- | ---: | --- |
| MinIO with temporary credentials | 302 | Recovered across three version pages |
| Private Vercel Blob | 132 | Recovered across multiple list pages |

The local scheduler simulation exercised 2,880 automatic captures at 30-second intervals and a final manual flush. The receiver verified the recovered tree after the sender was removed. The clock was accelerated. No grant was held open for a full day. A separate run killed eight independent senders after 32 saves. One receiver recovered all eight roots in 4.75 seconds.

The local memory harness used a directory as the store. Four concurrent roots recovered 377 MiB with a sampled receiver peak of 31.1 MiB. The following single-root samples include process overhead. Metadata scales with path count up to the [manifest limits](cli.md#offline-delivery-limits). These figures are observations, not a total RSS guarantee.

| Payload | Stored objects including commit | Sender peak | Receiver peak |
| --- | ---: | ---: | ---: |
| 65 MiB | 10 | 39.4 MiB | 21.6 MiB |
| 513 MiB | 66 | 31.5 MiB | 21.9 MiB |
| 1,025 MiB | 130 | 31.5 MiB | 21.5 MiB |
| 10,000 tiny files | 2 | 23.6 MiB | 24.3 MiB |
| 50,000 tiny files | 4 | 55.9 MiB | 44.1 MiB |

The first 50,000-file drain exceeded the harness’s 180-second timeout during concurrent stress tests. With a longer test timeout, setup, upload, recovery and verification took 251 seconds in total. Allow extra time for durable file creation on busy disks. This changes the benchmark’s wait only.

Run the stress checks from the repository root. The encrypted spool and manifest tests exercise individual components. The process tests use disk for both trees, staging and a local store.

```sh
cargo build --release --locked -p fileroach-cli --features fault-injection
python3 benchmarks/inbox_memory.py target/release/fileroach
python3 benchmarks/inbox_memory.py target/release/fileroach --scale
python3 benchmarks/inbox_fleet.py target/release/fileroach --agents 8 --rounds 4
cargo test --release --locked -p fileroach --features cli day_offline -- --nocapture
cargo test --release --locked -p fileroach --features cli beyond_eight_gib -- --ignored
cargo test --release --locked -p fileroach-core manifest_spans_many_parts -- --ignored
```

### Archived v0.8.1 results

The remaining inbox measurements and commands in this section describe the earlier protocol. Its slot allocation, grouped reads and static-key encryption have been removed.

Run from the repository root on macOS or Linux. These release tests use independent paired worktrees, a Unix socket pair and a local directory standing in for object storage. Each worktree has 1,000 4 KiB fixture files and one marker. With history off, the sender publishes 120 saves of 64 KiB each and is removed before recovery. The harness verifies the final bytes. The reported fleet time sums waves of up to four simultaneous drains, including process teardown. It excludes initial sync, publication, scheduling delays, credentials, and network transfers.

```sh
python3 benchmarks/inbox.py
python3 benchmarks/inbox.py --roots 4 --files 120
```

Observed on arm64 macOS with the filesystem watcher in polling fallback on December 20, 2026. These are individual development runs, not provider benchmarks.

| Workload | Earlier recovery | Optimized recovery |
| --- | ---: | ---: |
| 20 worktrees, repeated writes to one file each | 57.03 s sequential replay | 1.40–1.50 s indexed recovery |
| 4 worktrees, 120 distinct files each | 7.06 s indexed recovery with individual installs | 0.53 s indexed recovery with batch installs |

The repeated-write run needs only the final payload per root plus discovery requests. The distinct-file run needs all 120 payloads per root. The receiver authenticates the head first and applies contributing objects in sequence order. The original measurements used up to four concurrent reads per root. Current builds share two offline transfer permits per process. A group over the 32 MiB budget falls back to sequential recovery.

### Parallel recovery check

The test-only settings below simulate a 20 ms wait on each payload GET. The delays exclude discovery probes, TLS and provider throttling.

```sh
FR_INBOX_BENCH_SERIAL=1 FR_INBOX_BENCH_GET_MS=20 python3 benchmarks/inbox.py --roots 4 --files 120
FR_INBOX_BENCH_GET_MS=20 python3 benchmarks/inbox.py --roots 4 --files 120
python3 benchmarks/inbox.py --roots 20 --files 120
```

| Local fixture | Median drain per root | All waves |
| --- | ---: | ---: |
| 4 roots, simulated delay, serial | 3.74 s | 3.94 s |
| 4 roots, simulated delay, parallel | 1.32 s | 1.52 s |
| 20 roots, no artificial delay, parallel | 426 ms | 4.68 s |

Each row represents one run with all recovered bytes verified. These times exclude publishing the 120 versions and waiting for the background scheduler.

A later run on the same Mac with listener access repeated the three rows in order. Median drain times were 3.50 s, 1.28 s and 311 ms. Total times were 3.70 s, 1.45 s and 2.33 s. All 20 worktrees in the last run recovered 120 distinct files each.

### Accelerated outage and fleet recovery

`cargo test --locked --release -p fileroach --features cli --lib day_offline -- --nocapture` drives the publication scheduler with explicit timestamps. Each run changes or deletes one of 47 files every 30 simulated seconds, verifies the last automatically delivered tree, uses the final manual slot, removes the sender and verifies recovery again. The test also checks that exhausted and expired grants fail closed.

With the previous two-minute cap, the last automatic upload occurred at 8 h 28 min. With adaptive spacing it occurred at 23 h 51 min. All 24 runs (six workers) reached 255 automatic uploads and one final flush per run, covering 69,120 simulated edits. This accelerates the scheduling clock. It does not measure real-world grant lifetime, network availability or a sleeping laptop.

Run `cargo build --locked --features fault-injection` and `python3 benchmarks/inbox_fleet.py target/debug/fileroach` for an independent process test. One receiver provisions 24 distinct TCP peers. The harness stops the receiver, flushes each sender repeatedly, kills the senders, removes their directories, then starts the receiver. The timed interval includes startup and automatic polling until every final marker appears. Drain and verification of all bytes, exclusions, deletions and independent edits follow.

| Host | Saves across 24 agents | Automatic recovery |
| --- | ---: | ---: |
| macOS arm64 | 288 | 5.70 s |
| Linux arm64 container | 192 | 5.10 s |

Both runs used local storage. A separate release-mode simulation with 24 roots, 120 distinct 64 KiB files per root and 30 ms simulated latency per payload GET took 10.88 s across six waves. Its median per-root drain was 1.57 s.

### Near-limit recovery

Build with `cargo build --release --locked --features fault-injection` and run `python3 benchmarks/inbox_memory.py target/release/fileroach`. The fixture uploads one 129 MiB file across five encrypted parts, then two distinct 31 MiB files per root across four roots. It removes the sender and checks the restored bytes.

On arm64 macOS the receiver recovered 377 MiB in 1.21 seconds with a sampled peak RSS of 206.8 MiB. Before sharing two permits across roots, the same test took 1.14 seconds and peaked at 453.5 MiB. Timing runs from receiver startup until the last marker appears, before drain and verification. The local object fixture excludes network buffers. Sampling can miss short peaks.

Append `--scale` to vary file size and count independently on one root. The harness verifies all recovered bytes after deleting the sender and checks that increasing file size from 65 MiB to 1,025 MiB adds less than one part to either sampled peak. It also measures 1,000, 10,000 and 50,000 small files. Metadata grows with the number of paths until the [manifest limits](cli.md#offline-delivery-limits) apply.

| File size | Parts | Sender peak | Receiver peak |
| --- | ---: | ---: | ---: |
| 65 MiB | 3 | 80.0 MiB | 79.5 MiB |
| 513 MiB | 17 | 80.0 MiB | 79.6 MiB |
| 1,025 MiB | 33 | 81.0 MiB | 79.5 MiB |

These are sampled RSS values from one local arm64 macOS run. The transfer and manifest budgets apply to individual data structures. Other process allocations contribute to RSS.

### Private Vercel Blob smoke test

For the current protocol see the [two-peer results](#durable-sync-protocol-2) and [private store checks](rfc-durable-sync.md#private-vercel-blob-test). The following measurements used the earlier implementation.

One release-build run on December 20 used two authenticated TCP processes with 300 initial 4 KiB files and a private development store in iad1. With the receiver stopped, the sender deleted one file, created an ignored file and replaced another file twice with 64 KiB versions. The two CLI flush calls took 349 ms and 392 ms. After deleting the sender directory, restarting the receiver took 1.27 s to expose the final bytes. The deletion and exclusion were verified and drain succeeded. These are individual end-to-end observations. They exclude grant setup and do not model fleet throughput or an extended outage.

The subsequent four-root candidate run published four foreground checkpoints and one automatic checkpoint per root to the private store. After a hard kill and removal of the sender, recovery first failed with a missing credential. Replacing the OIDC file enabled a verified drain in 6.21 s, measured from the retry. An emulated Linux x86-64 sender also delivered three updates over private Blob to the macOS arm64 receiver. Recovery after container destruction took 1.79 s including drain and verification. Both cases used loopback TCP for initial pairing.

### Live sync without an inbox

A local release-build comparison against v0.7.7 used authenticated Unix socket pairs, 300 initial 4 KiB files, ten warmup writes and 100 timed replacements per run. Each sample included writing, flushing and reading back the peer's bytes. Three alternating runs per build on an otherwise idle test host gave these medians of per-run percentiles.

| Build | p50 | p95 |
| --- | ---: | ---: |
| v0.7.7 | 69.3 ms | 84.9 ms |
| Inbox changes, no inbox configured | 65.0 ms | 88.7 ms |

The higher p95 warrants a rerun with native watchers and real networking. This environment used polling fallback. The sample is too small to establish performance equivalence.

### Loopback TCP with CLI flush

Run `python3 benchmarks/live_flush.py /path/to/v0.7.7 target/release/fileroach` three times. Each build runs two processes with disposable identities and no inbox. The workload uses the same counts and sizes as the socket-pair test but includes a separate CLI invocation for each flush. The script checks the destination bytes on every sample.

| Release build | Median p50 | Median p95 | Individual p95 values |
| --- | ---: | ---: | --- |
| v0.7.7 | 78.8 ms | 82.2 ms | 135.9, 81.2, 82.2 ms |
| Candidate | 78.9 ms | 83.4 ms | 83.4, 82.2, 84.0 ms |

These are three alternating runs per build on December 20. An earlier exploratory run also saw a 123.2 ms p95 on the candidate. With spikes on both builds and a 1.2 ms difference between median p95 values, the effect on tail latency remains unresolved.

## Setup

The client was a Mac15,8 with arm64, 64 GiB RAM, macOS 27.0.1 and APFS. The primary peer was an arm64 OrbStack Ubuntu 25.10 VM running kernel 7.2.12-orbstack. Standard SSH benchmarks used the guest's tmpfs under `/tmp`. The real-project and trained-weight runs used the guest's Btrfs home filesystem. The Docker acceptance target used an overlay filesystem and a separate size-limited tmpfs for the disk-exhaustion test. Linux-only localhost benchmarks ran both peers inside the VM. macOS localhost benchmarks ran both peers on APFS. Fileroach used Rust 1.93.1, the locked dependency set and the stripped Cargo release profile.

The SSH comparison used a deterministic 20,000-file tree of 10,240-byte files in 200 directories, or 195.3 MiB before edits. Each seed ran three times against a new empty target. Live tests started with identical trees and used 1,000 individual 4 KiB appends and ten bursts of 100 appends. A separate guest monitor checked arrival and verified original payload hashes. The local benchmark used atomic editor-style saves, and the applied event measured the durable acknowledgment independently of arrival. Warm live runs allowed the initial reconciliation to settle. The fixture and monitor used OS page caches, so the empty-target seed times do not represent a cold disk cache. The checkout workload used the [ripgrep 15.1.0 source tree](https://github.com/BurntSushi/ripgrep/tree/af60c2de9d85e7f3d81c78601669468cf02dabab).

The benchmark used ordinary files and no repository history or dependency directories. Fileroach's default exclusions and durable commits were active. Tomo used the stock foreground `--plain` setting, with its bundled history behavior. Synx and Mutagen used their standard live modes. Syncthing used direct TCP with discovery, relays, GUI, upgrades, and file versioning disabled. Its watcher delay was configured to 0.1 s. rsync used `-a` over the same SSH route with no compression. Tools differ in their durability, history, and transport, so the table describes measured workflows.

## 20k-file synthetic comparison with Tomo and rsync

Fileroach `5fad948` overlaps the seed journal commit with private receiver staging. Each seed median below uses five fresh targets on the same Mac-to-OrbStack SSH route. Live results measure peer visibility across 100 individual appends and 25 bursts of 100 appends. [Raw samples](../benchmarks/results/comparison-staged-seed-v19.jsonl)

| Tool | 20k seed p50 | Single edit p50 / p95 | 100-edit burst p50 / p95 |
| --- | ---: | ---: | ---: |
| **Fileroach** | **1.471 s** | 22.8 / 25.9 ms | 48.0 / 96.2 ms |
| Tomo 0.2.9 | 1.719 s | 17.4 / 25.2 ms | 24.6 / 62.4 ms |
| rsync 3.4.1 | 1.273 s | — | — |

The Fileroach seed was 14% faster than Tomo and took 1.16× rsync's time. Some Fileroach seed trials overlapped QEMU verification. A separate three-trial seed-only run without concurrent validation measured **1.452 s for Fileroach, 1.667 s for Tomo and 1.326 s for rsync**. Tomo took about half the time for the median live burst. The [stage breakdown](performance-progress.md#overlapping-the-seed-journal-with-private-staging) separates seed-ready and durable completion from peer visibility.

### Matched seed resource comparison

The corrected December 8 run used Fileroach `c6f04a1` with two fresh 20,000-file tmpfs targets per tool. Every trial passed full fixture checksum verification. [Corrected samples](../benchmarks/results/comparison-seed-review-v19.jsonl)

| Tool | Seed visibility p50 | Other observed endpoint, p50 | Mac / VM sampled CPU s | Mac / VM peak sampled RSS MiB |
| --- | ---: | --- | ---: | ---: |
| Fileroach `c6f04a1` | 1.392 s | Durable ready 1.615 s | 1.23 / 0.56 | 40.1 / 13.1 |
| Tomo 0.2.9 | 1.629 s | — | 1.85 / 1.77 | 148.5 / 66.4 |
| Mutagen 0.18.1 | 4.002 s | Session creation exit 0.694 s | 1.38 / 1.52 | 52.2 / 48.9 |
| Synx 0.2.0 | 1.881 s | — | 4.50 / 1.21 | 55.4 / 20.7 |
| Syncthing 2.1.6, tuned | 49.624 s | — | 13.92 / 89.91 | 306.0 / 142.9 |
| rsync 3.4.1 | 1.162 s | Command exit 1.248 s | 0.59 / 0.32 | 6.0 / 10.5 |

rsync reached visibility ahead of Fileroach in both corrected trials. Fileroach took 1.20× rsync's median and 0.85× Tomo's. The first December 8 run on Fileroach `822a5fe` showed an apparent 2.7 ms gap between Fileroach and rsync amid within-tool spreads above 80 ms. Its timer could include rsync command exit or Mutagen session creation. Those original figures do not establish a winner. [Original resource and latency samples](../benchmarks/results/comparison-resources-v19.jsonl)

CPU uses the median of sampled process lifetime deltas through checksum verification. RSS is the highest sampled sum at each endpoint across trials and can count shared pages more than once. The sampler matches native process names, excludes baseline PIDs, and can miss short-lived processes and work after the final sample. External SSH and the monitor are outside the measurement. An embedded transport contributes to its tool's figures. Syncthing uses direct TCP and generates its configuration before timing. None of the sampled PIDs were observed after teardown. The harness also checks the exit status of Mutagen's session termination and daemon stop.

Run `benchmarks/ssh_compare.py` with `--seed-only --seed-resources --seed-runs 2` and the tool arguments from the reproduction commands below. Use a short `--work-dir` such as `/tmp/fileroach-compare` for Tomo's control socket. The harness rotates tool order by trial, timestamps visibility independently of command exit or session creation, and records Fileroach's durable-ready event separately.

A separate Fileroach `822a5fe` live run on the same 20,000-file fixture measured **22.3 / 26.2 ms** p50 / p95 for 100 individual appends and **41.9 / 54.0 ms** for 25 bursts of 100 appends. The six-tool live comparison below supplies the archived competitor measurements. [Raw live samples](../benchmarks/results/comparison-resources-v19.jsonl)

### Btrfs seed with per-file flushing

The same 20,000-file fixture ran on fresh Btrfs destinations in the VM. Each mode ran twice, with the second pass reversing the order, and every trial verified the fixture checksum. The rsync runs used version 3.4.1 on both endpoints and differ by the single `--fsync` option, which flushes each completed file at the receiver. [Raw samples](../benchmarks/results/rsync-fsync-btrfs-v19.jsonl) · [rsync manual](https://download.samba.org/pub/rsync/rsync.1#opt--fsync)

| Mode | Original seed measurement p50 | Individual trials |
| --- | ---: | ---: |
| rsync `-a` | 1.84 s | 1.34 / 2.33 s |
| rsync `-a --fsync` | 19.66 s | 23.42 / 15.90 s |
| Fileroach `822a5fe` | 11.50 s | 10.74 / 12.26 s |

Enabling rsync's per-file flush increased its median by 10.7× on this fixture. Fileroach flushes staged files in parallel on Btrfs and retains destination directory barriers and its sender journal. The original timer could include rsync command exit. This three-way run cannot attribute Fileroach's time to a single optimization, establish equivalent crash guarantees, or explain the kernel-checkout gap. [Fileroach staging implementation](../crates/fileroach-core/src/protocol.rs#L1389)

To reproduce the order, run `benchmarks/ssh_compare.py` with `--disk-backed --seed-only --seed-resources --seed-runs 1` for each invocation. Run plain rsync, rsync with `--rsync-fsync`, and Fileroach, then repeat in reverse order. For the rsync invocations use `--skip-fileroach` and pass only rsync as a competitor. For Fileroach omit the competitor options.

### What changed in Fileroach

The matched rerun compared `9f7418a` with `5fad948` on the same 20,000-file OrbStack fixture. Three seeds per build measured ready time. Warm results pool 200 atomic saves and 120 bursts per build across two runs, with the build order reversed for the second run. [Raw build comparison](../benchmarks/results/optimization/staged-seed-warm-audit.jsonl)

| Metric | Before | Current |
| --- | ---: | ---: |
| Seed ready p50 | 2.211 s | **1.678 s** |
| Single edit arrival p50 / p95 | 20.2 / 23.3 ms | 19.5 / 23.1 ms |
| 100-edit burst arrival p50 / p95 | 43.6 / 73.5 ms | 44.6 / 76.3 ms |
| 100-edit burst durable p50 / p95 | 61.7 / 92.4 ms | 63.6 / 99.2 ms |

Seed ready improved by 24%. Single edits were effectively flat. The burst tails moved in opposite directions across the two runs. These samples show no consistent live improvement from staged seeding.

## Agent coding workflows

### Real Linux source checkout and trained model weights

The kernel workflow starts with the upstream Linux 6.12 source and switches a local Git checkout to the official 6.12.12 stable update. The source contains 1.38 GiB across 86,680 tracked paths, including 62 symlinks. The switch changes 2,250 paths. Once those changes arrive, the peer builds and runs two upstream vDSO self-tests, with compiler outputs outside the sync tree. The client then publishes a 297 MiB `git archive` of the stable source while making 12 atomic saves to real source files. The macOS checkout lives on a case-sensitive APFS volume so that case-distinct paths survive. [Linux source archive](https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-6.12.tar.xz) · [Stable release patch](https://cdn.kernel.org/pub/linux/kernel/v6.x/patch-6.12.12.xz) · [Kernel self-test documentation](https://docs.kernel.org/dev-tools/kselftest.html)

Kernel seed timing ends when all regular files have the expected size and executable bit. A separate manifest check verifies full SHA-256, link targets, and deletions. Branch timing starts before `git switch` and includes the build and test execution. Archive timing starts at atomic publication after packaging and ends at visibility, with digest verification afterward. Live tools receive the foreground saves while the archive is pending. rsync runs on demand, with `--checksum` for the branch switch.

| Tool | Regular-file visibility p50, subsequently verified | Switch to passing tests p50 | Archive visibility p50 | Edits ahead of archive |
| --- | ---: | ---: | ---: | ---: |
| Fileroach `c3edacd` | 136.52 s (2/2) | 45.09 s (2/2) | 3.38 s (2/2) | 24/24, 393 ms p95 |
| rsync 3.4.1 | **24.09 s (2/2)** | **18.17 s (2/2)** | **1.85 s (2/2)** | — |

Fileroach took 5.7× rsync's median seed time on this tree. Its two seeds took 178.35 and 94.70 s, compared with 24.39 and 23.80 s for rsync. Fileroach retried each branch switch automatically after a transient source change. Both retries verified the full tree and passed the remote tests without a conflict decision. The 24 foreground edits describe two 12-edit bursts. [Pinned checkout rerun and binary hashes](../benchmarks/results/kernel-checkout-v01.jsonl)

The earlier comparison used Fileroach `6983a70`. One of its two branch switches stopped on a zero-byte peer file and an unresolved conflict. Tomo's two earlier seeds stayed connected and idle with three and four regular headers missing, respectively, and 62 missing symlinks in each trial. [Earlier trials and failure evidence](../benchmarks/results/real-project-workloads-v19.jsonl)

The ML transfer uses the 420 MiB `google-bert/bert-base-uncased` Safetensors file, published atomically in each direction while making eight scripted Python saves on the Mac. The timing covers transfer and concurrent editing. All 18 local SSH transfers passed SHA-256 verification. The table uses three trials per tool and direction, with 24 foreground saves per direction for each live tool. Both live tools delivered all 24 edits before the model arrived in each direction. [Pinned model weights](https://huggingface.co/google-bert/bert-base-uncased/blob/0a6aa9128b6194f4f3c4db429b6cb4891cdb421b/model.safetensors) · [Raw transfer and edit samples](../benchmarks/results/real-project-workloads-v19.jsonl)

| Tool | Model upload p50 | Model download p50 | Edit p95 during upload / download |
| --- | ---: | ---: | ---: |
| Fileroach `6983a70` | 3.34 s | 2.49 s | **268 / 185 ms** |
| Tomo 0.2.9 | 4.55 s | 5.45 s | 1,102 / 902 ms |
| rsync 3.4.1 | **2.71 s** | **1.86 s** | — |

With 60 ms added RTT and a 100 Mbps cap, a separate Fileroach trial in each direction took **36.03 s to upload** and **227.62 s to download** the same verified weights. All eight foreground saves arrived ahead of the model in both directions. The download averaged 15.5 Mbps using that build's 144 KiB idle read window. A client-only tuned-window spike took **46.40 s**. One trial with the `822a5fe` release binaries on the same shaped link took **46.32 s** and verified the published model digest. [Adaptive download results](performance-progress.md#checkout-races-and-adaptive-download-credits) · [Binary hashes and release sample](../benchmarks/results/optimization/bert-release-provenance-v19.jsonl) · [Original shaped samples](../benchmarks/results/real-project-workloads-v19.jsonl)

The head-to-head timings use SSH to a disk-backed VM on the same Mac, with fresh destination directories and ordinary OS caching. The self-test build and trained-weight transfer cover different parts of real agent work. A full kernel build, active training, and performance on a production cloud instance would each need separate measurements.

### Five-tool BERT upload rerun

All five tools used the same 420 MiB BERT checkpoint and disk-backed Btrfs peer. Each ran three uploads, with a rotating tool order. The live tools received eight Python saves during each upload. Syncthing used direct TCP with a 0.1 s watcher delay. The other tools used SSH. All 15 checkpoints passed SHA-256 verification. [Raw samples and versions](../benchmarks/results/bert-upload-five-tools.jsonl)

| Tool | Upload p95 | Edit arrival p95 | Edits arriving before model |
| --- | ---: | ---: | ---: |
| Fileroach `6983a70` | 4.16 s | 284 ms | 24/24 |
| rsync 3.4.1 | 2.58 s | One-shot copy | — |
| Tomo 0.2.9 | 6.05 s | 913 ms | 24/24 |
| Mutagen 0.18.1 | 2.65 s | 2,771 ms | 0/24 |
| Syncthing 2.1.6 | 4.10 s | 2,652 ms | 24/24 |

Upload p95 is the slowest of three runs. Edit p95 uses the 24 individual saves. Mutagen finished the model quickly, and all 24 of its saves became visible after the model.

### Five-tool Linux checkout rerun

The same Linux 6.12-to-6.12.12 checkout ran twice per tool. The Mac used a case-sensitive APFS RAM disk for the source, and the OrbStack peer used disk-backed Btrfs. Syncthing used tuned direct TCP. The other tools used SSH. A scored checkout had to pass full tree verification, including all 62 symlinks, and both peer self-tests. With two runs, p95 is the slower run. [Raw trials](../benchmarks/results/kernel-checkout-five-tools.jsonl)

| Tool | Verified seed p95 | Switch + tests p95 | Complete trials |
| --- | ---: | ---: | ---: |
| Fileroach `c3edacd` | 86.58 s | 16.00 s | 2/2 |
| rsync 3.4.1 | 16.11 s | 6.03 s | 2/2 |
| Tomo 0.2.9 | Incomplete | Incomplete | 0/2 |
| Mutagen 0.18.1 | 21.95 s | 2.62 s | 2/2 |
| Syncthing 2.1.6 | 215.29 s | 13.54 s | 2/2 |

Tomo reached regular-file visibility in 36.57 s and passed the peer tests in its first run, with all 62 symlinks missing. The second seed timed out with two headers still missing. Its peer reported being connected and idle during that trial. Git background maintenance ran during fixture setup and may have overlapped the first Fileroach seed. Its reported p95 came from the second run.

### Scripted Python project

The agent benchmark uses a disposable 300-module Python project on the Mac and OrbStack Ubuntu peer. The timed patch makes atomic saves, renames a module, updates tests and runs `unittest` on the peer. The generator creates 600 typed Python modules, checks their contents at the peer, and imports a generated type. Both usability timings include the SSH command that starts the test or import.

The artifact fixture publishes a new synthetic 256 MiB safetensors checkpoint by atomic rename in each direction. On each live-sync trial, the Mac issues eight separate atomic source edits while the checkpoint is in flight. The harness tracks which edits arrive before the checkpoint and checks the full artifact SHA-256. rsync runs as a one-shot copy with `-a --delete --checksum` in this workflow benchmark. A separate probe checks its default size-and-timestamp shortcut when an edit preserves both.

| Tool | Patch and tests p50 | Generate and import p50 | Checkpoint upload p50 | Checkpoint download p50 | Edit p95 during upload / download |
| --- | ---: | ---: | ---: | ---: | ---: |
| **Fileroach** | 173 ms | 276 ms | 1.864 s | 1.844 s | 151 / 100 ms |
| Tomo 0.2.9 | 156 ms | 161 ms | 2.659 s | 3.193 s | 560 / 721 ms |
| rsync 3.4.1 | 226 ms | 297 ms | 1.635 s | 1.194 s | — |

Each workflow ran three times over local SSH. Both live tools delivered all 24 source edits per direction before the corresponding artifacts appeared. All 18 checkpoint transfers matched their source SHA-256. Artifact timing begins at publication and ends at peer visibility, with checksum verification afterward. The same-size, same-timestamp rsync probe skipped the edit with the default quick check and copied it with `--checksum`. [Raw workflow results](../benchmarks/results/agent-workloads-v19.jsonl)

### After automatic recovery for large replacements

The same Mac and OrbStack guest ran the previous build (`5fad948`) and the recovery build (`87a58e5`) in sequence. The synthetic run used three seeds of 20,000 files, 100 isolated saves, and 60 bursts each with and without a foreground edit. The project workflows ran three times per build. [Run data](../benchmarks/results/optimization/recovery-build-workloads-v19.jsonl)

| Workload | Before | Recovery build |
| --- | ---: | ---: |
| Synthetic seed ready p50 | 1.707 s | 1.666 s |
| Synthetic single edit p95 | 22.9 ms | 23.2 ms |
| 100-edit burst arrival p50 / p95 | 44.0 / 69.4 ms | 42.9 / 75.9 ms |
| 100-edit burst durable p95 | 90.6 ms | 94.1 ms |
| Agent patch and tests p50 | 161 ms | 160 ms |
| Generate and import p50 | 228 ms | 244 ms |
| New checkpoint upload / download p50 | 1.829 / 1.894 s | 1.804 / 1.815 s |
| Rewrite 1 MiB in an existing checkpoint p50 | 0.862 s | 0.869 s |
| Rewrite the whole existing checkpoint p50 | 2.048 s | 1.989 s |

The two overwrite workflows start with an identical 256 MiB checkpoint at both endpoints. Each saves a same-size revision atomically and times when the destination has the new bytes. The digest check then covers the entire file. Only these two workflows exercise the new large-replacement handshake. The LAN run shows similar overwrite medians between builds. The burst tail and code-generation results moved in the slower direction in this sequence.

### Checkpoint overwrite comparison

| Tool | Rewrite 1 MiB p50 | Rewrite all 256 MiB p50 |
| --- | ---: | ---: |
| **Fileroach** | 0.877 s | **2.069 s** |
| Tomo 0.2.9 | 6.236 s | 8.206 s |
| rsync 3.4.1 with checksums | **0.545 s** | 2.658 s |

Each trial starts from a shared checkpoint and measures a single overwrite on the local SSH route. The pre-copy of the existing checkpoint and the final SHA-256 check are outside the timed interval. Each tool ran three trials per case, and all 18 replacements passed verification. [Run data](../benchmarks/results/optimization/recovery-build-workloads-v19.jsonl)

At 60 ms added RTT and 100 Mbps, the 1 MiB overwrite in a 64 MiB checkpoint took 0.463 s before the recovery change and 0.536 s with it. Each median uses three trials. The 73 ms increase is close to the cost of the additional round trip.

### Whole-file transfer experiment

The experiment forces whole-file encoding for staged replacements and keeps the same journal and authorization path. It uses the same 256 MiB LAN fixture as the overwrite comparison. Each median uses three trials. Apply the experiment patch with `git apply --unidiff-zero` at `87a58e5` and rebuild the client. [Experiment patch](../benchmarks/experiments/checkpoint-whole.patch) · [Raw results](../benchmarks/results/optimization/recovery-build-workloads-v19.jsonl)

| Overwrite | Current delta path p50 | Forced whole-file p50 |
| --- | ---: | ---: |
| Rewrite 1 MiB | **0.877 s** | 1.724 s |
| Rewrite all 256 MiB | 2.069 s | **1.705 s** |

Whole-file transfer saved 18% on the full rewrite and took almost twice as long for the localized edit.

### Adaptive selection for checkpoint replacements

Fileroach `6983a70` chooses between delta and whole-file encoding during the existing signature request for staged uploads. The Mac-to-OrbStack comparison used three trials per build and case. Each timed interval ends at visibility on the peer. Full SHA-256 verification follows the timed interval. [Raw overwrite and wire samples](../benchmarks/results/optimization/adaptive-basis-v19.jsonl)

| Change to an existing 256 MiB checkpoint | Before (`87a58e5`) p50 | Adaptive p50 |
| --- | ---: | ---: |
| Rewrite 1 MiB | 0.836 s | 0.847 s |
| Rewrite all 256 MiB | 1.913 s | **1.728 s** |

The full rewrite took 9.7% less time. The localized patch took 11 ms more in this sample. A separate same-host wire count sent 60.3 KiB to the peer for a 4 KiB shifted insertion in a 100 MiB file, up from 59.3 KiB. Sampling can miss reusable regions when every sampled region changes. Bases over 512 MiB continue to use delta to bound the cost of the reuse check. Both client and agent interoperate with the prior build. An interrupted sampled replacement recovered automatically, and all eight ext4 guest power-cut cases passed. [Protocol details](protocol.md)

### 2 GiB coding workspace

The mixed synthetic workspace had 10,000 Python modules and 32 pseudorandom 64 MiB asset shards. Fileroach `6983a70` seeded four empty OrbStack VM targets over SSH. Every seed passed full asset checksum verification. The patch and generation tasks each ran twice after the initial sync settled. [Raw workspace samples](../benchmarks/results/optimization/adaptive-basis-v19.jsonl)

| Workflow | Peer visibility p50 | Usable p50 |
| --- | ---: | ---: |
| Seed all source and assets | 14.65 s | — |
| Patch 28 paths | 48 ms | 133 ms, tests passed |
| Generate 600 Python modules | 173 ms | 257 ms, import passed |

Peer visibility ranged from 14.42 s to 14.98 s across seeds. The destination was tmpfs. Run the workspace benchmark with `python3 benchmarks/agent_workloads.py HOST_BINARY LINUX_BINARY ubuntu@orb --trials 2 --workspace-mib 2048 --modules 10000 --tasks patch generate`.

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

🟢 Preserved or resumed automatically · 🟡 Conflict or extra action · 🔴 File or edit missing

| Tool | Two offline edits | Empty replacement peer | Delete vs. edit | Interrupted 16 MiB replacement, rerun |
| --- | --- | --- | --- | --- |
| **Fileroach** | 🟡 Both in place, conflict | 🟢 Reseeded | 🟡 Both kept, conflict | 🟢 Restart (`c3edacd`) |
| Tomo | 🔴 Local edit missing | 🟢 Reseeded | 🟡 Edit wins | 🟢 Restart |
| Mutagen | 🟡 Both in place, conflict | 🔴 Source deleted | 🟡 Edit wins | 🟢 Restart |
| Synx | 🔴 Local edit missing | 🔴 Source deleted | 🟡 Edit wins | 🟢 Restart |
| Syncthing | 🟡 Conflict copy | 🟡 Reseed blocked | 🟡 Edit kept | 🟢 Restart |
| rsync `-a` | 🔴 Peer edit overwritten | 🟢 Reseeded | 🟢 Both kept | 🟢 Rerun |

All six kept the old file intact in the 16 MiB replacement rerun and verified the complete replacement after restarting or rerunning. Fileroach `c3edacd` also recovered on ordinary restart at 128 MiB. The earlier matched build `9f7418a` required an explicit keep-local decision for the interrupted replacement. [Matched recovery rerun](../benchmarks/results/replacement-recovery-v01.jsonl) · [Earlier replacement results](../benchmarks/results/recovery-large-replacement-v19.jsonl)

The other three columns retain the original matched `9f7418a` run with three offline edit pairs, four delete-versus-edit trials, and one empty replacement per tool. “Both kept” means the deletion stayed local and the edit stayed on the peer. Fileroach reported unresolved conflicts for divergent edits. rsync ran one-way with `--delete` off. Syncthing blocked reseeding on a missing marker and kept the peer edit at its original path or in a conflict copy. Tomo's local edit was absent from the histories inspected. Synx's local edit was absent from live paths and conflict copies. [Original resilience results](../benchmarks/results/resilience-all-v19.jsonl)

For the 16 MiB scenario the receiver was terminated on tmpfs once Linux reported at least 4 MiB of receiver process reads via `rchar`. That counter includes unrelated reads, so tools may have received different amounts of replacement data at the cutoff. Comparative guest shutdown outcomes remain unmeasured. [Fileroach ext4 guest shutdown results](performance-progress.md#review-follow-up-on-crash-recovery)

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

The earlier Fileroach, Tomo and rsync run used a 128 MiB replacement and terminated the receiver after 8 MiB of receiver process reads. See the six-tool matrix above for the later 16 MiB comparison. [Earlier raw results](../benchmarks/results/reliability-v19.jsonl)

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

Use `--native` with the current binaries in the comparison harnesses below. The older standalone, reliability, and traffic-shaping harnesses that use the original process transport are historical reproductions. Run those with the matching source revision and binaries from the benchmark reports.

```sh
python3 benchmarks/ssh_compare.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --native --work-dir benchmark-results --tomo /path/to/tomo --mutagen /path/to/mutagen \
  --synx /path/to/synx --synx-agent /path/to/linux/synx \
  --syncthing /path/to/syncthing --syncthing-agent /path/to/linux/syncthing \
  --syncthing-host ubuntu.orb.local --rsync /path/to/rsync --rsync-agent-command rsync
python3 benchmarks/ssh_compare.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --native --work-dir benchmark-results --iterations 100 --burst-runs 25 --seed-runs 3 \
  --tomo /path/to/tomo-fat --mutagen /path/to/mutagen --synx /path/to/synx \
  --synx-agent /path/to/linux/synx --rsync /path/to/rsync --rsync-agent-command rsync
python3 benchmarks/agent_workloads.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --native --trials 3 --checkpoint-mib 256 --tomo /path/to/tomo-fat --rsync /path/to/rsync --rsync-agent rsync
python3 benchmarks/kernel_workflow.py linux-6.12.tar.xz patch-6.12.12.xz \
  target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --native --seed-only --scratch /Volumes/CaseSensitiveWork --trials 2 \
  --tomo /path/to/tomo-fat --rsync /path/to/rsync --rsync-agent rsync \
  --mutagen /path/to/mutagen --syncthing /path/to/syncthing \
  --syncthing-agent /path/to/linux/syncthing --syncthing-host ubuntu.orb.local
python3 benchmarks/agent_workloads.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --native --disk-backed --checkpoint-file model.safetensors --tasks upload \
  --trials 3 --tomo /path/to/tomo-fat --rsync /path/to/rsync --rsync-agent rsync \
  --mutagen /path/to/mutagen --syncthing /path/to/syncthing \
  --syncthing-agent /path/to/linux/syncthing --syncthing-host ubuntu.orb.local
python3 benchmarks/agent_workloads.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --native --ssh-carrier --disk-backed --checkpoint-file model.safetensors --tasks upload download \
  --rtt-ms 60 --mbps 100 --artifact-timeout 420 --trials 1
python3 benchmarks/agent_workloads.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --native --trials 3 --checkpoint-mib 256 --tasks checkpoint-patch checkpoint-rewrite \
  --tomo /path/to/tomo-fat --rsync /path/to/rsync --rsync-agent rsync
python3 benchmarks/agent_workloads.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --native --ssh-carrier --trials 3 --checkpoint-mib 64 --tasks checkpoint-patch --rtt-ms 60 --mbps 100
```

### Historical reproductions

These commands use the original process transport. Build the Fileroach binaries from the corresponding recorded revision.

```sh
python3 benchmarks/reliability_compare.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb \
  --replacement-mib 16 --tomo /path/to/tomo-fat --mutagen /path/to/mutagen \
  --synx /path/to/synx --synx-agent /path/to/linux/synx \
  --syncthing /path/to/syncthing --syncthing-agent /path/to/linux/syncthing \
  --syncthing-host ubuntu.orb.local --rsync /path/to/rsync --rsync-agent rsync
python3 benchmarks/ssh_compare.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --work-dir benchmark-results --seed-runs 0 --rtt-ms 50 --mbps 100
python3 benchmarks/ssh_compare.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb \
  --work-dir benchmark-results --seed-runs 0 --rtt-ms 150 --mbps 50 --spacing-ms 200
python3 benchmarks/local_latency.py target/release/fileroach --ack
python3 benchmarks/local_latency.py target/release/fileroach --ack --replace
python3 benchmarks/idle.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb
python3 benchmarks/idle.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb --files 100000 --seconds 5
python3 benchmarks/fairness.py target/release/fileroach target/orbstack/release/fileroach ubuntu@orb
python3 benchmarks/link_capacity.py ubuntu@orb --mebibytes 32
python3 benchmarks/differential.py target/release/fileroach
python3 benchmarks/reconnect.py target/release/fileroach
```
