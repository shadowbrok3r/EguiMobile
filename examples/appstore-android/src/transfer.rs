//! Smaller downloads from the store: its zstd copies and deltas (`transfer` in `/api/apps`),
//! resumed with `Range` + `If-Range`, decoded and checked against the published sha256, with the
//! plain `app.apk` as the last route. Host-buildable, so its tests run in a normal `cargo test`.

use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

/// The largest window the store writes; a frame asking for more is refused.
const MAX_WINDOW_LOG: u32 = 31;
/// The window assumed for an artifact that does not say (zstd's own default limit).
const DEFAULT_WINDOW_LOG: u32 = 27;
/// Devices with less RAM than this never take deltas.
const DELTA_MIN_TOTAL: u64 = 3 << 30;
/// Memory left free beside a decoder's own buffers.
const HEADROOM: u64 = 256 << 20;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct Transfer {
    #[serde(default)]
    pub zst: Option<Artifact>,
    #[serde(default)]
    pub deltas: Vec<Delta>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct Artifact {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub window_log: u32,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub(crate) struct Delta {
    #[serde(default)]
    pub from_version_code: u64,
    #[serde(default)]
    pub from_sha256: String,
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub window_log: u32,
}

impl Transfer {
    /// The delta from the build with `version_code`, judged by its code alone (no hashing).
    pub fn delta_for_code(&self, version_code: i64) -> Option<&Delta> {
        self.deltas
            .iter()
            .find(|d| d.from_version_code as i64 == version_code)
    }
}

/// One way to get the published file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Route<'a> {
    /// Patch the installed `base.apk` at the path.
    Delta(&'a Delta, PathBuf),
    Zst(&'a Artifact),
    Raw,
}

impl Route<'_> {
    pub fn name(&self) -> &'static str {
        match self {
            Route::Delta(..) => "delta",
            Route::Zst(_) => "zst",
            Route::Raw => "full",
        }
    }
}

/// What `/proc/meminfo` says, in bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Memory {
    pub available: u64,
    pub total: u64,
}

impl Memory {
    pub fn read() -> Option<Self> {
        Self::parse(&std::fs::read_to_string("/proc/meminfo").ok()?)
    }

    pub fn parse(text: &str) -> Option<Self> {
        let field = |name: &str| {
            text.lines()
                .find_map(|l| {
                    l.strip_prefix(name)?
                        .trim()
                        .strip_suffix("kB")?
                        .trim()
                        .parse::<u64>()
                        .ok()
                })
                .map(|kb| kb * 1024)
        };
        Some(Self {
            available: field("MemAvailable:")?,
            total: field("MemTotal:")?,
        })
    }
}

/// The window an artifact is decoded with, or `None` when it asks for more than the store makes.
fn window_cap(window_log: u32) -> Option<u32> {
    match window_log {
        0 => Some(DEFAULT_WINDOW_LOG),
        w if w <= MAX_WINDOW_LOG => Some(w),
        _ => None,
    }
}

/// Heap a streaming decoder takes for one frame: its window, at most the decoded size, plus buffers.
pub(crate) fn decode_need(window_log: u32, out_size: u64) -> u64 {
    let window = 1u64 << window_log.min(MAX_WINDOW_LOG);
    window.min(out_size) + (2 << 20)
}

fn fits(mem: Option<Memory>, window_log: u32, out_size: u64, delta: bool) -> bool {
    let Some(mem) = mem else { return false };
    if delta && mem.total < DELTA_MIN_TOTAL {
        return false;
    }
    mem.available >= decode_need(window_log, out_size) + HEADROOM
}

/// Routes to try in order: a delta from the installed build, the zstd copy, then the plain file.
/// `installed` is the installed `base.apk` and its sha256. A copy no smaller than the file, one
/// without hashes, or one whose decoder would not fit in memory is left out.
pub(crate) fn plan<'a>(
    transfer: Option<&'a Transfer>,
    installed: Option<(&Path, &str)>,
    raw_size: u64,
    raw_sha256: &str,
    mem: Option<Memory>,
) -> Vec<Route<'a>> {
    let mut out = Vec::new();
    if let Some(t) = transfer.filter(|_| !raw_sha256.is_empty()) {
        let usable = |url: &str, size: u64, sha: &str| {
            !url.is_empty() && size > 0 && size < raw_size && !sha.is_empty()
        };
        if let Some((path, base_sha)) = installed {
            let delta = t
                .deltas
                .iter()
                .find(|d| !base_sha.is_empty() && d.from_sha256.eq_ignore_ascii_case(base_sha));
            if let Some(d) = delta.filter(|d| usable(&d.url, d.size, &d.sha256))
                && window_cap(d.window_log).is_some_and(|w| fits(mem, w, raw_size, true))
            {
                out.push(Route::Delta(d, path.to_path_buf()));
            }
        }
        if let Some(z) = t.zst.as_ref().filter(|z| usable(&z.url, z.size, &z.sha256))
            && window_cap(z.window_log).is_some_and(|w| fits(mem, w, raw_size, false))
        {
            out.push(Route::Zst(z));
        }
    }
    out.push(Route::Raw);
    out
}

fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// sha256 of a file, remembered by path, size and modification time.
pub(crate) fn sha256_file_cached(path: &Path) -> io::Result<String> {
    type Key = (u64, Option<std::time::SystemTime>);
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (Key, String)>>> = OnceLock::new();
    let meta = std::fs::metadata(path)?;
    let key = (meta.len(), meta.modified().ok());
    let cache = CACHE.get_or_init(Default::default);
    if let Some((k, sum)) = cache.lock().ok().and_then(|c| c.get(path).cloned())
        && k == key
    {
        return Ok(sum);
    }
    let mut file = std::fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
    }
    let sum = hex_lower(&digest.finalize());
    if let Ok(mut c) = cache.lock() {
        c.insert(path.to_path_buf(), (key, sum.clone()));
    }
    Ok(sum)
}

/// Bytes moved and the size of the file on the wire, shared with the UI.
#[derive(Clone, Default)]
pub(crate) struct Progress {
    pub got: Arc<AtomicU64>,
    pub total: Arc<AtomicU64>,
}

/// How a download went: the route taken and the routes that failed before it.
#[derive(Debug, Default)]
pub(crate) struct Outcome {
    pub route: &'static str,
    pub wire_size: u64,
    pub failed: Vec<String>,
}

/// Downloads `url` into `part`, resuming what is already there, and checks size and sha256.
/// A part that turns out wrong is deleted; one cut off by the network is kept for the next try.
pub(crate) async fn fetch(
    client: &reqwest::Client,
    url: &str,
    part: &Path,
    size: u64,
    sha256: &str,
    got: &AtomicU64,
) -> Result<(), String> {
    use reqwest::header::{CONTENT_RANGE, IF_RANGE, RANGE};
    for attempt in 0..2 {
        let mut have = std::fs::metadata(part).map(|m| m.len()).unwrap_or(0);
        if size > 0 && have > size {
            std::fs::remove_file(part).ok();
            have = 0;
        }
        let mut digest = Sha256::new();
        if have > 0 {
            let mut f = std::fs::File::open(part).map_err(|e| e.to_string())?;
            let mut buf = vec![0u8; 1 << 20];
            let mut left = have;
            while left > 0 {
                let n = f
                    .read(&mut buf[..left.min(1 << 20) as usize])
                    .map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                digest.update(&buf[..n]);
                left -= n as u64;
            }
        }
        got.store(have, Ordering::Relaxed);
        let resumed = have > 0;
        if !(size > 0 && have == size) {
            let mut req = client.get(url);
            let resuming = have > 0 && !sha256.is_empty();
            if resuming {
                req = req
                    .header(RANGE, format!("bytes={have}-"))
                    .header(IF_RANGE, format!("\"{sha256}\""));
            }
            let mut resp = req
                .send()
                .await
                .map_err(|e| format!("request failed: {}", describe(&e)))?;
            let status = resp.status().as_u16();
            let append = match status {
                206 if resuming => {
                    let range = resp
                        .headers()
                        .get(CONTENT_RANGE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if !content_range_ok(range, have, size) {
                        std::fs::remove_file(part).ok();
                        continue;
                    }
                    true
                }
                200 => false,
                416 if resuming => {
                    std::fs::remove_file(part).ok();
                    continue;
                }
                _ => return Err(format!("HTTP {status}")),
            };
            if !append {
                have = 0;
                digest = Sha256::new();
                got.store(0, Ordering::Relaxed);
            }
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .append(append)
                .truncate(!append)
                .open(part)
                .map_err(|e| e.to_string())?;
            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(|e| format!("download interrupted: {}", describe(&e)))?
            {
                have += chunk.len() as u64;
                if size > 0 && have > size {
                    drop(file);
                    std::fs::remove_file(part).ok();
                    return Err("the server sent more than the file's size".into());
                }
                digest.update(&chunk);
                file.write_all(&chunk).map_err(|e| e.to_string())?;
                got.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
            file.flush().map_err(|e| e.to_string())?;
        }
        if size > 0 && have < size {
            return Err(format!("download interrupted at {have} of {size} bytes"));
        }
        let sum = hex_lower(&digest.finalize());
        if (size > 0 && have != size) || (!sha256.is_empty() && !sum.eq_ignore_ascii_case(sha256)) {
            std::fs::remove_file(part).ok();
            if resumed && attempt == 0 {
                continue;
            }
            return Err("the download didn't match its checksum — try again".into());
        }
        return Ok(());
    }
    Err("the server would not resume the download".into())
}

/// Whether a 206's `Content-Range` continues at `from` and ends the file of `size` bytes.
fn content_range_ok(header: &str, from: u64, size: u64) -> bool {
    let Some(rest) = header.trim().strip_prefix("bytes ") else {
        return false;
    };
    let Some((range, total)) = rest.split_once('/') else {
        return false;
    };
    let Some((start, end)) = range.split_once('-') else {
        return false;
    };
    let (Ok(start), Ok(end)) = (start.parse::<u64>(), end.parse::<u64>()) else {
        return false;
    };
    let total_ok = total == "*" || total.parse::<u64>().is_ok_and(|t| size == 0 || t == size);
    start == from && (size == 0 || end + 1 == size) && total_ok
}

/// A writer that counts, hashes and refuses to go past `limit` bytes.
struct Checked<W> {
    inner: W,
    digest: Sha256,
    count: u64,
    limit: u64,
}

impl<W: Write> Write for Checked<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.count + buf.len() as u64 > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "decoded file is larger than the published one",
            ));
        }
        let n = self.inner.write(buf)?;
        self.digest.update(&buf[..n]);
        self.count += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Decodes the zstd file `wire` (against `base` for a delta) into `out`, which must come to
