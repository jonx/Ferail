# Ferail 0.8.4 - Real sizes on disk and a denser sidebar

## Changes in 0.8.4

- **Sizes show the room a file takes on disk.** A sparse disk image that
  holds 97 MB of data in a 460 GB file reads *97.0 MB (460.0 GB virtual)*:
  the room it takes first, its content length after it. Folder sizes, the
  status-bar totals, the Size sort, the `size:` filter and Get Info follow
  the same rule. Ordinary files are unchanged.
- **Disk Usage opens on the space taken on disk.** Files that take no room
  at all, such as a disk image nothing was written to, count as zero.
- **The sidebar is as dense as the file list.** Every sidebar row, from
  Locations to the folder tree, is the height of a list row with the same
  icon size.
- **The Tags menu shows the colours.** Each tag in the context menu is a
  coloured dot beside its name. A tag carried by only some of the selected
  files is marked with a dash.

## Before updating

- Folder sizes measured by earlier versions are measured once more to pick
  up the room they take on disk.
- On network and FUSE volumes, a file that reports no room taken shows its
  content length, because those volumes do not count blocks reliably.
- APFS clones count in full in each copy. A sparse file copied to an exFAT
  or network volume takes its full content length there.
- The Windows installer and portable build are unsigned. The macOS disk
  image uses Developer ID signing and Apple notarization.
