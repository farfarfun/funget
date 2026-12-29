use funget_core::{client::Transport, runtime, Error as CoreError, HttpConfig};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, ACCEPT};
use serde_json::Value;
use std::error::Error;

pub(crate) fn parse_repo(repo: &str) -> Result<String, String> {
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
    Ok(repo.to_owned())
}

pub fn latest(
    repo: &str,
    pattern: &str,
    http: &HttpConfig,
    pinned: Option<&str>,
) -> Result<(String, String), Box<dyn Error>> {
    parse_repo(repo)?;
    let api = format!("https://api.github.com/repos/{repo}/releases/latest");
    latest_from(&api, pattern, http, pinned)
}

fn latest_from(
    api: &str,
    pattern: &str,
    http: &HttpConfig,
    pinned: Option<&str>,
) -> Result<(String, String), Box<dyn Error>> {
    let client = Transport::new(http.clone())?;
    let mut extra = HeaderMap::new();
    extra.insert(
        ACCEPT,
        HeaderValue::from_static("application/vnd.github+json"),
    );
    extra.insert(
        HeaderName::from_static("x-github-api-version"),
        HeaderValue::from_static("2022-11-28"),
    );
    runtime()?.block_on(async {
        let response = client
            .send(reqwest::Method::GET, api, http.max_retries, &extra)
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(CoreError::Status {
                status: status.as_u16(),
            }
            .into());
        }
        let body = response.bytes().await.map_err(CoreError::from)?;
        let release = serde_json::from_slice(&body)?;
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

    #[test]
    fn validates_owner_repo_format() {
        assert_eq!(parse_repo("farfarfun/funget").unwrap(), "farfarfun/funget");
        assert_eq!(parse_repo("a_1/b-2.3").unwrap(), "a_1/b-2.3");
        for bad in [
            "",
            "onlyowner",
            "a/b/c",
            "/repo",
            "owner/",
            "./repo",
            "owner/.",
            "../repo",
            "owner/..",
            "owner/re po",
            "owner/re?q=1",
        ] {
            assert!(parse_repo(bad).is_err(), "应当拒绝 {bad:?}");
        }
    }

    #[test]
    fn latest_from_sends_github_headers_and_rejects_non_2xx_without_leaking_secrets() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let cap = Arc::clone(&captured);
        let handle = std::thread::spawn(move || {
            let responses = [
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{{\"tag_name\":\"v2.0.0\",\"assets\":[{{\"name\":\"tool-2.0.0.bin\",\"browser_download_url\":\"https://github.com/a/b/releases/download/v2.0.0/tool-2.0.0.bin\",\"digest\":\"sha256:{}\"}}]}}",
                    "ab".repeat(32)
                ),
                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1/other\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string(),
                "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    .to_string(),
            ];
            for resp in responses {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                cap.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase());
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let mut http = HttpConfig {
            max_retries: 0,
            ..HttpConfig::default()
        };
        http.transport.follow_redirects = false;

        let api = format!("http://{addr}/repos/a/b/releases/latest?token=SECRET_GH");
        let (url, sha) = latest_from(&api, "tool-{version}.bin", &http, None).unwrap();
        assert!(url.ends_with("/tool-2.0.0.bin"));
        assert_eq!(sha, "ab".repeat(32));

        let err_302 = latest_from(&api, "tool-{version}.bin", &http, None)
            .unwrap_err()
            .to_string();
        assert!(err_302.contains("302"), "302 应报状态码错误: {err_302}");
        assert!(
            !err_302.contains("SECRET_GH"),
            "错误不得泄漏 query: {err_302}"
        );

        let err_404 = latest_from(&api, "tool-{version}.bin", &http, None)
            .unwrap_err()
            .to_string();
        assert!(err_404.contains("404"), "404 应报状态码错误: {err_404}");
        assert!(
            !err_404.contains("SECRET_GH"),
            "错误不得泄漏 query: {err_404}"
        );

        let _ = handle.join();
        let reqs = captured.lock().unwrap();
        assert_eq!(reqs.len(), 3);
        assert!(reqs[0].contains("accept: application/vnd.github+json"));
        assert!(reqs[0].contains("x-github-api-version: 2022-11-28"));
    }
}
