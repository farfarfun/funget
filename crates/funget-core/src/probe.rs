use reqwest::header::{HeaderMap, HeaderValue, CONTENT_LENGTH, RANGE};
use reqwest::Method;

use crate::client::Transport;
use crate::error::{Error, Result};
use crate::url::safe_url;

/// 远端文件元数据,对应 Python 的 `Downloader.get_file_info()` 与
/// `MultiDownloader.supports_range`。
#[derive(Clone, Debug)]
pub struct FileInfo {
    pub url: String,
    pub filepath: String,
    pub filename: String,
    pub filesize: u64,
    pub overwrite: bool,
    pub supports_range: bool,
    /// 跟随重定向之后的最终地址;没有发生重定向时为 `None`。
    pub final_url: Option<String>,
}

/// 一次大小探测的结果。
///
/// 额外带上 HEAD 的状态码,是为了让单线程路径复用它来完成 `validate_url()` 的判定,
/// 而不必再发一个一模一样的 HEAD —— 判定逻辑(`status < 400`)完全相同。
#[derive(Clone, Debug, Default)]
pub struct SizeProbe {
    pub size: u64,
    /// HEAD 拿到的状态码;请求本身就失败时为 `None`。
    pub head_status: Option<u16>,
    /// 远端资源的校验标识,用于断点续传时判断「还是不是同一份文件」。
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    /// 跟随重定向之后的最终地址,**只在流式 GET 回退分支里才会填**。
    ///
    /// 不记 HEAD 的最终地址是刻意的:有些 S3 兼容网关对 HEAD 和 GET 给的重定向
    /// 目标不同(只给 GET 签名),拿 HEAD 的结果去打分块会 404。
    pub final_url: Option<String>,
}

impl SizeProbe {
    /// 后续请求该打的地址:探测时跟随过重定向就用解析后的那个,否则用原始的。
    pub fn request_url<'a>(&'a self, url: &'a str) -> &'a str {
        self.final_url.as_deref().unwrap_or(url)
    }
}

/// Range 支持探测的结果。
///
/// 带上最终地址是这个结构体存在的全部理由:并发分块必须**全部打同一个解析后的
/// 地址**,否则 N 个 worker 就是 N 条各自独立的重定向链 —— 多余往返、签名可能
/// 中途过期,理论上还会被分流到不同后端拼出坏文件。这次探测本来就要发,而且发的
/// 是 GET(与分块请求同方法),是最合适的解析点。
#[derive(Clone, Debug, Default)]
pub struct RangeProbe {
    pub supports: bool,
    /// 跟随重定向之后的最终地址;没有发生重定向、或探测失败时为 `None`。
    pub final_url: Option<String>,
}

/// 取响应的最终地址,**仅当它与请求地址不同时**才返回 `Some`。
///
/// 只在真的发生了重定向时才返回,是为了让「没有重定向」这条路径上的后续请求用的
/// 还是调用方原本那个字符串 —— `Url` 会做归一化(补末尾斜杠、重新百分号编码),
/// 无条件覆盖等于悄悄改掉所有人的请求地址。
fn redirected_to(response: &reqwest::Response, requested: &str) -> Option<String> {
    let final_url = response.url().as_str();
    (final_url != requested).then(|| final_url.to_string())
}

/// 取出续传用的校验头。两个都可能缺失 —— 很多对象存储只给其中一个。
pub(crate) fn validators(response: &reqwest::Response) -> (Option<String>, Option<String>) {
    let header = |name: reqwest::header::HeaderName| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    };
    (
        header(reqwest::header::ETAG),
        header(reqwest::header::LAST_MODIFIED),
    )
}

/// RFC 9110 §8.8.3 强 ETag 判定:带引号、非 `W/` 弱标签且内部不含额外双引号。
pub(crate) fn strong_etag(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && trimmed.starts_with('"')
        && trimmed.ends_with('"')
        && !trimmed[1..trimmed.len() - 1].contains('"')
    {
        Some(trimmed)
    } else {
        None
    }
}

/// 选出符合 RFC 9110 §13.1.5 的 `If-Range` 校验值。
///
/// RFC 禁止把弱 ETag(`W/"..."`)放进 `If-Range`:服务端按强比较规则永远判定不匹配、
/// 忽略 Range 返回整文件 200。因此弱 ETag 必须跳过并退回 `Last-Modified`。
pub(crate) fn if_range_validator<'a>(
    etag: Option<&'a str>,
    last_modified: Option<&'a str>,
) -> Option<&'a str> {
    etag.and_then(strong_etag).or_else(|| {
        last_modified.map(str::trim).filter(|value| {
            !value.is_empty()
                && !value.starts_with('"')
                && !value.starts_with("W/")
                && !value.starts_with("w/")
        })
    })
}

