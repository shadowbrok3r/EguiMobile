# Changelog

## v0.4.2 — 2026-12-19

egui 0.38.1: text renders faster and single-line fields keep their text centered and crisp.

## v0.4.1 — 2026-12-17

Fix large updates getting stuck before Android shows the installer. Downloads now stream into the installer with one small buffer. Failed attempts release their install session and show an error.

## v0.4.0 — 2026-12-15

Smaller updates: compressed and delta downloads, resume

## v0.3.2 — 2026-10-21

Use the shared egui-theme-kit preview gallery for theme selection. Includes searchable preset thumbnails and the central mobile picker fixes, with existing appearance and sizing preferences preserved.

## v0.3.1 — 2026-10-21

Add all 19 desktop theme presets under Settings → Theme presets, with saved appearance, live previews, and preset-aware cards, status colors, update buttons, and glass surfaces.

## 0.3.0 — 2026-10-17

- Public catalog and private invite groups; Sharing controls for administrators; store-owned update checks and notifications for installed apps.

## v0.2.2 — 2026-10-17

Downloads, installer results, and queued updates now continue automatically when the screen is untouched.

## v0.2.1 — 2026-10-16

egui 0.37: lists scroll with momentum and rubber-band at the ends, and buttons are a little roomier with rounder corners.

## v0.2.0 — 2026-09-23

Galactic glass theme matching comfyui and zc-codex. Apps show as a 2- or 3-column tile grid with update badges (or the old list); tap a tile for details. Apps with updates are pinned to the top, and Update all installs every pending update in one go.

## v0.1.6 — 2026-08-05

egui 0.36: collapsed bottom bars no longer leave an invisible drag strip at the screen edge, and password fields now tell the keyboard not to learn them

## v0.1.5 — 2026-08-04

TLS is on by default. A plain release build was http-only, so a sideloaded one
could not reach the https store at all — and could not self-update out of it.

## v0.1.3 — 2026-08-03

Launcher icon; network errors now report the underlying cause instead of a bare 'error sending request'.

## v0.1.2 — 2026-08-03

Icons now use glyphs the default fonts actually carry; install and changelog split into a two-column row.

## v0.1.1 — 2026-08-03

Phosphor icons, bigger changelog tap target, one-tap check for updates, app icons.
