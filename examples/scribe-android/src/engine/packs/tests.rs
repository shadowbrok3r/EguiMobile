use super::*;
use crate::engine::{Paths, Status, RATE};
use crate::settings::Settings;
use local_whisper::{PackInfo, DECODER, ENCODER, MARKER};
use std::collections::BTreeMap;
use std::time::Instant;

const NAME: &str = "custom-pack";

fn root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("scribe-packs-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn start(root: &Path, all_files: bool, answer: ShareModels) -> Arc<Engine> {
    let settings = Settings { simulate: true, share_models: answer, ..Default::default() };
    settings.save(&root.join("settings.json")).unwrap();
    Engine::start(Paths { settings: root.join("settings.json"), library: root.join("notes"), models: root.join("whisper"), shared_models: root.join("ComfyUI/whisper"), all_files, native_libs: None, documents: None, speaker_pack: None }).unwrap()
}

/// A pack as Scribe 0.2.2 left it: the graphs and the marker.
fn pack(dir: &Path, byte: u8) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(ENCODER), vec![byte; 2_500_000]).unwrap();
    std::fs::write(dir.join(DECODER), vec![byte; 900_000]).unwrap();
    std::fs::write(dir.join(MARKER), b"").unwrap();
}

fn wait_for(engine: &Engine, what: &str, done: impl Fn(&Status) -> bool) -> Status {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let status = engine.status();
        if done(&status) {
            return status;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}: {status:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn outcome(engine: &Engine) -> Result<String, String> {
    wait_for(engine, "the move", |s| s.sharing.as_ref().is_some_and(|s| s.result.is_some())).sharing.unwrap().result.unwrap()
}

fn shared(root: &Path) -> PathBuf {
    root.join("ComfyUI/whisper").join(NAME)
}

fn private(root: &Path) -> PathBuf {
    root.join("whisper").join(NAME)
}

fn usable(engine: &Engine) -> Vec<(String, Place)> {
    engine.pack_view().usable
}

/// Every file under `dir` with its content.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut all = BTreeMap::new();
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        if entry.path().is_dir() {
            all.extend(files(&entry.path()));
        } else {
            all.insert(entry.path(), std::fs::read(entry.path()).unwrap());
        }
    }
    all
}

#[test]
fn without_the_permission_the_private_folder_works_alone() {
    let root = root("denied");
    pack(&private(&root), 1);
    pack(&root.join("ComfyUI/whisper/other-pack"), 2);
    let before = files(&root.join("ComfyUI"));
    let engine = start(&root, false, ShareModels::Accepted);
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(usable(&engine), [(NAME.to_string(), Place::Private)]);
    assert!(engine.status().sharing.is_none() && !engine.status().all_files);
    engine.share_models();
    assert!(outcome(&engine).unwrap_err().contains("cannot write to the shared folder"));
    assert!(private(&root).join(MARKER).exists());
    assert_eq!(files(&root.join("ComfyUI")), before);
}

#[test]
fn coming_back_with_the_permission_moves_the_packs_and_nothing_else() {
    for cross in [false, true] {
        let root = root(&format!("granted-{cross}"));
        pack(&private(&root), 1);
        let engine = start(&root, false, ShareModels::Accepted);
        engine.move_test.cross.store(cross, Ordering::Relaxed);
        let mut sink = engine.prepare_recording().unwrap();
        sink(&vec![900; RATE as usize * 2], RATE);
        engine.stop_recording();
        engine.finalize_recording();
        wait_for(&engine, "the transcript", Status::idle);
        let notes = files(&root.join("notes"));
        assert!(!notes.is_empty());

        engine.set_all_files(true);
        assert_eq!(outcome(&engine).unwrap(), "custom-pack is in the shared folder now.");
        assert_eq!(usable(&engine), [(NAME.to_string(), Place::Shared)]);
        assert!(engine.pack_view().private.is_empty() && !private(&root).exists());
        assert_eq!(PackInfo::read(&shared(&root)).unwrap().unwrap(), PackInfo::new(NAME, 2_500_000, 900_000));
        assert_eq!(files(&root.join("notes")), notes);
    }
}

