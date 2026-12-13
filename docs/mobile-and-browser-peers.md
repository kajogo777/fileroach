# Android, iPhone and browser peers

Design proposal. The current build supports macOS and Linux.

Start with **Sync now**. Pair one device to a reachable desktop or server, download a workspace, edit offline, then reopen the app to reconcile. Keep a private, persistent copy on the device. Show the last confirmed checkpoint, pending edits and conflicts. If interrupted, reconnect and recover before displaying success. An always-on phone listener is unnecessary.

There are two independent product decisions.

* **Where is the working copy?** A private replica works for a built-in editor or previewer. Editing a folder directly in another app requires integration with that folder's provider. Import and export are explicit copies.
* **How many replicas share a tree?** Today each root names one peer. [Configuration](../README.md#one-config-for-several-peers-and-roots) rejects duplicate and nested local roots. A laptop paired to a phone on one directory and a browser on another fits today. Syncing the *same* laptop directory to both needs a separate multi-peer design. That design must retain per-peer baselines and deletion history for offline devices, serialize overlapping installs and reconcile concurrent edits. Keep the overlap check.

## What carries over

| Existing boundary | Implication |
| --- | --- |
| [WebSocket transport](../crates/fileroach/src/network.rs) and [secure channel](../crates/fileroach/src/secure.rs) | The HTTPS route already uses WSS. A TLS proxy can forward bytes to the native listener. Keep approved device keys and Noise IK through the proxy. A browser needs a reachable WSS endpoint with a trusted certificate. |
| [Session setup](../crates/fileroach/src/native.rs) | The dialer usually drives reconciliation, but recovery or history can reverse the roles. Even a receive-only device can be coordinator. A minimal client that only issues downloads cannot safely join arbitrary sessions. |
| [Protocol v19](protocol.md) and [peer policy](peer-sync.md) | Preserve both sides' direction and ignore rules, verified content, expected destination checks, receipts and checkpoints. Existing optional capabilities concern transfer optimizations. Negotiate any narrower storage or role contract explicitly before mutation. |
| [SDK](../crates/fileroach/src/lib.rs) and [CLI](../crates/fileroach-cli/src/main.rs) | The SDK owns authenticated session setup. The core still requires macOS or Linux. |
| [Workspace](../crates/fileroach-core/src/workspace.rs), [journal](../crates/fileroach-core/src/journal.rs) and [observer](../crates/fileroach-core/src/observer.rs) | Physical directory identity, confined file descriptors, atomic exchange and exclusive rename, redb state, Unix sockets and OS watchers are embedded in the implementation. A generic read/write interface would lose critical guarantees. |

## Native mobile path

1. Adapt the existing Rust SDK one-shot session to mobile. Accept an explicit private state directory, workspace, approved key, endpoint, root mapping, policy, identity provider and cancellation signal. Return progress, conflicts and checkpoint status. Keep SSH bootstrap, self-update, process signals and CLI control sockets outside. Exercise this on desktop first.
2. Expose a small Swift/Kotlin binding, for example with UniFFI. Run blocking work off the UI thread. Use a verified scan on open and resume. Remove the one-shot path's dependency on live watchers while retaining socket readiness and checks for edits during transfer.
3. Port the confined workspace on each OS. Test exclusive create, exchange with a racing edit, directory sync, locking, case and Unicode aliases, physical root identity after restart and journal recovery. Verify syscall availability on real devices. If a primitive is missing, fail closed until a recoverable alternative is tested. A delete followed by rename risks losing an independent edit.
4. Pair by exchanging public keys and root names, optionally with QR codes. Verify both ends and scope approval to one root. Protect the existing X25519 secret with a wrapping key in [Android Keystore](https://developer.android.com/privacy-and-security/keystore) or store it in [iOS Keychain](https://developer.apple.com/documentation/security/storing-keys-in-the-keychain). Keep keys and journals outside exported data. Give each installation its own key and allow revocation.

**Android first.** Use [internal app files](https://developer.android.com/training/data-storage/app-specific) for the replica. Start foreground transfers and evaluate [user-initiated transfer jobs](https://developer.android.com/develop/background-work/background-tasks/uidt) for long runs. Later use the [Storage Access Framework](https://developer.android.com/training/data-storage/shared/documents-files) for selected trees. Persist the grant where possible. Document URIs and provider-specific operations cannot be passed to the current path-based workspace. Start with import/export and check for external changes before overwriting.

**iPhone next.** Keep the replica in the app container. Use the [directory picker](https://developer.apple.com/documentation/uikit/providing-access-to-directories), security-scoped bookmarks and [coordinated access](https://developer.apple.com/documentation/foundation/nsfilecoordinator) for Files integration. Handle expired grants, unavailable cloud content and canceled reads. Use [continued processing](https://developer.apple.com/documentation/BackgroundTasks/performing-long-running-tasks-on-ios-and-ipados) where available for work begun by the user. Treat suspension at any point as an expected disconnect.

## Browser path

Use a dedicated worker and the [origin private file system](https://developer.mozilla.org/en-US/docs/Web/API/File_System_API/Origin_private_file_system) (OPFS). This gives the web app its own offline workspace. Provide an in-app file list, editor and export. A user-visible folder via [showDirectoryPicker](https://developer.mozilla.org/en-US/docs/Web/API/Window/showDirectoryPicker) is an optional integration with limited browser support.

**First experiment** — pair a browser with a test listener, complete Noise and encrypted setup, then transfer a small fixture into OPFS and verify its hash after reload. Use a disposable isolated root. Do not acknowledge a durable sync in this experiment. Prove the following pieces separately.

* **Wire compatibility.** Extract portable framing, paths, hashes and protocol types into Rust suitable for WASM. Test the Noise implementation and secure randomness on WASM. Replace the Unix stream bridge with an incremental byte decoder. The current WebSocket limit is 64 KiB per message, Noise plaintext records are at most 32 KiB, and a reconciliation control frame can be 8 MiB. Split outbound messages and test arbitrary fragmentation and coalescing. Bound queued bytes and outstanding reads because [WebSocket lacks receive backpressure](https://developer.mozilla.org/en-US/docs/Web/API/WebSockets_API). Abort and reconnect on overflow.
* **Publication and recovery.** Use one [Web Lock](https://developer.mozilla.org/en-US/docs/Web/API/Web_Locks_API) per replica across tabs. Stage content as immutable OPFS objects, verify and [flush](https://developer.mozilla.org/en-US/docs/Web/API/FileSystemSyncAccessHandle/flush) them, then publish a manifest revision and receipt in one metadata transaction, for example in IndexedDB. Recheck the expected revision inside that transaction. OPFS and IndexedDB have no joint commit. On restart verify references, quarantine incomplete generations and collect only unreachable objects after recovery. Test durability before promising native-equivalent acknowledgments.
* **Storage loss.** Check quota including staging space, request [persistent storage](https://developer.mozilla.org/en-US/docs/Web/API/Storage_API/Storage_quotas_and_eviction_criteria) and handle refusal. Clearing site data can still remove the replica and credentials. Missing markers, an incomplete listing or lost access must never produce a delete list. Require recovery or explicit re-pairing and a fresh baseline. Warn that unsynced local edits can be lost.
* **Trust.** Use a dedicated HTTPS origin with restricted scripts and an allowlist of browser origins on the WSS ingress. Keep peer authentication independent of Origin. A compromised app origin can use an unlocked identity and read files. Start with a session key approved for the experiment. Resolve persistent key protection and revocation before shipping.
* **Scope.** Start with regular files and directories. Preserve executable metadata separately where needed. Reject unrepresentable entries or name collisions before writes. Never silently drop symlinks or reinterpret them as files. For a reduced peer, negotiate support on both sides and refuse sessions requiring unsupported recovery roles. Otherwise implement both v19 roles.

## Release gates

| Milestone | Evidence needed |
| --- | --- |
| Desktop embedding | The CLI and embedded caller reconcile identical fixtures in either coordinator role, including after interruption. Reuse [native peer tests](../tests/native_peers.py) and [fault boundaries](../tests/fault_boundaries.py). |
| Android, then iPhone | On-device create, edit, rename, delete, simultaneous edits, full disk, forced termination before and after install, and resume after a lost acknowledgment. Verify both contents and the shared checkpoint. |
| Browser replica | Run against desktop Chromium, Firefox, Safari and iPhone Safari. Test reload during each commit step, two tabs, quota exhaustion, cleared storage, stale web client version and recovery with the native side driving. |
| External folders | Revoke permission, move the tree, take the provider offline and edit externally during export. No uncertain scan may propagate a deletion. Keep providers that lack safe replacement on explicit import/export. |

The [desktop embedding test](../crates/fileroach-cli/tests/embedded.rs) exercises the one-shot API against the CLI and supplies a reference peer for the browser experiment.
