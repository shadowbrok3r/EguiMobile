//! Android backend for [`egui_mobile_core::native_text`]: an EditText in a Dialog window
//! (`EguiNativeField.java`) placed over the egui field from `PlatformOutput::embedded_views`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use egui_mobile_core::native_text::{self, FieldEvent, FieldRequest, FieldSpan, NativeTextBackend};
use jni::objects::{JIntArray, JObjectArray, JString, JValue};

struct Backend {
    /// Pixels per point at the last `begin`, as f32 bits.
    ppp: AtomicU32,
    font_path: std::sync::OnceLock<Option<String>>,
}

impl Backend {
    fn ppp(&self) -> f32 {
        f32::from_bits(self.ppp.load(Ordering::Relaxed)).max(0.1)
    }

    /// Writes the field's egui font to the cache dir once, so the EditText draws the same face.
    fn font_file(&self, ctx: &egui::Context, family: &egui::FontFamily) -> Option<String> {
        self.font_path
            .get_or_init(|| {
                let bytes = ctx.fonts(|f| {
                    let defs = f.definitions();
                    let name = defs.families.get(family)?.first()?;
                    let data = defs.font_data.get(name)?;
                    Some(data.font.as_ref().as_ref().to_vec())
                })?;
                let dir = crate::host::with_native_activity(|env, activity| {
                    let dir = env.call_method(activity, "getCacheDir", "()Ljava/io/File;", &[])?.l()?;
                    let path = env.call_method(&dir, "getAbsolutePath", "()Ljava/lang/String;", &[])?.l()?;
                    let s: String = env.get_string(&JString::from(path))?.into();
                    Ok(s)
                })?;
                let path = format!("{dir}/egui-native-field.ttf");
                std::fs::write(&path, bytes).ok()?;
                Some(path)
            })
            .clone()
    }
}

fn argb(c: egui::Color32) -> i32 {
    let [r, g, b, a] = c.to_srgba_unmultiplied();
    i32::from_be_bytes([a, r, g, b])
}

/// Spans flattened to `{start, end, color, background, underline}` ints for Java.
fn span_array<'l>(env: &mut jni::JNIEnv<'l>, spans: &[FieldSpan]) -> jni::errors::Result<JIntArray<'l>> {
    let flat: Vec<i32> = spans
        .iter()
        .flat_map(|s| {
            [s.chars.start as i32, s.chars.end as i32, argb(s.color), argb(s.background), s.underline as i32]
        })
        .collect();
    let arr = env.new_int_array(flat.len() as i32)?;
    env.set_int_array_region(&arr, 0, &flat)?;
    Ok(arr)
}

fn px(v: f32, ppp: f32) -> i32 {
    (v * ppp).round() as i32
}

impl NativeTextBackend for Backend {
    fn begin(&self, ctx: &egui::Context, req: FieldRequest) {
        let ppp = ctx.pixels_per_point();
        self.ppp.store(ppp.to_bits(), Ordering::Relaxed);
        let font = self.font_file(ctx, &req.font.family).unwrap_or_default();
        let r = req.rect;
        let ok = crate::host::with_native_activity(|env, activity| {
            if !crate::ime_bridge::is_egui_activity(env, activity)? {
                return Ok(false);
            }
            let text = env.new_string(&req.text)?;
            let hint = env.new_string(&req.hint)?;
            let font = env.new_string(&font)?;
            let spans = span_array(env, &req.spans)?;
            let args = [
                JValue::Long(req.id.value() as i64),
                JValue::Object(&text),
                JValue::Int(req.selection.0 as i32),
                JValue::Int(req.selection.1 as i32),
                JValue::Int(px(r.min.x, ppp)),
                JValue::Int(px(r.min.y, ppp)),
                JValue::Int(px(r.width(), ppp)),
                JValue::Int(px(r.height(), ppp)),
                JValue::Bool(req.multiline.into()),
                JValue::Int(req.max_rows as i32),
                JValue::Object(&hint),
                JValue::Int(argb(req.text_color)),
                JValue::Int(argb(req.hint_color)),
                JValue::Int(argb(req.selection_color)),
                JValue::Int(argb(req.caret_color)),
                JValue::Float(req.font.size * ppp),
                JValue::Object(&font),
                JValue::Int(px(req.margin.x, ppp)),
                JValue::Int(px(req.margin.y, ppp)),
                JValue::Int(px(req.margin.x, ppp)),
                JValue::Int(px(req.margin.y, ppp)),
                JValue::Int(if req.number { 1 } else { 0 }),
                JValue::Bool(req.password.into()),
                JValue::Object(&spans),
            ];
            env.call_method(
                activity,
                "fieldShow",
                "(JLjava/lang/String;IIIIIIZILjava/lang/String;IIIIFLjava/lang/String;IIIIIZ[I)V",
                &args,
            )?;
            Ok(true)
        })
        .unwrap_or(false);
        if !ok {
            log::warn!("egui-android native field: activity is not EguiNativeActivity");
        }
    }

