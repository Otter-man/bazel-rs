//! The execution root's output tree (docs/INFO.md): `bazel info
//! execution_root`, `output_path` and `bazel-bin`/`bazel-genfiles`/
//! `bazel-testlogs` name directories below `<state>/execroot/_main`, the
//! native counterpart of Bazel's `<output_base>/execroot/<workspace>`
//! (BlazeDirectories.getExecRoot; the main repository's directory is `_main`
//! under Bzlmod). `<state>` is the workspace's state directory in the
//! cache, `<cache>/worktrees/<name>-<hash>` (crate::worktree,
//! docs/WORKTREES.md): the git worktrees sharing one cache each have their
//! own output tree, so one worktree's build never relinks another's
//! `bazel-bin` (the outputs themselves stay shared in the action cache).
//!
//! Native action outputs live in per-action cache entries
//! (`<cache>/actions/<key>/outputs/<exec path>`, docs/ACTION_OUTPUTS.md),
//! not in one tree. After an executing `build`, `test` or `run`
//! ([`publish`]) every output of the request's actions — executed or a
//! cache hit — is linked at its exec path below the execution root, so
//! `$(bazel-rs info bazel-bin)/pkg/tool` names the built file, as with
//! Bazel's output tree:
//!
//! * a regular file is a hardlink of the published output (one inode: the
//!   outputs are read-only, `0555`), so `/proc/self/exe` of a binary
//!   started through the tree is the tree path and its `.runfiles` sibling
//!   resolves; a symlink is the fallback when the hardlink fails (another
//!   filesystem, the inode's link limit);
//! * a directory output (a tree artifact) and an output symlink with an
//!   absolute text are a symlink to the published path; an output symlink
//!   with a relative text (an unresolved symlink artifact, rules_js's
//!   package links) is a symlink with the same text, which resolves at its
//!   exec path like in Bazel's one output tree (B41);
//! * a runfiles tree (`Transform::RunfilesTree`, whose only declared output
//!   is `<exe>.runfiles/MANIFEST`) links the whole `<exe>.runfiles`
//!   directory.
//!
//! An entry already linking the same output is left alone (one `lstat` or
//! `readlink`), anything else at the path is replaced atomically (a
//! temporary link renamed over it). Entries of earlier builds stay until a
//! later build replaces them, like Bazel's output tree. Failing to update
//! the tree never fails the build (the caller warns).

use crate::action::ActionResult;
use crate::dir_stamps::DirectoryStamp;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

/// The main repository's execution root directory name under Bzlmod
/// (RepositoryUtils.WORKSPACE_SYMLINK_NAME, bazel/repository/RepositoryUtils.java:41).
pub const MAIN_DIRECTORY: &str = "_main";

/// `<state>/execroot/_main` of this process's workspace
/// (crate::worktree::state_directory; without an installed workspace,
/// `<cache>/execroot/_main`).
pub fn execution_root(cache: &Path) -> PathBuf {
    execution_root_below(&crate::worktree::state_directory(cache))
}

/// `<output_base>/execroot/_main` (BlazeDirectories.getExecRoot), for the
/// native output base: a workspace's state directory.
pub fn execution_root_below(output_base: &Path) -> PathBuf {
    output_base.join("execroot").join(MAIN_DIRECTORY)
}

/// `<state>/execroot/_main/bazel-out` of this process's workspace
/// ([`execution_root`]).
pub fn output_path(cache: &Path) -> PathBuf {
    execution_root(cache).join("bazel-out")
}

/// `<output_base>/execroot/_main/bazel-out` (BlazeDirectories.getOutputPath).
pub fn output_path_below(output_base: &Path) -> PathBuf {
    execution_root_below(output_base).join("bazel-out")
}

/// Where `run` starts a target ([`run_paths`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunPaths {
    /// The program (`$0`).
    pub executable: PathBuf,
    /// `BUILD_EXECROOT`.
    pub root: PathBuf,
    /// `<exe>.runfiles`, when the target has a runfiles tree.
    pub runfiles: Option<PathBuf>,
}

/// The run target's tree as the scheduler published it: the tree entry's
/// `<exe>.runfiles` directory, its executable sibling and its root
/// (crate::engine::RunRunfiles).
#[derive(Clone, Copy, Debug)]
pub struct PublishedTree<'a> {
    pub directory: &'a Path,
    pub executable: &'a Path,
    pub root: &'a Path,
}

/// Where `run` starts a target (B101, docs/RUNFILES_SHARED_TREE.md): in the
/// workspace's output tree X, like genuine's `<output_base>/execroot/_main`
/// — `$0` = `X/<exec path>`, its `.runfiles` (and `.runfiles_manifest`,
/// `.repo_mapping`) beside it, `BUILD_EXECROOT` = X — so a program finds
/// the other outputs beside its own path. `executable` is the published
/// executable (an action cache entry; a source file target's workspace
/// path is kept as it is).
///
/// X serves the executable when its entry has the published one's kind: a
/// regular file for a regular file (its hardlink, one inode, so
/// `/proc/self/exe` is the X path), a symlink for a symlink output
/// (`sh_binary`'s), and the tree's directory is there. Otherwise — a hardlink that fell back to a symlink (`EXDEV`:
/// an `--output_base` on another file system; `EMLINK`), or a missing entry
/// (a failed publication, which warned) — `run` starts the tree entry's
/// executable sibling as before B101, whose `.runfiles` is beside it, or
/// the published executable itself.
pub fn run_paths(
    cache: &Path,
    executable: &Path,
    executable_exec: &Path,
    tree: Option<PublishedTree<'_>>,
) -> RunPaths {
    let root = execution_root(cache);
    let entry = || match tree {
        Some(tree) => RunPaths {
            executable: tree.executable.to_path_buf(),
            root: tree.root.to_path_buf(),
            runfiles: Some(tree.directory.to_path_buf()),
        },
        None => RunPaths {
            executable: executable.to_path_buf(),
            root: root.clone(),
            runfiles: None,
        },
    };
    if exec_path(&cache.join("actions"), executable).is_none() {
        return entry();
    }
    let in_tree = root.join(executable_exec);
    let (Ok(published), Ok(linked)) = (
        fs::symlink_metadata(executable),
        fs::symlink_metadata(&in_tree),
    ) else {
        return entry();
    };
    // A regular file where the published one is (normally its hardlink;
    // another command's version is put back by [`publish_for_run`] before
    // the exec), a symlink for a symlink output.
    let serves = if published.file_type().is_file() {
        linked.file_type().is_file()
    } else {
        linked.file_type().is_symlink()
    };
    let runfiles = match tree {
        Some(tree) => {
            let Ok(relative) = tree.directory.strip_prefix(tree.root) else {
                return entry();
            };
            let directory = root.join(relative);
            if !directory.is_dir() {
                return entry();
            }
            Some(directory)
        }
        None => None,
    };
    if !serves {
        return entry();
    }
    RunPaths {
        executable: in_tree,
        root,
        runfiles,
    }
}