/// `size` bytes hashing to `sha256`; the decoder refuses frames whose window exceeds `window_log`.
pub(crate) fn decode_checked(
    wire: &Path,
    base: Option<&Path>,
    out: &Path,
    size: u64,
    sha256: &str,
    window_log: u32,
) -> Result<(), String> {
    let window = window_cap(window_log).ok_or("the copy asks for too large a window")?;
    let result = (|| -> io::Result<(u64, String)> {
        let reader = io::BufReader::with_capacity(1 << 20, std::fs::File::open(wire)?);
        let base_map = match base {
            // SAFETY: an installed APK is replaced by a new file, never rewritten in place.
            Some(p) => Some(unsafe { memmap2::Mmap::map(&std::fs::File::open(p)?)? }),
            None => None,
        };
        let mut decoder = match base_map.as_deref() {
            Some(prefix) => zstd::stream::read::Decoder::with_ref_prefix(reader, prefix)?,
            None => zstd::stream::read::Decoder::with_buffer(reader)?,
        };
        decoder.window_log_max(window)?;
        let file = std::fs::File::create(out)?;
        let mut writer = Checked {
            inner: io::BufWriter::with_capacity(1 << 20, file),
            digest: Sha256::new(),
            count: 0,
            limit: size,
        };
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = decoder.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
        }
        writer.flush()?;
        Ok((writer.count, hex_lower(&writer.digest.finalize())))
    })();
    match result {
        Ok((count, sum)) if count == size && sum.eq_ignore_ascii_case(sha256) => Ok(()),
        Ok((count, _)) => {
            std::fs::remove_file(out).ok();
            Err(format!(
                "decoded file does not match the published one ({count} bytes)"
            ))
        }
        Err(e) => {
            std::fs::remove_file(out).ok();
            Err(format!("decoding failed: {e}"))
        }
    }
}

/// What to download: the published file and its copies.
pub(crate) struct Target<'a> {
    pub store: &'a str,
    pub slug: &'a str,
    /// Path of the plain file on the store; `None` is `/{slug}/app.apk`.
    pub url: Option<&'a str>,
    pub size: u64,
    pub sha256: &'a str,
    pub transfer: Option<&'a Transfer>,
    /// The installed build's versionCode and `base.apk`, when there is one.
    pub installed: Option<(i64, PathBuf)>,
}

fn short(sha: &str) -> &str {
    let n = sha.len().min(16);
    if sha.is_char_boundary(n) {
        &sha[..n]
    } else {
        "x"
    }
}

/// File names in `dir` for one download, keyed by what they hold so a resumed part never mixes builds.
fn names(dir: &Path, slug: &str, kind: &str, sha: &str) -> PathBuf {
    dir.join(format!("{slug}.{kind}-{}.part", short(sha)))
}

/// Removes this slug's part files that are not in `keep`.
fn sweep(dir: &Path, slug: &str, keep: &[PathBuf]) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let prefix = format!("{slug}.");
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        let ours =
            name.starts_with(&prefix) && (name.ends_with(".part") || name.ends_with(".decoding"));
        let rest = &name[prefix.len().min(name.len())..];
        let kind_ok = ["full-", "zst-", "delta-", "apk.decoding", "apk.part"]
            .iter()
            .any(|k| rest.starts_with(k));
        if ours && kind_ok && !keep.iter().any(|k| k.as_path() == e.path()) {
            std::fs::remove_file(e.path()).ok();
        }
    }
}