/// 解析后的 RFC 9110 §14.4 `Content-Range: bytes start-end/(total|*)`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ContentRange {
    pub start: u64,
    pub end: u64,
    pub total: Option<u64>,
}

pub(crate) fn parse_content_range(raw: &str) -> Option<ContentRange> {
    let trimmed = raw.trim();
    if trimmed.len() <= 5 || !trimmed.as_bytes()[..5].eq_ignore_ascii_case(b"bytes") {
        return None;
    }
    if !trimmed.as_bytes()[5].is_ascii_whitespace() {
        return None;
    }
    let rest = trimmed[6..].trim_start();
    let (range_spec, total_spec) = rest.split_once('/')?;
    let (start_str, end_str) = range_spec.split_once('-')?;

    let parse_u64 = |s: &str| -> Option<u64> {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .then(|| s.parse::<u64>().ok())
            .flatten()
    };

    let start = parse_u64(start_str)?;
    let end = parse_u64(end_str)?;
    if start > end {
        return None;
    }
    let total = if total_spec == "*" {
        None
    } else {
        let t = parse_u64(total_spec)?;
        if end >= t {
            return None;
        }
        Some(t)
    };
    Some(ContentRange { start, end, total })
}

/// 复刻 `Downloader.__get_size()`:先 HEAD,拿不到正数大小再回退到流式 GET。
///
/// 任何失败都折叠成 `size = 0`,与 Python 一致 —— 调用方据此退回单线程。
pub async fn probe_size(transport: &Transport, url: &str) -> SizeProbe {
    let mut probe = SizeProbe::default();
    if let Err(error) = read_size(transport, url, &mut probe).await {
        log::error!("探测 {} 文件大小失败: {error}", safe_url(url));
    }
    probe
}

pub(crate) async fn read_size(
    transport: &Transport,
    url: &str,
    probe: &mut SizeProbe,
) -> Result<()> {
    let retries = transport.config().max_retries;
    let empty = HeaderMap::new();

    match transport.send(Method::HEAD, url, retries, &empty).await {
        Ok(response) => {
            let status = response.status();
            probe.head_status = Some(status.as_u16());
            if status.is_success() {
                (probe.etag, probe.last_modified) = validators(&response);
                // HEAD 的响应体为空，文件大小在响应头里。
                let size = response
                    .headers()
                    .get(CONTENT_LENGTH)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.parse::<u64>().ok())
                    .unwrap_or(0);
                // 注意是 `> 0` 才认:HEAD 不带 Content-Length 时要继续试 GET,
                // 这正是 Python 那段 `if size > 0: return size` 的语义。
                if size > 0 {
                    probe.size = size;
                    return Ok(());
                }
            } else {
                log::warn!("HEAD {} 返回 {status},改用 GET 探测大小", safe_url(url));
            }
        }
        Err(error) => log::warn!("HEAD {} 失败: {error},改用 GET 探测大小", safe_url(url)),
    }

    // 流式 GET:只读响应头,Response 一旦 drop 连接就断,不会真的拉完整个文件。
    let response = transport.send(Method::GET, url, retries, &empty).await?;
    if !response.status().is_success() {
        return Err(Error::Status {
            status: response.status().as_u16(),
        });
    }
    probe.final_url = redirected_to(&response, url);
    (probe.etag, probe.last_modified) = validators(&response);
    probe.size = response.content_length().unwrap_or(0);
    Ok(())
}

/// 内部带校验头的 Range 探测结果,不破坏公开结构体 [`RangeProbe`] 的字段布局。
#[derive(Clone, Debug, Default)]
pub(crate) struct RangeCheck {
    pub range: RangeProbe,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
}