/// After [`publish_for_run`], under its lock: whether the output tree holds
/// *this* run's executable (and runfiles tree) where [`run_paths`] starts it.
/// The relink skips a source that is gone and only reports a failed rename,
/// so another command's version could still be there: a regular file must
/// be the published one's inode, a symlink output's link must name what the
/// published one does, and the runfiles directory must link this run's
/// tree. A mismatch is an error — `run` never starts another command's
/// program. Paths outside the output tree (the fallback to the tree entry,
/// a source file) are what they are and pass.
pub fn verify_run_paths(
    cache: &Path,
    paths: &RunPaths,
    executable: &Path,
    tree: Option<PublishedTree<'_>>,
) -> Result<(), String> {
    let root = execution_root(cache);
    let mismatch = |what: &str, path: &Path, expected: &Path| {
        format!(
            "cannot run: the output tree does not hold this run's {what}: {} is not {} (another command of this workspace replaced it, or its cache entry is gone); run the command again",
            path.display(),
            expected.display()
        )
    };
    if paths.executable.starts_with(&root) {
        let same = match (
            fs::symlink_metadata(executable),
            fs::symlink_metadata(&paths.executable),
        ) {
            (Ok(published), Ok(linked)) if published.file_type().is_file() => {
                linked.file_type().is_file()
                    && linked.dev() == published.dev()
                    && linked.ino() == published.ino()
            }
            (Ok(published), Ok(linked)) if published.file_type().is_symlink() => {
                // link_entry's text: a relative link keeps its own, an
                // absolute one names the published link.
                let wanted = fs::read_link(executable)
                    .ok()
                    .filter(|text| text.is_relative())
                    .unwrap_or_else(|| executable.to_path_buf());
                linked.file_type().is_symlink()
                    && fs::read_link(&paths.executable).is_ok_and(|text| text == wanted)
            }
            _ => false,
        };
        if !same {
            return Err(mismatch("executable", &paths.executable, executable));
        }
    }
    if let (Some(tree), Some(runfiles)) = (tree, &paths.runfiles)
        && runfiles.starts_with(&root)
        && fs::read_link(runfiles).ok().as_deref() != Some(tree.directory)
    {
        return Err(mismatch("runfiles tree", runfiles, tree.directory));
    }
    Ok(())
}

/// The outcome of one [`publish`].
#[derive(Debug, Default)]
pub struct Published {
    /// Entries created or replaced.
    pub linked: usize,
    /// Entries that already linked their output.
    pub unchanged: usize,
    /// The first failure (the remaining outputs are still linked).
    pub error: Option<String>,
}

/// Link every output of `results` at its exec path below the execution root
/// of `cache`. `runfiles_trees` are the ids of the request's
/// `Transform::RunfilesTree` actions.
///
/// O(changed), not O(outputs): the tree keeps a record of what it linked
/// ([`Record`]) and of its directories' stamps (crate::dir_stamps). A
/// directory that still shows its stamp, reached from the root through real
/// directories only, still holds exactly the entries the record lists (an entry is replaced only by
/// a rename or removal in its directory), so an output the record lists
/// there with the same source, and for a hardlink the same inode the cache
/// check found the published output to be (crate::action::published_kind),
/// is left alone without inspecting it. Everything else takes the
/// per-entry check. A directory is stamped only when it was settled
/// (crate::digest_memo::RACY_MARGIN) and unchanged while this build
/// published, so the directories a build changed are checked once more by
/// the next one.
pub fn publish(
    cache: &Path,
    results: &BTreeMap<String, ActionResult>,
    runfiles_trees: &HashSet<String>,
) -> Published {
    let actions = cache.join("actions");
    // (exec path, source) in result order.
    let mut wanted: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (id, result) in results {
        let runfiles_tree = runfiles_trees.contains(id);
        for output in &result.outputs {
            let Some(exec) = exec_path(&actions, output) else {
                continue;
            };
            if runfiles_tree {
                // `<exe>.runfiles/MANIFEST`: the whole directory.
                if let (Some(source), Some(exec)) = (output.parent(), exec.parent()) {
                    wanted.push((exec.to_path_buf(), source.to_path_buf()));
                }
            } else {
                wanted.push((exec, output.clone()));
            }
        }
    }
    let lock = lock_publication(cache);
    let mut published = publish_wanted(cache, &wanted, true);
    if let Err(error) = lock {
        published.error.get_or_insert(error);
    }
    published
}

/// What `run` executes, linked again right before it execs (B101,
/// docs/RUNFILES_SHARED_TREE.md): its published outputs (the executable, a
/// runfiles tree's directory, the other `run` artifacts and every generated
/// runfile; anything outside the action cache is skipped), each at its exec
/// path, under the publication lock, which the caller keeps until the exec
/// closes it (`O_CLOEXEC`). Another command of the workspace may have
/// published other versions since this command's [`publish`]; this puts
/// back what the run's manifest and paths name, and holds the tree until
/// the program starts — genuine's server lock guarantees the same before its
/// client execs. Usually every entry is unchanged (the record's shortcut).
pub fn publish_for_run<'a>(
    cache: &Path,
    outputs: impl IntoIterator<Item = &'a Path>,
) -> (Published, Option<PublicationLock>) {
    let actions = cache.join("actions");
    let wanted: Vec<(PathBuf, PathBuf)> = outputs
        .into_iter()
        .filter_map(|output| Some((exec_path(&actions, output)?, output.to_path_buf())))
        .collect();
    // The record is read, never rewritten here: the graph's publication
    // kept it, and the hold stays as short as the relink (the next build's
    // publication stamps what this one changed).
    match lock_publication(cache) {
        Ok(lock) => (publish_wanted(cache, &wanted, false), Some(lock)),
        Err(error) => {
            let mut published = publish_wanted(cache, &wanted, false);
            published.error.get_or_insert(error);
            (published, None)
        }
    }
}

/// The output tree's publication lock (`<state>/execroot.lock`, B101):
/// held exclusively while a command links outputs into the tree, and by
/// `run` from its last publication until it execs, so a concurrent command
/// of the same workspace never relinks a path between the two (genuine
/// runs one command per output base). Released when dropped, on exec
/// (the file is `O_CLOEXEC`) or at exit. `clean` needs none: it holds the
/// output base lock exclusively.
#[derive(Debug)]
pub struct PublicationLock {
    file: fs::File,
}

impl Drop for PublicationLock {
    fn drop(&mut self) {
        let _ = fs2::FileExt::unlock(&self.file);
    }
}

/// The publication lock's file name in the state directory.
pub const PUBLICATION_LOCK: &str = "execroot.lock";

/// How long a command waits for the publication lock before it says so.
const LOCK_NOTE_AFTER: std::time::Duration = std::time::Duration::from_secs(1);

/// Take the publication lock of this process's workspace (its state
/// directory, crate::worktree::state_directory), waiting for another
/// holder (a note after [`LOCK_NOTE_AFTER`]).
pub fn lock_publication(cache: &Path) -> Result<PublicationLock, String> {
    lock_publication_file(
        &crate::worktree::state_directory(cache).join(PUBLICATION_LOCK),
        &mut |path| {
            crate::note!(
                "bazel-rs: waiting for another command of this workspace to finish linking its output tree ({})",
                path.display()
            );
        },
    )
}

