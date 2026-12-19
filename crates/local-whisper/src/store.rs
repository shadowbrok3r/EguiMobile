//! Finds, checks and chooses Whisper packs in the shared folder and the app's own.

use crate::pack::{WhisperPack, DECODER, ENCODER, MARKER};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// The public folder the phone's apps keep AI models in. Reading it needs All files access.
pub const SHARED_MODELS: &str = "/storage/emulated/0/ComfyUI";
/// The subfolder of [`SHARED_MODELS`] that holds Whisper packs, one directory each.
pub const WHISPER_DIR: &str = "whisper";
/// The descriptor's file name inside a pack.
pub const DESCRIPTOR: &str = "pack.json";
/// The descriptor format this code writes.
pub const FORMAT: u32 = 1;
/// The longest descriptor that is read, in bytes.
const MAX_DESCRIPTOR: u64 = 64 * 1024;
/// The most files a descriptor may list.
const MAX_FILES: usize = 32;

/// The public folder for Whisper packs.
pub fn shared_whisper_dir() -> PathBuf {
    Path::new(SHARED_MODELS).join(WHISPER_DIR)
}

/// What a pack says about itself, kept as `pack.json` beside its graphs.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackInfo {
    pub format: u32,
    pub name: String,
    /// Bytes of each graph, by file name.
    pub files: BTreeMap<String, u64>,
    /// The chip the graphs were compiled for, by its AI Hub name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Version of the QNN compiler that built the graphs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qnn_compiler: Option<String>,
    /// Where the graphs were downloaded from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

impl PackInfo {
    pub fn new(name: &str, encoder_bytes: u64, decoder_bytes: u64) -> Self {
        let files = BTreeMap::from([(ENCODER.to_string(), encoder_bytes), (DECODER.to_string(), decoder_bytes)]);
        Self { format: FORMAT, name: name.into(), files, ..Default::default() }
    }

    /// A descriptor with the sizes found on disk and nothing else known.
    pub fn measured(dir: &Path, name: &str) -> io::Result<Self> {
        Ok(Self::new(name, std::fs::metadata(dir.join(ENCODER))?.len(), std::fs::metadata(dir.join(DECODER))?.len()))
    }

