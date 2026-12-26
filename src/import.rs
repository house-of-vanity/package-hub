use crate::{
    config::{Config, Source, parse_version, safe_tag},
    model::{Artifact, Release, artifact_labels},
    store::Store,
};
use anyhow::{Context, Result, bail, ensure};
use regex::Regex;
use reqwest::{Client, StatusCode, header};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    sync::{Mutex, RwLock},
};
use tokio_util::io::ReaderStream;
use url::Url;

#[derive(Clone)]
pub struct Hub {
    pub cfg: Arc<Config>,
    pub db: Store,
    client: Client,
    storage: Client,
    write_token: Option<String>,
    hydrated: Arc<AtomicBool>,
    gate: Arc<Mutex<()>>,
    pub sync: Arc<RwLock<SyncState>>,
    pub containers: Arc<RwLock<Vec<crate::containers::ContainerInfo>>>,
}
#[derive(Clone, Default)]
pub struct SyncState {
    pub last_successful_sync: Option<u64>,
    pub status: &'static str,
}
#[derive(Clone, Debug, Deserialize)]
struct ForgeRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    published_at: String,
    #[serde(default)]
    assets: Vec<ForgeAsset>,
}
#[derive(Clone, Debug, Deserialize)]
struct ForgeAsset {
    id: u64,
    name: String,
    size: u64,
    browser_download_url: String,
    digest: Option<String>,
    state: Option<String>,
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn url_segments(base: &str, segments: &[&str]) -> Result<Url> {
    let mut url = Url::parse(base)?;
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("invalid URL"))?;
        path.pop_if_empty();
        for segment in segments {
            path.push(segment);
        }
    }
    Ok(url)
}
fn github_asset_host(host: &str) -> bool {
    matches!(
        host,
        "github.com"
            | "release-assets.githubusercontent.com"
            | "objects.githubusercontent.com"
            | "github-releases.githubusercontent.com"
    )
}
fn source_download_url(source: &Source, tag: &str, asset: &ForgeAsset) -> Result<Url> {
    let url = Url::parse(&asset.browser_download_url)?;
    ensure!(
        url.scheme() == "https" && url.username().is_empty() && url.password().is_none(),
        "unsafe asset URL"
    );
    let repo = source.home();
    let expected = url_segments(&repo, &["releases", "download", tag, &asset.name])?;
    if source.forge == "github" {
        ensure!(
            url.host_str() == Some("github.com")
                && url.port().is_none()
                && url.path() == expected.path()
                && url.query().is_none(),
            "asset not from configured GitHub release"
        );
    } else {
        // Gitea may report /attachments/{uuid} instead of release download path.
        let origin = Url::parse(&repo)?;
        ensure!(
            url.origin() == origin.origin()
                && url.query().is_none()
                && (url.path() == expected.path() || url.path().starts_with("/attachments/")),
            "asset escapes configured Gitea origin"
        );
    }
    Ok(url)
}
fn version(r: &ForgeRelease) -> Option<semver::Version> {
    if r.draft || !safe_tag(&r.tag_name) {
        return None;
    }
    parse_version(r.tag_name.strip_prefix('v')?)
}
fn selected_releases(mut releases: Vec<ForgeRelease>, history: bool) -> Vec<ForgeRelease> {
    releases.retain(|r| version(r).is_some());
    releases.sort_by(|a, b| version(b).cmp(&version(a)));
    if history {
        return releases;
    }
    let mut seen = [false, false];
    releases
        .into_iter()
        .filter(|r| {
            let rc = (r.prerelease || version(r).is_some_and(|v| !v.pre.is_empty())) as usize;
            if seen[rc] {
                false
            } else {
                seen[rc] = true;
                true
            }
        })
        .collect()
}
impl Hub {
    pub fn new(cfg: Config, db: Store) -> Result<Self> {
        let client = Client::builder()
            .user_agent("package-hub/0.1")
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(1800))
            .build()?;
        let storage = Client::builder()
            .user_agent("package-hub/0.1")
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(1800))
            .build()?;
        let write_token = std::env::var("OPENARTIFACT_TOKEN")
            .ok()
            .filter(|s| !s.is_empty());
        let containers = cfg
            .containers
            .iter()
            .map(crate::containers::ContainerInfo::initial)
            .collect();
        Ok(Self {
            cfg: Arc::new(cfg),
            containers: Arc::new(RwLock::new(containers)),
            db,
            client,
            storage,
            write_token,
            gate: Arc::new(Mutex::new(())),
            hydrated: Arc::new(AtomicBool::new(false)),
            sync: Arc::new(RwLock::new(SyncState {
                status: "starting",
                ..Default::default()
            })),
        })
    }
    fn api_base(&self, s: &Source) -> Result<Url> {
        let base = s
            .api_base_url
            .as_deref()
            .unwrap_or("https://api.github.com");
        let parts: Vec<_> = s.repository.split('/').collect();
        url_segments(base, &["repos", parts[0], parts[1], "releases"])
    }
    fn api_request(&self, source: &Source, url: Url) -> reqwest::RequestBuilder {
        let mut req = self
            .client
            .get(url)
            .header(header::ACCEPT, "application/json")
            .timeout(Duration::from_secs(60));
        let key = if source.forge == "github" {
            "GITHUB_TOKEN"
        } else {
            "GITEA_TOKEN"
        };
        if let Ok(token) = std::env::var(key) {
            if !token.is_empty() {
                req = req.bearer_auth(token);
            }
        }
        req
    }
    async fn get_release(&self, source: &Source, tag: &str) -> Result<ForgeRelease> {
        ensure!(source.permits_tag(tag), "invalid or disallowed release tag");
        let base = self.api_base(source)?;
        let url = url_segments(base.as_str(), &["tags", tag])?;
        let res = self
            .api_request(source, url)
            .send()
            .await?
            .error_for_status()?;
        let release: ForgeRelease = res.json().await?;
        ensure!(
            release.tag_name == tag && !release.draft && version(&release).is_some(),
            "release is not published"
        );
        Ok(release)
    }
    async fn releases(&self, source: &Source) -> Result<Vec<ForgeRelease>> {
        let mut releases = Vec::new();
        // One bounded page for latest-only, multiple explicitly requested history pages.
        let count = if source.import_history {
            self.cfg.history_pages
        } else {
            1
        };
        let size = if source.forge == "github" { 100 } else { 50 };
        for page in 1..=count {
            let mut url = self.api_base(source)?;
            let param = if source.forge == "github" {
                "per_page"
            } else {
                "limit"
            };
            url.query_pairs_mut()
                .append_pair(param, &size.to_string())
                .append_pair("page", &page.to_string());
            let batch: Vec<ForgeRelease> = self
                .api_request(source, url)
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            let done = batch.len() < size;
            releases.extend(batch);
            if done {
                break;
            }
        }
        releases.retain(|r| source.permits_tag(&r.tag_name));
        Ok(selected_releases(releases, source.import_history))
    }
    async fn download(
        &self,
        source: &Source,
        tag: &str,
        asset: &ForgeAsset,
    ) -> Result<reqwest::Response> {
        let mut url = source_download_url(source, tag, asset)?;
        let origin = url.origin();
        for _ in 0..5 {
            // Never forward admin/API credentials to release file or object hosts.
            let response = self.client.get(url.clone()).send().await?;
            if !response.status().is_redirection() {
                return Ok(response.error_for_status()?);
            }
            let location = response
                .headers()
                .get(header::LOCATION)
                .context("missing redirect location")?
                .to_str()?;
            url = url.join(location)?;
            ensure!(
                url.scheme() == "https" && url.username().is_empty() && url.password().is_none(),
                "unsafe asset redirect"
            );
            if source.forge == "github" {
                ensure!(
                    url.host_str().is_some_and(github_asset_host) && url.port().is_none(),
                    "untrusted GitHub asset redirect"
                );
            } else {
                ensure!(
                    url.origin() == origin,
                    "Gitea redirect escapes configured origin"
                );
            }
        }
        bail!("too many asset redirects")
    }
    async fn token(&self) -> Result<String> {
        let file_token = match std::env::var("OPENARTIFACT_TOKEN_FILE").ok() {
            Some(path) => tokio::fs::read_to_string(path)
                .await
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty()),
            None => None,
        };
        file_token
            .or_else(|| self.write_token.clone())
            .context("storage credential not configured")
    }
    async fn ensure_hydrated(&self) -> Result<()> {
        if !self.hydrated.load(Ordering::Acquire) {
            let releases = crate::remote::load(&self.cfg, &self.storage).await?;
            self.db.replace_all(releases).await?;
            self.hydrated.store(true, Ordering::Release);
        }
        Ok(())
    }
    async fn mirror(
        &self,
        source: &Source,
        release: &ForgeRelease,
        asset: &ForgeAsset,
    ) -> Result<Artifact> {
        let token = self.token().await?;
        ensure!(
            asset.size > 0 && asset.size <= self.cfg.max_asset_bytes,
            "asset size outside configured bound"
        );
        let response = self.download(source, &release.tag_name, asset).await?;
        self.store_response(source, release, asset, response, &token)
            .await
    }
    async fn store_response(
        &self,
        source: &Source,
        release: &ForgeRelease,
        asset: &ForgeAsset,
        response: reqwest::Response,
        token: &str,
    ) -> Result<Artifact> {
        let file = tempfile::NamedTempFile::new_in(&self.cfg.state_dir)?;
        let mut output = tokio::fs::File::from_std(file.reopen()?);
        let (size, digest) = read_digest(response, Some(&mut output), asset.size).await?;
        output.flush().await?;
        drop(output);
        ensure!(size == asset.size, "downloaded asset size mismatch");
        if let Some(expected) = asset.digest.as_deref() {
            let expected = expected
                .strip_prefix("sha256:")
                .context("unsupported upstream digest")?;
            ensure!(
                expected.eq_ignore_ascii_case(&digest),
                "upstream SHA256 mismatch"
            );
        }
        let repository = source.repository.to_ascii_lowercase();
        let parts: Vec<_> = repository.split('/').collect();
        let url = url_segments(
            &self.cfg.storage.base_url,
            &[
                &self.cfg.storage.prefix,
                parts[0],
                parts[1],
                &release.tag_name,
                &digest,
                &asset.name,
            ],
        )?;
        // The object key is content-addressed. Validate any prior object rather than overwrite.
        let existing = self.storage.get(url.clone()).send().await?;
        if existing.status() == StatusCode::NOT_FOUND {
            let stream = ReaderStream::new(tokio::fs::File::open(file.path()).await?);
            self.storage
                .put(url.clone())
                .bearer_auth(token)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .header(header::CONTENT_LENGTH, size)
                .body(reqwest::Body::wrap_stream(stream))
                .send()
                .await?
                .error_for_status()?;
            let remote = self
                .storage
                .get(url.clone())
                .send()
                .await?
                .error_for_status()?;
            let (remote_size, remote_digest) = read_digest(remote, None, size).await?;
            ensure!(
                remote_size == size && remote_digest == digest,
                "post-upload checksum mismatch"
            );
        } else {
            let (remote_size, remote_digest) =
                read_digest(existing.error_for_status()?, None, size).await?;
            ensure!(
                remote_size == size && remote_digest == digest,
                "existing immutable object mismatch"
            );
        }
        let native_pacman_verified = if !release.prerelease
            && source
                .pacman_publish
                .as_ref()
                .is_some_and(|p| p.matches(&release.tag_name, &asset.name))
        {
            let mut native = Url::parse(&self.cfg.storage.base_url)?;
            let arch = &source
                .pacman_publish
                .as_ref()
                .context("native config")?
                .architecture;
            native.set_path(&format!("/repos/hexor-pacman/os/{arch}/{}", asset.name));
            let existing = self.storage.get(native.clone()).send().await?;
            let response = if existing.status() == StatusCode::NOT_FOUND {
                let stream = ReaderStream::new(tokio::fs::File::open(file.path()).await?);
                self.storage
                    .put(native.clone())
                    .bearer_auth(token)
                    .header(header::CONTENT_TYPE, "application/octet-stream")
                    .header(header::CONTENT_LENGTH, size)
                    .body(reqwest::Body::wrap_stream(stream))
                    .send()
                    .await?
                    .error_for_status()?;
                self.storage.get(native).send().await?.error_for_status()?
            } else {
                existing.error_for_status()?
            };
            let (remote_size, remote_digest) = read_digest(response, None, size).await?;
            ensure!(
                remote_size == size && remote_digest == digest,
                "native Pacman package checksum conflict"
            );
            true
        } else {
            false
        };
        let (format, platform, architecture) = artifact_labels(&asset.name);
        Ok(Artifact {
            name: asset.name.clone(),
            url: url.into(),
            sha256: digest,
            size,
            format,
            platform,
            architecture,
            asset_id: Some(asset.id),
            native_pacman_verified,
        })
    }
    async fn import(&self, source: &Source, release: ForgeRelease) -> Result<bool> {
        ensure!(
            version(&release).is_some() && source.permits_tag(&release.tag_name),
            "invalid or disallowed release"
        );
        let assets: Vec<_> = release
            .assets
            .iter()
            .filter(|a| {
                source.matches(&a.name) && a.state.as_deref().is_none_or(|s| s == "uploaded")
            })
            .collect();
        ensure!(!assets.is_empty(), "no approved release assets");
        for pat in &source.required_asset_patterns {
            let regex = Regex::new(pat)?;
            ensure!(
                assets.iter().any(|a| regex.is_match(&a.name)),
                "required asset not published"
            );
        }
        let previous = self.db.get(&source.repository, &release.tag_name).await;
        let mut mirrored = Vec::new();
        for asset in assets {
            if let Some(found) = previous.as_ref().and_then(|r| {
                r.artifacts.iter().find(|a| {
                    a.asset_id == Some(asset.id)
                        && a.name == asset.name
                        && a.size == asset.size
                        && (release.prerelease
                            || !source
                                .pacman_publish
                                .as_ref()
                                .is_some_and(|p| p.matches(&release.tag_name, &asset.name))
                            || a.native_pacman_verified)
                        && asset.digest.as_deref().is_none_or(|d| {
                            d.strip_prefix("sha256:")
                                .is_some_and(|d| a.sha256.eq_ignore_ascii_case(d))
                        })
                })
            }) {
                mirrored.push(found.clone());
            } else {
                let mirrored_asset = self.mirror(source, &release, asset).await?;
                if let Some(prior) = previous
                    .as_ref()
                    .and_then(|r| r.artifacts.iter().find(|a| a.name == asset.name))
                {
                    ensure!(
                        prior.sha256 == mirrored_asset.sha256,
                        "existing release version has changed bytes; create a new tag"
                    );
                }
                mirrored.push(mirrored_asset);
            }
        }
        if let Some(prior) = &previous {
            // Don't remove already-published files if forge temporarily omits an asset.
            for asset in &prior.artifacts {
                if source.matches(&asset.name) && !mirrored.iter().any(|m| m.name == asset.name) {
                    mirrored.push(asset.clone());
                }
            }
        }
        mirrored.sort_by(|a, b| a.name.cmp(&b.name));
        let semver = version(&release).context("version")?;
        let prerelease = release.prerelease || !semver.pre.is_empty();
        // Persist only after every approved artifact is mirrored and verified.
        let row = Release {
            repository: source.repository.clone(),
            name: source.name.clone().unwrap_or_else(|| {
                source
                    .repository
                    .split('/')
                    .next_back()
                    .unwrap_or("Package")
                    .into()
            }),
            tag: release.tag_name.clone(),
            version: release
                .tag_name
                .strip_prefix('v')
                .context("tag prefix")?
                .to_owned(),
            prerelease,
            published_at: release.published_at,
            source_url: url_segments(&source.home(), &["releases", "tag", &release.tag_name])?
                .into(),
            artifacts: mirrored,
            icon_url: source.icon_url.clone(),
            depends_on: source.depends_on.clone(),
            install_methods: vec![],
            winget_identifier: source
                .winget
                .as_ref()
                .filter(|w| !prerelease || w.include_prereleases)
                .map(|w| w.identifier.clone()),
        };
        if previous
            .as_ref()
            .is_some_and(|p| serde_json::to_value(p).ok() == serde_json::to_value(&row).ok())
        {
            return Ok(false);
        }
        let mut next = self.db.all().await;
        next.retain(|r| !(r.repository == row.repository && r.tag == row.tag));
        next.push(row.clone());
        let token = self.token().await?;
        if let Err(error) =
            crate::remote::commit(&self.cfg, &self.storage, &token, &row, &next).await
        {
            self.hydrated.store(false, Ordering::Release);
            return Err(error);
        }
        if let Err(error) = self.db.replace_all(next).await {
            self.hydrated.store(false, Ordering::Release);
            return Err(error);
        }
        tracing::info!(repository = %source.repository, tag = %release.tag_name, "release published");
        Ok(true)
    }
    pub async fn import_tag(&self, repository: &str, tag: &str) -> Result<bool> {
        let source = self
            .cfg
            .source(repository)
            .context("unapproved repository")?;
        let _lock = self.gate.lock().await;
        self.ensure_hydrated().await?;
        let release = self.get_release(source, tag).await?;
        let changed = self.import(source, release).await?;
        self.sync.write().await.last_successful_sync = Some(unix_now());
        Ok(changed)
    }
    pub async fn poll(&self) {
        let _lock = self.gate.lock().await;
        self.sync.write().await.status = "syncing";
        if self.ensure_hydrated().await.is_err() {
            self.sync.write().await.status = "degraded";
            tracing::warn!("remote catalog unavailable; imports suspended");
            return;
        }
        let mut success = true;
        for source in &self.cfg.sources {
            match self.releases(source).await {
                Ok(releases) => {
                    for release in releases {
                        let tag = release.tag_name.clone();
                        if self.import(source, release).await.is_err() {
                            success = false;
                            tracing::warn!(repository = %source.repository, %tag, "release import failed; will retry");
                        }
                    }
                }
                Err(_) => {
                    success = false;
                    tracing::warn!(repository = %source.repository, "release poll failed; will retry");
                }
            }
        }
        let mut sync = self.sync.write().await;
        if success {
            sync.last_successful_sync = Some(unix_now());
            sync.status = "ready";
        } else {
            sync.status = "degraded";
        }
    }
}
async fn read_digest(
    mut response: reqwest::Response,
    mut file: Option<&mut tokio::fs::File>,
    limit: u64,
) -> Result<(u64, String)> {
    let mut size = 0u64;
    let mut sha = Sha256::new();
    while let Some(chunk) = response.chunk().await? {
        size = size
            .checked_add(chunk.len() as u64)
            .context("size overflow")?;
        ensure!(size <= limit, "download exceeded declared size");
        sha.update(&chunk);
        if let Some(target) = file.as_deref_mut() {
            target.write_all(&chunk).await?;
        }
    }
    Ok((size, hex::encode(sha.finalize())))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn r(tag: &str, prerelease: bool) -> ForgeRelease {
        ForgeRelease {
            tag_name: tag.into(),
            prerelease,
            draft: false,
            published_at: String::new(),
            assets: vec![],
        }
    }
    #[test]
    fn latest_stable_and_rc_are_separate() {
        let releases = vec![
            r("v0.9.0", false),
            r("v1.0.0-rc2", true),
            r("v1.0.0", false),
            r("v2.0.0-rc1", true),
            r("../unsafe", false),
        ];
        let result = selected_releases(releases.clone(), false);
        assert_eq!(
            result
                .iter()
                .map(|r| r.tag_name.as_str())
                .collect::<Vec<_>>(),
            vec!["v2.0.0-rc1", "v1.0.0"]
        );
        assert_eq!(selected_releases(releases, true).len(), 4);
    }
    #[test]
    fn storage_urls_escape_segments() {
        let url = url_segments("https://repo.example/raw", &["a/b", "x?y"]).unwrap();
        assert_eq!(url.as_str(), "https://repo.example/raw/a%2Fb/x%3Fy");
    }
    #[tokio::test]
    async fn checksum_and_size_limit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new().route("/", axum::routing::get(|| async { "abc" })),
            )
            .await
            .unwrap()
        });
        let url = format!("http://{address}");
        let response = Client::new().get(&url).send().await.unwrap();
        let (size, hash) = read_digest(response, None, 3).await.unwrap();
        assert_eq!(size, 3);
        assert_eq!(
            hash,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let response = Client::new().get(&url).send().await.unwrap();
        assert!(read_digest(response, None, 2).await.is_err());
        server.abort();
    }

    #[tokio::test]
    async fn mirror_fixture_and_commit_exact_bytes() {
        use axum::{
            Router,
            body::Bytes,
            extract::{Path, State},
            http::StatusCode,
            routing::get,
        };
        use std::{collections::HashMap, sync::Arc};
        use tokio::sync::Mutex;
        type Objects = Arc<Mutex<HashMap<String, Vec<u8>>>>;
        async fn read(
            State(objects): State<Objects>,
            Path(path): Path<String>,
        ) -> (StatusCode, Vec<u8>) {
            if path == "download" {
                return (StatusCode::OK, b"abc".to_vec());
            }
            match objects.lock().await.get(&path) {
                Some(v) => (StatusCode::OK, v.clone()),
                None => (StatusCode::NOT_FOUND, vec![]),
            }
        }
        async fn write(
            State(objects): State<Objects>,
            Path(path): Path<String>,
            headers: axum::http::HeaderMap,
            data: Bytes,
        ) -> StatusCode {
            if headers.get("authorization").and_then(|h| h.to_str().ok())
                != Some("Bearer scoped-token")
            {
                return StatusCode::UNAUTHORIZED;
            }
            objects.lock().await.insert(path, data.to_vec());
            StatusCode::CREATED
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let base = format!("http://{address}");
        let objects: Objects = Arc::new(Mutex::new(HashMap::new()));
        let app = Router::new()
            .route("/{*path}", get(read).put(write))
            .with_state(objects.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let temp = tempfile::tempdir().unwrap();
        let cfg: Config = serde_json::from_value(serde_json::json!({
            "public_base_url":"https://pkg.example","state_dir":temp.path(),
            "storage":{"base_url":format!("{base}/raw"),"prefix":"package-hub"},
            "sources":[{"repository":"org/repo","asset_patterns":["^app\\.exe$"]}],
            "oidc":{"audience":"https://pkg.example"}
        }))
        .unwrap();
        let store = Store::open(temp.path()).await.unwrap();
        let hub = Hub::new(cfg, store).unwrap();
        let source = hub.cfg.source("org/repo").unwrap();
        let release = r("v1.0.0", false);
        let good_digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let mut asset = ForgeAsset {
            id: 1,
            name: "app.exe".into(),
            size: 3,
            browser_download_url: "https://github.com/org/repo/releases/download/v1.0.0/app.exe"
                .into(),
            digest: Some(format!("sha256:{good_digest}")),
            state: Some("uploaded".into()),
        };
        assert!(source_download_url(source, &release.tag_name, &asset).is_ok());
        asset.browser_download_url = "https://evil.invalid/app.exe".into();
        assert!(source_download_url(source, &release.tag_name, &asset).is_err());
        let response = hub
            .client
            .get(format!("{base}/download"))
            .send()
            .await
            .unwrap();
        let mirrored = hub
            .store_response(source, &release, &asset, response, "scoped-token")
            .await
            .unwrap();
        assert_eq!(mirrored.sha256, good_digest);
        assert_eq!(objects.lock().await.values().next().unwrap(), b"abc");
        // Mirroring same content uses and verifies the existing immutable object.
        let response = hub
            .client
            .get(format!("{base}/download"))
            .send()
            .await
            .unwrap();
        hub.store_response(source, &release, &asset, response, "scoped-token")
            .await
            .unwrap();
        assert_eq!(objects.lock().await.len(), 1);
        let response = hub
            .client
            .get(format!("{base}/download"))
            .send()
            .await
            .unwrap();
        asset.digest = Some(format!("sha256:{}", "0".repeat(64)));
        assert!(
            hub.store_response(source, &release, &asset, response, "scoped-token")
                .await
                .is_err()
        );
        assert_eq!(objects.lock().await.len(), 1);
        let row = Release {
            repository: "org/repo".into(),
            name: "Demo".into(),
            tag: "v1.0.0".into(),
            version: "1.0.0".into(),
            prerelease: false,
            published_at: "".into(),
            source_url: "https://github.com/org/repo/releases/tag/v1.0.0".into(),
            artifacts: vec![mirrored],
            winget_identifier: None,
            icon_url: None,
            depends_on: vec![],
            install_methods: vec![],
        };
        crate::remote::commit(&hub.cfg, &hub.storage, "scoped-token", &row, &[row.clone()])
            .await
            .unwrap();
        assert_eq!(objects.lock().await.len(), 3);
        assert_eq!(
            crate::remote::load(&hub.cfg, &hub.storage).await.unwrap()[0].artifacts[0].sha256,
            good_digest
        );
        let native_source:Source=serde_json::from_value(serde_json::json!({
            "repository":"Furumi-stack/furumi-tui","asset_patterns":["^furumi-.*\\.pkg\\.tar\\.zst$"],
            "pacman_publish":{"package":"furumi","architecture":"x86_64"}
        })).unwrap();
        let native = native_source.pacman_publish.as_ref().unwrap();
        assert!(native.matches("v0.7.1", "furumi-0.7.1-1-x86_64.pkg.tar.zst"));
        assert!(!native.matches("v0.7.1", "other-0.7.1-1-x86_64.pkg.tar.zst"));
        assert!(!native.matches("v0.7.1", "furumi-0.7.0-1-x86_64.pkg.tar.zst"));
        assert!(!native.matches("v0.7.1-rc1", "furumi-0.7.1rc1-1-x86_64.pkg.tar.zst"));
        let native_release = r("v0.7.1", false);
        let native_asset = ForgeAsset {
            id: 2,
            name: "furumi-0.7.1-1-x86_64.pkg.tar.zst".into(),
            size: 3,
            browser_download_url: "".into(),
            digest: Some(format!("sha256:{good_digest}")),
            state: Some("uploaded".into()),
        };
        let url = format!("{base}/download");
        let mirrored = hub
            .store_response(
                &native_source,
                &native_release,
                &native_asset,
                hub.client.get(&url).send().await.unwrap(),
                "scoped-token",
            )
            .await
            .unwrap();
        assert!(mirrored.native_pacman_verified);
        let native_path = "repos/hexor-pacman/os/x86_64/furumi-0.7.1-1-x86_64.pkg.tar.zst";
        assert_eq!(objects.lock().await.get(native_path).unwrap(), b"abc");
        hub.store_response(
            &native_source,
            &native_release,
            &native_asset,
            hub.client.get(&url).send().await.unwrap(),
            "scoped-token",
        )
        .await
        .unwrap();
        objects
            .lock()
            .await
            .insert(native_path.into(), b"bad".to_vec());
        assert!(
            hub.store_response(
                &native_source,
                &native_release,
                &native_asset,
                hub.client.get(&url).send().await.unwrap(),
                "scoped-token"
            )
            .await
            .is_err()
        );
        server.abort();
    }

    #[test]
    fn furumi_gitea_two_component_tag_is_selected_without_old_signer_release() {
        let source: Source = serde_json::from_value(serde_json::json!({
            "repository":"Furumi/furumi_android",
            "forge":"gitea",
            "api_base_url":"https://gt.hexor.cy/api/v1",
            "min_version":"1.4",
            "asset_patterns":["^furumi-android-[0-9]+\\.[0-9]+\\.apk$"]
        }))
        .unwrap();
        let release:ForgeRelease=serde_json::from_value(serde_json::json!({
            "tag_name":"v1.4","draft":false,"prerelease":false,
            "published_at":"2026-11-24T00:00:00Z",
            "assets":[{"id":123,"name":"furumi-android-1.4.apk","size":1024,"browser_download_url":"https://gt.hexor.cy/Furumi/furumi_android/releases/download/v1.4/furumi-android-1.4.apk"}]
        })).unwrap();
        let mut releases = vec![
            release,
            r("v1.3", false),
            r("v1.4-rc1", true),
            r("v../1.4", false),
        ];
        releases.retain(|r| source.permits_tag(&r.tag_name));
        let selected = selected_releases(releases, false);
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].tag_name, "v1.4");
        assert_eq!(version(&selected[0]).unwrap().to_string(), "1.4.0");
        assert!(source.matches(&selected[0].assets[0].name));
        assert!(source_download_url(&source, "v1.4", &selected[0].assets[0]).is_ok());
        for tag in ["v01.4", "v1", "v1.4/../../x", "v1.4%2fx", "v1..4", "1.4"] {
            assert!(!safe_tag(tag));
        }
    }
}
