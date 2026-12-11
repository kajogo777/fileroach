# Trust and safety

An authorized peer can read and modify selected workspace paths according to the paired root's effective direction and exclusions. Every connection uses the same mutually authenticated Noise IK session. Fileroach verifies the approved public key before exchanging any root details. SSH forwarding also verifies the SSH host and HTTPS also verifies the proxy certificate. The application payload remains encrypted on the hop from an HTTPS proxy to the listening peer.

A network listener allows up to 16 incomplete handshakes. Each has five seconds total for carrier setup, key confirmation, and root authorization. The workspace lock permits one writer per root. Client scans and cached peer manifests each have a one-million-entry limit and a 256 MiB limit on accounted entry data. The byte limit includes paths and symlink targets.

During sync, Fileroach checks the configuration file every 200 ms. A change to its values or loss of access closes all sessions under that config. Fix or update the file, then restart sync to apply it. Work that has already passed its publication check can finish through normal journal recovery.

Workspace traversal uses scoped directory handles and opens each directory without following symlinks. Relative symlinks may be synchronized as link entries. Fileroach never follows them during traversal. The synchronization protocol cannot execute received content or expand its authorized base directory.

Review the workspace root before sharing it. Bootstrapping adds `.git`, `.env`, and `.env.*` to the local root's `ignore` list. Paths such as `.ssh` are eligible for sync unless explicitly excluded. Keep the application state directory outside shared roots. Fileroach excludes its own workspace metadata and configuration and requires that `.fileroach` belong to its effective user and allow writes by that user alone.

Fileroach revalidates staged content and destination state before reporting an acknowledged change. If an application continues writing through a descriptor to a replaced inode, the filesystem cannot redirect those writes into the new file. Use application coordination for state that requires transactional consistency, including live databases.

Staging checks usable filesystem space before accepting file data and rechecks during large transfers. The reserve is the smaller of 1% of filesystem capacity and 64 MiB. Set `FILEROACH_MAX_STAGING_BYTES` in the receiving process to impose a lower limit on the logical size of one staged file or batch. Separate workspaces on a shared filesystem can consume space concurrently. Use filesystem quotas when the reserve must be enforced across processes.

An external process may move a directory while a session is using it. Fileroach verifies workspace identity when refreshing and applying changes and stops destructive reconciliation when it no longer sees the same root. The batch installer also reopens destination directories before publication and again before acknowledging the batch to check that their identities still match. Atomic exchange requires compatible filesystems and staging on the destination filesystem.

The installer, updater, and peer bootstrapping verify the release checksum manifest with a pinned public key before using its archive digests. The signing job holds the private key separately from the job that uploads release assets. This protects against replacement of release assets. Trust in the signing job and the installed executable or HTTPS installer remains necessary. The peer binary cache is scoped to the signing key and release version.