fn lock_publication_file(
    path: &Path,
    waiting: &mut dyn FnMut(&Path),
) -> Result<PublicationLock, String> {
    let start = std::time::Instant::now();
    let mut noted = false;
    loop {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|error| io("cannot create", parent, &error))?;
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .map_err(|error| io("cannot open", path, &error))?;
        loop {
            match fs2::FileExt::try_lock_exclusive(&file) {
                Ok(()) => break,
                Err(error)
                    if error.kind() == ErrorKind::WouldBlock
                        || error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {}
                Err(error) => return Err(io("cannot lock", path, &error)),
            }
            if !noted && start.elapsed() >= LOCK_NOTE_AFTER {
                waiting(path);
                noted = true;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // The file locked is still the one at its path (a state directory
        // removed meanwhile: lock the new file).
        let current = fs::metadata(path).ok();
        let held = file.metadata().ok();
        if let (Some(current), Some(held)) = (current, held)
            && current.dev() == held.dev()
            && current.ino() == held.ino()
        {
            return Ok(PublicationLock { file });
        }
    }
}

/// [`publish`] of `wanted` (exec path, published source) pairs; with
/// `update_record`, the record of what the tree holds is brought up to date
/// (its directories stamped again, the file rewritten when it changed).
fn publish_wanted(cache: &Path, wanted: &[(PathBuf, PathBuf)], update_record: bool) -> Published {
    let start = SystemTime::now();
    let root = execution_root(cache);
    let mut tree = Tree {
        root: root.clone(),
        verified: HashSet::new(),
        published: Published::default(),
    };
    let record_path = record_path(&root);
    let mut changed = false;
    // Every directory that holds a wanted entry, with its ancestors below
    // the root, and the stamps they show now.
    let mut directories: BTreeSet<&Path> = BTreeSet::new();
    for (exec, _) in wanted {
        for ancestor in exec.ancestors().skip(1) {
            if ancestor.as_os_str().is_empty() || !directories.insert(ancestor) {
                break;
            }
        }
    }
    let directories: Vec<&Path> = directories.into_iter().collect();
    // Only these directories (and the root) are looked up or changed below:
    // the record keeps every other one as it is.
    let mut record = Record::read_selected(
        &record_path,
        std::iter::once(Path::new(""))
            .chain(directories.iter().copied())
            .map(|directory| directory.as_os_str().as_bytes())
            .collect(),
    );
    let root_state = crate::dir_stamps::open_directory(None, &root)
        .ok()
        .and_then(|file| file.metadata().ok())
        .and_then(|metadata| DirectoryStamp::of(&metadata));
    let states: HashMap<&Path, DirectoryStamp> = match &root_state {
        Some(_) => directory_states(&root, &directories),
        None => HashMap::new(),
    };
    let state = |directory: &Path| {
        if directory.as_os_str().is_empty() {
            root_state.as_ref()
        } else {
            states.get(directory)
        }
    };
    // Clean: the directory shows its recorded stamp. The walk reached it
    // through real directories only (no symlink at any component), and a
    // directory moved elsewhere has a new change time, so its ancestors
    // need not be unchanged themselves (`bazel-out/` holds the workspace
    // status files, which every build links anew).
    let clean: HashSet<&Path> = std::iter::once(Path::new(""))
        .chain(directories.iter().copied())
        .filter(|directory| {
            let current = state(directory);
            current.is_some()
                && record.directories.get(*directory).map(|entry| &entry.stamp) == current
        })
        .collect();
    // The entries this build checked one by one (found or made), by
    // directory.
    let mut entries: HashMap<&Path, BTreeMap<OsString, Entry>> = HashMap::new();
    let mut pending: Vec<(usize, &Path, &std::ffi::OsStr, &Path, &Path)> = Vec::new();
    for (idx, (exec, source)) in wanted.iter().enumerate() {
        let parent = exec.parent().unwrap_or(Path::new(""));
        let Some(name) = exec.file_name() else {
            continue;
        };
        // A remote-only output (Build without the Bytes) has no file: like
        // Bazel's output tree, nothing is at its path (an earlier build's
        // entry goes).
        if crate::remote_outputs::get(source).is_some() {
            let _ = fs::remove_file(root.join(exec));
            continue;
        }
        if clean.contains(parent)
            && let Some(kind) = crate::action::published_kind(source)
            && record
                .directories
                .get(parent)
                .and_then(|directory| directory.entries.get(name))
                .is_some_and(|entry| {
                    entry.kind == EntryKind::from(kind) && entry.source == source_hash(source)
                })
        {
            tree.published.unchanged += 1;
            continue;
        }
        pending.push((idx, parent, name, exec.as_path(), source.as_path()));
    }
    let dir_set: crate::fast_hash::FxHashSet<&Path> = directories.iter().copied().collect();
    let parallel_safe = pending.len() >= 128
        && !pending
            .iter()
            .any(|(_, _, _, exec, _)| dir_set.contains(exec));
    if parallel_safe {
        // Group by parent directory, verify/create all unique parent
        // directories sequentially top-down, then link distinct parent
        // directories concurrently.
        type PendingEntry<'a> = (usize, &'a std::ffi::OsStr, &'a Path, &'a Path);
        type ParentGroup<'a> = (&'a Path, Vec<PendingEntry<'a>>);
        let mut by_parent: BTreeMap<&Path, Vec<PendingEntry<'_>>> = BTreeMap::new();
        for (idx, parent, name, exec, source) in pending {
            by_parent
                .entry(parent)
                .or_default()
                .push((idx, name, exec, source));
        }
        let mut ready_groups: Vec<ParentGroup<'_>> = Vec::with_capacity(by_parent.len());
        let mut first_error: Option<(usize, String)> = None;
        for (parent, group) in by_parent {
            let parent_path = if parent.as_os_str().is_empty() {
                root.clone()
            } else {
                root.join(parent)
            };
            match tree.real_directory(&parent_path) {
                Ok(()) => ready_groups.push((parent, group)),
                Err(error) => {
                    if let Some((idx, _, _, _)) = group.first()
                        && first_error.as_ref().is_none_or(|(best, _)| idx < best)
                    {
                        first_error = Some((*idx, error));
                    }
                }
            }
        }
        let threads = ready_groups
            .len()
            .min(
                std::thread::available_parallelism()
                    .map_or(1, usize::from)
                    .min(8),
            )
            .max(1);
        let chunk = ready_groups.len().div_ceil(threads);
        let root_ref = &root;
        let parts = std::thread::scope(|scope| {
            let handles: Vec<_> = ready_groups
                .chunks(chunk)
                .map(|groups| {
                    scope.spawn(move || {
                        let mut linked = 0usize;
                        let mut unchanged = 0usize;
                        let mut checks = 0u64;
                        let mut err: Option<(usize, String)> = None;
                        let mut local_entries: Vec<(&Path, BTreeMap<OsString, Entry>)> =
                            Vec::with_capacity(groups.len());
                        for (parent, items) in groups {
                            let mut map: BTreeMap<OsString, Entry> = BTreeMap::new();
                            for &(idx, name, exec, source) in items {
                                checks += 1;
                                match link_in_verified_parent(
                                    source,
                                    &root_ref.join(exec),
                                    &mut linked,
                                    &mut unchanged,
                                ) {
                                    Ok(Some(kind)) => {
                                        map.insert(
                                            name.to_owned(),
                                            Entry {
                                                source: source_hash(source),
                                                kind,
                                            },
                                        );
                                    }
                                    Ok(None) => {}
                                    Err(error) => {
                                        if err.as_ref().is_none_or(|(best, _)| idx < *best) {
                                            err = Some((idx, error));
                                        }
                                    }
                                }
                            }
                            if !map.is_empty() {
                                local_entries.push((parent, map));
                            }
                        }
                        (linked, unchanged, checks, err, local_entries)
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("output_tree worker panicked"))
                .collect::<Vec<_>>()
        });
        for (linked, unchanged, checks, err, local_entries) in parts {
            tree.published.linked += linked;
            tree.published.unchanged += unchanged;
            #[cfg(test)]
            ENTRY_CHECKS.with(|c| c.set(c.get() + checks));
            let _ = checks;
            if let Some((idx, error)) = err
                && first_error.as_ref().is_none_or(|(best, _)| idx < *best)
            {
                first_error = Some((idx, error));
            }
            for (parent, map) in local_entries {
                entries.entry(parent).or_default().extend(map);
            }
        }
        if let Some((_, error)) = first_error {
            tree.published.error.get_or_insert(error);
        }
    } else {
        for (_, parent, name, exec, source) in pending {
            match tree.link(source, &root.join(exec)) {
                Ok(Some(kind)) => {
                    entries.entry(parent).or_default().insert(
                        name.to_owned(),
                        Entry {
                            source: source_hash(source),
                            kind,
                        },
                    );
                }
                Ok(None) => {}
                Err(error) => {
                    tree.published.error.get_or_insert(error);
                }
            }
        }
    }
    if !update_record {
        return tree.published;
    }
    // The next record: clean directories keep their stamps and entries;
    // every other directory this build looked at is stamped
    // when it was settled and unchanged since it was looked at, with the
    // entries found in it now. Directories of earlier builds' outputs keep
    // theirs.
    for directory in std::iter::once(Path::new("")).chain(directories.iter().copied()) {
        if clean.contains(directory) {
            // Entries found unchanged in a clean directory join its record
            // (one it lacked); one this build replaced changed the
            // directory, whose stamp then no longer matches.
            if let Some(found) = entries.remove(directory)
                && let Some(recorded) = record.directories.get_mut(directory)
            {
                for (name, entry) in found {
                    if recorded.entries.get(&name) != Some(&entry) {
                        recorded.entries.insert(name, entry);
                        changed = true;
                    }
                }
            }
            continue;
        }
        let before = state(directory);
        let after = DirectoryStamp::at(&root.join(directory));
        match (before, after) {
            (Some(before), Some(after)) if *before == after && after.settled(start) => {
                let recorded = RecordedDirectory {
                    stamp: after,
                    entries: entries.remove(directory).unwrap_or_default(),
                };
                if record.directories.get(directory) != Some(&recorded) {
                    record.directories.insert(directory.to_path_buf(), recorded);
                    changed = true;
                }
            }
            _ => {
                changed |= record.directories.remove(directory).is_some();
            }
        }
    }
    if changed {
        // Failing to keep the record only costs the next build its shortcut.
        let _ = record.write(&record_path);
    }
    tree.published
}

/// The stamps the `directories` (relative to `root`, a real directory)
/// show now; a directory missing from the map is missing, no real
/// directory, or below such a path. Walked on several threads, each over a
/// contiguous part of the directories in component order (with the
/// ancestors of its first one), each lookup relative to its parent's
/// descriptor (crate::dir_stamps::walk).
fn directory_states<'a>(
    root: &Path,
    directories: &[&'a Path],
) -> HashMap<&'a Path, DirectoryStamp> {
    const PER_THREAD: usize = 1024;
    let threads = directories
        .len()
        .div_ceil(PER_THREAD)
        .clamp(1, 16)
        .min(std::thread::available_parallelism().map_or(1, usize::from));
    let chunk = directories.len().div_ceil(threads).max(1);
    let walk_part = |part: &[&'a Path]| -> Vec<(&'a Path, DirectoryStamp)> {
        let Some(first) = part.first() else {
            return Vec::new();
        };
        // The part's directories after the ancestors of its first one,
        // so that each is opened below its parent.
        let mut names: Vec<PathBuf> = first
            .ancestors()
            .skip(1)
            .filter(|ancestor| !ancestor.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .collect();
        let ancestors = names.len();
        names.extend(part.iter().map(|directory| directory.to_path_buf()));
        let Ok(root_file) = crate::dir_stamps::open_directory(None, root) else {
            return Vec::new();
        };
        let mut found = Vec::with_capacity(part.len());
        crate::dir_stamps::walk(root_file, &names, |index, stamp| {
            if index >= ancestors
                && let Some(stamp) = stamp
            {
                found.push((part[index - ancestors], stamp));
            }
            true
        });
        found
    };
    if threads == 1 {
        return walk_part(directories).into_iter().collect();
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = directories
            .chunks(chunk)
            .map(|part| scope.spawn(move || walk_part(part)))
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap_or_default())
            .collect()
    })
}

/// The output tree's record, next to the execution root (outside it).
fn record_path(root: &Path) -> PathBuf {
    root.with_file_name(RECORD_NAME)
}

const RECORD_NAME: &str = ".bazel-rs-output-tree";
const RECORD_MAGIC: &[u8; 8] = b"BZRSOTRE";
const RECORD_VERSION: u32 = 2;
/// Magic, version, the first 8 bytes of the body's blake3 hash.
const RECORD_HEADER: usize = 8 + 4 + 8;

/// What an output tree entry is: a hardlink of this inode, or a symlink.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum EntryKind {
    File { device: u64, inode: u64 },
    Link,
}

