//! A macOS change detector for large, published source directories.
//! Keep descriptors for both files and directories. Directory timestamps
//! alone miss edits to an existing file. Any event or error permanently
//! disables the shortcut for this value.
use super::{SourceDirectory, read_source_directory, repository_tree_file};
use nix::sys::event::{EvFlags, EventFilter, FilterFlag, KEvent, Kqueue};
use std::fs::{self, File};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

static OPEN: AtomicUsize = AtomicUsize::new(0);

#[derive(Default, Clone)]
pub(super) struct Watch(Arc<OnceLock<Option<Mutex<Option<Tree>>>>>);

// Only the contents belong to source directory equality.
impl PartialEq for Watch {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for Watch {}

struct Tree {
    queue: Kqueue,
    files: Vec<File>,
    root_id: (u64, u64),
}

impl Drop for Tree {
    fn drop(&mut self) {
        OPEN.fetch_sub(self.files.len(), Ordering::Relaxed);
    }
}

fn event(fd: i32) -> KEvent {
    KEvent::new(
        fd as usize,
        EventFilter::EVFILT_VNODE,
        EvFlags::EV_ADD | EvFlags::EV_CLEAR,
        FilterFlag::NOTE_WRITE
            | FilterFlag::NOTE_EXTEND
            | FilterFlag::NOTE_DELETE
            | FilterFlag::NOTE_RENAME
            | FilterFlag::NOTE_REVOKE
            | FilterFlag::NOTE_ATTRIB
            | FilterFlag::NOTE_LINK,
        0,
        0,
    )
}

impl Tree {
    fn register(root: &Path) -> io::Result<Self> {
        let limit = nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_NOFILE)?.0;
        let budget = (limit as usize / 4).min(65536);
        let info = fs::symlink_metadata(root)?;
        let mut tree = Self {
            queue: Kqueue::new()?,
            files: Vec::new(),
            root_id: (info.dev(), info.ino()),
        };
        let mut pending = vec![root.to_owned()];
        while let Some(path) = pending.pop() {
            let file = File::options()
                .read(true)
                .custom_flags(libc::O_EVTONLY | libc::O_NOFOLLOW)
                .open(&path)?;
            let directory = file.metadata()?.is_dir();
            let change = event(file.as_raw_fd());
            OPEN.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                (n < budget).then_some(n + 1)
            })
            .map_err(|_| io::Error::other("directory watch budget exhausted"))?;
            tree.files.push(file);
            tree.queue.kevent(&[change], &mut [], None)?;
            if directory {
                // Register before listing, so changes during enumeration are visible.
                for child in fs::read_dir(path)? {
                    let child = child?;
                    if child.file_type()?.is_symlink() {
                        // The parent reports link replacement. The target must
                        // be in the physical tree watched by this queue.
                        let link = child.path();
                        let mut resolved = link.parent().expect("child").to_path_buf();
                        for component in fs::read_link(&link)?.components() {
                            resolved = fs::canonicalize(resolved.join(component))?;
                            if !resolved.starts_with(root) {
                                return Err(io::Error::other("external directory link"));
                            }
                        }
                        if !fs::canonicalize(&link)?.starts_with(root) {
                            return Err(io::Error::other("external directory link"));
                        }
                    } else {
                        pending.push(child.path());
                    }
                }
            }
        }
        Ok(tree)
    }

    fn unchanged(&self, root: &Path) -> bool {
        let mut events = [event(0)];
        fs::symlink_metadata(root).is_ok_and(|m| (m.dev(), m.ino()) == self.root_id)
            && matches!(
                self.queue.kevent(
                    &[],
                    &mut events,
                    Some(libc::timespec {
                        tv_sec: 0,
                        tv_nsec: 0
                    })
                ),
                Ok(0)
            )
    }
}

pub(super) fn unchanged(directory: &SourceDirectory, cache: Option<&Path>) -> bool {
    let root = &directory.root;
    if directory.files.len() < 128
        || !directory.dangling.is_empty()
        || !cache.is_some_and(|c| repository_tree_file(c, root))
    {
        return false;
    }
    let state = directory.watch.0.get_or_init(|| {
        let tree = Tree::register(root).ok()?;
        // The first scan predates registration. Close that gap before
        // trusting negative event polls, even on concurrent first use.
        let current = read_source_directory(root, cache).ok()?;
        (current == *directory && tree.unchanged(root)).then(|| Mutex::new(Some(tree)))
    });
    let Some(state) = state else { return false };
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    if guard.as_ref().is_some_and(|tree| tree.unchanged(root)) {
        return true;
    }
    *guard = None;
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    #[test]
    fn verifies_before_reuse_and_falls_back_on_a_change() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().canonicalize().unwrap();
        let sdk = cache
            .join("repositories/direct/trees")
            .join("a".repeat(64))
            .join("sdk");
        fs::create_dir_all(&sdk).unwrap();
        for n in 0..130 {
            fs::write(sdk.join(n.to_string()), "abc").unwrap();
        }
        let first = read_source_directory(&sdk, Some(&cache)).unwrap();
        assert!(unchanged(&first, Some(&cache)));
        assert!(unchanged(&first, Some(&cache)));
        fs::write(sdk.join("12"), "xyz").unwrap();
        assert!(!unchanged(&first, Some(&cache)));
        assert!(!unchanged(&first, Some(&cache)));
    }

    #[test]
    fn observes_file_edits_and_namespace_changes() {
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().canonicalize().unwrap().join("sdk");
        fs::create_dir_all(root.join("include")).unwrap();
        let header = root.join("include/x.h");
        fs::write(&header, "abc").unwrap();
        symlink("include/x.h", root.join("link")).unwrap();
        let watch = Tree::register(&root).unwrap();
        assert!(watch.unchanged(&root));
        fs::write(&header, "xyz").unwrap();
        assert!(!watch.unchanged(&root));
        let watch = Tree::register(&root).unwrap();
        fs::write(root.join("include/new.h"), "").unwrap();
        assert!(!watch.unchanged(&root));
        let watch = Tree::register(&root).unwrap();
        fs::remove_file(root.join("link")).unwrap();
        assert!(!watch.unchanged(&root));
        symlink("../outside", root.join("link")).unwrap();
        fs::write(parent.path().join("outside"), "").unwrap();
        assert!(Tree::register(&root).is_err());
    }
}
