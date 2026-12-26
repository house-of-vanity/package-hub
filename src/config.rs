use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use serde::Deserialize;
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
    pub oidc: Oidc,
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
    pub icon_url: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub import_history: bool,
    pub asset_patterns: Vec<String>,
    // Extra literal names may be used to require all target formats before publishing.
    #[serde(default)]
    pub required_asset_patterns: Vec<String>,
    #[serde(default)]
    pub winget: Option<Winget>,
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
pub fn safe_tag(s: &str) -> bool {
    safe_segment(s)
        && s.strip_prefix('v')
            .is_some_and(|v| semver::Version::parse(v).is_ok())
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
fn check_pattern(pattern: &str) -> Result<()> {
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
        for source in &self.sources {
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