impl From<crate::action::PublishedKind> for EntryKind {
    fn from(kind: crate::action::PublishedKind) -> Self {
        match kind {
            crate::action::PublishedKind::File { device, inode } => Self::File { device, inode },
            crate::action::PublishedKind::Link => Self::Link,
        }
    }
}

/// One entry: the first 16 bytes of the blake3 hash of its source path,
/// and its kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    source: [u8; 16],
    kind: EntryKind,
}

fn source_hash(source: &Path) -> [u8; 16] {
    let hash = blake3::hash(source.as_os_str().as_bytes());
    hash.as_bytes()[..16].try_into().expect("16 bytes")
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RecordedDirectory {
    stamp: DirectoryStamp,
    /// The entries known to be in the directory in that state, by name.
    entries: BTreeMap<OsString, Entry>,
}

/// The record: stamped directories (relative to the execution root; the
/// root itself is the empty path) and their entries.
///
/// A build reads only the directories it looks at ([`Record::read_selected`]:
/// the record of every earlier build's outputs is megabytes, decoded without
/// copying, and only the selected directories are materialized); the
/// others stay in `kept`, the record's verified body, and are written back
/// exactly as they were.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Record {
    directories: HashMap<PathBuf, RecordedDirectory>,
    /// The verified body the record was read from (`None`: read whole, or
    /// no record) and the directories taken from it into `directories`.
    kept: Option<(Vec<u8>, HashSet<Vec<u8>>)>,
}

/// The record's encoding: paths and names as bytes (not necessarily UTF-8).
/// Written and read as [`BorrowedRecordFile`], the same bytes.
#[cfg(test)]
#[derive(Serialize, Deserialize)]
struct RecordFile {
    directories: Vec<EncodedDirectory>,
}

/// A directory's path, stamp and entries (name, entry).
#[cfg(test)]
type EncodedDirectory = (Vec<u8>, DirectoryStamp, Vec<(Vec<u8>, Entry)>);

/// [`RecordFile`] decoded without copying names (postcard spells a byte
/// vector and a byte slice alike: a length, then the bytes).
#[derive(Serialize, Deserialize)]
struct BorrowedRecordFile<'a> {
    #[serde(borrow)]
    directories: Vec<BorrowedDirectory<'a>>,
}

type BorrowedDirectory<'a> = (&'a [u8], DirectoryStamp, Vec<(&'a [u8], Entry)>);

impl Record {
    /// The verified body of the record at `path`; `None` when it is
    /// missing, foreign or corrupt (no record).
    fn body(path: &Path) -> Option<Vec<u8>> {
        let mut bytes = fs::read(path).ok()?;
        let (header, body) = bytes.split_at_checked(RECORD_HEADER)?;
        if &header[..8] != RECORD_MAGIC
            || header[8..12] != RECORD_VERSION.to_le_bytes()
            || header[12..20] != blake3::hash(body).as_bytes()[..8]
        {
            return None;
        }
        bytes.drain(..RECORD_HEADER);
        Some(bytes)
    }

    /// The record at `path` with only the `selected` directories (by their
    /// bytes) in [`Record::directories`]; the others are kept to be written
    /// back unchanged. Empty when the record is missing, foreign or corrupt.
    fn read_selected(path: &Path, selected: HashSet<&[u8]>) -> Self {
        let Some(body) = Self::body(path) else {
            return Self::default();
        };
        let Ok(file) = postcard::from_bytes::<BorrowedRecordFile<'_>>(&body) else {
            return Self::default();
        };
        let directories: HashMap<PathBuf, RecordedDirectory> = file
            .directories
            .into_iter()
            .filter(|(directory, _, _)| selected.contains(directory))
            .map(materialize)
            .collect();
        let selected = selected.into_iter().map(<[u8]>::to_vec).collect();
        Self {
            directories,
            kept: Some((body, selected)),
        }
    }

    /// Replace the record at `path` atomically.
    fn write(&self, path: &Path) -> std::io::Result<()> {
        let kept = match &self.kept {
            Some((body, selected)) => postcard::from_bytes::<BorrowedRecordFile<'_>>(body)
                .map_err(std::io::Error::other)?
                .directories
                .into_iter()
                .filter(|(directory, _, _)| !selected.contains(*directory))
                .collect(),
            None => Vec::new(),
        };
        let mut directories: Vec<BorrowedDirectory<'_>> = self
            .directories
            .iter()
            .map(|(directory, recorded)| {
                (
                    directory.as_os_str().as_bytes(),
                    recorded.stamp.clone(),
                    recorded
                        .entries
                        .iter()
                        .map(|(name, entry)| (name.as_bytes(), entry.clone()))
                        .collect(),
                )
            })
            .chain(kept)
            .collect();
        directories.sort_by(|a, b| a.0.cmp(b.0));
        let body = postcard::to_stdvec(&BorrowedRecordFile { directories })
            .map_err(std::io::Error::other)?;
        let mut bytes = Vec::with_capacity(RECORD_HEADER + body.len());
        bytes.extend_from_slice(RECORD_MAGIC);
        bytes.extend_from_slice(&RECORD_VERSION.to_le_bytes());
        bytes.extend_from_slice(&blake3::hash(&body).as_bytes()[..8]);
        bytes.extend_from_slice(&body);
        let temporary = temporary(path);
        let written = fs::write(&temporary, &bytes).and_then(|()| fs::rename(&temporary, path));
        if written.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        written
    }
}

