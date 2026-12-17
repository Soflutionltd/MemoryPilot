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

The optional verified-search feature applies the local verifier to a window
of at most ten current, authorized candidates. Its test requires the same
local model environment as the parent experiment. It does not retrieve the
candidate window. The storage and search library can run without the legacy
reader. Raw transfer handles and lookups must never be exposed to an agent.

This experiment does not authenticate OS clients, persist keys or protect
against rollback of a complete vault file. The shared filter recognizes
credential patterns but does not load a user's credential fingerprints.
A production host needs these controls, scoped conversation access, temporal
edges, durable recovery and full tool compatibility before switching stores.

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