    fn set_text(&self, text: &str, selection: (usize, usize), spans: &[FieldSpan], generation: u32) {
        crate::host::with_native_activity(|env, activity| {
            let s = env.new_string(text)?;
            let spans = span_array(env, spans)?;
            let args = [
                JValue::Object(&s),
                JValue::Int(selection.0 as i32),
                JValue::Int(selection.1 as i32),
                JValue::Object(&spans),
                JValue::Int(generation as i32),
            ];
            env.call_method(activity, "fieldSetText", "(Ljava/lang/String;II[II)V", &args)?;
            Ok(())
        });
    }

    fn end(&self) {
        crate::host::with_native_activity(|env, activity| {
            env.call_method(activity, "fieldHide", "()V", &[])?;
            Ok(())
        });
    }

    fn take_events(&self) -> Vec<FieldEvent> {
        let ppp = self.ppp();
        crate::host::with_native_activity(|env, activity| {
            let arr = env.call_method(activity, "fieldTake", "()[Ljava/lang/String;", &[])?.l()?;
            if arr.is_null() {
                return Ok(Vec::new());
            }
            let arr: JObjectArray = arr.into();
            let n = env.get_array_length(&arr)?;
            let mut out = Vec::with_capacity(n as usize);
            for i in 0..n {
                let obj = env.get_object_array_element(&arr, i)?;
                if obj.is_null() {
                    continue;
                }
                let s: String = env.get_string(&JString::from(obj))?.into();
                if let Some(ev) = parse(&s, ppp) {
                    out.push(ev);
                }
            }
            Ok(out)
        })
        .unwrap_or_default()
    }
}

fn parse(s: &str, ppp: f32) -> Option<FieldEvent> {
    let (tag, rest) = s.split_at_checked(1)?;
    match tag {
        "T" => {
            let mut it = rest.splitn(4, ',');
            let generation = it.next()?.parse::<i32>().ok()? as u32;
            let a = it.next()?.parse().ok()?;
            let b = it.next()?.parse().ok()?;
            Some(FieldEvent::Text { text: it.next()?.to_owned(), selection: (a, b), generation })
        }
        "H" => Some(FieldEvent::Height(rest.parse::<f32>().ok()? / ppp)),
        "E" => Some(FieldEvent::Submit),
        "B" => Some(FieldEvent::Blur),
        _ => None,
    }
}

/// Moves the native field to where egui put its embedded view each frame.
struct Placer {
    last: Option<(i32, i32, i32, i32, bool)>,
    /// Frames the active field has been missing from the output.
    missing: u32,
}

impl Placer {
    /// Frames an active field may be off screen before the edit ends.
    const MISSING_END: u32 = 30;
}

impl egui::Plugin for Placer {
    fn debug_name(&self) -> &'static str {
        "native-field-placer"
    }

    fn output_hook(&mut self, ctx: &egui::Context, output: &mut egui::FullOutput) {
        let Some(id) = native_text::active(ctx) else {
            self.last = None;
            self.missing = 0;
            return;
        };
        let ppp = output.pixels_per_point;
        let view = output.platform_output.embedded_views.iter().find(|v| v.id == id);
        let place = match view {
            Some(v) => {
                self.missing = 0;
                let whole = (v.visible.size() - v.rect.size()).length() < 1.0;
                let r = v.rect;
                (px(r.min.x, ppp), px(r.min.y, ppp), px(r.width(), ppp), px(r.height(), ppp), whole && v.egui_paint_areas.is_empty())
            }
            None => {
                self.missing += 1;
                if self.missing > Self::MISSING_END {
                    log::debug!("native_field: end, view missing");
                    native_text::end(ctx);
                    self.last = None;
                    return;
                }
                match self.last {
                    Some((x, y, w, h, _)) => (x, y, w, h, false),
                    None => return,
                }
            }
        };
        if self.last != Some(place) {
            self.last = Some(place);
            let (x, y, w, h, visible) = place;
            crate::host::with_native_activity(|env, activity| {
                let args = [JValue::Int(x), JValue::Int(y), JValue::Int(w), JValue::Int(h), JValue::Bool(visible.into())];
                env.call_method(activity, "fieldMove", "(IIIIZ)V", &args)?;
                Ok(())
            });
        }
    }
}

/// Installs the backend and its placer on `ctx`.
pub fn install(ctx: &egui::Context) {
    native_text::install(ctx, Arc::new(Backend { ppp: AtomicU32::new(1f32.to_bits()), font_path: Default::default() }));
    ctx.add_plugin(Placer { last: None, missing: 0 });
}