    /// The descriptor in `dir`; `None` where there is none, an error where it cannot be read.
    pub fn read(dir: &Path) -> io::Result<Option<Self>> {
        let path = dir.join(DESCRIPTOR);
        let invalid = |why: String| io::Error::new(io::ErrorKind::InvalidData, why);
        match std::fs::metadata(&path) {
            Ok(meta) if !meta.is_file() => return Err(invalid("not a file".into())),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        }
        let mut bytes = Vec::new();
        File::open(&path)?.take(MAX_DESCRIPTOR + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_DESCRIPTOR {
            return Err(invalid(format!("longer than {MAX_DESCRIPTOR} bytes")));
        }
        let info: Self = serde_json::from_slice(&bytes).map_err(|e| invalid(e.to_string()))?;
        if info.files.len() > MAX_FILES {
            return Err(invalid(format!("lists {} files", info.files.len())));
        }
        Ok(Some(info))
    }

    /// Write the descriptor into `dir` in one step.
    pub fn write(&self, dir: &Path) -> io::Result<()> {
        let temporary = dir.join(".pack.json.tmp");
        let mut file = File::create(&temporary)?;
        file.write_all(&serde_json::to_vec_pretty(self).map_err(io::Error::other)?)?;
        file.sync_all()?;
        std::fs::rename(temporary, dir.join(DESCRIPTOR))
    }

    pub fn size_bytes(&self) -> u64 {
        self.files.values().sum()
    }

    /// Whether `runtime` can load the graphs, as far as the descriptor says.
    pub fn runs_on(&self, runtime: &Runtime) -> bool {
        // AI Hub's download links spell the chip with underscores.
        let chip = self.target.as_deref().is_none_or(|target| target.replace('_', "-") == runtime.target);
        chip && self.qnn_compiler.as_deref().and_then(major_minor).is_none_or(|built| built <= runtime.qnn)
    }

    /// The first file whose size on disk is not the one listed.
    pub fn mismatch(&self, dir: &Path) -> Option<String> {
        for name in [ENCODER, DECODER] {
            if !self.files.contains_key(name) {
                return Some(format!("{DESCRIPTOR} does not list {name}"));
            }
        }
        self.files.iter().find_map(|(name, &expected)| {
            if name.is_empty() || name.contains('/') || name.starts_with('.') {
                return Some(format!("{DESCRIPTOR} lists {name:?}"));
            }
            match std::fs::metadata(dir.join(name)) {
                Ok(meta) if !meta.is_file() => Some(format!("{name} is not a file")),
                Ok(meta) if meta.len() == expected => None,
                Ok(meta) => Some(format!("{name} is {} bytes, expected {expected}", meta.len())),
                Err(e) => Some(format!("{name}: {e}")),
            }
        })
    }
}

fn major_minor(version: &str) -> Option<(u32, u32)> {
    let mut parts = version.split('.').map(str::parse);
    Some((parts.next()?.ok()?, parts.next()?.ok()?))
}

/// The chip an app runs on and the QNN runtime it bundles.
#[derive(Clone, Copy, Debug)]
pub struct Runtime {
    pub target: &'static str,
    /// Major and minor version; it loads graphs compiled with this version or an older one.
    pub qnn: (u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Shared,
    Private,
}

/// What is in a pack directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum State {
    Absent,
    /// A directory without the marker.
    Unfinished,
    /// Marked complete, but its files do not bear that out.
    Broken(String),
    Complete,
}

/// Check a pack directory: marker, both graphs, and the sizes its descriptor lists.
pub fn inspect(dir: &Path) -> State {
    examine(dir).map_or_else(|state| state, |_| State::Complete)
}

/// The descriptor of a complete pack, if it has one; what else is there as the error.
fn examine(dir: &Path) -> Result<Option<PackInfo>, State> {
    if !dir.exists() {
        return Err(State::Absent);
    }
    if !dir.join(MARKER).exists() {
        return Err(State::Unfinished);
    }
    let described = PackInfo::read(dir).map_err(|e| State::Broken(format!("{DESCRIPTOR}: {e}")))?;
    let measured;
    let info = match &described {
        Some(info) => info,
        None => {
            measured = PackInfo::measured(dir, "").map_err(|e| State::Broken(format!("a graph is missing: {e}")))?;
            &measured
        }
    };
    if info.files.values().any(|&bytes| bytes == 0) {
        return Err(State::Broken("a graph is empty".into()));
    }
    match info.mismatch(dir) {
        Some(why) => Err(State::Broken(why)),
        None => Ok(described),
    }
}

/// Why a pack cannot be loaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unusable {
    Absent,
    Unfinished,
    Broken(String),
    /// Compiled for another chip or a newer runtime.
    Unfit,
    /// Shared under the name of a model the app knows, with other sizes.
    Unexpected(String),
}

/// A complete pack and where it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    pub pack: WhisperPack,
    pub place: Place,
    pub info: Option<PackInfo>,
}

impl Found {
    pub fn name(&self) -> String {
        self.pack.name()
    }

    /// Whether `runtime` can load the pack; one without a descriptor is taken to.
    pub fn runs_on(&self, runtime: &Runtime) -> bool {
        self.info.as_ref().is_none_or(|info| info.runs_on(runtime))
    }
}

/// How [`Store::land`] ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Landed {
    Placed,
    /// A complete pack of that name was there already, and stays.
    AlreadyThere,
}

/// The two folders packs are read from.
#[derive(Clone, Debug)]
pub struct Store {
    shared: Option<PathBuf>,
    private: PathBuf,
    writer: String,
    known: fn(&str) -> Option<PackInfo>,
}

