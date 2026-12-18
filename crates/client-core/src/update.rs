//! Atualização pelas releases do GitHub: descobre se há versão mais nova e
//! baixa o executável conferindo o SHA-256 que o GitHub publica para o asset.
//!
//! Convenção dos assets de cada release (tag `vX.Y.Z`):
//! `elo-X.Y.Z-x64.exe`, `elo-X.Y.Z-x86.exe` e `elo-android-X.Y.Z.apk`.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};

/// Repositório público com as releases.
pub const REPO: &str = "ricardomendes95/elo";

/// Uma versão disponível para este sistema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// Versão sem o `v` (ex.: `0.4.0`).
    pub version: String,
    /// Página da release (novidades).
    pub page_url: String,
    pub asset_name: String,
    pub asset_url: String,
    /// SHA-256 do asset em hexadecimal minúsculo, informado pelo GitHub.
    pub sha256: String,
    /// Notas da release (campo `body` do GitHub, em Markdown).
    pub notes: String,
}

/// `X.Y.Z` → números; partes ausentes ou não numéricas contam como 0.
fn parse(v: &str) -> [u64; 3] {
    let mut out = [0; 3];
    let v = v.trim().trim_start_matches('v');
    let core = v.split(['-', '+']).next().unwrap_or("");
    for (i, p) in core.split('.').take(3).enumerate() {
        out[i] = p.parse().unwrap_or(0);
    }
    out
}

/// `remote` é mais nova que `local`?
pub fn is_newer(remote: &str, local: &str) -> bool {
    parse(remote) > parse(local)
}

/// Consulta a última release e devolve o asset terminado em `asset_suffix`
/// (ex.: `-x64.exe`) se ela for mais nova que `current`.
pub async fn check(current: &str, asset_suffix: &str) -> Result<Option<Release>> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let resp = crate::shortid::https_client(Duration::from_secs(20))?
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("consultar releases")?;
    if resp.status().as_u16() == 404 {
        return Ok(None); // nenhuma release publicada ainda
    }
    if !resp.status().is_success() {
        bail!("GitHub respondeu {}", resp.status());
    }
    let body = resp.text().await.context("ler resposta")?;
    parse_latest(&body, current, asset_suffix)
}

fn parse_latest(body: &str, current: &str, asset_suffix: &str) -> Result<Option<Release>> {
    let v: serde_json::Value = serde_json::from_str(body).context("JSON da release")?;
    let tag = v["tag_name"].as_str().unwrap_or_default();
    if v["draft"].as_bool() == Some(true) || v["prerelease"].as_bool() == Some(true) {
        return Ok(None);
    }
    let version = tag.trim_start_matches('v').to_string();
    if version.is_empty() || !is_newer(&version, current) {
        return Ok(None);
    }
    let Some(asset) = v["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["name"].as_str().is_some_and(|n| n.ends_with(asset_suffix)))
    else {
        return Ok(None);
    };
    let sha256 = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .map(str::to_ascii_lowercase)
        .filter(|h| h.len() == 64)
        .context("a release não informa o SHA-256 do arquivo")?;
    Ok(Some(Release {
        version,
        page_url: v["html_url"].as_str().unwrap_or_default().to_string(),
        asset_name: asset["name"].as_str().unwrap_or_default().to_string(),
        asset_url: asset["browser_download_url"].as_str().unwrap_or_default().to_string(),
        sha256,
        notes: v["body"].as_str().unwrap_or_default().to_string(),
    }))
}

/// Baixa o asset e confere o SHA-256; devolve os bytes.
pub async fn download(release: &Release) -> Result<Vec<u8>> {
    if !release.asset_url.starts_with("https://github.com/") {
        bail!("endereço de download inesperado: {}", release.asset_url);
    }
    let resp = crate::shortid::https_client(Duration::from_secs(600))?
        .get(&release.asset_url)
        .send()
        .await
        .context("baixar a atualização")?;
    if !resp.status().is_success() {
        bail!("download respondeu {}", resp.status());
    }
    let bytes = resp.bytes().await.context("baixar a atualização")?;
    let got = Sha256::digest(&bytes).iter().map(|b| format!("{b:02x}")).collect::<String>();
    if got != release.sha256 {
        bail!("o arquivo baixado não confere (SHA-256 diferente); atualização cancelada");
    }
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions() {
        assert!(is_newer("0.4.0", "0.3.9"));
        assert!(is_newer("v0.3.10", "0.3.9"));
        assert!(!is_newer("0.3.9", "0.3.9"));
        assert!(!is_newer("0.3.8", "0.3.9"));
        assert!(is_newer("1.0.0", "0.99.99"));
    }

    #[test]
    fn picks_asset_for_arch() {
        let body = r#"{"tag_name":"v0.4.0","html_url":"https://github.com/x/y/releases/tag/v0.4.0","draft":false,"prerelease":false,"body":"- novidade A\n- novidade B",
          "assets":[
            {"name":"elo-0.4.0-x86.exe","browser_download_url":"https://github.com/a/x86","digest":"sha256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"},
            {"name":"elo-0.4.0-x64.exe","browser_download_url":"https://github.com/a/x64","digest":"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"}]}"#;
        let r = parse_latest(body, "0.3.9", "-x64.exe").unwrap().unwrap();
        assert_eq!(r.version, "0.4.0");
        assert_eq!(r.asset_url, "https://github.com/a/x64");
        assert_eq!(r.sha256, "b".repeat(64));
        assert_eq!(r.notes, "- novidade A\n- novidade B");
        let r = parse_latest(body, "0.3.9", "-x86.exe").unwrap().unwrap();
        assert_eq!(r.sha256, "a".repeat(64));
        assert!(parse_latest(body, "0.4.0", "-x64.exe").unwrap().is_none());
        assert!(parse_latest(body, "0.3.9", "-arm64.exe").unwrap().is_none());
    }
}
