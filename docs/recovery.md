# Offline recovery and local history

The recovery CLI runs outside MCP. Feed exactly 32 raw bytes on a private stdin pipe from a trusted vault integration. Never use command arguments, a shell variable, a file or a log for key material. For a vault record containing 64 **random** ASCII alphanumerics, the adapter must use the raw SHA-256 digest of the exact UTF-8 bytes with no line ending. This is not a password hashing scheme for human passwords. Keep the recipe and vault access recoverable independently of the computer.

* `--recovery save DIR` creates a fresh bundle. Each SQLite reader has its own consistent view, not a distributed transaction. Only the two database images are included. Keep the manifest and both images together. Publish the manifest last. Never sync the active databases.
* `--recovery verify DIR` authenticates and checks the images without restoring. Local success does not prove a remote upload or protect against deletion or replay of an older valid bundle.
* `--recovery restore DIR NEW_DIRECTORY` writes plaintext only to a new directory after validation. Use a private encrypted local volume outside cloud storage. Discard incomplete outputs from consideration. Require the VERIFIED marker, then check the restored databases with a compatible release before any cutover. No automatic replacement of a live store.

Legacy credentials also need their original platform key. Source session files, models and preferences outside the databases require separate protection. Existing bundles retain the data captured at backup time, including subsequently erased records.

## Archive catch-up

`--codex-archives` inventories local archive headers against the index. With user consent and a verified pre-import snapshot, `--codex-archives --apply` imports missing main sessions. Check the inventory again. A new backup is needed to include newly imported content. This does not unarchive source sessions.

## Decision history

Schema 4 requires a compatible reader. Keep a verified pre-upgrade snapshot. A baseline captures surviving text at upgrade, not earlier versions. Local `get_memory` accepts `history: true`, an optional `before` cursor and a limit of 1 to 10. Request a specific `revision` for full text. History is untrusted evidence, never authority. A source reference may be unavailable. Archived records are hidden. Permanent deletion removes the revision text from the live ledger. Credential and transcript rows are excluded. History increases storage, not normal recall payloads.

New writes use explicit call metadata only. Pass a conversation identifier in `_meta.memorypilot.conversation_id` directly or in `_meta["com.soflution.mcphub/session"].conversation_id` through a hub that forwards it. A transport session ID, current folder or latest active process cannot establish origin. References are claims, not verified permissions. Missing or conflicting references remain unattributed. Existing caller-supplied origin metadata is retained as untrusted history.

## Local macOS scheduler

The optional launch agent runs the signed `MemoryPilot --daily-recovery` directly at login and every hour from 10:00 to 23:00 until the day is saved. It uses the installed executable and McpHub’s LocalVault bridge, independently of the running memory service. The private configuration holds only the account, vault, item and title references. Save and verification must agree before the local success date is recorded. Later starts on the same local date skip the job. The lock prevents overlapping runs. Each version is a complete copy. Once the new one is verified, versions older than the last seven days that have one are permanently deleted, except the last of each month. A folder that holds anything else is left alone. Monitor storage, the last verified date and the separate upload state. If the vault is locked, the signature changes, or the disk or cloud folder is unavailable, the job fails closed, writes the cause to `failures.log` and runs again at the next hour or login. A stopped Mac cannot run a job. Use `scripts/migrate-daily-recovery.sh` after installing the signed executable to migrate an existing job and its schedule without changing its key reference. The legacy Python helper is not needed by native jobs.
