use crate::config::{ContainerConfig, parse_version};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Clone, Debug, Serialize)]
pub struct ContainerInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub image: String,
    pub source_url: String,
    pub depends_on: Vec<String>,
    pub tag: Option<String>,
    pub version: Option<String>,
    pub digest: Option<String>,
    pub updated_at: Option<String>,
    pub pull_command: Option<String>,
    pub platforms: Vec<String>,
    pub status: &'static str,
}
impl ContainerInfo {
    pub fn initial(c: &ContainerConfig) -> Self {
        Self {
            name: c.name.clone(),
            description: c.description.clone(),
            image: c.image.clone(),
            source_url: c.source_url.clone(),
            depends_on: c.depends_on.clone(),
            tag: None,
            version: None,
            digest: None,
            updated_at: None,
            pull_command: None,
            platforms: vec![],
            status: "starting",
        }
    }
}
#[derive(Deserialize)]
struct Tags {
    results: Vec<Tag>,
}
#[derive(Deserialize)]
struct Tag {
    name: String,
    digest: Option<String>,
    last_updated: Option<String>,
    #[serde(default)]
    images: Vec<Image>,
}
#[derive(Deserialize)]
struct Image {
    os: Option<String>,
    architecture: Option<String>,
}
fn select(tags: Vec<Tag>) -> Option<Tag> {
    tags.into_iter()
        .filter(|t| {
            t.name
                .strip_prefix('v')
                .and_then(parse_version)
                .is_some_and(|v| v.pre.is_empty())
        })
        .max_by(|a, b| {
            a.name
                .strip_prefix('v')
                .and_then(parse_version)
                .cmp(&b.name.strip_prefix('v').and_then(parse_version))
        })
}
pub async fn resolve(c: &ContainerConfig) -> Result<ContainerInfo> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(20))
        .user_agent("package-hub/0.1")
        .build()?;
    let mut tags = Vec::new();
    for page in 1..=3 {
        let page_data: Tags = client
            .get(format!(
                "https://hub.docker.com/v2/repositories/{}/tags/",
                c.image
            ))
            .query(&[("page_size", 100), ("page", page)])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let n = page_data.results.len();
        tags.extend(page_data.results);
        if n < 100 {
            break;
        }
    }
    let tag = select(tags).ok_or_else(|| anyhow::anyhow!("no stable container version"))?;
    ensure!(crate::config::safe_tag(&tag.name), "unsafe tag");
    let mut out = ContainerInfo::initial(c);
    let mut platforms: Vec<_> = tag
        .images
        .iter()
        .filter_map(|i| match (&i.os, &i.architecture) {
            (Some(os), Some(arch)) if os != "unknown" && arch != "unknown" => {
                Some(format!("{os}/{arch}"))
            }
            _ => None,
        })
        .collect();
    platforms.sort();
    platforms.dedup();
    out.platforms = platforms;
    out.version = tag.name.strip_prefix('v').map(str::to_owned);
    out.pull_command = Some(format!("docker pull docker.io/{}:{}", c.image, tag.name));
    out.digest = tag.digest.filter(|d| {
        d.strip_prefix("sha256:")
            .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
    });
    out.updated_at = tag.last_updated;
    out.tag = Some(tag.name);
    out.status = "ready";
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chooses_latest_stable_version_not_latest_or_buildcache() {
        let tags:Tags=serde_json::from_value(serde_json::json!({"results":[{"name":"latest"},{"name":"buildcache"},{"name":"v0.17.4"},{"name":"v0.17.3"},{"name":"v2.0.0-rc1"}]})).unwrap();
        assert_eq!(select(tags.results).unwrap().name, "v0.17.4");
    }
}
