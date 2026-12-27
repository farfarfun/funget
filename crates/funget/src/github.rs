use funget_core::{client::Transport, runtime, HttpConfig};
use serde_json::Value;
use std::error::Error;

pub fn latest(
    repo: &str,
    pattern: &str,
    http: &HttpConfig,
    pinned: Option<&str>,
) -> Result<(String, String), Box<dyn Error>> {
    if repo.split('/').count() != 2
        || repo.split('/').any(|part| {
            matches!(part, "" | "." | "..")
                || !part
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
        })
    {
        return Err("expected GitHub OWNER/REPO".into());
    }
    let api = format!("https://api.github.com/repos/{repo}/releases/latest");
    let client = Transport::new(http.clone())?;
    runtime()?.block_on(async {
        let response = client
            .send(
                reqwest::Method::GET,
                &api,
                http.max_retries,
                &Default::default(),
            )
            .await?
            .error_for_status()?;
        let release = serde_json::from_slice(&response.bytes().await?)?;
        asset(&release, pattern, pinned)
    })
}

fn asset(
    release: &Value,
    pattern: &str,
    pinned: Option<&str>,
) -> Result<(String, String), Box<dyn Error>> {
    let tag = release["tag_name"].as_str().ok_or("missing release tag")?;
    let name = pattern
        .replace("{version}", tag.trim_start_matches(['v', 'V']))
        .replace("{tag}", tag);
    let file = release["assets"]
        .as_array()
        .ok_or("missing assets")?
        .iter()
        .find(|a| a["name"] == name)
        .ok_or_else(|| format!("no asset {name} in {tag}"))?;
    let url = file["browser_download_url"]
        .as_str()
        .filter(|s| s.starts_with("https://github.com/"))
        .ok_or("invalid asset URL")?;
    let digest = file["digest"]
        .as_str()
        .and_then(|s| s.strip_prefix("sha256:"));
    let expected = super::parse_sha256(
        pinned
            .or(digest)
            .ok_or("missing GitHub SHA-256 digest; pass --sha256 HEX")?,
    )?;
    log::info!("GitHub release {tag}: {name}");
    Ok((url.to_owned(), expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_exact_asset_and_requires_digest() {
        let mut release = serde_json::json!({"tag_name":"v1.2.3","assets":[
            {"name":"app-1.2.3-unsigned.hap"},
            {"name":"app-1.2.3-signed.hap","browser_download_url":"https://github.com/a/b/releases/download/v1.2.3/app-1.2.3-signed.hap"}
        ]});
        let name = "app-{version}-signed.hap";
        assert!(asset(&release, name, None).is_err());
        release["assets"][1]["digest"] = format!("sha256:{}", "AB".repeat(32)).into();
        let (url, digest) = asset(&release, name, None).unwrap();
        assert!(url.ends_with("/app-1.2.3-signed.hap"));
        assert_eq!(digest, "ab".repeat(32));
        assert!(asset(&release, "other", None).is_err());
        assert_eq!(
            asset(&release, name, Some(&"cd".repeat(32))).unwrap().1,
            "cd".repeat(32)
        );
    }
}