impl Store {
    /// `shared` is `None` without access; `writer` names the app in its temporary files.
    pub fn new(shared: Option<PathBuf>, private: impl Into<PathBuf>, writer: &str) -> Self {
        debug_assert!(!writer.is_empty() && writer.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'));
        Self { shared, private: private.into(), writer: writer.into(), known: |_| None }
    }

    /// `known` describes the models the app knows by name; shared copies must have those sizes.
    pub fn expecting(self, known: fn(&str) -> Option<PackInfo>) -> Self {
        Self { known, ..self }
    }

    /// What the app knows about the model called `name`.
    pub(crate) fn known(&self, name: &str) -> Option<PackInfo> {
        (self.known)(name)
    }

    pub fn root(&self, place: Place) -> Option<&Path> {
        match place {
            Place::Shared => self.shared.as_deref(),
            Place::Private => Some(&self.private),
        }
    }

    fn root_or_err(&self, place: Place) -> io::Result<&Path> {
        self.root(place).ok_or_else(|| io::Error::new(io::ErrorKind::PermissionDenied, "the shared folder is not available"))
    }

    /// A pack's directory, whether or not it exists.
    pub fn dir(&self, place: Place, name: &str) -> Option<PathBuf> {
        self.root(place).map(|root| root.join(name))
    }

    pub fn state(&self, place: Place, name: &str) -> State {
        self.dir(place, name).map_or(State::Absent, |dir| inspect(&dir))
    }

    /// Complete packs in one place, by name.
    pub fn at(&self, place: Place) -> Vec<Found> {
        let Some(root) = self.root(place) else { return Vec::new() };
        let mut found: Vec<Found> = std::fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| !entry.file_name().to_string_lossy().starts_with('.'))
            .filter_map(|entry| Some(Found { info: examine(&entry.path()).ok()?, pack: WhisperPack::open(entry.path()).ok()?, place }))
            .collect();
        found.sort_by_key(Found::name);
        found
    }

    /// The pack called `name` in one place, if `runtime` can load it.
    pub fn check(&self, place: Place, name: &str, runtime: &Runtime) -> Result<Found, Unusable> {
        let dir = self.dir(place, name).ok_or(Unusable::Absent)?;
        let info = examine(&dir).map_err(|state| match state {
            State::Broken(why) => Unusable::Broken(why),
            State::Unfinished => Unusable::Unfinished,
            State::Absent | State::Complete => Unusable::Absent,
        })?;
        let pack = WhisperPack::open(dir).map_err(|e| Unusable::Broken(e.to_string()))?;
        let found = Found { pack, place, info };
        self.judge(&found, runtime).map(|()| found)
    }

    fn judge(&self, found: &Found, runtime: &Runtime) -> Result<(), Unusable> {
        if !found.runs_on(runtime) {
            return Err(Unusable::Unfit);
        }
        let known = if found.place == Place::Shared { self.known(&found.name()) } else { None };
        known.and_then(|known| known.mismatch(found.pack.dir())).map_or(Ok(()), |why| Err(Unusable::Unexpected(why)))
    }

    /// Packs in one place that `runtime` can load, by name.
    pub fn usable_at(&self, place: Place, runtime: &Runtime) -> Vec<Found> {
        self.at(place).into_iter().filter(|found| self.judge(found, runtime).is_ok()).collect()
    }

    /// Packs `runtime` can load, each name once, the private copy before the shared.
    pub fn usable(&self, runtime: &Runtime) -> Vec<Found> {
        let mut found = self.usable_at(Place::Private, runtime);
        for one in self.usable_at(Place::Shared, runtime) {
            if !found.iter().any(|have| have.name() == one.name()) {
                found.push(one);
            }
        }
        found.sort_by_key(Found::name);
        found
    }

    /// The pack to load: `preferred` if usable, else the first of `order`, else any other.
    pub fn choose(&self, preferred: &str, order: &[&str], runtime: &Runtime) -> Option<Found> {
        self.usable(runtime).into_iter().min_by_key(|found| {
            let name = found.name();
            (name != preferred, order.iter().position(|known| *known == name).unwrap_or(usize::MAX), name)
        })
    }

    /// Whether the shared folder takes a file, found out by writing one.
    pub fn shared_writable(&self) -> bool {
        let Some(root) = self.shared.as_ref() else { return false };
        let probe = root.join(format!(".{}.probe", self.writer));
        let wrote = std::fs::create_dir_all(root).and_then(|()| std::fs::write(&probe, b"x")).is_ok();
        let _ = std::fs::remove_file(&probe);
        wrote
    }

