# Fileroach

**Live workspaces, anywhere.**

Engineering and product specification

- **Status:** Proposed
- **Implementation:** Greenfield
- **Language:** Rust
- **License:** Apache-2.0
- **Initial platforms:** Linux and macOS
- **Distribution:** Standalone executable

---

## 1. Vision

Fileroach is a lightweight, open-source primitive for real-time workspace synchronization across machines, containers and sandboxes.

A workspace should be independent of the machine hosting it.

Users should be able to start working locally, continue remotely and reconnect from another environment without thinking about filesystem transfers, synchronization algorithms or whether their compute infrastructure is ephemeral.

Fileroach should be equally useful to humans, coding agents and ordinary applications.

It is not an agent platform, cloud orchestrator, backup system or virtual filesystem.

It is a small, fast, dependable systems utility that other software can build upon.

### 1.1 Philosophy

Take inspiration from WireGuard:

- A small conceptual surface.
- Elegant, predictable configuration.
- Secure defaults.
- Excellent performance.
- Minimal resource consumption.
- Composable primitives.
- No unnecessary infrastructure.
- Clear boundaries of responsibility.
- Independently useful core functionality.

Do not interpret simplicity as merely hiding a large, complicated system behind a convenient CLI.

Prefer architectures that require less machinery in the first place.

### 1.2 Product principles

1. Workspaces are independent of compute.
2. Files remain ordinary files.
3. Applications retain native filesystem performance.
4. Users describe intent, not implementation.
5. Synchronization must be independently useful.
6. History must be an extension, not a prerequisite.
7. Applications and providers remain outside the core abstraction.
8. Correctness and resource efficiency are product features.

---

## 2. Requirements

Fileroach MUST:

- Synchronize native filesystem directories in real time.
- Support bidirectional and directional synchronization.
- Run entirely in userland without administrator privileges.
- Be distributed as a single executable per supported platform.
- Operate without a mandatory centralized service.
- Support arbitrary environments through interchangeable transports.
- Minimize CPU, memory, disk and network consumption.
- Recover from interrupted connections and replaced environments.
- Detect conflicting modifications without silently discarding detected divergent work.
- Support programmatic integration.
- Keep local files usable when disconnected.
- Remain independent of coding-agent harnesses.
- Provide architectural foundations for future history, checkpoints and undo/redo.

Fileroach MUST NOT require:

- Root access.
- FUSE.
- Kernel extensions.
- Filesystem mounts.
- Docker.
- Git.
- A particular filesystem.
- A particular cloud provider.
- A dedicated background service.
- An external database.
- A centralized control plane.
- A mandatory historical content store.

Existing provider credentials, SSH access or another authorized connectivity mechanism may be required to establish a connection.

---

## 3. Non-goals

The initial implementation must not become:

- An agent harness.
- An agent-session migration framework.
- A conversation normalization system.
- A cloud sandbox orchestration platform.
- A distributed virtual filesystem.
- A distributed database.
- A collaborative text editor.
- A general-purpose version control system.
- A complete filesystem audit system.
- A process migration system.
- A backup service.
- A container artifact format.
- A graphical application.
- A general-purpose peer discovery network.

Do not depend on Mutagen, Syncthing, Tomo, rsync or another existing synchronization engine at runtime.

General-purpose libraries for hashing, networking, filesystem watching, storage and compression are acceptable.

This is a greenfield implementation. There are no requirements to preserve the original Bento architecture, OCI artifact format or implementation language.

---

## 4. Prior art and research

Before implementing the engine, study existing systems and recent open-source projects.

Pay particular attention to young projects built with or for coding agents. Established projects alone are not sufficient competitive research.

### 4.1 Synchronization systems

| Project | Research focus |
|---|---|
| Syncthing | Block exchange, deduplication, version tracking, offline reconciliation |
| Mutagen | Three-way reconciliation, accelerated scanning, staging, remote provisioning |
| Tomo | Low-latency replication, adaptive batching, history, crash safety |
| Synx | Lightweight Rust synchronization, caching, differential transfers |
| Duet | Three-way merging and synchronization ergonomics |
| rsync | Rolling checksums and efficient bulk transfers |
| Seafile | Content-addressed filesystem representation and incremental commits |

References:

- https://github.com/syncthing/syncthing
- https://docs.syncthing.net/specs/bep-v1.html
- https://github.com/mutagen-io/mutagen
- https://mutagen.io/documentation/synchronization/
- https://github.com/jakequist/tomo
- https://tomo-sync.dev/
- https://github.com/Muvon/synx
- https://github.com/toxicwind/duet
- https://github.com/rsyncproject/rsync
- https://github.com/haiwen/seafile

### 4.2 Workspace and agent infrastructure

| Project | Research focus |
|---|---|
| LayerFS | Workspace snapshots, branching and deduplication |
| AgentFS | Application-state persistence |
| Cloudflare Computer | Separation of workspace state from compute |
| openWorkspace | Consistent generations and portable state |
| agent-sync | State safety, credentials and concurrent writers |
| FXS | Vercel-based agent execution and synchronization |
| Vercel upcli | Native sandbox connectivity |
| Original Bento | Workspace portability and archive-based checkpoint trade-offs |

References:

- https://github.com/Ephemeral-AI-Lab/layerfs
- https://github.com/tursodatabase/agentfs
- https://github.com/cloudflare/computer
- https://github.com/opendb-ai/openWorkspace
- https://github.com/lidongpeng36/agent-sync
- https://github.com/fazxes/fxs
- https://github.com/vercel-labs/upcli
- https://github.com/kajogo777/bento

### 4.3 History and recovery systems

| Project | Research focus |
|---|---|
| Git | Immutable content-addressed objects and trees |
| Jujutsu | Operation logs and reversible operations |
| Restic | Deduplicated snapshots and crash-safe object publication |
| BorgBackup | Chunking, deduplication, compaction and retention |
| ZFS | Copy-on-write snapshots |
| Btrfs | Subvolume snapshots and incremental send/receive |
| SQLite | Transactional metadata, WAL and durability |
| Iroh | Authenticated connectivity and content transfer |
| WireGuard | Minimal interfaces and composability |

References:

- https://git-scm.com/book/en/v2/Git-Internals-Git-Objects
- https://docs.jj-vcs.dev/
- https://github.com/restic/restic
- https://github.com/borgbackup/borg
- https://openzfs.github.io/openzfs-docs/
- https://btrfs.readthedocs.io/
- https://sqlite.org/wal.html
- https://github.com/n0-computer/iroh
- https://www.wireguard.com/

### 4.4 Research deliverable

Create `docs/prior-art.md` covering:

- Relevant existing implementations.
- Recently created competing projects.
- Their actual architecture and limitations.
- Measured versus claimed performance.
- Relevant correctness techniques.
- Resource consumption trade-offs.
- Licensing implications.
- How Fileroach differs.
- Decisions informed by the research.

Verify repository availability, maintenance status and documented capabilities.

Do not assume README claims or project-published benchmarks are independently established facts.

Avoid reinventing established algorithms unnecessarily, while maintaining an independent implementation.

---

## 5. Differentiation

Fileroach's differentiation is not Rust, file synchronization, checkpointing or coding-agent support individually.

These capabilities already exist in other tools.

The distinguishing combination is:

- Live workspaces across arbitrary compute.
- Ordinary native filesystem directories.
- Replaceable endpoints.
- Minimal setup.
- Low resource consumption.
- Application-independent synchronization.
- Provider-independent transport.
- Safe recovery.
- No mandatory infrastructure.
- A small, extensible protocol.

Unlike mounted filesystem systems, Fileroach must remain outside the application's filesystem I/O path.

Unlike traditional backup systems, it must prioritize live replication.

Unlike agent platforms, it must not understand or control the applications producing workspace data.

Unlike traditional synchronization tools designed primarily around long-lived devices, Fileroach must handle endpoint replacement naturally.

The user experience, however, must not distinguish between ephemeral and persistent machines.

---

## 6. Core abstractions

Expose only two fundamental concepts.

### 6.1 Workspace

A workspace is a collection of filesystem roots with synchronization policies.

It has a stable logical identity independent of its physical location.

A workspace may contain:

- Source code.
- Documents.
- Application state.
- Configuration.
- Agent session files.
- Generated artifacts.
- Any other supported filesystem data.

These are examples, not predefined types.

The engine MUST NOT assign application-specific meaning to these files.

### 6.2 Peer

A peer is another endpoint participating in synchronization.

A peer may be:

- A laptop.
- A server.
- A virtual machine.
- A container.
- A sandbox.
- Another local directory.

All peers follow the same synchronization semantics.

There must be no user-facing distinction between ephemeral and persistent peers.

### 6.3 Internal concepts

The implementation may maintain:

- Replica identities.
- Root identities.
- Content identities.
- Common baselines.
- Operation identifiers.
- Recovery journals.
- Acknowledgments.
- Generations.
- Chunks.
- Tombstones.

These are internal implementation details.

Initially support exactly two active replicas per session.

Multiple independent sessions are permitted when writable roots do not overlap.

Do not implement arbitrary multi-peer mesh synchronization in v0.1.

---

## 7. User experience

### 7.1 Zero-configuration usage

The simplest possible workflow:

```bash
fileroach sync --remote ssh://devbox/home/dev/project
```

This should:

1. Establish authenticated connectivity.
2. Locate or provision the remote Fileroach executable.
3. Start the remote endpoint.
4. Safely reconcile initial contents.
5. Synchronize changes continuously.
6. Display concise status.

No mandatory initialization command, registration, configuration file or daemon.

Example:

```text
Connected to devbox
Synchronizing 4,218 files...
Workspace ready

↑ src/index.ts       2.4 KiB
↓ src/auth.ts        1.8 KiB
↓ session.jsonl      +512 B

Synchronized
```

### 7.2 CLI surface

| Command | Purpose |
|---|---|
| `fileroach sync` | Start or reconnect synchronization |
| `fileroach status` | Inspect connectivity and synchronization state |
| `fileroach diff` | Inspect differences and conflicts |
| `fileroach flush` | Wait for a synchronization barrier |
| `fileroach conflict` | List, inspect, and resolve conflicts |
| `fileroach config` | Display effective configuration |
| `fileroach agent` | Run a low-level remote endpoint |

Foreground execution is the default.

Ctrl+C gracefully stops the session without deleting synchronized files.

A stdio remote process should exit when its session terminates.

A listening remote process may remain available for reconnection.

Background operation and user daemons may be implemented later.

Provide local IPC for commands interacting with active sessions.

### 7.3 Programmatic usage

Default output shows what happened and the next action when one is needed. Scripts can opt in to structured output:

```bash
fileroach status --json
fileroach sync --json
fileroach flush --json
fileroach config --json
```

Protocol frames, structured events and human-readable diagnostics must not contaminate one another.

External software should be able to:

- Start synchronization.
- Inspect its status.
- Observe changes and conflicts.
- Wait for convergence.
- Stop synchronization.

No language-specific SDK should be required.

### 7.4 Composability

Support arbitrary process-based transports:

```bash
fileroach sync . --exec -- ssh devbox \
  fileroach agent --stdio --workspace /workspace
```

```bash
fileroach sync . --exec -- docker exec -i dev \
  fileroach agent --stdio --workspace /workspace
```

Support network endpoints:

```bash
fileroach sync --remote https://sandbox.example.com
```

Provider-specific convenience commands may eventually exist:

```bash
fileroach sync . vercel:my-sandbox
```

These belong in a thin integration layer, not the synchronization engine.

---

## 8. Configuration

Configuration should describe intent rather than expose synchronization internals.

Use TOML.

Reject unknown configuration keys with actionable errors.

### 8.1 Minimal configuration

`fileroach.toml`:

```toml
remote = "ssh://devbox/home/dev/project"
```

Usage:

```bash
fileroach sync
```

When the workspace argument is omitted, commands find the nearest workspace configuration in the current directory or its ancestors. An explicit workspace path takes precedence. Without named roots, the selected workspace directory is the local root.

The default direction is bidirectional.

### 8.2 Ignore rules

```toml
remote = "ssh://devbox/home/dev/project"

ignore = [
    "node_modules/",
    ".venv/",
    "dist/",
]
```

Use a documented, gitignore-style pattern grammar.

Do not automatically import `.gitignore` in v0.1. Version control and workspace synchronization are different responsibilities.

Initially use additive exclusion rules.

Ignored content:

- Is not transferred.
- Is not unnecessarily scanned.
- Is not deleted during reconciliation.
- Does not participate in workspace equality.

Adding an ignore rule must not delete files previously synchronized.

Removing an ignore rule should trigger safe initial reconciliation for newly included content.

### 8.3 Multiple roots

All root names are user-defined.

There are no predefined names such as `project`, `state`, `agent`, `deps` or `artifacts`.

```toml
remote = "ssh://devbox/home/dev/workspace"

[roots.code]
local = "./project"
remote = "project"
ignore = ["node_modules/", "dist/"]

[roots.history]
local = "./history"
remote = "history"
direction = "receive"

[roots.output]
local = "./output"
remote = "output"
direction = "receive"
```

The names `code`, `history` and `output` have no special semantics.

Explicit roots replace the implicit default root.

Resolve local paths relative to the configuration file.

Resolve remote paths relative to an explicitly authorized remote base directory.

Reject overlapping roots and ambiguous mappings.

Top-level ignore rules apply to every root. Root-specific rules add exclusions.

### 8.4 Direction

Support exactly three values:

| Value | Meaning |
|---|---|
| `both` | Changes propagate in either direction |
| `send` | Changes propagate from the initiating endpoint |
| `receive` | Changes propagate toward the initiating endpoint |

Direction is relative to the initiating endpoint.

Direction controls permitted propagation. It does not authorize destructive overwrites.

Unexpected independent destination modifications must produce conflicts or visible destination drift.

Do not silently implement destructive mirroring.

### 8.5 Default exclusions

Keep the built-in exclusion list short and transparent.

Proposed defaults:

- Fileroach internal metadata and temporary files.
- Git administrative metadata.
- Conventional `.env` and `.env.*` files.

Do not silently exclude arbitrary dependency directories, build outputs or application state.

Document that default exclusions do not guarantee secret detection.

An explicitly selected workspace may contain sensitive information.

### 8.6 Effective configuration

`fileroach config` must display:

- Effective remote endpoint.
- Local and remote roots.
- Direction.
- Ignore rules.
- Built-in defaults.

Redact credentials.

Remote files must not automatically change a running session's configuration or authorization.

