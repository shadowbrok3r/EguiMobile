# local-whisper

Whisper on the Qualcomm HTP: log-mel features, long-form decoding, the vocabulary, the two QNN
graphs, and the packs they come in. The API tour is in `src/lib.rs`; where the packs come from is
in `scripts/whisper-export/README.md`.

## The shared pack folder

Large model files live once on the phone, in a public folder that every app with Android's All
files access can read:

```
/storage/emulated/0/ComfyUI/            models of every kind; comfyui-android keeps its packs here
  whisper/                              Whisper packs, one directory each
    whisper-large-v3-turbo/
      encoder.bin                       the two graphs, unmodified
      decoder.bin
      pack.json                         the descriptor
      WHISPER                           empty marker, written last
    .whisper-small.scribe.partial/      being put together by the app "scribe"
    .whisper-small.scribe.old/          being deleted by it
    .whisper-small.scribe.zip.part      a download it can resume
```

### Rules

1. **Reading.** A pack is a directory without a leading dot that holds the marker, both graphs,
   and exactly the sizes its descriptor lists. Anything else is not a pack. Read at most 64 KB of
   `pack.json` and 32 listed files. For a model the app knows by name, compare the graphs with the
   known sizes too (`Store::expecting`). While the app still has its own copy, that one is loaded.
2. **Writing.** Put a pack together under a hidden name of your own,
   `.<pack>.<app>.partial`, on the same filesystem. Sync the files, write `pack.json`, write
   `WHISPER` last, then rename the directory to its name. No reader ever sees half a pack.
3. **Never change a file of a pack in place.** Another app may have it mapped, and a file cut
   short under a mapping kills that app. Replace the whole directory.
4. **A complete pack that is there already stays.** Use it instead of writing your own. If your app
   cannot load it, keep your copy in your own folder.
5. **Deleting.** Rename the pack to `.<pack>.<app>.old` first, then delete that. Apps that have it
   open keep working until they close it. Say to the user that other apps may use it.
6. **Leftovers.** Clean up only hidden names with your own app in them.
7. **Access can be missing or taken away.** Ask `Environment.isExternalStorageManager()` at start
   and on every resume, and keep working from the app's own folder without it.

The folder is open to every app with that access, so a pack is only as trustworthy as those apps.

### `pack.json`

```json
{
  "format": 1,
  "name": "whisper-large-v3-turbo",
  "files": { "decoder.bin": 452861952, "encoder.bin": 1753546752 },
  "target": "qualcomm-snapdragon-8-elite-gen5-for-galaxy",
  "qnn_compiler": "2.45.0.260326154327",
  "source": "https://..."
}
```

`files` has the size of each graph in bytes. `target` is the chip they were compiled for, by its
AI Hub name, and `qnn_compiler` the QNN version that compiled them: a runtime loads graphs made by
its own version or an older one. A `target` with underscores counts as the same chip. `target`, `qnn_compiler` and `source` are left out where they are
not known. Readers skip fields they do not know. A pack without `pack.json` (pushed over adb, or
installed by Scribe before 0.3.0) counts as complete if both graphs hold something, and as fitting.

### Using it from an app

```rust
use local_whisper::{shared_whisper_dir, Runtime, Store};

// What this app's bundled QNN libraries can load.
const RUNTIME: Runtime = Runtime { target: "qualcomm-snapdragon-8-elite-gen5-for-galaxy", qnn: (2, 48) };

// `known_sizes` gives the PackInfo of a model the app knows by name, or None.
// `allowed` is what Environment.isExternalStorageManager() said.
let store = Store::new(allowed.then(shared_whisper_dir), private_folder, "jarvis").expecting(known_sizes);
store.tidy();
if let Some(found) = store.choose("whisper-large-v3-turbo", &["whisper-small"], &RUNTIME) {
    // found.pack goes to QnnEngine::load; found.place says which folder it is in.
}
```

The app declares `android.permission.MANAGE_EXTERNAL_STORAGE` and sends the user to
`android.settings.MANAGE_APP_ALL_FILES_ACCESS_PERMISSION` to turn it on (Android 11 and later).
To install a pack: `Store::target`, `Store::stage`, `store::seal`, `Store::land`.

### Moving a pack there

`Mover` (`src/relocate.rs`) takes a pack from an app's own folder to the shared one:

1. Check the private pack against its descriptor and the sizes the app knows, and that the app can
   load it.
2. If a complete shared pack of that name exists, compare the two byte by byte. The same, and one
   this app can load: delete the private copy. Otherwise change nothing and say so.
3. If nothing is there, try a rename. Android keeps `Android/data` on another mount, so this usually fails.
4. Otherwise check the free space (the pack and 64 MB), copy under the hidden name, sync, read
   the copy back against the original, seal it and rename it into place. An unfinished or broken
   folder of that name stays until then.
5. Only then rename the private copy away and delete it.

Killed at any step, one whole pack is left; `Store::tidy` clears the rest and the move starts over.
The app's callbacks pause or cancel it, and hold its own loading of packs during the renames.