/// A decoded directory of the record.
fn materialize((directory, stamp, entries): BorrowedDirectory<'_>) -> (PathBuf, RecordedDirectory) {
    (
        PathBuf::from(OsStr::from_bytes(directory)),
        RecordedDirectory {
            stamp,
            entries: entries
                .into_iter()
                .map(|(name, entry)| (OsStr::from_bytes(name).to_owned(), entry))
                .collect(),
        },
    )
}

/// Link one published directory at its exec path `exec` (below
/// `bazel-out/`) in the output tree of `cache`: a test action's testlogs
/// directory, published below `<cache>/tests/<key>/` (crate::test_runner).
pub fn link_directory(cache: &Path, exec: &Path, source: &Path) -> Result<(), String> {
    if exec.components().next() != Some(Component::Normal("bazel-out".as_ref()))
        || exec
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(format!(
            "internal error: {} is no output exec path",
            exec.display()
        ));
    }
    let root = execution_root(cache);
    let mut tree = Tree {
        root: root.clone(),
        verified: HashSet::new(),
        published: Published::default(),
    };
    tree.link(source, &root.join(exec)).map(drop)
}

/// The exec path of a published action output
/// `<cache>/actions/<key>/outputs/<exec path>`; only paths below
/// `bazel-out/` (every action output's root).
fn exec_path(actions: &Path, output: &Path) -> Option<PathBuf> {
    let relative = output.strip_prefix(actions).ok()?;
    let mut components = relative.components();
    let _key = components.next()?;
    if components.next()? != Component::Normal("outputs".as_ref()) {
        return None;
    }
    let exec = components.as_path();
    let mut parts = exec.components();
    if parts.next()? != Component::Normal("bazel-out".as_ref()) {
        return None;
    }
    // Exec paths are normalized; refuse anything that could leave the tree.
    if exec
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(exec.to_path_buf())
}

#[cfg(test)]
thread_local! {
    /// Test hook: output tree entries checked one by one on this thread.
    static ENTRY_CHECKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

struct Tree {
    root: PathBuf,
    /// Directories of the tree known to be real directories in this run.
    verified: HashSet<PathBuf>,
    published: Published,
}

impl Tree {
    /// Link `source` at `destination`; what the entry is now (`None`:
    /// nothing is published at `source`).
    fn link(&mut self, source: &Path, destination: &Path) -> Result<Option<EntryKind>, String> {
        #[cfg(test)]
        ENTRY_CHECKS.with(|checks| checks.set(checks.get() + 1));
        let parent = destination
            .parent()
            .ok_or_else(|| format!("output tree path {} has no parent", destination.display()))?;
        let metadata = match fs::symlink_metadata(source) {
            Ok(metadata) => metadata,
            // Nothing published at this path (never expected): nothing to link.
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(io("cannot inspect", source, &error)),
        };
        self.real_directory(parent)?;
        link_entry(
            source,
            &metadata,
            destination,
            &mut self.published.linked,
            &mut self.published.unchanged,
        )
    }

    /// Make `directory` (below the tree root) a real directory: never write
    /// through a symlink an earlier build left (a tree artifact or runfiles
    /// directory link), which points into the action cache.
    fn real_directory(&mut self, directory: &Path) -> Result<(), String> {
        if self.verified.contains(directory) {
            return Ok(());
        }
        if directory == self.root || !directory.starts_with(&self.root) {
            fs::create_dir_all(directory)
                .map_err(|error| io("cannot create directory", directory, &error))?;
            self.verified.insert(directory.to_path_buf());
            return Ok(());
        }
        if let Some(parent) = directory.parent() {
            self.real_directory(parent)?;
        }
        match fs::symlink_metadata(directory) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Ok(_) => {
                fs::remove_file(directory)
                    .map_err(|error| io("cannot replace", directory, &error))?;
                create_directory(directory)?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => create_directory(directory)?,
            Err(error) => return Err(io("cannot inspect", directory, &error)),
        }
        self.verified.insert(directory.to_path_buf());
        Ok(())
    }
}

fn link_in_verified_parent(
    source: &Path,
    destination: &Path,
    linked: &mut usize,
    unchanged: &mut usize,
) -> Result<Option<EntryKind>, String> {
    let metadata = match fs::symlink_metadata(source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io("cannot inspect", source, &error)),
    };
    link_entry(source, &metadata, destination, linked, unchanged)
}

fn link_entry(
    source: &Path,
    metadata: &fs::Metadata,
    destination: &Path,
    linked: &mut usize,
    unchanged: &mut usize,
) -> Result<Option<EntryKind>, String> {
    let file = EntryKind::File {
        device: metadata.dev(),
        inode: metadata.ino(),
    };
    let current = fs::symlink_metadata(destination).ok();
    if metadata.file_type().is_file() {
        if current.as_ref().is_some_and(|current| {
            current.file_type().is_file()
                && current.dev() == metadata.dev()
                && current.ino() == metadata.ino()
        }) {
            *unchanged += 1;
            return Ok(Some(file));
        }
        // Fast path on fresh output trees: direct hard_link is atomic and avoids
        // temporary-file unlink + rename syscalls when destination is absent.
        if current.is_none() && fs::hard_link(source, destination).is_ok() {
            *linked += 1;
            return Ok(Some(file));
        }
        let temporary = temporary(destination);
        let _ = fs::remove_file(&temporary);
        if fs::hard_link(source, &temporary).is_ok() {
            return replace_entry(&temporary, destination, linked).map(|()| Some(file));
        }
    }
    // A published symlink output with a relative text (an unresolved
    // symlink artifact: rules_js's `node_modules/<pkg>` package links)
    // keeps its text, as in Bazel's one output tree: it resolves at the
    // same exec path here, where its target's own entry is (B41). A
    // link into its cache entry would resolve there, beside nothing.
    let text = if metadata.file_type().is_symlink() {
        fs::read_link(source).ok().filter(|text| text.is_relative())
    } else {
        None
    };
    let wanted = text.as_deref().unwrap_or(source);
    if current
        .as_ref()
        .is_some_and(|current| current.file_type().is_symlink())
        && fs::read_link(destination).is_ok_and(|target| target == wanted)
    {
        *unchanged += 1;
        return Ok(Some(EntryKind::Link));
    }
    if current.is_none() && std::os::unix::fs::symlink(wanted, destination).is_ok() {
        *linked += 1;
        return Ok(Some(EntryKind::Link));
    }
    // A directory, a symlink, or a file that cannot be hardlinked.
    let temporary = temporary(destination);
    let _ = fs::remove_file(&temporary);
    std::os::unix::fs::symlink(wanted, &temporary)
        .map_err(|error| io("cannot link", &temporary, &error))?;
    replace_entry(&temporary, destination, linked).map(|()| Some(EntryKind::Link))
}

