use crate::{
    config::{Config, safe_segment, safe_tag, valid_repository},
    model::Release,
};
use anyhow::{Context, Result, ensure};
use reqwest::{Client, StatusCode, header};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

const MAX_CATALOG: usize = 16 * 1024 * 1024;
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    schema: u8,
    releases: Vec<Release>,
}
pub fn path_url(base: &str, segments: &[&str]) -> Result<Url> {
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
fn index_url(cfg: &Config) -> Result<Url> {
    path_url(
        &cfg.storage.base_url,
        &[&cfg.storage.prefix, "catalog.json"],
    )
}
fn release_url(cfg: &Config, release: &Release, digest: &str) -> Result<Url> {
    let repo = release.repository.to_ascii_lowercase();
    let (owner, name) = repo.split_once('/').context("bad repo")?;
    path_url(
        &cfg.storage.base_url,
        &[
            &cfg.storage.prefix,
            owner,
            name,
            &release.tag,
            "manifests",
            &format!("{digest}.json"),
        ],
    )
}
pub fn validate_release(cfg: &Config, release: &Release) -> Result<()> {
    ensure!(
        valid_repository(&release.repository) && safe_tag(&release.tag),
        "invalid remote release"
    );
    ensure!(
        release.version == release.tag.trim_start_matches('v'),
        "remote version mismatch"
    );
    let repo = release.repository.to_ascii_lowercase();
    let (owner, name) = repo.split_once('/').context("bad repository")?;
    ensure!(!release.artifacts.is_empty(), "empty release manifest");
    for a in &release.artifacts {
        ensure!(
            safe_segment(&a.name)
                && a.sha256.len() == 64
                && a.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                && a.size > 0,
            "invalid remote artifact"
        );
        let expected = path_url(
            &cfg.storage.base_url,
            &[
                &cfg.storage.prefix,
                owner,
                name,
                &release.tag,
                &a.sha256,
                &a.name,
            ],
        )?;
        ensure!(
            a.url == expected.as_str(),
            "remote artifact escapes storage"
        );
    }
    Ok(())
}
async fn bytes(mut response: reqwest::Response) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            data.len().saturating_add(chunk.len()) <= MAX_CATALOG,
            "metadata exceeds size limit"
        );
        data.extend(chunk);
    }
    Ok(data)
}
pub async fn load(cfg: &Config, client: &Client) -> Result<Vec<Release>> {
    let response = client.get(index_url(cfg)?).send().await?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(Vec::new());
    }
    let index: Index = serde_json::from_slice(&bytes(response.error_for_status()?).await?)?;
    ensure!(index.schema == 1, "unsupported remote catalog schema");
    let mut seen = std::collections::HashSet::new();
    for r in &index.releases {
        validate_release(cfg, r)?;
        ensure!(
            seen.insert((&r.repository, &r.tag)),
            "duplicate releases in remote catalog"
        );
    }
    Ok(index.releases)
}
async fn write_verified(
    client: &Client,
    url: Url,
    payload: Vec<u8>,
    token: &str,
    immutable: bool,
) -> Result<()> {
    ensure!(payload.len() <= MAX_CATALOG, "metadata exceeds size limit");
    if immutable {
        let prior = client.get(url.clone()).send().await?;
        if prior.status() != StatusCode::NOT_FOUND {
            let previous = bytes(prior.error_for_status()?).await?;
            ensure!(previous == payload, "immutable release manifest differs");
            return Ok(());
        }
    }
    client
        .put(url.clone())
        .bearer_auth(token)
        .header(header::CONTENT_TYPE, "application/json")
        .body(payload.clone())
        .send()
        .await?
        .error_for_status()?;
    let stored = bytes(client.get(url).send().await?.error_for_status()?).await?;
    ensure!(stored == payload, "stored metadata readback mismatch");
    Ok(())
}
pub async fn commit(
    cfg: &Config,
    client: &Client,
    token: &str,
    release: &Release,
    releases: &[Release],
) -> Result<()> {
    validate_release(cfg, release)?;
    let manifest = serde_json::to_vec(release)?;
    let hash = hex::encode(Sha256::digest(&manifest));
    write_verified(
        client,
        release_url(cfg, release, &hash)?,
        manifest,
        token,
        true,
    )
    .await?;
    let index = Index {
        schema: 1,
        releases: releases.to_vec(),
    };
    write_verified(
        client,
        index_url(cfg)?,
        serde_json::to_vec(&index)?,
        token,
        false,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Artifact;
    use axum::{
        Router,
        body::Bytes,
        extract::{Path, State},
        http::StatusCode,
        routing::get,
    };
    use std::{collections::HashMap, sync::Arc};
    use tokio::sync::Mutex;

    #[tokio::test]
    async fn remote_catalog_restores_after_cache_loss() {
        type Objects = Arc<Mutex<HashMap<String, Vec<u8>>>>;
        async fn read(
            State(objects): State<Objects>,
            Path(path): Path<String>,
        ) -> (StatusCode, Vec<u8>) {
            match objects.lock().await.get(&path) {
                Some(v) => (StatusCode::OK, v.clone()),
                None => (StatusCode::NOT_FOUND, vec![]),
            }
        }
        async fn write(
            State(objects): State<Objects>,
            Path(path): Path<String>,
            data: Bytes,
        ) -> StatusCode {
            objects.lock().await.insert(path, data.to_vec());
            StatusCode::CREATED
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let objects: Objects = Arc::new(Mutex::new(HashMap::new()));
        let app = Router::new()
            .route("/{*path}", get(read).put(write))
            .with_state(objects.clone());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = format!("http://{address}/raw");
        let cfg: Config=serde_json::from_value(serde_json::json!({
            "public_base_url":"https://pkg.example","storage":{"base_url":base,"prefix":"package-hub"},
            "sources":[{"repository":"org/repo","asset_patterns":["^app\\.exe$"]}],
            "oidc":{"audience":"https://pkg.example"}
        })).unwrap();
        let sha = "a".repeat(64);
        let release = Release {
            repository: "org/repo".into(),
            name: "App".into(),
            tag: "v1.0.0".into(),
            version: "1.0.0".into(),
            prerelease: false,
            published_at: "".into(),
            source_url: "https://github.com/org/repo/releases/tag/v1.0.0".into(),
            winget_identifier: None,
            icon_url: None,
            depends_on: vec![],
            install_methods: vec![],
            artifacts: vec![Artifact {
                name: "app.exe".into(),
                url: format!("{base}/package-hub/org/repo/v1.0.0/{sha}/app.exe"),
                sha256: sha,
                size: 3,
                format: "exe".into(),
                platform: "windows".into(),
                architecture: "x64".into(),
                asset_id: Some(1),
                native_pacman_verified: false,
            }],
        };
        let client = Client::new();
        assert!(load(&cfg, &client).await.unwrap().is_empty());
        commit(&cfg, &client, "test", &release, &[release.clone()])
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let store = crate::store::Store::open(dir.path()).await.unwrap();
        assert!(store.all().await.is_empty());
        store
            .replace_all(load(&cfg, &client).await.unwrap())
            .await
            .unwrap();
        assert_eq!(store.all().await[0].tag, "v1.0.0");
        let new_cache = tempfile::tempdir().unwrap();
        let restored = crate::store::Store::open(new_cache.path()).await.unwrap();
        restored
            .replace_all(load(&cfg, &client).await.unwrap())
            .await
            .unwrap();
        assert_eq!(
            restored.all().await[0].artifacts[0].url,
            release.artifacts[0].url
        );
        assert_eq!(objects.lock().await.len(), 2); // only catalog + immutable metadata
        server.abort();
    }
}
