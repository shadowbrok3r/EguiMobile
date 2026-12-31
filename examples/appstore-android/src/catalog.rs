//! The store's `/api/apps` entries, and which build of an app this phone is offered.

use crate::transfer::Transfer;
use semver::Version;
use serde::Deserialize;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct ApkMeta {
    #[serde(default)]
    pub version_code: u64,
    #[serde(default)]
    pub version_name: String,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub sha256: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub published_at: i64,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AppEntry {
    pub slug: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub package: String,
    #[serde(default)]
    pub notes: String,
    #[serde(default)]
    pub latest: Option<ApkMeta>,
    #[serde(default)]
    pub has_icon: bool,
    #[serde(default)]
    pub public: bool,
    /// The store's zstd copy and deltas of `latest`.
    #[serde(default)]
    pub transfer: Option<Transfer>,
    #[serde(default)]
    pub beta: Option<Betas>,
}

/// The betas out for an app.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Betas {
    #[serde(default)]
    pub apk: Option<BetaApk>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct BetaApk {
    #[serde(flatten)]
    pub meta: ApkMeta,
    /// Path of the plain APK on the store.
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub transfer: Option<Transfer>,
}

/// The build of an app this phone would install.
#[derive(Clone, Copy, Debug)]
pub struct Offer<'a> {
    pub meta: &'a ApkMeta,
    pub transfer: Option<&'a Transfer>,
    /// Path of the plain APK on the store; `None` is the published build's usual one.
    pub url: Option<&'a str>,
}

/// An installed package's version.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Installed {
    pub code: i64,
    pub name: String,
}

impl AppEntry {
    pub fn beta_apk(&self) -> Option<&BetaApk> {
        self.beta.as_ref()?.apk.as_ref()
    }

    /// The published build, or the beta when `betas` are on and it is newer.
    pub fn offer(&self, betas: bool) -> Option<Offer<'_>> {
        let release = self.latest.as_ref();
        let beta = self.beta_apk().filter(|b| betas && release.is_none_or(|r| is_newer(version(&b.meta), version(r))));
        match beta {
            Some(b) => Some(Offer { meta: &b.meta, transfer: b.transfer.as_ref(), url: Some(&b.url) }),
            None => release.map(|meta| Offer { meta, transfer: self.transfer.as_ref(), url: None }),
        }
    }
}

impl Installed {
    fn version(&self) -> (i64, &str) {
        (self.code, &self.name)
    }

    /// Whether `build` updates this installed version.
    pub fn is_updated_by(&self, build: &ApkMeta) -> bool {
        is_newer(version(build), self.version())
    }

    /// Whether finding this version means `target` was installed over a version with code `before`.
    pub fn confirms(&self, target: &Installed, before: i64) -> bool {
        self.code > target.code || self == target || (self.code == target.code && before < target.code)
    }

    /// Whether Android refuses `build` over this version because its code is lower.
    pub fn is_past(&self, build: &ApkMeta) -> bool {
        self.code > version(build).0
    }
}

fn version(build: &ApkMeta) -> (i64, &str) {
    (i64::try_from(build.version_code).unwrap_or(i64::MAX), &build.version_name)
}

/// Whether `name` has a pre-release suffix, such as `0.4.3-beta.1`.
pub fn is_beta(name: &str) -> bool {
    Version::parse(name).is_ok_and(|v| !v.pre.is_empty())
}