### 8.7 Do not expose implementation knobs

Do not expose:

- Hashing algorithms.
- Chunk sizes.
- Compression algorithms.
- Watcher debounce intervals.
- Transfer concurrency.
- Reconciliation algorithms.
- Database implementation.
- Retry schedules.
- Agent types.
- Ephemeral-compute settings.

Automatically select appropriate implementation strategies.

---

## 9. Architecture

```text
CLI / Local IPC
       |
Session management
       |
Synchronization engine
       |
       +-- Native filesystem observer
       +-- File index
       +-- Reconciliation
       +-- Canonical change representation
       +-- Recovery journal
       +-- Transfer scheduling
       +-- Atomic file application
       |
Versioned binary protocol
       |
Transport abstraction
       |
       +-- stdio
       +-- SSH
       +-- HTTPS / WebSocket
       +-- Future transports
```

Both endpoints run the same executable.

The synchronization engine must not depend on:

- CLI parsing.
- Provider SDKs.
- Application-specific formats.
- A historical content store.
- A particular transport.

The working filesystem remains the primary data store.

Prefer a library-oriented Rust core.

Do not prematurely stabilize internal Rust interfaces. Document the protocol and public behavior independently from implementation details.

### 9.1 Suggested Rust libraries

Evaluate rather than adopt unconditionally:

| Responsibility | Candidate |
|---|---|
| CLI | clap |
| Async runtime | tokio |
| Filesystem watching | notify |
| Traversal and ignore matching | ignore |
| Hashing | blake3 |
| Persistent metadata | SQLite or redb |
| Binary serialization | serde with a compact encoding |
| Compression | zstd |
| Differential transfers | fastcdc or rolling checksums |
| TLS | rustls |
| Logging | tracing |
| Property testing | proptest |

Minimize enabled features and transitive dependencies.

Use one async runtime and one primary embedded metadata engine.

Prefer standalone Linux binaries that work in minimal sandbox environments.

Rust is a deliberate greenfield choice for resource control, not a guarantee of superior performance.

---

## 10. Transport

The core protocol operates over a reliable, ordered, bidirectional byte stream.

Transport adapters are responsible for connectivity and authentication.

### 10.1 Stdio

The foundational transport:

```bash
fileroach agent --stdio --workspace /workspace
```

Requirements:

- Binary-safe framing.
- Protocol messages exclusively on stdout.
- Diagnostics exclusively on stderr.
- No PTY requirement.
- Partial read/write handling.
- Backpressure.
- Connection termination detection.
- Reconnection and reconciliation.

External command arguments must be passed as an argument vector, not interpolated into a shell command.

This enables integration with SSH, Docker exec, Kubernetes exec and arbitrary process-launching systems.

### 10.2 Network transport

Evaluate:

- Secure WebSocket.
- Persistent HTTP streaming with binary uploads.
- Direct TLS connections.

Implement the simplest verified option that satisfies performance and reliability requirements.

Do not assume providers expose arbitrary TCP or UDP ports.

Account for proxies that may buffer responses, terminate idle streams or reject WebSocket upgrades.

### 10.3 Vercel reference integration

Vercel is an initial integration, not a synchronization mode.

Use provider-native mechanisms to:

1. Create or attach to a sandbox.
2. Identify its platform.
3. Upload or locate the correct executable.
4. Verify executable integrity.
5. Launch Fileroach as the existing user.
6. Establish authenticated communication.
7. Synchronize the workspace.
8. Reconnect after termination or replacement.

Evaluate SDK stdio and exposed-port HTTPS transport.

Measure:

- Streaming latency.
- Proxy buffering.
- Connection lifetime.
- Throughput.
- API request counts.
- Reconnection behavior.
- Transfer costs.

Prefer persistent data connections rather than one provider API request per file.

No additional Vercel Functions, database, relay or deployment should be necessary for normal synchronization.

Provider integrations may use external TypeScript or Python SDKs. The Fileroach executable must not require those runtimes.

### 10.4 Connectivity limitations

Fileroach does not promise connectivity between arbitrary unreachable machines.

An authenticated transport must already exist or be established by an integration.

No centralized relay or discovery service is required or operated by Fileroach.

---

## 11. Synchronization semantics

Correctness takes precedence over throughput.

### 11.1 Three-way reconciliation

Maintain the last mutually acknowledged state of each synchronized path.

Compare:

- Local state.
- Remote state.
- Last common state.

| Common | Local | Remote | Result |
|---|---|---|---|
| A | A | A | No action |
| A | B | A | Propagate local change |
| A | A | B | Propagate remote change |
| A | B | B | Acknowledge convergence |
| A | B | C | Conflict |
| A | Deleted | A | Propagate deletion |
| A | A | Deleted | Propagate deletion |
| A | Deleted | B | Conflict |
| Missing | B | C | Conflict |

Apply directional restrictions in addition to this model.

Never resolve conflicts solely using modification timestamps.

Correctness must not depend on synchronized wall clocks.

### 11.2 Initial synchronization

Support:

- Populated local root and empty remote root.
- Empty local root and populated remote root.
- Identical pre-seeded roots.
- Two populated roots containing disjoint files.
- Two populated roots containing conflicting files.

Without a known common baseline, absence must not be interpreted as deletion.

Merge nonconflicting data according to direction.

Report conflicting pre-existing content.

### 11.3 Optimistic fast path

An ordinary file change should carry:

```text
Operation ID
Root ID
Relative path
Expected previous state
New state
Content or differential payload
```

If the destination matches the expected previous state, apply the update without a complete reconciliation cycle.

Otherwise enter reconciliation.

Steady-state small-file latency must not depend materially on workspace size.

### 11.4 Conflicts

Preserve both detected divergent versions.

Record:

- Root and path.
- Conflict type.
- Common content identity.
- Local content identity.
- Remote content identity.

Expose conflicts through status and diff.

The live conflict CLI provides structured reasons, content identities, and supported actions. An interactive review labels the versions local and remote and carries the reviewed versions through the user's choice. A saved review directory holds verified previews and the review record for later side selection or a small, externally prepared merge. Each flow checks the reviewed versions before applying the decision. Clients can also carry the reviewed token directly via `--match`.

Example resolution:

```bash
fileroach conflict resolve code:src/app.ts
```

Resolution must revalidate the versions involved to avoid accidentally discarding subsequent modifications.

Persist the explicit decision before publishing it. On restart, finish a recorded decision automatically when its source and destination still match the expected versions. Preserve both when a newer incompatible edit has appeared.

Conflicts in one path should not prevent unrelated paths from synchronizing.

Do not implement language-specific merging or CRDTs.

### 11.5 File application

For regular files:

1. Stage incoming content.
2. Verify its integrity.
3. Revalidate destination state.
4. Atomically install the completed file where supported.
5. Persist operation progress.
6. Acknowledge application or durability as appropriate.

Never truncate a live destination file before receiving and verifying its replacement.

Use staging on the destination filesystem where atomic rename is required.

Account for races between validation and installation. Preserve displaced content when necessary and supported.

Document the limits of coordinating arbitrary external writers.

### 11.6 Deletions

Deletions are first-class synchronization operations.

Retain sufficient deletion metadata to prevent stale files from reappearing during reconnection.

Never recursively delete unexpected destination content.

Rename detection is an optimization. Creation plus deletion is acceptable where correctness is preserved.

