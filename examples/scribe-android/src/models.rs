//! Model packs: which ones exist, which are installed, and fetching one.
//!
//! The packs are Qualcomm AI Hub's precompiled Whisper context binaries for this exact chip
//! (Snapdragon 8 Elite Gen 5 for Galaxy, HTP V81), pinned to the last release compiled with
//! QAIRT 2.45. That pin is deliberate: a context binary loads on a runtime at least as new as
//! the compiler that made it, and the QNN runtime this app bundles is 2.48 — newer releases
//! are built with 2.50 and would be refused.

use local_whisper::store::{seal, FORMAT};
use local_whisper::{free_bytes, Landed, PackInfo, Place, Runtime, Store, Unusable, DECODER, ENCODER};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::time::Duration;

const RELEASE: &str = "https://qaihub-public-assets.s3.us-west-2.amazonaws.com/qai-hub-models/models";
const TARGET: &str = "qnn_context_binary-float-qualcomm_snapdragon_8_elite_gen5_for_galaxy";

/// The same chip as a pack's descriptor names it.
const CHIP: &str = "qualcomm-snapdragon-8-elite-gen5-for-galaxy";
/// The compiler of the pinned release, from its `metadata.json`.
const COMPILER: &str = "2.45.0.260326154327";
/// What the bundled QNN libraries can load.
pub const RUNTIME: Runtime = Runtime { target: CHIP, qnn: (2, 48) };

pub struct ModelSpec {
    /// Pack directory name, and how settings refer to it.
    pub name: &'static str,
    pub label: &'static str,
    pub blurb: &'static str,
    /// AI Hub's id for the model, as it appears in the release path.
    hub_id: &'static str,
    pub zip_bytes: u64,
    pub encoder_bytes: u64,
    pub decoder_bytes: u64,
}

impl ModelSpec {
    pub fn url(&self) -> String {
        format!("{RELEASE}/{}/releases/v0.62.2/{}-{TARGET}.zip", self.hub_id, self.hub_id)
    }

    /// Bytes the pack occupies once installed.
    pub fn installed_bytes(&self) -> u64 {
        self.encoder_bytes + self.decoder_bytes
    }

    /// The descriptor of an installed copy.
    pub fn info(&self) -> PackInfo {
        PackInfo { format: FORMAT, target: Some(CHIP.into()), qnn_compiler: Some(COMPILER.into()), source: Some(self.url()), ..PackInfo::new(self.name, self.encoder_bytes, self.decoder_bytes) }
    }

    /// Free space an install needs: the zip and its contents exist side by side for a while.
    pub fn space_needed(&self) -> u64 {
        self.zip_bytes + self.installed_bytes() + 64 * 1024 * 1024
    }
}

/// Best first. Sizes are the release's own, and double as the integrity check after extraction.
pub const CATALOG: [ModelSpec; 3] = [
    ModelSpec {
        name: "whisper-large-v3-turbo",
        label: "Large v3 Turbo",
        blurb: "Most accurate, and still far faster than real time on this NPU.",
        hub_id: "whisper_large_v3_turbo",
        zip_bytes: 2_016_740_782,
        encoder_bytes: 1_753_546_752,
        decoder_bytes: 452_861_952,
    },
    ModelSpec {
        name: "whisper-small",
        label: "Small",
        blurb: "A third of the download. Good for clear speech in one language.",
        hub_id: "whisper_small",
        zip_bytes: 573_242_247,
        encoder_bytes: 268_091_392,
        decoder_bytes: 362_188_800,
    },
    ModelSpec {
        name: "whisper-base",
        label: "Base",
        blurb: "Smallest. Fine for quick memos, weak on names and accents.",
        hub_id: "whisper_base",
        zip_bytes: 180_937_668,
        encoder_bytes: 49_827_840,
        decoder_bytes: 152_367_104,
    },
];

pub fn spec(name: &str) -> Option<&'static ModelSpec> {
    CATALOG.iter().find(|spec| spec.name == name)
}

/// Best first, for choosing a pack when the preferred one is not there.
pub fn order() -> Vec<&'static str> {
    CATALOG.iter().map(|spec| spec.name).collect()
}

