//! The store UI. Android-only: it drives PackageInstaller through `HostExt`.

use crate::catalog::{AppEntry, Installed, Offer, is_beta};
use crate::transfer::{self, Progress, describe};
use crate::{frost, icons, job::Job, theme};

use egui_mobile::egui;
use egui_mobile::{CreateContext, EguiApp, Host, HostExt, app};
use serde::Deserialize;
use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const OWN_PACKAGE: &str = "com.kingsofalchemy.appstore";

// ---- wire types (appstore /api/apps/{slug}/changelog) ----

#[derive(Clone, Debug, Default, Deserialize)]
struct Release {
    #[serde(default)]
    version_name: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    published_at: i64,
}

#[derive(Clone, Debug, serde::Serialize, Deserialize)]
struct Config {
    server_url: String,
    api_key: String,
    /// Catalog layout: 0 = full-width cards, otherwise tile columns.
    #[serde(default = "default_columns")]
    columns: u8,
    #[serde(default="enabled")]
    background_updates:bool,
    /// Slugs of the apps that take beta updates.
    #[serde(default)]
    betas: BTreeSet<String>,
    #[serde(default="default_theme")]
    theme: egui_mobile_theme::ThemeConfig,
}
fn enabled()->bool{true}
fn default_theme() -> egui_mobile_theme::ThemeConfig {
    let mut theme = egui_mobile_theme::ThemeConfig::default();
    theme.select_preset("galactic");
    theme
}

fn default_columns() -> u8 {
    3
}

impl Default for Config {
    fn default() -> Self {
        Self { server_url: "https://appstore.shadowbroker.app".into(), api_key: String::new(), columns: default_columns(),background_updates:true,betas:BTreeSet::new(),theme:default_theme() }
    }
}

// ---- HTTP ----

/// Trim, drop a trailing slash, and default to http:// when no scheme is given.
fn normalize_url(raw: &str) -> String {
    let s = raw.trim().trim_end_matches('/');
    if s.starts_with("http://") || s.starts_with("https://") {
        s.to_string()
    } else {
        format!("http://{s}")
    }
}

/// rustls + bundled webpki roots (ring provider): https with no Android trust-store JNI.
#[cfg(feature = "tls")]
fn client_builder() -> reqwest::ClientBuilder {
    use std::sync::Once;
    static INIT: Once = Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    reqwest::Client::builder().use_preconfigured_tls(config)
}

#[cfg(not(feature = "tls"))]
fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
}

/// API key as both header spellings plus a JSON Accept, so an expired credential
/// surfaces as a 401 instead of a login-page redirect.
fn build_client(api_key: &str) -> Result<reqwest::Client, String> {
    use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue};
    let mut headers = HeaderMap::new();
    headers.insert(ACCEPT, HeaderValue::from_static("application/json, */*"));
    let key = api_key.trim();
    if !key.is_empty() {
        if let Ok(mut v) = HeaderValue::from_str(key) {
            v.set_sensitive(true);
            headers.insert("x-api-key", v);
        }
        if let Ok(mut v) = HeaderValue::from_str(&format!("Bearer {key}")) {
            v.set_sensitive(true);
            headers.insert(AUTHORIZATION, v);
        }
    }
    client_builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())
}

/// Icon bytes per app, fetched once alongside the catalog.
async fn fetch_icons(client: &reqwest::Client, base: &str, apps: &[AppEntry]) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for app in apps.iter().filter(|a| a.has_icon) {
        // Version the URL so a publish busts any cached copy — including a cached
        // 404 from before the icon existed.
        let v = app.latest.as_ref().map(|m| m.published_at).unwrap_or(0);
        let Ok(resp) = client.get(format!("{base}/{}/icon.png?v={v}", app.slug)).send().await else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        if let Ok(bytes) = resp.bytes().await {
            out.push((app.slug.clone(), bytes.to_vec()));
        }
    }
    out
}

async fn fetch_changelog(
    client: &reqwest::Client,
    base: &str,
    slug: &str,
) -> Result<Vec<Release>, String> {
    let resp = client
        .get(format!("{base}/api/apps/{slug}/changelog"))
        .send()
        .await
        .map_err(|e| format!("request failed: {}", describe(&e)))?;
    let body: serde_json::Value = resp.json().await.map_err(|e| format!("bad response: {}", describe(&e)))?;
    serde_json::from_value(body["releases"].clone()).map_err(|e| e.to_string())
}

async fn fetch_apps(client: &reqwest::Client, base: &str) -> Result<Vec<AppEntry>, String> {
    let resp = client
        .get(format!("{base}/api/apps"))
        .send()
        .await
        .map_err(|e| format!("request failed: {}", describe(&e)))?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.map_err(|e| format!("bad response: {}", describe(&e)))?;
    if !status.is_success() {
        let err = body["error"].as_str().unwrap_or("(no detail)");
        return Err(format!("HTTP {}: {err}", status.as_u16()));
    }
    serde_json::from_value(body["apps"].clone()).map_err(|e| e.to_string())
}

// ---- background jobs ----

fn block_on<T>(f: impl std::future::Future<Output = T>) -> Result<T, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
        .map(|rt| rt.block_on(f))
}

// ---- the app ----