---

## 12. Replaceable replicas

Users must not configure whether compute is ephemeral.

Internally distinguish:

- Logical workspace identity.
- Physical replica identity.
- Root identity.
- Acknowledged progress.
- Recovery generation.

### 12.1 Expected behavior

| Scenario | Behavior |
|---|---|
| Existing replica reconnects | Reconcile missed changes |
| New empty replica attaches | Safely initialize from permitted surviving data |
| New populated replica attaches | Perform safe initial reconciliation |
| Replica metadata disappears | Treat baseline as unknown |
| Previously synchronized root disappears | Suspend destructive reconciliation |
| Older snapshot resumes | Reconcile conservatively |
| Remote endpoint changes | Authenticate and establish replica identity |

A replacement empty environment must never cause surviving populated workspace data to be deleted.

This is a release-blocking invariant.

### 12.2 Ambiguity

A filesystem observer cannot always distinguish deliberate mass deletion from filesystem replacement, metadata loss or an unavailable mount.

When identity or baseline continuity cannot be established, suspend destructive reconciliation and report the ambiguity.

Prefer preserving data over guessing.

Do not require users to select an ephemeral mode.

### 12.3 Durability

Replication is not backup.

Changes that exist only on a destroyed replica may be lost.

If every copy disappears, Fileroach cannot reconstruct the workspace.

Expose connectivity, pending changes and acknowledgment state clearly.

Do not imply durability merely because a transport delivered bytes.

---

## 13. Filesystem observation

Use native filesystem notifications.

- Linux: inotify.
- macOS: FSEvents or another appropriate native backend.
- Windows: future support.

Watchers are an optimization, not a complete source of truth.

They can lose events, coalesce writes or overflow.

### 13.1 Requirements

- Detect changes while initial synchronization is running.
- Track dirty paths and subtrees.
- Coalesce repeated changes.
- Handle editor-style atomic saves.
- Reconcile after queue overflow.
- Detect root replacement and disappearance.
- Reconcile after restart.
- Reconcile after reconnect.
- Avoid hashing unchanged files unnecessarily.

Use bounded event queues.

On overflow, mark the affected scope dirty and reconcile it rather than allowing unbounded memory growth.

Periodic verification is permitted and recommended.

Continuous full-tree polling must not be the normal healthy behavior.

If native watching fails, report degraded status and use bounded fallback reconciliation.

---

## 14. Canonical changes and recovery journal

This section establishes the foundation for future history without introducing a mandatory history engine.

### 14.1 Canonical change representation

Represent observed filesystem changes using a common internal structure.

Conceptually:

```rust
struct Change {
    id: OperationId,
    root: RootId,
    path: RelativePath,
    before: Option<Entry>,
    after: Option<Entry>,
}
```

An `Entry` describes:

- Filesystem object type.
- Content identity.
- Supported metadata.
- Relevant size information.

An operation identity must remain stable during retries.

Use replica-local ordering and explicit causal relationships where required.

Do not assume timestamps establish a reliable global order.

### 14.2 Recovery journal

Maintain a durable journal sufficient for:

- Interrupted transfer recovery.
- Incomplete filesystem application recovery.
- Duplicate operation detection.
- Acknowledgment tracking.
- Reconnection.
- Safe reconciliation.

Conceptual lifecycle:

```text
Observed
  → Prepared
  → Transferred
  → Verified
  → Applied
  → Acknowledged
```

The exact persistence strategy is an implementation decision.

Operations must be replayable or safely reconcilable.

The journal must be compactable after operations are safely acknowledged and no longer needed for recovery.

The recovery journal is NOT a permanent historical archive.

It does not promise to retain all previous file contents.

### 14.3 Content identities

Use deterministic cryptographic content identities.

Content identity must be independent of:

- File path.
- Modification timestamp.
- Physical replica.
- Transport.

Use the same content identity machinery for synchronization, verification and future history consumers.

Do not make a permanent content-addressed store mandatory.

### 14.4 Extensibility boundary

Design the engine so optional consumers can observe canonical changes and access the corresponding captured content when available.

A future history consumer should be able to reuse:

- Existing filesystem observations.
- Existing content hashes.
- Already captured or staged content.
- Operation boundaries.
- Synchronization barriers.

Avoid forcing future history implementations to independently scan and hash the entire workspace after every synchronization event.

However, do not retain historical bytes merely to provide hypothetical future functionality.

### 14.5 Captured content

Distinguish immutable captured content from mutable filesystem paths.

If a consumer is promised access to a specific captured version, it must receive that version or an explicit indication that it is no longer available.

A mutable file path alone is not a stable historical content reference.

Any temporary capture handles must have bounded lifetimes and resource usage.

### 14.6 Consumer isolation

An optional event or history consumer must not:

- Block synchronization indefinitely.
- Require a historical database.
- Cause unbounded queue growth.
- Prevent recovery journal compaction.
- Retain unlimited file contents.

Use bounded queues and explicit gap or overflow notifications.

Consumers that miss changes must be able to request reconciliation or establish a new baseline.

Do not guarantee complete event delivery to disconnected or slow consumers unless a future retention mechanism explicitly provides that guarantee.

---

## 15. Future history, checkpoints and undo/redo

History is a natural extension of workspace synchronization.

Synchronization preserves workspace state across machines.

History preserves workspace state across time.

However, synchronization must remain correct, fast and useful with history entirely absent.

### 15.1 Architectural boundary

```text
Native filesystem
       |
Canonical change stream
       |
       +--> Synchronization
       |
       +--> Crash recovery
       |
       +--> Optional history consumer
```

Synchronization and crash recovery are mandatory.

Historical retention is optional.

The history consumer may share hashing, captured content and storage primitives with the synchronization engine, but it must not become a prerequisite for replication.

### 15.2 v0.1 scope

Implement only the foundations necessary to support history later:

- Canonical change representation.
- Stable content identities.
- Durable recovery journal.
- Defined synchronization barriers.
- Bounded access to captured content.
- Observable change and reconciliation events.
- Clear internal interfaces.

Do NOT implement in v0.1:

- Permanent historical content retention.
- Automatic checkpoints.
- Merkle checkpoint storage.
- Undo/redo.
- Workspace branching.
- Historical content garbage collection.
- Remote historical storage.
- Filesystem snapshot orchestration.

Do not create unnecessary abstractions solely to anticipate these features.

Validate the extension boundary using a small test consumer.

### 15.3 Future portable history implementation

A future optional history module may use:

- Immutable content-addressed objects.
- Deduplicated chunks.
- Transactional revision metadata.
- Versioned path indexes.
- Persistent Merkle trees where justified.
- Bounded retention.
- Incremental checkpoints.
- Automatic garbage collection.

A checkpoint must identify a reconstructable observed workspace revision.

A checkpoint must not require repeatedly archiving the entire workspace.

Unchanged contents should be reused across checkpoints.

Restoration must not require replaying an unbounded operation log.

Do not mandate a persistent Merkle tree or a particular history storage format before measuring alternatives.

### 15.4 Filesystem snapshot integrations

Native filesystem snapshots are valuable prior art and potential extensions.

Examples:

- ZFS snapshots.
- Btrfs subvolume snapshots.
- APFS snapshots where accessible.
- Filesystem reflinks.
- Provider-native snapshots.

These may provide more efficient checkpoint implementations in supported environments.