#[test]
fn nothing_moves_before_the_question_is_answered() {
    for answer in [ShareModels::Unasked, ShareModels::Declined] {
        let root = root("unasked");
        pack(&private(&root), 1);
        let engine = start(&root, true, answer);
        engine.set_all_files(false);
        engine.set_all_files(true);
        std::thread::sleep(Duration::from_millis(200));
        assert!(engine.status().sharing.is_none());
        assert_eq!(usable(&engine), [(NAME.to_string(), Place::Private)]);
        // Asked for by hand it goes ahead.
        engine.share_models();
        outcome(&engine).unwrap();
        assert_eq!(usable(&engine), [(NAME.to_string(), Place::Shared)]);
    }
}

#[test]
fn an_installed_catalog_model_takes_its_descriptor_along() {
    let root = root("catalog");
    let spec = models::spec("whisper-base").unwrap();
    let dir = root.join("whisper/whisper-base");
    std::fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in [(ENCODER, spec.encoder_bytes), (DECODER, spec.decoder_bytes)] {
        std::fs::File::create(dir.join(name)).unwrap().set_len(bytes).unwrap();
    }
    std::fs::write(dir.join(MARKER), b"").unwrap();
    let engine = start(&root, true, ShareModels::Accepted);
    assert_eq!(outcome(&engine).unwrap(), "Base is in the shared folder now.");
    assert_eq!(PackInfo::read(&root.join("ComfyUI/whisper/whisper-base")).unwrap(), Some(spec.info()));
}

#[test]
fn a_permission_taken_away_hides_the_shared_packs_until_it_is_back() {
    let root = root("revoked");
    pack(&shared(&root), 1);
    let settings = Settings { simulate: false, ..Default::default() };
    let engine = start(&root, true, ShareModels::Accepted);
    assert_eq!(usable(&engine), [(NAME.to_string(), Place::Shared)]);

    engine.set_all_files(false);
    assert!(usable(&engine).is_empty());
    assert_eq!(engine.store().target("whisper-base", &RUNTIME), Place::Private);
    engine.update_settings(|s| s.simulate = settings.simulate);
    engine.request_load();
    wait_for(&engine, "no model", |s| s.model == ModelStatus::Missing && s.blocked);

    engine.set_all_files(true);
    let status = engine.status();
    assert!(status.model == ModelStatus::Idle && !status.blocked, "{status:?}");
    assert!(shared(&root).join(MARKER).exists());
    engine.request_load();
    // Found again: what stops it now is this computer, not a missing pack.
    wait_for(&engine, "a load attempt", |s| matches!(s.model, ModelStatus::Failed(_)));
}

#[test]
fn a_move_waits_for_a_recording_and_for_the_model_to_be_let_go() {
    let root = root("busy");
    pack(&private(&root), 1);
    let engine = start(&root, true, ShareModels::Unasked);
    engine.move_test.cross.store(true, Ordering::Relaxed);
    engine.move_test.delay.store(40, Ordering::Relaxed);
    let before = files(&root.join("whisper"));

    let open = engine.open_pack(NAME).unwrap();
    assert!(engine.remove_pack(NAME, Place::Private).unwrap_err().starts_with("Unload the model"));
    engine.share_models();
    wait_for(&engine, "the wait for the model", |s| s.sharing.as_ref().is_some_and(|s| s.waiting == Some("Waiting until the model is not in use.")));
    assert_eq!(files(&root.join("whisper")).get(&private(&root).join(ENCODER)), before.get(&private(&root).join(ENCODER)));
    assert!(!shared(&root).exists());
    assert!(engine.remove_pack(NAME, Place::Private).is_err());

    // A recording that starts half way through holds it up too.
    drop(open);
    wait_for(&engine, "the copy", |s| s.sharing.as_ref().is_some_and(|s| s.done > 0));
    let _sink = engine.prepare_recording().unwrap();
    wait_for(&engine, "the wait for the recording", |s| s.sharing.as_ref().is_some_and(|s| s.waiting == Some("Waiting for the recording to end.")));
    let at = engine.status().sharing.unwrap().done;
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(engine.status().sharing.unwrap().done, at);
    assert!(!shared(&root).exists() && private(&root).join(MARKER).exists());

    // The model can be loaded from where it still is meanwhile.
    assert!(engine.open_pack(NAME).unwrap().pack.dir().starts_with(root.join("whisper")));
    engine.stop_recording();
    engine.finalize_recording();
    outcome(&engine).unwrap();
    assert_eq!(usable(&engine), [(NAME.to_string(), Place::Shared)]);
}

