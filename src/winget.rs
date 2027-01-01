use crate::{
    config::Winget,
    import::Hub,
    model::{Artifact, Release},
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub const API_VERSION: &str = "1.0.0";
pub fn installer<'a>(w: &Winget, r: &'a Release) -> Option<&'a Artifact> {
    if r.prerelease && !w.include_prereleases {
        return None;
    }
    let pattern = Regex::new(&w.installer_pattern).ok()?;
    // REST 1.0 supports traditional installer files, not portable ZIP schema introduced later.
    let mut matches = r
        .artifacts
        .iter()
        .filter(|a| pattern.is_match(&a.name) && matches!(a.format.as_str(), "exe" | "msi"));
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(first)
}
pub async fn information() -> Json<Value> {
    Json(
        json!({"Data":{"SourceIdentifier":"Hexor.PackageHub","ServerSupportedVersions":[API_VERSION]}}),
    )
}
fn supported(headers: &HeaderMap) -> bool {
    headers
        .get("Version")
        .is_none_or(|h| h.to_str().is_ok_and(|v| v == API_VERSION))
}
fn error(status: StatusCode, message: &str) -> Response {
    (
        status,
        Json(json!([{"ErrorCode":status.as_u16(),"ErrorMessage":message}])),
    )
        .into_response()
}
#[derive(Default, Deserialize)]
pub struct ManifestQuery {
    #[serde(rename = "Version", alias = "version")]
    version: Option<String>,
    #[serde(rename = "Channel", alias = "channel")]
    channel: Option<String>,
}
fn version_row(w: &Winget, r: &Release, a: &Artifact) -> Value {
    let mut installer = json!({
        "Architecture": w.architecture, "InstallerType":w.installer_type,
        "InstallerUrl":a.url, "InstallerSha256":a.sha256.to_ascii_uppercase()
    });
    if let Some(p) = &w.product_code {
        installer["ProductCode"] = json!(p);
    }
    if let Some(s) = &w.scope {
        installer["Scope"] = json!(s);
    }
    json!({
        "PackageVersion":r.version,
        "DefaultLocale":{"PackageLocale":"en-US","Publisher":w.publisher,"PackageName":w.name,
            "License":w.license,"ShortDescription":w.short_description.as_deref().unwrap_or(&w.name),"PackageUrl":r.source_url},
        "Installers":[installer]
    })
}
async fn packages(hub: &Hub) -> BTreeMap<String, (Winget, Vec<Release>)> {
    let mut items: BTreeMap<String, (Winget, Vec<Release>)> = BTreeMap::new();
    for release in crate::public_releases(hub).await {
        let Some(w) = hub
            .cfg
            .source(&release.repository)
            .and_then(|s| s.winget.as_ref())
            .and_then(|w| w.for_release(release.prerelease))
        else {
            continue;
        };
        if installer(&w, &release).is_none() {
            continue;
        }
        items
            .entry(w.identifier.to_ascii_lowercase())
            .or_insert_with(|| (w.clone(), Vec::new()))
            .1
            .push(release);
    }
    for (_, versions) in items.values_mut() {
        versions.sort_by(|a, b| {
            crate::config::parse_version(&b.version).cmp(&crate::config::parse_version(&a.version))
        });
    }
    items
}
pub async fn manifest(
    State(hub): State<Hub>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(query): Query<ManifestQuery>,
) -> Response {
    if !supported(&headers) {
        return error(StatusCode::BAD_REQUEST, "Unsupported contract version");
    }
    if query.channel.as_ref().is_some_and(|c| !c.is_empty()) {
        return error(StatusCode::NOT_FOUND, "Channel not found");
    }
    let Some((w, versions)) = packages(&hub).await.remove(&id.to_ascii_lowercase()) else {
        return error(StatusCode::NOT_FOUND, "Package not found");
    };
    let result: Vec<_> = versions
        .iter()
        .filter(|r| query.version.as_ref().is_none_or(|v| &r.version == v))
        .filter_map(|r| installer(&w, r).map(|a| version_row(&w, r, a)))
        .collect();
    if result.is_empty() {
        return error(StatusCode::NOT_FOUND, "Version not found");
    }
    Json(json!({"Data":{"PackageIdentifier":w.identifier,"Versions":result}})).into_response()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SearchRequest {
    #[serde(default)]
    maximum_results: Option<usize>,
    #[serde(default)]
    fetch_all_manifests: bool,
    query: Option<RequestMatch>,
    #[serde(default)]
    inclusions: Vec<Filter>,
    #[serde(default)]
    filters: Vec<Filter>,
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RequestMatch {
    #[serde(rename = "KeyWord", alias = "Keyword")]
    keyword: String,
    match_type: String,
}
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Filter {
    package_match_field: String,
    request_match: RequestMatch,
}
fn edit_distance_at_most_one(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    let (a, b) = (a.as_bytes(), b.as_bytes());
    if a.len().abs_diff(b.len()) > 1 {
        return false;
    }
    let (mut i, mut j, mut edits) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        if a[i] == b[j] {
            i += 1;
            j += 1;
            continue;
        }
        edits += 1;
        if edits > 1 {
            return false;
        }
        if a.len() >= b.len() {
            i += 1;
        }
        if b.len() >= a.len() {
            j += 1;
        }
    }
    edits + usize::from(i < a.len() || j < b.len()) <= 1
}
fn matched(text: &str, request: &RequestMatch) -> bool {
    if request.match_type == "Exact" {
        return text == request.keyword;
    }
    let text = text.to_lowercase();
    let word = request.keyword.to_lowercase();
    match request.match_type.as_str() {
        "CaseInsensitive" => text == word,
        "StartsWith" => text.starts_with(&word),
        "Substring" => text.contains(&word),
        "Fuzzy" => edit_distance_at_most_one(&text, &word),
        "FuzzySubstring" => {
            text.contains(&word)
                || text
                    .split_whitespace()
                    .any(|w| edit_distance_at_most_one(w, &word))
        }
        "Wildcard" => {
            let pattern = format!(
                "^{}$",
                regex::escape(&word)
                    .replace("\\*", ".*")
                    .replace("\\?", ".")
            );
            Regex::new(&pattern).is_ok_and(|r| r.is_match(&text))
        }
        _ => false,
    }
}
fn filter_match(w: &Winget, f: &Filter) -> bool {
    match f.package_match_field.as_str() {
        "PackageIdentifier" => matched(&w.identifier, &f.request_match),
        "PackageName" => matched(&w.name, &f.request_match),
        "ProductCode" => w
            .product_code
            .as_deref()
            .is_some_and(|p| matched(p, &f.request_match)),
        // There is no moniker, tag, command or package family registered in this catalog.
        _ => false,
    }
}
fn matches(w: &Winget, request: &SearchRequest) -> bool {
    let query = request.query.as_ref().is_some_and(|q| {
        [&w.identifier, &w.name, &w.publisher]
            .iter()
            .any(|s| matched(s, q))
    });
    let inclusion = request.inclusions.iter().any(|i| filter_match(w, i));
    let any_predicates = request.query.is_some() || !request.inclusions.is_empty();
    (!any_predicates || query || inclusion || request.fetch_all_manifests)
        && request.filters.iter().all(|f| filter_match(w, f))
}
fn valid_predicate(m: &RequestMatch) -> bool {
    m.keyword.len() <= 255
        && matches!(
            m.match_type.as_str(),
            "Exact"
                | "CaseInsensitive"
                | "StartsWith"
                | "Substring"
                | "Wildcard"
                | "Fuzzy"
                | "FuzzySubstring"
        )
}
pub async fn search(
    State(hub): State<Hub>,
    headers: HeaderMap,
    Json(request): Json<SearchRequest>,
) -> Response {
    if !supported(&headers)
        || request.query.as_ref().is_some_and(|m| !valid_predicate(m))
        || request
            .inclusions
            .iter()
            .chain(&request.filters)
            .any(|f| !valid_predicate(&f.request_match))
    {
        return error(
            StatusCode::BAD_REQUEST,
            "Unsupported search predicate or contract",
        );
    }
    let mut result = Vec::new();
    for (w, versions) in packages(&hub).await.into_values() {
        if !matches(&w, &request) {
            continue;
        }
        let versions: Vec<_> = versions
            .iter()
            .map(|r| {
                let mut v = json!({"PackageVersion":r.version});
                if let Some(p) = &w.product_code {
                    v["ProductCodes"] = json!([p]);
                }
                v
            })
            .collect();
        result.push(json!({"PackageIdentifier":w.identifier,"PackageName":w.name,"Publisher":w.publisher,"Versions":versions}));
        if request
            .maximum_results
            .is_some_and(|n| n > 0 && result.len() >= n)
        {
            break;
        }
    }
    if result.is_empty() {
        StatusCode::NO_CONTENT.into_response()
    } else {
        Json(json!({"Data":result})).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn search_inclusion_or_query_and_filters() {
        let w:Winget=serde_json::from_value(json!({"identifier":"Hexor.Tsunagi","name":"Tsunagi","publisher":"Hexor","license":"MIT","architecture":"x64","installer_type":"inno","installer_pattern":"^.*\\.exe$"})).unwrap();
        let r:SearchRequest=serde_json::from_value(json!({"Query":{"KeyWord":"TSUN","MatchType":"Substring"},"Filters":[{"PackageMatchField":"PackageIdentifier","RequestMatch":{"KeyWord":"hexor.tsunagi","MatchType":"CaseInsensitive"}}]})).unwrap();
        assert!(matches(&w, &r));
        let r:SearchRequest=serde_json::from_value(json!({"Query":{"KeyWord":"TSUN","MatchType":"Substring"},"Filters":[{"PackageMatchField":"PackageIdentifier","RequestMatch":{"KeyWord":"bad","MatchType":"Exact"}}]})).unwrap();
        assert!(!matches(&w, &r));
        assert!(matched(
            "Tsunagi",
            &RequestMatch {
                keyword: "Tsu*gi".into(),
                match_type: "Wildcard".into()
            }
        ));
    }
}
