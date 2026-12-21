# Symmetric peer sync behavior

This contract defines the first symmetric Fileroach release. Both peers start with `fileroach sync` and use one configuration format, one recovery journal format, and one encrypted peer protocol. The [engineering spec](SPEC.md) still governs native files, durability, conflicts, resource limits, and performance wherever this contract leaves them in place.

## Who this is for

The primary user is a developer or small engineering team with ordinary project files on a laptop and compute on a VM, workstation, container, or sandbox. They need local files while offline, fast updates while connected, and trustworthy recovery when a remote workspace goes away. Humans and tools use the same filesystem and CLI. Agent orchestration is a common workload.

| User story | Observable success |
| --- | --- |
| I want my laptop and private build box to share code, even though neither has a public IP. | I use the build box's tailnet name and a locally approved root. A native private listener works over either a direct or relayed tailnet route. |
| I move between networks and sometimes the other machine can reach me first. | Whoever can connect starts the session. The same edits, deletions, and conflicts result in either direction. |
| I run several agents against separate sandboxes. | One machine-wide config maps disjoint roots to several peers. A dead sandbox leaves progress on other roots intact. |
| I use a disposable sandbox with a signed-in provider CLI. | The integration bootstraps the sandbox and authorizes its root through that login. A replacement can be reseeded from a surviving copy. The public ingress forwards encrypted sync traffic. |
| I edit ordinary documents or data with tools that know nothing about Fileroach. | Offline changes remain usable. Restart and reconnect converge without assistance whenever the common state gives a safe answer. |
| I send source changes out and receive generated artifacts back. | Each root expresses direction relative to its local directory. Different directions use disjoint roots. Every transfer respects the receiving peer's policy. |
| I sync gigabytes of source or model weights while I keep editing. | A large transfer keeps making progress while small edits arrive promptly. Memory and retained recovery state stay bounded. |
| I need to know it is safe to stop a remote machine. | `fileroach flush` succeeds only after admitted changes before its barrier are durable at their destinations and enough recovery state survives to recognize that result after a reconnect. |

## Setup and roles

- **A peer is an identity and a locally authorized set of roots.** Both sides run the same binary and read the same config shape. The peer that can reach an available listener opens the connection. A machine can be a dialer for one root and a listener for another.
- **One live writer session per workspace pair.** In a simultaneous dial, both ends prefer the viable connection opened by the same authenticated key ordering. Keep the only viable connection if the other attempt fails. Settle the connection before either applies writes. Fence writes from superseded sessions and recover their pending operations before accepting the next writer.
- **One runtime entry point.** `fileroach sync` starts the configured roots and any explicitly configured listener. The same root selector, status, flush, and conflict commands work whichever peer opened the session. `local` and `remote` in conflict output are always relative to the caller.
- **One definition per peer and root.** The peer entry names its route when it has one. The root names the peer, its own local directory, and the authorized root name at the other peer. Matching root names can be implicit. A root name is an authorization selector, independent of the other machine's filesystem path. Several roots can reuse one peer entry. Local and remote mappings for a session must agree before exchanging directory contents.
- **One local policy per root.** Keep `both`, `send`, and `receive`, relative to the filesystem where they are configured. Retain additive local ignore rules. A connection can carry changes both ways, their direction is independent of who opened it.
- **One bootstrap flow.** Prefer an existing verified SSH login or authenticated provider control channel. The control channel may provision the binary and approve a narrowly selected peer and root. A native peer with no trusted control channel requires verified public fingerprints. Approving a device identity is separate from granting access to a root. Reuse the approval on reconnect, dial reversal, and route changes.

### Target configuration

For example, a laptop can refer to a build box by its MagicDNS name. Its section names also identify the two roots on the build box unless the laptop gives an explicit remote root name.

```toml
[peers.buildbox]
public_key = "<verified build box public key>"
endpoint = "fileroach://buildbox:40441"

[roots.source]
local = "./source"
peer = "buildbox"
direction = "send"

[roots.artifacts]
local = "./artifacts"
peer = "buildbox"
direction = "receive"
```

