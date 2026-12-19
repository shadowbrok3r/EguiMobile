//! Chooses, installs, removes and shares the engine's model packs.

use super::{Engine, Install, ModelStatus, SelfTest};
use crate::models::{self, human_bytes, ModelSpec, CATALOG, RUNTIME};
use crate::settings::ShareModels;
use local_whisper::relocate::Held;
use local_whisper::{Found, MoveError, Moved, Mover, Place, State, Step, Store, WhisperPack};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// How often a held-up move looks whether it may go on.
const MOVE_POLL: Duration = Duration::from_millis(200);

/// Installed packs, as the screens show them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackView {
    /// Packs that can be loaded, with the place each is loaded from.
    pub usable: Vec<(String, Place)>,
    /// Packs in the private folder, with their sizes.
    pub private: Vec<(String, u64)>,
    /// Packs in the shared folder that can be loaded.
    pub shared: Vec<String>,
    /// Catalog models whose shared copy cannot be used, and why.
    pub trouble: Vec<(String, String)>,
}

#[derive(Default)]
struct MoveProgress {
    done: AtomicU64,
    total: AtomicU64,
    checking: AtomicBool,
    cancel: AtomicBool,
    waiting: Mutex<Option<&'static str>>,
}

/// Packs on their way to the shared folder.
pub(super) struct Sharing {
    /// The pack being moved; empty before the first.
    name: String,
    progress: Arc<MoveProgress>,
    result: Option<Result<String, String>>,
}

