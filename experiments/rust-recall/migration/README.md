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