/// Unix seconds to `Y-m-d` (days-from-epoch civil conversion).
fn fmt_date(secs: i64) -> String {
    let z = secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

fn fmt_size(n: u64) -> String {
    if n >= 1 << 20 {
        format!("{:.1} MB", n as f64 / (1 << 20) as f64)
    } else {
        format!("{} KB", n >> 10)
    }
}

type Catalog = (Vec<AppEntry>, Vec<(String, Vec<u8>)>, bool);

struct StoreApp {
    is_admin: bool,
    access_open: bool,
    access: crate::access::AccessUi,
    access_job: Job<Result<serde_json::Value,String>>,
    join_job: Job<Result<(String,String),String>>,
    invite_input: String,
    device_name: String,
    requested_package: Option<String>,
    cfg: Config,
    cfg_loaded: bool,
    settings_open: bool,
    apps: Vec<AppEntry>,
    icons: std::collections::HashMap<String, egui::TextureHandle>,
    pending_icons: Vec<(String, Vec<u8>)>,
    changelogs: std::collections::HashMap<String, Vec<Release>>,
    changelog_job: Job<Result<(String, Vec<Release>), String>>,
    expanded: Option<String>,
    installed: std::collections::HashMap<String, Installed>,
    refresh: Job<Result<Catalog, String>>,
    download: Job<Result<(String, PathBuf, transfer::Outcome), String>>,
    downloading: Option<(String, Installed)>,
    progress: Progress,
    // After an install is handed to PackageInstaller, re-read versionCodes for a while.
    watch_until: Option<Instant>,
    last_scan: Instant,
    status: String,
    status_err: bool,
    /// Slugs still waiting in an "update all" run.
    queue: VecDeque<String>,
    queue_total: usize,
    queue_failed: usize,
    /// Slug whose detail sheet is open.
    detail: Option<String>,
    /// Package and version being installed, when a version change can confirm a missing callback.
    installing: Option<(String, Installed, i64)>,
}

impl StoreApp {
    fn new(_cc: &CreateContext) -> Self {
        StoreApp {
            is_admin:false,access_open:false,access:Default::default(),access_job:Job::idle(),join_job:Job::idle(),
            invite_input:String::new(),device_name:"My phone".into(),requested_package:None,
            cfg: Config::default(),
            cfg_loaded: false,
            settings_open: false,
            apps: vec![],
            icons: Default::default(),
            pending_icons: vec![],
            changelogs: Default::default(),
            changelog_job: Job::idle(),
            expanded: None,
            installed: Default::default(),
            refresh: Job::idle(),
            download: Job::idle(),
            downloading: None,
            progress: Progress::default(),
            watch_until: None,
            last_scan: Instant::now(),
            status: String::new(),
            status_err: false,
            queue: VecDeque::new(),
            queue_total: 0,
            queue_failed: 0,
            detail: None,
            installing: None,
        }
    }

    fn config_path(host: &Host) -> Option<PathBuf> {
        let dir = host.documents_dir()?;
        Some(PathBuf::from(dir).join("appstore").join("config.json"))
    }

    fn load_config(&mut self, host: &Host) {
        self.cfg_loaded = true;
        if let Some(path) = Self::config_path(host)
            && let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(cfg) = serde_json::from_str::<Config>(&text)
        {
            self.cfg = cfg;
        }
        if self.cfg.server_url.is_empty() {
            self.settings_open = true;
        }
        self.save_config(host);
    }

    fn save_config(&mut self, host: &Host) {
        let Some(path) = Self::config_path(host) else { return };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        if let Ok(text) = serde_json::to_string_pretty(&self.cfg) {
            let temporary=path.with_extension("json.tmp");
            if let Err(e) = std::fs::write(&temporary, text).and_then(|_|std::fs::rename(&temporary,&path)) {
                self.set_status(format!("config not saved: {e}"), true);
            }
        }
        host.configure_store_updates();
    }

    fn set_status(&mut self, s: impl Into<String>, err: bool) {
        self.status = s.into();
        self.status_err = err;
        log::info!("appstore: {}", self.status);
    }

    fn do_refresh(&mut self, ctx: egui::Context) {
        if self.cfg.server_url.trim().is_empty() {
            self.set_status("set the server URL in settings", true);
            return;
        }
        let base = normalize_url(&self.cfg.server_url);
        let key = self.cfg.api_key.clone();
        let started = self.refresh.start(ctx, move || {
            let client = build_client(&key)?;
            block_on(async move {
                let apps = fetch_apps(&client, &base).await?;
                let icons = fetch_icons(&client, &base, &apps).await;
                let who:serde_json::Value=client.get(format!("{base}/api/whoami")).send().await.map_err(|e|describe(&e))?.json().await.map_err(|e|describe(&e))?;
                Ok((apps, icons,who["is_admin"].as_bool().unwrap_or(false)))
            })?
        });
        if started {
            self.set_status("refreshing…", false);
        }
    }

    /// The build of `entry` this phone would install.
    fn offer<'a>(&self, entry: &'a AppEntry) -> Option<Offer<'a>> {
        entry.offer(self.cfg.betas.contains(&entry.slug))
    }

    fn has_update(&self, entry: &AppEntry) -> bool {
        let Some(offer) = self.offer(entry) else { return false };
        self.installed.get(&entry.package).is_some_and(|i| i.is_updated_by(offer.meta))
    }

    fn is_downloading(&self, slug: &str) -> bool {
        self.downloading.as_ref().is_some_and(|(s, _)| s == slug)
    }

    /// Apps whose offered build is newer than what is installed.
    fn pending_updates(&self) -> Vec<&AppEntry> {
        self.apps.iter().filter(|a| self.has_update(a)).collect()
    }

    fn report_updates(&mut self) {
        let n = self.apps.len();
        let text = match self.pending_updates().len() {
            0 => format!("{n} apps · everything is up to date"),
            1 => format!("{n} apps · 1 update available"),
            k => format!("{n} apps · {k} updates available"),
        };
        self.set_status(text, false);
    }

    fn queue_active(&self) -> bool {
        self.queue_total > 0
    }

    /// Queue every pending update, this app last since installing it restarts the process.
    fn start_update_all(&mut self, ctx: egui::Context, host: &Host) {
        let mut slugs: Vec<(bool, String)> = self
            .pending_updates()
            .into_iter()
            .map(|a| (a.package == OWN_PACKAGE, a.slug.clone()))
            .collect();
        slugs.sort_by_key(|(own, _)| *own);
        self.queue = slugs.into_iter().map(|(_, slug)| slug).collect();
        self.queue_total = self.queue.len();
        self.queue_failed = 0;
        self.advance_queue(ctx, host);
    }

    fn stop_update_all(&mut self) {
        self.queue.clear();
        self.queue_total = 0;
        self.set_status("update all stopped", false);
    }

    /// Start the next queued update once the previous download and install have settled.
    fn advance_queue(&mut self, ctx: egui::Context, host: &Host) {
        if !self.queue_active() || self.download.busy() || self.watch_until.is_some() {
            return;
        }
        while let Some(slug) = self.queue.pop_front() {
            let Some(entry) = self.apps.iter().find(|a| a.slug == slug).cloned() else { continue };
            if !self.has_update(&entry) {
                continue;
            }
            self.start_download(ctx, host, &entry);
            let n = self.queue_total - self.queue.len();
            self.set_status(format!("updating {n}/{} · {}", self.queue_total, entry.name), false);
            return;
        }
        let (total, failed) = (self.queue_total, self.queue_failed);
        self.queue_total = 0;
        if failed == 0 {
            self.set_status(format!("updated {total} app{}", if total == 1 { "" } else { "s" }), false);
        } else {
            self.set_status(format!("{failed} of {total} updates did not install"), true);
        }
    }

    /// A failed step of an "update all" run.
    fn note_queue_failure(&mut self) {
        if self.queue_active() {
            self.queue_failed += 1;
        }
    }

    fn scan_installed(&mut self, host: &Host) {
        self.installed.clear();
        for app in &self.apps {
            if app.package.is_empty() {
                continue;
            }
            if let Some(code) = host.installed_version_code(&app.package) {
                let name = host.installed_version_name(&app.package).unwrap_or_default();
                self.installed.insert(app.package.clone(), Installed { code, name });
            }
        }
        self.last_scan = Instant::now();
    }

    fn start_download(&mut self, ctx: egui::Context, host: &Host, entry: &AppEntry) {
        let Some(offer) = self.offer(entry) else { return };
        let (meta, transfer) = (offer.meta.clone(), offer.transfer.cloned());
        let url = offer.url.map(str::to_owned);
        let Some(docs) = host.documents_dir() else {
            self.set_status("no app storage available", true);
            return;
        };
        let dir = PathBuf::from(docs).join("appstore");
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.set_status(format!("storage: {e}"), true);
            return;
        }
        let dest = dir.join(format!("{}.apk", entry.slug));
        let base = normalize_url(&self.cfg.server_url);
        let key = self.cfg.api_key.clone();
        let slug = entry.slug.clone();
        let installed = self
            .installed
            .get(&entry.package)
            .map(|i| i.code)
            .zip(host.installed_apk_path(&entry.package).map(PathBuf::from));
        self.progress.got.store(0, Ordering::Relaxed);
        self.progress.total.store(meta.size, Ordering::Relaxed);
        let progress = self.progress.clone();
        let target = Installed { code: i64::try_from(meta.version_code).unwrap_or(i64::MAX), name: meta.version_name.clone() };
        let started = self.download.start(ctx, move || {
            let client = build_client(&key)?;
            let target = transfer::Target {
                store: &base,
                slug: &slug,
                url: url.as_deref(),
                size: meta.size,
                sha256: &meta.sha256,
                transfer: transfer.as_ref(),
                installed,
            };
            let outcome = block_on(transfer::download(&client, &target, &dest, &progress))??;
            Ok((slug, dest, outcome))
        });
        if started {
            self.downloading = Some((entry.slug.clone(), target));
            self.set_status(format!("downloading {}…", entry.name), false);
        } else {
            self.set_status("another download is still running", true);
        }
    }

    fn poll_jobs(&mut self, ctx: &egui::Context, host: &Host) {
        if let Some(result) = self.refresh.poll() {
            match result {
                Ok((apps, icons,is_admin)) => {
                    self.is_admin=is_admin;
                    if !is_admin{self.access_open=false;self.access=Default::default();}
                    self.apps = apps;
                    if let Some(package)=self.requested_package.take() {
                        self.detail=self.apps.iter().find(|a|a.package==package).map(|a|a.slug.clone());
                    }
                    self.pending_icons = icons;
                    self.scan_installed(host);
                    self.report_updates();
                }
                Err(e) => self.set_status(e, true),
            }
        }
        // Textures must be uploaded on the UI thread, so decode here rather than
        // in the fetch job.
        for (slug, bytes) in std::mem::take(&mut self.pending_icons) {
            if let Ok(img) = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png) {
                let rgba = img.into_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                let color = egui::ColorImage::from_rgba_unmultiplied(size, rgba.as_raw());
                let tex = ctx.load_texture(format!("icon:{slug}"), color, egui::TextureOptions::LINEAR);
                self.icons.insert(slug, tex);
            }
        }
        if let Some(result) = self.changelog_job.poll() {
            match result {
                Ok((slug, rels)) => {
                    self.changelogs.insert(slug, rels);
                }
                Err(e) => self.set_status(format!("changelog: {e}"), true),
            }
        }
        if let Some(result) = self.download.poll() {
            let target = self.downloading.take();
            match result {
                Ok((slug, path, outcome)) => {
                    log::info!(
                        "appstore: {slug} came as {} ({} bytes){}",
                        outcome.route,
                        outcome.wire_size,
                        if outcome.failed.is_empty() { String::new() } else { format!(" after {:?}", outcome.failed) }
                    );
                    self.installing = target.and_then(|(_, target)| {
                        let app = self.apps.iter().find(|app| app.slug == slug)?;
                        let now = self.installed.get(&app.package);
                        let before = now.map_or(0, |now| now.code);
                        now.is_none_or(|now| *now != target).then(|| (app.package.clone(), target, before))
                    });
                    if !self.queue_active() {
                        self.set_status(format!("handing to the installer… ({} {})", outcome.route, fmt_size(outcome.wire_size)), false);
                    }
                    host.self_update(path.to_string_lossy());
                    let wait = if self.queue_active() { 180 } else { 60 };
                    self.watch_until = Some(Instant::now() + Duration::from_secs(wait));
                }
                Err(e) => {
                    self.note_queue_failure();
                    self.set_status(e, true);
                }
            }
        }
        // While an install dialog may be in flight, poll versionCodes so the row flips
        // to "up to date" once the system finishes — and read the installer's own verdict, so a
        // refusal says why instead of looking like the download simply did nothing.
        if self.watch_until.is_some() {
            match host.take_install_status() {
                0 => {}
                1 => {
                    self.watch_until = None;
                    self.installing = None;
                    self.scan_installed(host);
                    self.set_status("installed", false);
                }
                _ => {
                    self.watch_until = None;
                    self.installing = None;
                    self.note_queue_failure();
                    let why = host.install_message();
                    self.set_status(
                        if why.is_empty() {
                            "Could not start the Android installer.".to_string()
                        } else {
                            format!("install failed — {why}")
                        },
                        true,
                    );
                }
            }
        }
        if let Some(until) = self.watch_until {
            if Instant::now() > until {
                self.watch_until = None;
                self.scan_installed(host);
                let updated = self.installing.take().is_some_and(|(package, target, before)| {
                    self.installed.get(&package).is_some_and(|now| now.confirms(&target, before))
                });
                if updated {
                    self.set_status("installed", false);
                } else {
                    self.note_queue_failure();
                    self.set_status("No confirmation from Android. Check the installer or try again.", true);
                }
            } else if self.last_scan.elapsed() > Duration::from_secs(2) {
                self.scan_installed(host);
            }
        }
        self.advance_queue(ctx.clone(), host);
    }

    fn show_settings(&mut self, ui: &mut egui::Ui, host: &Host) {
        ui.collapsing("Theme presets", |ui| {
            if egui_mobile_theme::editor(ui, &mut self.cfg.theme, egui_mobile_theme::Density::Touch) {
                self.cfg.theme.apply(ui.ctx(), egui_mobile_theme::Density::Touch);
                self.save_config(host);
            }
        });
        ui.separator();
        ui.label("Store address");
        if ui.add(
            egui::TextEdit::singleline(&mut self.cfg.server_url)
                .hint_text("https://appstore.shadowbroker.app")
                .desired_width(f32::INFINITY),
        ).changed(){self.cfg.api_key.clear();self.apps.clear();self.is_admin=false;}
        ui.collapsing("Advanced · API key",|ui|{
            ui.add(egui::TextEdit::singleline(&mut self.cfg.api_key).password(true).desired_width(f32::INFINITY));
        });
        ui.add_space(4.0);
        if ui.button("Save & connect").clicked() {
            match crate::access::server_url(&self.cfg.server_url){
                Ok(url)=>{self.cfg.server_url=url;self.save_config(host);self.settings_open=false;self.do_refresh(ui.ctx().clone());}
                Err(e)=>self.set_status(e,true),
            }
        }
        ui.separator();ui.label("Join with invite");
        ui.add(egui::TextEdit::singleline(&mut self.invite_input).hint_text("Paste an invite link or code").password(true).desired_width(f32::INFINITY));
        ui.add(egui::TextEdit::singleline(&mut self.device_name).hint_text("Device name").desired_width(f32::INFINITY));
        if ui.button("Join").clicked(){self.join(ui.ctx().clone());}
        if !self.cfg.api_key.is_empty() && ui.button("Browse public apps").clicked(){
            self.cfg.api_key.clear();self.apps.clear();self.is_admin=false;self.save_config(host);self.do_refresh(ui.ctx().clone());
        }
        ui.separator();
        if ui.checkbox(&mut self.cfg.background_updates,"Check for updates in the background").changed(){self.save_config(host);}
        if ui.button("Enable update notifications").clicked(){host.request_notification_permission();}
    }

    fn join(&mut self,ctx:egui::Context){
        let (base,code)=match crate::access::invitation(&self.invite_input,&self.cfg.server_url){Ok(v)=>v,Err(e)=>{self.set_status(e,true);return;}};
        let device=self.device_name.clone();
        // Add another group to this device only for the same validated store origin.
        let key=if base==normalize_url(&self.cfg.server_url){self.cfg.api_key.clone()}else{String::new()};
        self.join_job.start(ctx,move||{
            // Existing credentials never follow an invitation to another store.
            let client=build_client(&key)?;
            block_on(async move{
                let response=client.post(format!("{base}/api/enroll")).json(&serde_json::json!({"code":code,"device_name":device})).send().await.map_err(|e|describe(&e))?;
                let status=response.status();
                let body:serde_json::Value=response.json().await.map_err(|e|describe(&e))?;
                if !status.is_success(){return Err(body["error"].as_str().unwrap_or("Invite expired, revoked, or already used").into());}
                let key=body["api_key"].as_str().filter(|k|!k.is_empty()).ok_or("Store returned no access credential")?.to_owned();
                Ok((base,key))
            })?
        });
        self.set_status("Joining…",false);
    }

    fn load_access(&mut self,ctx:egui::Context,command:Option<crate::access::Command>){
        let base=normalize_url(&self.cfg.server_url);let key=self.cfg.api_key.clone();
        self.access_job.start(ctx,move||{
            let client=build_client(&key)?;
            block_on(async move{
                let request=match command {Some(command)=>client.post(format!("{base}{}",command.path)).json(&command.body),None=>client.get(format!("{base}/api/access"))};
                let response=request.send().await.map_err(|e|describe(&e))?;let status=response.status();
                let body:serde_json::Value=response.json().await.map_err(|e|describe(&e))?;
                if !status.is_success(){return Err(body["error"].as_str().unwrap_or("Could not save access").into());}
                Ok(body)
            })?
        });
    }

    fn poll_access(&mut self,ctx:&egui::Context,host:&Host){
        if let Some(result)=self.join_job.poll(){match result{
            Ok((base,key))=>{self.cfg.server_url=base;self.cfg.api_key=key;self.apps.clear();self.icons.clear();self.invite_input.clear();self.is_admin=false;self.save_config(host);self.settings_open=false;self.do_refresh(ctx.clone());}
            Err(e)=>self.set_status(e,true),
        }}
        if let Some(result)=self.access_job.poll(){match result{
            Ok(body)=>{
                if let Some(code)=body["code"].as_str(){self.access.invite_link=format!("{}/join#{code}",normalize_url(&self.cfg.server_url));}
                if body.get("groups").is_some(){match serde_json::from_value(body){Ok(snapshot)=>self.access.snapshot=snapshot,Err(e)=>self.set_status(format!("Could not read access: {e}"),true)}}
                else{self.load_access(ctx.clone(),None);self.do_refresh(ctx.clone());self.set_status("Access saved",false);}
            }
            Err(e)=>self.set_status(e,true),
        }}
        // Keep the originating store stable until outstanding work has settled.
        if self.refresh.busy() || self.join_job.busy() || self.access_job.busy() || self.download.busy() || self.queue_active() || self.watch_until.is_some(){return;}
        if let Some(request)=host.take_store_request().and_then(|s|serde_json::from_str::<serde_json::Value>(&s).ok()){
            if let Some(package)=request["package"].as_str(){self.requested_package=Some(package.into());self.do_refresh(ctx.clone());}
            if let Some(server)=request["server"].as_str(){match crate::access::server_url(server){
                Ok(base)=>{
                    if let Some(code)=request["code"].as_str(){self.invite_input=format!("{base}/join#{code}");}
                    else if base!=self.cfg.server_url{self.cfg.server_url=base;self.cfg.api_key.clear();self.apps.clear();self.is_admin=false;}
                    self.settings_open=true;
                }
                Err(e)=>self.set_status(e,true),
            }}
        }
    }


    fn app_state(&self, entry: &AppEntry) -> AppState {
        let installed = self.installed.get(&entry.package);
        match (installed, self.offer(entry)) {
            (Some(i), Some(o)) if i.is_updated_by(o.meta) => AppState::Update,
            (Some(i), Some(o)) if i.is_past(o.meta) => AppState::Past,
            (Some(_), Some(_)) => AppState::Current,
            (Some(_), None) => AppState::Installed,
            (None, _) if entry.package.is_empty() => AppState::NoPackage,
            (None, _) => AppState::NotInstalled,
        }
    }

    /// The launcher icon, or a letter tile for apps whose APK carried none.
    fn paint_icon(&self, ui: &egui::Ui, entry: &AppEntry, rect: egui::Rect) {
        let radius = rect.width() * 0.22;
        match self.icons.get(&entry.slug) {
            Some(tex) => egui::Image::new(tex).corner_radius(radius).paint_at(ui, rect),
            None => {
                ui.painter().rect_filled(rect, radius, theme::rgba(58, 44, 120, 220));
                let letter = entry.name.chars().next().unwrap_or('?').to_uppercase().to_string();
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    letter,
                    egui::FontId::proportional(rect.width() * 0.45),
                    egui::Color32::WHITE,
                );
            }
        }
    }

    /// The icon; a tap opens the app when it is installed.
    fn show_icon(&self, ui: &mut egui::Ui, host: &Host, entry: &AppEntry, side: f32) {
        let opens = self.installed.contains_key(&entry.package) && entry.package != OWN_PACKAGE && !self.is_downloading(&entry.slug);
        let sense = if opens { egui::Sense::click() } else { egui::Sense::hover() };
        let (rect, resp) = ui.allocate_exact_size(egui::vec2(side, side), sense);
        self.paint_icon(ui, entry, rect);
        if !opens {
            return;
        }
        let width = if resp.is_pointer_button_down_on() { 3.0 } else { 1.5 };
        let color = egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Primary);
        ui.painter().rect_stroke(rect, side * 0.22, egui::Stroke::new(width, color), egui::StrokeKind::Inside);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, format!("Open {}", entry.name)));
        if resp.clicked() {
            host.open_app(&entry.package);
        }
    }

    /// Full app details: identity, state, release, install and changelog.
    fn show_app_body(&mut self, ui: &mut egui::Ui, host: &Host, entry: &AppEntry) {
        let state = self.app_state(entry);
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            self.show_icon(ui, host, entry, 84.0);
            ui.add_space(4.0);
            ui.vertical(|ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new(&entry.name).strong().size(18.0));
                    if entry.package == OWN_PACKAGE {
                        ui.label(egui::RichText::new("(this app)").small().color(egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Primary)));
                    }
                });
                if !entry.package.is_empty() {
                    ui.label(egui::RichText::new(&entry.package).monospace().small().color(ui.visuals().weak_text_color()));
                }
                let (text, color) = match state {
                    AppState::Update => ("update available", egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Accent)),
                    AppState::Current => ("up to date", egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Success)),
                    AppState::Past => ("newer than the published version", egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Info)),
                    AppState::Installed => ("installed", egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Success)),
                    AppState::NoPackage => ("no package name set", egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Danger)),
                    AppState::NotInstalled => ("not installed", ui.visuals().weak_text_color()),
                };
                ui.label(egui::RichText::new(format!("{} {text}", icons::DOT)).small().color(color));
            });
        });

        let offer = self.offer(entry);
        match offer {
            Some(Offer { meta: m, transfer, .. }) => {
                ui.add_space(6.0);
                let delta = self
                    .installed
                    .get(&entry.package)
                    .filter(|_| self.has_update(entry))
                    .and_then(|i| transfer?.delta_for_code(i.code))
                    .map(|d| format!(" · {} update", fmt_size(d.size)))
                    .unwrap_or_default();
                ui.label(
                    egui::RichText::new(format!("v{} · {}{delta} · {}", m.version_name, fmt_size(m.size), fmt_date(m.published_at)))
                        .small(),
                );
                if !m.notes.is_empty() {
                    ui.label(egui::RichText::new(&m.notes).color(egui::Color32::from_gray(185)));
                }
            }
            None => {
                ui.add_space(6.0);
                let text = if entry.beta_apk().is_some() { "not released yet" } else { "nothing published" };
                ui.label(egui::RichText::new(text).weak());
            }
        }
        self.beta_row(ui, host, entry);

        if !entry.notes.is_empty() {
            ui.label(egui::RichText::new(&entry.notes).small().color(ui.visuals().weak_text_color()));
        }

        ui.add_space(10.0);
        let this_downloading = self.is_downloading(&entry.slug);
        if this_downloading {
            let got = self.progress.got.load(Ordering::Relaxed);
            let total = self.progress.total.load(Ordering::Relaxed);
            let frac = if total > 0 { (got as f32 / total as f32).clamp(0.0, 1.0) } else { 0.0 };
            ui.add(
                egui::ProgressBar::new(frac)
                    .desired_width(ui.available_width())
                    .text(format!("{} / {}", fmt_size(got), fmt_size(total))),
            );
        } else if offer.is_some() {
            // Install left, changelog right.
            let open = self.expanded.as_deref() == Some(entry.slug.as_str());
            let gap = ui.spacing().item_spacing.x;
            let half = ((ui.available_width() - gap) / 2.0).max(80.0);
            ui.horizontal(|ui| {
                let label = match state {
                    AppState::Update => "Update",
                    AppState::NotInstalled | AppState::NoPackage => "Install",
                    _ => "Reinstall",
                };
                let text = egui::RichText::new(format!("{} {label}", icons::INSTALL)).size(16.0);
                let install = if state == AppState::Update {
                    theme::primary_button(ui, text)
                } else {
                    egui::Button::new(text)
                }
                .min_size(egui::vec2(half, 46.0));
                let can = state != AppState::Past && host.can_install_packages() && !self.download.busy()
                    && !self.queue_active() && self.watch_until.is_none();
                if ui.add_enabled(can, install).clicked() {
                    self.start_download(ctx.clone(), host, entry);
                }

                let toggle = egui::Button::new(egui::RichText::new(format!("{} Changelog", icons::CHANGELOG)).size(16.0))
                    .min_size(egui::vec2(half, 46.0))
                    .selected(open);
                if ui.add(toggle).clicked() {
                    self.expanded = if open { None } else { Some(entry.slug.clone()) };
                    if !open && !self.changelogs.contains_key(&entry.slug) {
                        self.fetch_changelog(ctx.clone(), entry.slug.clone());
                    }
                }
            });

            if open {
                ui.add_space(4.0);
                match self.changelogs.get(&entry.slug) {
                    Some(rels) if rels.is_empty() => {
                        ui.label(egui::RichText::new("no entries yet").weak().small());
                    }
                    Some(rels) => {
                        for r in rels {
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(format!("v{}  {}", r.version_name, fmt_date(r.published_at)))
                                    .strong()
                                    .small(),
                            );
                            if !r.notes.is_empty() {
                                ui.label(egui::RichText::new(&r.notes).small().color(egui::Color32::from_gray(175)));
                            }
                        }
                    }
                    None => {
                        ui.spinner();
                    }
                }
            }
        }
    }

    /// The app's beta switch; a change re-reads the store.
    fn beta_row(&mut self, ui: &mut egui::Ui, host: &Host, entry: &AppEntry) {
        let mut on = self.cfg.betas.contains(&entry.slug);
        let beta = entry.beta_apk().map(|b| b.meta.version_name.as_str());
        ui.add_space(6.0);
        let installed = self.installed.get(&entry.package).map(|i| i.name.clone()).filter(|name| is_beta(name));
        let idle = !self.download.busy() && !self.queue_active() && self.watch_until.is_none();
        if ui.add_enabled(idle, egui::Checkbox::new(&mut on, "Beta updates")).changed() {
            if on {
                self.cfg.betas.insert(entry.slug.clone());
            } else {
                self.cfg.betas.remove(&entry.slug);
            }
            self.save_config(host);
            self.report_updates();
            self.do_refresh(ui.ctx().clone());
        }
        let note = match (on, beta, installed) {
            (true, Some(beta), _) => format!("You get betas; {beta} is the latest."),
            (true, None, _) => "You get betas; none is out right now.".to_owned(),
            (false, None, None) => "No beta is out right now.".to_owned(),
            (false, _, Some(name)) => format!("{name} stays until the next release. To go back sooner, uninstall it, which clears its data."),
            (false, Some(beta), None) => format!("{beta} is out. It replaces the installed version and keeps its data."),
        };
        ui.label(egui::RichText::new(note).small().color(ui.visuals().weak_text_color()));
    }

    /// One full-width glass card per row.
    fn show_app_card(&mut self, ui: &mut egui::Ui, host: &Host, entry: &AppEntry) {
        egui::Frame::new()
            .fill(theme::surface(ui))
            .stroke(egui::Stroke::new(1.0, ui.visuals().window_stroke.color))
            .corner_radius(10.0)
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                self.show_app_body(ui, host, entry);
            });
    }

    /// Icon + name tiles in `cols` columns; tapping one opens its detail sheet.
    fn show_grid(&mut self, ui: &mut egui::Ui, entries: &[AppEntry], cols: usize) {
        let gap = 10.0;
        let w = ((ui.available_width() - gap * (cols - 1) as f32) / cols as f32).floor().max(60.0);
        let side = (w * 0.68).round();
        let h = 14.0 + side + 10.0 + 18.0 + 14.0;
        for row in entries.chunks(cols) {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                for entry in row {
                    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, h), egui::Sense::click());
                    self.paint_tile(ui, rect, &resp, entry, side);
                    if resp.clicked() {
                        self.detail = Some(entry.slug.clone());
                    }
                }
            });
            ui.add_space(gap - ui.spacing().item_spacing.y);
        }
    }

    fn paint_tile(&self, ui: &egui::Ui, rect: egui::Rect, resp: &egui::Response, entry: &AppEntry, side: f32) {
        let state = self.app_state(entry);
        let painter = ui.painter();
        let (fill, stroke) = if resp.is_pointer_button_down_on() {
            (theme::surface_pressed(ui), egui::Stroke::new(1.6, egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Danger)))
        } else if resp.hovered() {
            (theme::surface_hovered(ui), egui::Stroke::new(1.4, egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Success)))
        } else if state == AppState::Update {
            (theme::surface(ui), egui::Stroke::new(1.2, theme::rgba(255, 61, 139, 120)))
        } else {
            (theme::surface(ui), egui::Stroke::new(1.0, ui.visuals().window_stroke.color))
        };
        painter.rect(rect, 12.0, fill, stroke, egui::StrokeKind::Inside);

        let icon = egui::Rect::from_min_size(
            egui::pos2(rect.center().x - side / 2.0, rect.top() + 14.0),
            egui::vec2(side, side),
        );
        self.paint_icon(ui, entry, icon);

        let mut job = egui::text::LayoutJob::single_section(
            entry.name.clone(),
            egui::TextFormat::simple(egui::FontId::proportional(13.5), ui.visuals().text_color()),
        );
        job.wrap = egui::text::TextWrapping::truncate_at_width(rect.width() - 14.0);
        job.halign = egui::Align::Center;
        let galley = painter.layout_job(job);
        painter.galley(egui::pos2(rect.center().x, icon.bottom() + 10.0), galley, ui.visuals().text_color());

        let downloading = self.is_downloading(&entry.slug);
        let queued = self.queue.contains(&entry.slug);
        let badge = if queued {
            Some((egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Primary), icons::QUEUED, egui::Color32::BLACK))
        } else {
            match state {
                AppState::Update => Some((egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Danger), icons::INSTALL, egui::Color32::WHITE)),
                AppState::Current | AppState::Past | AppState::Installed => {
                    Some((egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Success), icons::CHECK, egui::Color32::from_rgb(6, 24, 24)))
                }
                _ => None,
            }
        };
        if let Some((fill, glyph, ink)) = badge {
            let r = (side * 0.17).clamp(9.0, 13.0);
            let c = icon.right_top() + egui::vec2(-r * 0.3, r * 0.3);
            painter.circle_filled(c, r + 2.0, egui::Color32::BLACK);
            painter.circle_filled(c, r, fill);
            painter.text(c, egui::Align2::CENTER_CENTER, glyph, egui::FontId::proportional(r * 1.15), ink);
        }

        if downloading {
            let got = self.progress.got.load(Ordering::Relaxed);
            let total = self.progress.total.load(Ordering::Relaxed);
            let frac = if total > 0 { (got as f32 / total as f32).clamp(0.0, 1.0) } else { 0.0 };
            let bar = egui::Rect::from_min_max(
                egui::pos2(rect.left() + 12.0, rect.bottom() - 9.0),
                egui::pos2(rect.right() - 12.0, rect.bottom() - 6.0),
            );
            painter.rect_filled(bar, 2.0, theme::rgba(255, 255, 255, 30));
            painter.rect_filled(
                egui::Rect::from_min_size(bar.min, egui::vec2(bar.width() * frac, bar.height())),
                2.0,
                egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Danger),
            );
        }
    }

    /// Modal glass sheet with the full card for the tapped tile.
    fn show_detail(&mut self, ctx: &egui::Context, host: &Host) {
        let Some(slug) = self.detail.clone() else { return };
        let Some(entry) = self.apps.iter().find(|a| a.slug == slug).cloned() else {
            self.detail = None;
            return;
        };
        let screen = ctx.content_rect();
        let width = (screen.width() - 32.0).min(480.0);
        let mut close = false;
        let modal = egui::Modal::new(egui::Id::unique("app-detail")).show(ctx, |ui| {
            ui.set_width(width);
            // The modal's area otherwise keeps last frame's height, so a taller sheet is cut off.
            ui.set_max_height(screen.height() * 0.85);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                close = ui.add(egui::Button::new(icons::CLOSE).min_size(egui::vec2(40.0, 36.0))).clicked();
            });
            theme::scroll_vertical().max_height(screen.height() * 0.72).show(ui, |ui| {
                self.show_app_body(ui, host, &entry);
            });
        });
        if close || modal.should_close() {
            self.detail = None;
        }
    }

    fn fetch_changelog(&mut self, ctx: egui::Context, slug: String) {
        let base = normalize_url(&self.cfg.server_url);
        let key = self.cfg.api_key.clone();
        self.changelog_job.start(ctx, move || {
            let client = build_client(&key)?;
            let rels = block_on(fetch_changelog(&client, &base, &slug))??;
            Ok((slug, rels))
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AppState {
    Update,
    Current,
    /// Newer than the offered build, such as a beta once betas are off.
    Past,
    Installed,
    NoPackage,
    NotInstalled,
}

impl EguiApp for StoreApp {
    fn theme(&self, ctx: &egui::Context) {
        self.cfg.theme.apply(ctx, egui_mobile_theme::Density::Touch);
    }

    fn update(&mut self, ui: &mut egui::Ui, host: &Host) {
        if !self.cfg_loaded {
            self.load_config(host);
            self.cfg.theme.apply(ui.ctx(), egui_mobile_theme::Density::Touch);
            if !self.cfg.server_url.is_empty() {
                self.do_refresh(ui.ctx().clone());
            }
        }
        let ctx = ui.ctx().clone();
        self.poll_jobs(&ctx, host);
        self.poll_access(&ctx,host);
        theme::page_ambience(&ctx);
        frost::glass_panes(&ctx);

        let cols = match self.cfg.columns {
            0 => 0,
            2 => 2,
            _ => 3,
        };
        ui.horizontal(|ui| {
            ui.heading(egui::RichText::new("App Store").strong());
            if self.refresh.busy() {
                ui.spinner();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if theme::selectable_label(ui, self.settings_open, icons::SETTINGS).clicked() {
                    self.settings_open = !self.settings_open;
                }
                if self.is_admin && theme::selectable_label(ui,self.access_open,"Sharing").clicked(){
                    self.access_open=!self.access_open;
                    if self.access_open{self.load_access(ctx.clone(),None);}
                }
                ui.add_space(6.0);
                for (value, label) in [(3u8, "3"), (2, "2"), (0, "List")] {
                    if theme::selectable_label(ui, cols == value, label).clicked() && value != cols {
                        self.cfg.columns = value;
                        self.save_config(host);
                    }
                }
            });
        });

        let pending = self.pending_updates().len();
        let queue_active = self.queue_active();
        let gap = ui.spacing().item_spacing.x;
        ui.horizontal(|ui| {
            let split = pending > 0 || queue_active;
            let w = if split { (ui.available_width() - gap) / 2.0 } else { ui.available_width() };
            let label = if split { "Check" } else { "Check for updates" };
            let check = egui::Button::new(egui::RichText::new(format!("{}  {label}", icons::REFRESH)).size(15.0))
                .min_size(egui::vec2(w, 46.0));
            if ui.add_enabled(!self.refresh.busy() && !queue_active && self.watch_until.is_none(), check).clicked() {
                self.do_refresh(ctx.clone());
            }
            if queue_active {
                let stop = egui::Button::new(egui::RichText::new(format!("{}  Stop", icons::CLOSE)).size(15.0))
                    .min_size(egui::vec2(w, 46.0));
                if ui.add(stop).clicked() {
                    self.stop_update_all();
                }
            } else if pending > 0 {
                let all = theme::primary_button(ui,
                    egui::RichText::new(format!("{}  Update all ({pending})", icons::INSTALL)).size(15.0),
                )
                .min_size(egui::vec2(w, 46.0));
                let can = host.can_install_packages() && !self.download.busy() && self.watch_until.is_none();
                if ui.add_enabled(can, all).clicked() {
                    self.start_update_all(ctx.clone(), host);
                }
            }
        });
        if !self.status.is_empty() {
            let color = if self.status_err { egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Danger) } else { ui.visuals().weak_text_color() };
            ui.label(egui::RichText::new(&self.status).small().color(color));
        }

        if self.settings_open {
            ui.separator();
            let ready=!self.join_job.busy() && !self.refresh.busy() && !self.download.busy() && !self.access_job.busy() && !self.queue_active() && self.watch_until.is_none();
            theme::scroll_vertical().id_salt("store-settings")
                .max_height(ui.available_height() * 0.75)
                .show(ui, |ui| { ui.add_enabled_ui(ready,|ui|self.show_settings(ui, host)); });
        }

        if self.access_open && self.is_admin {
            let mut command=None;
            egui::ScrollArea::vertical().show(ui,|ui|{
                ui.add_enabled_ui(!self.access_job.busy(),|ui|{
                    let apps=self.apps.iter().map(|a|(a.slug.clone(),a.name.clone(),a.public)).collect::<Vec<_>>();
                    command=self.access.show(ui,&apps);
                });
            });
            if let Some(command)=command{self.load_access(ctx,Some(command));}
            return;
        }

        if !host.can_install_packages() {
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new(format!("{} Installing needs the \"install unknown apps\" grant.", icons::WARN))
                        .color(egui_mobile_theme::color(ui.ctx(), egui_mobile_theme::Role::Info)),
                );
                if ui.button("Grant").clicked() {
                    host.request_install_permission();
                }
            });
        }
        ui.add_space(4.0);

        // Apps with updates pinned first, server order otherwise.
        let mut entries = self.apps.clone();
        entries.sort_by_key(|e| !self.has_update(e));
        theme::scroll_vertical().show(ui, |ui| {
            if entries.is_empty() && !self.refresh.busy() {
                ui.add_space(24.0);
                ui.vertical_centered(|ui| {
                    ui.label(egui::RichText::new("No apps available. Join with an invite in Settings.").weak());
                });
            }
            if cols == 0 {
                for entry in &entries {
                    self.show_app_card(ui, host, entry);
                    ui.add_space(6.0);
                }
            } else {
                self.show_grid(ui, &entries, cols as usize);
            }
        });

        self.show_detail(&ctx, host);

        // Schedule after every UI action: a download or changelog request may have
        // started after poll_jobs ran. Keep polling throughout installer handoff,
        // including frames before the next installed-version scan is due. Android's
        // installer result is latched by the host and does not itself request a frame.
        if self.refresh.busy()
            || self.download.busy()
            || self.changelog_job.busy()
            || self.watch_until.is_some()
            || self.queue_active()
        {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
    }
}

app!(StoreApp::new, egui_mobile::Backend::Glow);
