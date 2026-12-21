//! A text field the platform edits natively while it has focus.
//!
//! Unfocused, [`NativeTextEdit`] draws its text with egui like any label. A tap hands the field to
//! the platform: on Android a real EditText goes over the field's rect (placed through
//! [`egui::EmbeddedView`]), so the caret, selection handles, magnifier, cut/copy/paste toolbar,
//! spell check and IME composition are the system's own. The edit ends on Back, on Done (single
//! line), or on a tap anywhere else in egui.
//!
//! A runtime without a backend (iOS, desktop, a plugin) gets an ordinary [`egui::TextEdit`].

use std::ops::Range;
use std::sync::{Arc, Mutex};

use egui::{Color32, FontId, Id, Rect, Response, Sense, TextStyle, Ui, Vec2};

/// What the platform needs to start editing a field.
#[derive(Clone, Debug)]
pub struct FieldRequest {
    pub id: Id,
    pub text: String,
    /// Selection in chars.
    pub selection: (usize, usize),
    /// Field rect in points, screen coordinates.
    pub rect: Rect,
    pub multiline: bool,
    pub max_rows: usize,
    pub hint: String,
    pub font: FontId,
    pub margin: Vec2,
    pub text_color: Color32,
    pub hint_color: Color32,
    pub selection_color: Color32,
    pub caret_color: Color32,
    pub number: bool,
    pub password: bool,
    /// Styled runs over the text, such as mention chips.
    pub spans: Vec<FieldSpan>,
}

/// A styled run of the native field's text, in chars.
#[derive(Clone, Debug, PartialEq)]
pub struct FieldSpan {
    pub chars: Range<usize>,
    pub color: Color32,
    /// `TRANSPARENT` for none.
    pub background: Color32,
    pub underline: bool,
}

/// Events from the platform's field.
#[derive(Clone, Debug, PartialEq)]
pub enum FieldEvent {
    /// The whole text and the selection in chars, after any edit or caret move. `generation` is
    /// the last [`NativeTextBackend::set_text`] generation the field had applied.
    Text { text: String, selection: (usize, usize), generation: u32 },
    /// Content height in points, for a multiline field that grows with its text.
    Height(f32),
    /// Done / Enter on a single-line field.
    Submit,
    /// The user left the field (Back, keyboard dismissed).
    Blur,
}

/// Implemented by a runtime that can edit text natively.
pub trait NativeTextBackend: Send + Sync {
    fn begin(&self, ctx: &egui::Context, req: FieldRequest);
    /// Replace the text, selection and spans while editing, after the app changed them. Text
    /// events from before this generation are stale.
    fn set_text(&self, text: &str, selection: (usize, usize), spans: &[FieldSpan], generation: u32);
    fn end(&self);
    fn take_events(&self) -> Vec<FieldEvent>;
}

#[derive(Default)]
struct Shared {
    active: Option<Id>,
    /// The text as the platform last reported it, or as last pushed to it.
    native_text: String,
    selection: (usize, usize),
    changed: bool,
    generation: u32,
    height: Option<f32>,
    submitted: bool,
    blurred: bool,
}

#[derive(Clone)]
struct Installed {
    backend: Arc<dyn NativeTextBackend>,
    shared: Arc<Mutex<Shared>>,
}

fn installed(ctx: &egui::Context) -> Option<Installed> {
    ctx.data(|d| d.get_temp::<Installed>(Id::NULL))
}

/// Register the platform backend on `ctx`. Runtimes call this once.
pub fn install(ctx: &egui::Context, backend: Arc<dyn NativeTextBackend>) {
    let inst = Installed { backend, shared: Arc::default() };
    ctx.data_mut(|d| d.insert_temp(Id::NULL, inst));
}

/// The field the platform is editing, if any.
pub fn active(ctx: &egui::Context) -> Option<Id> {
    installed(ctx).and_then(|i| i.shared.lock().ok()?.active)
}

/// Drain platform events into the shared state. Runtimes call this before the app's frame.
pub fn pump(ctx: &egui::Context) {
    let Some(inst) = installed(ctx) else { return };
    let events = inst.backend.take_events();
    if events.is_empty() {
        return;
    }
    if let Ok(mut s) = inst.shared.lock() {
        for ev in events {
            match ev {
                FieldEvent::Text { generation, .. } if generation != s.generation => {}
                FieldEvent::Text { text, selection, .. } => {
                    s.native_text = text;
                    s.selection = selection;
                    s.changed = true;
                }
                FieldEvent::Height(h) => s.height = Some(h),
                FieldEvent::Submit => s.submitted = true,
                FieldEvent::Blur => s.blurred = true,
            }
        }
    }
    ctx.request_repaint();
}

/// Report that the user left the native field without the platform saying so, e.g. the runtime
/// saw the keyboard dismissed; the field's owner ends the edit.
pub fn blur(ctx: &egui::Context) {
    let Some(inst) = installed(ctx) else { return };
    if let Ok(mut s) = inst.shared.lock()
        && s.active.is_some()
    {
        s.blurred = true;
    }
    ctx.request_repaint();
}

