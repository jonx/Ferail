//! Snapshots for destructive operations. Retain one digest per top-level
//! item, even for a directory with millions of children. Never follow links.
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Stamp {
    kind: fs::FileType,
    len: u64,
    modified: SystemTime,
    created: Option<SystemTime>,
    #[cfg(unix)]
    identity: (u64, u64),
    #[cfg(unix)]
    change: (i64, i64),
    #[cfg(windows)]
    identity: (u32, u64),
}

impl Stamp {
    pub(crate) fn read(path: &Path) -> io::Result<Self> {
        Self::from_meta(path, &fs::symlink_metadata(path)?)
    }

    pub(crate) fn from_meta(_path: &Path, m: &fs::Metadata) -> io::Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            kind: m.file_type(),
            len: m.len(),
            modified: m.modified()?,
            created: m.created().ok(),
            #[cfg(unix)]
            identity: (m.dev(), m.ino()),
            #[cfg(unix)]
            change: (m.ctime(), m.ctime_nsec()),
            #[cfg(windows)]
            identity: windows_id(_path)?,
        })
    }

    pub(crate) fn check(&self, path: &Path) -> io::Result<()> {
        if Self::read(path)? != *self {
            return Err(changed(path));
        }
        Ok(())
    }
}

#[cfg(windows)]
fn windows_id(path: &Path) -> io::Result<(u32, u64)> {
    use std::os::windows::fs::OpenOptionsExt;

    use windows::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let file = fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    handle_id(&file)
}

#[cfg(windows)]
fn handle_id(file: &fs::File) -> io::Result<(u32, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns the live handle and info is writable.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info) }
        .map_err(|_| io::Error::last_os_error())?;
    Ok((
        info.dwVolumeSerialNumber,
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    ))
}

/// Refuse to truncate a file if its name was rebound during backup.
pub fn check_open_file(path: &Path, file: &fs::File) -> io::Result<()> {
    ferail_core::path_guard::assert_off_ui_thread("guarded::check_open_file");
    let stamp = Stamp::read(path)?;
    if !stamp.kind.is_file() || stamp != Stamp::from_meta(path, &file.metadata()?)? {
        return Err(changed(path));
    }
    #[cfg(windows)]
    if stamp.identity != handle_id(file)? {
        return Err(changed(path));
    }
    Ok(())
}

fn changed(path: &Path) -> io::Error {
    io::Error::other(format!("{} changed during the operation", path.display()))
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub path: PathBuf,
    digest: blake3::Hash,
}

impl Snapshot {
    pub fn capture(path: &Path, cancel: &AtomicBool) -> io::Result<Self> {
        ferail_core::path_guard::assert_off_ui_thread("Snapshot::capture");
        let digest = walk(path, cancel, |_, _| Ok(()))?;
        Ok(Self {
            path: path.into(),
            digest,
        })
    }

    pub fn check(&self, cancel: &AtomicBool) -> io::Result<()> {
        if Self::capture(&self.path, cancel)?.digest != self.digest {
            return Err(changed(&self.path));
        }
        Ok(())
    }

    /// Check the entire inventory before touching anything. Then delete
    /// leaves individually and only remove empty directories. A late arrival
    /// must never be swept up by a recursive delete.
    pub fn remove_unchanged(&self) -> io::Result<()> {
        ferail_core::path_guard::assert_off_ui_thread("Snapshot::remove_unchanged");
        let mut entries = Vec::new();
        let digest = walk(&self.path, &AtomicBool::new(false), |p, stamp| {
            entries.push((p.to_owned(), stamp));
            Ok(())
        })?;
        if digest != self.digest {
            return Err(changed(&self.path));
        }
        for (path, stamp) in entries.into_iter().rev() {
            // Without native extended attributes, removing `x` makes macOS
            // remove `._x` with it.
            #[cfg(target_os = "macos")]
            if is_gone(&path)? {
                continue;
            }
            if stamp.kind.is_dir() {
                // Removing our own children changes directory timestamps.
                let current = Stamp::read(&path)?;
                if current.kind != stamp.kind || current.identity != stamp.identity {
                    return Err(changed(&path));
                }
                fs::remove_dir(path)?;
            } else {
                stamp.check(&path)?;
                fs::remove_file(path)?;
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn is_gone(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e),
    }
}

fn walk(
    path: &Path,
    cancel: &AtomicBool,
    mut visit: impl FnMut(&Path, Stamp) -> io::Result<()>,
) -> io::Result<blake3::Hash> {
    use std::hash::Hash;
    struct Digest<'a>(&'a mut blake3::Hasher);
    impl std::hash::Hasher for Digest<'_> {
        fn finish(&self) -> u64 {
            u64::from_le_bytes(self.0.finalize().as_bytes()[..8].try_into().unwrap())
        }
        fn write(&mut self, data: &[u8]) {
            self.0.update(data);
        }
    }
    let mut stack = vec![path.to_owned()];
    let mut hash = blake3::Hasher::new();
    while let Some(p) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let stamp = Stamp::read(&p)?;
        let bytes = p.as_os_str().as_encoded_bytes();
        hash.update(&bytes.len().to_le_bytes()).update(bytes);
        stamp.hash(&mut Digest(&mut hash));
        if stamp.kind.is_dir() {
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if fs::symlink_metadata(&p)?.file_attributes() & 0x400 != 0 {
                    return Err(io::ErrorKind::Unsupported.into());
                }
            }
            let start = stack.len();
            for entry in fs::read_dir(&p)? {
                if cancel.load(Ordering::Relaxed) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                stack.push(entry?.path());
            }
            stack[start..].sort_unstable();
        }
        visit(&p, stamp)?;
    }
    Ok(hash.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuses_edited_or_enlarged_trees() {
        let root = std::env::temp_dir().join(format!("ferail-undo-test-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let file = root.join("first");
        fs::write(&file, b"first").unwrap();
        let cancel = AtomicBool::new(false);
        let snap = Snapshot::capture(&root, &cancel).unwrap();
        fs::write(&file, b"edited").unwrap();
        assert!(snap.remove_unchanged().is_err());
        let snap = Snapshot::capture(&root, &cancel).unwrap();
        fs::write(root.join("new"), b"new").unwrap();
        assert!(snap.remove_unchanged().is_err());
        assert_eq!(fs::read(file).unwrap(), b"edited");
        Snapshot::capture(&root, &cancel)
            .unwrap()
            .remove_unchanged()
            .unwrap();
        assert!(!root.exists());
    }
}
