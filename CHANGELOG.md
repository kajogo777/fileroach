# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.9.1](https://github.com/kajogo777/fileroach/compare/v0.9.0...v0.9.1) - 2026-12-27

### Other

- share APFS device flushes when recovering batches of new files

## [0.9.0](https://github.com/kajogo777/fileroach/compare/v0.8.1...v0.9.0) - 2026-12-21

### Added

- [**breaking**] rotate durable sync keys and preserve confirmed uploads across recovery

### Fixed

- clear plaintext and grant buffers as secure records are consumed
- keep authorized sessions alive during store recovery and yield background scans
- index verified receipts across long streams and bound discovery scratch space
- confirm initial grant persistence and tolerate clock offsets without extending expiry
- preserve the offline ancestor when a reconnect settles only some paths
- retire superseded inbox streams across one-shot sync and local policy changes

## [0.8.1](https://github.com/kajogo777/fileroach/compare/v0.8.0...v0.8.1) - 2026-12-21

### Added

- bootstrap peers and stores by URL and support multipart offline checkpoints

### Fixed

- bound local manifest growth and share offline transfer buffers across roots

## [0.8.0](https://github.com/kajogo777/fileroach/compare/v0.7.7...v0.8.0) - 2026-12-21

### Added

- [**breaking**] deliver encrypted offline checkpoints through receiver-owned inboxes

## [0.7.7](https://github.com/kajogo777/fileroach/compare/v0.7.6...v0.7.7) - 2026-12-20

### Fixed

- sync verified prefixes of growing files without stalling the root

## [0.7.6](https://github.com/kajogo777/fileroach/compare/v0.7.5...v0.7.6) - 2026-12-15

### Other

- wake macOS sync on in-place writes to recent files

## [0.7.5](https://github.com/kajogo777/fileroach/compare/v0.7.4...v0.7.5) - 2026-12-15

### Fixed

- keep live sessions connected across atomic editor saves

## [0.7.4](https://github.com/kajogo777/fileroach/compare/v0.7.3...v0.7.4) - 2026-12-15

### Fixed