    /// The shared folder if writable and `name` there is not a pack `runtime` cannot load.
    pub fn target(&self, name: &str, runtime: &Runtime) -> Place {
        let taken = matches!(self.check(Place::Shared, name, runtime), Err(Unusable::Unfit | Unusable::Unexpected(_)));
        if !taken && self.shared_writable() { Place::Shared } else { Place::Private }
    }

    /// This app's hidden name for something temporary about pack `name`.
    pub fn hidden(&self, name: &str, what: &str) -> String {
        format!(".{name}.{}.{what}", self.writer)
    }

    pub fn stage_dir(&self, place: Place, name: &str) -> io::Result<PathBuf> {
        Ok(self.root_or_err(place)?.join(self.hidden(name, "partial")))
    }

    /// An empty hidden directory beside the packs, to assemble pack `name` in.
    pub fn stage(&self, place: Place, name: &str) -> io::Result<PathBuf> {
        let stage = self.stage_dir(place, name)?;
        remove_tree(&stage)?;
        std::fs::create_dir_all(&stage)?;
        Ok(stage)
    }

    /// Put a staged and sealed pack in place under `name` with one rename.
    pub fn land(&self, stage: &Path, place: Place, name: &str) -> io::Result<Landed> {
        let root = self.root_or_err(place)?;
        let dest = root.join(name);
        if inspect(stage) != State::Complete {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{name} is not complete")));
        }
        if inspect(&dest) == State::Complete {
            return Ok(Landed::AlreadyThere);
        }
        let old = self.set_aside(place, name)?;
        let placed = std::fs::rename(stage, &dest);
        if let Some(old) = old {
            // Back where it was if the new pack did not take its place.
            if placed.is_ok() || std::fs::rename(&old, &dest).is_err() {
                let _ = remove_tree(&old);
            }
        }
        match placed {
            Ok(()) => {
                sync_dir(root);
                Ok(Landed::Placed)
            }
            Err(_) if inspect(&dest) == State::Complete => Ok(Landed::AlreadyThere),
            Err(e) => Err(e),
        }
    }

    /// Rename a pack to a hidden name, so it is gone at once for every reader; `None` if absent.
    pub fn set_aside(&self, place: Place, name: &str) -> io::Result<Option<PathBuf>> {
        let root = self.root_or_err(place)?;
        let old = root.join(self.hidden(name, "old"));
        remove_tree(&old)?;
        match std::fs::rename(root.join(name), &old) {
            Ok(()) => {
                sync_dir(root);
                Ok(Some(old))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Delete a pack from one place.
    pub fn remove(&self, place: Place, name: &str) -> io::Result<()> {
        match self.set_aside(place, name)? {
            Some(old) => remove_tree(&old),
            None => Ok(()),
        }
    }

    /// Delete what this app left half done in either place; returns how many things that was.
    pub fn tidy(&self) -> usize {
        let endings = ["partial", "old"].map(|what| format!(".{}.{what}", self.writer));
        let mut removed = 0;
        for root in [Place::Shared, Place::Private].into_iter().filter_map(|place| self.root(place)) {
            for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with('.') && endings.iter().any(|ending| name.ends_with(ending)) && remove_tree(&entry.path()).is_ok() {
                    removed += 1;
                }
            }
        }
        removed
    }
}

/// Describe and mark a staged pack, the marker last, with everything on storage first.
pub fn seal(stage: &Path, info: &PackInfo) -> io::Result<()> {
    if let Some(wrong) = info.mismatch(stage) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, wrong));
    }
    info.write(stage)?;
    sync_dir(stage);
    File::create(stage.join(MARKER))?.sync_all()?;
    sync_dir(stage);
    Ok(())
}

