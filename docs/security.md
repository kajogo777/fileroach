# Trust and safety

An authorized peer can read and modify selected workspace paths. Treat the endpoint and transport as part of the trust boundary. An SSH peer uses OpenSSH host verification. A network peer presents a random 32-byte bearer token and validates the public TLS certificate. Pass the network origin explicitly to `fileroach sync`. Fileroach listeners on non-loopback addresses require a trusted HTTPS proxy in front of them. Restrict backend socket access to the proxy because the WebSocket between the proxy and the agent uses plaintext.

Workspace traversal uses scoped directory handles and opens each directory without following symlinks. Relative symlinks may be synchronized as link entries. Fileroach never follows them during traversal. The synchronization protocol cannot execute received content or expand its authorized base directory.

Review the workspace root before sharing it. Built-in exclusions cover Fileroach state, Git metadata, common environment files, and conventional credential directories. A requested remote root must pass those exclusions as well. Configured local roots must resolve within the selected workspace. Application-specific tokens elsewhere in an authorized workspace may still synchronize. The agent requires that its `.bento` state directory belong to its effective user and allow writes by that user alone.

Fileroach revalidates staged content and destination state before reporting an acknowledged change. If an application continues writing through a descriptor to a replaced inode, the filesystem cannot redirect those writes into the new file. Use application coordination for state that requires transactional consistency, including live databases.

An external process may move a directory while a session is using it. Fileroach verifies workspace identity when refreshing and applying changes and stops destructive reconciliation when it no longer sees the same root. The batch installer also reopens destination directories before publication and again before acknowledging the batch to check that their identities still match. Atomic exchange requires compatible filesystems and staging on the destination filesystem.
