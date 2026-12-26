//! Application/component projection over immutable, verified release records.
//! Configuration declares identity and packaging semantics; filenames identify
//! only artifacts selected by explicit anchored rules, never guessed dependencies.
use crate::{
    config::{Config, InstallMethod, Source},
    import::Hub,
    model::{Artifact, Release},
};
use anyhow::{Result, ensure};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationConfig {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
    pub primary_component: String,
    pub components: Vec<ComponentConfig>,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentConfig {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub requires: Vec<ComponentRequirement>,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(deny_unknown_fields)]
pub struct ComponentRef {
    pub application: String,
    pub component: String,
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentRequirement {
    pub application: String,
    pub component: String,
    #[serde(default)]
    pub same_version: bool,
}
impl ComponentRequirement {
    fn reference(&self) -> ComponentRef {
        ComponentRef {
            application: self.application.clone(),
            component: self.component.clone(),
        }
    }
}
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRule {
    pub asset_pattern: String,
    #[serde(default)]
    pub tag_pattern: Option<String>,
    /// Relative component IDs provided by this one artifact. Multiple IDs mean
    /// the package bundles those components; its bytes are not duplicated on disk.
    pub provides: Vec<String>,
    #[serde(default)]
    pub native_dependencies: Vec<ComponentRef>,
    #[serde(default)]
    pub note: Option<String>,
}
const UNCLASSIFIED: &str = "unclassified";
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id != UNCLASSIFIED
        && id.bytes().next().is_some_and(|c| c.is_ascii_lowercase())
        && id
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}
fn valid_caption(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.chars().count() <= max && !value.chars().any(char::is_control)
}
fn component_ref(app: &str, component: &str) -> ComponentRef {
    ComponentRef {
        application: app.into(),
        component: component.into(),
    }
}
fn metadata(name: &str, description: Option<&str>, icon: Option<&str>) -> Result<()> {
    ensure!(
        valid_caption(name, 120),
        "invalid application/component name"
    );
    ensure!(
        description.is_none_or(|d| valid_caption(d, 240)),
        "invalid application/component description"
    );
    if let Some(icon) = icon {
        crate::config::valid_url(icon, false)?;
    }
    Ok(())
}
/// Explicit identities and requirements are checked at config load. Existing
/// legacy repository relationships stay backwards compatible and are not
/// interpreted as package-manager constraints.
pub fn validate(cfg: &Config) -> Result<()> {
    let mut apps = HashMap::new();
    let mut components = HashMap::new();
    ensure!(
        cfg.applications.len() <= 256,
        "too many explicit applications"
    );
    for app in &cfg.applications {
        ensure!(
            valid_id(&app.id) && apps.insert(app.id.as_str(), app).is_none(),
            "invalid or duplicate application ID"
        );
        metadata(
            &app.name,
            app.description.as_deref(),
            app.icon_url.as_deref(),
        )?;
        ensure!(
            !app.components.is_empty() && app.components.len() <= 64,
            "invalid component count"
        );
        for c in &app.components {
            let key = component_ref(&app.id, &c.id);
            ensure!(
                valid_id(&c.id) && components.insert(key, c).is_none(),
                "invalid or duplicate component ID"
            );
            metadata(&c.name, c.description.as_deref(), c.icon_url.as_deref())?;
        }
        ensure!(
            components.contains_key(&component_ref(&app.id, &app.primary_component)),
            "unknown primary component"
        );
    }
    ensure!(components.len() <= 1024, "too many components");
    for (id, component) in &components {
        let mut seen = HashSet::new();
        for dep in &component.requires {
            let target = dep.reference();
            ensure!(
                &target != id && components.contains_key(&target) && seen.insert(target),
                "unknown, duplicate or self component dependency"
            );
        }
    }
    // Iterative topological walk, rejecting inter-application dependency cycles.
    let mut resolved = HashSet::new();
    loop {
        let previous = resolved.len();
        for (key, c) in &components {
            if c.requires.iter().all(|d| resolved.contains(&d.reference())) {
                resolved.insert(key.clone());
            }
        }
        if previous == resolved.len() {
            break;
        }
    }
    ensure!(
        resolved.len() == components.len(),
        "component dependency cycle"
    );
    let mut mapped = HashSet::new();
    for source in &cfg.sources {
        let Some(app) = source.application.as_deref() else {
            ensure!(
                source.component.is_none()
                    && source.artifact_components.is_empty()
                    && source
                        .install_methods
                        .iter()
                        .all(|m| m.components.is_empty()),
                "component mapping requires explicit application"
            );
            continue;
        };
        ensure!(apps.contains_key(app), "unknown source application");
        ensure!(
            source.component.is_some() || !source.artifact_components.is_empty(),
            "source needs a component or artifact rules"
        );
        let mut source_components = HashSet::new();
        if let Some(c) = &source.component {
            let key = component_ref(app, c);
            ensure!(components.contains_key(&key), "unknown source component");
            source_components.insert(c.as_str());
            mapped.insert(key);
        }
        for rule in &source.artifact_components {
            crate::config::check_pattern(&rule.asset_pattern)?;
            if let Some(tag) = &rule.tag_pattern {
                crate::config::check_pattern(tag)?;
            }
            ensure!(
                rule.note.as_deref().is_none_or(|n| valid_caption(n, 240)),
                "invalid packaging note"
            );
            ensure!(!rule.provides.is_empty(), "empty artifact provides");
            let mut provided = HashSet::new();
            for c in &rule.provides {
                let key = component_ref(app, c);
                ensure!(
                    components.contains_key(&key) && provided.insert(key.clone()),
                    "unknown or duplicate artifact component"
                );
                source_components.insert(c.as_str());
                mapped.insert(key);
            }
            let mut native_seen = HashSet::new();
            for d in &rule.native_dependencies {
                ensure!(
                    components.contains_key(d) && !provided.contains(d) && native_seen.insert(d),
                    "unknown, bundled or duplicate native dependency"
                );
                ensure!(
                    provided
                        .iter()
                        .any(|p| components[p].requires.iter().any(|r| r.reference() == *d)),
                    "native dependency must be declared by a provided component"
                );
            }
        }
        for method in &source.install_methods {
            let mut seen = HashSet::new();
            ensure!(
                method
                    .components
                    .iter()
                    .all(|c| source_components.contains(c.as_str()) && seen.insert(c)),
                "install method references unmapped component"
            );
        }
    }
    ensure!(
        mapped.len() == components.len(),
        "component has no configured import source"
    );
    Ok(())
}

#[derive(Clone, Debug, Serialize)]
pub struct DependencyView {
    pub application: String,
    pub component: String,
    pub name: String,
    pub same_version: bool,
}
impl DependencyView {
    fn reference(&self) -> ComponentRef {
        component_ref(&self.application, &self.component)
    }
}
#[derive(Clone, Debug, Serialize)]
pub struct ArtifactDependency {
    #[serde(flatten)]
    pub dependency: DependencyView,
    /// bundled: provided by this file; native: separately provided, resolved
    /// by the native package manager; external: install separately as instructed.
    pub relationship: &'static str,
}
#[derive(Clone, Debug, Serialize)]
pub struct ComponentArtifact {
    #[serde(flatten)]
    pub artifact: Artifact,
    pub provides: Vec<ComponentRef>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub requires: Vec<ArtifactDependency>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub packaging_note: Option<String>,
}
#[derive(Clone, Debug, Serialize)]
pub struct ComponentRelease {
    pub repository: String,
    pub tag: String,
    pub version: String,
    pub prerelease: bool,
    pub published_at: String,
    pub source_url: String,
    pub artifacts: Vec<ComponentArtifact>,
    pub winget_identifier: Option<String>,
    pub install_methods: Vec<InstallMethod>,
}
#[derive(Clone, Debug, Serialize)]
pub struct ComponentView {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub icon_url: Option<String>,
    pub repositories: Vec<String>,
    pub requires: Vec<DependencyView>,
    pub releases: Vec<ComponentRelease>,
}
#[derive(Clone, Debug, Serialize)]
pub struct ApplicationView {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub icon_url: Option<String>,
    pub primary_component: String,
    pub components: Vec<ComponentView>,
}
#[derive(Clone, Debug)]
struct Classification {
    provides: Vec<ComponentRef>,
    native_dependencies: Vec<ComponentRef>,
    note: Option<String>,
}
fn implicit_id(source: &Source) -> String {
    source.repository.to_ascii_lowercase()
}
fn app_id(source: &Source) -> String {
    source
        .application
        .clone()
        .unwrap_or_else(|| implicit_id(source))
}
fn source_name(source: &Source) -> String {
    source.name.clone().unwrap_or_else(|| {
        source
            .repository
            .split('/')
            .next_back()
            .unwrap_or("Package")
            .into()
    })
}
fn source_description(source: &Source) -> Option<String> {
    source.description.clone().or_else(|| {
        source
            .winget
            .as_ref()
            .and_then(|w| w.short_description.clone())
    })
}
fn rule_matches(rule: &ArtifactRule, tag: &str, name: &str) -> bool {
    Regex::new(&rule.asset_pattern).is_ok_and(|p| p.is_match(name))
        && rule
            .tag_pattern
            .as_ref()
            .is_none_or(|t| Regex::new(t).is_ok_and(|p| p.is_match(tag)))
}
fn classify(source: &Source, tag: &str, name: &str) -> Classification {
    let application = app_id(source);
    if source.application.is_none() {
        return Classification {
            provides: vec![component_ref(&application, "main")],
            native_dependencies: vec![],
            note: None,
        };
    }
    let matches: Vec<_> = source
        .artifact_components
        .iter()
        .filter(|r| rule_matches(r, tag, name))
        .collect();
    let (provides, native_dependencies, note) = match matches.as_slice() {
        [rule] => (
            rule.provides
                .iter()
                .map(|c| component_ref(&application, c))
                .collect(),
            rule.native_dependencies.clone(),
            rule.note.clone(),
        ),
        [] if source.component.is_some() => (
            vec![component_ref(
                &application,
                source.component.as_deref().unwrap(),
            )],
            vec![],
            None,
        ),
        [] => (
            vec![],
            vec![],
            Some("No component mapping for this artifact. Direct download only.".into()),
        ),
        _ => (
            vec![],
            vec![],
            Some("Ambiguous component mapping. Direct download only.".into()),
        ),
    };
    Classification {
        provides,
        native_dependencies,
        note,
    }
}
fn dependency_names(cfg: &Config, requirement: &ComponentRequirement) -> DependencyView {
    let name = cfg
        .applications
        .iter()
        .find(|a| a.id == requirement.application)
        .and_then(|a| a.components.iter().find(|c| c.id == requirement.component))
        .map(|c| c.name.clone())
        .unwrap_or_else(|| requirement.component.clone());
    DependencyView {
        application: requirement.application.clone(),
        component: requirement.component.clone(),
        name,
        same_version: requirement.same_version,
    }
}
fn legacy_requirements(cfg: &Config, source: &Source) -> Vec<DependencyView> {
    source
        .depends_on
        .iter()
        .filter(|d| *d != &source.repository)
        .map(|d| {
            let target = cfg.source(d);
            let application = target.map(app_id).unwrap_or_else(|| d.to_ascii_lowercase());
            let component = cfg
                .applications
                .iter()
                .find(|a| a.id == application)
                .map(|a| a.primary_component.clone())
                .unwrap_or_else(|| "main".into());
            DependencyView {
                application,
                component,
                name: target.map(source_name).unwrap_or_else(|| d.clone()),
                same_version: false,
            }
        })
        .collect()
}
fn method_applies(source: &Source, component: &str, r: &Release, method: &InstallMethod) -> bool {
    if component == UNCLASSIFIED {
        return false;
    }
    if source.application.is_none() {
        return true;
    }
    let scoped = if !method.components.is_empty() {
        method.components.iter().any(|c| c == component)
    } else if method.asset_pattern.is_some() || method.format.is_some() {
        true
    } else {
        source.component.as_deref() == Some(component)
    };
    if !scoped {
        return false;
    }
    // A platform-specific instruction is only advertised when this component has
    // a real matching platform artifact. "other" is a platform-neutral method.
    let p = method.canonical().platform;
    p == "other"
        || r.artifacts
            .iter()
            .any(|a| a.platform == p || (p == "macos" && a.platform == "darwin"))
}
fn assigned(source: &Source, id: &str) -> bool {
    source.component.as_deref() == Some(id)
        || source
            .artifact_components
            .iter()
            .any(|r| r.provides.iter().any(|c| c == id))
}
/// Additive, read-only catalog projection. Never writes or changes legacy
/// release records, mirror paths, package manager identifiers or checksums.
pub fn applications(hub: &Hub, releases: &[Release]) -> Vec<ApplicationView> {
    let cfg = &hub.cfg;
    let mut output = BTreeMap::new();
    for app in &cfg.applications {
        let components = app
            .components
            .iter()
            .map(|c| ComponentView {
                id: c.id.clone(),
                name: c.name.clone(),
                description: c.description.clone(),
                icon_url: c.icon_url.clone(),
                repositories: cfg
                    .sources
                    .iter()
                    .filter(|s| s.application.as_deref() == Some(&app.id) && assigned(s, &c.id))
                    .map(|s| s.repository.clone())
                    .collect(),
                requires: c
                    .requires
                    .iter()
                    .map(|r| dependency_names(cfg, r))
                    .collect(),
                releases: vec![],
            })
            .collect();
        output.insert(
            app.id.clone(),
            ApplicationView {
                id: app.id.clone(),
                name: app.name.clone(),
                description: app.description.clone(),
                icon_url: app.icon_url.clone(),
                primary_component: app.primary_component.clone(),
                components,
            },
        );
    }
    for source in &cfg.sources {
        if source.application.is_some() {
            continue;
        }
        let id = implicit_id(source);
        let name = source_name(source);
        let description = source_description(source);
        output.insert(
            id.clone(),
            ApplicationView {
                id,
                name: name.clone(),
                description: description.clone(),
                icon_url: source.icon_url.clone(),
                primary_component: "main".into(),
                components: vec![ComponentView {
                    id: "main".into(),
                    name,
                    description,
                    icon_url: source.icon_url.clone(),
                    repositories: vec![source.repository.clone()],
                    requires: legacy_requirements(cfg, source),
                    releases: vec![],
                }],
            },
        );
    }
    for release in releases {
        let Some(source) = cfg.source(&release.repository) else {
            continue;
        };
        let Some(app) = output.get_mut(&app_id(source)) else {
            continue;
        };
        let mut groups: BTreeMap<String, Vec<(&Artifact, Classification)>> = BTreeMap::new();
        for artifact in &release.artifacts {
            let classification = classify(source, &release.tag, &artifact.name);
            if classification.provides.is_empty() {
                groups
                    .entry(UNCLASSIFIED.into())
                    .or_default()
                    .push((artifact, classification));
            } else {
                for key in &classification.provides {
                    groups
                        .entry(key.component.clone())
                        .or_default()
                        .push((artifact, classification.clone()));
                }
            }
        }
        for (id, group) in groups {
            if id == UNCLASSIFIED && !app.components.iter().any(|c| c.id == id) {
                app.components.push(ComponentView {
                    id: id.clone(),
                    name: "Other files".into(),
                    description: Some(
                        "Unclassified release artifacts. Direct download only.".into(),
                    ),
                    icon_url: None,
                    repositories: vec![],
                    requires: vec![],
                    releases: vec![],
                });
            }
            let Some(component) = app.components.iter_mut().find(|c| c.id == id) else {
                continue;
            };
            if !component.repositories.contains(&release.repository) {
                component.repositories.push(release.repository.clone());
            }
            let mut scoped = release.clone();
            scoped.artifacts = group.iter().map(|(a, _)| (*a).clone()).collect();
            let methods = if id == UNCLASSIFIED {
                vec![]
            } else if source.application.is_none() {
                release.install_methods.clone()
            } else {
                crate::release_install_methods(hub, &scoped, source)
                    .into_iter()
                    .filter(|m| method_applies(source, &id, &scoped, m))
                    .collect()
            };
            let artifacts = group
                .into_iter()
                .map(|(artifact, classification)| {
                    let requires = component
                        .requires
                        .iter()
                        .map(|d| {
                            let key = d.reference();
                            let relationship = if classification.provides.contains(&key) {
                                "bundled"
                            } else if classification.native_dependencies.contains(&key) {
                                "native"
                            } else {
                                "external"
                            };
                            ArtifactDependency {
                                dependency: d.clone(),
                                relationship,
                            }
                        })
                        .collect();
                    ComponentArtifact {
                        artifact: artifact.clone(),
                        provides: classification.provides,
                        requires,
                        packaging_note: classification.note,
                    }
                })
                .collect();
            let winget_identifier = source
                .winget
                .as_ref()
                .filter(|w| crate::winget::installer(w, &scoped).is_some() && id != UNCLASSIFIED)
                .map(|w| w.identifier.clone());
            component.releases.push(ComponentRelease {
                repository: release.repository.clone(),
                tag: release.tag.clone(),
                version: release.version.clone(),
                prerelease: release.prerelease,
                published_at: release.published_at.clone(),
                source_url: release.source_url.clone(),
                artifacts,
                winget_identifier,
                install_methods: methods,
            });
        }
    }
    let mut apps: Vec<_> = output.into_values().collect();
    apps.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });
    apps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::artifact_labels, store::Store};

    fn cfg() -> Config {
        serde_json::from_str(include_str!("../examples/demo-config.json")).unwrap()
    }
    fn ids(c: &Classification) -> Vec<&str> {
        c.provides.iter().map(|x| x.component.as_str()).collect()
    }
    #[test]
    fn explicit_graph_rejects_unknown_identities_cycles_and_overlap_without_guessing() {
        let c = cfg();
        c.validate().unwrap();
        let mut unknown = cfg();
        unknown.applications[0].components[1].requires[0].component = "missing".into();
        assert!(unknown.validate().is_err());
        let mut duplicate = cfg();
        duplicate.applications[0].components[1].id = "agent".into();
        assert!(duplicate.validate().is_err());
        let mut cycle = cfg();
        cycle.applications[0].components[0]
            .requires
            .push(ComponentRequirement {
                application: "tsunagi".into(),
                component: "gui".into(),
                same_version: true,
            });
        assert!(cycle.validate().is_err());
        let mut cross_cycle = cfg();
        cross_cycle.applications[0].components[0]
            .requires
            .push(ComponentRequirement {
                application: "buddy".into(),
                component: "platform".into(),
                same_version: false,
            });
        cross_cycle.applications[1].components[0]
            .requires
            .push(ComponentRequirement {
                application: "tsunagi".into(),
                component: "agent".into(),
                same_version: false,
            });
        assert!(cross_cycle.validate().is_err());
        let mut bad_rule = cfg();
        bad_rule.sources[0].artifact_components[0]
            .provides
            .push("missing".into());
        assert!(bad_rule.validate().is_err());
        let mut bad_method = cfg();
        bad_method.sources[0].install_methods[0].components = vec!["missing".into()];
        assert!(bad_method.validate().is_err());
        let mut ambiguous = c.sources[0].clone();
        ambiguous
            .artifact_components
            .push(ambiguous.artifact_components[0].clone());
        let ambiguous = classify(&ambiguous, "v2.0.1", "tsunagi-setup-2.0.1-x86_64.exe");
        assert!(ambiguous.provides.is_empty());
        assert!(ambiguous.note.unwrap().contains("Ambiguous"));
    }
    #[test]
    fn actual_tsunagi_targets_and_bundles_are_not_guessed() {
        let cfg = cfg();
        let source = cfg.source("house-of-vanity/tsunagi").unwrap();
        for name in [
            "tsunagi-setup-2.0.1-x86_64.exe",
            "tsunagi-windows-x86_64-2.0.1.zip",
            "tsunagi-macos-aarch64-2.0.1.tar.gz",
            "tsunagi-linux-x86_64-2.0.1.tar.gz",
            "tsunagi-android-2.0.1-arm64-v8a.apk",
            "tsunagi-gui_2.0.1_amd64.deb",
        ] {
            let c = classify(source, "v2.0.1", name);
            assert_eq!(ids(&c), ["agent", "gui"], "{name}");
            assert!(c.native_dependencies.is_empty(), "{name}");
        }
        for name in [
            "tsunagi-linux-aarch64-2.0.1.tar.gz",
            "tsunagi-linux-armv7-2.0.1.tar.gz",
            "tsunagi_2.0.1_arm64.deb",
            "tsunagi-freebsd-amd64-2.0.1.pkg",
            "tsunagi-2.0.1-1-aarch64.pkg.tar.zst",
        ] {
            let c = classify(source, "v2.0.1", name);
            assert_eq!(ids(&c), ["agent"], "{name}");
        }
        let c = classify(source, "v2.0.1", "tsunagi-gui-2.0.1-1-x86_64.pkg.tar.zst");
        assert_eq!(ids(&c), ["gui"]);
        assert_eq!(c.native_dependencies, [component_ref("tsunagi", "agent")]);
        let old = classify(
            source,
            "v1.0.3-rc1",
            "tsunagi-gui-1.0.3rc1-1-x86_64.pkg.tar.zst",
        );
        assert_eq!(ids(&old), ["agent", "gui"]);
        assert!(old.native_dependencies.is_empty());
        let future = classify(source, "v3.0.0", "tsunagi-gui-3.0.0-1-x86_64.pkg.tar.zst");
        assert!(
            future.provides.is_empty(),
            "unknown packaging major stays unclassified"
        );
    }
    fn release(repository: &str, tag: &str, names: &[&str]) -> Release {
        Release {
            repository: repository.into(),
            name: "fixture".into(),
            tag: tag.into(),
            version: tag.trim_start_matches('v').into(),
            prerelease: tag.contains("-rc"),
            published_at: "2026-12-26T00:00:00Z".into(),
            source_url: "https://example.invalid/releases".into(),
            winget_identifier: None,
            icon_url: None,
            depends_on: vec![],
            install_methods: vec![],
            artifacts: names
                .iter()
                .map(|name| {
                    let (format, platform, architecture) = artifact_labels(name);
                    Artifact {
                        name: (*name).into(),
                        url: format!("https://example.invalid/{name}"),
                        sha256: "a".repeat(64),
                        size: 100,
                        format,
                        platform,
                        architecture,
                        asset_id: None,
                        native_pacman_verified: false,
                    }
                })
                .collect(),
        }
    }
    #[tokio::test]
    async fn multi_repository_projection_preserves_versions_and_native_scope() {
        let cfg = cfg();
        let temp = tempfile::tempdir().unwrap();
        let hub = Hub::new(cfg, Store::open(temp.path()).await.unwrap()).unwrap();
        let releases = [
            release(
                "house-of-vanity/tsunagi",
                "v2.0.1",
                &[
                    "tsunagi-setup-2.0.1-x86_64.exe",
                    "tsunagi-gui_2.0.1_amd64.deb",
                    "tsunagi_2.0.1_arm64.deb",
                    "tsunagi-gui-2.0.1-1-x86_64.pkg.tar.zst",
                    "tsunagi-2.0.1-1-x86_64.pkg.tar.zst",
                    "tsunagi-linux-armv7-2.0.1.tar.gz",
                    "unknown-extra.zip",
                ],
            ),
            release(
                "house-of-vanity/tsunagi",
                "v1.0.3-rc1",
                &["tsunagi-gui-1.0.3rc1-1-x86_64.pkg.tar.zst"],
            ),
            release(
                "buddy-kit/buddy",
                "v0.1.0",
                &["buddy-setup-0.1.0-x86_64.exe"],
            ),
            release(
                "buddy-kit/mod-dota",
                "v0.1.2-rc2",
                &["mod-dota-windows-x86_64.zip"],
            ),
            release(
                "buddy-kit/mod-ravenswatch",
                "v0.4.1",
                &["mod-ravenswatch-linux-x86_64.tar.gz"],
            ),
            release("Furumi/furumi_android", "v1.4", &["furumi-android-1.4.apk"]),
        ];
        let applications = applications(&hub, &releases);
        let ts = applications.iter().find(|a| a.id == "tsunagi").unwrap();
        let gui = ts.components.iter().find(|c| c.id == "gui").unwrap();
        let agent = ts.components.iter().find(|c| c.id == "agent").unwrap();
        assert_eq!(ts.components.len(), 3);
        assert_eq!(gui.releases.len(), 2);
        let stable = gui.releases.iter().find(|r| r.version == "2.0.1").unwrap();
        assert_eq!(stable.artifacts.len(), 3);
        assert!(
            stable
                .artifacts
                .iter()
                .all(|a| !a.artifact.name.contains("arm64.deb")
                    && !a.artifact.name.contains("armv7"))
        );
        let arch = stable
            .artifacts
            .iter()
            .find(|a| a.artifact.format == "pkg.tar.zst")
            .unwrap();
        assert_eq!(arch.requires[0].relationship, "native");
        assert!(arch.requires[0].dependency.same_version);
        let deb = stable
            .artifacts
            .iter()
            .find(|a| a.artifact.format == "deb")
            .unwrap();
        assert_eq!(deb.requires[0].relationship, "bundled");
        let old = gui.releases.iter().find(|r| r.prerelease).unwrap();
        assert_eq!(old.artifacts[0].requires[0].relationship, "bundled");
        assert!(
            stable
                .install_methods
                .iter()
                .all(|m| m.components.is_empty() || m.components.iter().any(|c| c == "gui"))
        );
        assert!(stable.install_methods.iter().any(|m| m.label == "WinGet"));
        assert!(
            agent.releases[0]
                .artifacts
                .iter()
                .any(|a| a.artifact.name == "tsunagi_2.0.1_arm64.deb")
        );
        assert!(
            !ts.components.last().unwrap().releases[0].artifacts[0]
                .packaging_note
                .as_deref()
                .unwrap()
                .is_empty()
        );
        let buddy = applications.iter().find(|a| a.id == "buddy").unwrap();
        assert_eq!(buddy.components.len(), 3);
        assert_eq!(
            buddy
                .components
                .iter()
                .map(|c| c.releases[0].version.as_str())
                .collect::<Vec<_>>(),
            ["0.1.0", "0.1.2-rc2", "0.4.1"]
        );
        assert_eq!(
            buddy.components[1].releases[0].artifacts[0].requires[0].relationship,
            "external"
        );
        assert!(!buddy.components[1].requires[0].same_version);
        let legacy = applications
            .iter()
            .find(|a| a.id == "furumi/furumi_android")
            .unwrap();
        assert_eq!(legacy.components.len(), 1);
        assert_eq!(legacy.components[0].id, "main");
        assert_eq!(legacy.components[0].releases[0].version, "1.4");
        // Original imported record remains exactly one copy of each artifact.
        assert_eq!(releases[0].artifacts.len(), 7);
    }
}
