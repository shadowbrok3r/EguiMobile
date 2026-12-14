//! Moves a pack from an app's own folder to the shared one, keeping one whole copy at every step.

use crate::pack::MARKER;
use crate::store::{free_bytes, inspect, remove_tree, seal, Landed, PackInfo, Place, State, Store, DESCRIPTOR};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const CHUNK: usize = 1024 * 1024;
/// Free space a copy leaves over.
const SPARE: u64 = 64 * 1024 * 1024;

/// Where a move has got to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// About to rename the private pack into the shared folder.
    Renaming,
    Copying,
    /// Reading the copy back against the original.
    Checking,
    /// About to give the checked copy its name.
    Landing,
    /// The shared pack is in place and the private one is still there.
    Landed,
    /// The private pack has its hidden name and is about to be deleted.
    Deleting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Moved {
    Renamed,
    Copied,
    /// The same pack was in the shared folder already.
    AlreadyShared,
}

#[derive(Debug, thiserror::Error)]
pub enum MoveError {
    #[error("Cancelled.")]
    Cancelled,
    #[error("the pack is not installed")]
    Missing,
    #[error("the installed copy is damaged ({0})")]
    Damaged(String),
    #[error("the shared folder holds a different model under this name")]
    Different,
    #[error("not enough space")]
    NoSpace { needed: u64, free: u64 },
    #[error("{0}")]
    Io(io::Error),
}

impl From<io::Error> for MoveError {
    fn from(e: io::Error) -> Self {
        if e.kind() == io::ErrorKind::Interrupted { MoveError::Cancelled } else { MoveError::Io(e) }
    }
}

/// Whatever a lock hands out to be held.
pub trait Held {}
impl<T> Held for T {}

/// A move and what it needs from the app around it.
pub struct Mover<'a> {
    pub store: &'a Store,
    /// Called at every step with bytes done and expected; may block, and `Interrupted` cancels.
    pub at: &'a mut dyn FnMut(Step, u64, u64) -> io::Result<()>,
    /// Called before the given pack directory is renamed; nothing may open it while held.
    pub lock: &'a dyn Fn(&Path) -> io::Result<Box<dyn Held + 'a>>,
    pub rename: fn(&Path, &Path) -> io::Result<()>,
    pub free: fn(&Path) -> Option<u64>,
}

impl<'a> Mover<'a> {
    pub fn new(store: &'a Store, at: &'a mut dyn FnMut(Step, u64, u64) -> io::Result<()>, lock: &'a dyn Fn(&Path) -> io::Result<Box<dyn Held + 'a>>) -> Self {
        Self { store, at, lock, rename: |from, to| std::fs::rename(from, to), free: free_bytes }
    }

