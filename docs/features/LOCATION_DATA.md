# Removing location data from photos

← [Feature notes](README.md) · [Status](../STATUS.md) ·
[Architecture](../ARCHITECTURE.md) · [Open work](../../TODO.md)

**Remove Location Data…** erases where a photo was taken from JPEG and TIFF
files. It is in the file context menu, the File menu and the command palette.
On a folder it handles every JPEG and TIFF underneath, subfolders included.

## What is removed

A photo can say where it was taken in three places. All three are handled.

| Where | What goes |
| --- | --- |
| EXIF | The GPS directory: latitude, longitude, altitude, GPS time and the rest. |
| XMP | Every `exif:GPS…` property; `photoshop:City`, `State`, `Country`; `Iptc4xmpCore:Location`, `CountryCode`; `Iptc4xmpExt:LocationCreated`, `LocationShown`. |
| IPTC | Record 2 datasets 26, 27, 90, 92, 95, 100, 101: content location, city, sublocation, province or state, country. |

Everything else stays: the camera, the date, the exposure, captions, keywords,
the thumbnail and the colour profile. A caption or a title that merely names a
place is not location data and is left alone.

In a Multi-Picture file (a JPEG that carries further images after the first,
such as a gain map or a stereo pair) each image's own metadata is handled.

## The pixels are never rewritten

Every edit is a patch of the same length as what it replaces
(`ferail_fs_native::location_data`):

- The pointer to the GPS directory is dropped by closing the gap inside its
  own directory table, and the GPS directory and its values are zeroed, so
  the coordinates are gone from the file's bytes and not merely unreachable.
- An XMP property is overwritten with spaces.
- An IPTC block is compacted and its freed tail filled with zeros, which
  readers take as the end of the block.

The file keeps its size and every offset in it stays valid. Nothing is
decoded, recompressed or moved, so the image data is byte for byte what it
was.

## How a file is written

1. The file's metadata blocks are read and the patches planned. A file with
   no location data is not written at all.
2. A backup copy is made beside the file (a clone where the filesystem has
   them).
3. The patches are written into the file itself. It keeps its inode, so
   Finder tags, permissions, hard links and the creation date survive. Its
   modification date changes, as for any edit.
4. The file is read again. If any location data is still found, the original
   bytes are restored from the backup and the file is reported as failed.
5. The backup is removed.

## The run

The command asks first and says that it cannot be undone. The work runs as a
cancellable task on the background executor, with the number of photos
checked in the task label. It ends with one notification: how many photos
were cleaned, how many had no location data, how many were skipped because
their content is not downloaded (a cloud placeholder is never downloaded for
this), and a per-file report of the ones that failed.

Which rows offer the command is decided from cached row data: a folder, or a
name ending in `.jpg`, `.jpeg`, `.jpe`, `.tif` or `.tiff`. Symlinks are not
followed.

## What it cannot do

Reported per file rather than half done:

- **BigTIFF**, and XMP that is not UTF-8.
- **Location properties inside an extended XMP packet.** Its checksum forbids
  editing in place.
- **Damaged metadata** whose offsets point outside their block.

Not seen at all:

- **Maker notes.** A camera's private block can hold a location in a format
  only its maker documents.
- **Other formats.** HEIC, PNG, RAW and video are not handled.
- **Older copies.** A filesystem snapshot or a backup made before the edit
  still holds the original file.

## Code

| Piece | Where |
| --- | --- |
| Planning, patching, verification, folder run | `crates/ferail-fs-native/src/location_data.rs` |
| Command, confirmation, task, summary | `crates/ferail-gpui/src/shell/location_data.rs` |
| Menu availability | `menu_plan::types::RULES`, `FileListDelegate::context_menu` |

Tests: `location_data::tests` in `ferail-fs-native` build JPEG and TIFF files
with all three kinds of location data and check the result with an
independent EXIF reader.
