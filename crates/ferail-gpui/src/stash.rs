//! The Stash: a process-wide list of files and folders set aside for a
//! later action. Stashing records a path and nothing else: the item
//! stays where it is until a command is run on it from the Stash listing.
//!
//! See [STASH.md](../../../docs/features/STASH.md).

use std::path::{Path, PathBuf};

/// The stashed paths, in the order they were added.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stash {
    paths: Vec<PathBuf>,
}

impl Stash {
    pub fn new(paths: Vec<PathBuf>) -> Self {
        let mut stash = Self::default();
        stash.add(paths);
        stash
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.paths.iter().any(|stashed| stashed == path)
    }

    /// Append the paths not already stashed. Returns how many were new.
    pub fn add(&mut self, paths: impl IntoIterator<Item = PathBuf>) -> usize {
        let before = self.paths.len();
        for path in paths {
            if !self.contains(&path) {
                self.paths.push(path);
            }
        }
        self.paths.len() - before
    }

    /// Forget `paths`. Returns how many were stashed.
    pub fn remove(&mut self, paths: &[PathBuf]) -> usize {
        let before = self.paths.len();
        self.paths.retain(|stashed| !paths.contains(stashed));
        before - self.paths.len()
    }

    pub fn clear(&mut self) {
        self.paths.clear();
    }
}

/// The root of the removable or network volume `path` lives on, when its
/// location says it is on one: `/Volumes/Name` on macOS, a mount below
/// `/media`, `/mnt` or `/run/media` on Linux, the drive or share on
/// Windows. Pure path arithmetic, no I/O.
///
/// A stashed item that cannot be found is forgotten, unless this root is
/// itself absent: the drive is unplugged and the item may come back.
pub fn volume_root(path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use std::path::Component;
        let mut components = path.components();
        match components.next() {
            Some(Component::Prefix(prefix)) => {
                let mut root = PathBuf::from(prefix.as_os_str());
                root.push(std::path::MAIN_SEPARATOR_STR);
                Some(root)
            }
            _ => None,
        }
    }
    #[cfg(not(windows))]
    {
        let depth = if cfg!(target_os = "macos") {
            path.starts_with("/Volumes").then_some(2)
        } else if path.starts_with("/run/media") {
            Some(4)
        } else if path.starts_with("/media") {
            Some(3)
        } else if path.starts_with("/mnt") {
            Some(2)
        } else {
            None
        }?;
        // Depth counts the components after the root `/`.
        let root: PathBuf = path.components().take(depth + 1).collect();
        (root.components().count() == depth + 1 && root != path).then_some(root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_keeps_order_and_skips_what_is_already_there() {
        let mut stash = Stash::default();
        assert_eq!(stash.add([PathBuf::from("/a"), PathBuf::from("/b")]), 2);
        assert_eq!(stash.add([PathBuf::from("/b"), PathBuf::from("/c")]), 1);
        assert_eq!(
            stash.paths(),
            [PathBuf::from("/a"), PathBuf::from("/b"), PathBuf::from("/c")]
        );
    }

    #[test]
    fn remove_reports_only_what_was_stashed() {
        let mut stash = Stash::new(vec![PathBuf::from("/a"), PathBuf::from("/b")]);
        assert_eq!(stash.remove(&[PathBuf::from("/b"), PathBuf::from("/x")]), 1);
        assert_eq!(stash.paths(), [PathBuf::from("/a")]);
        stash.clear();
        assert!(stash.is_empty());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_a_path_on_a_mounted_volume_has_a_volume_root() {
        assert_eq!(
            volume_root(Path::new("/Volumes/Backup/photos/a.jpg")),
            Some(PathBuf::from("/Volumes/Backup"))
        );
        assert_eq!(volume_root(Path::new("/Users/me/a.jpg")), None);
        assert_eq!(volume_root(Path::new("/Volumes/Backup")), None);
        assert_eq!(volume_root(Path::new("/Volumes")), None);
    }
}