/// The folders packs are read from; `shared` only while Android lets the app read it.
pub fn store(shared: Option<PathBuf>, private: &Path) -> Store {
    Store::new(shared, private, "scribe").expecting(|name| spec(name).map(ModelSpec::info))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Downloading,
    Unpacking,
}

/// An install in flight, shared between its worker and the screen showing it.
#[derive(Default)]
pub struct Progress {
    phase: AtomicU8,
    done: AtomicU64,
    total: AtomicU64,
    cancel: AtomicBool,
}

impl Progress {
    pub fn phase(&self) -> Phase {
        if self.phase.load(Ordering::Relaxed) == 0 { Phase::Downloading } else { Phase::Unpacking }
    }

    /// Bytes done and expected in the current phase.
    pub fn bytes(&self) -> (u64, u64) {
        (self.done.load(Ordering::Relaxed), self.total.load(Ordering::Relaxed))
    }

    pub fn fraction(&self) -> f32 {
        let (done, total) = self.bytes();
        if total == 0 { 0.0 } else { (done as f64 / total as f64).min(1.0) as f32 }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn cancelled(&self) -> io::Result<()> {
        if self.cancel.load(Ordering::Relaxed) { Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")) } else { Ok(()) }
    }

    fn enter(&self, phase: Phase, done: u64, total: u64) {
        self.phase.store(phase as u8, Ordering::Relaxed);
        self.done.store(done, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
    }
}

/// Where a download of `spec` may have been left, the private folder first.
fn zip_parts(store: &Store, spec: &ModelSpec) -> Vec<PathBuf> {
    let private = store.root(Place::Private).map(|root| root.join(format!(".{}.zip.part", spec.name)));
    let shared = store.root(Place::Shared).map(|root| root.join(store.hidden(spec.name, "zip.part")));
    private.into_iter().chain(shared).collect()
}

/// Delete what a process that died left half done, and downloads of packs that are installed.
pub fn tidy(store: &Store) -> usize {
    let mut removed = store.tidy();
    for spec in &CATALOG {
        // The name versions before 0.3.0 unpacked under.
        if let Some(root) = store.root(Place::Private) {
            removed += usize::from(std::fs::remove_dir_all(root.join(format!(".{}.partial", spec.name))).is_ok());
        }
        if store.usable(&RUNTIME).iter().any(|found| found.name() == spec.name) {
            removed += zip_parts(store, spec).iter().filter(|part| std::fs::remove_file(part).is_ok()).count();
        }
    }
    removed
}

/// Download `spec`, resuming where it stopped, and install it, shared if possible; blocks.
pub fn install(spec: &ModelSpec, store: &Store, progress: &Progress) -> Result<Place, String> {
    let place = store.target(spec.name, &RUNTIME);
    let root = store.root(place).ok_or("The model folder is not available.")?;
    std::fs::create_dir_all(root).map_err(|e| format!("cannot create {}: {e}", root.display()))?;
    let size = |path: &Path| std::fs::metadata(path).map_or(0, |m| m.len());
    let parts = zip_parts(store, spec);
    let fresh = match place {
        Place::Private => parts.first(),
        Place::Shared => parts.last(),
    };
    // The longest part left by an earlier attempt, wherever that was going.
    let zip = parts.iter().filter(|part| size(part) > 0).max_by_key(|part| size(part)).or(fresh).ok_or("The model folder is not available.")?;
    let _ = store.tidy();
    if let Some(free) = free_bytes(root) {
        let needed = spec.space_needed().saturating_sub(size(zip));
        if free < needed {
            return Err(format!("Not enough space: {} needed, {} free.", human_bytes(needed), human_bytes(free)));
        }
    }
    download(&spec.url(), zip, spec.zip_bytes, progress).map_err(|e| describe(&e, "Download"))?;
    unpack(zip, store, place, spec, progress).map_err(|e| {
        // A complete download that does not unpack is damaged, and would be "resumed" as
        // complete for ever; the next attempt starts over. A full disk or a cancel is not that.
        if e.kind() == io::ErrorKind::InvalidData {
            let _ = std::fs::remove_file(zip);
        }
        describe(&e, "Unpacking")
    })?;
    for part in &parts {
        let _ = std::fs::remove_file(part);
    }
    Ok(place)
}

fn describe(error: &io::Error, what: &str) -> String {
    if error.kind() == io::ErrorKind::Interrupted { "Cancelled.".into() } else { format!("{what} failed: {error}") }
}

/// Fetch `url` into `dest`, continuing from however much of it is already there.
fn download(url: &str, dest: &Path, expected: u64, progress: &Progress) -> io::Result<()> {
    let mut have = std::fs::metadata(dest).map_or(0, |m| m.len());
    if have > expected {
        // Left over from a different release; it cannot be a prefix of this one.
        have = 0;
    }
    progress.enter(Phase::Downloading, have, expected);
    if have == expected {
        return Ok(());
    }

    let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(30)).timeout_read(Duration::from_secs(60)).build();
    let mut request = agent.get(url);
    if have > 0 {
        request = request.set("Range", &format!("bytes={have}-"));
    }
    let response = request.call().map_err(|e| io::Error::other(e.to_string()))?;
    // A server that ignores the range answers 200 with the whole file.
    let resumed = response.status() == 206;
    let mut file = OpenOptions::new().create(true).write(true).truncate(!resumed).open(dest)?;
    if resumed {
        file.seek(SeekFrom::End(0))?;
    } else {
        have = 0;
    }

    let mut reader = response.into_reader();
    let mut buffer = vec![0u8; 256 * 1024];
    loop {
        progress.cancelled()?;
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        file.write_all(&buffer[..n])?;
        have += n as u64;
        progress.done.store(have, Ordering::Relaxed);
    }
    file.sync_all()?;
    if have != expected {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("got {have} of {expected} bytes; try again to resume")));
    }
    Ok(())
}