However, they must not be required by Fileroach.

Reasons:

- Filesystem capabilities differ across platforms.
- Sandboxes may not expose snapshot APIs.
- Snapshot operations may require privileges.
- Filesystem-specific snapshots are not necessarily portable.
- Application-level consistency still requires appropriate coordination.

A future integration can use `fileroach flush` and explicit application quiescence before taking a filesystem snapshot.

Fileroach itself should not need to manage filesystem administration.

### 15.5 Historical guarantees

Filesystem notifications cannot guarantee capture of every intermediate write.

Future history must promise recoverable observed revisions, not a complete audit of every filesystem syscall.

Explicit checkpoints should either complete with reconstructable content or return an error.

Automatic history may coalesce intermediate versions under load, provided limitations are visible.

History must never silently claim that missing content is recoverable.

### 15.6 Undo and redo

Future undo and redo operations should create new filesystem changes.

They must not rewind replica identities, operation sequences or synchronization journals.

Restoring an earlier state must use the existing conflict-safe application machinery.

Example future interface:

```bash
fileroach log
fileroach checkpoint -m "before refactor"
fileroach restore <revision>
fileroach undo
fileroach redo
```

Do not commit to these commands in v0.1.

### 15.7 History configuration

Keep future history configuration minimal.

A potential design:

```toml
[history]
enabled = true
max_size = "5GiB"
```

This is illustrative, not part of the v0.1 configuration schema.

Do not expose checkpoint algorithms, chunk sizes, compaction intervals or internal storage formats.

History retention must be bounded and transparent.

Deleting a working file does not necessarily remove its historical copies. Future history must document this privacy implication and provide explicit purging.

---

## 16. Transfer efficiency

Optimize latency, bandwidth, CPU, memory and disk consumption together.

### 16.1 Small-file fast path

For small files, send metadata and content together.

Avoid unnecessary negotiation round trips.

Typical workloads include:

- Source code.
- Markdown.
- Configuration.
- Small JSON files.

Select thresholds internally based on measurements.

### 16.2 Burst transfers

Coding agents and build tools may modify hundreds of files rapidly.

Use:

- Adaptive batching.
- Reusable buffers.
- Bounded concurrency.
- Batched journal commits.
- Amortized metadata operations.
- Grouped durability operations where safe.

An isolated edit should not wait for a large fixed batching window.

A burst should not require one connection, subprocess or durability barrier per file.

### 16.3 Large-file differential transfers

Evaluate:

- Fixed-size blocks.
- Rolling-checksum delta algorithms.
- Content-defined chunking.

Choose the simplest implementation that satisfies measured requirements.

Existing working files may serve as sources for reusable content.

Do not introduce a permanent historical content store solely for differential transfers.

Verify reconstructed content cryptographically.

### 16.4 Append-heavy files

Optimize files that grow through appends.

Examples include agent transcripts, JSONL, logs and event histories.

When a common prefix is verified, transfer only the new tail or equivalent minimal differential data.

Do not infer append-only behavior solely from file size.

Fall back safely when the file is:

- Rewritten.
- Truncated.
- Rotated.
- Modified earlier in its contents.

Measure hashing and prefix-verification overhead, not only bandwidth savings.

### 16.5 Transfer prioritization

Large transfers must not block interactive changes.

Use bounded data frames.

Allow small-file updates, control messages and acknowledgments to make progress between bulk frames.

Apply backpressure before excessive data enters socket buffers.

Prevent bulk transfer starvation.

### 16.6 Compression

Use adaptive compression.

Avoid unnecessary compression of:

- Very small messages.
- Already compressed data.
- Incompressible content.

Measure CPU cost against actual network savings.

### 16.7 Deduplication

Avoid transferring content already verified to exist at the destination.

Reuse matching files or chunks when practical.

Do not require retaining historical data to obtain deduplication benefits.

---

## 17. Resource efficiency

Resource efficiency is a first-class requirement.

The synchronizer should consume negligible resources compared with the application using the workspace.

### 17.1 Memory

- Stream manifests and large files.
- Bound queues and buffers.
- Limit hashing concurrency.
- Limit compression concurrency.
- Avoid duplicate filesystem representations.
- Avoid reading entire large files into memory.
- Use compact metadata.
- Avoid unbounded caches.

Memory usage must not scale with total transferred file bytes.

### 17.2 CPU

- Event-driven operation.
- No busy waiting.
- No unnecessary filesystem traversal.
- Avoid rehashing unchanged files.
- Coalesce superseded changes.
- Use optimized hashing implementations.
- Avoid redundant compression.
- Adapt concurrency to available resources.

### 17.3 Disk

- Use native files as the primary content store.
- Do not retain a second complete workspace copy by default.
- Keep metadata compact.
- Reclaim completed staging files.
- Preserve unresolved conflicts.
- Compact acknowledged recovery operations.
- Avoid excessive durability barriers.

### 17.4 Idle operation

An unchanged workspace should become effectively idle.

The process should spend most of its time waiting for filesystem notifications, transport events or scheduled verification.

No mandatory service should remain running when no session is active.

---

## 18. Persistent metadata and durability

Store internal metadata in user-owned application data directories outside synchronized roots.

Persist only what is necessary for:

- Workspace identity.
- Replica identity.
- Root identity.
- File metadata.
- Content identities.
- Common baselines.
- Pending operations.
- Acknowledgment tracking.
- Conflicts.
- Crash recovery.

Use an embedded transactional database or equivalent established persistence mechanism.

Do not build a custom database unless measurements demonstrate that established options cannot satisfy the requirements.

### 18.1 Durability levels

Distinguish:

1. Bytes received.
2. Content verified.
3. Content installed.
4. Content durably committed under the supported filesystem guarantees.
5. Progress acknowledged.

Do not conflate these states.

Recovery must account for crashes between filesystem mutation and metadata mutation.

### 18.2 Flush

`fileroach flush` establishes a defined synchronization barrier.

It must:

- Establish a boundary of observed changes.
- Reconcile relevant dirty state.
- Wait for the included changes to be applied and durably acknowledged.
- Report conflicts, disconnection or timeout.

A successful flush does not imply that arbitrary external applications have stopped writing.

It is not a globally atomic multi-file transaction.

Example:

```bash
fileroach flush && npm test
```

Higher-level software may use flush as part of checkpointing, migration or execution workflows.

---

## 19. Application and agent state

Fileroach must remain application-independent.

A coding agent is simply another application reading and writing files.

### 19.1 Example configuration

```toml
remote = "ssh://devbox/workspace"

[roots.files]
local = "./project"
remote = "project"

[roots.sessions]
local = "./sessions"
remote = "sessions"
direction = "receive"
```

Root names are arbitrary.

Applications can arrange their state into workspace-scoped directories using their own settings or environment variables.

### 19.2 What Fileroach must not understand

Do not parse:

- Claude Code transcripts.
- Codex databases.
- OpenCode schemas.
- Agent memories.
- Tool-call records.
- Conversation histories.

Application-specific recipes may exist outside the core.

### 19.3 Consistency limitations

File synchronization does not guarantee application-level consistency.

Do not automatically synchronize active databases and claim they are transactionally valid.

Do not automatically copy entire application configuration directories containing credentials.

Applications requiring consistent state must use their own backup, export or shutdown mechanisms.

