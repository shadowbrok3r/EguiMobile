//! Platform-neutral core shared by `egui-ios` and `egui-android`. Owns the [`EguiApp`] trait and
//! the [`Host`] capability bridge; the per-platform runtime crates drive them via the doc-hidden
//! `drv_*` methods. Depends only on `egui` and `log`.

pub use egui;

mod app;
#[doc(hidden)]
pub mod chunked;
mod host;
#[doc(hidden)]
pub mod ime;
pub mod keyboard;
pub mod magnifier;
pub mod native_text;
pub mod overflow;
pub mod text_gestures;

pub use app::{CreateContext, EguiApp};
pub use host::{Haptic, Host, HostRequest, Insets, Permission, StylusProbe};
