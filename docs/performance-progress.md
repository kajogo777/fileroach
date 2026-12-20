# Performance optimization results

## Repeated writes to recent files on macOS

A 4 KiB overwrite of the same file arrived 11 ms sooner at the median after a 100 ms pause. With only 7–25 ms between arrival and the next write, the gain fell to about 5 ms and the p95 barely changed. Random appends rarely revisit one of the last four edited paths and saw little difference. The 100-file burst p95 rose by 8.9 ms across 50 bursts per build. Two runs per build give a limited view of the tail.

| Arrival in ms, median / p95 | Before | With file hints |
| --- | ---: | ---: |
| Same file, 100 ms pause, 160 edits | 30.6 / 37.0 | 19.6 / 29.1 |
| Same file, 7–25 ms pause, 300 edits | 32.3 / 47.4 | 27.35 / 47.7 |
| Random append, 120 edits | 31.7 / 51.4 | 31.95 / 45.7 |
| 100-file burst, 50 bursts | 87.15 / 207.4 | 86.1 / 216.3 |

[Samples, run order and binary hashes](../benchmarks/results/optimization/recent-files.jsonl) compare release builds of the Mac sender at `51a605e` and with file hints. Both sent from arm64 APFS to the same signed v0.7.5 Linux arm64 receiver on a local OrbStack Btrfs VM. Both used native TCP, history on both peers and 3,000 matching files. The timer covers writing through observed peer visibility. Every run verified the final digest. Separate randomized cadence tests found improvements in 10 KiB in-place rewrite medians after 40, 90 and 350 ms pauses, but a slowdown at 10 ms (29.85 to 34.09 ms, 24 saves per build). Under sustained load the preceding round can still be committing changes when the next write starts.

Run the following command from the Mac for the 100 ms case. Omit `--spacing-ms 100` and set `--iterations 150` for closely spaced saves. For random appends use `--iterations 60 --burst-runs 25` and omit both `--hot-file` and `--spacing-ms 100`.

```sh
python3 benchmarks/ssh_compare.py "$MAC_BIN" "$LINUX_BIN" orb --native --history both --disk-backed --files 3000 --seed-runs 0 --receiver-cpu --hot-file --spacing-ms 100 --iterations 80 --burst-runs 5 --work-dir "$(mktemp -d /tmp/fr.XXXXXX)"
```

In a separate two-peer Mac check each build cycled through 12 files three times, then performed three sequences of 80 writes 5 ms apart, replacing the file by rename every fourth write. Both copies agreed after flush and neither reconnected. The sender held 31 descriptors initially and 35 with the four watches active. Subsequent samples stayed at 35. Final resident memory was 19,104 KiB before and 19,312 KiB with hints. One run per build cannot isolate the memory cost.

## Atomic editor saves

With v0.7.4, 20 of 40 saves using a temporary file next to the target took over a second. Each produced a new `root_ready` event. Moving the temporary file outside the watched tree on the same volume avoided every stall. Both variants atomically replaced the same 10 KiB file, alternated order per pair and waited 250 ms after each observed arrival.