Directional roots are useful for single-writer application state, but Fileroach does not itself enforce application writer ownership.

Higher-level tooling remains responsible for session handoff and process coordination.

---

## 20. Filesystem compatibility

Initially support:

- Regular files.
- Directories.
- Empty directories.
- File creation.
- File modification.
- File deletion.
- Directory deletion.
- Renames.
- Executable-bit preservation.
- Safe relative symbolic links.

Do not follow symbolic links during traversal.

Reject or report:

- Device files.
- Named pipes.
- Unix sockets.
- Unsafe symbolic links.
- Unsupported filesystem objects.

Hard links may be represented as independent files in v0.1.

Do not initially replicate:

- Ownership.
- Privileged mode bits.
- ACLs.
- Arbitrary extended attributes.

Handle:

- Case-sensitive and case-insensitive filesystems.
- Unicode filename normalization.
- Unsupported filenames.
- File-to-directory replacement.
- Directory-to-file replacement.

Never silently overwrite distinct source files that collide on a destination filesystem.

---

## 21. Security

Security is part of the initial architecture.

### 21.1 Authentication

Use authenticated transports.

SSH must respect normal host verification.

TLS must validate certificates.

Exposed network endpoints must require explicit session authentication.

Use established cryptographic implementations.

Do not invent custom encryption or authentication protocols.

Protect credentials from logs, configuration output and synchronization messages.

### 21.2 Authorization

Peers may access only explicitly authorized roots.

A peer must not be able to:

- Expand its filesystem access.
- Read arbitrary absolute paths.
- Write outside authorized roots.
- Follow symlinks outside authorized roots.
- Execute arbitrary commands through synchronization messages.
- Modify internal metadata through synchronized paths.

Use filesystem confinement techniques that protect against path traversal and symlink races.

String-based path normalization alone is insufficient.

### 21.3 Untrusted protocol input

Validate:

- Frame lengths.
- Message sizes.
- Paths.
- File and chunk sizes.
- Metadata.
- Operation identities.
- Protocol versions.
- Compression expansion.
- Resource consumption.

Malformed input must not cause crashes or unbounded allocations.

### 21.4 Trust boundaries

Synchronizing a workspace authorizes another endpoint to access selected files and potentially modify them.

Fileroach is not a sandbox against arbitrary applications running with the same OS-user permissions.

Do not automatically execute received scripts, hooks or configuration.

Explicitly document the trust model.

---

## 22. Protocol

Design a compact, versioned binary protocol.

Use explicit framing with bounded message sizes.

### 22.1 Required capabilities

- Protocol negotiation.
- Authentication binding.
- Workspace identification.
- Replica identification.
- Root mapping.
- Capability negotiation.
- Initial manifest exchange.
- Incremental changes.
- Content transfer.
- Differential transfer.
- Directory operations.
- Deletions.
- Acknowledgments.
- Conflicts.
- Synchronization barriers.
- Error reporting.
- Connection liveness.

### 22.2 Principles

- No provider-specific messages in the core protocol.
- No application-specific messages.
- No mandatory historical storage semantics.
- Explicit version negotiation.
- Safe rejection of incompatible versions.
- Idempotent operations.
- Bounded allocations.
- Backpressure.
- Deterministic content verification.
- Efficient batching.

Document the wire format independently from Rust.

Provide protocol test vectors.

Future implementations should be possible without reverse-engineering Fileroach.

---

## 23. Evaluation methodology

Performance claims must be reproducible.

Do not declare success merely because Fileroach is written in Rust.

### 23.1 Baselines

Benchmark against:

- Tomo.
- Synx.
- Mutagen.
- Syncthing.
- rsync.

Add relevant newer competitors discovered during research.

Test default and appropriately tuned configurations.

Record:

- Exact versions and commits.
- Build settings.
- Hardware.
- Operating system.
- Filesystem.
- Network conditions.
- Ignore rules.
- Watcher settings.
- History settings.
- Durability guarantees.
- Compression settings.

Compare equivalent capabilities.

A one-shot rsync invocation is a bulk-transfer baseline, not a complete live synchronization competitor.

A tool retaining historical versions performs additional work. Account for this explicitly.

### 23.2 Reference datasets

| Dataset | Contents |
|---|---|
| Small | 1,000 files, 10 MiB |
| Standard | 20,000 files, approximately 200 MiB |
| Large | 100,000 files, approximately 1 GiB |
| Binary | 1 GiB deterministic high-entropy file |
| Append | 50 MiB initial file |
| Real repository | Pinned representative software repository |

Include mixed file sizes, nested directories, source code and executable files.

Generate deterministic fixtures.

### 23.3 Network profiles

| Profile | RTT | Bandwidth |
|---|---:|---:|
| Local | Minimal | Unrestricted |
| Nearby | 20 ms | 100 Mbps |
| Regional | 50 ms | 100 Mbps |
| Distant | 150 ms | 50 Mbps |
| Constrained | 100 ms | 10 Mbps |

Include:

- Connection interruptions.
- Latency jitter.
- Slow receivers.
- Interrupted bulk transfers.

Use controlled network impairment or a test proxy.

Privileged simulation is acceptable in isolated test environments. Fileroach itself must remain unprivileged.

### 23.4 Metrics

Measure:

- Save-to-arrival latency.
- Save-to-durable-acknowledgment latency.
- Cold synchronization time.
- Warm reconnect time.
- Convergence time.
- CPU time.
- Idle CPU.
- Idle RSS.
- Peak RSS.
- Disk bytes read.
- Disk bytes written.
- Network bytes transmitted.
- Metadata size.
- Binary size.
- Recovery time.

Use at least 1,000 iterations for small-file latency distributions.

Report p50, p95 and p99.

Run bulk tests multiple times.

Separate cold-cache and warm-cache measurements.

Measure idle resource consumption for at least 30 minutes, including normal scheduled verification.

Publish raw machine-readable results.

---

## 24. Performance targets

The following are initial engineering targets, not existing benchmark results.

Document reference hardware and filesystem before interpreting results.

### 24.1 Resources

| Metric | Target |
|---|---:|
| Stripped Linux executable | ≤ 10 MiB |
| Idle RSS, 10k files | ≤ 20 MiB per endpoint |
| Peak RSS, 100k files | ≤ 100 MiB per endpoint |
| Idle CPU | ≤ 0.1% of one logical core |
| Persistent metadata | ≤ 1 KiB per ordinary file on average |
| Permanent historical content duplication | None |
| Memory growth during prolonged idle | No sustained growth |
| Large-file transfer memory | Bounded independently of file size |

Account separately for external processes such as SSH.

### 24.2 Interactive latency

Measure save-to-arrival latency after the connection is established.

| Workload | Target |
|---|---:|
| Single 4 KiB edit, localhost p50 | ≤ 10 ms |
| Single 4 KiB edit, localhost p95 | ≤ 30 ms |
| Single 4 KiB edit, 50 ms RTT p95 | ≤ 100 ms |
| Single 4 KiB edit, 150 ms RTT p95 | ≤ 200 ms |
| 100 × 4 KiB edits, localhost | ≤ 500 ms |
| 1,000 × 4 KiB edits, localhost | ≤ 3 seconds |

Measure durable acknowledgment separately.

Latency of isolated edits should not increase materially with total workspace size.

### 24.3 Bulk synchronization

