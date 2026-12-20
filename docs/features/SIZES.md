# File sizes: content and room on disk

← [Feature notes](README.md) · [Status](../STATUS.md) ·
[Architecture](../ARCHITECTURE.md) · [Open work](../../TODO.md)

A file has two sizes. Its *apparent* size is the length of its content: what
reading it to the end returns, and what a copy to another kind of volume
transfers. Its *allocated* size is the room it takes on the disk: what
deleting it frees. The two part ways for sparse files (a disk image that is
mostly holes), files the filesystem compresses, and files whose content lives
in the cloud. A 460 GB test image can take 97 MB.

## What the app shows

The Size column, Get Info, the status-bar totals, the size sort and the
`size:` filter all use one figure, `FileEntry::shown_size`
(`ferail_core::sizes::shown_size`):

| The file | Shown |
| --- | --- |
| Takes at least 1 MB and a tenth less room than its content | the room it takes, with the content length beside it: **97.0 MB** (16.0 GB virtual) |
| Anything else | the content length |

The threshold keeps block rounding out of the picture: a two-byte file fills a
whole block, and a small file NTFS keeps inside its own record takes no
cluster. Neither is a difference worth reading.

A measured folder follows the same rule over everything inside it: the folder
size cache (`folder_sizes.allocated`) keeps both sums from one walk. A row
written before that column existed carries no allocation and is measured
again instead of trusted.

Disk Usage opens on the allocated axis, because the question it answers is
where the disk space went. Its Apparent / Allocated toggle switches every
figure in the window.

## Where the allocation comes from

| Platform | Source |
| --- | --- |
| macOS | `ATTR_FILE_DATAALLOCSIZE` from the bulk directory read, `st_blocks` elsewhere |
| Linux | `st_blocks` |
| Windows | `AllocationSize` from the directory listing; Get Info shows the content length |

A reported zero for a file with content is believed only on a volume that
keeps block counts itself (`ferail_fs_native::allocation`): local and not
FUSE on macOS, not FUSE, NFS, SMB or 9P on Linux, NTFS or ReFS on Windows.
Elsewhere a zero means the volume did not say, and the content length stands
in. The answer is asked once per device and remembered for the session.

Disk Usage records the distinction per node: a file whose allocation was
reported, zero included, counts what was reported; a node with no report
counts its apparent size (`DiskUsageNode::own_allocated`).

## Limits

- Blocks shared by APFS clones count in each clone, so the sum of the room
  taken can exceed what the volume uses.
- A file copied to exFAT, FAT or most network shares takes its full content
  length there, holes included.