#[test]
fn a_cancel_or_a_full_folder_leaves_the_pack_where_it_was() {
    let root = root("stopped");
    pack(&private(&root), 1);
    let engine = start(&root, true, ShareModels::Unasked);
    engine.update_settings(|s| s.share_models = ShareModels::Accepted);
    engine.move_test.cross.store(true, Ordering::Relaxed);
    engine.move_test.full.store(true, Ordering::Relaxed);
    engine.share_models();
    let reason = outcome(&engine).unwrap_err();
    assert!(reason.starts_with("Not enough space to move custom-pack: 67 MB needed, 0 B free."), "{reason}");

    engine.dismiss_sharing();
    engine.move_test.full.store(false, Ordering::Relaxed);
    engine.move_test.delay.store(50, Ordering::Relaxed);
    engine.share_models();
    wait_for(&engine, "the copy", |s| s.sharing.as_ref().is_some_and(|s| s.done > 0));
    engine.cancel_sharing();
    assert!(outcome(&engine).unwrap_err().starts_with("Cancelled."));
    assert_eq!(usable(&engine), [(NAME.to_string(), Place::Private)]);
    assert!(files(&root.join("ComfyUI")).is_empty());

    // Cancelled means it: the next start does not move it either.
    assert_eq!(engine.settings().share_models, ShareModels::Declined);
    let saved = Settings::load(&root.join("settings.json"));
    let again = start(&root, true, saved.share_models);
    std::thread::sleep(Duration::from_millis(300));
    assert!(again.status().sharing.is_none());
    assert_eq!(usable(&again), [(NAME.to_string(), Place::Private)]);
}

/// A catalog model's two graphs in their right sizes, taking no space, and the marker.
fn base(dir: &Path, encoder: u64) {
    let spec = models::spec("whisper-base").unwrap();
    std::fs::create_dir_all(dir).unwrap();
    for (name, bytes) in [(ENCODER, encoder), (DECODER, spec.decoder_bytes)] {
        std::fs::File::create(dir.join(name)).unwrap().set_len(bytes).unwrap();
    }
    std::fs::write(dir.join(MARKER), b"").unwrap();
}

#[test]
fn a_shared_copy_for_another_app_never_costs_scribe_its_own() {
    let root = root("unfit");
    let spec = models::spec("whisper-base").unwrap();
    let (own, other) = (root.join("whisper/whisper-base"), root.join("ComfyUI/whisper/whisper-base"));
    base(&own, spec.encoder_bytes);
    base(&other, spec.encoder_bytes);
    PackInfo { target: Some("another-chip".into()), ..spec.info() }.write(&other).unwrap();
    let engine = start(&root, true, ShareModels::Accepted);
    assert!(outcome(&engine).unwrap_err().contains("made for another phone or a newer app"));
    assert_eq!(usable(&engine), [("whisper-base".to_string(), Place::Private)]);
    assert_eq!(engine.settings().share_models, ShareModels::Declined);

    // Accepted again, as after "Try again" in a process that was then closed.
    let second = start(&root, true, ShareModels::Accepted);
    assert!(outcome(&second).is_err());
    assert_eq!(usable(&second), [("whisper-base".to_string(), Place::Private)]);
    assert!(own.join(MARKER).exists() && other.join(MARKER).exists());
}