    /// Move private pack `name`; `known` describes it if it has no descriptor.
    pub fn run(&mut self, name: &str, known: Option<PackInfo>) -> Result<Moved, MoveError> {
        let private = self.store.dir(Place::Private, name).ok_or(MoveError::Missing)?;
        let shared = self.store.dir(Place::Shared, name).ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "the shared folder is not available"))?;
        match inspect(&private) {
            State::Complete => {}
            State::Broken(why) => return Err(MoveError::Damaged(why)),
            State::Absent | State::Unfinished => return Err(MoveError::Missing),
        }
        let described = PackInfo::read(&private)?;
        let info = match described.clone().or(known) {
            Some(info) => info,
            None => PackInfo::measured(&private, name)?,
        };
        if let Some(why) = info.mismatch(&private) {
            return Err(MoveError::Damaged(why));
        }
        if let Some(root) = shared.parent() {
            std::fs::create_dir_all(root)?;
        }

        if inspect(&shared) == State::Complete {
            return self.drop_duplicate(name, &private, &shared, &info);
        }
        if described.is_none() {
            info.write(&private)?;
        }
        if self.renamed(name, &private, &shared)? {
            return Ok(Moved::Renamed);
        }
        match self.copied(name, &private, &info) {
            Ok(Landed::Placed) => {}
            Ok(Landed::AlreadyThere) => return self.drop_duplicate(name, &private, &shared, &info),
            Err(e) => {
                if let Ok(stage) = self.store.stage_dir(Place::Shared, name) {
                    let _ = remove_tree(&stage);
                }
                return Err(e);
            }
        }
        self.delete_private(name, &private, &shared)?;
        Ok(Moved::Copied)
    }

    /// Try to move the directory as it is; false where the filesystem will not.
    fn renamed(&mut self, name: &str, private: &Path, shared: &Path) -> Result<bool, MoveError> {
        (self.at)(Step::Renaming, 0, 0)?;
        let _held = (self.lock)(private)?;
        if inspect(shared) == State::Complete {
            return Ok(false);
        }
        if let Some(old) = self.store.set_aside(Place::Shared, name)? {
            let _ = remove_tree(&old);
        }
        Ok((self.rename)(private, shared).is_ok())
    }

    fn copied(&mut self, name: &str, private: &Path, info: &PackInfo) -> Result<Landed, MoveError> {
        let files = contents(private)?;
        let total: u64 = files.iter().map(|(_, bytes)| bytes).sum();
        let stage = self.store.stage(Place::Shared, name)?;
        if let Some(free) = (self.free)(&stage) {
            let needed = total + SPARE;
            if free < needed {
                return Err(MoveError::NoSpace { needed, free });
            }
        }
        let mut done = 0;
        for (file, bytes) in &files {
            let copied = self.copy(&private.join(file), &stage.join(file), &mut done, total)?;
            if copied != *bytes {
                return Err(MoveError::Damaged(format!("{} changed while it was copied", file.display())));
            }
        }
        if !self.same(private, &stage, &files, total)? {
            return Err(MoveError::Io(io::Error::new(io::ErrorKind::InvalidData, "the copy does not match the original")));
        }
        seal(&stage, info)?;
        (self.at)(Step::Landing, total, total)?;
        let _held = (self.lock)(private)?;
        let landed = self.store.land(&stage, Place::Shared, name)?;
        if landed == Landed::AlreadyThere {
            remove_tree(&stage)?;
        }
        Ok(landed)
    }

    /// Copy one file and wait for it to reach storage.
    fn copy(&mut self, from: &Path, to: &Path, done: &mut u64, total: u64) -> io::Result<u64> {
        let (mut from, mut to) = (File::open(from)?, File::create(to)?);
        let mut buffer = vec![0u8; CHUNK];
        let mut copied = 0;
        loop {
            (self.at)(Step::Copying, *done, total)?;
            let n = from.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            to.write_all(&buffer[..n])?;
            copied += n as u64;
            *done += n as u64;
        }
        to.sync_all()?;
        Ok(copied)
    }

    /// Whether `files` hold the same bytes in both directories.
    fn same(&mut self, one: &Path, other: &Path, files: &[(PathBuf, u64)], total: u64) -> io::Result<bool> {
        let mut done = 0;
        let (mut left, mut right) = (vec![0u8; CHUNK], vec![0u8; CHUNK]);
        for (file, bytes) in files {
            let (mut a, mut b) = (File::open(one.join(file))?, File::open(other.join(file))?);
            if b.metadata()?.len() != *bytes {
                return Ok(false);
            }
            forget_cached(&b);
            let mut remaining = *bytes;
            while remaining > 0 {
                (self.at)(Step::Checking, done, total)?;
                let n = remaining.min(CHUNK as u64) as usize;
                a.read_exact(&mut left[..n])?;
                b.read_exact(&mut right[..n])?;
                if left[..n] != right[..n] {
                    return Ok(false);
                }
                remaining -= n as u64;
                done += n as u64;
            }
        }
        Ok(true)
    }

    /// The shared folder has this pack: compare the graphs and drop the private copy.
    fn drop_duplicate(&mut self, name: &str, private: &Path, shared: &Path, info: &PackInfo) -> Result<Moved, MoveError> {
        if info.mismatch(shared).is_some() {
            return Err(MoveError::Different);
        }
        let files: Vec<(PathBuf, u64)> = info.files.iter().map(|(file, bytes)| (file.into(), *bytes)).collect();
        if !self.same(private, shared, &files, info.size_bytes())? {
            return Err(MoveError::Different);
        }
        self.delete_private(name, private, shared)?;
        Ok(Moved::AlreadyShared)
    }

    fn delete_private(&mut self, name: &str, private: &Path, shared: &Path) -> Result<(), MoveError> {
        (self.at)(Step::Landed, 0, 0)?;
        let aside = {
            let _held = (self.lock)(private)?;
            if inspect(shared) != State::Complete {
                return Err(MoveError::Io(io::Error::new(io::ErrorKind::NotFound, "the shared copy is gone")));
            }
            self.store.set_aside(Place::Private, name)?
        };
        (self.at)(Step::Deleting, 0, 0)?;
        if let Some(aside) = aside {
            remove_tree(&aside)?;
        }
        Ok(())
    }
}

