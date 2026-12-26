use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Artifact {
    pub name: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub format: String,
    pub platform: String,
    pub architecture: String,
    // A forge asset ID is used to recognize already-imported immutable assets.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub asset_id: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub native_pacman_verified: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Release {
    pub repository: String,
    pub name: String,
    pub tag: String,
    pub version: String,
    pub prerelease: bool,
    pub published_at: String,
    pub source_url: String,
    pub artifacts: Vec<Artifact>,
    pub winget_identifier: Option<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    // Derived from current configuration when the public catalog is read;
    // never included in immutable release records when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub install_methods: Vec<crate::config::InstallMethod>,
}
pub fn artifact_labels(name: &str) -> (String, String, String) {
    let n = name.to_ascii_lowercase();
    let format = [
        "pkg.tar.zst",
        "tar.gz",
        "tar.xz",
        "tar.bz2",
        "appimage",
        "dmg",
        "apk",
        "exe",
        "msi",
        "deb",
        "rpm",
        "zip",
        "pkg",
        "wasm",
    ]
    .iter()
    .find(|ext| n.ends_with(&format!(".{ext}")))
    .copied()
    .unwrap_or("binary");
    let platform = if format == "apk" || n.contains("android") {
        "android"
    } else if matches!(format, "exe" | "msi") || n.contains("windows") {
        "windows"
    } else if format == "dmg" || n.contains("macos") || n.contains("darwin") {
        "macos"
    } else if n.contains("freebsd") || format == "pkg" {
        "freebsd"
    } else if format == "pkg.tar.zst" {
        "arch"
    } else if format == "deb" {
        "debian"
    } else if n.contains("linux") || matches!(format, "rpm" | "appimage") {
        "linux"
    } else {
        "other"
    };
    let arch = if n.contains("arm64") || n.contains("aarch64") {
        "arm64"
    } else if n.contains("x86_64") || n.contains("amd64") || n.contains("x64") {
        "x64"
    } else if n.contains("armhf") {
        "armhf"
    } else if n.contains("armv7") {
        "armv7"
    } else if n.contains("i686") || n.contains("x86") {
        "x86"
    } else {
        "unspecified"
    };
    (format.into(), platform.into(), arch.into())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_package_platforms_are_distinct() {
        assert_eq!(artifact_labels("tsunagi_2.0.1_armhf.deb").2, "armhf");
        assert_eq!(artifact_labels("tsunagi-gui_2.0.1_amd64.deb").1, "debian");
        assert_eq!(
            artifact_labels("tsunagi-linux-x86_64-2.0.1.tar.gz").1,
            "linux"
        );
        assert_eq!(
            artifact_labels("tsunagi-2.0.1-1-x86_64.pkg.tar.zst").1,
            "arch"
        );
    }
}
