# VibraFS (VFS1)

VibraFS is the kernel's small native read/write filesystem. It is currently a
single-directory format: files have flat names of up to 40 UTF-8 bytes,
directories and nested paths are unsupported, and the root table stores at
most 31 entries. File size is limited to 4 GiB minus one byte and file contents
are staged in memory before commit. Mount existing volumes with explicit `rw`;
automatic probing can identify the signature, but mounting without write
admission remains read-only.

The volume uses 512-byte sectors. Sector 0 is the superblock, sectors 1–4 and
5–8 are alternating root tables, and data starts at sector 9. A commit flushes
new contents, writes and flushes the inactive root, then publishes and flushes
the superblock. Recovery selects the newest valid generation and falls back to
the superblock-selected generation if publication was interrupted. Data
allocation preserves the older root's extents until the replacement root is
durable. This is crash consistency for the filesystem metadata; it does not
provide checksums or protection against devices that falsely acknowledge flush.

Formatting is destructive and is exposed as `vibrafs::format` for a deliberate
host/tool workflow only. It refuses a non-empty superblock and a read-only
device. No shell format command is provided. Back up any target before
formatting and test with a disposable image first.
