# Trust and safety

## Who can read synced files?

Fileroach encrypts the sync session between the two paired Fileroach processes. For example, an HTTPS proxy can terminate TLS and pass the connection to the listening process. The proxy still sees encrypted file names, contents and sync messages. It can observe addresses, traffic sizes and timing, delay traffic or disconnect the peers. The peers reject altered messages.

- **Pairing.** `fileroach bootstrap ssh://user@host/path` relies on a trusted SSH login and a verified SSH host key to install the remote program and exchange public keys. If you configure peers manually, verify their public keys through a trusted channel. Accepting a substituted key would pair you with the wrong peer.
- **Connecting.** Every direct TCP connection, SSH forward and HTTPS WebSocket uses the same [Noise IK handshake](https://noiseprotocol.org/noise.html). Each side checks the other's configured public key and confirms the session keys before exchanging folder names. SSH forwarding also verifies the SSH host key, and HTTPS verifies the proxy certificate.
- **Sharing.** A valid peer key alone does not authorize every folder. The receiver checks the key and both root names against the configured pair. Direction and exclusion rules limit what can be read or changed through sync.

Both endpoints have access to plaintext. An agent with write access can still delete shared files. A compromised machine, a stolen peer key or a separate SSH login with wider access can defeat the protections you expect from sync permissions. Transport encryption does not encrypt files or history on disk.

## How this compares

All five setups in the [comparison](performance-progress.md#landing-page-comparison) encrypt traffic. [Tomo](https://tomo-sync.dev/docs/how-it-works.html), [Mutagen](https://mutagen.io/documentation/transports/ssh/) and [rsync](https://download.samba.org/pub/rsync/rsync.1) used SSH to authenticate the destination host and the connecting user. The SSH client and destination SSH server handle plaintext. An ordinary [SSH jump host](https://man.openbsd.org/ssh#J) forwards the inner encrypted connection to that server.

Fileroach authenticates the sync peer separately from the transport. After trusted pairing, a proxy that redirects a connection to another machine cannot make that machine pass the peer check without the approved private key. [Syncthing](https://docs.syncthing.net/users/security) has a similar trust boundary. It checks TLS certificate fingerprints against device IDs and keeps sync data encrypted through its relays.

## Workspace and process safeguards

A network listener allows up to 16 incomplete handshakes. Each has five seconds total for carrier setup, key confirmation, and root authorization. The workspace lock permits one writer per root. Local scans, cached peer manifests and offline change sets each have a one-million-entry limit and a 256 MiB limit on accounted entry data. The byte limit includes paths and symlink targets. Linux switches to polling above 65,536 subdirectory watches.

During sync, Fileroach checks the configuration file every 200 ms. Live sync validates edits and revokes affected sessions before starting replacements. An invalid edit or failed listener bind leaves the previous permissions active. To revoke access immediately, stop sync if the reload is rejected. Keep configuration files writable only by trusted users. Loss of access stops sync, and one-shot sync stops on any change to configuration values. Work that has already passed its publication check can finish through normal journal recovery.

Workspace traversal uses scoped directory handles and opens each directory without following symlinks. Relative symlinks may be synchronized as link entries. Fileroach never follows them during traversal. The synchronization protocol cannot execute received content or expand its authorized base directory.

Review the workspace root before sharing it. Bootstrapping adds `.git`, `.env`, and `.env.*` to the local root's `ignore` list. Paths such as `.ssh` are eligible for sync unless explicitly excluded. Keep the application state directory outside shared roots. Fileroach excludes its own workspace metadata and configuration and requires that `.fileroach` belong to its effective user and allow writes by that user alone.

Fileroach revalidates staged content and destination state before reporting an acknowledged change. If an application continues writing through a descriptor to a replaced inode, the filesystem cannot redirect those writes into the new file. Use application coordination for state that requires transactional consistency, including live databases.

Staging checks usable filesystem space before accepting file data and rechecks during large transfers. The reserve is the smaller of 1% of filesystem capacity and 64 MiB. Set `FILEROACH_MAX_STAGING_BYTES` in the receiving process to impose a lower limit on the logical size of one staged file or batch. Separate workspaces on a shared filesystem can consume space concurrently. Use filesystem quotas when the reserve must be enforced across processes.

An external process may move a directory while a session is using it. Fileroach verifies workspace identity when refreshing and applying changes and stops destructive reconciliation when it no longer sees the same root. The batch installer also reopens destination directories before publication and again before acknowledging the batch to check that their identities still match. Atomic exchange requires compatible filesystems and staging on the destination filesystem.

The installer, updater, and peer bootstrapping verify the release checksum manifest with a pinned public key before using its archive digests. The signing job holds the private key separately from the job that uploads release assets. This protects against replacement of release assets. Trust in the signing job and the installed executable or HTTPS installer remains necessary. The peer binary cache is scoped to the signing key and release version.

## Durable sync with offline inboxes

An approved peer may offer encrypted offline delivery automatically on roots that permit sending. This lets the peer direct ciphertext to Amazon S3 or Vercel Blob even without local cloud credentials. The provider observes object sizes, request timing, addresses and opaque names. Peers exchange short-lived, exact-path upload URLs over the authenticated channel. Treat these URLs as bearer secrets. Anyone who obtains a URL can consume that slot, causing denial of service. Disabling the inbox stops new grants. Outstanding URLs can remain usable until expiry.

Each object uses a fresh one-way Noise K session bound to both peers' existing static keys and the object name. The authenticated body includes a baseline digest and length. Indexed inboxes also bind the contributing object numbers and cumulative change digest. This verifies the contents of a recovered checkpoint, but cannot prove that storage returned the newest checkpoint. Loss of the receiver's identity can make deliveries unrecoverable. Compromise of that key can expose retained ciphertext. The storage service can withhold or delete objects. A missing next object cannot prove that the sender finished writing. Keep inbox state private and never publish credentials or signed URLs in diagnostics.

See the [inbox threat model](inbox-threat-model.md) for trust boundaries, recovery tests, provider cost exposure and operational limits.
