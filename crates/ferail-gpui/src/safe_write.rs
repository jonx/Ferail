//! Durable in-place file rewrites shared by the built-in editors
//! (docs/features/TEXT_EDITOR.md, docs/features/IMAGE_EDITOR.md).
//!
//! Two steps: (1) the full new contents go to a unique hidden sibling, so
//! the bytes are durably on disk before the original is touched; (2) the
//! original is rewritten **in place**, same inode, so Finder tags, ACLs,
//! permissions, and the creation date all survive, which a rename-over
//! would silently drop. Then the sibling is removed. If step 2 fails
//! midway the sibling stays behind; the caller composes the user-facing
//! message and names it as the recovery copy.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) struct SafeWriteError {
    /// The underlying I/O error, already stringified.
    pub error: String,
    /// The surviving backup sibling, when the new bytes made it to disk.
    pub backup: Option<PathBuf>,
}

/// Blocking: background executor only.
pub(crate) fn write_bytes_in_place(
    path: &Path,
    bytes: &[u8],
    purpose: &str,
) -> Result<(), SafeWriteError> {
    ferail_core::path_guard::assert_off_ui_thread("safe_write::write_bytes_in_place");
    use std::io::Write;
    let before = |e: std::io::Error| SafeWriteError {
        error: e.to_string(),
        backup: None,
    };
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        opts.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let mut file = opts.open(path).map_err(before)?;
    let check = ferail_fs_native::guarded::check_open_file;
    check(path, &file).map_err(before)?;
    let original = file
        .metadata()
        .map_err(before)?
        .modified()
        .map_err(before)?;
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let tmp = path.with_file_name(format!(
        ".ferail-{purpose}-{}-{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    backup(&tmp, |f| f.write_all(bytes)).map_err(before)?;
    let result = (|| -> std::io::Result<()> {
        check(path, &file)?;
        if file.metadata()?.modified()? != original {
            return Err(std::io::Error::other("File changed during save"));
        }
        file.set_len(0)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        check(path, &file)
    })();
    result.map_err(|e| SafeWriteError {
        error: e.to_string(),
        backup: Some(tmp.clone()),
    })?;
    std::fs::remove_file(&tmp).map_err(|e| SafeWriteError {
        error: e.to_string(),
        backup: Some(tmp),
    })
}

fn backup(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    if let Err(e) = write(&mut file).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, io::Write};
    #[test]
    fn backup_preserves_collisions_and_cleans_short_writes() {
        let path = std::env::temp_dir().join(format!("ferail-save-{}", std::process::id()));
        assert!(
            backup(&path, |f| {
                f.write_all(b"short")?;
                Err(std::io::Error::other("full"))
            })
            .is_err()
        );
        assert!(!path.exists());
        backup(&path, |f| f.write_all(b"old")).unwrap();
        assert!(backup(&path, |f| f.write_all(b"new")).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert!(write_bytes_in_place(&path, b"ok", "test").is_ok());
        assert_eq!(fs::read(&path).unwrap(), b"ok");
        fs::remove_file(path).unwrap();
    }
}