/// What is wrong with the zip itself, as opposed to with writing what it holds.
fn damaged(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("the download is damaged ({error})"))
}

/// Extract the two graphs of a release zip into a pack; `InvalidData` means the zip is bad.
pub fn unpack(zip: &Path, store: &Store, place: Place, spec: &ModelSpec, progress: &Progress) -> io::Result<()> {
    progress.enter(Phase::Unpacking, 0, spec.installed_bytes());
    let staging = store.stage(place, spec.name)?;
    let result = unpack_into(zip, &staging, spec, progress).and_then(|()| store.land(&staging, place, spec.name));
    if !matches!(result, Ok(Landed::Placed)) {
        // Up to two gigabytes nobody would ever see or reclaim: gone whichever way it failed.
        let _ = std::fs::remove_dir_all(&staging);
    }
    if matches!(result, Ok(Landed::AlreadyThere)) && store.check(place, spec.name, &RUNTIME).is_err() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "another app put a different copy in the shared folder; resume to keep this one in Scribe's own folder"));
    }
    result.map(|_| ())
}

fn unpack_into(zip: &Path, staging: &Path, spec: &ModelSpec, progress: &Progress) -> io::Result<()> {
    let mut archive = zip::ZipArchive::new(File::open(zip)?).map_err(damaged)?;
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut written = 0u64;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(damaged)?;
        let name = entry.name().rsplit('/').next().unwrap_or_default().to_string();
        let expected = match name.as_str() {
            ENCODER => spec.encoder_bytes,
            DECODER => spec.decoder_bytes,
            _ => continue,
        };
        if entry.size() != expected {
            return Err(damaged(format!("{name} is {} bytes, expected {expected}", entry.size())));
        }
        let mut out = File::create(staging.join(&name))?;
        loop {
            progress.cancelled()?;
            // The zip reader checks each entry's CRC as its last bytes are read.
            let n = entry.read(&mut buffer).map_err(damaged)?;
            if n == 0 {
                break;
            }
            out.write_all(&buffer[..n])?;
            written += n as u64;
            progress.done.store(written, Ordering::Relaxed);
        }
        out.sync_all()?;
    }

    seal(staging, &spec.info()).map_err(damaged)
}

/// Why the shared folder's copy of a model is of no use here, if it is there and is not.
pub fn shared_trouble(store: &Store, name: &str) -> Option<String> {
    let (what, without) = match store.check(Place::Shared, name, &RUNTIME) {
        Err(Unusable::Broken(_)) => ("The copy in the shared folder is damaged.", "Downloading it again replaces it."),
        Err(Unusable::Unfit) => ("The copy in the shared folder is made for another phone or a newer app.", "Scribe needs its own download."),
        Err(Unusable::Unexpected(_)) => ("The copy in the shared folder is incomplete or a different version.", "Scribe needs its own download."),
        Ok(_) | Err(Unusable::Absent | Unusable::Unfinished) => return None,
    };
    let own = store.check(Place::Private, name, &RUNTIME).is_ok();
    Some(format!("{what} {}", if own { "Scribe uses its own copy." } else { without }))
}

pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    match unit {
        0 => format!("{bytes} B"),
        3 => format!("{value:.2} GB"),
        _ => format!("{value:.0} {}", UNITS[unit]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("scribe-models-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Both folders under `root`, or the private one alone.
    fn folders(root: &Path, shared: bool) -> Store {
        std::fs::create_dir_all(root.join("private")).unwrap();
        store(shared.then(|| root.join("ComfyUI/whisper")), &root.join("private"))
    }

    fn installed(store: &Store) -> Vec<(String, Place)> {
        store.usable(&RUNTIME).iter().map(|found| (found.name(), found.place)).collect()
    }

    fn tiny() -> ModelSpec {
        ModelSpec { name: "whisper-test", label: "Test", blurb: "", hub_id: "whisper_test", zip_bytes: 0, encoder_bytes: 7, decoder_bytes: 11 }
    }

    fn release_zip(path: &Path, encoder: &[u8], decoder: &[u8]) {
        let mut writer = zip::ZipWriter::new(File::create(path).unwrap());
        let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        // Qualcomm's zips nest everything one folder down.
        for (name, bytes) in [("pack-folder/encoder.bin", encoder), ("pack-folder/decoder.bin", decoder), ("pack-folder/metadata.json", &b"{}"[..])] {
            writer.start_file(name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn release_urls_point_at_the_pinned_galaxy_build() {
        assert_eq!(
            CATALOG[0].url(),
            "https://qaihub-public-assets.s3.us-west-2.amazonaws.com/qai-hub-models/models/whisper_large_v3_turbo/releases/v0.62.2/whisper_large_v3_turbo-qnn_context_binary-float-qualcomm_snapdragon_8_elite_gen5_for_galaxy.zip"
        );
        assert!(spec("whisper-small").is_some() && spec("nope").is_none());
        assert!(CATALOG[0].space_needed() > CATALOG[0].zip_bytes + CATALOG[0].installed_bytes());
    }

    #[test]
    fn the_descriptor_says_what_the_pinned_release_is() {
        let info = CATALOG[0].info();
        assert_eq!((info.name.as_str(), info.size_bytes()), ("whisper-large-v3-turbo", CATALOG[0].installed_bytes()));
        assert_eq!(info.qnn_compiler.as_deref(), Some("2.45.0.260326154327"));
        assert!(info.runs_on(&RUNTIME));
        assert!(!PackInfo { qnn_compiler: Some("2.50.0".into()), ..info }.runs_on(&RUNTIME));
    }

    #[test]
    fn unpacking_flattens_the_zip_and_seals_a_pack_in_either_folder() {
        for place in [Place::Private, Place::Shared] {
            let root = scratch("unpack");
            let zip = root.join("release.zip");
            release_zip(&zip, b"encoder", b"decoder-bin");
            let store = folders(&root, true);
            let progress = Progress::default();
            unpack(&zip, &store, place, &tiny(), &progress).unwrap();
            assert_eq!(installed(&store), [("whisper-test".to_string(), place)]);
            let found = store.usable(&RUNTIME).remove(0);
            assert_eq!(std::fs::read(found.pack.path(ENCODER)).unwrap(), b"encoder");
            assert_eq!(found.info, Some(tiny().info()));
            assert_eq!((progress.phase(), progress.bytes()), (Phase::Unpacking, (18, 18)));
            assert!(!store.stage_dir(place, "whisper-test").unwrap().exists());
            // metadata.json is not part of a pack.
            assert!(!found.pack.path("metadata.json").exists());
        }
    }

    #[test]
    fn a_zip_with_the_wrong_sizes_installs_nothing() {
        let root = scratch("badsize");
        let zip = root.join("release.zip");
        release_zip(&zip, b"short", b"decoder-bin");
        let store = folders(&root, true);
        let error = unpack(&zip, &store, Place::Shared, &tiny(), &Progress::default()).unwrap_err();
        assert!(error.to_string().contains("encoder.bin is 5 bytes"), "{error}");
        assert_eq!(std::fs::read_dir(root.join("ComfyUI/whisper")).unwrap().count(), 0);
    }

    #[test]
    fn a_zip_missing_a_graph_is_not_sealed() {
        let root = scratch("missing");
        let zip = root.join("release.zip");
        let mut writer = zip::ZipWriter::new(File::create(&zip).unwrap());
        writer.start_file("x/encoder.bin", zip::write::SimpleFileOptions::default()).unwrap();
        writer.write_all(b"encoder").unwrap();
        writer.finish().unwrap();
        let store = folders(&root, false);
        assert!(unpack(&zip, &store, Place::Private, &tiny(), &Progress::default()).is_err());
        assert!(installed(&store).is_empty());
    }

    #[test]
    fn a_damaged_download_is_thrown_away_and_a_good_one_installs() {
        let root = scratch("damaged");
        let store = folders(&root, false);
        // Already complete on disk, so `install` goes straight to unpacking it.
        let part = root.join("private/.whisper-test.zip.part");
        std::fs::write(&part, b"not a zip at all").unwrap();
        let spec = ModelSpec { zip_bytes: 16, ..tiny() };
        let error = install(&spec, &store, &Progress::default()).err().unwrap();
        assert!(error.starts_with("Unpacking failed: the download is damaged"), "{error}");
        assert!(!part.exists(), "a damaged zip must not be resumed from");

        release_zip(&part, b"encoder", b"decoder-bin");
        let spec = ModelSpec { zip_bytes: std::fs::metadata(&part).unwrap().len(), ..tiny() };
        assert_eq!(install(&spec, &store, &Progress::default()).unwrap(), Place::Private);
        assert_eq!(installed(&store), [("whisper-test".to_string(), Place::Private)]);
        assert!(!part.exists());
    }

    #[test]
    fn a_download_begun_in_the_private_folder_finishes_into_the_shared_one() {
        let root = scratch("carried");
        let store = folders(&root, true);
        let part = root.join("private/.whisper-test.zip.part");
        release_zip(&part, b"encoder", b"decoder-bin");
        let spec = ModelSpec { zip_bytes: std::fs::metadata(&part).unwrap().len(), ..tiny() };
        assert_eq!(install(&spec, &store, &Progress::default()).unwrap(), Place::Shared);
        assert_eq!(installed(&store), [("whisper-test".to_string(), Place::Shared)]);
        assert!(!part.exists());
    }

    #[test]
    fn an_unwritable_shared_folder_leaves_downloads_in_the_private_one() {
        let root = scratch("readonly");
        // A file where the folder should be: nothing can be written under it.
        std::fs::write(root.join("ComfyUI"), b"").unwrap();
        let store = folders(&root, true);
        let part = root.join("private/.whisper-test.zip.part");
        release_zip(&part, b"encoder", b"decoder-bin");
        let spec = ModelSpec { zip_bytes: std::fs::metadata(&part).unwrap().len(), ..tiny() };
        assert_eq!(install(&spec, &store, &Progress::default()).unwrap(), Place::Private);
    }

    #[test]
    fn cancelling_stops_an_unpack_part_way() {
        let root = scratch("cancel");
        let zip = root.join("release.zip");
        release_zip(&zip, b"encoder", b"decoder-bin");
        let store = folders(&root, true);
        let progress = Progress::default();
        progress.cancel();
        let error = unpack(&zip, &store, Place::Shared, &tiny(), &progress).unwrap_err();
        assert_eq!(describe(&error, "Unpacking"), "Cancelled.");
        assert_ne!(error.kind(), io::ErrorKind::InvalidData, "a cancel says nothing about the zip");
        assert_eq!(std::fs::read_dir(root.join("ComfyUI/whisper")).unwrap().count(), 0, "nothing half-unpacked is left behind");
    }

    #[test]
    fn the_preferred_pack_wins_then_the_best_installed() {
        let root = scratch("choose");
        let store = folders(&root, false);
        for name in ["whisper-base", "whisper-small", "custom-pack"] {
            // As versions before 0.3.0 left them: sealed, without a descriptor.
            let dir = root.join("private").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(ENCODER), b"e").unwrap();
            std::fs::write(dir.join(DECODER), b"d").unwrap();
            local_whisper::WhisperPack::seal(&dir).unwrap();
        }
        // An unsealed directory is an interrupted install, not a choice.
        std::fs::create_dir_all(root.join("private/whisper-large-v3-turbo")).unwrap();
        let choose = |preferred: &str| store.choose(preferred, &order(), &RUNTIME).map(|found| found.name());
        assert_eq!(choose("whisper-base").as_deref(), Some("whisper-base"));
        assert_eq!(choose("whisper-large-v3-turbo").as_deref(), Some("whisper-small"));
        assert_eq!(choose("custom-pack").as_deref(), Some("custom-pack"));
    }

    #[test]
    fn tidying_clears_old_leftovers_but_keeps_a_download_worth_resuming() {
        let root = scratch("tidy");
        let store = folders(&root, true);
        let private = root.join("private");
        std::fs::create_dir_all(private.join(".whisper-small.partial")).unwrap();
        std::fs::write(private.join(".whisper-small.zip.part"), b"half").unwrap();
        assert_eq!(tidy(&store), 1);
        assert!(private.join(".whisper-small.zip.part").exists());
        assert!(shared_trouble(&store, "whisper-small").is_none());
        std::fs::create_dir_all(root.join("ComfyUI/whisper/whisper-small")).unwrap();
        std::fs::write(root.join("ComfyUI/whisper/whisper-small/WHISPER"), b"").unwrap();
        assert!(shared_trouble(&store, "whisper-small").is_some_and(|why| why.contains("damaged")));
    }

    #[test]
    fn trouble_mentions_an_own_copy_only_where_there_is_one() {
        let root = scratch("trouble");
        let store = folders(&root, true);
        let graphs = |dir: &Path, encoder: u64| {
            std::fs::create_dir_all(dir).unwrap();
            for (name, bytes) in [(ENCODER, encoder), (DECODER, CATALOG[2].decoder_bytes)] {
                File::create(dir.join(name)).unwrap().set_len(bytes).unwrap();
            }
            std::fs::write(dir.join("WHISPER"), b"").unwrap();
        };
        let shared = root.join("ComfyUI/whisper/whisper-base");
        graphs(&shared, CATALOG[2].encoder_bytes);
        assert_eq!(shared_trouble(&store, "whisper-base"), None);
        PackInfo { target: Some("other-chip".into()), ..CATALOG[2].info() }.write(&shared).unwrap();
        assert!(shared_trouble(&store, "whisper-base").unwrap().ends_with("another phone or a newer app. Scribe needs its own download."));
        std::fs::remove_file(shared.join("pack.json")).unwrap();
        graphs(&shared, 3);
        assert!(shared_trouble(&store, "whisper-base").unwrap().ends_with("different version. Scribe needs its own download."));
        graphs(&root.join("private/whisper-base"), CATALOG[2].encoder_bytes);
        assert!(shared_trouble(&store, "whisper-base").unwrap().ends_with("Scribe uses its own copy."));
        assert_eq!(installed(&store), [("whisper-base".to_string(), Place::Private)]);
    }

    #[test]
    fn a_download_beaten_by_a_copy_scribe_cannot_load_is_kept_for_its_own_folder() {
        let root = scratch("beaten");
        let store = folders(&root, true);
        let zip = root.join("release.zip");
        release_zip(&zip, b"encoder", b"decoder-bin");
        let shared = root.join("ComfyUI/whisper/whisper-test");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(shared.join(ENCODER), b"encoder").unwrap();
        std::fs::write(shared.join(DECODER), b"decoder-bin").unwrap();
        std::fs::write(shared.join("WHISPER"), b"").unwrap();
        PackInfo { target: Some("other-chip".into()), ..tiny().info() }.write(&shared).unwrap();
        let error = unpack(&zip, &store, Place::Shared, &tiny(), &Progress::default()).unwrap_err();
        assert_ne!(error.kind(), io::ErrorKind::InvalidData);
        assert!(zip.exists());
        assert_eq!(store.target("whisper-test", &RUNTIME), Place::Private);
    }

    #[test]
    fn sizes_read_at_the_scale_they_are() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(180_937_668), "173 MB");
        assert_eq!(human_bytes(2_016_740_782), "1.88 GB");
        assert!(free_bytes(&std::env::temp_dir()).unwrap() > 0);
    }
}