impl Sharing {
    pub(super) fn status(&self) -> SharingStatus {
        SharingStatus {
            name: self.name.clone(),
            done: self.progress.done.load(Ordering::Relaxed),
            total: self.progress.total.load(Ordering::Relaxed),
            checking: self.progress.checking.load(Ordering::Relaxed),
            waiting: *unpoisoned(&self.progress.waiting),
            result: self.result.clone(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct SharingStatus {
    pub name: String,
    pub done: u64,
    pub total: u64,
    /// The copy is being read back, rather than written.
    pub checking: bool,
    /// What the move is waiting for.
    pub waiting: Option<&'static str>,
    pub result: Option<Result<String, String>>,
}

/// What a test stands in for the phone's filesystems with.
#[cfg(test)]
#[derive(Default)]
pub(super) struct MoveTest {
    /// Renames between the folders fail, as between two filesystems.
    cross: AtomicBool,
    /// The shared folder is full.
    full: AtomicBool,
    /// Milliseconds each megabyte takes.
    delay: AtomicU64,
}

/// The pack a session loads from. Dropping it lets the pack be moved or removed again.
pub(super) struct OpenPack<'e> {
    engine: &'e Engine,
    pub(super) pack: WhisperPack,
}

impl Drop for OpenPack<'_> {
    fn drop(&mut self) {
        *unpoisoned(&self.engine.open_pack) = None;
    }
}

fn unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A model's name on screen.
pub fn label(name: &str) -> &str {
    models::spec(name).map_or(name, |spec| spec.label)
}

impl Engine {
    /// The folders packs are read from now.
    pub fn store(&self) -> Store {
        let shared = self.all_files.load(Ordering::Relaxed).then(|| self.paths.shared_models.clone());
        models::store(shared, &self.paths.models)
    }

    pub(super) fn choose_pack(&self, preferred: &str) -> Option<Found> {
        self.store().choose(preferred, &models::order(), &RUNTIME)
    }

    /// Choose the pack to load and mark it open.
    pub(super) fn open_pack(&self, preferred: &str) -> Option<OpenPack<'_>> {
        let mut open = unpoisoned(&self.open_pack);
        let pack = self.choose_pack(preferred)?.pack;
        *open = Some(pack.dir().to_path_buf());
        Some(OpenPack { engine: self, pack })
    }

    pub fn pack_view(&self) -> PackView {
        let store = self.store();
        let usable: Vec<(String, Place)> = store.usable(&RUNTIME).iter().map(|found| (found.name(), found.place)).collect();
        let private = store.at(Place::Private).iter().map(|found| (found.name(), found.pack.size_bytes())).collect();
        let shared = store.usable_at(Place::Shared, &RUNTIME).iter().map(Found::name).collect();
        let trouble = CATALOG.iter().filter_map(|spec| Some((spec.name.to_string(), models::shared_trouble(&store, spec.name)?))).collect();
        PackView { usable, private, shared, trouble }
    }

    /// Clear up after an earlier process, and go on with a move it did not finish.
    pub(super) fn settle_packs(self: &Arc<Self>) {
        let engine = self.clone();
        let spawned = std::thread::Builder::new().name("scribe-packs".into()).spawn(move || {
            {
                let _turn = unpoisoned(&engine.pack_work);
                let removed = models::tidy(&engine.store());
                if removed > 0 {
                    engine.log.info(format!("cleared {removed} unfinished model files"));
                }
            }
            engine.resume_sharing();
        });
        if let Err(e) = spawned {
            self.log.warn(format!("model folders not tidied: {e}"));
        }
    }

    fn resume_sharing(self: &Arc<Self>) {
        let store = self.store();
        if self.settings().share_models == ShareModels::Accepted && store.root(Place::Shared).is_some() && !store.at(Place::Private).is_empty() {
            self.share_models();
        }
    }

    /// Take note of whether Android lets the app read the shared folder.
    pub fn set_all_files(self: &Arc<Self>, granted: bool) {
        if self.all_files.swap(granted, Ordering::Relaxed) == granted {
            return;
        }
        self.log.info(if granted { "All files access is on" } else { "All files access is off" });
        let was_missing = {
            let mut shared = self.lock();
            // The pack to load may be another one now, or gone.
            shared.reselect = true;
            let was_missing = shared.model == ModelStatus::Missing;
            if was_missing || matches!(shared.model, ModelStatus::Failed(_)) {
                (shared.model, shared.blocked) = (ModelStatus::Idle, false);
            }
            was_missing
        };
        if granted {
            if was_missing && self.settings().auto_transcribe && self.choose_pack("").is_some() {
                self.transcribe_pending();
            }
            self.resume_sharing();
        }
        self.wake.notify_all();
        self.repaint();
    }

    /// Download and install a pack in the background.
    pub fn install(self: &Arc<Self>, spec: &'static ModelSpec) {
        let progress = Arc::new(models::Progress::default());
        {
            let mut shared = self.lock();
            if shared.install.as_ref().is_some_and(|i| i.result.is_none()) || shared.sharing.as_ref().is_some_and(|s| s.result.is_none()) {
                return;
            }
            shared.install = Some(Install { name: spec.name.to_string(), progress: progress.clone(), result: None });
        }
        self.log.info(format!("installing {}", spec.name));
        let engine = self.clone();
        std::thread::spawn(move || {
            let result = {
                let _turn = unpoisoned(&engine.pack_work);
                models::install(spec, &engine.store(), &progress)
            };
            match &result {
                Ok(place) => engine.log.info(format!("installed {} in the {} folder", spec.name, if *place == Place::Shared { "shared" } else { "private" })),
                Err(e) => engine.log.warn(format!("install of {}: {e}", spec.name)),
            }
            let installed = result.is_ok();
            {
                let mut shared = engine.lock();
                if let Some(install) = shared.install.as_mut() {
                    install.result = Some(result.map(|_| ()));
                }
                if installed {
                    shared.blocked = false;
                    shared.reselect = true;
                }
            }
            if installed && engine.settings().auto_transcribe {
                engine.transcribe_pending();
            }
            engine.wake.notify_all();
            engine.repaint();
        });
    }

    pub fn cancel_install(&self) {
        if let Some(install) = self.lock().install.as_ref() {
            install.progress.cancel();
        }
    }

    /// Forget a finished install's result once the screen has shown it.
    pub fn dismiss_install(&self) {
        let mut shared = self.lock();
        if shared.install.as_ref().is_some_and(|i| i.result.is_some()) {
            shared.install = None;
        }
    }

    /// Delete a model from one folder.
    pub fn remove_pack(&self, name: &str, place: Place) -> Result<(), String> {
        let Ok(_turn) = self.pack_work.try_lock() else {
            return Err("Wait until the models are in place, then remove it.".into());
        };
        let open = unpoisoned(&self.open_pack);
        let store = self.store();
        if open.is_some() && *open == store.dir(place, name) {
            return Err("Unload the model before removing it.".into());
        }
        if matches!(store.state(place, name), State::Absent | State::Unfinished) {
            return Err("That model is not installed.".into());
        }
        store.remove(place, name).map_err(|e| format!("Could not remove {name}: {e}"))?;
        drop(open);
        self.lock().reselect = true;
        self.repaint();
        Ok(())
    }

    // ── Moving packs to the shared folder ────────────────────────────────────

    /// Move every private pack to the shared folder in the background, one after another.
    pub fn share_models(self: &Arc<Self>) {
        let progress = Arc::new(MoveProgress::default());
        {
            let mut shared = self.lock();
            if shared.install.as_ref().is_some_and(|i| i.result.is_none()) || shared.sharing.as_ref().is_some_and(|s| s.result.is_none()) {
                return;
            }
            shared.sharing = Some(Sharing { name: String::new(), progress: progress.clone(), result: None });
        }
        let engine = self.clone();
        std::thread::spawn(move || {
            let result = {
                let _turn = unpoisoned(&engine.pack_work);
                engine.move_packs(&progress)
            };
            match &result {
                Ok(text) => engine.log.info(text.clone()),
                Err(text) => engine.log.warn(text.clone()),
            }
            {
                let mut shared = engine.lock();
                if let Some(sharing) = shared.sharing.as_mut() {
                    sharing.result = Some(result);
                }
                shared.reselect = true;
            }
            engine.wake.notify_all();
            engine.repaint();
        });
    }

    /// Stop the move, and do not start it again by itself.
    pub fn cancel_sharing(&self) {
        let running = match self.lock().sharing.as_ref() {
            Some(sharing) if sharing.result.is_none() => {
                sharing.progress.cancel.store(true, Ordering::Relaxed);
                true
            }
            _ => false,
        };
        if running {
            self.update_settings(|s| s.share_models = ShareModels::Declined);
        }
    }

    /// Forget how a finished move ended once the screen has shown it.
    pub fn dismiss_sharing(&self) {
        let mut shared = self.lock();
        if shared.sharing.as_ref().is_some_and(|s| s.result.is_some()) {
            shared.sharing = None;
        }
    }

    fn move_packs(&self, progress: &MoveProgress) -> Result<String, String> {
        let store = self.store();
        models::tidy(&store);
        if !store.shared_writable() {
            return Err("Scribe cannot write to the shared folder. The models stay where they are.".into());
        }
        let (mut moved, mut kept) = (Vec::new(), Vec::new());
        for found in store.at(Place::Private) {
            let name = found.name();
            if let Some(sharing) = self.lock().sharing.as_mut() {
                sharing.name = name.clone();
            }
            (progress.done.store(0, Ordering::Relaxed), progress.total.store(0, Ordering::Relaxed));
            match self.move_pack(&store, &name, progress) {
                Ok(how) => {
                    self.log.info(format!("{name} moved to the shared folder ({how:?})"));
                    moved.push(label(&name).to_string());
                }
                Err(e) => {
                    if matches!(e, MoveError::Different | MoveError::Unfit | MoveError::Unsupported) {
                        // Not tried again at every start; the button in Settings still works.
                        self.update_settings(|s| s.share_models = ShareModels::Declined);
                    }
                    kept.push(why_kept(&store, &name, &e));
                    if matches!(e, MoveError::Cancelled) {
                        break;
                    }
                }
            }
        }
        let verb = if moved.len() == 1 { "is" } else { "are" };
        let done = if moved.is_empty() { String::new() } else { format!("{} {verb} in the shared folder now.", moved.join(" and ")) };
        if kept.is_empty() {
            return Ok(if done.is_empty() { "There was nothing to move.".into() } else { done });
        }
        kept.insert(0, done);
        Err(kept.join(" ").trim().to_string())
    }

    fn move_pack(&self, store: &Store, name: &str, progress: &MoveProgress) -> Result<Moved, MoveError> {
        let private = store.dir(Place::Private, name).ok_or(MoveError::Missing)?;
        let mut at = |step: Step, done: u64, total: u64| -> io::Result<()> {
            #[cfg(test)]
            std::thread::sleep(Duration::from_millis(self.move_test.delay.load(Ordering::Relaxed)));
            if matches!(step, Step::Copying | Step::Checking) {
                progress.checking.store(step == Step::Checking, Ordering::Relaxed);
                progress.done.store(done, Ordering::Relaxed);
                progress.total.store(total, Ordering::Relaxed);
            }
            self.wait_to_move(&private, progress).map(drop)
        };
        let lock = |_: &Path| -> io::Result<Box<dyn Held + '_>> { Ok(Box::new(self.wait_to_move(&private, progress)?)) };
        let mut mover = Mover::new(store, &RUNTIME, &mut at, &lock);
        #[cfg(test)]
        {
            if self.move_test.cross.load(Ordering::Relaxed) {
                mover.rename = |_, _| Err(io::Error::from_raw_os_error(libc::EXDEV));
            }
            if self.move_test.full.load(Ordering::Relaxed) {
                mover.free = |_| Some(0);
            }
        }
        mover.run(name)
    }

    /// Wait for recordings and for the NPU to close `dir`; the guard keeps packs from opening.
    fn wait_to_move(&self, dir: &Path, progress: &MoveProgress) -> io::Result<MutexGuard<'_, Option<PathBuf>>> {
        loop {
            if progress.cancel.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let open = unpoisoned(&self.open_pack);
            let in_use = open.as_deref() == Some(dir);
            let recording = self.lock().recording.is_some();
            let reason = match (recording, in_use) {
                (true, _) => Some("Waiting for the recording to end."),
                (false, true) => Some("Waiting until the model is not in use."),
                (false, false) => None,
            };
            *unpoisoned(&progress.waiting) = reason;
            if reason.is_none() {
                return Ok(open);
            }
            drop(open);
            if !recording {
                self.unload_if_idle();
            }
            self.repaint();
            std::thread::sleep(MOVE_POLL);
        }
    }