/// Rename `temporary` over `destination`; a real directory there (an
/// earlier build's tree below a path that is now one output) is removed
/// first.
fn replace_entry(temporary: &Path, destination: &Path, linked: &mut usize) -> Result<(), String> {
    let renamed = fs::rename(temporary, destination).or_else(|error| {
        let directory =
            fs::symlink_metadata(destination).is_ok_and(|current| current.file_type().is_dir());
        if !directory {
            return Err(error);
        }
        fs::remove_dir_all(destination)?;
        fs::rename(temporary, destination)
    });
    match renamed {
        Ok(()) => {
            *linked += 1;
            Ok(())
        }
        Err(error) => {
            let _ = fs::remove_file(temporary);
            Err(io("cannot publish", destination, &error))
        }
    }
}

fn create_directory(directory: &Path) -> Result<(), String> {
    match fs::create_dir(directory) {
        // A concurrent command created it.
        Err(error) if error.kind() != ErrorKind::AlreadyExists => {
            Err(io("cannot create directory", directory, &error))
        }
        _ => Ok(()),
    }
}

/// A sibling temporary name for `destination`, private to this process.
fn temporary(destination: &Path) -> PathBuf {
    let name = destination
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    destination.with_file_name(format!(".{name}.bazel-rs-tmp.{}", std::process::id()))
}

