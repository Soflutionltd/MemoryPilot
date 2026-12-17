# Native transfer rehearsal

This standalone crate checks a one-way transfer into encrypted redb blocks.
Only the optional legacy reader links SQLite. The library stores typed values,
including raw text bytes, exact floating-point bits, binary columns and sparse
row IDs. Its private indexes resolve exact keys to authenticated block offsets.
They do not enforce user, project or application permissions.

Run the rehearsal with the legacy feature and supply the source directory
containing both databases and a private local scratch directory as the two
arguments to the rehearse binary. It opens both sources read-only, pins each
read transaction separately, copies them into RAM and checks their integrity.
Allow enough RAM for both databases. The snapshots are not atomic as a pair.
Use quiescent sources for a consistent cross-database comparison.

The temporary file is unlinked before writing. Its random key is never
exported. Reopening the file handle checks the encrypted manifest, block
authentication, row digests and every selected value against the snapshots.
The final JSON reports counts and up to three sample keys per secondary index
as aggregate statistics only. Virtual search tables, their shadows and query
planner statistics are excluded. SQL triggers, views and indexes are not
ported by copying rows.

This is not a backup, a recovery utility or a live MCP store. No persistent
target is produced. Do not switch a running deployment to this format.

## Owner vault rehearsal

The vault consumes a sealed transfer and binds an encrypted redb journal to
its manifest. Only the trusted host may open the vault, grant access and issue
a per-application capability. A session requires the owner, the registered
application and the current capability. A grant names exactly one project or
the global scope. Global access does not imply access to any project. There is
no default grant. Session writes use revision checks and support archiving and
restoration. The owner must use a separate random key per vault.

The offline adapter compares visible identifiers with independent legacy
queries, exercises revocation, then adds a synthetic note and memory in an
isolated scope. It checks them after closing and reopening twice. The transfer
itself remains immutable. No original row is edited.

## Native search, conversations and recovery

With verified-search enabled, a peer can rank its entire authorized live
corpus using the parent experiment's local models. The index is cached for
one application, journal head and ordered list of eligible revisions.
A separate verification method accepts up to ten candidate revisions.
The native library builds without the legacy reader. Do not expose raw
transfer handles, recovery operations or owner settings to an MCP peer.

An authenticated host can serve line-delimited MCP requests through Peer.
The host supplies the owner and application credential out of band.
History requires access to the current and historical scopes. A knowledge
fact with more than one writable source needs an explicit source to end
its validity. Conversation lists, title lookup and paged reads check project
permissions. The cross-project briefing is available only to the host.

The rehearsal restores a second encrypted file after closing the first.
Restore checks a separately retained journal checkpoint and visits every
sealed relation. With both features enabled, the rehearsal also checks
the MCP inventory, reads a synthetic record and rejects permanent deletion
through the restored peer. Both files and the key are disposable.

The experiment still needs OS client authentication, persistent key and
checkpoint management, credential fingerprint loading, automated backups
and full tool and argument compatibility. A copied checkpoint stored next
to an old vault cannot by itself prevent rollback. A successful rehearsal
does not authorize cutover.

## Owner access settings

The optional owner panel binds to loopback for ten minutes. The host must
verify the owner for access to the settings and for each change. Never use a
permissive callback for a user vault. The access_demo example creates only
disposable synthetic data. It cannot open an existing vault.

A new vault has no implicit permissions. The owner can enable full access
for authenticated applications that follow the default. This includes global
memory and future projects. Explicit profiles persist independently of the
default. Selected projects starts with no access, while All except starts
with read/write access. Each profile remembers its own exceptions. Neither
mode grants access to other users, exposes credential entries or enables
permanent deletion. Settings changes are revision-checked and journaled.
