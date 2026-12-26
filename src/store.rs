use crate::model::Release;
use anyhow::{Context, Result};
use std::{path::PathBuf, sync::Arc};
use tokio::sync::RwLock;

#[derive(Clone)]
pub struct Store {
    path: PathBuf,
    data: Arc<RwLock<Vec<Release>>>,
}
impl Store {
    pub async fn open(dir: &std::path::Path) -> Result<Self> {
        tokio::fs::create_dir_all(dir).await?;
        let path = dir.join("catalog.json");
        // Local state is disposable; the OpenArtifact index is the authoritative source.
        // Do not advertise any stale cache after restart until remote reconciliation succeeds.
        let data = Vec::new();
        Ok(Self {
            path,
            data: Arc::new(RwLock::new(data)),
        })
    }
    pub async fn all(&self) -> Vec<Release> {
        self.data.read().await.clone()
    }
    pub async fn get(&self, repo: &str, tag: &str) -> Option<Release> {
        self.data
            .read()
            .await
            .iter()
            .find(|r| r.repository == repo && r.tag == tag)
            .cloned()
    }
    pub async fn replace_all(&self, next: Vec<Release>) -> Result<()> {
        let mut data = self.data.write().await;

        let bytes = serde_json::to_vec(&next)?;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            use std::io::Write;
            let dir = path.parent().context("state directory")?;
            let mut file = tempfile::NamedTempFile::new_in(dir)?;
            file.write_all(&bytes)?;
            file.as_file().sync_all()?;
            file.persist(&path)?;
            #[cfg(unix)]
            std::fs::File::open(dir)?.sync_all()?;
            Ok(())
        })
        .await??;
        *data = next;
        Ok(())
    }
}