/// Downloads the published APK of `target` to `dest` by the cheapest route that works, verified
/// against the published sha256; each failed route falls through to the next, the last being
/// the plain file.
pub(crate) async fn download(
    client: &reqwest::Client,
    target: &Target<'_>,
    dest: &Path,
    progress: &Progress,
) -> Result<Outcome, String> {
    let dir = dest.parent().ok_or("no download folder")?;
    let base_sha = match (&target.installed, target.transfer) {
        (Some((code, path)), Some(t)) if t.delta_for_code(*code).is_some() => {
            match sha256_file_cached(path) {
                Ok(sum) => Some((path.as_path(), sum)),
                Err(e) => {
                    log::warn!(
                        "appstore: cannot read the installed {}: {e}",
                        path.display()
                    );
                    None
                }
            }
        }
        _ => None,
    };
    let mem = Memory::read();
    let routes = plan(
        target.transfer,
        base_sha.as_ref().map(|(p, s)| (*p, s.as_str())),
        target.size,
        target.sha256,
        mem,
    );
    let wire_part = |route: &Route| match route {
        Route::Delta(d, _) => names(
            dir,
            target.slug,
            &format!("delta-{}", d.from_version_code),
            &d.sha256,
        ),
        Route::Zst(z) => names(dir, target.slug, "zst", &z.sha256),
        Route::Raw => names(dir, target.slug, "full", target.sha256),
    };
    let decoding = dir.join(format!("{}.apk.decoding", target.slug));
    let keep: Vec<PathBuf> = routes.iter().map(wire_part).collect();
    sweep(dir, target.slug, &keep);
    let mut outcome = Outcome::default();
    for route in &routes {
        let part = wire_part(route);
        let (url, wire_size, wire_sha) = match route {
            Route::Delta(d, _) => (d.url.as_str(), d.size, d.sha256.as_str()),
            Route::Zst(z) => (z.url.as_str(), z.size, z.sha256.as_str()),
            Route::Raw => ("", target.size, target.sha256),
        };
        let url = if matches!(route, Route::Raw) {
            match target.url.filter(|u| u.starts_with('/')) {
                Some(path) => format!("{}{path}", target.store),
                None => format!("{}/{}/app.apk", target.store, target.slug),
            }
        } else if url.starts_with('/') {
            format!("{}{url}", target.store)
        } else {
            outcome.failed.push(format!("{}: bad url", route.name()));
            continue;
        };
        progress.total.store(wire_size, Ordering::Relaxed);
        let result = match fetch(client, &url, &part, wire_size, wire_sha, &progress.got).await {
            Err(e) => Err(e),
            Ok(()) => match route {
                Route::Raw => std::fs::rename(&part, dest).map_err(|e| e.to_string()),
                Route::Zst(z) => decode_checked(
                    &part,
                    None,
                    &decoding,
                    target.size,
                    target.sha256,
                    z.window_log,
                )
                .and_then(|()| std::fs::rename(&decoding, dest).map_err(|e| e.to_string())),
                Route::Delta(d, base) => decode_checked(
                    &part,
                    Some(base),
                    &decoding,
                    target.size,
                    target.sha256,
                    d.window_log,
                )
                .and_then(|()| std::fs::rename(&decoding, dest).map_err(|e| e.to_string())),
            },
        };
        match result {
            Ok(()) => {
                outcome.route = route.name();
                outcome.wire_size = wire_size;
                sweep(dir, target.slug, &[]);
                return Ok(outcome);
            }
            Err(e) => {
                log::warn!("appstore: {} {} failed: {e}", target.slug, route.name());
                if !matches!(route, Route::Raw)
                    && part.exists()
                    && std::fs::metadata(&part).is_ok_and(|m| m.len() == wire_size)
                {
                    // Drops a complete copy that failed to decode.
                    std::fs::remove_file(&part).ok();
                }
                std::fs::remove_file(&decoding).ok();
                if matches!(route, Route::Raw) {
                    return Err(e);
                }
                outcome.failed.push(format!("{}: {e}", route.name()));
            }
        }
    }
    Err("no route to download".into())
}

/// reqwest's top-level message is only "error sending request for url (…)"; the
/// actual failure — DNS, TLS, refused connection — is in the source chain, so
/// report the whole chain or a device log says nothing useful.
pub(crate) fn describe(err: &reqwest::Error) -> String {
    let mut out = err.to_string();
    let mut src: Option<&dyn std::error::Error> = std::error::Error::source(err);
    while let Some(e) = src {
        out.push_str(&format!(" <- {e}"));
        src = e.source();
    }
    if err.is_connect() {
        out.push_str(" [connect]");
    }
    if err.is_timeout() {
        out.push_str(" [timeout]");
    }
    out
}

#[cfg(test)]
mod tests;