- reject ineffective bootstrap exclusions and protect retired journals ([#48](https://github.com/kajogo777/fileroach/pull/48))
- serialize recovery journal reopen with the final database close

### Other

- Merge parallel-root optimizations and journal fixes into main
- share history observation workers across live roots
- scale the history cache with the number of configured archives
- skip redundant history reads on idle roots between verification checks
- watch the open macOS root without streaming sibling changes
- open unrelated recovery journals independently

## [0.7.3](https://github.com/kajogo777/fileroach/compare/v0.7.2...v0.7.3) - 2026-12-14

### Added

- pair multiple roots with one Vercel sandbox at bootstrap
- preview and prune one retired replica journal by ID
- customize bootstrap ignores before the first sync

### Other

- batch live files below the delta threshold and limit simultaneous peer handshakes
- measure journal allocation after releasing the writer lock

## [0.7.2](https://github.com/kajogo777/fileroach/compare/v0.7.1...v0.7.2) - 2026-12-14

### Other

- skip superseded history captures and count scanning toward the macOS burst wait

## [0.7.1](https://github.com/kajogo777/fileroach/compare/v0.7.0...v0.7.1) - 2026-12-14

### Other

- refresh Mac-to-Linux and 200-sandbox results for v0.7.1
- show SSH bootstrap, generated config and sync commands, and pin the Rust SDK to v0.7.0
- overlap peer scans, coalesce filesystem wakeups and batch history writes
- share APFS device flushes across concurrent roots and journal commits
- isolate journal pruning from concurrent child process launches

## [0.7.0](https://github.com/kajogo777/fileroach/compare/v0.6.4...v0.7.0) - 2026-12-14

### Added

- [**breaking**] run the CLI on the SDK and expose typed sync subscriptions

### Other

- streamline setup, add runnable Rust examples and report 200-agent Vercel benchmarks
- publish live fixtures atomically and surface watch sync errors

## [0.6.4](https://github.com/kajogo777/fileroach/compare/v0.6.3...v0.6.4) - 2026-12-14

### Added

- reload CLI configuration and reconfigure live SDK sessions

### Other

- use fileroach.com for the installer and crate homepages

## [0.6.3](https://github.com/kajogo777/fileroach/compare/v0.6.2...v0.6.3) - 2026-12-13

### Other

- separate the sync engine, Rust SDK and CLI into a Cargo workspace

## [0.6.2](https://github.com/kajogo777/fileroach/compare/v0.6.1...v0.6.2) - 2026-12-13

### Added

- expose blocking and async Rust clients for authenticated file sync

### Other

- warn about early development and recommend separate backups

## [0.6.1](https://github.com/kajogo777/fileroach/compare/v0.6.0...v0.6.1) - 2026-12-13

### Fixed

- retry unpublished downloads and support 128 sync roots

## [0.6.0](https://github.com/kajogo777/fileroach/compare/v0.5.3...v0.6.0) - 2026-12-13

### Added

- add opt-in local history, time travel and undo for sync roots
- [**breaking**] compact sync journals and unify recovery and state pruning

### Other

- start Btrfs replacement writeback before per-file syncs
- group APFS directory flushes and order state writes before rename
- parallelize Btrfs replacement syncs and reuse verified history scan bytes

### Changed

- **Breaking** — Format 2 journals use compact binary baseline and pending entries and a one-byte change origin per queued path. Single and batch installs share checksummed binary descriptors. Settle pending work and [set old journals aside](README.md#inspect-and-manage-local-sync-state) before reconnecting. Bento state is no longer imported.
- Peer downloads use the platform cache by default. State inspection and pruning still include previously cached binaries.
- `config fmt` uses the existing TOML editor for assignment spacing and preserves comments.

### Added

- `state list` reports journal row counts and allocated workspace and cache sizes. Use `state prune` to preview reclaimable space across the account and `state prune --apply` to remove unused journals and old peer binaries.

### Fixed

- Rust sync tests keep their journals in disposable directories.

## [0.5.3](https://github.com/kajogo777/fileroach/compare/v0.5.2...v0.5.3) - 2026-12-12

### Added

- inspect sharing policy through config

### Fixed

- report skipped paths and slow Keychain approval

### Other

- Expose agent sync durability, provenance, and policy

## [0.5.2](https://github.com/kajogo777/fileroach/compare/v0.5.1...v0.5.2) - 2026-12-12

### Added

- stream root status transitions without polling
- watch and acknowledge durable checkpoint changes
- report root progress and explain blocked flushes

### Fixed

- exclude workspace recovery files from Git staging
- preserve tracked files in bootstrap ignore rules

### Other

- Merge pull request #20 from kajogo777/codex/bootstrap-cli
- Merge pull request #21 from kajogo777/codex/git-state-cli
- Recognize Unicode case-folded filesystem aliases
- Handle filesystem aliases of tracked ignore exceptions
- Retry short journal lock handoffs after the old handle drops
- Recover only an empty private ignore marker on fresh roots
- Share journal handles across equivalent state paths
- Merge branch 'codex/status-cli' into codex/watch-cli
- Protect recovery files before first workspace initialization
- Keep private path obstructions visible and resolve Git Unicode spelling
- Pin watch invocations to their cursor and isolate offline path registration
- Keep status pending throughout uploads and partial checkpoints
- Exercise concurrent Git ignore installation in the native peer suite
- Merge commit 'c875542' into codex/watch-cli
- Name the shared ignore rule type used by recovery
- Scope bootstrap exceptions to eligible tracked paths on both peers
- Push phase and daemon transitions to status subscribers
- Merge branch 'codex/status-cli' into codex/watch-cli
- Bind offline watch delivery to its authorized root mapping
- Settle checkpoint progress locally and count outbound reads
- Preserve existing Git ignores even across concurrent creation
- Require a readable Git index when bootstrap finds a checkout
- Reattach a waiting watch after its local daemon dies mid-response
- Report bytes staged before the first checkpoint
- wake readers after publishing session status

## [0.5.1](https://github.com/kajogo777/fileroach/compare/v0.5.0...v0.5.1) - 2026-12-11

### Fixed

- print both bootstrap start commands

## [0.5.0](https://github.com/kajogo777/fileroach/compare/v0.4.0...v0.5.0) - 2026-12-11

### Added

- [**breaking**] bootstrap peers before starting sync

## [0.4.0](https://github.com/kajogo777/fileroach/compare/v0.3.2...v0.4.0) - 2026-12-11

### Added

- [**breaking**] use WireGuard Base64 for peer public keys

## [0.3.2](https://github.com/kajogo777/fileroach/compare/v0.3.1...v0.3.2) - 2026-12-11

### Fixed

- download public release assets without GitHub CLI

### Other

- Merge pull request #9 from kajogo777/codex/live-status
- Merge pull request #8 from kajogo777/codex/enrollment
- Report recent transfers and durable checkpoints per root
- Support named peer enrollment into shared configs
- Add Fileroach state inventory and cleanup preview

## [0.3.1](https://github.com/kajogo777/fileroach/compare/v0.3.0...v0.3.1) - 2026-12-11

### Fixed

- terminate installer subprocess groups on timeout
- enforce revocation before publication and bound archive extraction
- verify signed release assets and bound authenticated downloads
- fence sync when peer policy changes and bound inbound admission

### Other

- trim unused Snow crypto features

## [0.3.0](https://github.com/kajogo777/fileroach/compare/v0.2.2...v0.3.0) - 2026-12-10

### Fixed

- [**breaking**] remove the legacy sync commands and config

## [0.2.2](https://github.com/kajogo777/fileroach/compare/v0.2.1...v0.2.2) - 2026-12-10

### Added

- add a one-line installer and self-update command

### Fixed

- enroll SSH peers without a listening port

### Other

- show regional network delay in the sync demo

## [0.2.1](https://github.com/kajogo777/fileroach/compare/v0.2.0...v0.2.1) - 2026-12-10

### Added

- bootstrap and sync a workspace over verified SSH

## [0.2.0](https://github.com/kajogo777/fileroach/compare/v0.1.0...v0.2.0) - 2026-12-09

### Added

- validate config formatting and provision release peers
- flush connected roots on interrupt before stopping
- preview offline edits and report changes on both peers
- enroll peers through verified SSH and Vercel logins
- retain scoped durable receipts for installed batches
- expose symmetric conflict controls and require peer encryption
- mirror checkpoints and resume from either peer
- sync native peers over authenticated Noise sessions

### Fixed

- keep SSH forwarding alive through shutdown flush
- keep flush waiting through peer reconnects
- recover interrupted creates and deletes from durable intent
- recover published and unpublished members of torn replacement batches
- accept flush during initial reconciliation on either peer

### Other

- [**breaking**] keep sync events focused on file revisions
- lead with the symmetric sync command
- [**breaking**] prepare symmetric peer launch preview
- record symmetric release validation and benchmark results
- group cold-seed writes while retaining publication proof
- verify symmetric peer release routes and recovery
- coalesce live checkpoints while preserving the flush barrier
- verify peer recovery across ext4 power cuts and independent roots
- dial immediately when the peer is the only listener
- batch medium files during empty-peer seeds
- keep the README mascot clear of the install section
- make benchmarks scannable and add the README mascot
- use runnable CLI walkthroughs for examples

## [0.1.0](https://github.com/kajogo777/fileroach/releases/tag/v0.1.0) - 2026-12-09

### Added

- synchronize independently configured roots across multiple remotes

### Fixed

- align local and remote terminology across Fileroach workflows

### Other

- manage Fileroach releases with release-plz
- show the local and remote config format in CLI help
- prepare the Fileroach source tree for publication
- Report listener readiness and flush timeouts to scripts
- Make workspace workflows discoverable in text and scriptable in JSON
- Verify agents discover conflict review without revision guidance
- Carry conflict revisions through terminal and saved reviews
- Use blocking control streams with read and write deadlines
- Shorten the conflict guard to --match TOKEN
- Group conflict commands and clarify revision guards
- Document the human and agent conflict workflow
- Make CLI conflict resolution reviewable and restart-safe
- Record seed persistence profile and worker tradeoffs
- Record the pinned Linux checkout comparison
- Profile the disk-backed Linux seed workflow
- Record matched replacement recovery and resource checks
- Bound sync batching, staging, manifests and network sessions
- Wait for durable flushes during active transfers
- Simplify the interactive download timing condition
- Publish corrected seed comparison and fault results
- Record verified download provenance and guest recovery limits
- Measure seed visibility independently of command completion
- Harden sync boundaries and verify interrupted recovery
- Measure per-file rsync flush cost on Btrfs
- Compare seed CPU and memory across six sync tools
- Record real checkout recovery and adaptive download results
- Tune adaptive download credit for higher-bandwidth links
- Test interrupted downloads during pipelined reads
- Improve checkout diagnostics and disk-backed benchmark coverage
- Adapt idle download credits to measured receive pacing
- Rescan newly empty files before publishing truncation
- Retry uploads when the source changes before sending
- Record disk-backed checkout and trained-weight results
- Allow longer observation of bandwidth-limited artifact transfers
- Retain sync failure evidence in kernel workflow trials
- Benchmark real kernel checkouts and trained model transfers
- Benchmark coding workflows with a 2 GiB workspace
- Choose whole-file encoding for unrelated large replacements
- Record recovery performance and checkpoint encoding tradeoffs
- Benchmark overwrites of shared model checkpoints
- Record automatic receiver-kill recovery on OrbStack
- Retry interrupted large replacements before publication
- Record coding agent workload comparisons
- Benchmark agent patches, code generation and model checkpoints
- Report staged seeding and warm edit benchmarks separately
- Use outcome flags in the resilience comparison
- Record seed gains and profile remaining burst costs
- Stage cold seed batches while the journal commits
- Make resilience outcomes easier to compare
- Compare all six sync tools on speed and resilience
- Accelerate ARM content verification and coalesce upload writes
- Record conflict resolution usability follow-up
- Rename the Rust sync project and CLI to Fileroach
- Compare protocol 19 performance and recovery on OrbStack
- Make the ext4 durability fixtures reproducible
- Record protocol 19 performance and six guest power-cut checks
- Measure durable bursts and test a creation racing an empty seed
- Retry replacement batches that stopped before authorization
- Batch seed persistence on ext volumes and test abrupt guest power loss
- Stream empty-peer seeds through a bounded durable journal window
- Authorize staged replacement uploads only after journaling
- Persist staged replacement names with the recovery descriptor
- Record latency spike results across tmpfs, disk and shaped SSH
- Preserve the isolated latency spikes and acceptance fixtures
- Report the cold 100k-file seed memory limit
- Record local APFS and 100k pre-seeded release checks
- Record the protocol 18 comparison against Tomo and rsync
- Record the calibrated 100 ms seed comparison
- Size the benchmark transport queue for the configured link
- Record protocol 18 seed, burst and resource tradeoffs
- Record the burst split and collection-window measurements
- Coalesce macOS burst events before the durable upload round
- Record seed pipelining and foreground resource results
- Serve shared-file edits between seed upload pairs
- Cover lost acknowledgments across pipelined seed batches
- Allow shaped and isolated resource benchmark runs
- Pipeline two bounded fresh-file upload batches
- Measure CPU, memory, and edit latency during seeds and bursts
- Record head-to-head measurements for current Bento protocol 17
- Record final 30-minute idle and regional acceptance results
- Record optimized append, APFS flush, and directory replacement results
- Keep file changes during confirmed directory removal scans
- Confirm directory removals before publishing subtree deletions
- Share the APFS device flush across verified replacement stages
- Reuse verified append prefixes for smaller workspace files
- Use additional APFS staging workers within the host CPU limit
- Record durable APFS directory sync results
- Record APFS barrier profiling and extended platform checks
- Print OrbStack watch logs when acceptance fails
- Sync independent APFS destination directories concurrently
- Store only the file metadata absent from manifest snapshots
- Document measured gains, tradeoffs, and remaining performance gates
- Record release retests and the APFS and memory experiments
- Retain unchanged manifest entries during verification sweeps
- Preserve measured optimization runs and the APFS durability spike
- Keep reconciliation journal records in a flat buffer
- Merge sorted reconciliation indexes without allocating a path set
- Pin the verified Vercel Sandbox CLI for provider acceptance
- Record bulk download progress during the interactive benchmark
- Use wider batches when seeding new files
- Share the staging directory descriptor across incoming files
- Reuse confined parent handles in file batches
- Use exact FSEvents paths during macOS write bursts
- Check destination spelling through open file descriptors
- Share scan digests with the workspace manifest
- Give foreground edits a bounded head start over bulk reads
- Page remote manifests and lower the control-frame limit
- Use verified reflinks to stage append prefixes on Linux
- Wake macOS sync on bounded leaf-directory hints
- Let local filesystem wakeups interrupt bulk receive waits
- Verify append prefixes during the existing source scan
- Shrink the download window during interactive edits
- Pipeline bounded reads for large downloads
- Measure Bento bottlenecks and audit WireGuard design goals
- Record Bento acceptance, benchmarks, and release limits
- Exercise durable crash boundaries and filesystem failures
- Batch bidirectional file installs and recover displaced edits
- Harden recovery, provision agents, and add acceptance benchmarks
- Implement live workspace replication, recovery, and provider transports
- Build Rust workspace synchronization MVP
# Changelog

Release-plz records changes here when a release pull request is merged.
