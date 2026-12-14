# Fileroach wire protocol

The default CLI opens the same Noise IK session over direct TCP, SSH forwarding, or HTTPS WebSockets. Both peers verify their approved keys before exchanging workspace selectors. The encrypted setup frames the root mapping, direction, exclusions, and replica recovery state. The reconciliation stream starts only after the two peers admit one writer for the pair. [Peer setup and authorization](peer-sync.md)

The reconciliation stream uses protocol version 19 and requires matching versions. One peer drives reconciliation during the session. Within a version it can use optional capabilities the responding peer advertises. Each control frame has a four-byte unsigned big-endian length followed by the specified number of UTF-8 JSON bytes. The current maximum is 8 MiB per control frame. Integers are nonnegative unless specified and paths are relative slash-separated UTF-8. A Snapshot object contains file size, a 64-digit SHA-256 content identity, and the executable bit.

| Request | Reply | Body |
| --- | --- | --- |
| Hello | Hello | Client selects a protocol version, additive ignores and an optional path beneath the agent's authorized root. The peer responds with its replica ID, generation and optional `batch_file_limit`, `staged_seed`, `large_seed_files`, `staged_replacement` and `sampled_basis` capabilities. |
| Scan | Patch | One or more ordered pages each carry up to 128 paths and a `more` flag. Each path maps to its current entry or null if it disappeared. An agent may also emit a Dirty event ahead of another reply. |
| Get | Ready | Reply selects whole, append, delta, or compressed. The byte stream carries the selected content encoding. |
| GetBatch | Batch | Reply streams whole files in request order. Each group holds up to 256 files, subject to the negotiated per-file limit and a 4 MiB total. |
| Basis | Basis | Return a bounded list of offset, length, and digest records for a verified path. |
| SampledBasis | Basis or NoBasis | With `sampled_basis`, a sender staging a delta-eligible replacement can include seven 32-byte samples when both files are at least 8 MiB. The agent checks aligned matches and searches for shifted matches in bases up to 512 MiB. A match or a larger basis keeps delta signatures. Otherwise the agent returns NoBasis and the sender uses whole-file encoding, with compression when useful. This uses the normal Basis round trip. Older peers use Basis. |
| Put | Done | The request carries one or more uploads. Raw file data follows in the declared order and sizes. A group can create up to 256 files or apply up to 128 replacements. |
| StagePut / InstallPut | Done after InstallPut | Stage and verify a group of 2 to 128 regular-file replacements with the same byte limit as Put. The raw bodies must be followed by the InstallPut frame on this connection. The sender writes that frame after committing its pending operations. An incomplete stream or a different frame discards the staged group. |
| SeedPair | Done, Done | Send the first batch with its raw bodies, immediately followed by a Put frame and the second batch's raw bodies. Each batch creates up to 256 files with at most 4 MiB of content. The receiver can stage the second batch while installing the first. Installation and durable acknowledgments remain ordered. |
| StageSeedPair / InstallPut | Done, Done | With `staged_seed` advertised, the sender can send the first batch privately while committing the journal window. After the commit it sends InstallPut, then Put and the second batch's bytes. The receiver discards the private first batch if authorization fails. Both batches use the SeedPair limits and acknowledgment order. Agents without the capability use SeedPair. |
| Encoded | Done | An append or differential upload follows its request header. |
| StageReplacement / InstallPut | Staged, then Done | An agent that advertises `staged_replacement` can accept a single regular-file replacement larger than 64 KiB using any existing encoding. It verifies the complete file privately and replies Staged. The sender commits its journal before sending InstallPut. The agent checks the live destination again before replacing it and discards the private stage on interruption before authorization. |
| Apply | Done | Apply up to 64 non-content filesystem operations with recorded expected states. |
| Barrier | Barrier | Advance the durable replica generation. |
| Checkpoint | Checkpointed | Send an ordered baseline or an incremental patch in pages of up to 128 paths. The responding peer commits it before returning the acknowledgment. The receiver generation bounds receipt compaction. |
| Receipts | Receipts | Page through the authorized receiver's retained proofs. The recovering peer matches receipts to exact prepared operations. Recovery of a partial replacement batch can prove a durable install or a staged file that was never published. |
| Progress / Finish | Progress / Finished | Report whether the root is pending or conflicted. A one-shot session ends after the responding peer acknowledges completion. |
| Changes | — | Report completed changes in pages of up to 32. The responding peer renders send and receive relative to its own root. |
| Reuse | Done | Verify and install data already present at a workspace path. |
| BeginUpload | Ready | Open one staged bulk upload. |
| UploadChunk | — | Write a raw chunk of up to 64 KiB to the open staged upload. |
| FinishUpload | Done | Verify, install, and acknowledge the staged file. |
| BeginRead | Ready | Open one validated bulk source, with its size and hash bound to the snapshot. |
| ReadChunk | Chunk | Reply with the next requested bytes, up to 64 KiB. Requests and responses are ordered. The initiator starts with three 48 KiB requests and adjusts idle credit up to 20 requests using receive pacing. Before sending an interactive operation it drains outstanding replies, then uses one 16 KiB request while edits are active. |

Whole-file bodies contain exactly the announced number of bytes. An append body contains only the difference in length. The receiver reconstructs and verifies the ordered prefix and new suffix.

When the receiver advertises `large_seed_files`, an empty-peer seed can group files of up to 1 MiB each, including the final unpaired Put. The 4 MiB batch limit still applies. The sender uses the 64 KiB per-file limit with earlier agents.

For live uploads and downloads the responder can advertise `batch_file_limit` in bytes. Peers without this field use 64 KiB per file. The current maximum is 262,143 bytes, one byte below the delta transfer threshold. The limit applies to the complete file size. A group still carries at most 4 MiB. An individual file over the limit can still sync separately.

A differential command starts with an opcode and a four-byte big-endian reconstructed length. Opcode zero is a literal followed by that many bytes. Opcode one is a copy followed by an eight-byte big-endian basis offset. Opcode two is a compressed literal followed by a four-byte encoded length and a Zstandard frame. A command may reconstruct at most 256 KiB. The receiver stops at the declared reconstructed size and verifies the resulting file's complete SHA-256 digest.

The verify-scan request payload `{"Scan":{"verify":true}}` has a length prefix of `00 00 00 18`. The unit request `"Barrier"` has a length prefix of `00 00 00 09`. A two-byte differential literal containing `ab` has bytes `00 00 00 00 02 61 62`.

A Done reply carries the resulting durable generation. Frame errors or mismatched content end the session. Reconnect using a new handshake and reconcile against persisted state. Diagnostic output belongs on stderr.

The staged replacement path adds one round trip for a single regular-file upload replacing an existing file when the new file exceeds 64 KiB. Receiving Staged proves the bytes are still private. Only the subsequent install frame permits publication, and the sender commits its journal before transmitting that frame. Interruption during the upload leaves ordinary three-way reconciliation free to retry from the previous baseline.