The scanner could see a name that disappeared before it opened the file. A planned upload could also lose its source before sending a header. Either error could tear down the session, triggering a one-second reconnect delay. The [fix](https://github.com/kajogo777/fileroach/commit/16e1784) retries a scan interrupted by a file change and replans unsent work after checking the peer for independent edits. Interrupted transfers that could already have installed data still use recovery.

[Samples and executable hashes](../benchmarks/results/optimization/editor-saves.jsonl) cover an arm64 APFS Mac sending to a local arm64 OrbStack Ubuntu VM on Btrfs. Fileroach used native encrypted TCP with history at both ends. Tomo 0.2.9 used SSH and its default settings. Each run started with 3,000 matching files and checked the SHA-256 digest over the expected paths at the end. Timings include local writing and observation over SSH. They measure visibility before explicit durable confirmation. Free disk space was low. Runs were sequential and tail estimates have few samples.

| Arrival, median / p95 (ms) | v0.7.4 | 16e1784 | Tomo 0.2.9 |
| --- | ---: | ---: | ---: |
| Paired, temporary file inside | 655.4 / 1,324.9 | 23.8 / 47.4 | 31.5 / 40.4 |
| Paired, temporary file outside | 21.6 / 26.4 | 22.4 / 28.4 | 29.9 / 50.5 |
| Mixed, append 4 KiB | 28.2 / 35.1 | 31.1 / 39.0 | 21.6 / 26.7 |
| Mixed, rewrite 10 KiB in place | 28.0 / 39.0 | 31.0 / 38.5 | 22.2 / 26.4 |
| Mixed, atomic 10 KiB | 34.1 / 1,311.0 | 29.4 / 50.2 | 21.9 / 28.1 |
| Mixed, atomic 128 KiB | 41.0 / 1,310.3 | 32.0 / 49.8 | 24.7 / 47.9 |
| Mixed, replace eight files | 692.6 / 1,321.3 | 77.2 / 108.3 | 28.6 / 58.8 |
| Mixed, five rapid saves | 38.9 / 1,302.3 | 45.2 / 61.0 | 20.8 / 25.2 |
| Mixed, atomic after 350 ms | 1,298.5 / 1,318.5 | 25.9 / 51.2 | 43.9 / 51.0 |

The mixed workloads used 24 samples per row over two runs, randomly ordering the seven patterns each round. Each write started 7–25 ms after the previous arrival except for the 350 ms pause test. Atomic saves wrote a sibling file and renamed it over the target. Rapid saves used five atomic writes roughly 20 ms apart, timing arrival of the final version from its last write. An append adds 4 KiB to a random file. The 10 KiB rewrite truncates the same file on each save.

The main comparison uses the same four-second startup wait on both tools, then verifies the initial files and pauses two seconds. We counted 80 new readiness events after initial connection on v0.7.4 and zero on the fix across 248 operations per build. The corrected Fileroach runs here and the Tomo runs use the new benchmark modes. The original v0.7.4 samples came from the exploratory harness with the same write patterns. Across these 248 operations, 81 exceeded a second on v0.7.4 and none on the fix.

The raw file also includes an earlier comparison using the old harness startup waits of four seconds for Fileroach and sixty for Tomo. The paired inside p95 was 31.5 ms on the fix and 42.7 ms on Tomo. A separate run of the fix during the macOS and Linux test suites completed without reconnecting, although inside p95 rose to 364 ms and outside to 234 ms. The table uses the matched runs for both tools. The paired p95 ranking changed between runs. Tomo had a lower p95 for all seven mixed cases in the matched run.

### Standard append comparison

In a separate comparison of the original workload we ran four tests per build, reversing the order in the second half. Each build contributed 240 appends and 100 bursts. With v0.7.4 these took 32.3 / 48.4 and 79.3 / 142.1 ms respectively at median / p95. The fix measured 31.95 / 53.5 and 85.0 / 134.8 ms. Mean Linux CPU time per run went from 2.73 to 2.59 seconds. The inputs were unchanged and the extra verification is conditional on a failed upload preparation. These short trials cannot establish a small timing difference.

### The first two edits

Timing probes on an intermediate build tracked ordinary append tests separately. The first directory sync after exchanging files took 57 and 50 ms with history on and 105 and 65 ms with history off. Subsequent syncs took about 8–9 ms at the median. A second edit could start while the receiver was still confirming the first. The single-file path skips the macOS burst collection delay.

In the two history-enabled traces, 96 of the 116 edits after the first two began before the prior sync round finished. Median time from write to local refresh was 16.5 ms. The previous round overlapped the write by a median 14.2 ms. Refresh itself took 0.3 ms and sender journal preparation took 4.8 ms. These intervals overlap. Measuring the entire wait as filesystem notification latency would overstate the cost of watching files.

We varied the Linux test setup before connecting the peers. The harness normally extracts 3,000 files from a tar archive immediately before sync. The first two appends go to `d001` and `d010`. In four controls, the first directory sync took 57–111 ms and the second edit arrived in 75–122 ms. Calling `fsync` on just `d001` after extraction moved the spike. In four runs its sync took 4–7 ms, the next directory took 54–77 ms, and the third edit took 101–154 ms. After syncing all 30 fixture directories, second edits arrived in 27–38 ms over three runs. Each test used 20 appends with history enabled. The raw data labels those conditions `pre-no`, `pre-yes` and `pre-all`.

This links the spike to recently created directories on this Btrfs setup. Existing workspaces and fresh checkouts warrant separate measurements. The release code and standard harness still perform the same syncs. The experiment changed only fixture preparation.

### Reproduction

Run from a Mac with a Linux SSH host named `orb`. Keep the work directory short for Tomo’s Unix socket. For Tomo, replace `--history both` with `--skip-fileroach --tomo "$TOMO_MAC"`. Repeat the mixed command with seed 6503.

```sh
python3 benchmarks/ssh_compare.py "$MAC_BIN" "$LINUX_BIN" orb --native --disk-backed --history both --files 3000 --seed-runs 0 --editor-saves pairs --iterations 40 --work-dir "$(mktemp -d /tmp/fr.XXXXXX)"
python3 benchmarks/ssh_compare.py "$MAC_BIN" "$LINUX_BIN" orb --native --disk-backed --history both --files 3000 --seed-runs 0 --editor-saves mixed --iterations 12 --editor-seed 6502 --work-dir "$(mktemp -d /tmp/fr.XXXXXX)"
```

## Save style and time between edits

The 4 KiB append is a useful test of frequent in-place edits. It tracks the median for a 10 KiB rewrite within 1.3 ms on this Mac. An editor that writes a temporary file and renames it over the original can behave differently. At a 350 ms pause Fileroach had a lower median for that operation, while Tomo had a slightly lower p95. At a 10 ms pause Tomo led on every operation.

| Edit | Pause after previous arrival | Fileroach median / p95 (ms) | Tomo median / p95 (ms) |
| --- | ---: | ---: | ---: |
| Append 4 KiB | 10 ms | 32.4 / 45.3 | 21.0 / 26.9 |
| | 40 ms | 31.2 / 37.4 | 22.8 / 29.8 |
| | 90 ms | 32.4 / 48.4 | 24.2 / 32.4 |
| | 350 ms | 32.9 / 51.7 | 27.1 / 34.3 |
| Rewrite 10 KiB | 10 ms | 33.6 / 47.5 | 20.6 / 29.7 |
| | 40 ms | 31.4 / 44.2 | 21.2 / 27.4 |
| | 90 ms | 31.4 / 37.3 | 23.1 / 33.4 |
| | 350 ms | 32.0 / 43.4 | 26.0 / 36.2 |
| Atomic 10 KiB | 10 ms | 33.5 / 59.6 | 21.5 / 47.5 |
| | 40 ms | 24.8 / 60.1 | 22.6 / 47.6 |
| | 90 ms | 26.2 / 54.5 | 23.1 / 45.6 |
| | 350 ms | 27.4 / 52.9 | 33.2 / 52.2 |

[Raw samples and binary hashes](../benchmarks/results/optimization/save-cadence.jsonl) include 2,304 observations in the table and a separate 1,536-observation pilot without rewrites. The pilot also found a lower Fileroach median for atomic saves after 350 ms (25.6 vs 27.6 ms). The margin varied with the run. Tomo had a lower median for all four append pauses in both studies.

We measured time from local write to observed peer visibility, including the write and observation over SSH. The pause starts after the previous observation, so the comparison holds the pause constant. It does not measure typical typing frequency or durable completion. Each case has 96 samples per tool in each study. Appends select random paths. Rewrites and atomic saves each use a fixed file. Every run checked the final SHA-256 digest, and every Fileroach run had one initial readiness event and no reconnects.

We used the 3,000-file APFS to OrbStack Btrfs setup above with pre-version-bump Fileroach `ba61757` over native TCP and history on both peers, and Tomo 0.2.9 over SSH with defaults. Run order was Fileroach, Tomo, Tomo, Fileroach, then the reverse. Both tools used the same shuffled sequence per pair. To reproduce the table, run the mixed command above with `--editor-saves cadence --iterations 24` and seeds 6502 through 6505, once per tool per seed.

The same raw file includes a separate check of the [signed v0.7.5 binaries](https://github.com/kajogo777/fileroach/releases/tag/v0.7.5). The 80 paired and 84 mixed operations finished with no reconnects. The slowest took 107.44 ms.

## Consecutive edits and persistence

We tested four ways to reduce the time one edit spends waiting for the previous one. None justified a change to the engine. Each row compares a fresh control with a single prototype. Values are control → prototype in milliseconds. [Raw samples, CPU time and build hashes](../benchmarks/results/optimization/next-edit.jsonl)

| Experiment | Single median | Single p95 | Burst median | Single through flush, median |
| --- | ---: | ---: | ---: | ---: |
| Persist sender generation while waiting for the upload reply | 32.6 → 36.1 | 46.6 → 45.4 | 82.05 → 86.45 | 86.0 → 81.7 |
| Give a queued local edit priority for up to one extra 45 ms window | 31.55 → 31.1 | 47.9 → 45.3 | 83.55 → 82.45 | — |
| Sync the Linux destination and state directories concurrently | 32.6 → 32.5 | 53.1 → 46.5 | 84.1 → 83.05 | 84.6 → 86.2 |
| Stage small replacements privately during the sender journal commit | 31.8 → 30.4 | 45.1 → 45.5 | 84.25 → 83.8 | 84.85 → 84.65 |

The first experiment made each of the four single-edit runs slower at the median. The second had little effect. The third added workers without improving median latency. Its slowest single edit went from 176 to 324 ms. The fourth added a negotiated protocol option for files up to 64 KiB. The sender transmitted the payload before committing its intent and sent permission to install only after commit. This lowered median arrival by 1.4 ms, but average receiver CPU per run rose from 2.69 to 3.02 seconds. In separate mixed trials, atomic-save p95 moved from 58 to 72 ms and eight-file p95 from 111 to 196 ms. These small samples cannot establish a tail regression.

The control was built from `ba61757` before the v0.7.5 version bump. Each comparison ran on the same APFS Mac and local OrbStack Btrfs VM as the editor study, with both histories enabled and limited free disk space. On a 3,000-file tree, each build ran 240 single 4 KiB appends spaced 7–25 ms after arrival and 100 bursts of 100 appends in four runs. Build order was ABBA BAAB with the control first. Separate flush tests used 40 appends and 16 bursts per build. The mixed test used 24 samples per pattern. An empty guest identity prevented one setup from connecting. We repeated it with the same seed before collecting its samples. Every completed run verified the final contents.

## Receiver stalls and history polling

[Measurements and build hashes](../benchmarks/results/optimization/receiver-rounds.jsonl) from the same APFS to Btrfs setup as the [root watcher trials](#macos-root-watches-and-journal-reopening). The control here is the experimental branch at `f40a831`.

### Idle roots

On 100 connected roots, mean CPU time over three idle seconds fell from **0.62 to 0.20 seconds on the Mac** and from **0.21 to 0.16 seconds on Linux**. Each build ran three times. During 8,000 writes in an unrelated sibling directory, Mac CPU time fell from 0.51 to 0.18 seconds. Both builds emitted zero changes in those trials. A separate attempt to share a single worker timer left Mac idle CPU near 0.62 seconds and was dropped.

The candidate (`3cb2a95`) checks notification descriptors every history tick. Quiet roots can skip up to one second of repeated identity checks. Forced reads, incomplete observations, pending installs and scheduled verification still run. The CLI reload test requires a new history revision on all 20 roots and another on the root that stays connected.

| Median / p95 arrival on Linux (ms) | Before | Idle check |
| --- | ---: | ---: |
| Single-root 4 KiB edit | 30.5 / 45.0 | 30.1 / 44.6 |
| Single-root 100-file burst | 80.7 / 126.9 | 83.2 / 150.0 |
| One edit among 100 roots | 29.4 / 41.0 | 31.5 / 47.6 |
| 128 simultaneous edits, individual arrival | 399.0 / 891.1 | 379.4 / 830.9 |
| 128 simultaneous edits, last arrival | 928.3 / 1,756.0 | 955.5 / 1,517.3 |

The clearest improvement is lower idle CPU. The 128-root group reached its last file sooner at p95 but later at the median. Median additional time for an explicit `flush` after visibility was 463 ms before and 459 ms after. The candidate logged 26 connection diagnostics across three 128-root runs, including 23 in one run, versus two for the comparable controls. All runs reached readiness and verified the files. Connection problems also occurred on earlier builds. The sample is too small to attribute the difference to the idle check.

The four candidate burst medians were 73.9, 107.3, 82.3 and 81.4 ms. All four runs are included. Single edits on one root were similar across builds. Burst p95 increased and sparse edits took slightly longer.

Use the [reproduction commands](#reproduction) below. Set `--roots 100 --active-roots 0 --rounds 40` for idle and sibling writes. The standard workload ran four times per build in opposite orders. The rotating writer ran twice for 50 measured edits each. The 128-root comparison pools three runs per build, 12 measured rounds per run, with control trials d/e/f. These local trials used a nearly full disk. The table measures file visibility. A subsequent `flush` also waits for durability.

### Receiver profile at 128 roots

In two instrumented runs, each root received 17 replacements including warmups and flush trials. The trace starts at receiver verification and ends after cleanup, before the acknowledgement. One run had history on and the other off. Each column shows the **mean time in the slowest 5% of complete installs** in that run, in ms.

| Receiver work | History on | History off |
| --- | ---: | ---: |
| Verify and sync the payload | 79 | 71 |
| Check the destination and name the private payload | 8 | 6 |
| Persist the recovery record | 168 | 147 |
| Exchange files, sync directories and verify displaced bytes | 308 | 612 |
| Persist receipt | 251 | 321 |
| Clean up or hand off to history | 201 | 296 |
| Total | 1,014 | 1,454 |

The exchange can make the file visible before the directory syncs return. The remaining work can still delay a subsequent edit. Slow installs occurred with both history settings. These samples do not establish that turning history off increases latency.

### Rejected experiments

We kept all file and directory durability checks. With 128 writers and history enabled, limiting concurrent directory syncs to 16 or 48 took 975 or 1,214 ms to reach the last root at the median. Including staged payload and atomic file syncs in the same limits took 1,925 or 1,126 ms. Each limit ran once for ten measured rounds. Two bracketing control runs with 512 slots took 696 ms pooled.

A separate Btrfs probe added a shared `syncfs` when at least 16 directory syncs overlapped. Across two trials per setting, the median last arrival rose from 758 to 3,654 ms, and mean receiver storage writes from 458 to 1,693 MiB per run. Neither probe is in the engine.

## macOS root watches and journal reopening

[Raw samples and binary hashes](../benchmarks/results/optimization/root-watches.jsonl) for the experimental branch. The signed v0.7.3 binaries are the control. The comparison includes independent journal opens, smaller per-archive caches and a shared history pool from the previous experiments. Only the sibling test isolates the watcher.

### Unrelated writes

With 64 idle roots sharing a parent, the old Mac sender (`0a71e3d`) used 1.31 and 1.22 CPU seconds during three seconds of writes in a sibling directory. Watching the open root for moves (`07e60a9`) used **0.29 CPU seconds in both trials**. Idle controls took 0.33–0.41 CPU seconds. Both senders emitted zero changes and all 6,400 synced files matched the Linux copy.

The guest stayed at `0a71e3d`. The test ran in both orders, rewriting 200 unrelated files every 50 ms for 40 passes and allowing one second to drain. Reproduce with the setup below and `python3 benchmarks/parallel_roots.py "$MAC_BIN" "$LINUX_BIN" orb --roots 64 --active-roots 0 --rounds 40`.

### Concurrent edits

| Roots | Build | Ready (s) | Individual (ms) | Last (ms) | Extra flush (ms) | Mac peak (MiB) | Mac CPU (s) |
| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 100 | v0.7.3 A/B | 12.24 | 388 / 588 | 452 / 677 | 196 | 187 | 14.4 |
| 100 | Watcher | 6.71 | 376 / 520 | 533 / 1,201 | 226 | 151 | 12.3 |
| 100 | v0.7.3 C/D | 11.73 | 369 / 531 | 522 / 1,273 | 310 | 192 | 15.2 |
| 100 | Watcher + journal fix | 6.77 | 370 / 736 | 646 / 1,736 | 368 | 152 | 12.2 |
| 128 | v0.7.3 A/B | 15.22 | 454 / 676 | 802 / 1,134 | 311 | 228 | 17.6 |
| 128 | Watcher | 9.96 | 424 / 872 | 902 / 1,425 | 377 | 186 | 14.2 |
| 128 | v0.7.3 C/D | 15.83 | 483 / 671 | 664 / 1,206 | 457 | 230 | 18.2 |
| 128 | Watcher + journal fix | 8.69 | 481 / 1,529 | 796 / 1,736 | 301 | 183 | 15.0 |

In the final build (`f40a831`), reopening a journal waits for redb to finish closing its last handle. A Linux subscription-resume test failed while a prior handle was closing. It passed 24 consecutive isolated runs after the fix.

At both sizes the final branch started 42–45% sooner and used about 20% less Mac memory than its paired control. Individual edit medians were nearly unchanged. **The time until all roots caught up increased** at both the median and p95. At 128 roots the final branch logged one broken pipe, while the control logged two temporary resource errors and one occupied session. Both completed verification. An earlier watcher run counted 11 diagnostics without retaining their text. All runs are included.

Single-root results also varied. Across two standard runs each, the watcher and the early release control had similar burst medians (69 vs 70 ms). In the second comparison, the final build took **81.5 / 147.2 ms** for 100-file bursts versus **74.4 / 114.5 ms** on v0.7.3. Individual edits took 31.3 / 46.6 vs 31.8 / 43.7 ms. With just one rotating writer among 100 roots, the watcher took 26.4 / 37.1 ms versus 32.8 / 47.8 ms for the early control (one run each).

The earlier prototype that opened a separate root descriptor recorded a 569 ms median last arrival at 128 roots. The final watcher reuses a descriptor and did not reproduce that result. The runs were sequential and cannot isolate the cost of descriptor reuse.

Use the [reproduction commands](#reproduction) below with 14 measured rounds at 100 roots and 12 at 128. Each table row pools two runs. Arrival times are median / nearest-rank p95. Extra `flush` measures three additional rounds per run after the files became visible. Mac memory is the maximum sampled RSS during edits. CPU time is the mean per run, including warmups and the extra flush rounds. The first comparison uses release runs A/B and the watcher build. The second uses release runs C/D between two runs of the final build. The Mac had little free disk space. We cleared incremental build caches between comparisons.

### What held up the slowest roots

In a separate 14-round sender trace at 128 roots, the six slowest arrivals per round spent a median 558 ms waiting for the previous sync round to finish. The median across all roots was zero. Scanning took a median 0.2 ms and journal preparation 22 ms across all roots. The Linux receiver spent 58 of 71 CPU seconds in the kernel. Instrumentation adds overhead, so these are diagnostic timings.

Limiting concurrent receiver writes through acknowledgement did not help. At 128 roots, the median last arrival was 1,462 ms with 16 slots (one run), 668 ms with 64 and 571 ms with a nonbinding 512 (three runs each, ten measured rounds per run). The branch has no such limit.

## Release and parallel-root experiments

We compared v0.7.2 with the code released in v0.7.3 and tested the remaining changes separately. [Raw samples and release-build hashes](../benchmarks/results/optimization/parallel-tuning.jsonl)

### Single-root edits

| Median / p95 visible on Linux (ms) | v0.7.2 | v0.7.3 source |
| --- | ---: | ---: |
| Standard individual edit (4 KiB) | 34.5 / 53.3 | 33.7 / 51.0 |
| Standard burst (100 files) | 83.8 / 125.6 | 79.0 / 139.4 |
| Rewrite 100 × 64 KiB | 124 / 163 | 127 / 352 |
| Rewrite 100 × 65 KiB | 765 / 1,931 | 190 / 205 |

The largest gain came from crossing the old 64 KiB per-file batch limit. At 65 KiB, v0.7.3 can batch the files within the existing 4 MiB total. Both mixed-version combinations passed a short 65 KiB check. The standard workload showed a modest improvement at the median and a higher burst p95.

Fixed-size trials rewrote the final 4 KiB of each file. At 64 KiB both builds already batched. One of four v0.7.3 runs was unusually slow (297 ms median, compared with 120–127 ms in the other three). Its samples are included in the table. Each size had 12 measured rounds per run, with four runs per build at 64 KiB and two at 65 KiB. The standard test used two runs per build in opposite orders with 3,000 matching 10 KiB files, 60 random individual appends and 25 bursts per run.

### All roots editing concurrently

| Roots | Build | Ready (s) | Individual (ms) | Last (ms) | Extra flush (ms) | Peak Mac / Linux RSS (MiB) |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 100 | v0.7.2 | 14.29 | 384 / 842 | 891 / 1,606 | 342 | 199 / 155 |
| 100 | v0.7.3 | 12.18 | 314 / 606 | 560 / 1,117 | 461 | 201 / 156 |
| 100 | Independent journals | 6.54 | 354 / 612 | 516 / 751 | 282 | 205 / 158 |
| 100 | Scaled cache | 6.38 | 362 / 534 | 507 / 978 | 245 | 162 / 131 |
| 100 | 8 workers | 6.43 | 383 / 525 | 523 / 738 | 233 | 152 / 120 |
| 100 | 8 workers + APFS | 6.30 | 366 / 526 | 526 / 780 | 247 | 151 / 119 |
| 100 | 2 workers | 6.31 | 444 / 668 | 622 / 826 | 384 | 151 / 121 |
| 128 | v0.7.2 | 15.62 | 464 / 772 | 740 / 1,109 | 356 | 242 / 191 |
| 128 | v0.7.3 | 15.39 | 473 / 771 | 733 / 1,475 | 524 | 235 / 193 |
| 128 | Independent journals | 7.87 | 493 / 968 | 874 / 1,297 | 483 | 257 / 196 |
| 128 | Scaled cache | 7.93 | 554 / 970 | 675 / 1,397 | 443 | 228 / 164 |
| 128 | 8 workers | 7.80 | 504 / 930 | 841 / 1,441 | 393 | 188 / 154 |
| 128 | 8 workers + APFS | 8.26 | 474 / 777 | 762 / 1,390 | 302 | 184 / 151 |
| 128 | 2 workers | 7.51 | 515 / 1,172 | 1,310 / 1,791 | 443 | 186 / 149 |

At 100 roots the release candidate reduced median last arrival by 37%, with longer flush time. At 128 roots median last arrival barely changed and p95 increased. The single-root batching change applies to a different workload.

The experimental builds start from the candidate and add independent journal opens, then a history cache sized at open time by the number of configured archives. The recovery journal retains its original 2 MiB cache. The worker rows add a bounded history pool to those changes. The APFS experiment adds shared volume flushes for additional setup, install and restore paths to the eight-worker build.

Compared with the release candidate, the eight-worker experiment at 100 roots became ready in 6.43 s versus 12.18 s, with peak Mac RSS falling from 201 to 152 MiB. Last-arrival p95 fell from 1,117 to 738 ms and the median extra flush fell from 461 to 233 ms. Individual median arrival rose from 314 to 383 ms. With 128 roots the median last arrival was 841 ms versus 733 ms. Reducing the pool to two workers made both group medians worse. The extra APFS changes made little difference at 100 roots. The two 128-root runs with the APFS changes had last-arrival medians of 598 and 932 ms. The eight-worker version remains experimental, without those extra APFS changes.

Each process managed all its roots. Each root started with 100 matching 1 KiB files. The sender launched one writer per root from a shared barrier, each appending 4 KiB. Readiness times the dialer startup through the last `root_ready`. Individual arrival pools every root's observed arrival time. Last arrival takes the maximum per round. Both include writer scheduling and the remote observer. The two arrival columns show median / nearest-rank p95. The flush column shows the median extra time for a CLI `flush` **after** arrival in three additional rounds per run. Visibility alone does not confirm durability. Memory is peak RSS during the edit phase, sampled on the Mac.

Each run used two warmups and then 16 measured rounds at 100 roots or 12 at 128. Each row covers two runs. The runs were sequential on one machine. We cleared local build caches before the final 128-root repetitions of the independent journal and APFS experiments. Differences between configurations also reflect run-to-run variation.

### One active root

With only one active writer rotating among 100 connected roots, median / p95 arrival was 33.1 / 37.8 ms on v0.7.2, 35.4 / 50.1 ms on the release candidate and 31.7 / 44.2 ms with eight history workers. Each build ran once for 40 rounds.

### Reproduction

The Mac sender used APFS and the OrbStack Ubuntu VM used disk-backed Btrfs. Both used arm64 release builds with history on, encrypted native TCP and SHA-256 verification. SSH handled setup and observation. Low free space on the Mac and varying disk and CPU load limit precision. The baseline was built at `da6223f` and the release candidate at `65f360c` before the version bump. Numbers describe this local setup.

Run the following with `orb` replaced by a reachable Linux SSH host. Repeat with 128 roots and 12 rounds, and with 64 KiB for the fixed-size control.

```sh
python3 benchmarks/parallel_roots.py "$MAC_BIN" "$LINUX_BIN" orb --roots 100 --rounds 16
python3 benchmarks/parallel_roots.py "$MAC_BIN" "$LINUX_BIN" orb --roots 100 --active-roots 1 --rounds 40
python3 benchmarks/parallel_roots.py "$MAC_BIN" "$LINUX_BIN" orb --rewrite-kib 65 --rounds 12
python3 benchmarks/ssh_compare.py "$MAC_BIN" "$LINUX_BIN" orb --native --disk-backed --history both --receiver-cpu --seed-runs 0 --files 3000 --iterations 60 --burst-runs 25 --work-dir "$WORK_DIR"
```

## History capture during bursts

The Mac sender now counts time spent hashing files toward its 8 ms burst window. The history worker checks for incoming installs before capturing a revision, every 128 paths during capture and again before indexing. It can stop work on a revision it would have to retry. The installer still protects the file it replaces.

**Median burst arrival and receiver CPU time improved in both comparisons.** Tomo remained faster at the median for individual edits and bursts. The p95 results varied too much to claim a consistent advantage.

| Median / p95 in ms, December 14 | v0.7.1 | Early v0.7.2 candidate | Tomo 0.2.9 |
| --- | ---: | ---: | ---: |
| 4 KiB edit visible | 31.6 / 50.2 | 31.3 / 47.4 | 22.9 / 33.3 |
| 100 edits visible | 111.3 / 265.1 | 99.7 / 203.4 | 62.6 / 280.0 |
| 4 KiB edit through `flush` | 81.3 / 100.3 | 82.5 / 106.4 | — |
| 100 edits through `flush` | 159.1 / 249.0 | 159.1 / 232.1 | — |

The Mac sent to a disk-backed OrbStack Ubuntu VM. Fileroach used encrypted TCP with history enabled on both peers. Each run started with 3,000 matching files and verified the final tree by SHA-256. Both filesystems had little free space. We report nearest-rank p95 over pooled samples. [Samples, stage timings and binary hashes](../benchmarks/results/optimization/history-observation.jsonl)

- **Fileroach.** Four runs per build in alternating order measured 240 single appends and 100 bursts per build. Receiver CPU time averaged 3.60 s per run on signed v0.7.1 and 3.07 s on the candidate. Four separate runs per build measured 90 edits and 88 bursts through explicit confirmation.
- **Tomo.** Two isolated SSH runs measured 120 edits and 50 bursts. Single-edit p95 was 33.3 and 29.4 ms. Burst p95 was 231.2 and 280.0 ms. Two exploratory runs during the build session are recorded separately. File arrival does not measure crash durability.
- **Final v0.7.2 candidate.** After making foreground history queries retry interrupted observations, we repeated the arrival test twice per build in opposite orders. Receiver CPU time fell from 3.49 to 3.20 s per run. Median burst arrival fell from 124.8 to 117.5 ms, with similar p95 (224.8 and 225.3 ms). Single-edit median fell from 33.1 to 32.6 ms while p95 rose from 44.5 to 49.3 ms.

### Profile of v0.7.1

In a separate instrumented run, the median time from a single write to the start of the sender’s local refresh was 14.5 ms. Refresh itself took 0.24 ms. Planning and preparing the journal took about 5 ms. For the 29 intact 100-file batches, median receiver time was 27.6 ms sealing files and 14.6 ms syncing directories. These phases can overlap other work. A background capture of 1,624 paths took 171 ms without completing a revision while installs continued.

```sh
python3 benchmarks/ssh_compare.py "$MAC_BIN" "$LINUX_BIN" orb --native --disk-backed --history both --receiver-cpu --seed-runs 0 --files 3000 --iterations 60 --burst-runs 25 --work-dir "$WORK_DIR"
python3 benchmarks/ssh_compare.py "$MAC_BIN" "$LINUX_BIN" orb --native --disk-backed --skip-fileroach --tomo "$TOMO_MAC" --seed-runs 0 --files 3000 --iterations 60 --burst-runs 25 --work-dir "$TOMO_DIR"
```

For confirmation trials add `--native-flush` to the Fileroach command. Use 15 singles and 14 bursts twice per build, then 30 of each twice per build.

## Release comparison on 200 Vercel sandboxes

On December 13, 2026, we ran signed v0.7.0 and then the v0.7.1 candidate (`d6fa5cc` before the version bump) on the same [200 Vercel sandboxes](#200-vercel-sandbox-agents). Both endpoints used the build under test. Eight Mac CLI processes each synced 25 roots with history off, JSON events and progress on. [Per-round results and binary hashes](../benchmarks/results/optimization/vercel-200-d6fa5cc.jsonl)

| Measurement | v0.7.0 | v0.7.1 candidate |
| --- | ---: | ---: |
| Warm round trip, median | 4.24 s | 4.56 s |
| Warm round trip, p95 | 7.03 s | 5.49 s |
| Warm round trip, p99 | 7.29 s | 5.72 s |
| First edit and Python assertion, p95 | 9.33 s | 6.12 s |
| Aggregate artifact throughput | 19.10 MiB/s | 22.24 MiB/s |
| Host RSS after transfer, summed | 322.0 MiB | 321.4 MiB |
| Notifications dropped out of 7,400 | 0 | 0 |

Both builds passed all six rounds, including offline edits and reconnection. Across three rounds of 200 simultaneous 4 KiB requests and replies, p95 fell 22% while the median rose 8%. The slowest warm round finished in 5.79 s on the candidate and 7.48 s on v0.7.0. Timings include network time and worker polling. We timed the subsequent flush separately. A single sequential comparison cannot isolate the effects of network and storage variability.

## Overlapping scans on established sessions

The dialer now requests a peer scan before scanning its own tree on established sessions. Initial sync retains the previous order so a large first manifest can stream immediately. The filesystem watcher sends one wake-up per pending set of paths. On macOS a burst can pick up notifications that arrive during hashing with up to two extra passes and no additional sleep. The history index reuses table handles within each write transaction and can share APFS flushes with the sync journal. That costs one extra descriptor per open APFS history index when available.

We compared release builds on Mac loopback with history enabled on both sides. Each workload ran twice per build in opposite orders. Times include the CLI invocation for flush measurements. [Samples and binary hashes](../benchmarks/results/optimization/overlap-scans.jsonl)

| Median / p95 in ms | `7e5c8f6` | Overlapping scans |
| --- | ---: | ---: |
| Flush 10,000 unchanged files | 71.6 / 75.9 | 44.7 / 52.6 |
| Single edit visible | 24.2 / 29.1 | 24.1 / 26.8 |
| Single edit through flush | 84.0 / 92.3 | 72.9 / 84.4 |
| 100 edits visible | 63.4 / 175.0 | 60.5 / 141.0 |
| 100 edits through flush | 121.6 / 241.7 | 110.8 / 204.8 |

Each build completed 50 idle flushes, 80 single edits and 80 bursts. A separate 50-flush repeat measured medians of 70.8 ms before and 44.6 ms after. Edits appended 4 KiB per file on a warm 3,000-file tree. The harness compared every file on both peers. Burst tails varied between trials. The separate 2,000-file create workload took about 0.79 s on both builds with either a draining or stalled reader. These measurements do not cover WAN latency.

```sh
python3 benchmarks/history.py "$BASELINE" "$CANDIDATE" --idle-flush --pairs 2 --iterations 25
python3 benchmarks/history.py "$BASELINE" "$CANDIDATE" --warm-tree --flush-each --pairs 2 --iterations 40 --bursts 40
python3 benchmarks/event_stream.py "$BASELINE" "$CANDIDATE" --runs 2 --files 2000 --progress
```

## Sharing APFS flushes across roots

On December 13, 2026 we ran the [200-agent workload](#200-vercel-sandbox-agents) twice on the same Vercel fleet. The Mac host ran signed v0.7.0 first and the optimized build second. Both used eight processes with 25 roots each, history off, JSON events and progress enabled. All sandboxes ran the same signed Linux v0.7.0 binary. [Per-round results and binary hashes](../benchmarks/results/optimization/vercel-200-apfs.jsonl)

| Measurement | v0.7.0 | Shared flushes |
| --- | ---: | ---: |
| Warm round trip, median | 5.46 s | 3.17 s |
| Warm round trip, p95 | 7.38 s | 5.62 s |
| Warm round trip, p99 | 7.59 s | 5.91 s |
| First edit and Python assertion, p95 | 9.82 s | 10.96 s |
| Aggregate artifact throughput | 19.36 MiB/s | 21.62 MiB/s |
| Host RSS after transfer, summed | 324.2 MiB | 323.2 MiB |
| Notifications dropped out of 7,400 | 0 | 0 |

Both builds passed all six rounds, including reconnect and offline edits. Across three bursts of 200 warm replies, median latency fell 42% and p95 fell 24%. The first round had a slower tail. These timings include agent polling and network variability. One sequential comparison cannot establish how much of the difference comes from host I/O.

The Mac profile showed concurrent journals and workspace updates waiting on device flushes. Within each process, writes on the same APFS volume can now share a full flush. Each waiting caller submits its own descriptor with `fsync` first. Only submissions registered before the full flush starts can complete with it. A failed flush fails the group. The first caller proceeds immediately. This follows [Apple's description of the storage cache and flush ordering](https://developer.apple.com/videos/play/wwdc2019/419/?time=757).

Each open APFS journal uses one extra file descriptor when available. Recorded creates also share the recovery descriptor's flush before publication, as replacements already did. Linux and other filesystems retain their existing sync behavior. Process crash tests cannot establish behavior under physical power loss.

### Local checks

On authenticated Mac loopback, we timed publishing a directory of 2,000 new files through the CLI flush with progress enabled. We ran two trials per build and reader mode, reversing build order on the second trial. Every file matched and all 2,001 path notifications arrived each time. The stalled reader started consuming only after flush returned. [Recorded results](../benchmarks/results/optimization/apfs-shared-streams.jsonl)

| Mean over two trials | v0.7.0 | Shared flushes |
| --- | ---: | ---: |
| Draining reader | 3.84 s | 0.81 s |
| Stalled reader | 4.01 s | 0.79 s |
| Sender peak RSS, draining reader | 19.2 MiB | 19.4 MiB |
| Sender peak RSS, stalled reader | 19.2 MiB | 19.1 MiB |

```sh
python3 benchmarks/event_stream.py "$BASELINE" "$CANDIDATE" --files 2000 --runs 2 --progress
```

The optimized build also synced 4,096 new files with both reader modes. Each run verified all files, delivered 2,040 path notifications and reported 2,057 dropped notifications. A subsequent sentinel arrived on the same stream. Use a durable watch when a consumer needs to recover missed changes.

With history enabled on both peers, we appended 4 KiB to files in a warm 3,000-file tree. The [history benchmark](../benchmarks/history.py) ran four pairs, reversing order every other pair. The table pools 140 single edits and 62 bursts per build. Single-edit latency held steady. The slower tail on 100-file edits remains a tradeoff in these measurements. [History samples](../benchmarks/results/optimization/apfs-shared-history.jsonl)

| Median / p95 in ms | v0.7.0 | Shared flushes |
| --- | ---: | ---: |
| Single edit visible | 24.1 / 29.0 | 24.0 / 26.2 |
| Single edit through flush | 82.4 / 92.9 | 83.0 / 92.1 |
| 100 edits visible | 58.9 / 164.5 | 60.5 / 183.7 |
| 100 edits through flush | 117.5 / 233.6 | 122.4 / 239.8 |

```sh
python3 benchmarks/history.py "$BASELINE" "$CANDIDATE" --warm-tree --flush-each --pairs 2 --iterations 30 --bursts 6
python3 benchmarks/history.py "$BASELINE" "$CANDIDATE" --warm-tree --flush-each --pairs 2 --iterations 40 --bursts 25
```

## 200 Vercel Sandbox agents

On December 13, 2026, one Apple Silicon Mac synced with 200 disposable Linux x86-64 sandboxes in Vercel's `sfo1` region. Each sandbox ran a scripted Python worker and Fileroach over HTTPS. Each worker checked its own 16-file input, edited a module, ran a Python assertion, deleted a file, and returned a unique 1 MiB artifact. The host verified file contents, exclusions, offline edits after reconnection, flush results, and watch replay and acknowledgement on a sample root. [Recorded results](../benchmarks/results/optimization/vercel-200-sdk.jsonl)

### Matched run with history off

Both builds used eight host processes with 25 roots each, starting 1.5 seconds apart. We ran the signed v0.6.4 pair first, then the SDK-based CLI at `1be650f` on the same fleet. Both logged JSON. The new CLI also displayed progress. Each completed all six rounds. The driver checked service status to recover from missed readiness events.

| 200 simultaneous agents | v0.6.4 | SDK-based CLI |
| --- | ---: | ---: |
| Warm round trip, median | 4.36 s | 5.84 s |
| Warm round trip, p95 | 7.12 s | 7.29 s |
| Warm round trip, p99 | 7.48 s | 7.56 s |
| Aggregate artifact throughput | 17.84 MiB/s | 18.76 MiB/s |
| Host RSS after artifact transfer, summed | 325.2 MiB | 321.0 MiB |
| Notifications reported dropped | 1,733 | 0 |

Warm timings cover 600 responses across three bursts. Each timer starts before the first 4 KiB task is saved and ends when the host sees that agent's 4 KiB reply. This includes dispatch, agent polling, and sync in both directions. The artifact rate divides 200 MiB by the elapsed time to the last result and artifact. We verified the contents and timed flush separately. RSS is a sample after transfer. The new build's median varied from 3.98 to 7.29 seconds across bursts. One sequential comparison cannot isolate the cost of subscriptions.

### Simultaneous startup with history enabled

In a separate 200-sandbox run, four host processes started 50 roots each without staggering. The SDK-based CLI logged 125 transient connection errors during startup, retried, and reached all 200 roots in 17.88 seconds. It completed every round, delivered 7,400 notifications without gaps, and reached 13.10 MiB/s for the artifact burst. The host processes used 419.8 MiB RSS after transfer.

The original driver waited for one readiness event per root. On v0.6.4 it timed out at 196 even though all 200 roots reported synced. That run logged 415 dropped notifications and has no comparable latency measurements. Check status after a gap and use a durable watch when delivery matters.

## Landing page comparison

These timings use release builds on an arm64 Mac and an OrbStack Ubuntu VM with Btrfs. Every row measures file arrival at the destination. Fileroach used its encrypted TCP connection, Syncthing used direct TCP with a 0.1 second watcher delay, and rsync, Tomo, and Mutagen used SSH.

Fileroach used the [v0.7.7 candidate](../benchmarks/results/optimization/landing-page-fileroach-45a2849.jsonl) (`45a2849`) on both peers for initial copy and edits. Tomo’s edit timings come from the [earlier history comparison](#history-capture-during-bursts). The [BERT upload and concurrent edits](../benchmarks/results/optimization/landing-page-fileroach-13b6404.jsonl) are from `13b6404`. The other tools and workloads use the [December 9 comparison](../benchmarks/results/optimization/landing-page-five-tools.jsonl).

| Workload, p95 | Fileroach | rsync | Tomo | Mutagen | Syncthing |
| --- | ---: | ---: | ---: | ---: | ---: |
| 20,000-file initial copy | 5.70 s | 4.76 s | 10.39 s | 6.09 s | 63.78 s |
| 4 KiB append | 54 ms | 121 ms | 33 ms | 47 ms | 1.41 s |
| 100-edit burst | 127 ms | 127 ms | 280 ms | 82 ms | 1.65 s |
| 420 MiB BERT upload | 1.83 s | 2.40 s | 4.51 s | 2.54 s | 3.61 s |
| Edit during BERT upload | 264 ms | Run rsync again | 875 ms | 2.65 s | 2.82 s |

- **Initial copy.** With history off, Fileroach sent 20,000 generated 10 KiB files to an empty directory in 5.30, 5.70 and 5.70 seconds. The harness verified the copied bytes by SHA-256.
- **Edits.** With history on both peers and 3,000 matching files, we pooled 120 random 4 KiB appends and 50 bursts of 100 edits over two runs. Fileroach measured 32.9 / 53.7 ms for appends and 88.45 / 127.1 ms for bursts (median / p95). Append p95 varied from 44.7 to 64.1 ms between runs. Both disks were low on space. [Tomo 0.2.9](../benchmarks/results/optimization/history-observation.jsonl) measured 33.3 and 280.0 ms at p95 in earlier trials 3 and 4. Other tools ran once each. The harness started rsync immediately after each write or burst and included command startup.
- **Same-file overwrites.** Across two runs of 80 writes each, overwriting the last 4 KiB of the same file took 18.0 / 25.1 ms (median / p95). We paused 100 ms after each arrival. The harness checked the final digest in every edit and overwrite run. The five bursts following each overwrite trial are excluded from the random-append comparison.
- **Uploads.** Fileroach sent the 420 MiB BERT checkpoint in 1.78, 1.77 and 1.83 seconds. All three SHA-256 checks passed. Each live sync tool received eight edits per upload. All 24 Fileroach edits arrived before their respective uploads finished. The 23rd fastest edit took 264 ms. rsync needs a second command to send later edits.
- **Interpretation.** We use nearest-rank p95. For three copies or uploads this is the slowest trial. The [checkpoint trials below](#btrfs-replacement-writeback) measure how long it takes both peers to confirm durability.

The [v0.7.4 candidate](../benchmarks/results/optimization/landing-page-fileroach-663b4ff.jsonl) measured 6.72 s for initial copy, 48.9 ms for appends and 141.4 ms for bursts at p95. The [v0.7.6 candidate](#repeated-writes-to-recent-files-on-macos) measured 29.1 ms at p95 for same-file overwrites. Runs on different days cannot isolate the effect of a code change.

On December 13 we repeated the first three workloads with signed v0.7.0 on the same machines after the v0.7.1 candidate run. Its p95 was 14.21 s for initial copy, 49.4 ms for single edits and 279.4 ms for bursts. Median burst time rose from 90.85 ms to 101.45 ms on the candidate. Both disks were nearly full. The two builds took longer than the [earlier 6.32 s trial](../benchmarks/results/optimization/landing-page-fileroach-13b6404.jsonl). The samples cannot establish the cause.

Use release builds of `45a2849` on both peers for the copy and edits. After the initial copy trials, alternate the random-append and same-file commands twice with fresh working directories. For the older upload test, use `13b6404` with the model revision and SHA-256 in its samples. See the [harness commands](benchmarks.md#reproduce) for other tools.

```sh
python3 benchmarks/ssh_compare.py "$MAC_BIN" "$LINUX_BIN" orb --native --disk-backed --seed-runs 3 --seed-files 20000 --seed-only --work-dir "$WORK_DIR"
python3 benchmarks/agent_workloads.py "$MAC_BIN" "$LINUX_BIN" orb --native --disk-backed --tasks upload --trials 3 --checkpoint-file "$BERT_FILE"
python3 benchmarks/ssh_compare.py "$MAC_BIN" "$LINUX_BIN" orb --native --disk-backed --history both --receiver-cpu --seed-runs 0 --files 3000 --iterations 60 --burst-runs 25 --work-dir "$EDIT_WORK_DIR"
python3 benchmarks/ssh_compare.py "$MAC_BIN" "$LINUX_BIN" orb --native --disk-backed --history both --receiver-cpu --seed-runs 0 --files 3000 --iterations 80 --burst-runs 5 --hot-file --spacing-ms 100 --work-dir "$HOT_WORK_DIR"
```

## 100 sandboxes to one Mac

On December 13, 2026, we ran 100 independent Linux containers in OrbStack on an M3 Max. Each container had its own identity, Fileroach process and single-file workspace. Each round triggered one 4 KiB save per container with history enabled on both ends. Only Fileroach was tested.

**One Mac process, 100 roots.** With the [download retry fix and 128-root limit](https://github.com/kajogo777/fileroach/commit/3d3b379), every in-place save arrived in all ten measured rounds. The time to verify all 100 files was **2.83 s median and 3.41 s maximum**. The Mac verified 1,000 saves and the final flush succeeded outside the timed interval. Ten trials give too little information to estimate tail latency reliably. The Linux binary predated the separate local control socket startup change. Its sync behavior matched the tested receiver. Other tests ran on the same machine.

**Earlier two-process runs.** Build `13b6404` allowed at most 64 roots per config. We ran two Mac processes with 50 roots each.

- **Atomic saves.** All 3,000 measured replacements arrived. Across 30 rounds, the time for all 100 files was 2.82 s median, 5.16 s p95 and 6.90 s maximum. Both final flushes succeeded.
- **In-place writes.** The first round finished in 2.52 s. In the next round 99 of 100 arrived within 30 seconds. A source changed during sync and left an uncertain transfer on root `r60`. We stopped that run for investigation.

The [harness](../benchmarks/sandbox_fanin.py) starts timing before sending the first trigger through Docker stdin and stops after checking every file against that round’s expected contents. Writers run concurrently, with three warm-up rounds and a half-second pause between rounds. These [samples](../benchmarks/results/optimization/sandbox-fanin.jsonl) include dispatch, sync and polling on a shared machine. They measure completion of the entire group, excluding durable confirmation. Real agent compute, large repositories and wide-area links were outside this test.

Use a local Docker engine and release builds for the Mac and Linux. The first command runs one config with the current build. The other commands reproduce the original layout with binaries from `13b6404`.

```sh
python3 benchmarks/sandbox_fanin.py "$MAC_BIN" "$LINUX_BIN" --mode inplace --rounds 10
python3 benchmarks/sandbox_fanin.py "$OLD_MAC" "$OLD_LINUX" --roots-per-session 50 --mode inplace
python3 benchmarks/sandbox_fanin.py "$OLD_MAC" "$OLD_LINUX" --roots-per-session 50 --mode atomic
```

### Root limit and in-place write investigation

These [diagnostic runs](../benchmarks/results/optimization/sandbox-fanin-diagnostics.jsonl) used temporary builds based on `13b6404`. They informed the fix above.

**One process.** The original config parser limited each config to 64 roots. The original commit (`2d658db0`) gives no reason for the number. Each dialable root starts a connection worker and each history-enabled root starts a history worker. Raising the parser limit to 128 in a Mac build let one sync process handle all 100 local Docker workspaces. Using one 100-root config in the same harness, all three measured rounds completed in 2.67, 2.92 and 2.67 seconds. The final flush succeeded. This checks basic feasibility. It leaves sustained CPU, memory, thread limits, descriptor limits and recovery at that scale unverified.

**Source changes.** To isolate the race, we synced identical 4 KiB files between two Mac peers with one root. We truncated the source and paused the receiving peer immediately before [requesting the scanned file](https://github.com/kajogo777/fileroach/blob/13b64042d6478c9ac844485348a43a9dabed1b26/src/protocol.rs#L608), after it had [recorded the pending transfer](https://github.com/kajogo777/fileroach/blob/13b64042d6478c9ac844485348a43a9dabed1b26/src/lib.rs#L840). Leaving the source empty let the empty file sync. Writing 4 KiB of new data before releasing the pause triggered the [source verification check](https://github.com/kajogo777/fileroach/blob/13b64042d6478c9ac844485348a43a9dabed1b26/src/workspace.rs#L1214). The receiver kept the previous file and the sender kept the new file. We observed the same behavior with history enabled and disabled. This reproduces the earlier error and outcome. The original container run did not trace the exact instant of the competing write.

**Why review was required.** In the earlier build, the [error path](https://github.com/kajogo777/fileroach/blob/13b64042d6478c9ac844485348a43a9dabed1b26/src/lib.rs#L984) left the current operation pending. For an existing file replacement, a missing receipt alone cannot prove whether the destination changed. On reconnect, [recovery](https://github.com/kajogo777/fileroach/blob/13b64042d6478c9ac844485348a43a9dabed1b26/src/lib.rs#L489) left this operation pending and [reconciliation](https://github.com/kajogo777/fileroach/blob/13b64042d6478c9ac844485348a43a9dabed1b26/src/lib.rs#L711) reported an uncertain transfer.

**Retry experiment.** In a separate disposable build, a failed initial download request for an ordinary single file cleared the unstarted operation through the journal’s existing unsent path. At that point the receiver had not begun installing anything. On reconnect, both history settings converged to the new source. When the destination also changed during the pause, both versions survived and the peers reported divergent edits. The final implementation tracks whether the receiver reached the install step for single files and batches. When installation might have begun, it keeps recovery records. The [regression suite](../tests/native_peers.py) exercises changed sources before and after opening, concurrent edits, interrupted publication and lost acknowledgments.

## Btrfs replacement writeback

On December 13, 2026, we held the Mac sender at `00a1eaa` and varied the Linux receiver. Both peers had history enabled. The M3 Max sent to disk-backed Btrfs in an arm64 OrbStack guest with 15 CPUs. The transport was native encrypted TCP.

The receiver now requests writeback of each private stage once the entire batch has arrived, before the first file sync worker starts. This applies to Btrfs batches of at least 32 files with a replacement. The existing file worker limit of twice the available CPU count, capped at 32, also bounds the subsequent directory sync phase. Other filesystems and fresh seeds retain their previous settings.

[Linux writeback requests](https://man7.org/linux/man-pages/man2/sync_file_range.2.html) can start data I/O but cannot establish persistence. Each file still needs a matching digest, mode update and successful `fsync` before publication. Directory syncs, receipts and the history handoff still precede acknowledgment. There is no whole-volume sync for these edits.

[Per-run samples, diagnostic stages, binary hashes and power cuts](../benchmarks/results/optimization/btrfs-writeback.jsonl)

| Median / nearest-rank p95 in ms | `00a1eaa` | Candidate |
| --- | ---: | ---: |
| Single visible | 30.9 / 48.2 | 30.6 / 45.6 |
| 100 edits visible | 107.3 / 181.8 | 84.4 / 183.6 |
| Single through shared checkpoint | 93.8 / 235.9 | 91.8 / 224.6 |
| 100 edits through shared checkpoint | 163.2 / 224.7 | 145.4 / 215.1 |

Each row pools two release runs in baseline, candidate, candidate, baseline order. Both modes began with 3,000 matching 10 KiB files and verified the final contents by SHA-256. The arrival runs sent 60 single 4 KiB appends followed by 25 bursts of 100 appends. Separate checkpoint runs sent 10 singles and 24 bursts each and included a CLI `flush` after every sample. That changes the spacing and the file selection. CPU time comes from the Linux receiver process during each measured workload, excluding setup and shutdown. The arrival window can end while persistence is still in progress.

Both pairs showed faster median bursts. The pooled burst median fell 21% for arrival and 11% for checkpoint completion. Receiver CPU time summed across the two runs fell from 15.92 to 5.11 seconds for arrival and from 16.39 to 5.19 seconds for the checkpoint workload. Single-edit medians barely moved, as expected for a large-batch optimization.

Burst arrival p95 rose 1.8 ms and the worst arrival rose from 191.9 to 201.5 ms. The slowest single checkpoint took 329.7 ms, up from 243.3 ms. With only two pairs these trials provide limited evidence about outliers. The earlier Mac-to-Linux Tomo median was 47.8 ms per burst, still well ahead of this candidate.

### Diagnostic runs

We separately timed 100-member installs using the [stage timing patch](../benchmarks/experiments/history-profile.patch). Some bursts split across batches. The table includes only complete 100-member batches, while the end-to-end comparison above includes every burst. Stage medians use milliseconds. The file phase includes verification, any writeback requests and all payload syncs.

| Receiver experiment | Batches | Files | Directories | Receipts | Total install |
| --- | ---: | ---: | ---: | ---: | ---: |
| Baseline | 41 | 38.0 | 18.5 | 7.9 | 75.4 |
| More directory workers | 39 | 40.7 | 12.0 | 7.9 | 75.3 |
| More directory workers and a shared file work queue | 41 | 36.7 | 11.5 | 8.5 | 74.4 |
| More directory workers and batch writeback | 36 | 24.5 | 10.3 | 6.1 | 54.2 |

The shared queue gave little additional benefit, so the candidate keeps static file groups. Protecting history in the foreground took 0.7 ms at the median in the baseline and final experiment. Background indexing and capture can still compete for disk time.

The native history and peer fault tests passed on Btrfs. A disposable error-injection check verified fallback when the hint returned ENOSYS, EPERM or EOPNOTSUPP. EIO and ENOSPC preserved all 40 originals and all sender edits. Reconnecting reported uncertain transfers for review. All 11 Btrfs and 10 ext4 native QEMU power cuts passed. The replacement fixture now spreads 40 files across 37 directories. This tests virtual guest crashes, with one virtual CPU and fewer workers than the performance run.

Run each command twice per receiver build, reversing order in the second pair.

```sh
python3 benchmarks/ssh_compare.py MAC LINUX orb --native --history both --disk-backed --seed-runs 0 --files 3000 --receiver-cpu --iterations 60 --burst-runs 25 --work-dir WORK
python3 benchmarks/ssh_compare.py MAC LINUX orb --native --history both --disk-backed --seed-runs 0 --files 3000 --receiver-cpu --native-flush --iterations 10 --burst-runs 24 --work-dir WORK
```

## Grouping APFS flushes with history enabled

A trace of two Mac peers showed that a second edit can arrive while Fileroach is still persisting the previous edit's receipt and generation. This experiment changes how the Mac completes each persistence step. The wire protocol, checkpoint schedule and history retention stay the same.

- Before publishing a staged APFS state file via `atomic_write`, use `F_BARRIERFSYNC` to order its contents before the rename. This includes install descriptors, generation counters and receipts. If the barrier command is unsupported, sync the file as before. After the rename, require `F_FULLFSYNC` on the containing directory. A failed full flush fails the operation. [Apple explains the distinction between ordering and persistence](https://developer.apple.com/videos/play/wwdc2019/419/?time=757).
- After installation, directories on one APFS volume share one full flush. Each earlier directory receives `fsync` before the last directory receives `F_FULLFSYNC`. Receipt publication waits for this entire phase. Other filesystems and mixed devices retain the previous directory sync policy.

We compared release builds of `d66f124` and the APFS changes over authenticated TCP loopback on one M3 Max. History was enabled on both peers in every trial. Each run used fresh identities and roots. The second pair reversed the order. Each warm tree had 3,000 matching 10 KiB files across 30 directories. After the final flush, the harness compared every expected file on both sides with independently tracked bytes.

[Samples and binary hashes](../benchmarks/results/optimization/history-apfs.jsonl) · [Reproduction harness](../benchmarks/history.py)

| Median / nearest-rank p95 in ms | `d66f124` | APFS changes |
| --- | ---: | ---: |
| Single edit visible | 45.7 / 65.4 | 30.5 / 45.2 |
| 100-edit burst visible | 133.0 / 173.3 | 83.8 / 122.5 |
| Single edit through shared checkpoint | 96.8 / 107.3 | 81.6 / 96.4 |
| 100-edit burst through shared checkpoint | 174.5 / 199.9 | 116.5 / 176.6 |

The arrival runs pooled 120 single 4 KiB appends and 50 bursts per build. Pauses were 7–25 ms after peer visibility. Separate checkpoint runs pooled 60 single edits and 24 bursts per build and included the cost of invoking `flush` after each arrival. Waiting for each checkpoint changes the spacing between edits. In those paced runs, arrival medians fell but arrival p95 rose from 31.2 to 32.1 ms for single edits and from 84.6 to 106.5 ms for bursts. The slowest burst checkpoint took 211.1 ms, up from 202.6 ms.

With a running owner, per-run median undelete times went from 44.6 and 43.2 ms to 43.6 and 42.7 ms. Offline medians went from 57.7 and 56.6 ms to 55.2 and 55.2 ms. Each run used 30 CLI restores of a 4 KiB file in each mode and checked the recovered bytes.

The fault suite kills the receiver immediately before and after renaming a receipt and checks offline recovery of the deleted file. These are process failures. Physical power loss on APFS remains untested. Two pairs give limited information about tails. The Mac loopback results cannot establish parity with Tomo on the separate Mac-to-Linux workload.

```sh
python3 benchmarks/history.py BEFORE AFTER --warm-tree --iterations 60 --bursts 25
python3 benchmarks/history.py BEFORE AFTER --warm-tree --iterations 30 --bursts 12 --flush-each
python3 benchmarks/history.py BEFORE AFTER --both-history --iterations 30
```

## Linux validation of grouped APFS flushes

On December 13, 2026, we compared `d66f124` with the APFS changes above. The Linux peer ran Ubuntu 25.10 arm64 on OrbStack with disk-backed Btrfs. Fileroach used encrypted TCP with history enabled on both peers. Tomo 0.2.9 used SSH. The Mac-to-Linux runs used the same Tomo binary as the December 12 study.

[Raw samples, binary hashes and power-cut results](../benchmarks/results/optimization/history-linux.jsonl)

| Median / nearest-rank p95 in ms | `d66f124` | Candidate | Tomo |
| --- | ---: | ---: | ---: |
| Mac to Linux, single visible | 32.2 / 48.0 | 31.2 / 41.7 | 20.7 / 31.3 |
| Mac to Linux, 100 edits visible | 107.1 / 187.1 | 112.7 / 191.2 | 47.8 / 83.1 |
| Linux loopback, single visible | 12.1 / 22.6 | 10.5 / 21.5 | — |
| Linux loopback, 100 edits visible | 81.7 / 138.3 | 73.4 / 165.5 | — |
| Linux loopback, single through checkpoint | 41.9 / 50.3 | 39.2 / 49.1 | — |
| Linux loopback, 100 edits through checkpoint | 133.2 / 171.4 | 135.9 / 171.2 | — |

Each arrival row pools two runs with 60 single 4 KiB appends and 25 bursts of 100 appends per run, starting with matching 3,000-file trees. The Fileroach runs alternated in baseline, candidate, candidate, baseline order. Tomo ran first and last on the cross-platform route. Both harnesses checked the final file contents. Separate Linux loopback checkpoint runs included a CLI `flush` on every sample, with 30 singles and 12 bursts per run.

The cross-platform single-edit p95 fell 13%, while burst medians worsened in both pairs. Tomo remained faster on both workloads. Linux retains the previous filesystem sync policy. The Linux-only results varied between runs, including a higher burst p95. With two pairs these numbers cannot establish a reliable Linux speedup or regression.

For a 4 KiB file on Linux, median live undelete took 23.5 and 23.2 ms in the two candidate runs versus 21.9 and 22.9 ms on the baseline. Offline medians were 26.3 and 26.4 ms versus 25.4 and 25.7 ms. Each run checked the restored bytes after each of 30 CLI restores per mode.

Both native fault suites passed on Btrfs. All 53 active Rust tests passed in the Linux container with both 0000 and 0022 umasks after making two replica-marker test directories private. Production permission checks were unchanged. All 11 Btrfs and 10 ext4 QEMU native power-cut cases passed, including offline restore of a peer deletion on each filesystem. These tests cut power to a virtual guest and do not establish physical drive behavior.

To reproduce, run the following with the corresponding release binaries. On Linux, set `TMPDIR` to a private directory on Btrfs for the loopback trials.

```sh
python3 benchmarks/ssh_compare.py MAC LINUX orb --native --history both --disk-backed --seed-runs 0 --files 3000 --iterations 60 --burst-runs 25 --work-dir WORK
python3 benchmarks/ssh_compare.py MAC LINUX orb --skip-fileroach --tomo TOMO --disk-backed --seed-runs 0 --files 3000 --iterations 60 --burst-runs 25 --work-dir WORK
python3 benchmarks/history.py BEFORE AFTER --warm-tree --iterations 60 --bursts 25
python3 benchmarks/history.py BEFORE AFTER --warm-tree --iterations 30 --bursts 12 --flush-each
python3 benchmarks/history.py BEFORE AFTER --both-history --iterations 30
```

## December 12 landing page measurements

The December 12 initial copies took 5.08, 5.37 and 5.26 seconds. The three BERT uploads took 2.47, 2.24 and 1.89 seconds. All 24 concurrent edits arrived before their respective uploads finished. The concurrent-edit p95 is the 23rd fastest of those 24 saves, pooled across the three uploads.

A [follow-up check](../benchmarks/results/optimization/landing-page-warm-upload-check.jsonl) repeated the edit and upload tests on the same VM, first on `820dc74` and then on `115adeb`. Single-edit and burst p95s were 204 and 967 ms on the earlier build, then 63 and 187 ms on the newer build. Upload p95 went from 1.93 to 3.19 seconds, while the newer build’s other two uploads took 1.84 and 1.85 seconds. Concurrent edit p95 went from 253 to 294 ms. The variation between runs makes it difficult to attribute these differences to the journal changes.

## History and sync latency on a warm tree

On December 12, 2026 we compared `686787b`, the candidate changes in this checkout, and the same Tomo 0.2.9 release used by the landing-page study. This run used an Apple M3 Max on APFS and an OrbStack Linux arm64 peer on Btrfs. Fileroach used encrypted direct TCP and Tomo used SSH. Both Fileroach peers had history enabled. Two runs per build started with matching 3,000-file trees and verified the updated tree by SHA-256. The harness sent 60 isolated 4 KiB appends, then 25 bursts of 100 appends per run.

[Raw samples, binary hashes and stage timings](../benchmarks/results/optimization/history-profile.jsonl) · [Timing patch for the candidate](../benchmarks/experiments/history-profile.patch)

| Peer visibility in ms, pooled | Baseline | Candidate | Tomo |
| --- | ---: | ---: | ---: |
| Single edit median | 33.2 | 32.0 | 22.5 |
| Single edit p95 | 49.3 | 52.3 | 31.7 |
| Burst median | 174.8 | 132.5 | 54.7 |
| Burst p95 | 259.4 | 223.8 | 108.2 |

The candidate cut the median burst by 24% and p95 by 14%. Both individual burst medians fell, from 191.2 and 167.2 ms to 134.2 and 126.7 ms. Single-edit p95 moved in opposite directions between pairs. The pooled p95 regressed by 3 ms. Several runs had an outlier on the first or second edit. These samples include them. Two runs are too few to infer a stable tail or satisfy the RFC's confidence requirement. The published landing-page numbers are a separate experiment.

### Where the time went

In the placement controls, baseline burst medians were 186.3 ms with history off, 184.9 ms on the sender alone and 160.1 ms on the receiver alone. Single-edit medians were 30.6, 32.5 and 32.2 ms respectively. With history disabled the candidate measured 32.1 ms for a single edit and 132.9 ms for a burst, close to the candidate’s enabled medians. These single runs show that a large gap to Tomo persists with history disabled. They cannot establish a speed benefit from enabling it.

For attribution we separately instrumented 35 single edits and 18 bursts per Fileroach build. All 18 bursts reached the installer in a single 100-member batch. Rows are median elapsed milliseconds and include overlapping or nested work. Several steps run after file visibility and can delay subsequent work.

| Stage | Baseline | Candidate |
| --- | ---: | ---: |
| Sender journal prepare commit | 5.0 | 5.1 |
| Receiver staging, including reads from transport | 4.5 | 4.4 |
| Seal and sync staged files | 78.6 | 42.4 |
| Protect prior versions | 0.70 | 0.73 |
| Encode and publish recovery descriptor | 3.5 | 5.0 |
| Exchange and verify displaced files | 3.5 | 3.9 |
| Sync destination directories | 19.4 | 31.8 |
| Persist receipts and recheck parents | 8.1 | 11.4 |
| Hand off to history | 1.6 | 1.6 |
| Whole receiver install, excluding staging | 126.3 | 106.1 |

For replacement batches of at least 32 files on Btrfs, the candidate allows up to two seal workers per available CPU, capped at 32. The previous cap was eight. Each file still receives its own sync. No publication can begin before all workers succeed and the sender authorizes the batch. Small batches, fresh seeds and other filesystem policies retain their worker limits. The history observer also reuses small-file bytes verified during the scan, bounded per root by 8 MiB and 1,024 distinct objects. The buffer cannot authorize destructive operations. Beyond the bound, capture reopens and verifies the file.

### Durable confirmation and resource cost

Two additional runs per build exercised 16 bursts alone and 16 with a concurrent source edit per run, in baseline, candidate, candidate, baseline order. History ran on both peers. Each burst was followed by an explicit `flush`, which changes the spacing from the visibility comparison. The final tree was verified. The following values are pooled median / nearest-rank p95 in milliseconds across 32 bursts per condition.

| Completion point | Baseline | Candidate |
| --- | ---: | ---: |
| Burst visible | 135 / 203 | 100 / 184 |
| Burst change events received | 179 / 278 | 150 / 237 |
| Burst through shared checkpoint | 235 / 318 | 206 / 294 |
| Burst through shared checkpoint with concurrent edit | 313 / 344 | 264 / 323 |
| Concurrent edit visible | 233 / 266 | 173 / 218 |

The faster burst path cost additional receiver CPU. Across the two isolated burst runs the Linux process used 10.05 CPU seconds, up from 6.68. Neither build eliminated outliers. Worst isolated flush times were 664 ms on the baseline and 665 ms on the candidate. With a concurrent edit the worst flush rose from 352 to 760 ms. The sample sizes and variation warrant longer runs under contention before changing the default history policy.

Both the native fault suite and the history fault suite passed. All 11 Btrfs and 10 ext4 native guest power-cut cases passed with the replacement fixture expanded from four to 40 files. The single-vCPU guests exercise the larger batch path with a smaller worker count than the benchmark VM.

### Alternatives and remaining opportunities

- Flushing the whole Btrfs volume for large replacement batches achieved 108–110 ms median but 223–250 ms p95, with a 499 ms worst sample. This couples sync to unrelated filesystem writers. Increasing the worker limit to 64 measured 115 ms median and 213 ms p95 in one run. Neither result justified the extra scope or resource use.
- A prototype combined negotiated single-file staging with a shorter burst wait and more directory workers. Its single-edit median was 33.6 ms. The candidate keeps the existing wire protocol and 45 ms checkpoint policy.
- The next burst experiment should measure directory sync and receipt costs together with the following save. Both grew as staged-file sync became faster. For isolated saves, separately trace filesystem notification, journal prepare, prior checkpoint work and the first two edits after connection. In the instrumented candidate the receiver's median single-file history check was 0.07 ms, compared with 3.0 ms for payload sync, 3.7 ms for descriptor publication and 4.7 ms for the sender prepare commit. Removing the recovery barriers would change the durability contract.

To repeat the comparison, run the following with release binaries. Repeat with the pre-change binaries and select `off`, `sender` or `receiver` for placement controls. For diagnostics apply the timing patch in a scratch checkout, rebuild both executables and pass `--keep-fixtures`. The native session's `events` and `guest-events` logs contain `FRPERF` records with stage, count and elapsed microseconds. Keep the work directory short enough for Tomo's socket.

~~~sh
python3 benchmarks/ssh_compare.py "$MAC_BIN" "$LINUX_BIN" orb --native --disk-backed --history both --seed-runs 0 --files 3000 --iterations 60 --burst-runs 25 --work-dir "$WORK_DIR"
python3 benchmarks/ssh_compare.py "$MAC_BIN" "$LINUX_BIN" orb --native --disk-backed --skip-fileroach --tomo "$TOMO_MAC" --seed-runs 0 --files 3000 --iterations 60 --burst-runs 25 --work-dir "$WORK_DIR"
python3 benchmarks/native_workloads.py "$MAC_BIN" "$LINUX_BIN" orb --disk-backed --history both --seed-trials 0 --files 3000 --isolated-edits 20 --bursts 16 --durable-bursts --flush-bursts
~~~

## Warm edit study against Tomo 0.2.9

The published Fileroach v0.2.0 binaries and Tomo 0.2.9 started with identical 3,000-file trees on the arm64 Mac and OrbStack Btrfs VM. Each run measured arrival for 80 isolated 4 KiB appends and 30 bursts of 100 appends. Fileroach used encrypted direct TCP and Tomo used SSH. The experimental runs verified the final tree by SHA-256. A separate Fileroach-only result reached 143.8 ms burst p95, illustrating run-to-run variation. [Raw samples and build hashes](../benchmarks/results/optimization/tomo-warm-study.jsonl) · [Experiment patch](../benchmarks/experiments/tomo-warm-study.patch)

| Build or experiment | Isolated edit p95 | 100-edit burst p95 |
| --- | ---: | ---: |
| Tomo 0.2.9 | 32.8 ms | 58.0 ms |
| Fileroach v0.2.0 | 34.8 ms | 194.7 ms |
| Overlap journal writes and private staging for one replacement | 34.7 ms | 178.7 ms |
| Group warm Btrfs data sync before writing the recovery record | 37.3 ms | 166.6 ms |
| Both experiments | 32.6 ms | 172.6 ms |

A separate instrumented baseline processed all 100 replacements in one batch in each of 25 trials. Median receiver stage time was 46.8 ms to seal and sync staged files, 14.1 ms to persist the recovery record, and 16.7 ms to sync the destination directories. Raising the Linux seal worker cap from 8 to 16 lowered the median seal time to 30.9 ms for full batches. Burst arrival p95 was 149.2 ms with 8 workers and 148.4 ms with the higher cap. Tomo groups warm and cold installs behind a staging-directory sync. Its final directory sync is best-effort. Fileroach's `flush` waits for durable destination entries and recoverable evidence. [Tomo 0.2.9 source](https://github.com/jakequist/tomo/blob/v0.2.9/crates/tomo/src/fsutil.rs#L160-L184)

In the resource harness, warm grouping cut receiver CPU from 2.64 to 1.25 seconds over 25 isolated bursts. Burst arrival p95 went from 138 to 136 ms and explicit flush p95 rose from 195 to 209 ms. With a concurrent edit, flush p95 rose from 204 to 228 ms. This experiment uses a volume-wide barrier, so its tail depends on other writers.

Reproduce from the v0.2.0 tag. Use a short benchmark work directory on macOS so Tomo's Unix socket path fits. For the spike runs, apply the experiment patch with `git apply --unidiff-zero` in a scratch checkout. Build both peers, set `SPIKE_OVERLAP_SINGLE=1` or `SPIKE_GROUP_WARM=1`, and rerun with the experimental binaries. Run the resource comparison with `benchmarks/native_workloads.py --disk-backed --seed-trials 0 --files 3000 --isolated-edits 60 --bursts 25 --durable-bursts --flush-bursts`.

```sh
bench_dir=$(mktemp -d /tmp/fr.XXXXXXXX)
python3 benchmarks/ssh_compare.py "$FR_MAC" "$FR_LINUX" ubuntu@orb \
  --native --disk-backed --seed-runs 0 --files 3000 --iterations 80 --burst-runs 30 \
  --tomo "$TOMO_MAC" --work-dir "$bench_dir"
```

### Warm grouping on a dedicated ext4 filesystem

Each Mac-to-OrbStack run used a fresh ext4 image mounted as the receiver workspace. The experiment synced all staged file contents with one filesystem barrier before writing the recovery record and publishing the files. Two runs per mode each measured 45 isolated saves, 20 bursts of 100 appends, and another 20 bursts with a foreground edit. Every run verified the final tree. [Raw samples](../benchmarks/results/optimization/warm-ext4-volume.jsonl)

| 100-edit workload, p95 range across two runs | Per-file data sync | Grouped data sync |
| --- | ---: | ---: |
| File arrival | 160–173 ms | 56–122 ms |
| Explicit durable flush | 217–242 ms | 122–178 ms |

The isolated filesystem constrains the scope of the data flush. The disk underneath still serves other workloads. A separate dedicated-ext4 QEMU fixture passed six cuts for the same grouped path. The cuts covered both sides of the data barrier, the recorded intent, a partial exchange, the durable receipt before acknowledgment, and successful `flush`. Each test checked the file bytes and executable bit before restarting Fileroach. Before-record cuts preserved both versions for conflict review. Later cuts recovered through dial reversal. [Power-cut results](../benchmarks/results/optimization/warm-ext4-power-cut.jsonl)

To reproduce, apply the [Tomo warm-study patch](../benchmarks/experiments/tomo-warm-study.patch) and [warm ext4 fixture patch](../benchmarks/experiments/warm-ext4-volume.patch) to a v0.2.0 scratch checkout with `git apply --unidiff-zero`. Build both peers and run the resource harness with `--ext4-volume --seed-trials 0 --files 3000 --isolated-edits 45 --bursts 20 --durable-bursts --flush-bursts`. Set `SPIKE_GROUP_WARM=1` for the grouped runs.

For power-cut runs, apply the [warm ext4 fault fixture](../benchmarks/experiments/warm-ext4-power-cut.patch) after the Tomo warm-study patch. Build the ARM64 Linux binary with `--features fault-injection`, prepare the regular ext4 VM image, and run `tests/power_cut.py` with `--native --warm-group`.

## Receiver durability experiments

The Linux prototype syncs each staged replacement while preparing and syncing an unpublished recovery record. It publishes the recovery record only after every payload sync completes. The existing atomic exchanges, destination directory syncs, and durable receipts follow. [Prototype and power-cut fixture](../benchmarks/experiments/warm-receiver-overlap.patch) · [Raw results](../benchmarks/results/optimization/warm-receiver-overlap.jsonl)

| Workload, p95 | v0.2.0 | Receiver overlap |
| --- | ---: | ---: |
| 4 KiB edit arrival, 80 writes | 34.9 ms | 33.6 ms |
| 100-edit burst arrival, 30 bursts | 153.8 ms | 140.1 ms |
| Burst arrival, two resource runs of 25 bursts each | 147–586 ms | 156–298 ms |
| Burst to explicit `flush`, same two resource runs | 202–772 ms | 227–407 ms |

The run-to-run spread leaves the end-to-end gain unconfirmed. The prototype passed all 21 Btrfs and ext4 VM power cuts, including cuts with a synced but unpublished recovery draft. After that cut, the destination still held the original files, and both versions survived reconnect.

A separate Btrfs test wrote file bytes and checksums to one durable pack, then reflinked them to private stages and synced every resulting file. For 100 files of 14 KiB, stage preparation p95 was 185 ms with the pack and 214 ms with individually written stages. Each mode ran 24 times and verified the exact bytes and permissions. These times cover staging only. The released receiver still uses its existing persistence path. [Pack experiment](../benchmarks/experiments/durable_pack.py) · [Linux reflinks](https://man7.org/linux/man-pages/man2/ioctl_ficlonerange.2.html)

Apply the receiver patch with `git apply --unidiff-zero` in a scratch checkout based on `ad340c0`. Build the Linux peer in release mode and pass it to the warm harness above, keeping the Mac binary fixed. Use the patched power-cut fixture with a peer built with `--features fault-injection`. Run the pack experiment on a disposable Linux Btrfs target.

```sh
ssh -o BatchMode=yes -o StrictHostKeyChecking=yes ubuntu@orb python3 - \
  < benchmarks/experiments/durable_pack.py
```

## Receiver syscall profile against Tomo

A fresh untraced comparison used builds from `8b0735e` and Tomo 0.2.9 on the same 3,000-file Mac-to-OrbStack Btrfs fixture. Fileroach used encrypted direct TCP and Tomo used SSH. The harness verified the complete edited tree after 60 isolated saves and 30 bursts. [Raw measurements and profiles](../benchmarks/results/optimization/tomo-receiver-profile.jsonl)

| File arrival, p95 | Fileroach | Tomo |
| --- | ---: | ---: |
| 4 KiB append | 35.2 ms | 25.3 ms |
| 100-edit append burst | 141.8 ms | 59.6 ms |

Tomo uses FSEvents on macOS, drains queued events without waiting for a fixed collection timer, and keeps the latest pending event per path. The receiver stages the verified bytes, syncs the staging directory, renames each file, then attempts a second staging-directory sync. Its rebuildable index and scan cache are written on a separate 250 ms throttle. [Tomo watcher](https://github.com/jakequist/tomo/blob/v0.2.9/crates/tomo-watch/src/watcher.rs) · [Tomo event loop](https://github.com/jakequist/tomo/blob/v0.2.9/crates/tomo/src/session.rs#L1491-L1565) · [Tomo filesystem code](https://github.com/jakequist/tomo/blob/v0.2.9/crates/tomo/src/fsutil.rs#L166-L184)

The Linux receiver trace used the published binaries and the same workload shape. Counts below are medians across 16 complete 100-edit bursts per tool. Tracing adds overhead, so use the untraced table for latency comparisons.

| Receiver syscalls per burst | Fileroach | Tomo |
| --- | ---: | ---: |
| Staged payload file syncs | 100 | 0 |
| State or staging directory syncs | 3 | 6 |
| Destination directory syncs | 28 | 0 |
| Recovery record and receipt file syncs | 2 | 0 |

A filesystem-only QEMU probe reproduced the staging-directory sync sequence with 100 replacements from 10 to 14 KiB. After a power cut following the second staging-directory sync, Btrfs returned four incorrect files in each of three runs. Ext4 returned one incorrect file in each of three runs. With explicit per-file and directory syncs, all 600 replacements survived intact. This measures the isolated filesystem sequence. [Power-cut probe](../benchmarks/experiments/stage_directory_probe.py) · [Linux sync semantics](https://man7.org/linux/man-pages/man2/fsync.2.html)

Two short receiver experiments kept payload verification and the existing durability boundary. Bracketing control runs produced 120–134 ms arrival and 191–235 ms `flush` p95 for burst-only workloads. Preparing the receipt alongside destination directory sync measured 182 ms arrival and 276 ms `flush`. Starting Linux writeback as payloads arrived measured 133 ms arrival and 187 ms `flush`, within the variation that needs further measurement. The advisory writeback call retained the later per-file sync. [Receipt overlap patch](../benchmarks/experiments/receiver-receipt-overlap.patch) · [Writeback patch](../benchmarks/experiments/receiver-eager-writeback.patch) · [Linux writeback semantics](https://man7.org/linux/man-pages/man2/sync_file_range.2.html)

On a repeated in-place overwrite of the same 4 KiB region, Fileroach's two controls reached 29.4–30.5 ms p95. A bounded macOS kqueue watch for recently changed files reached 28.2–28.4 ms over two runs. Tomo reached 24.8 ms on the same workload. The large-burst gap remains concentrated at receiver persistence. [Hot-file watch prototype](../benchmarks/experiments/macos-hot-path-hints.patch)

For a receiver trace, run the head-to-head command with `--receiver-strace STRACE --tomo-agent TOMO_LINUX`. Both need to be Linux executables for the guest. Use strace 6.13 and the matching Tomo release. Run `python3 benchmarks/receiver_trace_summary.py RUN_DIRECTORY` on the resulting directory. The hot-file comparison adds `--hot-file --spacing-ms 25`.

To repeat the power cuts, build `stage_directory_probe.c` as a static ARM64 Linux executable. In the regular power-cut initramfs, install the executable at `/dir_barrier` and `stage_directory_probe_init.sh` at `/init`. Give `stage_directory_probe.py` the guest kernel, this initramfs, and blank Btrfs and ext4 images. The runner resets both guest disks before each cut and checks the files after remounting.

## Release candidate with recoverable creates and deletes

The release build seeds a fresh Btrfs target using one data barrier per group. The destination records the group's intent before that barrier, publishes verified files after it, and commits receipts before acknowledging. If a volume barrier takes longer than 120 ms, the peer temporarily uses per-file flushes. Ordinary edits continue to use their existing durability barriers. [Raw results](../benchmarks/results/optimization/release-blockers-performance.jsonl)

| Workload | p95 |
| --- | ---: |
| 20,000-file seed to durable ready over SSH | 7.49 s |
| Matched plain rsync seed to file visibility | 3.44 s |
| Isolated 4 KiB save, direct TCP | 27 ms |
| 100-edit burst to durable `flush`, direct TCP | 207 ms |
| Independent save arrives during a burst, direct TCP | 161 ms |

The matched cold seed ran three times per mode over SSH from the same Mac to OrbStack Btrfs. All runs verified the resulting files by SHA-256. `dee56cd` reached durable ready in 7.42 s p95, 2.16× plain rsync's file arrival time and within the 3× target. The preceding candidate measured 13.38 s on the same fixture. Two cold trials after the flush retry fix in `ee51393` yielded the 7.49 s figure and stayed within the target. The final warm sample used a 3,000-file tree, 60 isolated saves, and 25 bursts per scenario.

For a separate native TCP loopback check, two APFS roots on the Mac synchronized 150 atomic 4 KiB saves. Arrival was 47.4 ms p50 and 57.9 ms p95. The localhost targets are 10 ms p50 and 30 ms p95.

| 500 MiB transfer over 60 ms / 100 Mbps shaped SSH | Unloaded save p95 | Busy save p95 | Slowdown |
| --- | ---: | ---: | ---: |
| Upload | 139 ms | 159 ms | 1.15× |
| Download | 128 ms | 187 ms | 1.46× |

These trials used `dee56cd`. Both directions verified the artifact checksum and delivered all 48 concurrent saves before it arrived.

When a cold seed shared the Btrfs volume with a separate live root, grouping reduced seed time from 21.55 s to 13.29 s. Save p95 on the live root rose from 41 ms to 52 ms during the seed. The separate root continued to sync throughout both trials.

## Symmetric peer release candidate

Two warm trials per build used the same Mac and OrbStack Ubuntu Btrfs, with a 3,000-file tree. The baseline `543740c` has batch receipts and mirrors every checkpoint immediately. The candidate `7fe54ad` coalesces live checkpoints and proves both installed and unpublished members of a partial replacement batch. Latency p95 pools the raw samples. Each explicit flush runs after the burst appears and its file change events arrive. [Raw trials and binary hashes](../benchmarks/results/optimization/release-peer-performance.jsonl)

| Warm workload, p95 | Immediate checkpoints | Release candidate |
| --- | ---: | ---: |
| 4 KiB save arrives | 26 ms | 27 ms |
| 100-edit burst arrives | 263 ms | 182 ms |
| 100-edit burst completes an explicit flush | 341 ms | 265 ms |
| Independent save arrives during a burst | 312 ms | 150 ms |
| 420 MiB BERT upload with saves | 3.48 s | 2.69 s |
| BERT upload foreground save | 286 ms | 299 ms |
| 420 MiB BERT download with saves | 2.33 s | 2.17 s |
| BERT download foreground save | 197 ms | 182 ms |

The bulk tests verified their checksums. All 16 BERT saves per direction arrived before the artifact on each build. The candidate verified a separate 20,000-file cold seed in 12.31 s to durable ready. Peak observed memory during warm bursts moved from 20.8 to 21.0 MiB on the Mac and from 9.9 to 10.0 MiB in the VM.

### Saves during a constrained transfer

The same candidate moved a 500 MiB checkpoint through Noise over SSH with 60 ms added RTT and a 100 Mbps cap. Each trial issued 48 unrelated 4 KiB saves at 170 ms intervals, first unloaded and then during the transfer. [Raw samples and command](../benchmarks/results/optimization/release-peer-shaped.jsonl)

| Transfer | Unloaded save p95 | Busy save p95 | Slowdown | Transfer time | Progress during saves |
| --- | ---: | ---: | ---: | ---: | ---: |
| Upload | 139 ms | 179 ms | 1.28× | 50.02 s | 11.81 MiB |
| Download | 127 ms | 199 ms | 1.57× | 61.85 s | 224 KiB |

All 48 saves arrived ahead of the artifact in both directions, and both artifacts passed SHA-256 verification. Peak Fileroach RSS stayed below 17 MiB on the Mac and 9 MiB in the VM. An earlier download repeat reached 1.97×. Average artifact goodput including the editing window was 84 Mbps up and 68 Mbps down, on a shaped SSH link that independently measured about 99 Mbps in each direction. The bulk download made less progress than the upload while saves were active.

### Cold seed over SSH

Two trials per mode sent the same 20,000 generated files to empty OrbStack Btrfs destinations. Fileroach used the encrypted peer protocol through SSH, with the listener already running. Every run verified the destination SHA-256. [Raw samples and commands](../benchmarks/results/optimization/release-peer-cold-seed.jsonl)

| Mode | End of measurement | p95 |
| --- | --- | ---: |
| rsync 3.4.1 `-a` | All files visible | 2.96 s |
| rsync 3.4.1 `-a --fsync` | Command returned after receiver file flushes | 19.12 s |
| Fileroach `7fe54ad` | Shared checkpoint durable | 13.38 s |

Fileroach took 4.52× plain rsync's arrival time and remained above the 3× cold-seed target. It reached its shared checkpoint about 30% sooner than rsync with receiver file flushes completed. The two durability boundaries differ.

## Symmetric peer protocol

An M3 Max Mac sent changes to OrbStack Ubuntu 25.10 on Btrfs. The direct TCP and SSH-forwarded routes both used the new encrypted peer protocol in `6c84555`. The prior engine `aed723c` ran over SSH in the same VM earlier that night. The first two columns pool two runs each. The SSH-forwarded route has one run. All timings use p95. With two seed or bulk samples, p95 is the slower run. [Raw trials and binary hashes](../benchmarks/results/optimization/native-peer-workloads.jsonl)

| Workload | Prior SSH | Native TCP | Noise over SSH |
| --- | ---: | ---: | ---: |
| 20,000-file cold seed, durable ready | 14.88 s | 14.78 s | 11.64 s |
| 4 KiB edit arrives | 32 ms | 33 ms | 35 ms |
| 100-edit burst arrives | 176 ms | 254 ms | 152 ms |
| 100-edit burst acknowledged durably | 219 ms | 323 ms | 245 ms |
| Independent save arrives during a burst | 181 ms | 231 ms | 253 ms |
| 256 MiB artifact arrives | 2.35 s | 1.46 s | 1.79 s |

All bulk checks verified SHA-256. Median goodput was 918 Mbps over prior SSH and 1,510 Mbps over native TCP. The single Noise-over-SSH trial measured 1,199 Mbps. Peak sampled warm RSS was 32.8 MiB on the Mac and 15.0 MiB in the VM for prior SSH, and 35.4 and 16.7 MiB for native TCP. Mean Fileroach CPU per burst increased from 18.8 to 22.0 ms on the Mac and 117.5 to 180 ms in the VM. Separate SSH helper CPU is outside these process samples.

The new protocol adds a durable checkpoint commit on the responding peer before reporting shared progress. This benchmark measures the complete path, including encryption, connection setup, and checkpoint replication. The latency results do not isolate the cost of each change.

Reproduce the native run with `benchmarks/native_workloads.py` and the prior run with `benchmarks/workload_resources.py`. Pass the Mac and Linux binaries, the OrbStack SSH host, and `--files 20000 --seed-trials 1 --empty-seed --disk-backed --bursts 20 --isolated-edits 60 --durable-bursts --bulk-mib 256`. For Noise over SSH, add `--ssh-carrier` to the native runner.

The Linux 6.12 checkout reached durable ready in **59.82 s** over native TCP and **51.93 s** over prior SSH. Each route ran once from a case-sensitive APFS RAM disk and verified all 86,680 paths, including 62 symlinks. A native trial on the immediately preceding build took 46.76 s. The native samples varied by 13 s. The 420 MiB BERT checkpoint took **2.53 s upload** and **2.40 s download** at p95 over native TCP. Two runs per direction verified SHA-256 and delivered all 16 foreground edits before the model appeared. Their edit p95 was **422 ms upload** and **194 ms download**. The prior SSH BERT repeat timed out during session setup after one verified upload. [Checkout and model samples](../benchmarks/results/optimization/native-peer-real-workloads.jsonl)

### Five-tool BERT upload

The same model and Btrfs target were used in two trials per tool with rotating order. Fileroach and Syncthing used direct TCP. The other tools used SSH. Syncthing's watcher delay was 0.1 s. All ten trials verified the model's SHA-256 after visibility. Each live tool received 16 foreground saves across its two trials. OrbStack restarted during an earlier attempt. The figures below use the complete rerun. [Raw competitor samples and versions](../benchmarks/results/optimization/native-peer-bert-five-tools.jsonl)

| Tool | Model arrival p95 | Save arrival p95 | Saves ahead of model |
| --- | ---: | ---: | ---: |
| Fileroach | 2.79 s | 1,284 ms | 16/16 |
| rsync 3.4.1 | 2.51 s | One-shot copy | — |
| Tomo 0.2.9 | 5.33 s | 1,140 ms | 16/16 |
| Mutagen 0.18.1 | 2.39 s | 2,530 ms | 0/16 |
| Syncthing 2.1.6 | 3.98 s | 3,089 ms | 16/16 |

## Earlier optimization results

These runs used the arm64 Mac and OrbStack Ubuntu from the [benchmark setup](benchmarks.md#setup). The table identifies the checkpoints used for each workload. The [raw results](../benchmarks/results/optimization) include the individual samples and seed trials.

| Workload | Spec target | Measured result | Checkpoint |
| --- | --- | --- | --- |
| Sequential download, 32 MiB | At least 70% of application capacity | **76.4%**, 7.60 Mbps on a measured 9.95 Mbps reverse SSH route | `e86c008` |
| 500 MiB download with 4 KiB edits | Interactive p95 at most 2× unloaded | **1.85×**, from 133.5 to 246.9 ms. SHA-256 matched at 548.2 s. | `e86c008` |
| 20,000-file empty-destination seed | At most 3× rsync | **2.63×**, Fileroach 3.425 s and rsync 1.303 s at the median | `decaac6` |
| Startup RSS, 100,000 files | At most 100 MiB per endpoint | **86.0 MiB** Mac sampled peak, **49.1 MiB** Linux high-water mark | `9ef2303` |
| Idle RSS, 10,000 files | At most 20 MiB per endpoint | **19.81 MiB** Mac and **9.75 MiB** Linux maximum sampled RSS over 30 minutes | `45219a7` Mac, `9ef2303` Linux |
| Linux localhost 4 KiB replacement | At most 10 ms p50 and 30 ms p95 | **1.82 / 5.31 ms** p50/p95 on tmpfs. Durable p95 was 6.38 ms. | `9ef2303` |
| Linux localhost 100 / 1,000 edits | At most 500 ms / 3 s | **15 ms / 135 ms** at the median on tmpfs | `9ef2303` |
| Mac localhost 4 KiB replacement | At most 10 ms p50 and 30 ms p95 | **22.4 / 25.9 ms** p50/p95 on APFS. Durable p95 was 68.8 ms. The preceding run reached 31.0 ms arrival p95. | `a242c4e` |
| Mac localhost 100 / 1,000 edits | At most 500 ms / 3 s | **214 ms / 1.689 s** at the median on APFS | `a242c4e` |
| Regional SSH, fixed delay | At most 100 ms p95 | **72.6 ms** over 1,000 edits, down from 107.4 ms | `a242c4e` |
| Regional SSH with ±10 ms jitter per leg | At most 100 ms p95 | **86.1 ms** over 1,000 edits, down from 94.4 ms in the paired current control | Small-append experiment based on `8d95a00` |
| Distant SSH with closely spaced edits | At most 200 ms p95 | **198.3 ms** over 1,000 edits, down from 216.9 ms | `fa70b3e` |

The 500 MiB download staged 272 KiB during the 60 edits, then continued to the verified full size. Overall throughput including the editing interval was 7.65 Mbps. A 64 MiB confirmation on `9ef2303` used 180 edits, had a **1.89×** p95 ratio, and staged **1.02 MiB** during about 32 seconds of overlapping work. The scheduler permits three 48 KiB reads in flight when idle and switches to one 16 KiB read after a foreground edit. It gives edits a bounded head start and also bounds how long they can defer the next bulk read. Sustained foreground traffic reduces bulk throughput during those edits. The window stays internal and uses the existing authenticated stream.

The final seed trials were 3.390, 3.497, and 3.425 s for Fileroach and 1.303, 1.309, and 1.294 s for rsync. The identically generated 195.3 MiB tree traversed the same SSH route and each run started with an empty target. The seed path allows 256 new files and at most 4 MiB per batch. The live and replacement limit stays at 128 files. The larger seed batch trades higher bounded staging and descriptor usage for fewer round trips and directory barriers.

## Large checkout seed

The Linux 6.12 release tree contains 86,680 paths and 1.38 GiB of file content. Two runs per build alternated over SSH from a case-sensitive macOS RAM disk to fresh directories on OrbStack Ubuntu Btrfs. Every trial verified the full tree, including symlinks.

| Time to durable ready | Before (`ab9254b`) | After (`aed723c`) |
| --- | ---: | ---: |
| Individual runs | 84.87 s, 86.66 s | 51.78 s, 58.08 s |
| Median | 85.76 s | **54.93 s** |

With compatible peers, a cold seed batches files up to 1 MiB each, bringing 2,621 additional files into the batched path in this fixture. Larger files can fill the existing 4 MiB budget with fewer entries. The sender still commits its journal before authorizing installation, and the receiver still verifies and persists the files before acknowledgment. Mixed-version sessions use the original 64 KiB limit.

Durable-ready time ends once both the complete tree is visible and the client reports the root ready. To reproduce, use Python 3.11 or later to run `benchmarks/kernel_workflow.py` with the Linux release archive, the matching stable patch, `--scratch` on a case-sensitive filesystem, and `--seed-only --trials 2`. [Raw samples and binary hashes](../benchmarks/results/optimization/kernel-medium-seed.jsonl)

The warm regression check used a pre-seeded 12,000-file tree on Btrfs. Pooled p95s cover 120 isolated edits and 48 bursts per scenario per build. All four runs verified the final tree. [Warm samples and resource measurements](../benchmarks/results/optimization/warm-medium-seed.jsonl)

| Warm workload, p95 | Before | After |
| --- | ---: | ---: |
| Isolated 4 KiB edit arrives | 36 ms | 30 ms |
| 100-edit burst arrives | 256 ms | 233 ms |
| 100-edit burst acknowledged durably | 320 ms | 286 ms |
| Independent save arrives during a burst | 205 ms | 207 ms |

For unloaded bursts, mean Mac CPU was 20 ms per burst in both builds. Mean VM CPU was 120 ms before and 122 ms after. Peak Mac RSS was 25.4 and 25.5 MiB, and peak VM RSS was 11.3 MiB in both builds. These resource checks cover warm edits.

## Checkout races and adaptive download credits

The real Linux checkout exposed two behaviors that can interact during an in-place edit. An observer can see a file between truncation and rewrite, and a planned upload can become stale before its header is sent. The receiver now sees a newly empty existing file only after a 30 ms rescan. The sender prepares ordinary upload sources before sending their header and clears the failed batch's pending records only if source preparation establishes that the transfer never started. Once an upload starts, the existing durable recovery rules apply.

The deterministic tests interrupt a mixed upload of an existing file and a new file. The previous build reported two conflicts even though the receiver installed neither file. The updated build converges automatically with an unchanged receiver and preserves both versions when the receiver has an independent edit. A separate live test checks that a transient empty snapshot stays local and a persistent truncation reaches the receiver.

The download client starts with three 48 KiB credits and estimates an idle window from receive pacing. The initial adaptive build capped the window at 16 credits with a 60 ms drain budget. The tuned build caps it at 20 credits with an 80 ms budget. An edit resets the estimate and returns the client to one 16 KiB interactive credit. The current cap bounds data in flight to 960 KiB. An abrupt slowdown can lengthen the time it takes to drain requests already sent.

| Shaped OrbStack workload | Fixed window | Initial adaptive | Tuned adaptive |
| --- | ---: | ---: | ---: |
| 64 MiB checkpoint, 60 ms added RTT / 100 Mbps, download p50 | 33.39 s | 10.19 s | **7.99 s** |
| Foreground edits during that checkpoint, p95 | 415 ms | 396 ms | 418 ms |
| 32 MiB download with 24 sustained edits, same link | 19.81 s | 8.79 s | **7.96 s** |
| Sustained edit p95, same link | 141.71 ms | 142.11 ms | 150.11 ms |
| 12 MiB download with 24 sustained edits, 100 ms added RTT / 10 Mbps | 18.20 s | 18.19 s | 18.64 s |
| Sustained edit p95 on the 10 Mbps link | 233.33 ms | 235.64 ms | 253.12 ms |

The 64 MiB results use two disk-backed trials per build and eight foreground saves per trial. The sustained-edit rows use one trial per build and link against tmpfs, with edits starting after 1.2 seconds of transfer. The tuned build's loaded edit p95 was 1.77× its unloaded p95 at 100 Mbps and 1.95× at 10 Mbps. All transfers passed SHA-256 verification, and all checkpoint saves arrived ahead of the artifact. [Raw download and checkout results](../benchmarks/results/optimization/checkout-adaptive-download-v19.jsonl)

On the 60 ms / 100 Mbps disk-backed route, the pinned 420 MiB BERT checkpoint took **46.32 s at 76.1 Mbps** with the `822a5fe` release binaries. The earlier client-only tuned-window spike took 46.40 s. The initial adaptive window took 60.13 s and the fixed window took 227.62 s. Each row represents one trial and uses visibility time with subsequent SHA-256 verification. In the release trial, all eight saves issued 35 ms apart arrived before the checkpoint. Their p95 was 581 ms. The archived spike, initial adaptive and fixed-window trials recorded 590 ms, 563 ms and 617 ms, respectively. [Release binaries and raw sample](../benchmarks/results/optimization/bert-release-provenance-v19.jsonl) · [Original trained-weight benchmark](benchmarks.md#real-linux-source-checkout-and-trained-model-weights)

In the 20,000-file warm run, isolated edit p95 was 22.99 ms before and 23.33 ms after. The median 100-edit burst arrival was 46.2 ms before and 46.0 ms after. The durable p95 was 100.2 ms before and 96.4 ms after. Sampled client peak RSS for the burst was 31.4 MiB before and 31.3 MiB after. Each build ran 60 single edits and 32 bursts per scenario.

Both live Linux 6.12-to-6.12.12 replays verified all paths, passed the peer self-tests, and verified the release archive. The first recovered automatically after detecting another source change before upload. The two seeds took 112.60 s and 103.05 s, and the switch plus remote tests took 27.96 s and 18.67 s. All 24 edits arrived ahead of the archive. The slowest edit was 165 ms in the first run and 846 ms in the second, so this workload still has substantial tail variation. [Original kernel trials](benchmarks.md#real-linux-source-checkout-and-trained-model-weights)

Running the existing directory flush workers on the Linux agent reduced median Btrfs seed ready time from 8.16 s to 7.48 s on a 12,000-file fixture. The two samples per build overlapped across the 6.34–9.12 s range, making the seed improvement inconclusive. The spike preserved every directory durability barrier.

The new interrupted-download checks kill the transport after at least 2 MiB has reached private staging. The final path stays absent until recovery. A normal retry verifies the full file, and an independent local edit is preserved as a conflict. The Rust suite, protocol validation, OrbStack VM and container suites, both mixed-version downloads, and all eight ext4 guest power cuts passed.

### Disk-backed Linux seed profile

An instrumented `c3edacd` build seeded the same 86,680-path Linux source tree to Btrfs in 99.24 s and verified the entire tree. The source scanner spent 4.08 s doing work and 41.08 s waiting for room in the bounded batch queue. The fast seed path took 45.69 s, including overlapping sender journal commits and receiver work. [Instrumented sample and binary hashes](../benchmarks/results/optimization/kernel-seed-profile-v01.jsonl)

| Timed receiver phase | Sample count | Total wall time within phase |
| --- | ---: | ---: |
| Batch seal, including per-file persistence | 329 | 21.13 s |
| Generation records | 3,063 | 9.92 s |
| Single-file seal, including persistence | 2,721 | 7.28 s |
| Batch directory persistence | 329 | 4.72 s |
| Private staging reads, including sender and SSH waits | 3,039 | 4.24 s |
| Private staging work outside reads | 3,039 | 2.81 s |

These timings cover instrumented intervals. Client and receiver work can overlap, and the table leaves time outside its measured phases. Batch sealing was the largest measured receiver phase, while the source walker mostly waited for the transfer queue. To reproduce the diagnostic, apply the [profile patch](../benchmarks/experiments/kernel-seed-profile.patch) to `c3edacd` with `git apply --unidiff-zero`, build both endpoints, and add `--seed-profile --trials 1` to the kernel harness. The profile extracts and validates the published source archive directly. The [production checkout benchmark](benchmarks.md#real-linux-source-checkout-and-trained-model-weights) separately exercises Git switching and remote builds.

The next experiment raised the Linux worker cap from eight to 16 for new-file batches that use per-file persistence. It used a 12,000-file Btrfs fixture, with two trials per build and workload, reversing order between the trials. Every run verified the fixture checksum. [Worker experiment patch](../benchmarks/experiments/linux-seed-workers.patch) · [Worker experiment samples](../benchmarks/results/optimization/linux-seed-workers-v01.jsonl)

| Workload | Eight-worker cap | 16-worker cap |
| --- | ---: | ---: |
| Empty seed durable ready p50 | 7.76 s | 6.20 s |
| Empty seed guest CPU p50 | 7.08 s | 11.52 s |
| Empty seed peak guest RSS | 10.9 MiB | 11.8 MiB |
| Seed with foreground edit, durable ready p50 | 6.90 s | 5.72 s |
| Foreground edit during seed p50 | 247 ms | 109 ms |
| Warm isolated edit p95 | 31.5 ms | 31.5 ms |
| Warm durable burst p95 | 187 ms | 314 ms |

The larger worker pool cut median empty-seed time by 20% and used 63% more guest CPU. The warm tail spread comes from 24 bursts per build. The patch only targets fresh-file batches, and the worker variant remains a benchmark experiment. Both builds delivered both foreground probes before ready. To repeat the test, apply the worker patch to `c3edacd`, rebuild the Linux agent, and run `benchmarks/workload_resources.py` with `--disk-backed --files 12000 --seed-trials 1` for each build in alternating order. Use `--empty-seed --skip-warm` for the empty fixture, or `--isolated-edits 32 --bursts 12 --durable-bursts` for the loaded seed and warm runs.

### Review follow-up on crash recovery

Nine abrupt shutdown cases passed on `c6f04a1`. The runner terminates QEMU and remounts the two ext4 images on the next boot. It checks the files after filesystem replay and before starting Fileroach. QEMU uses host writeback caching, so the tested failure is guest loss with a surviving host and backing storage. The checks cover file bytes and executable bits. The partial replacement allows the old or new first file and requires the old second file. The journal rollover case checks the published seed window on disk.

The ninth case terminates the guest after a streamed download has been durably installed locally and before its generation update and journal completion. The installed bytes and executable bit survived. An ordinary `sync --once` then exited successfully, verified the same contents again, and left no staged download. A separate process-fault case stops a receiver after privately renaming a replacement payload and before publishing its recovery record. Reopening removes the orphan, preserves the old destination, and preserves the existing unresolved-conflict behavior for that interrupted authorized upload. [Raw fault checks](../benchmarks/results/optimization/review-durability-v19.jsonl)

The production resource-limit build `c3edacd` passed all nine guest shutdown cases again. Its OrbStack throttled download took 25.09 s while the default flush waited for the durable barrier. The one-second explicit timeout returned earlier, and the completed destination matched the SHA-256 digest. [Resource-limit validation](../benchmarks/results/optimization/session-resource-validation-v01.jsonl)

## Append work inside the endpoints

For 100 × 2 KiB appends to a 50 MiB file on Btrfs, the source's existing scan now verifies the old prefix while computing the new digest. Source system-call read volume fell from 10.51 GB to 5.25 GB and source CPU fell from 22.88 s to 11.72 s. Reflink staging cut receiver storage-accounted writes from 5.30 GB to 54.81 MB. The SHA-256-verified workload fell from 62.53 s to 49.58 s, and durable p95 fell from about 686 ms to 562 ms. Receiver CPU remained about 46 s, with 20.96 GB read through system calls. Verified staging, comparison with the previous version, and validation after exchange keep those reads on the path. Filesystems without reflinks use an ordinary copy.

The live path now uses verified prefixes for files with an existing basis of at least 8 KiB. A single 4 KiB append to a 10 KiB file reduced measured client-to-agent protocol bytes from **14,768 to 4,560**, including identical session setup. In the regional jitter comparison, p50 fell from 77.2 to 67.1 ms and p95 fell from 94.4 to 86.1 ms. The receiver reads and verifies the existing prefix before installing the complete file. A fresh `--once` process can send the whole small file when it lacks a previous in-memory snapshot.

## macOS experiments and resource tradeoffs

The directory kqueue hint accelerates isolated atomic saves in a bounded set of leaf directories. The queue provides directory names, so scanning a hinted directory costs more than handling an exact FSEvents path. The first version reached 25.3 / 31.0 ms p50/p95 for an isolated edit and took 1.12 s for a 100-file burst. Using exact FSEvents paths during bursts brought the 100-file median back to about 593 ms. An experimental overlap of staged-file sync and the recovery descriptor on APFS reached 24.3 / 60.6 ms p50/p95 and 166.8 ms durable p95. The overlap remains an [experiment](../benchmarks/experiments/parallel-apfs-stage.patch), based on `fa70b3e`.

A 400-save diagnostic on `decaac6` kept the directory hints and disabled the file and journal durability barriers. It reached **3.4 ms p50 / 20.9 ms p95**. The previous diagnostic without directory hints took 15.6 ms p50. This isolates durability work as a major contributor to the current APFS median. The [diagnostic patch](../benchmarks/experiments/apfs-fast-floor.patch) removes the durable acknowledgment guarantee and is for synthetic fixtures.

The [APFS burst profile](../benchmarks/results/optimization/apfs-burst-stages.jsonl) found about 177 ms median in file staging and 176 ms in persistence after exchanging files for batches of 40 or more files, with 128 files at the median. Fileroach now uses up to 16 staging workers and eight independent directory barriers on macOS. Each required directory barrier finishes before recovery payloads are removed or the batch is acknowledged. Two process-kill tests around this boundary verified replay after restart.

On APFS, Fileroach sends staged replacement data to the device and uses the recovery descriptor's full flush for those staged files. The descriptor and stages occupy the same directory and the full flush finishes before any replacement becomes visible. Creating a file keeps its individual full flush. The combined [device-flush diagnostic](../benchmarks/experiments/apfs-device-flush.patch) also changed how metadata files flush, reaching 14.7 ms median and 1.569 s for 1,000 edits. The shipped implementation groups the replacement data and keeps the recovery descriptor write sequence. [Apple storage synchronization](https://developer.apple.com/videos/play/wwdc2019/419/?time=746)

Manifest paging lowered the control-frame ceiling from 64 to 8 MiB. Reusing scan digests then reduced the sampled 100,000-file startup peak from 123.6 to 98.2 MiB on the Mac. Merging the already sorted indexes and collecting journal updates in a flat buffer brought it to 86.7 MiB. In the 365-second idle diagnostic, the same Mac build started at 19.5 MiB and rose to 20.9 MiB after a verification sweep. It used 0.011% of one logical core across the run. The guest used 0.005% of one logical core. This diagnostic covers one Mac verification sweep. The earlier 30-minute CPU result remains in the [benchmark report](benchmarks.md#idle-resources).

The subsequent sweep implementation retains unchanged manifest entries and allocates an install patch for changed paths. In three short prototype runs with verification accelerated to 15 seconds, Mac RSS changed by −0.02 to +0.28 MiB across the run. The rebuilt-manifest runs grew by 1.39 to 1.41 MiB. Two of the three sparse runs started above the 20 MiB target. The [prototype patch](../benchmarks/experiments/sparse-verification.patch) applies to `decaac6`. Change `VERIFY_INTERVAL` in `src/observer.rs` to 15 seconds in both scratch builds to reproduce the comparison.

In the full 30-minute run of `9ef2303`, Mac RSS ranged from 20.28 to 20.48 MiB and Linux RSS held at 9.85 MiB. Each endpoint used 0.0094% of one logical core. The compact cache stores file sizes once in the manifest and uses boxed path strings. It finished a second 30-minute run at **19.81 MiB** on macOS, with samples ranging from 19.47 to 19.81 MiB. Memory reached a plateau after the second verification sweep and stayed there through the final sample. The Mac and Linux endpoints used **0.0106% / 0.0100%** of one logical core, respectively. The local journal used about **421 bytes per ordinary file** in this 10,000-file fixture.

The implementation continues to follow the [WireGuard-inspired design audit](performance-followup.md#wireguard-inspired-philosophy). Fileroach chooses batch sizes, watcher fallbacks, download credits, and filesystem copy mechanisms internally. Users keep the same command and compose it with the existing authenticated transports. The added state is bounded by the size of the observed workspace, the frame and batch limits, and the fixed bulk window. The append path still verifies the previous digest and the complete reconstructed contents.

## Rapid directory replacement

Moving a directory out of the workspace and immediately moving its replacement in can briefly make the subtree disappear. The Ubuntu stress test reproduced the timeout during that gap. The original build took 7.24 s median across 16 observed replacements of a 260-file subtree. The fix confirms an absent directory after a 30 ms grace period. The new build completed 100 replacements at **190 ms median and 224 ms maximum**, with no observed subtree deletions. The OrbStack VM and container suites now include an intentional gap and check that the subtree stays present.

## Seed and burst resource baseline

Protocol 17 at `a242c4e`, from the arm64 Mac to the OrbStack Ubuntu VM over unshaped SSH. The seed fixture contains 20,000 files and 195.3 MiB. In each of ten loaded seeds, the Mac issues an atomic 4 KiB replacement to an already shared file after the first seed file is visible on the peer. The warm session runs 100 isolated 4 KiB replacements, 60 bursts of 100 appends, and 60 bursts with an unrelated 4 KiB replacement issued shortly after the burst starts. The harness observed overlap in all 60 loaded bursts and verified the final tree digest for every session. [Raw results](../benchmarks/results/optimization/workload-resource-baseline.jsonl)

| Workload | Completion p50 | Unrelated edit latency | Mac / VM CPU per workload | Mac / VM peak RSS |
| --- | ---: | ---: | ---: | ---: |
| Seed | 3.436 s to ready | — | 1.51 / 1.62 CPU s | 47.95 / 12.27 MiB |
| Seed with an edit | 3.399 s to ready | 2.312 s p50, 2.383 s max | 1.51 / 1.64 CPU s | 47.25 / 12.29 MiB |
| Isolated edit | 20.7 ms arrival | 24.9 ms p95 | 2.1 / 1.0 CPU ms | 27.64 / 14.36 MiB |
| 100-edit burst | 87.1 ms arrival | — | 21.0 / 39.3 CPU ms | 30.56 / 14.76 MiB |
| 100-edit burst with an edit | 86.6 ms arrival | 69.4 ms p95 | 21.3 / 38.8 CPU ms | 30.56 / 14.76 MiB |

Ready is the client event sampled alongside Mac RSS. The warm measurements use time to peer visibility. CPU columns use medians for seeds and phase averages per edit or burst for warm runs. RSS and CPU cover the Fileroach processes. The Mac peak is sampled about every 25 ms, and the VM peak uses the kernel RSS high-water mark reset before each warm phase. Guest syscall I/O counts include protocol and file traffic. Small differences between the paired workload times should be read in the context of the trial samples.

## Seed pipelining and edits during seeding

The protocol 18 seed path permits one batch of new files to stage while the previous batch installs. Each batch holds up to 256 files and 4 MiB of content. The receiver installs and acknowledges each batch in order. On reconnect, Fileroach reconciles any operation whose acknowledgment was lost against both endpoints' actual contents.

| Build | 20k seed ready p50 | Shared edit during seed p50 | Mac / VM CPU per unloaded seed | Mac / VM peak RSS during unloaded seeds |
| --- | ---: | ---: | ---: | ---: |
| Protocol 17 baseline | 3.436 s | 2,312 ms | 1.51 / 1.62 s | 47.95 / 12.27 MiB |
| Protocol 18 pipeline, `6cf6b44` | 3.326 s | 2,139 ms | 1.62 / 1.66 s | 48.27 / 14.04 MiB |
| Pipeline with shared-file priority, `7c040fa` | 3.298 s | 36.4 ms | 1.55 / 1.67 s | 48.30 / 13.71 MiB |
| Protocol 18 release, `1bec76e` | 3.253 s | 36.8 ms | 1.51 / 1.68 s | 48.42 / 13.97 MiB |

The table uses ten unloaded and ten loaded seeds per build. The probe replaces an already shared file after the first new file reaches the VM. In the release run, all ten probes reached the VM during seeding, with a maximum wait of 88.3 ms. Each checkpoint can send up to 16 small replacements to files that already agreed on both endpoints. Replacements still check the destination and are acknowledged durably. The checkpoint follows the active pair, so a slow connection can increase the wait. [Pipeline samples](../benchmarks/results/optimization/workload-seed-pipeline.jsonl), [shared-file priority samples](../benchmarks/results/optimization/workload-seed-foreground.jsonl), [release samples](../benchmarks/results/optimization/workload-v18.jsonl)

With 100 ms added RTT, a 100 Mbps cap and 2,048 files, the median seed ready time went from 3.204 to 2.724 s. The median probe wait went from 2,575 to 330 ms. Each build ran five unloaded and five loaded trials. An 8 MiB upload over the same proxy achieved 80.9 Mbps including SSH setup. The shaper sizes its packet queue for the configured bandwidth and delay. [Shaped seed samples](../benchmarks/results/optimization/seed-shaped-v17-v18.jsonl)

## macOS burst collection

The baseline trace recorded two upload rounds for each of 60 bursts. In 57 trials the first round held 17 files. The median journal preparation and finalization costs were 6.0 and 17.7 ms per round, respectively. Fileroach now gives a live change set of 8 to 127 files an 8 ms window to pick up more watcher events before planning the upload. A single edit still takes the immediate path. An active streamed bulk transfer skips the window. [Upload round profile](../benchmarks/results/optimization/burst-upload-round-profile.jsonl)

In the instrumented sweep, the 8 ms window gave the best burst median of 52.0 ms. The 12 and 20 ms windows took 57.2 and 68.8 ms, respectively. The 20 ms window more often picked up the unrelated edit sent during the burst, with more latency for the burst itself. [Collection window sweep](../benchmarks/results/optimization/burst-settle-sweep.jsonl)

| SSH workload | Protocol 17 baseline | Protocol 18 release |
| --- | ---: | ---: |
| Isolated edit p95 | 24.9 ms | 24.8 ms |
| 100-edit burst p50 / p95 | 87.1 / 95.3 ms | 58.3 / 89.6 ms |
| 100-edit burst with an unrelated edit, p50 / p95 | 86.6 / 93.8 ms | 66.1 / 103.3 ms |
| Unrelated edit during the burst, p95 | 69.4 ms | 83.8 ms |
| Mac / VM CPU per unloaded burst | 21.0 / 39.3 ms | 18.7 / 32.8 ms |
| Mac / VM peak RSS for unloaded bursts | 30.56 / 14.76 MiB | 31.19 / 14.68 MiB |

The release run used 100 isolated atomic saves, 60 append bursts and 60 bursts with an unrelated atomic save. All final checksums matched. [Release samples](../benchmarks/results/optimization/workload-v18.jsonl)

## Local APFS and startup checks

In a back-to-back localhost APFS run with 200 atomic saves per build, protocol 17 measured 19.5 / 22.0 ms arrival p50/p95 and protocol 18 measured 19.9 / 22.1 ms. Durable p95 was 61.8 and 62.4 ms, respectively. The release meets the 30 ms arrival p95 target in this pair and exceeds the 10 ms median target. An earlier 150-save release run measured 49.6 ms arrival p95 and 174.8 ms durable p95. In that session, 100 and 1,000 atomic replacements took 145.6 ms and 1.565 s at the median. [Local APFS samples](../benchmarks/results/optimization/local-apfs-v18.jsonl)

On a pre-seeded 100,000-file tree, protocol 18 used 80.9 MiB peak sampled RSS on the Mac and 47.1 MiB peak RSS in the VM. A fresh 100,000-file seed used 156.1 MiB on the Mac and 36.5 MiB in the VM. Protocol 17 measured 156.0 and 34.6 MiB on the same fresh seed. The Mac exceeds the 100 MiB target during the cold seed. Each build ran one unloaded seed and one seed with an edit. [Startup and cold-seed samples](../benchmarks/results/optimization/scale-v18.jsonl)

## Follow-up latency spikes

The experiments used protocol 18 and the same Mac and OrbStack Ubuntu endpoints. Each run verified the fixture contents. The seed trials used a verified empty target to exercise the incremental scan path. The live tests used a 20,000-file pre-seeded workspace and a separate atomic edit for the responsiveness probe.

| Warm experiment | Path | Burst p50 | Unrelated edit p95 | VM CPU per unloaded burst |
| --- | --- | ---: | ---: | ---: |
| Matched control | Unshaped SSH | 51.8 ms | 76.4 ms | 27.7 ms |
| Parallel replacements | Unshaped SSH | 51.5 ms | 73.5 ms | 34.7 ms |
| Fixed window, first matched control | Unshaped SSH | 51.9 ms | 75.5 ms | 28.3 ms |
| Adaptive watcher window | Unshaped SSH | 79.7 ms | 104.2 ms | 35.3 ms |
| Adaptive watcher window, repeat | Unshaped SSH | 83.9 ms | 75.3 ms | — |
| Verified batched append suffixes | Unshaped SSH | 50.5 ms | 75.7 ms | 28.7 ms |
| Matched control | 30 ms added RTT, 12 Mbps cap | 1,071 ms | 1,146 ms | 192.5 ms |
| Verified batched append suffixes | 30 ms added RTT, 12 Mbps cap | 375 ms | 435 ms | 104.2 ms |

The first parallel trial moved the median from 51.9 to 49.6 ms. The repeat moved it from 51.8 to 51.5 ms, with about 25% more VM CPU. The adaptive window repeatedly rescanned intermediate watcher deliveries. The append prototype reconstructs and verifies the full file on the receiver. The final prototype refreshes its bounded prefix-proof cache per round and omitted 131 MiB of file payload across the 120 unshaped bursts. The first implementation reused the existing eviction order and omitted just 13.4 MiB. Unshaped cases used 60 trials of each burst workload and shaped cases used 12. The shaped transport measured 11.6 Mbps over a separate 4 MiB upload. [Raw samples](../benchmarks/results/optimization/latency-spikes.jsonl)

| Empty-target seed experiment | Target | First file p50 | Ready p50 |
| --- | --- | ---: | ---: |
| Matched control | tmpfs | 1.09 s | 3.27 s |
| Incremental walk and send | tmpfs | 0.14 s | 2.86 s |
| Grouped file-data flush | tmpfs | 1.09 s | 3.25 s |
| Matched control | RAM-backed loop ext4 | 1.14 s | 3.64 s |
| Grouped file-data flush | RAM-backed loop ext4 | 1.10 s | 3.37 s |
| Matched control | Disk-backed loop ext4 | 1.85 s | 15.75 s |
| Grouped file-data flush | Disk-backed loop ext4 | 1.84 s | 5.22 s |
| Incremental walk and grouped flush | Disk-backed loop ext4 | 0.19 s | 4.32 s |

The incremental prototype sends files in bounded chunks while the source walk continues. It still records pending operations before their bytes go out and advances the journal after acknowledgments. Peak Mac RSS across the tmpfs trials went from 46.6 to 41.3 MiB. Grouped persistence used Linux `syncfs` for staged file data on a disposable mount and the existing destination directory persistence before acknowledgment. The RAM-backed and tmpfs rows use five trials per case. The disk-backed rows alternate three trials per case on an ext4 image stored on the VM's Btrfs volume. [Linux syncfs scope](https://man7.org/linux/man-pages/man2/sync.2.html)

In one 100,000-file empty-target trial per build, the incremental walk moved the first file from 6.12 to 0.15 s and lowered Mac peak sampled RSS from 155 to 121 MiB. Total ready time was 16.92 s for the control and 17.01 s for the incremental walk. The Mac still exceeds the 100 MiB target.

With incremental seeding and batched suffixes enabled, the separate head-to-head harness measured 2.224 s median seed arrival and 51.5 ms median burst arrival. It ran three seeds, 80 individual appends, and 20 bursts. The recorded Tomo results from that harness were 1.655 s and 25.1 ms, respectively. Seed arrival is the time when the monitor sees the complete tree. The seed resource table measures Fileroach's ready event.

Tomo 0.2.9 drains queued watcher events without blocking, combines up to 24 outgoing frames, and bounds receiver installs at 4 MiB, 1,024 files, or 100 ms. It uses BLAKE3 to check received contents and installs staged files with a group directory flush and atomic renames. Its source states that the file-data flush relies on ext4 ordered mode. The CLI can report an apply when staging succeeds. The benchmark polls the target filesystem for actual arrival. [Tomo session](https://github.com/jakequist/tomo/blob/v0.2.9/crates/tomo/src/session.rs) · [Tomo install code](https://github.com/jakequist/tomo/blob/v0.2.9/crates/tomo/src/fsutil.rs#L140-L186) · [Tomo staging checks](https://github.com/jakequist/tomo/blob/v0.2.9/crates/tomo/src/apply.rs#L329-L360)

The ext4 checks killed Fileroach before and after the grouped barrier, after the files became visible, and after the early sender prepared its journal. They also injected an independent peer edit between the parallel precheck and swap, and supplied a bad suffix in an append batch. Fileroach recovered the stage state and preserved the independent edit. OrbStack Docker verified a 640-file seed and a 100-edit append burst with the prototype modes enabled. The durability evidence covers process loss while the kernel and storage device stay up.

The [experiment patch](../benchmarks/experiments/latency-spikes.patch) applies at `c48e5ed` using `git apply --unidiff-zero`. The patched workload harness accepts `--empty-seed`, `--guest-spike`, and `--guest-base`. Set the client's `BENTO_SPIKE` to `early`, `adaptive`, or `append`. Pass `parallel` or `group-sync` using `--guest-spike` against the patched receiver. Use a disposable mount for `group-sync` so the flush covers the fixture filesystem. The [ext4 process checks](../benchmarks/experiments/latency-spike-faults.py) take a fault-injection Linux binary. The [container check](../benchmarks/experiments/latency-spike-container.py) takes the host and guest release binaries.

## Durable protocol 19

| Change | Matched control | Candidate |
| --- | ---: | ---: |
| Direct recovery names, 100-edit arrival p50 | 53.0 ms | 52.3 ms |
| Staging during journal commit, 100-edit arrival p50 | 51.5 ms | 39.2 ms |
| Final build, 100-edit arrival p50 in durable-event harness | 66.5 ms | 53.8 ms |
| Final build, 100-edit durable completion p50 / p95 | 85.6 / 132.8 ms | 72.0 / 113.1 ms |
| Rolling 20k empty-target seed, first file p50 | 1.10 s | 0.14 s |
| Rolling 20k empty-target seed, ready p50 | 3.28 s | 2.84 s |
| Grouped data persistence, disk-backed ext4 20k seed ready p50 | 25.42 s | 4.67 s |

The per-change controls come from the preceding checkpoints. The durable-event harness compares the final build with protocol 18 across 60 bursts per scenario. It times guest visibility and the client's durable change events independently. The disk-backed comparison used the same Mac client, mounted a freshly formatted loop image as the destination filesystem root, and compared the receiver before and after the grouped data flush. Each branch of the disk-backed comparison used three seeds. The 100k tmpfs check used one seed per build and went from 156.2 to 124.5 MiB Mac peak RSS and from 16.23 to 16.61 s ready time. The standard SSH harness measured 2.233 s median 20k arrival and 48.8 ms median 100-edit arrival with the final build, using three seeds, 100 single edits, and 25 bursts.

The fault tests cover both sides of the pending-journal commit, premature and malformed install frames, an aborted private stage and successful retry, descriptor persistence, an interrupted swap, directory sync, lost acknowledgments, journal rollover, and a file created independently after the peer reported an empty tree. A double-edit case preserves both displaced and live peer versions during rollback. The tests ran on macOS and OrbStack Ubuntu. The complete sync suite ran against the VM and an OrbStack Docker container.

The power-cut harness kills a disposable QEMU guest and checks the mounted ext4 files before starting Fileroach on the next boot. It covers unauthorized staging, partial replacement, successful flush, grouped data persistence before publication, an acknowledged seed across two batches, and a committed journal rollover between seed windows. The checks cover file bytes and executable bits. The guest uses two disk-backed ext4 images, so the peer can be placed at its own filesystem root. Host storage, hardware, and APFS power-loss behavior are outside this guest test. [Durability samples](../benchmarks/results/optimization/durable-protocol-19.jsonl)

## ARM hashing and buffered uploads

The `9f7418a` build enabled the ARM SHA-256 backend and writes each upload through a 64 KiB buffer. The backend uses hardware instructions when the CPU supports them and preserves the existing hashes. The buffer is allocated per upload and is flushed at the existing batch boundary. Protocol 19 retains its journal, install authorization, digest checks, filesystem persistence and acknowledgment boundaries.

| Same Mac and OrbStack VM | Control | ARM SHA-256 | ARM SHA-256 and upload buffer |
| --- | ---: | ---: | ---: |
| Empty 20k seed, ready p50 | 2.883 s | 2.311 s | 2.091 s |
| Empty seed, Mac / VM CPU p50 | 1.63 / 1.35 s | 1.32 / 0.63 s | 1.33 / 0.61 s |
| Empty seed, maximum Mac / VM sampled RSS | 39.86 / 13.64 MiB | 40.86 / 13.76 MiB | 41.03 / 13.74 MiB |
| 100-edit peer arrival p50 / p95 | 46.8 / 58.1 ms | 43.4 / 85.7 ms | 43.0 / 50.1 ms |
| 100-edit durable completion p50 / p95 | 63.7 / 77.2 ms | 61.3 / 109.0 ms | 59.1 / 67.8 ms |
| Unrelated edit during a burst, p95 | 66.2 ms | 65.2 ms | 61.8 ms |

Each build ran five empty seeds, 60 isolated edits, and 35 bursts with and without a foreground edit. The hash backend alone used less CPU and had a higher burst p95 in this run. The combined build reduced seed ready time by 27% and cut guest CPU by 55%, with 1.17 MiB more peak sampled Mac RSS. Burst p95 estimates describe these 35-trial runs. [Raw resource and durability measurements](../benchmarks/results/optimization/arm-upload-v19.jsonl)

The combined build passed the Rust test suite, stdio validation and interrupted-transfer checks, the OrbStack VM and Docker suites, 26 fault-boundary cases on each of macOS and Linux, and six abrupt QEMU ext4 power cuts. The checks verified recovery before publication, after publication and before acknowledgment, and across a seed journal rollover.

## Overlapping the seed journal with private staging

Fileroach `5fad948` starts sending the first batch of an empty-target seed pair while the sender commits the journal. The receiver keeps those files private until an explicit install frame arrives. Older protocol 19 agents use the original ordered seed pair. The change keeps the two-batch limit, file digest verification, no-overwrite publication and durable acknowledgment order.

| Mac to OrbStack tmpfs | Control | Private staging during commit |
| --- | ---: | ---: |
| 20k empty seed, first file p50 | 119 ms | 110 ms |
| 20k empty seed, ready p50 | 2.156 s | 1.673 s |
| Host / guest CPU median | 1.42 / 0.60 CPU s | 1.43 / 0.58 CPU s |
| Host / guest peak RSS across five trials | 40.84 / 13.65 MiB | 40.92 / 13.54 MiB |

The candidate cut ready time by 22% across five trials per build. The initial control profile recorded 40 journal windows with 360 ms summed journal time and 1.528 s summed upload and acknowledgment time. The receiver spent 25 ms total publishing the staged files. The receive measurements include time waiting for the sender and may overlap other work, so their sum does not assign a wall-time cost to any one endpoint. [Profiles and resource samples](../benchmarks/results/optimization/staged-seed-v19.jsonl)

The build passed Cargo tests, the macOS process-fault suite, the OrbStack VM and Docker suites, malformed install-frame checks, and seven real ext4 guest power cuts. The new power-cut case ends the sender after staging and before authorization, then checks the disk before Fileroach restarts. A mixed-version live seed and flush verified 600 files in each direction.

### Burst and next steps

On the 25-burst trace of the control, the median client refresh including the coalescing window took 14.4 ms. The transfer and acknowledgment took 19.8 ms, and the client's final persistence took 19.6 ms. Receiver staging from the incoming stream took 7.9 ms at the median, and receiver descriptor persistence took 2.5 ms. These are overlapping stage timings. [Raw stage timings](../benchmarks/results/optimization/staged-seed-v19.jsonl)

| macOS burst coalescing experiment | Existing 8 ms | 4 ms |
| --- | ---: | ---: |
| 100-edit arrival p50 / p95 | 43.6 / 72.0 ms | 69.4 / 77.2 ms |
| 100-edit durable completion p50 / p95 | 64.3 / 96.2 ms | 92.5 / 99.7 ms |
| Unrelated edit during a burst, p95 | 63.8 ms | 61.7 ms |

Each configuration ran 50 bursts alone and 50 with an unrelated edit. The 8 ms window remains the default. [Raw burst samples](../benchmarks/results/optimization/staged-seed-v19.jsonl)

The next seed experiment is bounded source read-ahead to reduce the time the receiver waits for payloads. It needs to revalidate source identity before sending buffered bytes and measure peak RSS on the 100,000-file fixture. The next burst experiment is to start private staging for the first watcher delivery while the remaining notifications arrive, then authorize one durable batch. A superseded path needs fresh validation and replacement of its private stage. The existing batched-suffix prototype showed its largest gains on constrained links. [Append experiments](#follow-up-latency-spikes)

## Reproduce

Build matching host and guest binaries from the checkpoint for the measurement. Apply any diagnostic patch with `git apply --unidiff-zero` in a scratch checkout at its recorded checkpoint. Apply the [upload round profile patch](../benchmarks/experiments/upload-round-profile.patch) at `6cf6b44` for the command with `BENTO_TRACE_RESULTS`. The examples use the OrbStack Ubuntu SSH name. Use an equivalent rsync executable on each endpoint and collect the seed comparison on the same route. Use `--replace --ack` for both save-to-arrival and durable latency.

Apply the [seed and burst profile patch](../benchmarks/experiments/seed-burst-profile.patch) at `e3e2f3e` with `git apply --unidiff-zero`. Run the SSH comparison with `--keep-fixtures --seed-runs 1 --iterations 12 --burst-runs 25` and read the `gap` lines in the seed and warm logs. Reproduce the shorter coalescing experiment by changing `BURST_SETTLE` in `src/lib.rs` to 4 ms in the client build.

```sh
python3 benchmarks/link_capacity.py ubuntu@orb --download --mebibytes 32
python3 benchmarks/fairness.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --download --edits 0 --mebibytes 32
python3 benchmarks/fairness.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --download --mebibytes 500
python3 benchmarks/idle.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --files 100000 --seconds 5
python3 benchmarks/workload_resources.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --files 100000 --seed-trials 1 --skip-warm
python3 benchmarks/idle.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --files 10000 --seconds 365
python3 benchmarks/idle.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --files 10000 --seconds 1800
python3 benchmarks/workload_resources.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --seed-trials 10 --bursts 60 --isolated-edits 100
python3 benchmarks/workload_resources.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --seed-trials 0 --bursts 60 --durable-bursts
python3 benchmarks/workload_resources.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --seed-trials 5 --empty-seed --durable-bursts --bursts 35 --isolated-edits 60
python3 benchmarks/workload_resources.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --empty-seed --skip-warm --ext4-volume --seed-trials 3
python3 benchmarks/link_capacity.py ubuntu@orb --mebibytes 8 --rtt-ms 100 --mbps 100
python3 benchmarks/workload_resources.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --seed-trials 5 --files 2048 --skip-warm --rtt-ms 100 --mbps 100
BENTO_TRACE_RESULTS=/tmp/fileroach-upload-rounds.log python3 benchmarks/workload_resources.py PROFILED_HOST LINUX_FILEROACH ubuntu@orb --seed-trials 0 --bursts 30 --isolated-edits 12
python3 benchmarks/local_latency.py HOST_FILEROACH --replace --ack
python3 benchmarks/ssh_compare.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --work-dir benchmark-results --seed-runs 0 --rtt-ms 50 --mbps 100 --jitter-ms 10
python3 benchmarks/ssh_compare.py HOST_FILEROACH LINUX_FILEROACH ubuntu@orb --work-dir benchmark-results --seed-runs 0 --rtt-ms 150 --mbps 50
python3 benchmarks/live_io.py LINUX_FILEROACH --appends-only
```

The disk-backed seed benchmark requires `mkfs.ext4` and passwordless `sudo` for loop mounting on the disposable guest. The runner creates and removes its own sparse ext4 image.

For process fault checks, build with `cargo build --locked --features fault-injection` and run `python3 tests/fault_boundaries.py target/debug/fileroach`. For guest power cuts, use a Linux ARM64 fault-injection build in a disposable QEMU guest. The [fixture builder](../tests/prepare_power_cut.sh) uses the OrbStack Docker context by default and supplies the kernel, initramfs, and blank ext4 image. The [runner](../tests/power_cut.py) boots the guest from copies of the supplied image.

```sh
fixtures=$(sh tests/prepare_power_cut.sh LINUX_ARM64_FAULT_BINARY)
python3 tests/power_cut.py "$fixtures/kernel" "$fixtures/initrd.gz" "$fixtures/template.ext4"
```
