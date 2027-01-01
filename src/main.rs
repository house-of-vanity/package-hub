mod apps;
mod config;
mod containers;
mod import;
mod model;
mod oidc;
mod remote;
mod store;
mod winget;

use crate::{config::Config, import::Hub, model::Release, store::Store};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

pub(crate) fn release_install_methods(
    hub: &Hub,
    r: &Release,
    source: &config::Source,
) -> Vec<config::InstallMethod> {
    let mut methods = Vec::new();
    for configured in &source.install_methods {
        if configured.platform == "arch"
            && source.pacman_publish.is_some()
            && !r.artifacts.iter().any(|a| a.native_pacman_verified)
        {
            continue;
        }
        if (r.prerelease && !configured.include_prereleases)
            || (!r.prerelease && configured.prerelease_only)
        {
            continue;
        }
        let pattern = configured
            .asset_pattern
            .as_ref()
            .and_then(|p| regex::Regex::new(p).ok());
        let candidates: Vec<_> = r
            .artifacts
            .iter()
            .filter(|a| {
                pattern.as_ref().is_none_or(|p| p.is_match(&a.name))
                    && configured
                        .format
                        .as_ref()
                        .is_none_or(|format| a.format.eq_ignore_ascii_case(format))
            })
            .collect();
        if (configured.asset_pattern.is_some() || configured.format.is_some())
            && candidates.is_empty()
        {
            continue;
        }
        let mut method = configured.canonical();
        if let Some(command) = method.install_command.as_ref() {
            if command.contains("{asset}") {
                let [asset] = candidates.as_slice() else {
                    continue;
                };
                method.install_command = Some(command.replace("{asset}", &asset.name));
                if method.source_url.is_none() {
                    method.source_url = Some(asset.url.clone());
                }
            }
        }
        if method.source_url.is_none()
            && (configured.asset_pattern.is_some() || configured.format.is_some())
        {
            if let [asset] = candidates.as_slice() {
                method.source_url = Some(asset.url.clone());
            }
        }
        methods.push(method);
    }
    if let Some((w, artifact)) = source
        .winget
        .as_ref()
        .and_then(|w| w.for_release(r.prerelease))
        .and_then(|w| winget::installer(&w, r).map(|a| (w, a)))
    {
        let url = format!("{}/winget", hub.cfg.public_base_url.trim_end_matches('/'));
        methods.push(config::InstallMethod {
            platform: "windows".into(),
            label: if r.prerelease
                && source
                    .winget
                    .as_ref()
                    .is_some_and(|w| w.preview_identifier.is_some())
            {
                "WinGet (Preview)".into()
            } else {
                "WinGet".into()
            },
            setup_lines: vec![format!(
                "winget source add --name hexor-hub --arg {} --type Microsoft.Rest",
                url
            )],
            install_command: Some(format!(
                "winget install --id {} --source hexor-hub --exact --version {}",
                w.identifier, r.version
            )),
            source_url: Some(url),
            format: Some(artifact.format.clone()),
            asset_pattern: Some(w.installer_pattern.clone()),
            include_prereleases: w.include_prereleases,
            prerelease_only: r.prerelease
                && source
                    .winget
                    .as_ref()
                    .is_some_and(|w| w.preview_identifier.is_some()),
            components: vec![],
        });
    }
    methods
}
pub async fn public_releases(hub: &Hub) -> Vec<Release> {
    let mut output = Vec::new();
    for mut r in hub.db.all().await {
        let Some(source) = hub.cfg.source(&r.repository) else {
            continue;
        };
        // Config is authoritative for visibility. Protect against stale cache or removed policies.
        if remote::validate_release(&hub.cfg, &r).is_err() || !source.permits_tag(&r.tag) {
            continue;
        }
        r.artifacts.retain(|a| source.matches(&a.name));
        for artifact in &mut r.artifacts {
            if artifact.architecture == "unspecified"
                && crate::model::artifact_labels(&artifact.name).2 == "armhf"
            {
                artifact.architecture = "armhf".into();
            }
            if artifact.format == "deb" {
                artifact.platform = "debian".into();
            }
            if artifact.format == "pkg.tar.zst" {
                artifact.platform = "arch".into();
            }
        }
        if r.artifacts.is_empty() {
            continue;
        }
        r.name = source.name.clone().unwrap_or_else(|| {
            r.repository
                .split('/')
                .next_back()
                .unwrap_or("Package")
                .into()
        });
        r.icon_url = source.icon_url.clone();
        r.depends_on = source.depends_on.clone();
        r.winget_identifier = source
            .winget
            .as_ref()
            .and_then(|w| w.for_release(r.prerelease))
            .filter(|w| winget::installer(w, &r).is_some())
            .map(|w| w.identifier.clone());
        r.install_methods = release_install_methods(hub, &r, source);
        output.push(r);
    }
    output.sort_by(|a, b| {
        a.repository
            .cmp(&b.repository)
            .then_with(|| config::parse_version(&b.version).cmp(&config::parse_version(&a.version)))
    });
    output
}
async fn catalog(State(hub): State<Hub>) -> Json<Value> {
    let releases = public_releases(&hub).await;
    let applications = apps::applications(&hub, &releases);
    let sync = hub.sync.read().await;
    let containers = hub.containers.read().await.clone();
    let projects:Vec<_> = hub.cfg.sources.iter().map(|s| json!({"repository":s.repository,"name":s.name.as_deref().unwrap_or_else(||s.repository.split('/').next_back().unwrap_or("Package")),"source_url":s.home(),"description":s.description.as_ref().or_else(||s.winget.as_ref().and_then(|w|w.short_description.as_ref())),"icon_url":s.icon_url,"depends_on":s.depends_on,"install_methods":s.install_methods.iter().filter(|m| !(m.platform=="arch" && s.pacman_publish.is_some())).filter(|m| m.install_command.as_ref().is_none_or(|c| !c.contains("{asset}"))).map(config::InstallMethod::canonical).collect::<Vec<_>>()})).collect();
    Json(json!({"instance":{
        "version":env!("CARGO_PKG_VERSION"),
        "source_count":hub.cfg.sources.len(),
        "release_count":releases.len(),
        "artifact_count":releases.iter().map(|r|r.artifacts.len()).sum::<usize>(),
        "last_successful_sync":sync.last_successful_sync,
        "status":sync.status,
        "winget_source_url":format!("{}/winget",hub.cfg.public_base_url.trim_end_matches('/'))
    },"projects":projects,"releases":releases,"containers":containers,"component_schema":1,"applications":applications}))
}
async fn home() -> Html<&'static str> {
    Html(include_str!("../static/index.html"))
}
async fn health() -> Json<Value> {
    Json(json!({"status":"ok"}))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Publish {
    repository: String,
    tag: String,
}
async fn publish(State(hub): State<Hub>, headers: HeaderMap, Json(p): Json<Publish>) -> Response {
    if hub.sync.read().await.status == "demo" {
        return StatusCode::FORBIDDEN.into_response();
    }
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));
    let Some(token) = auth else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"OIDC bearer token required"})),
        )
            .into_response();
    };
    if oidc::validate(token, &hub.cfg, &p.repository, &p.tag)
        .await
        .is_err()
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error":"OIDC caller not authorized"})),
        )
            .into_response();
    }
    // Return success only after this exact release's verified remote index commit.
    match hub.import_tag(&p.repository, &p.tag).await {
        Ok(changed) => {
            Json(json!({"status":if changed {"published"} else {"unchanged"}})).into_response()
        }
        Err(_) => {
            tracing::warn!(repository=%p.repository,tag=%p.tag,"triggered import failed; retry or poll");
            (
                StatusCode::BAD_GATEWAY,
                Json(json!({"error":"publication failed; retry this tag"})),
            )
                .into_response()
        }
    }
}
fn app(hub: Hub) -> Router {
    Router::new()
        .route("/", get(home))
        .route("/healthz", get(health))
        .route("/readyz", get(health))
        .route("/api/v1/catalog", get(catalog))
        .route("/api/v1/releases", post(publish))
        .route("/winget/information", get(winget::information))
        .route("/winget/manifestSearch", post(winget::search))
        .route("/winget/packageManifests/{id}", get(winget::manifest))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(hub)
}
#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "package_hub=info".into()),
        )
        .init();
    let cfg = Config::load()?;
    if std::env::args().nth(1).as_deref() == Some("--check-config") {
        println!("Configuration valid: {} source(s)", cfg.sources.len());
        return Ok(());
    }
    let listener = tokio::net::TcpListener::bind(&cfg.listen)
        .await
        .context("listen")?;
    let demo = std::env::var("PACKAGE_HUB_DEMO_CATALOG").ok();
    let db = Store::open(&cfg.state_dir).await?;
    let hub = Hub::new(cfg, db)?;
    if let Some(path) = demo {
        ensure!(
            listener.local_addr()?.ip().is_loopback(),
            "demo catalog can only be served on loopback"
        );
        let sample: Vec<Release> = serde_json::from_slice(&tokio::fs::read(&path).await?)?;
        for release in &sample {
            remote::validate_release(&hub.cfg, release)?;
        }
        hub.db.replace_all(sample).await?;
        hub.sync.write().await.status = "demo";
        #[derive(Deserialize)]
        struct DemoContainer {
            image: String,
            tag: String,
            platforms: Vec<String>,
            updated_at: Option<String>,
            digest: Option<String>,
        }
        let fixture = std::path::Path::new(&path).with_file_name("demo-containers.json");
        if let Ok(bytes) = tokio::fs::read(fixture).await {
            let records: Vec<DemoContainer> = serde_json::from_slice(&bytes)?;
            let mut containers = hub.containers.write().await;
            for c in records {
                ensure!(config::safe_tag(&c.tag), "invalid demo container tag");
                if let Some(row) = containers.iter_mut().find(|r| r.image == c.image) {
                    row.version = c.tag.strip_prefix('v').map(str::to_owned);
                    row.pull_command =
                        Some(format!("docker pull docker.io/{}:{}", row.image, c.tag));
                    row.tag = Some(c.tag);
                    row.platforms = c.platforms;
                    row.updated_at = c.updated_at;
                    row.digest = c.digest;
                    row.status = "demo";
                }
            }
        }
    } else {
        let container_hub = hub.clone();
        tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(Duration::from_secs(container_hub.cfg.poll_interval_secs));
            loop {
                interval.tick().await;
                for (i, cfg) in container_hub.cfg.containers.iter().enumerate() {
                    match containers::resolve(cfg).await {
                        Ok(data) => container_hub.containers.write().await[i] = data,
                        Err(_) => {
                            container_hub.containers.write().await[i].status = "degraded";
                        }
                    }
                }
            }
        });
        let poll = hub.clone();
        tokio::spawn(async move {
            let mut interval =
                tokio::time::interval(Duration::from_secs(poll.cfg.poll_interval_secs));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                interval.tick().await;
                poll.poll().await;
            }
        });
    }
    tracing::info!(address=%listener.local_addr()?,"Package Hub listening");
    axum::serve(listener, app(hub))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Artifact;
    #[tokio::test]
    async fn actual_http_catalog_and_winget_contract() {
        http_catalog_contract(false).await;
    }
    #[tokio::test]
    async fn actual_http_preview_channel_keeps_stable_isolated() {
        http_catalog_contract(true).await;
    }
    async fn http_catalog_contract(allow_preview: bool) {
        let temp = tempfile::tempdir().unwrap();
        let mut cfg:Config=serde_json::from_value(json!({
            "public_base_url":"https://pkg.example","state_dir":temp.path(),"storage":{"base_url":"https://repo.example/raw","prefix":"package-hub"},
            "sources":[{"repository":"org/repo","asset_patterns":["^app\\.exe$"],
            "install_methods":[
                {"platform":"windows","label":"Local executable","asset_pattern":"^app\\.exe$","format":"exe","install_command":"./{asset}"},
                {"platform":"linux","label":"Missing DEB","asset_pattern":"^app\\.deb$","format":"deb","install_command":"sudo apt install ./{asset}"},
                {"platform":"android","label":"Preview feed","source_url":"https://fdroid.example/repo?fingerprint=test","include_prereleases":true}
            ],"winget":{"identifier":"Hexor.App","name":"Example App","publisher":"Hexor","license":"MIT","architecture":"x64","installer_type":"inno","installer_pattern":"^app\\.exe$"}}],
            "oidc":{"audience":"https://pkg.example"}
        })).unwrap();
        if allow_preview {
            let w = cfg.sources[0].winget.as_mut().unwrap();
            w.preview_identifier = Some("Hexor.App.Preview".into());
            w.product_code = Some("{stable-product}_is1".into());
        }
        cfg.validate().unwrap();
        let db = Store::open(temp.path()).await.unwrap();
        let sha = "a".repeat(64);
        let release = Release {
            repository: "org/repo".into(),
            name: "Example".into(),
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
                url: format!("https://repo.example/raw/package-hub/org/repo/v1.0.0/{sha}/app.exe"),
                sha256: sha.clone(),
                size: 3,
                format: "exe".into(),
                platform: "windows".into(),
                architecture: "x64".into(),
                asset_id: Some(1),
                native_pacman_verified: false,
            }],
        };
        let mut preview = release.clone();
        preview.tag = "v1.1.0-rc1".into();
        preview.version = "1.1.0-rc1".into();
        preview.prerelease = true;
        preview.artifacts[0].url = preview.artifacts[0].url.replace("/v1.0.0/", "/v1.1.0-rc1/");
        db.replace_all(vec![release, preview]).await.unwrap();
        let hub = Hub::new(cfg, db).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app(hub)).await.unwrap() });
        let client = reqwest::Client::new();
        let base = format!("http://{addr}");
        let info: Value = client
            .get(format!("{base}/winget/information"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(info["Data"]["ServerSupportedVersions"][0], "1.0.0");
        let search:Value=client.post(format!("{base}/winget/manifestSearch")).header("Version","1.0.0")
            .json(&json!({"Inclusions":[{"PackageMatchField":"PackageIdentifier","RequestMatch":{"KeyWord":"Hexor.App","MatchType":"CaseInsensitive"}}]}))
            .send().await.unwrap().json().await.unwrap();
        assert_eq!(search["Data"][0]["PackageIdentifier"], "Hexor.App");
        let empty = client
            .post(format!("{base}/winget/manifestSearch"))
            .json(&json!({"Query":{"KeyWord":"nothing","MatchType":"Exact"}}))
            .send()
            .await
            .unwrap();
        assert_eq!(empty.status(), StatusCode::NO_CONTENT);
        let manifest: Value = client
            .get(format!(
                "{base}/winget/packageManifests/Hexor.App?Version=1.0.0"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            manifest["Data"]["Versions"][0]["Installers"][0]["InstallerSha256"],
            sha.to_uppercase()
        );
        let catalog: Value = client
            .get(format!("{base}/api/v1/catalog"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(catalog["instance"]["artifact_count"], 2);
        let stable = catalog["releases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["prerelease"] == false)
            .unwrap();
        let preview = catalog["releases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["prerelease"] == true)
            .unwrap();
        let preview_methods = preview["install_methods"].as_array().unwrap();
        assert_eq!(preview_methods[0]["label"], "Preview feed");
        if allow_preview {
            assert_eq!(preview_methods.len(), 2);
            assert_eq!(preview["winget_identifier"], "Hexor.App.Preview");
            assert!(preview_methods.iter().any(|m|m["install_command"]=="winget install --id Hexor.App.Preview --source hexor-hub --exact --version 1.1.0-rc1"));
            let preview_manifest: Value = client
                .get(format!(
                    "{base}/winget/packageManifests/Hexor.App.Preview?Version=1.1.0-rc1"
                ))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(
                preview_manifest["Data"]["Versions"][0]["PackageVersion"],
                "1.1.0-rc1"
            );
            assert_eq!(
                preview_manifest["Data"]["Versions"][0]["Installers"][0]["InstallerSha256"],
                sha.to_uppercase()
            );
            assert!(
                preview_manifest["Data"]["Versions"][0]["Installers"][0]["ProductCode"].is_null()
            );
            assert_eq!(
                manifest["Data"]["Versions"][0]["Installers"][0]["ProductCode"],
                "{stable-product}_is1"
            );
            let stable_no_rc = client
                .get(format!(
                    "{base}/winget/packageManifests/Hexor.App?Version=1.1.0-rc1"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(stable_no_rc.status(), StatusCode::NOT_FOUND);
            let preview_no_stable = client
                .get(format!(
                    "{base}/winget/packageManifests/Hexor.App.Preview?Version=1.0.0"
                ))
                .send()
                .await
                .unwrap();
            assert_eq!(preview_no_stable.status(), StatusCode::NOT_FOUND);
            let stable_all: Value = client
                .get(format!("{base}/winget/packageManifests/Hexor.App"))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(stable_all["Data"]["Versions"].as_array().unwrap().len(), 1);
            let search:Value=client.post(format!("{base}/winget/manifestSearch")).header("Version","1.0.0")
              .json(&json!({"Inclusions":[{"PackageMatchField":"PackageIdentifier","RequestMatch":{"KeyWord":"Hexor.App.Preview","MatchType":"CaseInsensitive"}}]}))
              .send().await.unwrap().json().await.unwrap();
            assert_eq!(search["Data"][0]["PackageIdentifier"], "Hexor.App.Preview");
        } else {
            assert_eq!(preview_methods.len(), 1);
            assert!(preview["winget_identifier"].is_null());
        }
        let methods = stable["install_methods"].as_array().unwrap();
        assert_eq!(methods.len(), 3);
        assert!(methods.iter().any(|m| m["install_command"] == "./app.exe"
            && m["source_url"].as_str().unwrap().ends_with("/app.exe")));
        assert!(methods.iter().any(|m| m["install_command"]
            == "winget install --id Hexor.App --source hexor-hub --exact --version 1.0.0"));
        assert!(!methods.iter().any(|m| m["label"] == "Missing DEB"));
        let unauthorized = client
            .post(format!("{base}/api/v1/releases"))
            .json(&json!({"repository":"org/repo","tag":"v1.0.0"}))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
        server.abort();
    }
}