/// By versionCode, then by version name when either is a beta. Same rule as `StoreVersions.java`.
fn is_newer(build: (i64, &str), than: (i64, &str)) -> bool {
    if build.0 != than.0 {
        return build.0 > than.0;
    }
    match (Version::parse(build.1), Version::parse(than.1)) {
        (Ok(a), Ok(b)) => !(a.pre.is_empty() && b.pre.is_empty()) && a.cmp_precedence(&b).is_gt(),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(latest: Option<(u64, &str)>, beta: Option<(u64, &str)>) -> AppEntry {
        let build = |(code, name): (u64, &str)| serde_json::json!({"version_code": code, "version_name": name});
        let mut app = serde_json::json!({"slug": "a", "package": "com.example.a", "latest": latest.map(build)});
        if let Some(b) = beta {
            let mut apk = build(b);
            apk["url"] = "/a/beta/app.apk".into();
            app["beta"] = serde_json::json!({"apk": apk, "desktop": null});
        }
        serde_json::from_value(app).unwrap()
    }

    fn offered(app: &AppEntry, betas: bool) -> Option<&str> {
        app.offer(betas).map(|o| o.meta.version_name.as_str())
    }

    #[test]
    fn a_beta_is_offered_only_to_those_who_take_them() {
        let app = entry(Some((2, "0.0.2")), Some((3, "0.0.3-beta.1")));
        assert_eq!(offered(&app, false), Some("0.0.2"));
        assert_eq!(offered(&app, true), Some("0.0.3-beta.1"));
        assert_eq!(app.offer(false).unwrap().url, None);
        assert_eq!(app.offer(true).unwrap().url, Some("/a/beta/app.apk"));

        let unreleased = entry(None, Some((1, "0.0.1-beta.1")));
        assert_eq!(offered(&unreleased, false), None);
        assert_eq!(offered(&unreleased, true), Some("0.0.1-beta.1"));
    }

    #[test]
    fn a_release_that_caught_up_wins_over_the_beta() {
        assert_eq!(offered(&entry(Some((3, "0.0.3")), Some((3, "0.0.3-beta.2"))), true), Some("0.0.3"));
        assert_eq!(offered(&entry(Some((4, "0.0.4")), Some((3, "0.0.3-beta.2"))), true), Some("0.0.4"));
        assert_eq!(offered(&entry(Some((2, "0.0.2")), None), true), Some("0.0.2"));
    }

    #[test]
    fn betas_that_share_a_code_update_each_other() {
        let on = |code, name: &str| Installed { code, name: name.into() };
        let build = |code, name| entry(Some((code, name)), None).latest.unwrap();
        assert!(on(3, "0.0.3-beta.1").is_updated_by(&build(3, "0.0.3-beta.2")));
        assert!(on(3, "0.0.3-beta.2").is_updated_by(&build(3, "0.0.3-beta.10")));
        assert!(on(3, "0.0.3-beta.2").is_updated_by(&build(3, "0.0.3")));
        assert!(!on(3, "0.0.3-beta.2").is_updated_by(&build(3, "0.0.3-beta.2")));
        assert!(!on(3, "0.0.3").is_updated_by(&build(3, "0.0.3-beta.2")));
        assert!(on(3, "0.0.3-beta.2").is_past(&build(2, "0.0.2")));
        assert!(!on(3, "0.0.3-beta.2").is_past(&build(3, "0.0.3")));
    }

    #[test]
    fn an_install_is_confirmed_by_the_version_found_after_it() {
        let on = |code, name: &str| Installed { code, name: name.into() };
        assert!(on(3, "0.0.3-beta.2").confirms(&on(3, "0.0.3-beta.2"), 3));
        assert!(!on(3, "0.0.3-beta.1").confirms(&on(3, "0.0.3-beta.2"), 3), "still the version before it");
        assert!(on(3, "1.1").confirms(&on(3, "0.0.3"), 2), "a store name that differs from the APK's own");
        assert!(!on(2, "1.0").confirms(&on(3, "0.0.3"), 2));
        assert!(on(4, "0.0.4").confirms(&on(3, "0.0.3"), 2));
    }

    #[test]
    fn releases_go_by_code_alone() {
        let on = |code, name: &str| Installed { code, name: name.into() };
        let build = |code, name| entry(Some((code, name)), None).latest.unwrap();
        assert!(on(2, "9.0.0").is_updated_by(&build(3, "0.0.3")));
        assert!(!on(3, "1.0.0").is_updated_by(&build(3, "2.0.0")), "a store name that differs from the APK's own");
        assert!(!on(3, "").is_updated_by(&build(3, "0.0.3")));
    }
}