/// End the native edit.
pub fn end(ctx: &egui::Context) {
    let Some(inst) = installed(ctx) else { return };
    if let Ok(mut s) = inst.shared.lock()
        && s.active.take().is_some()
    {
        s.height = None;
        inst.backend.end();
    }
}

/// A runtime that edits text natively is installed on `ctx`.
pub fn is_available(ctx: &egui::Context) -> bool {
    installed(ctx).is_some()
}

/// Hand field `req.id` to the platform, ending any other native edit.
pub fn begin(ctx: &egui::Context, req: FieldRequest) {
    let Some(inst) = installed(ctx) else { return };
    {
        let mut s = inst.shared.lock().unwrap_or_else(|e| e.into_inner());
        if s.active.is_some() {
            inst.backend.end();
        }
        *s = Shared {
            active: Some(req.id),
            native_text: req.text.clone(),
            selection: req.selection,
            ..Shared::default()
        };
    }
    inst.backend.begin(ctx, req);
    ctx.request_repaint();
}

/// State of a native edit, with its one-shot flags drained by [`take`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Session {
    pub text: String,
    /// Selection in chars, unordered.
    pub selection: (usize, usize),
    /// The platform changed the text or selection since the last `take`.
    pub changed: bool,
    /// Content height in points, once the platform has laid the text out.
    pub height: Option<f32>,
    pub submitted: bool,
    pub blurred: bool,
}

/// The native edit of field `id`, or `None` when the platform is not editing it.
pub fn take(ctx: &egui::Context, id: Id) -> Option<Session> {
    let inst = installed(ctx)?;
    let mut s = inst.shared.lock().ok()?;
    if s.active != Some(id) {
        return None;
    }
    Some(Session {
        text: s.native_text.clone(),
        selection: s.selection,
        changed: std::mem::take(&mut s.changed),
        height: s.height,
        submitted: std::mem::take(&mut s.submitted),
        blurred: std::mem::take(&mut s.blurred),
    })
}

/// Replace the text, selection and spans of the native edit of field `id`.
pub fn push(ctx: &egui::Context, id: Id, text: &str, selection: (usize, usize), spans: &[FieldSpan]) {
    let Some(inst) = installed(ctx) else { return };
    let generation = {
        let Ok(mut s) = inst.shared.lock() else { return };
        if s.active != Some(id) {
            return;
        }
        s.generation = s.generation.wrapping_add(1);
        s.native_text = text.to_owned();
        s.selection = selection;
        s.changed = false;
        s.generation
    };
    inst.backend.set_text(text, selection, spans, generation);
}

/// Report where the native field of `id` goes this frame; call every frame while it is active.
pub fn embed(ui: &mut Ui, id: Id, rect: Rect) {
    egui::EmbeddedView::new(id).above().show_in(ui, rect);
}

/// Result of [`NativeTextEdit::show`].
pub struct NativeTextEditOutput {
    pub response: Response,
    /// Done was pressed on a single-line field this frame.
    pub submitted: bool,
}

/// A text field that is edited by the platform's own text widget while focused.
#[must_use = "call .show(ui)"]
pub struct NativeTextEdit<'t> {
    text: &'t mut String,
    id_salt: Option<egui::IdSalt>,
    multiline: bool,
    rows: usize,
    max_rows: usize,
    hint: String,
    font: Option<FontId>,
    desired_width: Option<f32>,
    margin: Vec2,
    number: bool,
    password: bool,
}

impl<'t> NativeTextEdit<'t> {
    pub fn singleline(text: &'t mut String) -> Self {
        Self {
            text,
            id_salt: None,
            multiline: false,
            rows: 1,
            max_rows: 1,
            hint: String::new(),
            font: None,
            desired_width: None,
            margin: Vec2::new(8.0, 6.0),
            number: false,
            password: false,
        }
    }

    pub fn multiline(text: &'t mut String) -> Self {
        Self { multiline: true, rows: 1, max_rows: 6, ..Self::singleline(text) }
    }

    pub fn id_salt(mut self, salt: impl egui::AsIdSalt) -> Self {
        self.id_salt = Some(egui::IdSalt::new(salt));
        self
    }

    pub fn hint_text(mut self, hint: impl Into<String>) -> Self {
        self.hint = hint.into();
        self
    }

    /// Minimum rows shown, multiline only.
    pub fn desired_rows(mut self, rows: usize) -> Self {
        self.rows = rows.max(1);
        self
    }

    /// Rows the field grows to before it scrolls, multiline only.
    pub fn max_rows(mut self, rows: usize) -> Self {
        self.max_rows = rows.max(1);
        self
    }

    pub fn font(mut self, font: impl Into<egui::FontSelection>) -> Self {
        self.font = Some(font.into().resolve(&egui::Style::default()));
        self
    }

    pub fn desired_width(mut self, width: f32) -> Self {
        self.desired_width = Some(width);
        self
    }

    pub fn margin(mut self, margin: Vec2) -> Self {
        self.margin = margin;
        self
    }

    /// Numeric keyboard.
    pub fn number(mut self, number: bool) -> Self {
        self.number = number;
        self
    }

