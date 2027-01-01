use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::PathBuf};
use url::Url;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "listen_default")]
    pub listen: String,
    pub public_base_url: String,
    #[serde(default = "state_default")]
    pub state_dir: PathBuf,
    #[serde(default = "poll_default")]
    pub poll_interval_secs: u64,
    #[serde(default = "limit_default")]
    pub max_asset_bytes: u64,
    #[serde(default = "history_default")]
    pub history_pages: u32,
    pub storage: Storage,
    #[serde(default)]
    pub sources: Vec<Source>,
    #[serde(default)]
    pub containers: Vec<ContainerConfig>,
    #[serde(default)]
    pub applications: Vec<crate::apps::ApplicationConfig>,
    pub oidc: Oidc,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerConfig {
    pub image: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub source_url: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
}
fn listen_default() -> String {
    "0.0.0.0:8080".into()
}
fn state_default() -> PathBuf {
    "/data".into()
}
fn poll_default() -> u64 {
    300
}
fn limit_default() -> u64 {
    2 * 1024 * 1024 * 1024
}
fn history_default() -> u32 {
    10
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    pub base_url: String,
    pub prefix: String,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub repository: String,
    #[serde(default = "github_default")]
    pub forge: String,
    #[serde(default)]
    pub api_base_url: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub import_history: bool,
    #[serde(default)]
    pub min_version: Option<String>,
    pub asset_patterns: Vec<String>,
    // Extra literal names may be used to require all target formats before publishing.
    #[serde(default)]
    pub required_asset_patterns: Vec<String>,
    #[serde(default)]
    pub winget: Option<Winget>,
    #[serde(default)]
    pub install_methods: Vec<InstallMethod>,
    #[serde(default)]
    pub pacman_publish: Option<PacmanPublish>,
    /// Optional explicit application and component mapping for this import source.
    #[serde(default)]
    pub application: Option<String>,
    #[serde(default)]
    pub component: Option<String>,
    #[serde(default)]
    pub artifact_components: Vec<crate::apps::ArtifactRule>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PacmanPublish {
    pub package: String,
    pub architecture: String,
}
impl PacmanPublish {
    pub fn matches(&self, tag: &str, filename: &str) -> bool {
        let Some(v) = tag.strip_prefix('v') else {
            return false;
        };
        if !parse_version(v).is_some_and(|ver| ver.pre.is_empty()) {
            return false;
        }
        let prefix = format!("{}-{}-", self.package, v);
        let suffix = format!("-{}.pkg.tar.zst", self.architecture);
        filename
            .strip_prefix(&prefix)
            .and_then(|s| s.strip_suffix(&suffix))
            .is_some_and(|rel| {
                !rel.is_empty()
                    && rel
                        .split('.')
                        .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
            })
    }
}
/// Display-only instructions for an existing, explicitly configured native feed.
/// These are not inferred from an archive name and never mutate any repository.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct InstallMethod {
    pub platform: String,
    pub label: String,
    #[serde(default)]
    pub setup_lines: Vec<String>,
    #[serde(default)]
    pub install_command: Option<String>,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
    #[serde(default)]
    pub asset_pattern: Option<String>,
    #[serde(default)]
    pub include_prereleases: bool,
    #[serde(default)]
    pub prerelease_only: bool,
    /// Relative component IDs within an explicitly mapped application.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub components: Vec<String>,
}
impl InstallMethod {
    pub fn canonical(&self) -> Self {
        let mut method = self.clone();
        if method.platform == "linux"
            && (method
                .format
                .as_deref()
                .is_some_and(|f| f.eq_ignore_ascii_case("deb"))
                || method
                    .asset_pattern
                    .as_deref()
                    .is_some_and(|p| p.ends_with("\\.deb$")))
        {
            method.platform = "debian".into();
        }
        method
    }
    fn validate(&self) -> Result<()> {
        ensure!(
            !self.prerelease_only || self.include_prereleases,
            "RC-only install method must allow prereleases"
        );
        ensure!(
            matches!(
                self.platform.as_str(),
                "windows" | "macos" | "linux" | "debian" | "arch" | "freebsd" | "android" | "other"
            ),
            "unknown install method platform"
        );
        ensure!(
            !self.label.trim().is_empty() && self.label.len() <= 100,
            "invalid install method label"
        );
        ensure!(
            !self.setup_lines.is_empty()
                || self.install_command.is_some()
                || self.source_url.is_some(),
            "empty install instructions"
        );
        ensure!(
            self.setup_lines.len() <= 20
                && self
                    .setup_lines
                    .iter()
                    .all(|s| s.len() <= 4096 && !s.contains('\0')),
            "oversized install setup instructions"
        );
        if self
            .install_command
            .as_ref()
            .is_some_and(|c| c.contains("{asset}"))
        {
            ensure!(
                self.asset_pattern.is_some() || self.format.is_some(),
                "asset command requires an explicit match pattern or format"
            );
        }
        if let Some(command) = &self.install_command {
            ensure!(
                !command.trim().is_empty() && command.len() <= 4096 && !command.contains('\0'),
                "invalid install command"
            );
        }
        if let Some(link) = &self.source_url {
            let url = Url::parse(link)?;
            ensure!(
                url.scheme() == "https"
                    && url.host_str().is_some()
                    && url.username().is_empty()
                    && url.password().is_none(),
                "public HTTPS install source URL required"
            );
        }
        if let Some(pattern) = &self.asset_pattern {
            check_pattern(pattern)?;
        }
        if let Some(format) = &self.format {
            ensure!(safe_segment(format), "invalid install method format");
        }
        Ok(())
    }
}
fn github_default() -> String {
    "github".into()
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Winget {
    pub identifier: String,
    pub name: String,
    pub publisher: String,
    pub license: String,
    #[serde(default)]
    pub short_description: Option<String>,
    pub architecture: String,
    pub installer_type: String,
    pub installer_pattern: String,
    #[serde(default)]
    pub product_code: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub include_prereleases: bool,
    /// Separate opt-in RC catalog identity; stable IDs retain existing behavior.
    #[serde(default)]
    pub preview_identifier: Option<String>,
}
impl Winget {
    pub fn for_release(&self, prerelease: bool) -> Option<Self> {
        if !prerelease {
            return Some(self.clone());
        }
        if let Some(id) = &self.preview_identifier {
            let mut preview = self.clone();
            preview.identifier = id.clone();
            preview.name = format!("{} (Preview)", self.name);
            preview.short_description = Some(format!(
                "Opt-in prerelease of {}. Installs the same application as the stable installer.",
                self.name
            ));
            // Do not associate the stable installed product code with a preview
            // package. The deliberately chosen Setup can still upgrade that app.
            preview.product_code = None;
            preview.include_prereleases = true;
            preview.preview_identifier = None;
            return Some(preview);
        }
        self.include_prereleases.then(|| self.clone())
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Oidc {
    pub audience: String,
    #[serde(default)]
    pub trusted: Vec<Trust>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trust {
    pub repository: String,
    pub repository_id: String,
    pub owner_id: String,
    pub workflow_ref: String,
}

pub fn safe_segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-+".contains(&b))
}
pub fn valid_repository(s: &str) -> bool {
    let parts: Vec<_> = s.split('/').collect();
    parts.len() == 2 && parts.iter().all(|p| safe_segment(p))
}
pub fn parse_version(s: &str) -> Option<semver::Version> {
    if let Ok(version) = semver::Version::parse(s) {
        return Some(version);
    }
    let split = s.find(['-', '+']).unwrap_or(s.len());
    let (core, suffix) = s.split_at(split);
    if core.split('.').count() != 2 {
        return None;
    }
    semver::Version::parse(&format!("{core}.0{suffix}")).ok()
}
pub fn safe_tag(s: &str) -> bool {
    safe_segment(s)
        && s.strip_prefix('v')
            .is_some_and(|v| parse_version(v).is_some())
}
pub fn valid_url(s: &str, allow_http_loopback: bool) -> Result<Url> {
    let url = Url::parse(s).context("invalid URL")?;
    let local = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
    ensure!(
        url.scheme() == "https" || (allow_http_loopback && url.scheme() == "http" && local),
        "HTTPS URL required"
    );
    ensure!(
        url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "unsafe base URL"
    );
    Ok(url)
}
pub(crate) fn check_pattern(pattern: &str) -> Result<()> {
    let p = pattern.strip_prefix("(?i)").unwrap_or(pattern);
    ensure!(
        p.starts_with('^') && p.ends_with('$'),
        "asset patterns must be anchored"
    );
    Regex::new(pattern)?;
    Ok(())
}
impl Config {
    pub fn load() -> Result<Self> {
        let path = std::env::var("PACKAGE_HUB_CONFIG").unwrap_or_else(|_| "config.json".into());
        let config: Config = serde_json::from_slice(&std::fs::read(&path).context("read config")?)
            .context("parse config")?;
        config.validate()?;
        Ok(config)
    }
    pub fn validate(&self) -> Result<()> {
        valid_url(&self.public_base_url, true)?;
        valid_url(&self.storage.base_url, false)?;
        ensure!(safe_segment(&self.storage.prefix), "invalid storage prefix");
        ensure!(
            self.poll_interval_secs >= 60,
            "poll interval minimum 60 seconds"
        );
        ensure!(
            (1..=100).contains(&self.history_pages),
            "history_pages must be 1..=100"
        );
        ensure!(
            self.max_asset_bytes > 0 && self.max_asset_bytes <= 10 * 1024 * 1024 * 1024,
            "invalid asset size limit"
        );
        ensure!(!self.oidc.audience.is_empty(), "empty OIDC audience");
        let mut repos = HashSet::new();
        let mut ids = HashSet::new();
        let mut native_packages = HashSet::new();
        for source in &self.sources {
            if let Some(min) = &source.min_version {
                ensure!(
                    parse_version(min).is_some(),
                    "invalid minimum release version"
                );
            }
            ensure!(valid_repository(&source.repository), "invalid repository");
            ensure!(
                repos.insert(source.repository.to_ascii_lowercase()),
                "duplicate repository"
            );
            match source.forge.as_str() {
                "github" => ensure!(
                    source.api_base_url.is_none(),
                    "GitHub API base cannot be overridden"
                ),
                "gitea" => {
                    valid_url(
                        source
                            .api_base_url
                            .as_deref()
                            .context("Gitea API base required")?,
                        false,
                    )?;
                }
                _ => bail!("unsupported forge"),
            }
            ensure!(
                !source.asset_patterns.is_empty(),
                "explicit asset allowlist required"
            );
            if let Some(description) = &source.description {
                ensure!(
                    !description.trim().is_empty() && description.chars().count() <= 240,
                    "invalid package description"
                );
            }
            if let Some(icon) = &source.icon_url {
                valid_url(icon, false)?;
            }
            ensure!(
                source.depends_on.iter().all(|r| valid_repository(r)),
                "invalid dependency repository"
            );
            for pattern in source
                .asset_patterns
                .iter()
                .chain(source.required_asset_patterns.iter())
            {
                check_pattern(pattern)?;
            }
            if let Some(native) = &source.pacman_publish {
                ensure!(
                    native.package.len() <= 128
                        && native
                            .package
                            .bytes()
                            .next()
                            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                        && native.package.bytes().all(|b| b.is_ascii_lowercase()
                            || b.is_ascii_digit()
                            || b"._+-".contains(&b)),
                    "invalid native Pacman package name"
                );
                ensure!(
                    matches!(
                        native.architecture.as_str(),
                        "x86_64" | "aarch64" | "armv7h"
                    ),
                    "unsupported native Pacman architecture"
                );
                ensure!(
                    native_packages.insert((&native.package, &native.architecture)),
                    "duplicate native package publisher"
                );
            }
            for method in &source.install_methods {
                method.validate()?;
            }
            if let Some(w) = &source.winget {
                let segments: Vec<_> = w.identifier.split('.').collect();
                ensure!(
                    (2..=4).contains(&segments.len())
                        && segments.iter().all(|p| safe_segment(p) && p.len() <= 32),
                    "invalid WinGet identifier"
                );
                ensure!(
                    ids.insert(w.identifier.to_ascii_lowercase()),
                    "duplicate WinGet identifier"
                );
                if let Some(preview) = &w.preview_identifier {
                    let segments: Vec<_> = preview.split('.').collect();
                    ensure!(
                        (2..=4).contains(&segments.len())
                            && segments.iter().all(|p| safe_segment(p) && p.len() <= 32),
                        "invalid WinGet preview identifier"
                    );
                    ensure!(
                        !w.include_prereleases,
                        "Separate preview identifier requires stable-only default"
                    );
                    ensure!(
                        ids.insert(preview.to_ascii_lowercase()),
                        "duplicate WinGet identifier"
                    );
                }
                ensure!(
                    matches!(
                        w.architecture.as_str(),
                        "x86" | "x64" | "arm" | "arm64" | "neutral"
                    ),
                    "unsupported WinGet architecture"
                );
                ensure!(
                    matches!(
                        w.installer_type.as_str(),
                        "exe" | "inno" | "msi" | "nullsoft" | "wix" | "burn"
                    ),
                    "unsupported WinGet installer type"
                );
                ensure!(
                    w.scope
                        .as_deref()
                        .is_none_or(|s| matches!(s, "user" | "machine")),
                    "invalid installer scope"
                );
                check_pattern(&w.installer_pattern)?;
            }
        }
        let mut images = HashSet::new();
        for container in &self.containers {
            ensure!(
                valid_repository(&container.image)
                    && container.image == container.image.to_ascii_lowercase(),
                "invalid Docker Hub image"
            );
            ensure!(
                images.insert(&container.image),
                "duplicate Docker Hub image"
            );
            if let Some(description) = &container.description {
                ensure!(
                    !description.trim().is_empty() && description.chars().count() <= 240,
                    "invalid container description"
                );
            }
            valid_url(&container.source_url, false)?;
            ensure!(
                container.depends_on.iter().all(|r| valid_repository(r)),
                "invalid container dependency"
            );
        }
        crate::apps::validate(self)?;
        for trust in &self.oidc.trusted {
            ensure!(
                self.sources
                    .iter()
                    .any(|s| s.repository == trust.repository && s.forge == "github"),
                "OIDC trust must match configured GitHub source"
            );
            ensure!(
                trust.repository_id.parse::<u64>().is_ok() && trust.owner_id.parse::<u64>().is_ok(),
                "OIDC requires numeric repository and owner IDs"
            );
            ensure!(
                trust
                    .workflow_ref
                    .starts_with(&format!("{}/.github/workflows/", trust.repository))
                    && !trust.workflow_ref.contains('@')
                    && !trust.workflow_ref.contains('*'),
                "invalid workflow identity"
            );
        }
        Ok(())
    }
    pub fn source(&self, repository: &str) -> Option<&Source> {
        self.sources.iter().find(|s| s.repository == repository)
    }
}
impl Source {
    pub fn permits_tag(&self, tag: &str) -> bool {
        safe_tag(tag)
            && tag
                .strip_prefix('v')
                .and_then(parse_version)
                .is_some_and(|v| {
                    self.min_version
                        .as_deref()
                        .and_then(parse_version)
                        .is_none_or(|min| v >= min)
                })
    }
    pub fn matches(&self, asset: &str) -> bool {
        safe_segment(asset)
            && self
                .asset_patterns
                .iter()
                .any(|p| Regex::new(p).is_ok_and(|r| r.is_match(asset)))
    }
    pub fn home(&self) -> String {
        if self.forge == "github" {
            format!("https://github.com/{}", self.repository)
        } else {
            format!(
                "{}/{}",
                self.api_base_url
                    .as_deref()
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .trim_end_matches("/api/v1"),
                self.repository
            )
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn example_and_optional_deployment_config_validate() {
        let demo: Config =
            serde_json::from_str(include_str!("../examples/demo-config.json")).unwrap();
        demo.validate().unwrap();
        if let Ok(path) = std::env::var("PACKAGE_HUB_VALIDATE_CONFIG") {
            let external: Config = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            external.validate().unwrap();
            assert!(!external.sources.is_empty());
        }
    }
    #[test]
    fn preview_identity_must_be_distinct_and_stable_default() {
        let mut cfg: Config =
            serde_json::from_str(include_str!("../examples/demo-config.json")).unwrap();
        let w = cfg
            .sources
            .iter_mut()
            .find(|s| s.repository == "buddy-kit/buddy")
            .unwrap()
            .winget
            .as_mut()
            .unwrap();
        assert_eq!(w.for_release(false).unwrap().identifier, "Hexor.Buddy");
        assert_eq!(
            w.for_release(true).unwrap().identifier,
            "Hexor.Buddy.Preview"
        );
        w.preview_identifier = Some(w.identifier.clone());
        assert!(cfg.validate().is_err());
        let w = cfg
            .sources
            .iter_mut()
            .find(|s| s.repository == "buddy-kit/buddy")
            .unwrap()
            .winget
            .as_mut()
            .unwrap();
        w.preview_identifier = Some("Hexor.Buddy.Preview".into());
        w.include_prereleases = true;
        assert!(cfg.validate().is_err());
    }
}