The build box defines its own directories, matching root names, complementary directions, and a listener bound to its tailnet address. A peer that only accepts this connection can omit the laptop's endpoint. Both run `fileroach sync`. If both peers have reachable listeners and configured routes, either can establish the next session. The address above is an example. Bootstrapping binds the peer name to a public key independently of DNS.

### Native branch setup

Run `fileroach identity` on each machine. Verify the other machine's 44-character padded Base64 public key through a trusted channel and place it in `public_key` under that peer's config entry. macOS stores the private key in Keychain. Persistent Linux identities use encrypted user credentials with `systemd-creds` 256 or later. Configure `listen` on the peer that accepts connections, for example `listen = "100.64.0.10:40441"` when that is its tailnet address. Run `fileroach sync` on both machines, then `fileroach flush` from either machine to check the durable boundary. [systemd-creds user credentials](https://www.freedesktop.org/software/systemd/man/256/systemd-creds.html)

The inner encrypted session works over native TCP, SSH, and provider HTTPS. Run `fileroach bootstrap ssh://user@buildbox/work/project` to approve the pair, install the matching release binary, and configure a loopback listener in one authenticated SSH session. The SSH host key must already be trusted. Run the printed command to start the remote peer, then run `fileroach sync` locally. An endpoint such as `ssh://user@buildbox/40441` forwards to the peer's loopback port. Use `--port` to choose a different port when bootstrapping. The remote config path is an argument to the printed startup command.

`fileroach bootstrap vercel-sandbox://build/work/project --scope my-team --project my-app` uses the signed-in Sandbox CLI to provision a private identity and config inside the sandbox. Run the printed command to start the sandbox peer, then run `fileroach sync` locally. The local sync process connects over HTTPS using the approved key. Both providers verify the archive and the uploaded executable, and `--peer-binary FILE` accepts a local development or pinned binary. A native listener or an SSH-forwarded listener can serve several roots for one peer. [Vercel walkthrough](../examples/vercel/README.md)

Once both peers share a checkpoint, the dialer normally drives reconciliation. A peer with unconfirmed work or the only usable journal takes the lead during recovery. Both peers commit common checkpoints. The initiator clears its pending checkpoint after the responder commits and acknowledges it. Nearby edits can share a checkpoint for up to 45 ms between reconciliation rounds. A one-shot sync or explicit flush confirms it immediately.

Both peers record installation intent before publishing files or metadata. Recovery checks private stage and displacement records to distinguish completed changes from unpublished work. It records uncertainty when an independent edit leaves the outcome ambiguous. If the receipt history is still complete, a prepared create or delete with no destination intent can retry automatically. Checkpoints allow receipts to be compacted after their outcomes are recorded.

Both peers can list, review, and resolve conflicts. The CLI presents versions relative to the caller, including when the two config files use different root names. A saved review can survive dial reversal when the underlying versions remain the same.

Both peers can emit live change events. Each peer reports send and receive relative to its own root. While disconnected, `fileroach diff` compares local files with the last usable shared checkpoint and leaves both workspaces untouched. Connected roots report known conflicts. Use `--root NAME` to inspect a disconnected root independently when other roots are connected.

### Reachability and setup cases

| Case | Required behavior |
| --- | --- |
| One peer can dial, the other can listen | One connection carries both directions. The listening peer can send later edits without opening another connection. |
| Reachability reverses after a successful session | The new dialer resumes with the same pair and recovery evidence. Dial reversal alone leaves file outcomes and conflict identity unchanged. |
| Both peers start at once or repeatedly reconnect | Resolve duplicate connections before writes. A stale connection cannot complete an operation after its successor starts writing. |
| Both peers are active and lack a usable route | Local files remain usable. Status says the peer is unreachable and identifies the configured route or missing listener. Retry with bounded backoff. |
| Tailnet is direct or relayed | Use the same native endpoint, encrypted session, and authorization. MagicDNS resolves the route. Changing connections can interrupt transport and trigger ordinary recovery. |
| Bare machines sit behind NAT and have no route | A user can supply reachability with a private network, trusted bastion, or integration. Core sync requires no Fileroach rendezvous service. If even outbound connectivity is unavailable, wait locally. |
| An address or DNS name changes | A reachable route with the approved key resumes. A new key at the old address requires bootstrapping over a trusted login. |
| The same route is reused for several roots | Pairing and permissions are checked separately for each root. Failure to open one root leaves other roots active. |
| A root is already active under another config, peer, or process | Local overlap is rejected before a second writer can acquire that root, including aliases through symlinks or canonical paths. Disjoint roots remain independent. |
| A local root or mount disappears while a session is active | Suspend affected writes and deletes. Resume only after verifying the intended root or bootstrapping a replacement. |

## Encryption and trust

Require the same mutually authenticated Fileroach channel on every off-machine route. Use an established implementation of Noise IK with approved public keys and fresh session keys. Verify the peer's identity and both peers' authorization before sending workspace selectors, metadata, or bytes. Use empty handshake payloads and exchange workspace data only after key confirmation. Existing SSH and HTTPS may carry the same encrypted stream. The backend hop behind the HTTPS proxy carries ciphertext too.

Fileroach manages generated private keys and session secrets. Store long-lived keys in protected local storage. A provisioned Sandbox keeps its bootstrap key in its private state directory for the lifetime of the sandbox. Operators handle peer names, routes, root approvals, and public fingerprints when needed. Credential diagnostics use public identity. A native listener always uses the secure channel, including on loopback. A direct same-machine child pipe or a verified local Unix socket can use OS permissions.

| Case | Required behavior |
| --- | --- |
| Fresh peer over SSH or provider provisioning | Verify the existing authenticated control channel. Exchange generated public keys, approve the selected root, and start the same peer protocol. |
| Fresh peer reached only through a network address | Require independent public-key verification on both sides. Connecting to the address alone conveys neither identity nor root access. |
| Known identity with unknown or unpaired root | Reject the request without returning a root inventory or path details. |
| Host key failure, invalid certificate, wrong Fileroach key, or unsupported handshake | Fail before data exchange. Report which trust step failed and how to retry safely. |
| Replay, malformed frame, repeated nonce, tampering, or out-of-order stream data | Reject the invalid session or message before it can affect files. Bound frame lengths, handshake time, and concurrent incomplete sessions. |
| Decrypting relay or redirected connection | An intermediary sees route and traffic metadata. It cannot decrypt the inner stream or impersonate an approved peer. |
| Loopback address forwards elsewhere, or a custom command uses a network hop | The command or socket carries the secure Fileroach stream. Underlying routing cannot select a plaintext fallback. |
| Remote Docker control endpoint | Bootstrap only through a local daemon connection or an authenticated, encrypted remote control route. Sync uses the same secure peer channel. |
| Key rotation, revocation, or loss | Update the config to remove or replace the approved key. After successful validation, live sync disconnects affected roots and uses the new trust policy. Check for reload errors because rejected edits leave previous permissions active. A replacement identity must be approved through a trusted login and cannot establish replica continuity from its key alone. |
| Headless host lacks a usable persistent keystore | Use a managed protected store or an in-memory identity approved on each provisioning run. Surface a clear bootstrap error when neither is available. |

## Sharing and file outcomes

The effective permission from A to B is **A may send the path and B may receive it**. Apply the inverse rule separately. Each peer enforces its rules on scan, transfer, and final install. The authenticated remote cannot broaden local scope. A suppressed entry is *outside scope*, while an inaccessible or incomplete scan result is *unknown*. Neither counts as a verified absence. When a root comes back into scope, reconcile its live content against verified history before allowing a deletion.

| Comparison | Required outcome with permission and continuity |
| --- | --- |
| Initial pair with one empty root | Copy authorized files from the populated replica. |
| Initial pair with identical files | Record convergence without content transfer. |
| Initial pair with disjoint files | Transfer each independently in its allowed direction. |
| Initial pair with distinct versions at the same path | Preserve both and report a conflict. |
| An existing pair has unequal files and lacks usable history | Recover from admitted evidence or report uncertainty. An established workspace with missing history is insufficient evidence for either deletion or resurrection. |
| Both sides still match the common state | Keep both unchanged. |
| Exactly one side changed from the proven common state | Apply the change to the other side if its current state matches the expected destination. |
| Both sides made the same edit or deletion | Record convergence without copying or prompting. |
| Both sides made distinct edits | Preserve both, even if the content changes have different timestamps. |
| One side deleted while the other independently edited | Preserve the deletion and the surviving version. Show the conflict. |
| Each side is send-only or each side is receive-only | Both directions are blocked by policy. Show the effective directions and keep both trees intact. |
| The destination denies the write or deletion | Leave the destination intact and report the path as blocked when the local user is entitled to know it. A blocked change cannot advance a common checkpoint. |
| Peer disappears, scan is incomplete, or read permission is lost | Record unknown state. Retry the affected path and keep unrelated authorized work moving. |
| Notifications overflow or are unavailable | Verify the affected tree through the existing scanner before basing deletes on observed absence. |
| Exclusion is added or direction is narrowed | Stop copying the newly excluded paths. Leave files in place and prevent queued operations from escaping the new policy. |
| Exclusion is removed or direction is widened | Reconcile the newly allowed scope before transferring. Where earlier evidence cannot be reused, treat the path as newly shared and transfer only nondestructive initial changes. |
| Child is excluded but its parent is deleted or replaced | Retain the excluded child. Block any destructive parent operation that would remove it. |
| Conflict remains while another file changes | Continue on independent paths. Expose the conflict through text and JSON. |
| User or tool resolves a conflict while a reviewed version changes | Reject the stale decision and show how to review again. Finish a durable interrupted decision automatically only while its preconditions still hold. |
| A large source changes mid-transfer | Stop or retry that version. Keep the last verified destination and continue unrelated edits. |
| A destination changes between check and install | Preserve the independent edit and re-evaluate. Never treat a local write race as permission to overwrite. |
| Rename, directory move, or regular file ↔ directory transition | Apply only validated path effects. Reuse content where practical and preserve unexpected descendants. |
| Case-folding or Unicode normalization creates a collision | Preserve distinct source paths and report the destination collision. |
| Symlink, unsupported object, or traversal race | Carry safe relative links as link entries. Reject unsafe paths, special files, and access outside the authorized root. A rejected entry cannot justify deleting its counterpart. |

## Durable continuity and takeover

Each peer retains enough evidence to recover the same common state whichever one dials. The state is bound to the peer identities, the actual replica identities, and the authorized comparison scope. A session can serialize operations internally while both peers own their own recovery evidence.

1. The origin persists the operation ID, expected state, and intended result before authorizing publication. Staging and hashing can overlap that commit.
2. The destination revalidates the filesystem, applies the operation, and persists its installed outcome before acknowledging. Persist enough intent and installation evidence to handle a crash between the file operation and the receipt. Maintain the existing ordering for file data, parent directories, generations, and acknowledgment.
3. Both peers durably establish a common checkpoint. Retain evidence for any operation whose outcome the other side may still need. Compact settled records in batches. When limits are reached, apply backpressure and recover the affected records before admitting more work.
4. On reconnect, recover pending operations from the checkpoint, receipts, and observed files. Determine destination state from complete verified observations. An acknowledgment for an older revision cannot settle an independent later edit.

| Interruption or state loss | Required outcome |
| --- | --- |
| Origin stops before the durable prepare | An unauthorized stage stays private. Recovery has no published operation to acknowledge. |
| Origin stops after prepare but before destination install | Compare both versions and retry the same operation only when the intended change and destination preconditions still hold. |
| Destination stops during a batch | Recover each installed operation from durable evidence. Remaining paths keep their previous versions or are reconciled safely. |
| Destination stops after publishing but before recording the receipt | Recover from the durable installation descriptor and live path. If the evidence is incomplete, preserve live versions and classify the outcome as uncertain. |
| Destination persists receipt and acknowledgment is lost | On either dial direction, recover the installed revision from the same evidence. An exact operation retry cannot apply twice. |
| Origin deletes a file after destination durably installed its replacement but before receiving the acknowledgment | Recover the replacement as the shared version. Propagate the later delete if the destination still matches that version and both policies permit deletion. Preserve an independent destination edit. |
| Receiver acknowledged, origin stops before updating its journal | On restart, use the applied receipt. A successful receiver acknowledgment remains tied to the durable revision. |
| One peer checkpoints and the other stops before checkpointing | Reconcile the last proven shared checkpoint and retained operations. Keep evidence that the other peer might need. |
| Session dies during `flush` | Report pending or failed unless the checkpoint proves the selected writes durable. A new route can continue the same recovery. |
| A selected root is blocked, conflicted, or changes while `flush` waits | A successful flush covers verified authorized work through its barrier. Report unresolved work in that scope. Later edits can enter the next barrier. |
| Delayed or duplicated operation arrives after reconnect | Current epoch and operation identity determine eligibility. A matching settled operation can return its outcome. A stale or mismatched one cannot mutate current content. |
| Workspace replaced by an empty sandbox | Safe re-seed from the surviving copy. The empty root cannot delete surviving files. |
| Replacement arrives prepopulated | Treat unproven history as initial reconciliation and preserve competing contents. |
| Marker or journal is missing, corrupted, copied, or rolled back | Recover with counterpart evidence only where continuity is proven. Suspend destructive changes in the uncertain scope. |
| State disk fills, quota is reached, or a required persistence operation fails | Fail the affected operation without a durable acknowledgment. Keep recoverable evidence and report what must clear before retry. |
| Both copies and all durable evidence are lost | Report the workspace unavailable. Ordinary sync guarantees apply to surviving acknowledged copies. |

## User-visible states

| Situation | Text and JSON must communicate |
| --- | --- |
| Peer is reachable and work is current | Root and peer alias, connected state, and the durable boundary used by flush. |
| Pending changes are waiting on a network route or blocked root | Pending state with the actionable reason. Successful operations on other roots retain their own status. |
| First bootstrap or unexpected identity | Which peer needs approval or bootstrapping again and the public identity to verify. Root data and private keys stay out of diagnostics. |
| Rule mismatch | Local direction and the effective direction for the caller. Use the same terms in config and status. |
| Conflict or temporarily uncertain history | Root and authorized path, the reason, and the existing review or retry action. Show prompts only when evidence cannot safely resolve the outcome. |

## Implementation and release checks

1. **Recovery model and paired evidence.** Use the current [role reversal probe](../benchmarks/experiments/peer-role-reversal.py) as the initial regression fixture. The [independent path model](../tests/peer_contract_model.py) enumerates scope, policy, and observed revisions in both orientations, and checks pending intent and completion proof on directed crash cases. Run the existing recovery suite with the first on-disk changes under the current roles.
2. **Role-independent sessions and authorization.** Exercise both dial directions, dual dials, root isolation, fresh pairing, policy changes during transfer, and operation replay. Drive the tests through the shipped CLI. Add fault points at each journal, install, receipt, and checkpoint boundary. Test process cuts and ext4 guest power cuts before either endpoint can take over in production.
3. **Encrypted routes and bootstrapping.** Verify local sync, OrbStack VM and container, native Tailscale direct and relayed, SSH provisioning, and Vercel HTTPS with a disposable sandbox. Capture synthetic traffic before and after a TLS proxy to verify that workspace payloads stay encrypted. Run tamper and downgrade acceptance with disposable peers.
4. **Workflow trials.** A human and an agent start with built-in help. Each bootstraps a private peer, syncs two disjoint roots, saves during a bulk transfer, recovers after disconnect or sandbox replacement, and resolves a true two-sided conflict. Record manual steps, time to first durable sync, and conflicts that required a decision.
5. **Performance.** Compare both directions and the current build on the same hardware, filesystem, and route. Measure kernel seed and checkout, BERT transfer with concurrent saves, 100-edit burst p95, durable-ready time, reconnect, CPU, RSS, metadata, and bytes. Separate direct and relayed tailnet runs and provider setup from steady-state sync. Apply the [existing performance and resource targets](SPEC.md#24-performance-targets). Keep verified raw samples and report any regression and its cause before release.