    pub fn password(mut self, password: bool) -> Self {
        self.password = password;
        self
    }

    pub fn show(self, ui: &mut Ui) -> NativeTextEditOutput {
        if !is_available(ui.ctx()) {
            return self.fallback(ui);
        }
        let id = match self.id_salt {
            Some(salt) => ui.make_persistent_id(salt),
            None => ui.next_auto_id(),
        };
        let font = self.font.clone().unwrap_or_else(|| TextStyle::Body.resolve(ui.style()));
        let row_h = ui.fonts_mut(|f| f.row_height(&font));
        let width = self.desired_width.unwrap_or_else(|| ui.available_width()).min(ui.available_width());
        let wrap_w = (width - 2.0 * self.margin.x).max(1.0);
        let shown = if self.password { "\u{2022}".repeat(self.text.chars().count()) } else { self.text.clone() };
        let galley = if self.multiline {
            ui.painter().layout(shown, font.clone(), ui.visuals().text_color(), wrap_w)
        } else {
            ui.painter().layout_no_wrap(shown, font.clone(), ui.visuals().text_color())
        };

        let session = take(ui.ctx(), id);
        let is_active = session.is_some();
        let min_h = row_h * self.rows as f32;
        let max_h = row_h * self.max_rows.max(self.rows) as f32;
        let content_h = match session.as_ref().and_then(|s| s.height) {
            Some(h) if self.multiline => h - 2.0 * self.margin.y,
            _ => galley.size().y,
        };
        let inner_h = if self.multiline { content_h.clamp(min_h, max_h) } else { row_h };
        let size = Vec2::new(width, inner_h + 2.0 * self.margin.y);
        let (rect, mut response) = ui.allocate_exact_size(size, Sense::click());

        let visuals = ui.visuals().clone();
        let stroke = if is_active { visuals.selection.stroke } else { visuals.widgets.inactive.bg_stroke };
        ui.painter().rect(
            rect,
            visuals.widgets.inactive.corner_radius,
            visuals.text_edit_bg_color(),
            stroke,
            egui::StrokeKind::Inside,
        );
        let text_rect = rect.shrink2(self.margin);
        let text_origin = if self.multiline {
            text_rect.min
        } else {
            egui::pos2(text_rect.min.x, text_rect.center().y - galley.size().y / 2.0)
        };

        let mut submitted = false;
        if let Some(session) = session {
            embed(ui, id, rect);
            if session.changed {
                if *self.text != session.text {
                    *self.text = session.text.clone();
                    response.mark_changed();
                }
            } else if *self.text != session.text {
                let n = self.text.chars().count();
                push(ui.ctx(), id, self.text, (n, n), &[]);
            }
            submitted = session.submitted;
            let pressed_elsewhere = ui.input(|i| {
                i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !rect.contains(p))
            });
            if submitted || session.blurred || pressed_elsewhere {
                log::debug!("native_text: end submit={submitted} blur={} press={pressed_elsewhere}", session.blurred);
                end(ui.ctx());
                response.mark_changed();
            }
        } else {
            let painter = ui.painter_at(rect);
            if self.text.is_empty() {
                painter.text(
                    text_origin,
                    egui::Align2::LEFT_TOP,
                    &self.hint,
                    font.clone(),
                    visuals.weak_text_color(),
                );
            } else {
                painter.galley(text_origin, galley.clone(), visuals.text_color());
            }
            if response.clicked() {
                let caret = response
                    .interact_pointer_pos()
                    .map(|p| usize::from(galley.cursor_from_pos(p - text_origin).index))
                    .unwrap_or_else(|| self.text.chars().count())
                    .min(self.text.chars().count());
                let req = FieldRequest {
                    id,
                    text: self.text.clone(),
                    selection: (caret, caret),
                    rect,
                    multiline: self.multiline,
                    max_rows: self.max_rows.max(self.rows),
                    hint: self.hint.clone(),
                    font,
                    margin: self.margin,
                    text_color: visuals.text_color(),
                    hint_color: visuals.weak_text_color(),
                    selection_color: visuals.selection.bg_fill,
                    caret_color: visuals.text_cursor.stroke.color,
                    number: self.number,
                    password: self.password,
                    spans: Vec::new(),
                };
                begin(ui.ctx(), req);
            }
        }
        NativeTextEditOutput { response, submitted }
    }

    fn fallback(self, ui: &mut Ui) -> NativeTextEditOutput {
        let mut edit = if self.multiline {
            egui::TextEdit::multiline(self.text).desired_rows(self.rows)
        } else {
            egui::TextEdit::singleline(self.text)
        };
        edit = edit.hint_text(self.hint).margin(self.margin).password(self.password);
        if let Some(salt) = self.id_salt {
            edit = edit.id_salt(salt);
        }
        if let Some(font) = self.font {
            edit = edit.font(font);
        }
        if let Some(w) = self.desired_width {
            edit = edit.desired_width(w);
        }
        let response = edit.show(ui).response.response;
        let submitted = !self.multiline
            && response.lost_focus()
            && ui.input(|i| i.key_pressed(egui::Key::Enter));
        NativeTextEditOutput { response, submitted }
    }
}