| Workload | Target |
|---|---|
| Initial 20k-file sync | Within 3× equivalent rsync time |
| Large-file sequential transfer | ≥ 70% of measured available application throughput |
| Identical pre-seeded workspace | No redundant file-content transfer |
| Warm unchanged reconnect | No redundant file-content transfer |
| Single-file rename | Reuse identical content where practical |

Measure provider provisioning separately.

### 24.4 Differential transfers

**Large binary modification**

Modify 1 MiB within a 1 GiB high-entropy file.

Targets:

- Transfer less than 2% of total file size, including differential metadata.
- Verify byte-identical reconstruction.
- Maintain bounded memory.
- Report CPU and disk overhead.

**Shifted content**

Insert 4 KiB near the beginning of a 100 MiB file.

Targets:

- Reuse most existing content.
- Transfer substantially less than the complete file.
- Measure rolling-checksum versus content-defined chunking trade-offs.

**Append-heavy file**

Start with a synchronized 50 MiB file.

Append 2 KiB on each of 100 iterations.

Targets:

- File-data payload no greater than 2× newly appended data.
- No repeated whole-file transmission.
- Report total protocol overhead.
- Report prefix-verification overhead.
- Handle rewrites, truncation and rotation correctly.

### 24.5 Transfer fairness

Transfer a 500 MiB file over a constrained connection while repeatedly modifying unrelated 4 KiB files.

Targets:

- Interactive p95 latency no greater than 2× unloaded baseline.
- Bulk transfer continues making progress.
- Memory remains bounded.
- No unbounded queue growth.

---

## 25. Correctness testing

Implement black-box tests against the actual executable.

Mocks alone are insufficient.

### 25.1 Basic synchronization

Test:

- Initial reconciliation.
- Creation and modification in both directions.
- Deletion.
- File and directory renames.
- Empty directories.
- Identical concurrent changes.
- Divergent concurrent changes.
- Executable-bit changes.
- Symbolic links.
- Ignore rules.
- Directional roots.
- Multiple roots.
- Overlapping-root rejection.

Verify resulting contents byte-for-byte.

### 25.2 Offline scenarios

Test:

- Local edits while disconnected.
- Remote edits while disconnected.
- Independent changes.
- Conflicting changes.
- Deletion versus modification.
- Repeated disconnections.
- Lost acknowledgments.
- Duplicate operations.

### 25.3 Replica replacement

Test:

- Fresh empty remote.
- Fresh populated remote.
- Remote destroyed after acknowledgment.
- Remote destroyed before acknowledgment.
- Metadata loss.
- Root loss.
- Old snapshot restored.
- Changed root path.
- Changed provider endpoint.

A fresh or ambiguous empty replica must not erase surviving data.

### 25.4 Filesystem edge cases

Test:

- Atomic editor saves.
- Rapid repeated writes.
- Modification during hashing.
- Modification during transfer.
- Modification during destination application.
- File/directory replacement.
- Permission-denied paths.
- Case collisions.
- Unicode filenames.
- Watcher overflow.
- Watcher exhaustion.
- Root replacement.
- Disk exhaustion.
- Large files.
- Many small files.

### 25.5 Fault injection

Inject process termination or network failure:

- Before transfer.
- During transfer.
- After verification.
- Before installation.
- After installation.
- Before metadata commit.
- After metadata commit.
- Before acknowledgment.
- After acknowledgment.

After restart:

- Recover or safely reconcile incomplete operations.
- Do not expose partially received replacement files.
- Preserve detected divergent contents.
- Prevent incorrect resurrection of deleted files.
- Do not require manual metadata repair.

Test the relevant durability failure model rather than relying exclusively on graceful shutdown.

### 25.6 Security tests

Test:

- Path traversal.
- Absolute paths.
- Symlink escapes.
- Symlink replacement races.
- Malformed frames.
- Oversized allocations.
- Compression bombs.
- Invalid hashes.
- Unauthorized roots.
- Invalid authentication.
- Unsupported versions.
- Duplicate and replayed messages.

### 25.7 Property-based testing

Create an independent synchronization state model.

Generate randomized sequences of:

- Creates.
- Writes.
- Deletes.
- Renames.
- Disconnects.
- Reconnects.
- Crashes.
- Conflicts.

Assert:

1. Conflict-free replicas converge after writes stop.
2. Detected divergent versions remain recoverable.
3. Ignored paths remain unaffected.
4. Duplicate operations are idempotent.
5. Unauthorized paths are never modified.
6. Missing baselines do not produce inferred deletions.
7. Completed operations do not cause unbounded metadata growth.

Use deterministic seeds and retain minimized failing scenarios.

---

## 26. History-readiness evaluation

The objective is to validate that future history can fit naturally into Fileroach without building it prematurely.

### 26.1 Test consumer

Implement a minimal development-only consumer of canonical changes.

Demonstrate that it can:

- Observe canonical creates, modifications and deletions.
- Identify changed content.
- Access captured versions when available.
- Observe a synchronization boundary.
- Detect missed events.
- Establish a new baseline after a gap.

Do not turn this consumer into a production historical content store.

### 26.2 Isolation requirements

| Test | Acceptance criterion |
|---|---|
| No consumer registered | Normal synchronization and recovery remain fully functional |
| Slow consumer | Synchronization continues without unbounded memory growth |
| Disconnected consumer | Recovery journal remains compactable |
| Captured version unavailable | Explicit gap or failure, never incorrect historical content |
| Process crash | Replication recovery does not depend on a history consumer |
| Repeated changes | No permanent historical duplication in v0.1 |
| Consumer queue overflow | Defined recovery or baseline mechanism |

Measure synchronization performance with and without the test consumer.

The disabled history foundation should have negligible overhead.

### 26.3 Future history acceptance criteria

When a historical retention module is eventually introduced, evaluate:

- Storage proportional to unique retained content.
- No duplicate content for unchanged checkpoints.
- Efficient append-heavy historical storage.
- No full workspace archive per checkpoint.
- Restoration without unbounded journal replay.
- Crash-safe checkpoint publication.
- Safe garbage collection.
- Bounded storage growth.
- Conflict-aware restoration.
- Synchronization independent of history.

An initial future target is no more than 10% additional p95 interactive latency when history is enabled on the representative source-code workload.

These are future evaluation requirements, not v0.1 implementation requirements.

---

## 27. UX evaluation

A fast implementation with confusing configuration does not satisfy the product requirements.

### 27.1 First-use test

A developer unfamiliar with Fileroach should be able to:

1. Install one executable.
2. Synchronize with a reachable remote machine.
3. Edit files on either side.
4. Observe synchronization.
5. Disconnect and reconnect.

The basic workflow should not require editing a configuration file.

### 27.2 Configuration comprehension

A developer reading a multi-root configuration should be able to predict:

- Which files synchronize.
- Where they appear.
- Which direction changes propagate.
- Which paths are ignored.
- What happens during conflicting changes.

No knowledge of synchronization algorithms should be necessary.

### 27.3 Replacement test

Destroy a disposable environment after synchronizing workspace changes.

Attach a new environment.

The user should not need to:

- Enable ephemeral mode.
- Select a restoration algorithm.
- Manipulate internal replica identities.
- Create an archive.
- Push a Git commit.

The surviving workspace should be safely rehydrated.

### 27.4 Composability test

An external application must be able to:

- Launch Fileroach.
- Observe machine-readable status.
- Wait for convergence.
- Execute its own application workflow.
- Stop synchronization.

Demonstrate this using a small external script.

---

## 28. Implementation phases

### Phase 0 — Research and validation

Deliver:

- Prior-art review.
- Transport experiments.
- Rust dependency evaluation.
- Benchmark harness.
- Independent correctness model.
- Initial architecture decisions.

Validate real SSH, Docker and Vercel connectivity early.

Do not postpone provider feasibility until the synchronization engine is complete.

### Phase 1 — Correct replication

Implement:

- Standalone executable.
- Two replicas.
- Stdio transport.
- Native filesystem traversal.
- Initial reconciliation.
- Whole-file transfers.
- Persistent baseline.
- Canonical changes.
- Recovery journal.
- Conflict detection.
- Atomic application.
- Native watchers.
- Offline recovery.

Deliver black-box correctness tests.

### Phase 2 — Live workspaces

Implement:

- Multiple arbitrary roots.
- Directional synchronization.
- TOML configuration.
- Ignore rules.
- Replica replacement.
- Structured status.
- Flush barriers.
- Secure network transport.
- Provider integration examples.

Validate the primary end-user experience.

### Phase 3 — Performance optimization

Implement optimizations justified by measurements:

- Incremental scanning.
- Metadata caching.
- Adaptive batching.
- Small-file fast path.
- Differential transfers.
- Append optimization.
- Compression.
- Transfer prioritization.
- Bounded concurrency.
- Batched durability operations.

Profile before optimizing.

Avoid complexity without demonstrated benefit.

### Phase 4 — Extensibility and hardening

Validate:

- Canonical change consumer boundary.
- History-independent synchronization.
- Fault recovery.
- Security.
- Resource bounds.
- Cross-platform behavior.
- Reproducible competitive benchmarks.

Publish release binaries and documentation.

### Future phase — Optional history

Potentially implement:

- Portable content retention.
- Efficient checkpoints.
- History inspection.
- Restoration.
- Undo/redo.
- Workspace branching.
- Native filesystem snapshot integrations.

Do not begin this phase until the core synchronization engine satisfies its requirements.

---

## 29. Suggested repository structure

```text
fileroach/
├── Cargo.toml
├── crates/
│   ├── fileroach-cli/
│   ├── fileroach-core/
│   ├── fileroach-protocol/
│   └── fileroach-transport/
├── examples/
│   ├── ssh/
│   ├── docker/
│   ├── vercel/
│   └── change-consumer/
├── tests/
│   ├── integration/
│   ├── scenarios/
│   └── fault-injection/
├── benchmarks/
├── docs/
│   ├── SPEC.md
│   ├── prior-art.md
│   ├── architecture.md
│   ├── protocol.md
│   ├── security.md
│   └── benchmarks.md
└── README.md
```

This structure is illustrative.

Prefer fewer crates and simpler interfaces when additional separation is not justified.

---

## 30. Deliverables

The implementation agent must produce:

1. Working Rust source code.
2. Standalone Linux and macOS executables.
3. Minimal CLI.
4. Configuration documentation.
5. Protocol documentation.
6. Unit tests.
7. Property-based tests.
8. End-to-end tests.
9. Fault-injection tests.
10. Security tests.
11. Reproducible benchmarks.
12. Raw benchmark results.
13. Competitive comparisons.
14. SSH and Docker examples.
15. A validated Vercel integration example.
16. A minimal change-consumer example.
17. Architecture decision records.
18. Security and limitations documentation.
19. Concise installation and usage instructions.

Do not substitute mock demonstrations for working synchronization.

---

## 31. Release gates

### Correctness

- Mandatory correctness tests pass.
- Offline changes reconcile safely.
- Detected conflicts are preserved.
- Replica replacement cannot erase surviving data.
- Interrupted transfers recover correctly.
- No known path-confinement violations.

### Performance

- Interactive synchronization is demonstrably real-time.
- Idle resource usage is low.
- Large transfers do not block small edits.
- Differential transfers provide measurable savings.
- Resource consumption remains bounded.
- Benchmark results are published.

### Simplicity

- The basic workflow requires one command.
- Configuration is optional.
- Root names are user-defined.
- No mandatory daemon.
- No privileged access.
- No application-specific concepts.
- No provider-specific semantics in the core.

### Portability

- Linux and macOS are validated.
- SSH, Docker and a real Vercel Sandbox are validated.
- Core behavior remains consistent across transports.
- No Fileroach-operated infrastructure is necessary.

### Extensibility

- Synchronization remains independently useful.
- Canonical changes can be consumed externally or by future modules.
- Recovery is independent of history.
- No mandatory historical content store exists.
- Future checkpointing does not require replacing the synchronization model.

Correctness and security failures are release blockers.

Any missed quantitative performance target must be documented with measurements, profiling evidence and a proposed correction.

Do not silently relax requirements or present untested behavior as supported.

---

## 32. Engineering invariants

1. The workspace is independent of compute.
2. Files remain ordinary files.
3. The core does not interpret application data.
4. Detected divergent work must never be silently discarded.
5. Missing state is not evidence of intentional deletion.
6. Users should not configure synchronization algorithms.
7. Resource consumption must remain bounded.
8. Synchronization must work without historical retention.
9. Recovery journals must remain compactable.
10. Historical features must not become dependencies of replication.
11. Every optimization must preserve correctness.
12. No mandatory centralized infrastructure.
13. No mandatory privileged operations.
14. Prefer established libraries to custom cryptography and storage machinery.
15. Optimize measured bottlenecks.
16. Do not add abstractions before they are necessary.
17. Preserve native application filesystem performance.
18. Performance is a feature. Predictability is a guarantee.

---

## 33. Instructions to the implementation agent

Treat this specification as the product requirements.

Before writing substantial implementation code:

1. Study relevant prior art, including recent competitors.
2. Identify contradictions, ambiguities and correctness risks.
3. Write a concise technical design.
4. Establish the benchmark harness.
5. Implement an independent correctness model.
6. Validate transport feasibility.
7. Implement the smallest correct synchronization engine.
8. Measure actual performance.
9. Optimize measured bottlenecks.
10. Run the complete acceptance suite.
11. Document remaining limitations.

Make independent implementation decisions where appropriate.

Do not introduce unnecessary services, dependencies, configuration settings or product abstractions.

Do not build a historical content store merely because future history is desirable.

When choosing architectural alternatives, prefer the solution that satisfies correctness, resource efficiency, simplicity and composability with the least machinery.

Maintain a record of important technical decisions and their supporting evidence.

The goal is not to recreate Syncthing, Mutagen, Tomo or the original Bento.

The goal is to establish a minimal, exceptionally efficient primitive for live workspaces across arbitrary compute environments.

---

## 34. Definition of success

A developer can synchronize a workspace with a laptop, remote server, container or sandbox using the same mental model and nearly identical commands.

A coding agent can operate on its ordinary filesystem while Fileroach replicates its work in real time.

Replacing an environment feels like reconnecting rather than restoring a backup.

Fileroach consumes negligible resources during normal operation.

Other developers can build checkpointing, agent portability, history, sandbox orchestration and application recovery on top of the synchronization primitive.

The core remains independently useful without any of those extensions.

Fileroach should feel like a dependable systems utility, not an infrastructure platform.

**Fileroach — Live workspaces, anywhere.**