/// The files of a pack that a copy takes along, with their sizes.
fn contents(dir: &Path) -> io::Result<Vec<(PathBuf, u64)>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let (name, meta) = (entry.file_name(), entry.metadata()?);
        if meta.is_file() && name != MARKER && name != DESCRIPTOR && !name.to_string_lossy().starts_with('.') {
            files.push((name.into(), meta.len()));
        }
    }
    files.sort();
    Ok(files)
}

/// Drop a synced file from the page cache, so reading it reads storage.
fn forget_cached(file: &File) {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        use std::os::fd::AsRawFd;
        unsafe { libc::posix_fadvise(file.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let _ = file;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pack::{DECODER, ENCODER};
    use crate::store::tests::{pack, scratch, store, RUNTIME};
    use std::cell::RefCell;

    /// What renaming across filesystems answers.
    fn crossing(_: &Path, _: &Path) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::EXDEV))
    }

    fn unlocked<'a>(_: &Path) -> io::Result<Box<dyn Held + 'a>> {
        Ok(Box::new(()))
    }

    fn run(store: &Store, rename: bool, at: &mut dyn FnMut(Step, u64, u64) -> io::Result<()>) -> Result<Moved, MoveError> {
        let mut mover = Mover::new(store, at, &unlocked);
        if !rename {
            mover.rename = crossing;
        }
        mover.run("a", None)
    }

    fn private(store: &Store) -> PathBuf {
        store.dir(Place::Private, "a").unwrap()
    }

    fn shared(store: &Store) -> PathBuf {
        store.dir(Place::Shared, "a").unwrap()
    }

    /// The pack is in the shared folder alone, with nothing temporary in either.
    fn settled(store: &Store, byte: u8) {
        assert_eq!(inspect(&shared(store)), State::Complete);
        assert_eq!(std::fs::read(shared(store).join(ENCODER)).unwrap(), vec![byte; 3_000_000]);
        assert_eq!(std::fs::read(shared(store).join(DECODER)).unwrap(), vec![byte; 1_500_000]);
        assert_eq!(PackInfo::read(&shared(store)).unwrap().unwrap().size_bytes(), 4_500_000);
        assert!(!private(store).exists());
        for place in [Place::Shared, Place::Private] {
            let left: Vec<_> = std::fs::read_dir(store.root(place).unwrap()).unwrap().flatten().map(|e| e.file_name()).filter(|n| n.to_string_lossy().starts_with('.')).collect();
            assert!(left.is_empty(), "{place:?}: {left:?}");
        }
    }

    #[test]
    fn a_pack_is_renamed_where_that_works_and_copied_where_it_does_not() {
        for rename in [true, false] {
            let root = scratch(&format!("move-{rename}"));
            let store = store(&root);
            pack(&private(&store), 7, false);
            std::fs::write(private(&store).join("notes.txt"), b"kept").unwrap();
            let steps = RefCell::new(Vec::new());
            let moved = run(&store, rename, &mut |step, _, _| {
                if steps.borrow().last() != Some(&step) {
                    steps.borrow_mut().push(step);
                }
                // At no step may another app find a pack that is not whole.
                assert!(matches!(inspect(&shared(&store)), State::Absent | State::Complete));
                Ok(())
            });
            assert_eq!(moved.unwrap(), if rename { Moved::Renamed } else { Moved::Copied });
            settled(&store, 7);
            assert_eq!(std::fs::read(shared(&store).join("notes.txt")).unwrap(), b"kept");
            let expected: &[Step] = if rename { &[Step::Renaming] } else { &[Step::Renaming, Step::Copying, Step::Checking, Step::Landing, Step::Landed, Step::Deleting] };
            assert_eq!(*steps.borrow(), expected);
        }
    }

    #[test]
    fn no_space_changes_nothing() {
        let root = scratch("full");
        let store = store(&root);
        pack(&private(&store), 7, false);
        let mut at = |_: Step, _: u64, _: u64| Ok(());
        let mut mover = Mover::new(&store, &mut at, &unlocked);
        mover.rename = crossing;
        mover.free = |_| Some(5_000_000);
        assert!(matches!(mover.run("a", None), Err(MoveError::NoSpace { needed, free: 5_000_000 }) if needed == 4_500_000 + SPARE));
        assert_eq!(inspect(&private(&store)), State::Complete);
        assert_eq!(std::fs::read_dir(store.root(Place::Shared).unwrap()).unwrap().count(), 0);
    }

    #[test]
    fn an_error_or_a_cancel_part_way_keeps_the_private_pack() {
        for stop in [Step::Renaming, Step::Copying, Step::Checking, Step::Landing] {
            for kind in [io::ErrorKind::Interrupted, io::ErrorKind::StorageFull, io::ErrorKind::PermissionDenied] {
                let root = scratch("stopped");
                let store = store(&root);
                pack(&private(&store), 7, false);
                let result = run(&store, false, &mut |step, done, _| if step == stop && (done > 0 || step == Step::Renaming) { Err(kind.into()) } else { Ok(()) });
                assert_eq!(matches!(result, Err(MoveError::Cancelled)), kind == io::ErrorKind::Interrupted, "{stop:?}");
                assert!(result.is_err());
                assert_eq!(inspect(&private(&store)), State::Complete);
                assert_eq!(std::fs::read_dir(store.root(Place::Shared).unwrap()).unwrap().count(), 0, "{stop:?}");
            }
        }
    }

    #[test]
    fn with_both_places_filled_the_same_pack_is_kept_once() {
        let root = scratch("twice");
        let store = store(&root);
        pack(&private(&store), 7, false);
        pack(&shared(&store), 7, true);
        assert_eq!(run(&store, true, &mut |step, _, _| {
            assert!(!matches!(step, Step::Renaming | Step::Copying));
            Ok(())
        }).unwrap(), Moved::AlreadyShared);
        settled(&store, 7);
    }

    #[test]
    fn a_different_shared_pack_leaves_both_alone() {
        let root = scratch("different");
        let store = store(&root);
        pack(&private(&store), 7, false);
        pack(&shared(&store), 8, true);
        assert!(matches!(run(&store, true, &mut |_, _, _| Ok(())), Err(MoveError::Different)));
        assert_eq!((inspect(&private(&store)), inspect(&shared(&store))), (State::Complete, State::Complete));
        std::fs::write(shared(&store).join(DESCRIPTOR), b"").unwrap();
        assert!(matches!(inspect(&shared(&store)), State::Broken(_)));
        // Broken, it is no reason not to move: the good copy replaces it.
        assert_eq!(run(&store, false, &mut |_, _, _| Ok(())).unwrap(), Moved::Copied);
        settled(&store, 7);
    }

    #[test]
    fn a_damaged_private_pack_is_not_passed_on() {
        let root = scratch("damaged");
        let store = store(&root);
        pack(&private(&store), 7, false);
        let mut at = |_: Step, _: u64, _: u64| Ok(());
        let known = PackInfo::new("a", 3_000_001, 1_500_000);
        assert!(matches!(Mover::new(&store, &mut at, &unlocked).run("a", Some(known)), Err(MoveError::Damaged(_))));
        std::fs::remove_file(private(&store).join(MARKER)).unwrap();
        assert!(matches!(run(&store, true, &mut |_, _, _| Ok(())), Err(MoveError::Missing)));
        assert!(!shared(&store).exists());
    }

    #[test]
    fn another_app_landing_the_pack_first_is_used() {
        let root = scratch("race");
        let store = store(&root);
        pack(&private(&store), 7, false);
        let moved = run(&store, false, &mut |step, _, _| {
            if step == Step::Landing {
                pack(&shared(&store), 7, true);
            }
            Ok(())
        });
        assert_eq!(moved.unwrap(), Moved::AlreadyShared);
        settled(&store, 7);
    }

    #[test]
    fn a_copy_that_reads_back_wrong_is_thrown_away() {
        let root = scratch("misread");
        let store = store(&root);
        pack(&private(&store), 7, false);
        let stage = store.stage_dir(Place::Shared, "a").unwrap();
        let result = run(&store, false, &mut |step, done, _| {
            if step == Step::Checking && done == 0 {
                std::fs::write(stage.join(DECODER), vec![9; 1_500_000]).unwrap();
                std::fs::write(stage.join(ENCODER), vec![9; 3_000_000]).unwrap();
            }
            Ok(())
        });
        assert!(matches!(result, Err(MoveError::Io(_))));
        assert_eq!(inspect(&private(&store)), State::Complete);
        assert!(!shared(&store).exists() && !stage.exists());
    }

    /// The process the test below kills: it moves the pack and dies at the step it is told.
    #[test]
    fn killed_child() {
        let (Ok(root), Ok(stop)) = (std::env::var("RELOCATE_ROOT"), std::env::var("RELOCATE_STOP")) else { return };
        let store = store(Path::new(&root));
        let _ = run(&store, false, &mut |step, done, total| {
            if format!("{step:?}") == stop && (done * 2 >= total) {
                unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
            }
            Ok(())
        });
        panic!("never reached {stop}");
    }

    #[test]
    fn killed_at_any_step_one_whole_pack_is_left_and_the_next_move_finishes() {
        use std::os::unix::process::ExitStatusExt;
        for stop in [Step::Renaming, Step::Copying, Step::Checking, Step::Landing, Step::Landed, Step::Deleting] {
            let root = scratch("killed");
            let store = store(&root);
            pack(&private(&store), 7, false);
            let died = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "relocate::tests::killed_child"])
                .env("RELOCATE_ROOT", &root)
                .env("RELOCATE_STOP", format!("{stop:?}"))
                .output()
                .unwrap();
            assert_eq!(died.status.signal(), Some(libc::SIGKILL), "{stop:?}: {}", String::from_utf8_lossy(&died.stdout));

            // Another app sees the whole pack or none, and this one always has a pack to load.
            assert!(matches!(inspect(&shared(&store)), State::Absent | State::Complete), "{stop:?}");
            assert_eq!(inspect(&shared(&store)) == State::Complete, matches!(stop, Step::Landed | Step::Deleting), "{stop:?}");
            assert_eq!(store.choose("a", &[], &RUNTIME).unwrap().name(), "a", "{stop:?}");

            // The next start.
            store.tidy();
            if private(&store).exists() {
                run(&store, false, &mut |_, _, _| Ok(())).unwrap();
            }
            settled(&store, 7);
        }
    }

    #[test]
    fn a_lock_that_is_refused_stops_the_move_before_anything_is_renamed() {
        let root = scratch("locked");
        let store = store(&root);
        pack(&private(&store), 7, false);
        let mut at = |_: Step, _: u64, _: u64| Ok(());
        let refuse = |dir: &Path| -> io::Result<Box<dyn Held>> {
            assert_eq!(dir, private(&store));
            Err(io::ErrorKind::Interrupted.into())
        };
        assert!(matches!(Mover::new(&store, &mut at, &refuse).run("a", None), Err(MoveError::Cancelled)));
        assert_eq!(inspect(&private(&store)), State::Complete);
        assert!(!shared(&store).exists());
    }
}