fn io(what: &str, path: &Path, error: &std::io::Error) -> String {
    format!("{what} '{}': {error}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(outputs: &[&Path]) -> ActionResult {
        ActionResult {
            outputs: outputs.iter().map(|path| path.to_path_buf()).collect(),
            cache_hit: false,
            remote_hit: false,
            remote_executed: false,
            runner: None,
            additional_spawns: 0,
            critical: std::time::Duration::ZERO,
            trees: BTreeMap::new(),
        }
    }

    fn write(path: &Path, text: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn stamp(inode: u64) -> DirectoryStamp {
        DirectoryStamp {
            device: 1,
            inode,
            mode: 0o40755,
            mtime: (1, 2),
            ctime: (3, 4),
        }
    }

    /// The borrowed encoding is the owned one byte for byte, and a record
    /// read for some directories writes every other one back unchanged.
    #[test]
    fn selected_records_keep_the_other_directories_byte_for_byte() {
        let entry = |source: u8, kind: EntryKind| Entry {
            source: [source; 16],
            kind,
        };
        let owned = RecordFile {
            directories: vec![
                (
                    Vec::new(),
                    stamp(1),
                    vec![(b"bazel-out".to_vec(), entry(1, EntryKind::Link))],
                ),
                (
                    b"bazel-out/a".to_vec(),
                    stamp(2),
                    vec![
                        (
                            b"f".to_vec(),
                            entry(
                                2,
                                EntryKind::File {
                                    device: 1,
                                    inode: 9,
                                },
                            ),
                        ),
                        (b"g\xff".to_vec(), entry(3, EntryKind::Link)),
                    ],
                ),
                (b"bazel-out/b".to_vec(), stamp(3), Vec::new()),
            ],
        };
        let body = postcard::to_stdvec(&owned).unwrap();
        let borrowed = postcard::from_bytes::<BorrowedRecordFile<'_>>(&body).unwrap();
        assert_eq!(postcard::to_stdvec(&borrowed).unwrap(), body);

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(RECORD_NAME);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(RECORD_MAGIC);
        bytes.extend_from_slice(&RECORD_VERSION.to_le_bytes());
        bytes.extend_from_slice(&blake3::hash(&body).as_bytes()[..8]);
        bytes.extend_from_slice(&body);
        fs::write(&path, &bytes).unwrap();

        let selected: HashSet<&[u8]> = [&b"bazel-out/a"[..], b"bazel-out/new"].into();
        let mut record = Record::read_selected(&path, selected);
        assert_eq!(
            record.directories.keys().collect::<Vec<_>>(),
            [&PathBuf::from("bazel-out/a")]
        );
        // Unchanged: the same file again.
        record.write(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bytes);
        // A selected directory removed, another added: the rest is kept.
        record.directories.remove(Path::new("bazel-out/a"));
        record.directories.insert(
            PathBuf::from("bazel-out/new"),
            RecordedDirectory {
                stamp: stamp(4),
                entries: BTreeMap::new(),
            },
        );
        record.write(&path).unwrap();
        let reread = Record::read_selected(
            &path,
            [&b""[..], b"bazel-out/a", b"bazel-out/b", b"bazel-out/new"].into(),
        );
        let mut names: Vec<_> = reread.directories.keys().cloned().collect();
        names.sort();
        assert_eq!(
            names,
            [
                PathBuf::from(""),
                PathBuf::from("bazel-out/b"),
                PathBuf::from("bazel-out/new")
            ]
        );
        assert_eq!(reread.directories[Path::new("")].entries.len(), 1);
        // A corrupt record reads as none.
        fs::write(&path, b"garbage").unwrap();
        assert!(
            Record::read_selected(&path, HashSet::new())
                .directories
                .is_empty()
        );
    }

    #[test]
    fn exec_paths_are_below_bazel_out_only() {
        let actions = Path::new("/c/actions");
        assert_eq!(
            exec_path(
                actions,
                Path::new("/c/actions/k/outputs/bazel-out/k8-fastbuild/bin/p/f")
            ),
            Some(PathBuf::from("bazel-out/k8-fastbuild/bin/p/f"))
        );
        assert_eq!(
            exec_path(actions, Path::new("/c/actions/k/outputs/elsewhere/f")),
            None
        );
        assert_eq!(
            exec_path(actions, Path::new("/c/actions/k/other/bazel-out/f")),
            None
        );
        assert_eq!(exec_path(actions, Path::new("/d/bazel-out/f")), None);
    }

    #[test]
    fn publishes_files_trees_and_runfiles_directories() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path();
        let bin = "bazel-out/k8-fastbuild/bin";
        let file = cache.join(format!("actions/a/outputs/{bin}/pkg/tool"));
        write(&file, "tool");
        let tree = cache.join(format!("actions/b/outputs/{bin}/pkg/tree"));
        write(&tree.join("x"), "x");
        let manifest = cache.join(format!(
            "actions/c/outputs/{bin}/pkg/tool.runfiles/MANIFEST"
        ));
        write(&manifest, "");
        write(&manifest.with_file_name("entry"), "e");
        let mut results = BTreeMap::new();
        results.insert("a".to_owned(), result(&[&file]));
        results.insert("b".to_owned(), result(&[&tree]));
        results.insert("c".to_owned(), result(&[&manifest]));
        let trees = HashSet::from(["c".to_owned()]);
        let published = publish(cache, &results, &trees);
        assert_eq!(published.error, None);
        assert_eq!(published.linked, 3);
        let out = output_path(cache).join("k8-fastbuild/bin/pkg");
        let linked = fs::symlink_metadata(out.join("tool")).unwrap();
        assert!(linked.file_type().is_file());
        assert_eq!(linked.ino(), fs::metadata(&file).unwrap().ino());
        assert_eq!(fs::read_link(out.join("tree")).unwrap(), tree);
        assert_eq!(fs::read_to_string(out.join("tree/x")).unwrap(), "x");
        assert_eq!(
            fs::read_to_string(out.join("tool.runfiles/entry")).unwrap(),
            "e"
        );
        // Unchanged entries are left alone.
        let again = publish(cache, &results, &trees);
        assert_eq!((again.linked, again.unchanged), (0, 3));
    }

    /// `run` starts the output tree's executable (B101) when that is the
    /// published one — a hardlink of the regular file, or a symlink for a
    /// symlink output — and the tree's directory is there; otherwise the
    /// tree entry's sibling (a symlink fallback: `EXDEV`, `EMLINK`; a
    /// missing entry), or the published executable without a tree. A
    /// source file keeps its path.
    #[test]
    fn run_paths_prefer_the_output_tree_and_fall_back_to_the_entry() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path();
        let bin = "bazel-out/k8-fastbuild/bin";
        let exec = PathBuf::from(format!("{bin}/pkg/tool"));
        let file = cache.join("actions/a/outputs").join(&exec);
        write(&file, "#!/bin/sh\n");
        let tree_root = cache.join("actions/t/outputs");
        let tree_directory = tree_root.join(format!("{bin}/pkg/tool.runfiles"));
        let sibling = tree_root.join(&exec);
        write(&tree_directory.join("MANIFEST"), "");
        write(&sibling, "#!/bin/sh\n");
        let tree = PublishedTree {
            directory: &tree_directory,
            executable: &sibling,
            root: &tree_root,
        };
        let entry = RunPaths {
            executable: sibling.clone(),
            root: tree_root.clone(),
            runfiles: Some(tree_directory.clone()),
        };
        // Nothing published yet: the entry.
        assert_eq!(run_paths(cache, &file, &exec, Some(tree)), entry);
        let mut results = BTreeMap::new();
        results.insert("a".to_owned(), result(&[&file]));
        results.insert("t".to_owned(), result(&[&tree_directory.join("MANIFEST")]));
        let published = publish(cache, &results, &HashSet::from(["t".to_owned()]));
        assert_eq!(published.error, None);
        let x = execution_root(cache);
        assert_eq!(
            run_paths(cache, &file, &exec, Some(tree)),
            RunPaths {
                executable: x.join(&exec),
                root: x.clone(),
                runfiles: Some(x.join(format!("{bin}/pkg/tool.runfiles"))),
            }
        );
        assert_eq!(
            run_paths(cache, &file, &exec, None),
            RunPaths {
                executable: x.join(&exec),
                root: x.clone(),
                runfiles: None,
            }
        );
        // Another command's version (another regular file): still X, the
        // run's last publication puts its own back before the exec.
        fs::remove_file(x.join(&exec)).unwrap();
        write(&x.join(&exec), "#!/bin/sh\nother\n");
        assert_eq!(
            run_paths(cache, &file, &exec, None).executable,
            x.join(&exec)
        );
        // The hardlink fell back to a symlink (another file system).
        fs::remove_file(x.join(&exec)).unwrap();
        std::os::unix::fs::symlink(&file, x.join(&exec)).unwrap();
        assert_eq!(run_paths(cache, &file, &exec, Some(tree)), entry);
        assert_eq!(
            run_paths(cache, &file, &exec, None),
            RunPaths {
                executable: file.clone(),
                root: x.clone(),
                runfiles: None,
            }
        );
        // A symlink output (sh_binary's executable) is a symlink in X too.
        let link = cache.join("actions/s/outputs").join(&exec);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("/workspace/pkg/tool.sh", &link).unwrap();
        fs::remove_file(x.join(&exec)).unwrap();
        std::os::unix::fs::symlink(&link, x.join(&exec)).unwrap();
        assert_eq!(
            run_paths(cache, &link, &exec, Some(tree)).executable,
            x.join(&exec)
        );
        // A source file target.
        let source = temp.path().join("workspace/pkg/script.sh");
        assert_eq!(
            run_paths(cache, &source, Path::new("pkg/script.sh"), None),
            RunPaths {
                executable: source.clone(),
                root: x,
                runfiles: None,
            }
        );
    }

    /// [`verify_run_paths`] after the run's relink: the output tree must hold
    /// this run's executable and tree; another command's file left there (a
    /// relink whose source is gone does nothing) is an error.
    #[test]
    fn the_run_checks_that_the_output_tree_holds_its_own_executable() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path();
        let bin = "bazel-out/k8-fastbuild/bin";
        let exec = PathBuf::from(format!("{bin}/pkg/tool"));
        let file = cache.join("actions/a/outputs").join(&exec);
        write(&file, "#!/bin/sh\nmine\n");
        let tree_root = cache.join("actions/t/outputs");
        let tree_directory = tree_root.join(format!("{bin}/pkg/tool.runfiles"));
        let sibling = tree_root.join(&exec);
        write(&tree_directory.join("MANIFEST"), "");
        write(&sibling, "#!/bin/sh\nmine\n");
        let tree = PublishedTree {
            directory: &tree_directory,
            executable: &sibling,
            root: &tree_root,
        };
        let mut results = BTreeMap::new();
        results.insert("a".to_owned(), result(&[&file]));
        results.insert("t".to_owned(), result(&[&tree_directory.join("MANIFEST")]));
        assert_eq!(
            publish(cache, &results, &HashSet::from(["t".to_owned()])).error,
            None
        );
        let paths = run_paths(cache, &file, &exec, Some(tree));
        let x = execution_root(cache);
        assert_eq!(paths.executable, x.join(&exec));
        assert_eq!(verify_run_paths(cache, &paths, &file, Some(tree)), Ok(()));
        // Another command's version, and this run's entry gone (collected):
        // the relink cannot put it back.
        fs::remove_file(x.join(&exec)).unwrap();
        write(&x.join(&exec), "#!/bin/sh\nother\n");
        let gone = cache.join("actions/gone/outputs").join(&exec);
        let (published, lock) = publish_for_run(cache, [gone.as_path()]);
        assert_eq!(published.error, None);
        drop(lock);
        let error = verify_run_paths(cache, &paths, &gone, Some(tree)).unwrap_err();
        assert!(
            error.contains("does not hold this run's executable"),
            "{error}"
        );
        assert!(verify_run_paths(cache, &paths, &file, Some(tree)).is_err());
        // The relink puts this run's file back.
        let (published, _lock) = publish_for_run(cache, [file.as_path(), tree_directory.as_path()]);
        assert_eq!(published.error, None);
        assert_eq!(verify_run_paths(cache, &paths, &file, Some(tree)), Ok(()));
        drop(_lock);
        // Another tree linked at the runfiles directory.
        let runfiles = x.join(format!("{bin}/pkg/tool.runfiles"));
        fs::remove_file(&runfiles).unwrap();
        std::os::unix::fs::symlink(cache.join("actions/other/outputs"), &runfiles).unwrap();
        let error = verify_run_paths(cache, &paths, &file, Some(tree)).unwrap_err();
        assert!(error.contains("runfiles tree"), "{error}");
        // A symlink output: the link must name the published one.
        let link = cache.join("actions/s/outputs").join(&exec);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink("/workspace/pkg/tool.sh", &link).unwrap();
        fs::remove_file(x.join(&exec)).unwrap();
        std::os::unix::fs::symlink(&link, x.join(&exec)).unwrap();
        let paths = run_paths(cache, &link, &exec, None);
        assert_eq!(verify_run_paths(cache, &paths, &link, None), Ok(()));
        fs::remove_file(x.join(&exec)).unwrap();
        std::os::unix::fs::symlink("/elsewhere", x.join(&exec)).unwrap();
        assert!(verify_run_paths(cache, &paths, &link, None).is_err());
        // Started from the tree entry (the fallback): nothing in X to check.
        let entry = RunPaths {
            executable: sibling.clone(),
            root: tree_root.clone(),
            runfiles: Some(tree_directory.clone()),
        };
        assert_eq!(verify_run_paths(cache, &entry, &file, Some(tree)), Ok(()));
    }

    /// [`publish_for_run`] reads the record (its shortcut) but never
    /// rewrites it: the hold stays the relink.
    #[test]
    fn the_run_relink_reads_the_record_without_rewriting_it() {
        crate::dir_stamps::SETTLE_ALL.with(|settle| settle.set(true));
        let temp = tempfile::tempdir().unwrap();
        let cache = fs::canonicalize(temp.path()).unwrap();
        let cache = cache.as_path();
        let bin = "bazel-out/k8-fastbuild/bin";
        let exec = PathBuf::from(format!("{bin}/pkg/tool"));
        let file = cache.join("actions/a/outputs").join(&exec);
        write(&file, "tool");
        let mut results = BTreeMap::new();
        results.insert("a".to_owned(), result(&[&file]));
        // The second publication finds its directories unchanged and
        // stamps them (coarse directory times: not within one tick).
        assert_eq!(publish(cache, &results, &HashSet::new()).error, None);
        std::thread::sleep(std::time::Duration::from_millis(30));
        assert_eq!(publish(cache, &results, &HashSet::new()).error, None);
        let record = record_path(&execution_root(cache));
        let before = fs::read(&record).expect("the publication wrote a record");
        let x = execution_root(cache).join(&exec);
        fs::remove_file(&x).unwrap();
        write(&x, "other");
        let (published, _lock) = publish_for_run(cache, [file.as_path()]);
        assert_eq!((published.error, published.linked), (None, 1));
        assert_eq!(fs::read(&record).unwrap(), before);
        assert_eq!(fs::read_to_string(&x).unwrap(), "tool");
        crate::dir_stamps::SETTLE_ALL.with(|settle| settle.set(false));
    }

    /// [`publish_for_run`] links the run's outputs again and keeps the
    /// publication lock; another publisher waits for it (and says so after
    /// a second).
    #[test]
    fn the_run_holds_the_publication_lock_until_it_drops_it() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().to_path_buf();
        let bin = "bazel-out/k8-fastbuild/bin";
        let file = cache.join(format!("actions/a/outputs/{bin}/pkg/tool"));
        write(&file, "tool");
        let (published, lock) = publish_for_run(&cache, [file.as_path()]);
        assert_eq!((published.error, published.linked), (None, 1));
        let lock = lock.expect("the run holds the lock");
        let path = crate::worktree::state_directory(&cache).join(PUBLICATION_LOCK);
        let waiter = std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let mut noted = None;
            let held = lock_publication_file(&path, &mut |_| noted = Some(start.elapsed()))
                .expect("the lock");
            (start.elapsed(), noted, held)
        });
        std::thread::sleep(std::time::Duration::from_millis(1300));
        drop(lock);
        let (waited, noted, _held) = waiter.join().unwrap();
        assert!(
            waited >= std::time::Duration::from_millis(1200),
            "{waited:?}"
        );
        assert!(
            noted.is_some_and(|after| after >= LOCK_NOTE_AFTER),
            "{noted:?}"
        );
    }

    /// [`publish`] is O(changed): once its directories are stamped, an
    /// entry the record lists with the output's source and inode is left
    /// alone without inspecting it; anything that changed a directory, or a
    /// source published again (another inode), is checked and relinked.
    #[test]
    fn unchanged_directories_are_not_checked_entry_by_entry() {
        let temp = tempfile::tempdir().unwrap();
        let cache = fs::canonicalize(temp.path()).unwrap();
        let cache = cache.as_path();
        let bin = "bazel-out/k8-fastbuild/bin";
        let file = cache.join(format!("actions/a/outputs/{bin}/pkg/tool"));
        write(&file, "tool");
        let other = cache.join(format!("actions/a/outputs/{bin}/pkg/sub/data"));
        write(&other, "data");
        let mut results = BTreeMap::new();
        results.insert("a".to_owned(), result(&[&file, &other]));
        let checks = || ENTRY_CHECKS.with(std::cell::Cell::get);
        let publish = || {
            // Directory times have a coarse granularity: a change and the
            // relink after it must not fall into one tick, which the settled
            // rule guarantees outside this test (SETTLE_ALL).
            std::thread::sleep(std::time::Duration::from_millis(30));
            let before = checks();
            let published = publish(cache, &results, &HashSet::new());
            assert_eq!(published.error, None);
            (published.linked, published.unchanged, checks() - before)
        };
        let out = output_path(cache).join("k8-fastbuild/bin/pkg");
        assert_eq!(publish(), (2, 0, 2));
        crate::dir_stamps::SETTLE_ALL.with(|settle| settle.set(true));
        // The cache check's view of the outputs (crate::action::published_kind).
        crate::action::remember_published_file(cache, &file);
        crate::action::remember_published_file(cache, &other);
        // Unchanged since the last build, but not stamped yet: checked once.
        assert_eq!(publish(), (0, 2, 2));
        assert!(record_path(&execution_root(cache)).exists());
        assert_eq!(publish(), (0, 2, 0));
        // An entry replaced in the tree is found through its directory.
        fs::remove_file(out.join("tool")).unwrap();
        write(&out.join("tool"), "edited");
        assert_eq!(publish(), (1, 1, 1));
        assert_eq!(fs::read_to_string(out.join("tool")).unwrap(), "tool");
        // The output published again (a new inode at the same path).
        assert_eq!(publish(), (0, 2, 1));
        fs::remove_file(&file).unwrap();
        write(&file, "tool v2");
        crate::action::remember_published_file(cache, &file);
        assert_eq!(publish(), (1, 1, 1));
        assert_eq!(fs::read_to_string(out.join("tool")).unwrap(), "tool v2");
        assert_eq!(publish(), (0, 2, 1));
        assert_eq!(publish(), (0, 2, 0));
        // A directory of the tree replaced by a symlink is never trusted.
        let moved = out.with_file_name("moved");
        fs::rename(out.join("sub"), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, out.join("sub")).unwrap();
        // (Its parent changed too: both entries are checked.)
        assert_eq!(publish(), (1, 1, 2));
        assert!(!fs::symlink_metadata(out.join("sub")).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(out.join("sub/data")).unwrap(), "data");
        // A corrupt record is no record.
        fs::write(record_path(&execution_root(cache)), b"BZRSOTRE").unwrap();
        assert_eq!(publish(), (0, 2, 2));
        crate::dir_stamps::SETTLE_ALL.with(|settle| settle.set(false));
    }

    #[test]
    fn replaces_earlier_entries_without_writing_through_links() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path();
        let bin = "bazel-out/k8-fastbuild/bin";
        // An earlier build's tree artifact at pkg/d, now a package
        // directory holding a file output.
        let tree = cache.join(format!("actions/old/outputs/{bin}/pkg/d"));
        write(&tree.join("keep"), "old");
        let mut results = BTreeMap::new();
        results.insert("old".to_owned(), result(&[&tree]));
        assert_eq!(publish(cache, &results, &HashSet::new()).error, None);
        let file = cache.join(format!("actions/new/outputs/{bin}/pkg/d/f"));
        write(&file, "new");
        // An earlier real directory where a file output now is.
        let replaced = cache.join(format!("actions/new/outputs/{bin}/pkg/g"));
        write(&replaced, "g");
        let stale = output_path(cache).join("k8-fastbuild/bin/pkg/g/stale");
        write(&stale, "stale");
        let mut results = BTreeMap::new();
        results.insert("new".to_owned(), result(&[&file, &replaced]));
        let published = publish(cache, &results, &HashSet::new());
        assert_eq!(published.error, None);
        let out = output_path(cache).join("k8-fastbuild/bin/pkg");
        assert!(!fs::symlink_metadata(out.join("d")).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(out.join("d/f")).unwrap(), "new");
        // The old action entry was not written through.
        assert!(!tree.join("f").exists());
        assert_eq!(fs::read_to_string(out.join("g")).unwrap(), "g");
    }
}
