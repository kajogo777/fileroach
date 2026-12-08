# Prior art and design decisions

| Project | Relevant design | Fileroach implications |
| --- | --- | --- |
| [Tomo](https://github.com/jakequist/tomo) | Foreground Rust sync over SSH with native watching and recoverable file history. The project publishes [local benchmarks](https://tomo-sync.dev/docs/benchmarks.html) with its workload and versions. | Compare live latency and seed time on identical workloads. Keep history optional and test replacement of the peer directly. |
| [Mutagen](https://mutagen.io/documentation/synchronization/) | Three-way reconciliation, safe directional modes, agent provisioning, and a local session daemon. | Adopt the three-way model and explicit divergence. Keep sync usable in the foreground without a daemon. |
| [Synx](https://github.com/Muvon/synx) and [Duet](https://github.com/toxicwind/duet) | Small SSH sync tools exploring watcher-driven operation, differential transfers, and direct CLI configuration. | Include newer tools in performance comparisons. Test behavior under divergent edits separately from transfer speed. |
| [Syncthing](https://docs.syncthing.net/specs/bep-v1.html) | Block exchange and persistent indexes across a device mesh. | Reuse verified content and negotiate versioned capabilities. Start with an explicitly authorized pair. |
| [rsync](https://github.com/rsyncproject/rsync) | A one-shot bulk and differential transfer engine with rolling checksums. | Use it as a seed benchmark and evaluate split-resistant transfer strategies. |
| [Seafile](https://github.com/haiwen/seafile) | Content-addressed file and tree representations. | Keep stable content identities independent of paths and avoid retaining an extra content store in the sync engine. |
| [LayerFS](https://github.com/Ephemeral-AI-Lab/layerfs), [AgentFS](https://github.com/tursodatabase/agentfs), and [openWorkspace](https://github.com/opendb-ai/openWorkspace) | Workspace persistence, application state, and generations. | Keep Fileroach out of the application's filesystem I/O path. Distinguish an older or replaced replica from intentional change. |
| [Cloudflare Computer](https://github.com/cloudflare/computer), [FXS](https://github.com/fazxes/fxs), and [Vercel upcli](https://github.com/vercel-labs/upcli) | Sandbox and agent workflows coupled to provider connectivity. | Verify those capabilities with a thin integration that launches the same Fileroach agent. Keep provider SDKs out of the engine. |
| [Original Bento](https://github.com/kajogo777/bento) | Portable OCI checkpoints capture layer-oriented workspace state. | Treat live replication as a native filesystem operation and leave historical packaging to a future consumer. |

Git and Jujutsu offer useful models for stable identities and reversible operations. Restic and Borg represent retained history with deduplicated data. APFS, Btrfs, and ZFS can publish filesystem snapshots. Those designs inform a future optional consumer. The sync engine can operate on native files and a compact operation journal.

Fileroach uses Apache-2.0. The projects in the comparison run as separate tools in the benchmark harness. Fileroach does not include their engines. Evaluate the license of every embedded dependency and release artifact independently of the benchmark tool licenses.

Vendor-published benchmarks establish the authors' reported measurements and setup. The OrbStack runner produces raw results for Fileroach and external binaries on the same fixture and machine pair.
