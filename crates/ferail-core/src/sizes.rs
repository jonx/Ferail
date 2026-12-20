//! Which of a file's two sizes to show.
//!
//! A file has an *apparent* size, the length of its content, and an
//! *allocated* size, the room it takes on the disk. They part ways for
//! sparse files (a disk image that holds mostly holes), files the
//! filesystem compresses, and files whose content lives in the cloud. The
//! apparent size is what a copy to another kind of volume transfers; the
//! allocated size is what deleting the file frees.
//!
//! Ferail shows the apparent size, as every file manager does, until the
//! file takes notably less room than that: then the room it takes is the
//! number shown, with the apparent size beside it. Block rounding (a
//! two-byte file occupies a whole block) never counts as a difference.

/// The least a file must save on disk, in bytes, for the saving to be shown.
pub const NOTABLE_SAVING_BYTES: u64 = 1024 * 1024;

/// Whether `allocated` is far enough under `apparent` to be the number worth
/// showing: at least [`NOTABLE_SAVING_BYTES`] and a tenth of the content.
pub fn takes_notably_less(apparent: u64, allocated: u64) -> bool {
    allocated < apparent
        && apparent - allocated >= NOTABLE_SAVING_BYTES
        && allocated <= apparent - apparent / 10
}

/// The size to show, sort by and total: the room taken on disk when it is
/// notably less than the content ([`takes_notably_less`]), the content
/// length otherwise.
pub fn shown_size(apparent: u64, allocated: u64) -> u64 {
    if takes_notably_less(apparent, allocated) {
        allocated
    } else {
        apparent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * MB;

    #[test]
    fn a_sparse_image_shows_the_room_it_takes() {
        assert!(takes_notably_less(460 * GB, 97 * MB));
        assert_eq!(shown_size(460 * GB, 97 * MB), 97 * MB);
        // Nothing written yet: zero blocks is a real answer.
        assert_eq!(shown_size(16 * GB, 0), 0);
    }

    #[test]
    fn block_rounding_is_not_a_difference() {
        // Two bytes in a 4 KB block, and a file a little over its blocks.
        assert_eq!(shown_size(2, 4096), 2);
        assert_eq!(shown_size(10 * MB, 10 * MB + 4096), 10 * MB);
        assert_eq!(shown_size(0, 0), 0);
    }

    #[test]
    fn a_small_or_slight_saving_keeps_the_content_size() {
        // Under a megabyte saved: a small compressed file, an NTFS file
        // resident in its record.
        assert_eq!(shown_size(700, 0), 700);
        assert_eq!(shown_size(900 * 1024, 100 * 1024), 900 * 1024);
        // A few holes in a large file: under a tenth.
        assert_eq!(shown_size(100 * GB, 95 * GB), 100 * GB);
        assert_eq!(shown_size(100 * GB, 90 * GB), 90 * GB);
    }
}
