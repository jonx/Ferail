//! How far a reported allocation can be believed.
//!
//! Every reader returns the room a file takes on disk next to its length.
//! Zero blocks for a file with content is a real answer on a local volume
//! (a sparse file nothing was written to, a file whose content lives in the
//! cloud) and a missing one on volumes that do not track blocks: some
//! network and FUSE filesystems report zero for every file. Taking the
//! second kind at its word would show every file there as empty, so a zero
//! is believed only where the volume is known to count.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

/// The room `size` bytes of content take on disk, given what the reader
/// reported: `allocated` itself, except a zero that the volume cannot vouch
/// for, which is answered with `size` (unknown, so assume it is all there).
///
/// `dev` is the device the file lives on; the volume is asked once per
/// device. Blocking on that first ask: worker threads only.
pub(crate) fn believable(size: u64, allocated: u64, dev: Option<u64>, path: &Path) -> u64 {
    if allocated != 0 || size == 0 {
        return allocated;
    }
    match dev {
        Some(dev) if zero_is_real(dev, path) => 0,
        _ => size,
    }
}

fn zero_is_real(dev: u64, path: &Path) -> bool {
    static BY_DEVICE: Mutex<Option<HashMap<u64, bool>>> = Mutex::new(None);
    if let Ok(guard) = BY_DEVICE.lock() {
        if let Some(known) = guard.as_ref().and_then(|map| map.get(&dev)) {
            return *known;
        }
    }
    // Asked outside the lock: a slow volume must not hold up the others.
    let real = volume_counts_blocks(path);
    if let Ok(mut guard) = BY_DEVICE.lock() {
        guard.get_or_insert_with(HashMap::new).insert(dev, real);
    }
    real
}

/// Local, and not a FUSE filesystem: the kinds whose block counts are kept
/// by the filesystem itself.
#[cfg(target_os = "macos")]
fn volume_counts_blocks(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: zeroed `statfs` is valid input; on non-zero return we read
    // nothing from it.
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c_path.as_ptr(), &mut sfs) } != 0 {
        return false;
    }
    // SAFETY: the array is a NUL-terminated C string from the kernel.
    let kind = unsafe { std::ffi::CStr::from_ptr(sfs.f_fstypename.as_ptr()) };
    let local = sfs.f_flags & (libc::MNT_LOCAL as u32) != 0;
    local && !kind.to_string_lossy().to_ascii_lowercase().contains("fuse")
}

#[cfg(target_os = "linux")]
fn volume_counts_blocks(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    // From <linux/magic.h>: FUSE, NFS, CIFS, SMB2, SMB, 9P.
    const UNCOUNTED: [u32; 6] = [
        0x6573_5546,
        0x0000_6969,
        0xFF53_4D42,
        0xFE53_4D42,
        0x0000_517B,
        0x0102_1997,
    ];
    let Ok(c_path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: zeroed `statfs` is valid input; on non-zero return we read
    // nothing from it.
    let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c_path.as_ptr(), &mut sfs) } != 0 {
        return false;
    }
    !UNCOUNTED.contains(&(sfs.f_type as u32))
}

/// The directory listing carries the allocation NTFS and ReFS keep, and
/// zero there is a file held inside its own record or a cloud placeholder.
#[cfg(windows)]
fn volume_counts_blocks(_path: &Path) -> bool {
    true
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn volume_counts_blocks(_path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reported_allocation_is_kept() {
        let anywhere = Path::new("/nonexistent");
        assert_eq!(believable(10, 4096, None, anywhere), 4096);
        assert_eq!(believable(1 << 30, 4096, Some(1), anywhere), 4096);
        // An empty file takes nothing, whoever says so.
        assert_eq!(believable(0, 0, None, anywhere), 0);
    }

    #[test]
    fn an_unvouched_zero_is_answered_with_the_length() {
        // No device, or a volume that cannot be asked.
        assert_eq!(believable(500, 0, None, Path::new("/nonexistent")), 500);
        // Windows takes every volume's allocation at its word.
        #[cfg(not(windows))]
        assert_eq!(
            believable(500, 0, Some(u64::MAX - 7), Path::new("/nonexistent/ferail")),
            500
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn a_sparse_file_on_a_local_volume_takes_what_it_says() {
        use std::os::unix::fs::MetadataExt;

        let dir = std::env::temp_dir().join(format!("ferail-alloc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("holes.img");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(64 * 1024 * 1024).unwrap();
        drop(file);
        let meta = std::fs::metadata(&path).unwrap();
        let reported = meta.blocks() * 512;
        // The temp volume may or may not make the file sparse; where it
        // does, zero blocks must come through as zero.
        if reported == 0 && volume_counts_blocks(&path) {
            assert_eq!(believable(meta.len(), reported, Some(meta.dev()), &path), 0);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