#[test]
fn a_shared_copy_of_the_wrong_size_does_not_hide_scribes_own() {
    let root = root("wrong-size");
    let spec = models::spec("whisper-base").unwrap();
    base(&root.join("whisper/whisper-base"), spec.encoder_bytes);
    base(&root.join("ComfyUI/whisper/whisper-base"), 3);
    let engine = start(&root, false, ShareModels::Accepted);
    assert!(engine.pack_view().trouble.is_empty());
    engine.set_all_files(true);
    assert!(outcome(&engine).unwrap_err().contains("already holds a different Base"));
    let view = engine.pack_view();
    assert_eq!(view.usable, [("whisper-base".to_string(), Place::Private)]);
    assert!(view.shared.is_empty() && view.trouble.len() == 1);
    assert!(engine.open_pack("whisper-base").unwrap().pack.dir().starts_with(root.join("whisper")));
    engine.remove_pack("whisper-base", Place::Shared).unwrap();
    assert_eq!(engine.pack_view().usable, [("whisper-base".to_string(), Place::Private)]);
    assert!(engine.pack_view().trouble.is_empty());
}

#[test]
fn a_start_after_a_killed_move_clears_up_and_finishes_it() {
    let root = root("killed");
    pack(&private(&root), 1);
    let half = root.join("ComfyUI/whisper/.custom-pack.scribe.partial");
    std::fs::create_dir_all(&half).unwrap();
    std::fs::write(half.join(ENCODER), b"half").unwrap();
    // Another app's unfinished work in the same folder.
    let other = root.join("ComfyUI/whisper/.custom-pack.jarvis.partial");
    std::fs::create_dir_all(&other).unwrap();
    let engine = start(&root, true, ShareModels::Accepted);
    outcome(&engine).unwrap();
    assert!(!half.exists() && other.exists());
    assert_eq!(usable(&engine), [(NAME.to_string(), Place::Shared)]);
}

#[test]
fn a_shared_pack_is_used_instead_of_copied_and_a_broken_one_is_replaced() {
    let root = root("filled");
    pack(&private(&root), 1);
    pack(&shared(&root), 1);
    let engine = start(&root, true, ShareModels::Unasked);
    engine.move_test.cross.store(true, Ordering::Relaxed);
    assert_eq!(usable(&engine), [(NAME.to_string(), Place::Private)]);
    engine.share_models();
    outcome(&engine).unwrap();
    assert_eq!(usable(&engine), [(NAME.to_string(), Place::Shared)]);
    assert!(!private(&root).exists());
    assert!(engine.log.lines().iter().any(|line| line.contains("AlreadyShared")));

    pack(&private(&root), 1);
    std::fs::write(shared(&root).join(DECODER), b"").unwrap();
    assert_eq!(usable(&engine), [(NAME.to_string(), Place::Private)]);
    engine.dismiss_sharing();
    engine.share_models();
    outcome(&engine).unwrap();
    assert_eq!(std::fs::read(shared(&root).join(DECODER)).unwrap(), vec![1; 900_000]);

    // Another model under the same name is left alone, and not compared at every start.
    pack(&private(&root), 9);
    engine.update_settings(|s| s.share_models = ShareModels::Accepted);
    engine.dismiss_sharing();
    engine.share_models();
    assert!(outcome(&engine).unwrap_err().contains("already holds a different custom-pack"));
    assert!(private(&root).join(MARKER).exists());
    assert_eq!(engine.settings().share_models, ShareModels::Declined);
    assert_eq!(usable(&engine), [(NAME.to_string(), Place::Private)]);
}

#[test]
fn removing_a_model_takes_the_copy_asked_for() {
    let root = root("remove");
    pack(&private(&root), 1);
    pack(&shared(&root), 1);
    pack(&root.join("ComfyUI/whisper/other-pack"), 2);
    let engine = start(&root, true, ShareModels::Unasked);
    std::thread::sleep(Duration::from_millis(100));
    engine.remove_pack(NAME, Place::Private).unwrap();
    assert!(!private(&root).exists() && shared(&root).exists());
    assert_eq!(engine.remove_pack(NAME, Place::Private).unwrap_err(), "That model is not installed.");
    engine.remove_pack(NAME, Place::Shared).unwrap();
    assert!(!shared(&root).exists());
    assert_eq!(usable(&engine), [("other-pack".to_string(), Place::Shared)]);
}
