//! App Store — installs and updates the personal APK catalog served by the appstore server.
//!
//! `app` holds the UI and is Android-only (it needs `HostExt` for PackageInstaller);
//! `catalog`, `icons` and `transfer` stay host-buildable so their tests run in a normal `cargo test`.

#![cfg_attr(not(target_os = "android"), allow(dead_code))]

mod catalog;
mod icons;
mod job;
mod theme;
mod access;
mod transfer;

#[cfg(target_os = "android")]
mod frost;

#[cfg(target_os = "android")]
mod app;