async fn probe_range_detailed(transport: &Transport, url: &str) -> RangeCheck {
    let mut extra = HeaderMap::new();
    extra.insert(RANGE, HeaderValue::from_static("bytes=0-100"));

    match transport
        .send(Method::GET, url, transport.config().max_retries, &extra)
        .await
    {
        Ok(response) => {
            let status = response.status();
            let supports = status.as_u16() == 206;
            if !supports {
                log::warn!("Range 探测返回状态 {status},按不支持处理");
            }
            let (etag, last_modified) = if supports || status.is_success() {
                validators(&response)
            } else {
                (None, None)
            };
            RangeCheck {
                range: RangeProbe {
                    supports,
                    // 即使不支持 Range 也要把地址带出来:那条路径会退回单块下载,
                    // 同样该打解析后的地址。
                    final_url: redirected_to(&response, url),
                },
                etag,
                last_modified,
            }
        }
        Err(error) => {
            log::warn!("Range 支持探测失败: {error}");
            RangeCheck::default()
        }
    }
}

/// 复刻 `MultiDownloader.check_available()`:发 `Range: bytes=0-100`,仅当 206 才算支持。
///
/// 顺便把重定向跟随完的地址带出来给分块请求用,见 [`RangeProbe`]。
pub async fn probe_range_support(transport: &Transport, url: &str) -> RangeProbe {
    probe_range_detailed(transport, url).await.range
}

pub(crate) async fn range_after_size_detailed(
    transport: &Transport,
    url: &str,
    probe: &SizeProbe,
) -> RangeCheck {
    let request_url = transport.redirect_request_url(url, probe.request_url(url));
    let mut check = probe_range_detailed(transport, request_url).await;
    if request_url != url && check.range.final_url.is_none() {
        check.range.final_url.clone_from(&probe.final_url);
    }
    check
}

pub(crate) async fn range_after_size(
    transport: &Transport,
    url: &str,
    probe: &SizeProbe,
) -> RangeProbe {
    range_after_size_detailed(transport, url, probe).await.range
}

/// 复刻 `Downloader.validate_url()`:HEAD 且状态码 `< 400`。
pub async fn validate_url(transport: &Transport, url: &str) -> bool {
    match transport
        .send(
            Method::HEAD,
            url,
            transport.config().max_retries,
            &HeaderMap::new(),
        )
        .await
    {
        Ok(response) => response.status().as_u16() < 400,
        Err(error) => {
            // 脱敏:异常信息里常常原样带着请求 URL。
            log::warn!("URL 校验失败 {}: {error}", safe_url(url));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{if_range_validator, parse_content_range, strong_etag, ContentRange};

    #[test]
    fn strong_etag_rejects_weak_and_malformed_values() {
        assert_eq!(strong_etag("\"v1\""), Some("\"v1\""));
        assert_eq!(strong_etag("  \"abc-123\"  "), Some("\"abc-123\""));
        assert_eq!(strong_etag("W/\"v1\""), None);
        assert_eq!(strong_etag("w/\"v1\""), None);
        assert_eq!(strong_etag("v1"), None);
        assert_eq!(strong_etag("\""), None);
        assert_eq!(strong_etag("\"a\"b\""), None);
    }

    #[test]
    fn if_range_validator_falls_back_from_weak_etag_to_last_modified() {
        let lm = "Wed, 21 Oct 2025 07:28:00 GMT";
        assert_eq!(if_range_validator(Some("\"v1\""), Some(lm)), Some("\"v1\""));
        assert_eq!(if_range_validator(Some("W/\"v1\""), Some(lm)), Some(lm));
        assert_eq!(if_range_validator(Some("W/\"v1\""), None), None);
        assert_eq!(if_range_validator(None, Some("  ")), None);
        assert_eq!(if_range_validator(None, Some("W/\"bad\"")), None);
    }

    #[test]
    fn parses_valid_and_rejects_invalid_content_range_headers() {
        assert_eq!(
            parse_content_range("bytes 0-99/100"),
            Some(ContentRange {
                start: 0,
                end: 99,
                total: Some(100),
            })
        );
        assert_eq!(
            parse_content_range("bytes 0-0/1"),
            Some(ContentRange {
                start: 0,
                end: 0,
                total: Some(1),
            })
        );
        assert_eq!(
            parse_content_range("BYTES   10-99/*"),
            Some(ContentRange {
                start: 10,
                end: 99,
                total: None,
            })
        );
        for bad in [
            "",
            "中文测试/10",
            "bytes0-1/2",
            "items 0-1/2",
            "bytes 10-5/100",
            "bytes 0-100/100",
            "bytes +0-10/100",
            "bytes */100",
            "bytes 0-10/",
        ] {
            assert_eq!(parse_content_range(bad), None, "应当拒绝 {bad:?}");
        }
    }
}
