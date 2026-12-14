//! The offer to share models with other apps, the way to Android's permission page, and progress.

use super::{action, card, role, weak, wrapped};
use crate::app::ScribeApp;
use crate::engine::{model_label, SharingStatus};
use crate::models::human_bytes;
use crate::platform;
use crate::settings::ShareModels;
use egui::{RichText, Ui};
use egui_icon_pack::phosphor_regular as svg;
use egui_mobile::theme::Role;
use egui_mobile::{Haptic, Host};

/// The shared folder as Android's file apps show it.
const FOLDER: &str = "ComfyUI/whisper";

/// The offer on the notes list, until it has been answered once.
pub fn offer(app: &mut ScribeApp, ui: &mut Ui, host: &Host) {
    let unasked = app.settings.share_models == ShareModels::Unasked && !app.view.private.is_empty();
    if unasked && platform::all_files_supported() && app.status.as_ref().is_some_and(|s| s.recording.is_none() && s.sharing.is_none()) {
        question(app, ui, host);
        ui.add_space(4.0);
    }
}

/// Where the models are, in Settings, and the way to change it.
pub fn panel(app: &mut ScribeApp, ui: &mut Ui, host: &Host) {
    let Some(status) = app.status.clone() else { return };
    if let Some(sharing) = &status.sharing {
        moving(app, ui, sharing);
        return;
    }
    if !platform::all_files_supported() {
        return;
    }
    if !app.view.private.is_empty() {
        question(app, ui, host);
    } else if status.all_files {
        weak(ui, format!("Models are kept in {FOLDER} on the phone, where your other apps can use them too. They stay there if Scribe is uninstalled."));
    } else if app.settings.share_models == ShareModels::Accepted {
        card(ui, |ui| {
            wrapped(ui, RichText::new(format!("Scribe is not allowed to read the shared folder {FOLDER}. Models in it cannot be used until All files access is on.")).size(13.0).color(role(ui, Role::Warning)));
            allow(app, ui, host, "Open Android's page");
        });
    } else {
        card(ui, |ui| {
            weak(ui, format!("Models can be kept in {FOLDER} on the phone, so that your other apps use the same files. Android has to allow it: turn on All files access for Scribe on the page that opens."));
            allow(app, ui, host, "Use the shared folder");
        });
    }
}

fn question(app: &mut ScribeApp, ui: &mut Ui, host: &Host) {
    let Some(engine) = app.engine.clone() else { return };
    let Some(status) = app.status.clone() else { return };
    card(ui, |ui| {
        wrapped(ui, RichText::new("Share models with your other apps").strong());
        weak(ui, format!("Only Scribe can read the models below. In {FOLDER} on the phone your other apps can use the same files instead of keeping their own copy."));
        for (name, bytes) in &app.view.private {
            super::detail_row(ui, model_label(name), human_bytes(*bytes));
        }
        let largest = app.view.private.iter().map(|(_, bytes)| *bytes).max().unwrap_or(0);
        let free = local_whisper::free_bytes(&engine.paths.library).map_or_else(|| "?".into(), human_bytes);
        weak(ui, format!("The move can need {} free for a moment; {free} is free. Your notes and recordings are not touched.", human_bytes(largest + 64 * 1024 * 1024)));
        if status.all_files {
            let recording = status.recording.is_some();
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(!recording && status.install.as_ref().is_none_or(|i| i.result.is_some()), |ui| {
                    if action(ui, svg::FOLDER_OPEN, "Move now").clicked() {
                        host.haptic(Haptic::Light);
                        engine.update_settings(|s| s.share_models = ShareModels::Accepted);
                        engine.share_models();
                        app.tab = super::Tab::Settings;
                    }
                });
                not_now(app, ui);
            });
            if recording {
                weak(ui, "Stop the recording first.");
            }
        } else {
            weak(ui, "Android has to allow this: turn on All files access for Scribe on the page that opens. The move starts when you come back.");
            allow(app, ui, host, "Open Android's page");
        }
    });
}

/// The button to Android's permission page, disabled while recording.
fn allow(app: &mut ScribeApp, ui: &mut Ui, host: &Host, text: &str) {
    let recording = app.status.as_ref().is_some_and(|s| s.recording.is_some());
    ui.horizontal_wrapped(|ui| {
        ui.add_enabled_ui(!recording, |ui| {
            if action(ui, svg::ARROW_SQUARE_OUT, text).clicked() {
                host.haptic(Haptic::Light);
                if let Some(engine) = app.engine.as_ref() {
                    engine.update_settings(|s| s.share_models = ShareModels::Accepted);
                }
                platform::open_all_files_page(host);
            }
        });
        not_now(app, ui);
    });
    if recording {
        weak(ui, "Stop the recording first.");
    }
}

fn not_now(app: &mut ScribeApp, ui: &mut Ui) {
    if app.settings.share_models == ShareModels::Unasked && !app.view.private.is_empty() && action(ui, svg::X, "Not now").clicked() {
        if let Some(engine) = app.engine.as_ref() {
            engine.update_settings(|s| s.share_models = ShareModels::Declined);
        }
        app.say("You can move them later under Settings, Speech model.");
    }
}

fn moving(app: &mut ScribeApp, ui: &mut Ui, sharing: &SharingStatus) {
    let Some(engine) = app.engine.clone() else { return };
    card(ui, |ui| match &sharing.result {
        None => {
            let name = model_label(&sharing.name);
            wrapped(ui, RichText::new(if name.is_empty() { "Moving models to the shared folder".to_string() } else { format!("Moving {name} to the shared folder") }).strong());
            if let Some(waiting) = sharing.waiting {
                weak(ui, waiting);
            } else if sharing.total > 0 {
                let what = if sharing.checking { "Checking" } else { "Copying" };
                weak(ui, format!("{what} {} of {}", human_bytes(sharing.done), human_bytes(sharing.total)));
            }
            super::progress(ui, if sharing.total > 0 { sharing.done as f32 / sharing.total as f32 } else { 0.0 });
            if action(ui, svg::X, "Cancel").clicked() {
                engine.cancel_sharing();
            }
        }
        Some(result) => {
            let (text, colour) = match result {
                Ok(text) => (text, Role::Success),
                Err(text) => (text, Role::Danger),
            };
            app.packs_stale = true;
            wrapped(ui, RichText::new(text).size(13.0).color(role(ui, colour)));
            ui.horizontal_wrapped(|ui| {
                if result.is_err() && action(ui, svg::ARROWS_CLOCKWISE, "Try again").clicked() {
                    engine.dismiss_sharing();
                    engine.update_settings(|s| s.share_models = ShareModels::Accepted);
                    engine.share_models();
                }
                if action(ui, svg::X, "Dismiss").clicked() {
                    engine.dismiss_sharing();
                }
            });
        }
    });
}
