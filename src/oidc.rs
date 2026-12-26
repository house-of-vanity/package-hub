use crate::{
    config::{Config, safe_tag},
    import::unix_now,
};
use anyhow::{Context, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::signature;
use serde::Deserialize;
use std::{sync::OnceLock, time::Duration};
use tokio::sync::Mutex;

const ISSUER: &str = "https://token.actions.githubusercontent.com";
const JWKS: &str = "https://token.actions.githubusercontent.com/.well-known/jwks";
#[derive(Deserialize)]
struct Header {
    alg: String,
    kid: String,
}
#[derive(Deserialize)]
struct Claims {
    iss: String,
    aud: String,
    exp: u64,
    nbf: u64,
    iat: u64,
    repository: String,
    repository_id: String,
    repository_owner_id: String,
    #[serde(rename = "ref")]
    ref_name: String,
    workflow_ref: String,
    event_name: String,
}
#[derive(Clone, Deserialize)]
struct Key {
    kid: String,
    kty: String,
    n: String,
    e: String,
}
#[derive(Deserialize)]
struct KeySet {
    keys: Vec<Key>,
}
struct Cache {
    time: u64,
    keys: Vec<Key>,
}
static CACHE: OnceLock<Mutex<Option<Cache>>> = OnceLock::new();

fn check_claims(claims: &Claims, cfg: &Config, repo: &str, tag: &str, now: u64) -> Result<()> {
    ensure!(
        safe_tag(tag) && cfg.source(repo).is_some(),
        "invalid source/tag"
    );
    ensure!(
        claims.iss == ISSUER && claims.aud == cfg.oidc.audience,
        "issuer/audience mismatch"
    );
    ensure!(
        claims.exp > now
            && claims.nbf <= now + 30
            && claims.iat <= now + 30
            && claims.exp > claims.iat
            && claims.exp - claims.iat <= 900
            && now.saturating_sub(claims.iat) <= 900,
        "invalid token lifetime"
    );
    ensure!(
        claims.repository == repo
            && claims.ref_name == format!("refs/tags/{tag}")
            && claims.event_name == "push",
        "repository/tag/event mismatch"
    );
    ensure!(
        cfg.oidc.trusted.iter().any(|t| t.repository == repo
            && t.repository_id == claims.repository_id
            && t.owner_id == claims.repository_owner_id
            && claims.workflow_ref == format!("{}@refs/tags/{tag}", t.workflow_ref)),
        "untrusted caller workflow"
    );
    Ok(())
}
async fn key(kid: &str) -> Result<Key> {
    let mut cache = CACHE.get_or_init(|| Mutex::new(None)).lock().await;
    if let Some(c) = cache.as_ref() {
        if unix_now().saturating_sub(c.time) < 300 {
            if let Some(key) = c.keys.iter().find(|k| k.kid == kid) {
                return Ok(key.clone());
            }
            if unix_now().saturating_sub(c.time) < 30 {
                anyhow::bail!("unknown signing key");
            }
        }
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?;
    let keys: KeySet = client
        .get(JWKS)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let key = keys.keys.iter().find(|k| k.kid == kid).cloned();
    *cache = Some(Cache {
        time: unix_now(),
        keys: keys.keys,
    });
    key.context("unknown signing key")
}
pub async fn validate(token: &str, cfg: &Config, repository: &str, tag: &str) -> Result<()> {
    ensure!(token.len() <= 32768, "oversized JWT");
    let pieces: Vec<_> = token.split('.').collect();
    ensure!(pieces.len() == 3, "bad JWT encoding");
    let header: Header = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(pieces[0])?)?;
    let claims: Claims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(pieces[1])?)?;
    ensure!(
        header.alg == "RS256" && !header.kid.is_empty() && header.kid.len() < 256,
        "unexpected JWT algorithm"
    );
    check_claims(&claims, cfg, repository, tag, unix_now())?;
    let key = key(&header.kid).await?;
    ensure!(key.kty == "RSA", "unexpected signing key type");
    let n = URL_SAFE_NO_PAD.decode(key.n)?;
    let e = URL_SAFE_NO_PAD.decode(key.e)?;
    let signed = format!("{}.{}", pieces[0], pieces[1]);
    let sig = URL_SAFE_NO_PAD.decode(pieces[2])?;
    signature::RsaPublicKeyComponents { n: &n, e: &e }
        .verify(
            &signature::RSA_PKCS1_2048_8192_SHA256,
            signed.as_bytes(),
            &sig,
        )
        .map_err(|_| anyhow::anyhow!("invalid JWT signature"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn cfg() -> Config {
        serde_json::from_value(json!({
            "public_base_url":"https://pkg.example","storage":{"base_url":"https://repo.example/raw","prefix":"pkg"},
            "sources":[{"repository":"org/repo","asset_patterns":["^test\\.exe$"]}],
            "oidc":{"audience":"https://pkg.example","trusted":[{"repository":"org/repo","repository_id":"123","owner_id":"456","workflow_ref":"org/repo/.github/workflows/release.yml"}]}
        })).unwrap()
    }
    fn claims() -> Claims {
        serde_json::from_value(json!({"iss":ISSUER,"aud":"https://pkg.example","exp":1300,"nbf":999,"iat":999,
         "repository":"org/repo","repository_id":"123","repository_owner_id":"456","ref":"refs/tags/v1.0.0","workflow_ref":"org/repo/.github/workflows/release.yml@refs/tags/v1.0.0","event_name":"push"})).unwrap()
    }
    #[test]
    fn claims_bind_every_identity_field() {
        let c = cfg();
        let mut t = claims();
        assert!(check_claims(&t, &c, "org/repo", "v1.0.0", 1000).is_ok());
        assert!(check_claims(&t, &c, "org/repo", "v1.0.1", 1000).is_err());
        t.repository_owner_id = "999".into();
        assert!(check_claims(&t, &c, "org/repo", "v1.0.0", 1000).is_err());
        let mut t = claims();
        t.workflow_ref = "org/repo/.github/workflows/evil.yml@refs/tags/v1.0.0".into();
        assert!(check_claims(&t, &c, "org/repo", "v1.0.0", 1000).is_err());
        assert!(check_claims(&claims(), &c, "org/repo", "v1.0.0", 1400).is_err());
    }
}