/// Delete a directory that may not exist.
pub(crate) fn remove_tree(dir: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Ask for a directory's entries to reach storage; shared storage may not support it.
pub(crate) fn sync_dir(dir: &Path) {
    let _ = File::open(dir).and_then(|dir| dir.sync_all());
}

/// Bytes free on the filesystem holding `path`.
pub fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    (unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) } == 0).then(|| stat.f_bavail as u64 * stat.f_frsize as u64)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) const RUNTIME: Runtime = Runtime { target: "test-chip", qnn: (2, 48) };

    pub(crate) fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("local-whisper-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    pub(crate) fn store(root: &Path) -> Store {
        Store::new(Some(root.join("ComfyUI/whisper")), root.join("private/whisper"), "test")
    }

    /// Write a complete pack with graphs filled with `byte`.
    pub(crate) fn pack(dir: &Path, byte: u8, described: bool) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(ENCODER), vec![byte; 3_000_000]).unwrap();
        std::fs::write(dir.join(DECODER), vec![byte; 1_500_000]).unwrap();
        if described {
            PackInfo::new(&dir.file_name().unwrap().to_string_lossy(), 3_000_000, 1_500_000).write(dir).unwrap();
        }
        std::fs::write(dir.join(MARKER), b"").unwrap();
    }

    fn names(found: &[Found]) -> Vec<(String, Place)> {
        found.iter().map(|f| (f.name(), f.place)).collect()
    }

    #[test]
    fn the_shared_folder_is_the_one_comfyui_uses() {
        assert_eq!(shared_whisper_dir(), PathBuf::from("/storage/emulated/0/ComfyUI/whisper"));
    }

    #[test]
    fn both_places_are_read_and_the_private_copy_comes_first() {
        let root = scratch("both");
        let store = store(&root);
        pack(&store.dir(Place::Shared, "a").unwrap(), 1, true);
        pack(&store.dir(Place::Private, "a").unwrap(), 1, false);
        pack(&store.dir(Place::Private, "b").unwrap(), 2, false);
        pack(&store.dir(Place::Shared, "c").unwrap(), 3, true);
        assert_eq!(names(&store.usable(&RUNTIME)), [("a".into(), Place::Private), ("b".into(), Place::Private), ("c".into(), Place::Shared)]);
        assert_eq!(store.choose("b", &[], &RUNTIME).unwrap().name(), "b");
        assert_eq!(store.choose("none", &["b", "a"], &RUNTIME).unwrap().name(), "b");
        // The same folders without leave to read the shared one.
        let denied = Store::new(None, root.join("private/whisper"), "test");
        assert_eq!(names(&denied.usable(&RUNTIME)), [("a".into(), Place::Private), ("b".into(), Place::Private)]);
        assert!(!denied.shared_writable());
        assert_eq!(denied.target("c", &RUNTIME), Place::Private);
        assert_eq!(store.target("c", &RUNTIME), Place::Shared);
    }

    #[test]
    fn a_broken_or_unfinished_shared_pack_gives_way_to_the_private_one() {
        let root = scratch("broken");
        let store = store(&root);
        let shared = store.dir(Place::Shared, "a").unwrap();
        pack(&store.dir(Place::Private, "a").unwrap(), 1, false);
        pack(&shared, 1, true);
        std::fs::write(shared.join(DECODER), b"short").unwrap();
        assert!(matches!(store.state(Place::Shared, "a"), State::Broken(why) if why.contains("decoder.bin is 5 bytes")));
        assert_eq!(store.choose("a", &[], &RUNTIME).unwrap().place, Place::Private);

        std::fs::write(shared.join(DESCRIPTOR), b"{").unwrap();
        assert!(matches!(store.state(Place::Shared, "a"), State::Broken(_)));
        std::fs::remove_file(shared.join(MARKER)).unwrap();
        assert_eq!(store.state(Place::Shared, "a"), State::Unfinished);
        std::fs::remove_dir_all(&shared).unwrap();
        assert_eq!(store.state(Place::Shared, "a"), State::Absent);
        // No descriptor: complete as long as both graphs hold something.
        pack(&shared, 1, false);
        assert_eq!(store.state(Place::Shared, "a"), State::Complete);
        std::fs::write(shared.join(ENCODER), b"").unwrap();
        assert!(matches!(store.state(Place::Shared, "a"), State::Broken(_)));
    }

    #[test]
    fn a_pack_for_another_chip_or_a_newer_runtime_is_not_chosen() {
        let root = scratch("fits");
        let store = store(&root);
        let shared = store.dir(Place::Shared, "a").unwrap();
        pack(&shared, 1, true);
        let described = |target: &str, compiler: &str| PackInfo { target: Some(target.into()), qnn_compiler: Some(compiler.into()), ..PackInfo::new("a", 3_000_000, 1_500_000) };
        described("test-chip", "2.45.0.260326154327").write(&shared).unwrap();
        assert!(store.choose("a", &[], &RUNTIME).is_some());
        for wrong in [described("other-chip", "2.45.0"), described("test-chip", "2.50.1"), described("test-chip", "3.0")] {
            wrong.write(&shared).unwrap();
            assert_eq!(store.state(Place::Shared, "a"), State::Complete);
            assert!(store.choose("a", &[], &RUNTIME).is_none());
            assert_eq!(store.check(Place::Shared, "a", &RUNTIME), Err(Unusable::Unfit));
            // It is someone else's: a copy this app can load goes to its own folder.
            assert_eq!(store.target("a", &RUNTIME), Place::Private);
        }
        pack(&store.dir(Place::Private, "a").unwrap(), 1, false);
        assert_eq!(store.choose("a", &[], &RUNTIME).unwrap().place, Place::Private);
    }

    #[test]
    fn a_chip_spelled_with_underscores_is_the_same_chip() {
        let spelled = |target: &str| PackInfo { target: Some(target.into()), ..PackInfo::new("a", 1, 1) };
        assert!(spelled("test_chip").runs_on(&RUNTIME));
        assert!(!spelled("test_chip_2").runs_on(&RUNTIME));
    }

    #[test]
    fn a_shared_copy_of_a_known_model_must_have_its_sizes() {
        let root = scratch("known");
        let store = store(&root).expecting(|name| (name == "a").then(|| PackInfo::new("a", 3_000_000, 1_500_000)));
        for described in [false, true] {
            for name in ["a", "b"] {
                let shared = store.dir(Place::Shared, name).unwrap();
                pack(&shared, 1, false);
                std::fs::write(shared.join(ENCODER), b"enc").unwrap();
                if described {
                    PackInfo::new(name, 3, 1_500_000).write(&shared).unwrap();
                }
                assert_eq!(inspect(&shared), State::Complete);
            }
            assert!(matches!(store.check(Place::Shared, "a", &RUNTIME), Err(Unusable::Unexpected(why)) if why.contains("encoder.bin is 3 bytes")));
            assert_eq!(names(&store.usable(&RUNTIME)), [("b".into(), Place::Shared)]);
            assert_eq!(store.target("a", &RUNTIME), Place::Private);
        }
        // The app's own copy is taken as it is.
        pack(&store.dir(Place::Private, "a").unwrap(), 1, false);
        assert_eq!(store.choose("a", &[], &RUNTIME).unwrap().place, Place::Private);
    }

    #[test]
    fn a_descriptor_too_long_or_not_a_file_is_not_read() {
        let root = scratch("oversized");
        let dir = root.join("a");
        pack(&dir, 1, true);
        // Valid JSON with a tail of zeroes that takes no space on disk.
        File::options().write(true).open(dir.join(DESCRIPTOR)).unwrap().set_len(8 << 30).unwrap();
        assert!(matches!(inspect(&dir), State::Broken(why) if why.contains("longer than 65536 bytes")));
        std::fs::remove_file(dir.join(DESCRIPTOR)).unwrap();
        std::fs::create_dir(dir.join(DESCRIPTOR)).unwrap();
        assert!(matches!(inspect(&dir), State::Broken(why) if why.contains("not a file")));
        std::fs::remove_dir(dir.join(DESCRIPTOR)).unwrap();

        let mut info = PackInfo::new("a", 3_000_000, 1_500_000);
        info.files.extend((0..MAX_FILES).map(|n| (format!("{n}.bin"), 1)));
        info.write(&dir).unwrap();
        assert!(matches!(inspect(&dir), State::Broken(why) if why.contains("lists 34 files")));
    }

    #[test]
    fn what_a_pack_would_replace_comes_back_if_it_cannot_land() {
        use std::os::unix::fs::PermissionsExt;
        let root = scratch("restore");
        let store = store(&root);
        let dest = store.dir(Place::Shared, "a").unwrap();
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join(ENCODER), b"being copied").unwrap();
        let locked = root.join("locked");
        pack(&locked.join("a"), 1, true);
        std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o555)).unwrap();
        let landed = store.land(&locked.join("a"), Place::Shared, "a");
        std::fs::set_permissions(&locked, PermissionsExt::from_mode(0o755)).unwrap();
        assert!(landed.is_err());
        assert_eq!(std::fs::read(dest.join(ENCODER)).unwrap(), b"being copied");
        assert_eq!(std::fs::read_dir(store.root(Place::Shared).unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn a_staged_pack_is_invisible_until_it_lands_whole() {
        let root = scratch("land");
        let store = store(&root);
        let stage = store.stage(Place::Shared, "a").unwrap();
        std::fs::write(stage.join(ENCODER), b"enc").unwrap();
        assert!(seal(&stage, &PackInfo::new("a", 3, 4)).is_err());
        assert!(store.land(&stage, Place::Shared, "a").is_err());
        std::fs::write(stage.join(DECODER), b"deco").unwrap();
        seal(&stage, &PackInfo::new("a", 3, 4)).unwrap();
        // Complete, and still hidden.
        assert!(store.usable(&RUNTIME).is_empty());
        // What is there already is unfinished, and is replaced.
        std::fs::create_dir_all(store.dir(Place::Shared, "a").unwrap().join("junk")).unwrap();
        assert_eq!(store.land(&stage, Place::Shared, "a").unwrap(), Landed::Placed);
        assert_eq!(names(&store.usable(&RUNTIME)), [("a".into(), Place::Shared)]);

        let again = store.stage(Place::Shared, "a").unwrap();
        std::fs::write(again.join(ENCODER), b"ENC").unwrap();
        std::fs::write(again.join(DECODER), b"DECO").unwrap();
        seal(&again, &PackInfo::new("a", 3, 4)).unwrap();
        assert_eq!(store.land(&again, Place::Shared, "a").unwrap(), Landed::AlreadyThere);
        assert_eq!(std::fs::read(store.dir(Place::Shared, "a").unwrap().join(ENCODER)).unwrap(), b"enc");
    }

    #[test]
    fn tidying_takes_only_this_apps_leftovers() {
        let root = scratch("tidy");
        let store = store(&root);
        let shared = root.join("ComfyUI/whisper");
        for name in [".a.test.partial", ".a.test.old", ".a.other.partial", "a"] {
            std::fs::create_dir_all(shared.join(name)).unwrap();
        }
        assert_eq!(store.tidy(), 2);
        assert!(shared.join(".a.other.partial").exists() && shared.join("a").exists());
        store.remove(Place::Shared, "a").unwrap();
        store.remove(Place::Shared, "a").unwrap();
        assert!(!shared.join("a").exists() && !shared.join(".a.test.old").exists());
    }

    #[test]
    fn a_descriptor_cannot_point_outside_its_pack() {
        let root = scratch("escape");
        pack(&root.join("a"), 1, false);
        let mut info = PackInfo::new("a", 3_000_000, 1_500_000);
        info.files.insert("../a/encoder.bin".into(), 3_000_000);
        info.write(&root.join("a")).unwrap();
        assert!(matches!(inspect(&root.join("a")), State::Broken(_)));
        // Fields a later format adds are skipped.
        std::fs::write(root.join("a").join(DESCRIPTOR), br#"{"format":2,"name":"a","files":{"encoder.bin":3000000,"decoder.bin":1500000},"extra":[1]}"#).unwrap();
        assert_eq!(inspect(&root.join("a")), State::Complete);
    }
}