    /// Let a loaded model go now if there is nothing for it to do.
    fn unload_if_idle(&self) {
        let status = self.status();
        if status.idle() && matches!(status.model, ModelStatus::Ready(_)) && !matches!(status.selftest, SelfTest::Requested | SelfTest::Running) {
            self.request_unload();
        }
    }
}

/// What the screen says about a pack that was not moved.
fn why_kept(store: &Store, name: &str, error: &MoveError) -> String {
    let label = label(name);
    match error {
        MoveError::Cancelled => format!("Cancelled. {label} stays in Scribe's own folder."),
        MoveError::NoSpace { needed, free } => format!("Not enough space to move {label}: {} needed, {} free. It stays in Scribe's own folder.", human_bytes(*needed), human_bytes(*free)),
        MoveError::Different => format!("The shared folder already holds a different {label}. Nothing was replaced, and Scribe kept its own copy."),
        MoveError::Unfit => format!("The shared folder holds a {label} made for another phone or a newer app. Nothing was replaced, and Scribe kept its own copy."),
        MoveError::Unsupported => format!("Scribe's own copy of {label} is made for another phone or a newer app, and was not moved."),
        MoveError::Damaged(why) => format!("{label} is damaged and was not moved ({why}). Remove it and download it again."),
        _ if store.state(Place::Private, name) != State::Complete && store.state(Place::Shared, name) == State::Complete => format!("{label} is in the shared folder, but Scribe's own copy could not be deleted: {error}."),
        _ => format!("{label} could not be moved: {error}. It stays in Scribe's own folder."),
    }
}

#[cfg(test)]
mod tests;
