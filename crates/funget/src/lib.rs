//! funget 命令行的全部逻辑。
//!
//! 做成 lib + bin 两个 target。原来是为了让 PyO3 扩展导出的 `cli_main` 和独立
//! 二进制共用同一个 [`run`];wheel 不再带 `funget` 命令之后,那个调用方没有了,
//! 现在 `main.rs` 是唯一的消费者。仍然保留 lib,是因为下面那 12 个 clap 解析的
//! 单元测试要能 `use` 到它 —— bin-only 的 crate 测起来只能靠 `assert_cmd` 之类
//! 真的去 fork 进程。

mod github;

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Parser, Subcommand, ValueEnum};
use funget_core::{
    headers_from_pairs, Auth, DownloadOptions, HttpConfig, TransportOptions, UploadOptions,
};

/// 本 CLI 默认发出的 User-Agent。
///
/// 取自己 crate 的版本号(与 PyPI 同号),而不是 funget-core 的 —— 后者走独立的
/// 0.x 版本线,报出去会让人困惑。curl / wget 都发 UA,有些 WAF 会直接 403 掉不带
/// UA 的请求,所以 CLI 这边设上默认值;**PyO3 扩展不设**,那四个函数的线上行为
/// 要逐字节冻结。
const USER_AGENT: &str = concat!("funget/", env!("CARGO_PKG_VERSION"));

// 注意:凡是会出现在 `--help` 里的文案一律用英文,和 1.1.70 的 typer CLI 保持一致。
// 中文的设计说明走普通 `//` 注释,不要写成 `///` 文档注释 —— clap 会把文档注释
// 直接当帮助文本打给用户。
#[derive(Parser, Debug)]
#[command(name = "funget", version, about = "Download and upload files")]
pub struct Cli {
    /// Print more detailed logs.
    #[arg(short = 'v', long, global = true)]
    pub verbose: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Download a file.
    Download(DownloadArgs),
    /// Upload a file.
    Upload(UploadArgs),
    /// Show remote file information.
    Info(InfoArgs),
}

// 三个子命令共用的 HTTP 开关,用 `#[command(flatten)]` 摊进各自的 Args。
// 连 `info` 也给:它过去用的是 `DownloadOptions::default()`,连一个需要认证的
// URL 都查不了。
#[derive(Args, Debug)]
pub struct HttpArgs {
    /// Extra request header, as "Name: value". Repeatable.
    #[arg(short = 'H', long = "header", value_name = "LINE", value_parser = parse_header)]
    pub headers: Vec<(String, String)>,

    /// Credentials for Basic auth, as "user:password".
    #[arg(short = 'u', long = "user", value_name = "USER:PASSWORD", value_parser = parse_user)]
    pub user: Option<Auth>,

    /// User-Agent to send.
    #[arg(short = 'A', long, value_name = "NAME", default_value = USER_AGENT)]
    pub user_agent: String,

    // 刻意不写 default_value_t:download 的默认超时是 30 秒、upload 是 60 秒,
    // 在共享结构体里写死一个值会把 upload 的 60 悄悄改掉。各子命令自己 unwrap_or。
    /// Connect and read timeout in seconds.
    #[arg(long, value_name = "SECONDS", value_parser = parse_timeout)]
    pub timeout: Option<u64>,

    /// Proxy to use, e.g. http://host:3128 or socks5://host:1080.
    #[arg(short = 'x', long, value_name = "URL")]
    pub proxy: Option<String>,

    /// Allow TLS connections with invalid certificates.
    #[arg(short = 'k', long)]
    pub insecure: bool,

    /// Extra CA certificate in PEM format. Repeatable.
    #[arg(long, value_name = "FILE")]
    pub cacert: Vec<PathBuf>,

    // 逃生口:reqwest 在「系统证书库里有证书但一张都解析不了」时会让客户端
    // 构造失败。那种机器用这个开关退回 1.1.71 的行为(只用内置的 webpki 根)。
    /// Do not read the system certificate store.
    #[arg(long)]
    pub no_native_certs: bool,

    // funget 默认跟随重定向(与 wget 一致),所以要提供的是**反向**开关 ——
    // curl 那边是正向的 `-L`,因为它默认不跟随。
    /// Do not follow redirects.
    #[arg(long)]
    pub no_location: bool,

    /// Maximum number of redirects to follow.
    #[arg(long, value_name = "N", default_value_t = 10)]
    pub max_redirs: usize,
}

impl HttpArgs {
    fn transport(&self) -> TransportOptions {
        TransportOptions {
            insecure: self.insecure,
            ca_certs: self.cacert.clone(),
            native_certs: !self.no_native_certs,
            follow_redirects: !self.no_location,
            max_redirects: self.max_redirs,
            proxy: self.proxy.clone(),
            user_agent: Some(self.user_agent.clone()),
        }
    }

    /// `default_timeout` 由子命令给:download 30 秒、upload 60 秒,与各自的
    /// Python 版默认值一致。
    fn http_config(&self, max_retries: u32, default_timeout: u64) -> HttpConfig {
        HttpConfig {
            headers: headers_from_pairs(self.headers.iter().map(|(k, v)| (k, v))),
            auth: self.user.clone(),
            timeout: Duration::from_secs(self.timeout.unwrap_or(default_timeout)),
            max_retries,
            transport: self.transport(),
        }
    }
}

/// `-H "Name: value"`。按**第一个**冒号切分,值两侧的空格去掉,并校验合法 HTTP 头名与值。
///
/// 错误文本不回显原始值:调用方传进来的往往是 `Authorization` / `Cookie` 等凭据。
fn parse_header(raw: &str) -> std::result::Result<(String, String), String> {
    let (name, value) = raw
        .split_once(':')
        .ok_or_else(|| "expected \"Name: value\"".to_string())?;
    let name = name.trim();
    if name.is_empty() {
        return Err("header name is empty".to_string());
    }
    let value = value.trim();
    reqwest::header::HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| "invalid header name".to_string())?;
    reqwest::header::HeaderValue::from_str(value)
        .map_err(|_| "invalid header value".to_string())?;
    Ok((name.to_string(), value.to_string()))
}

/// `-u user:password`。同样按第一个冒号切分,所以 `-u user:` 是**空密码**
/// (curl 的写法),而不带冒号的 `-u user` 是用法错误 —— 我们没有 TTY 提示密码的
/// 能力,把它当成空密码静默通过只会让人以为认证生效了。
fn parse_user(raw: &str) -> std::result::Result<Auth, String> {
    let (username, password) = raw
        .split_once(':')
        .ok_or_else(|| "expected \"user:password\"".to_string())?;
    Ok(Auth {
        username: username.to_string(),
        password: password.to_string(),
    })
}

fn parse_timeout(raw: &str) -> std::result::Result<u64, String> {
    let value: u64 = raw
        .parse()
        .map_err(|_| format!("invalid timeout {raw:?}"))?;
    if value == 0 || value > i64::MAX as u64 {
        return Err("timeout must be a positive integer".to_string());
    }
    Ok(value)
}

fn parse_positive_usize(raw: &str) -> std::result::Result<usize, String> {
    let value: usize = raw
        .parse()
        .map_err(|_| format!("invalid positive integer {raw:?}"))?;
    if value == 0 {
        return Err("value must be at least 1".to_string());
    }
    Ok(value)
}

fn parse_positive_u64(raw: &str) -> std::result::Result<u64, String> {
    let value: u64 = raw
        .parse()
        .map_err(|_| format!("invalid positive integer {raw:?}"))?;
    if value == 0 {
        return Err("value must be at least 1".to_string());
    }
    Ok(value)
}

fn parse_positive_i64(raw: &str) -> std::result::Result<i64, String> {
    let value: i64 = raw
        .parse()
        .map_err(|_| format!("invalid positive integer {raw:?}"))?;
    if value <= 0 {
        return Err("value must be at least 1".to_string());
    }
    Ok(value)
}

fn parse_non_negative_i64(raw: &str) -> std::result::Result<i64, String> {
    let value: i64 = raw
        .parse()
        .map_err(|_| format!("invalid non-negative integer {raw:?}"))?;
    if value < 0 {
        return Err("value must be 0 or greater".to_string());
    }
    Ok(value)
}

#[derive(Args, Debug)]
pub struct InfoArgs {
    pub url: String,

    /// Print remote file metadata as JSON.
    #[arg(long)]
    pub json: bool,

    #[command(flatten)]
    pub http: HttpArgs,
}

#[derive(Args, Debug)]
pub struct DownloadArgs {
    /// URL or, with --github, asset name (supports {version} and {tag}).
    pub url: String,

    /// Download an asset from the latest GitHub release and verify its SHA-256 digest.
    #[arg(long, value_name = "OWNER/REPO", value_parser = github::parse_repo)]
    pub github: Option<String>,

    /// Output path. Defaults to the basename of the URL.
    #[arg(short = 'o', long)]
    pub output: Option<String>,

    // 默认 10 —— 注意这是 **CLI** 的默认值,库函数 `multi_thread_download` 默认是 5。
    /// Number of concurrent workers.
    #[arg(short = 'w', long, default_value_t = 10, value_parser = parse_positive_usize)]
    pub worker: usize,

    /// Block size in MiB.
    #[arg(short = 'b', long, default_value_t = 100, value_parser = parse_positive_u64)]
    pub block_size: u64,

    /// Retries per request.
    #[arg(short = 'r', long, default_value_t = 3)]
    pub max_retries: u32,

    /// Select the download strategy by file size and Range support.
    #[arg(long, conflicts_with = "single")]
    pub auto: bool,

    /// Force the single-threaded path.
    #[arg(long)]
    pub single: bool,

    /// Verify the local file against this SHA-256 digest, including skipped files.
    #[arg(long, value_name = "HEX", value_parser = parse_sha256)]
    pub sha256: Option<String>,

    /// Re-download even if the file is already complete.
    #[arg(long)]
    pub overwrite: bool,

    // 会在目标文件旁生成 `<文件名>.funget.json` 状态文件,下载成功后自动删除。
    /// Resume an interrupted download instead of starting over.
    #[arg(long)]
    pub resume: bool,

    /// Progress output: auto for terminals, plain for periodic log lines.
    #[arg(long, value_parser = ["auto", "plain"], conflicts_with = "silent")]
    pub progress: Option<String>,

    /// Do not draw the progress bar.
    #[arg(short = 's', long)]
    pub silent: bool,

    #[command(flatten)]
    pub http: HttpArgs,
}

// 做成枚举而不是自由字符串,是为了保住 Python CLI 的那条行为:typer 用
// `Literal["PUT", "POST"]` 标注,传 `-m PATCH` 是**用法错误、退出码 2**,
// 而不是跑起来再失败(退出码 1)。`tests/test_script.py` 对此有显式断言。
#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum UploadMethod {
    #[value(name = "PUT")]
    Put,
    #[value(name = "POST")]
    Post,
}

impl UploadMethod {
    fn as_str(self) -> &'static str {
        match self {
            Self::Put => "PUT",
            Self::Post => "POST",
        }
    }
}

#[derive(Args, Debug)]
pub struct UploadArgs {
    pub file_path: String,
    pub url: String,

    /// HTTP method used to upload.
    #[arg(
        short = 'm',
        long,
        value_enum,
        ignore_case = true,
        default_value = "PUT"
    )]
    pub method: UploadMethod,

    /// Read/stream chunk size in bytes.
    #[arg(short = 'c', long, default_value_t = 256 * 1024, value_parser = parse_positive_i64)]
    pub chunk_size: i64,

    /// Retries before giving up.
    #[arg(short = 'r', long, default_value_t = 3, value_parser = parse_non_negative_i64)]
    pub max_retries: i64,

    /// Progress output: auto for terminals, plain for periodic log lines.
    #[arg(long, value_parser = ["auto", "plain"], conflicts_with = "silent")]
    pub progress: Option<String>,

    /// Do not draw the progress bar.
    #[arg(short = 's', long)]
    pub silent: bool,

    #[command(flatten)]
    pub http: HttpArgs,
}

/// 抹掉 clap 报错上下文里 `-u` / `-H` 的原始入参,避免把密码或 Authorization token 打进 stderr。
fn redact_sensitive_error(error: &mut clap::Error) {
    use clap::error::{ContextKind, ContextValue};
    let is_sensitive = matches!(
        error.get(ContextKind::InvalidArg),
        Some(ContextValue::String(arg)) if arg.contains("--user") || arg.contains("--header")
    );
    let has_non_empty_value = matches!(
        error.get(ContextKind::InvalidValue),
        Some(ContextValue::String(value)) if !value.is_empty()
    );
    if is_sensitive && has_non_empty_value {
        error.insert(
            ContextKind::InvalidValue,
            ContextValue::String("<redacted>".to_string()),
        );
    }
}

/// 解析参数并执行,返回进程退出码。
pub fn run<I, T>(args: I) -> i32
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        // clap 自己会把帮助/版本信息和用法错误打到对的流上,这里只负责脱敏并转成退出码。
        // 用法错误是 2(与 typer/click 一致),`--help` / `--version` 是 0。
        Err(mut error) => {
            redact_sensitive_error(&mut error);
            let _ = error.print();
            return if error.use_stderr() { 2 } else { 0 };
        }
    };

    init_logging(cli.verbose);

    match cli.command {
        Command::Download(args) => download(args),
        Command::Upload(args) => upload(args),
        Command::Info(args) => info(args),
    }
}

fn init_logging(verbose: bool) {
    let default = if verbose { "debug" } else { "info" };
    // RUST_LOG 优先,没设就用上面的默认级别。重复初始化(同进程里多次调用
    // [`run`],比如单元测试)会返回 Err,忽略即可。
    let _ = env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(default))
        .format_timestamp_secs()
        .try_init();
}

fn parse_sha256(raw: &str) -> Result<String, String> {
    if raw.len() == 64 && raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(raw.to_ascii_lowercase())
    } else {
        Err("expected 64 hexadecimal digits".into())
    }
}

fn file_sha256(path: &str) -> std::io::Result<String> {
    use ring::digest::{Context, SHA256};
    use std::io::{BufRead, BufReader};

    let mut reader = BufReader::with_capacity(64 * 1024, std::fs::File::open(path)?);
    let mut context = Context::new(&SHA256);
    loop {
        let bytes = reader.fill_buf()?;
        let count = bytes.len();
        if count == 0 {
            break;
        }
        context.update(bytes);
        reader.consume(count);
    }
    Ok(context
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

fn download(mut args: DownloadArgs) -> i32 {
    let options = DownloadOptions {
        overwrite: args.overwrite,
        worker_num: args.worker,
        block_size: args.block_size,
        max_retries: args.max_retries,
        resume: args.resume,
        progress: !args.silent,
        plain_progress: args.progress.as_deref() == Some("plain"),
        http: args.http.http_config(args.max_retries, 30),
        ..DownloadOptions::default()
    };

    if let Some(repo) = &args.github {
        match github::latest(repo, &args.url, &options.http, args.sha256.as_deref()) {
            Ok((url, digest)) => {
                args.url = url;
                args.sha256 = Some(digest);
            }
            Err(error) => {
                log::error!("GitHub release download failed: {error}");
                return 1;
            }
        }
    }
    let destination = args.output.unwrap_or_else(|| default_filename(&args.url));
    let multi = if args.auto { None } else { Some(!args.single) };
    if funget_core::download_auto(&args.url, &destination, multi, &options) {
        if let Some(expected) = args.sha256 {
            match file_sha256(&destination) {
                Ok(actual) if actual == expected => {}
                Ok(actual) => {
                    log::error!(
                        "SHA-256 mismatch for {destination}: expected {expected}, got {actual}"
                    );
                    return 1;
                }
                Err(error) => {
                    log::error!("Cannot verify {destination}: {error}");
                    return 1;
                }
            }
        }
        log::info!("Download completed: {destination}");
        0
    } else {
        log::error!("Download failed");
        1
    }
}

fn upload(args: UploadArgs) -> i32 {
    let options = UploadOptions {
        method: args.method.as_str().to_string(),
        chunk_size: args.chunk_size,
        max_retries: args.max_retries,
        // 上传侧的用户请求头单独存在 `UploadOptions.headers` 里,不走 HttpConfig ——
        // 那边的优先级是「配置头覆盖专属头」,而上传要求 Content-Length /
        // Content-Type 覆盖用户头,正好相反(见 funget-core/src/upload.rs)。
        headers: headers_from_pairs(args.http.headers.iter().map(|(k, v)| (k, v))),
        auth: args.http.user.clone(),
        timeout: args.http.timeout.unwrap_or(60) as i64,
        progress: !args.silent,
        plain_progress: args.progress.as_deref() == Some("plain"),
        transport: args.http.transport(),
        ..UploadOptions::default()
    };

    if funget_core::upload(&args.url, &args.file_path, &options) {
        log::info!("Upload completed: {}", args.file_path);
        0
    } else {
        log::error!("Upload failed");
        1
    }
}

fn info(args: InfoArgs) -> i32 {
    // 文件名从 URL 推导。Python 版这里把 filepath 写死成 `/tmp/funget-info`,
    // 于是 `Filename:` 永远打印 `funget-info` —— 那是 bug,不是契约,这版改掉了
    // (见 CHANGELOG 的「有意偏离」)。输出的四行格式保持不变。
    let url = args.url.as_str();
    let filename = default_filename(url);
    let options = DownloadOptions {
        http: args.http.http_config(3, 30),
        ..DownloadOptions::default()
    };
    match funget_core::file_info(url, &filename, &options) {
        Ok(details) if args.json => {
            println!(
                "{}",
                serde_json::json!({
                    "url": details.url,
                    "final_url": details.final_url,
                    "filename": details.filename,
                    "filesize": details.filesize,
                    "supports_range": details.supports_range,
                })
            );
            0
        }
        Ok(details) => {
            println!("URL: {}", details.url);
            // 只在真的发生了重定向时多打这一行:没重定向的输出仍是原来的四行。
            // 过去这种情况下只打原始地址、对落到哪里一个字都不说,排查起来很难受。
            if let Some(final_url) = &details.final_url {
                println!("Redirected to: {final_url}");
            }
            println!("Filename: {}", details.filename);
            println!("Size: {} bytes", thousands(details.filesize));
            println!(
                "Range requests: {}",
                if details.supports_range {
                    "supported"
                } else {
                    "unsupported"
                }
            );
            0
        }
        Err(error) => {
            log::error!("Error: {error}");
            1
        }
    }
}

/// 没给 `-o` 时从 URL 路径取安全的 basename,取不到或不安全就退回 `download`。
///
/// 等价于 Python 的 `os.path.basename(urlsplit(url).path) or "download"`,同时防止
/// query/fragment 里的 `/`、`..`/`.` 以及 Windows `\`/`:` 造成的路径穿越。
fn default_filename(url: &str) -> String {
    let without_scheme = url.split_once("://").map_or(url, |(_, rest)| rest);
    // 先切掉 query/fragment 再找 `/`,否则 `https://a.example?next=/evil.bin` 会把
    // query 里的片段误当成路径。
    let before_query = without_scheme.split(['?', '#']).next().unwrap_or("");
    let path = match before_query.find('/') {
        Some(index) => &before_query[index..],
        None => "",
    };
    // 末尾是 `/` 时 basename 为空 —— 和 Python 一样退回固定名,而不是取上一级目录名。
    match path.rsplit('/').next() {
        Some(name)
            if !name.is_empty()
                && !matches!(name, "." | "..")
                && !name.contains(['\\', '\0', ':']) =>
        {
            name.to_string()
        }
        _ => "download".to_string(),
    }
}

/// 三位一组加逗号,对应 Python 的 `f"{filesize:,}"`。
fn thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_size_like_python() {
        assert_eq!(thousands(0), "0");
        assert_eq!(thousands(999), "999");
        assert_eq!(thousands(1000), "1,000");
        assert_eq!(thousands(1234567), "1,234,567");
        assert_eq!(thousands(1_000_000_000), "1,000,000,000");
    }

    #[test]
    fn derives_filename_from_url() {
        assert_eq!(
            default_filename("https://a.example/dir/file.bin"),
            "file.bin"
        );
        assert_eq!(
            default_filename("https://a.example/file.bin?token=x"),
            "file.bin"
        );
        assert_eq!(default_filename("https://a.example/d/f.bin#frag"), "f.bin");
        // 路径为空或以 / 结尾时退回固定名,与 Python 的 `or "download"` 一致 ——
        // 尤其不能把主机名或上级目录名当成文件名。
        assert_eq!(default_filename("https://a.example/"), "download");
        assert_eq!(default_filename("https://a.example"), "download");
        assert_eq!(default_filename("https://a.example/dir/"), "download");
    }

    #[test]
    fn parses_the_same_short_flags_as_the_python_cli() {
        let cli = Cli::try_parse_from([
            "funget",
            "download",
            "http://x/y.bin",
            "-o",
            "out.bin",
            "-w",
            "4",
            "-b",
            "7",
            "-r",
            "2",
            "--single",
            "--overwrite",
            "--resume",
        ])
        .expect("参数应当解析成功");

        let Command::Download(args) = cli.command else {
            panic!("应当解析为 download 子命令");
        };
        assert_eq!(args.output.as_deref(), Some("out.bin"));
        assert_eq!(args.worker, 4);
        assert_eq!(args.block_size, 7);
        assert_eq!(args.max_retries, 2);
        assert!(args.single && args.overwrite && args.resume);
    }

    #[test]
    fn sha256_accepts_uppercase_and_checks_the_file_contents() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
        let expected = ring::digest::digest(&ring::digest::SHA256, &std::fs::read(path).unwrap());
        assert_eq!(
            format!("SHA256:{}", file_sha256(path).unwrap()),
            format!("{expected:?}")
        );
        assert_eq!(parse_sha256(&"AB".repeat(32)).unwrap(), "ab".repeat(32));
        assert!(parse_sha256(&"z".repeat(64)).is_err());
        assert!(parse_sha256("abc").is_err());
    }

    #[test]
    fn auto_and_single_are_mutually_exclusive() {
        let error = Cli::try_parse_from(["funget", "download", "http://x/y", "--auto", "--single"])
            .unwrap_err();
        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn upload_defaults_match_the_python_cli() {
        let cli = Cli::try_parse_from(["funget", "upload", "a.bin", "http://x/u"])
            .expect("参数应当解析成功");
        let Command::Upload(args) = cli.command else {
            panic!("应当解析为 upload 子命令");
        };
        assert_eq!(args.method.as_str(), "PUT");
        assert_eq!(args.chunk_size, 256 * 1024);
        assert_eq!(args.max_retries, 3);
    }

    /// 对应 `tests/test_script.py::test_upload_rejects_unknown_method_with_usage_error`。
    #[test]
    fn unknown_upload_method_is_a_usage_error() {
        assert_eq!(
            run(["funget", "upload", "a.bin", "http://x/u", "-m", "PATCH"]),
            2
        );
    }

    /// `--help` / `--version` 走 stdout 且退出码为 0。
    #[test]
    fn help_exits_zero_and_lists_every_command() {
        assert_eq!(run(["funget", "--help"]), 0);

        let error = Cli::try_parse_from(["funget", "--help"]).expect_err("--help 应当短路");
        let text = error.to_string();
        for command in ["download", "upload", "info"] {
            assert!(text.contains(command), "帮助里缺少 {command}: {text}");
        }
    }

    /// 帮助文案必须全英文,和 1.1.70 的 typer CLI 一致。
    ///
    /// 这条是防回归用的:clap 会把 `///` 文档注释原样当帮助文本打给用户,
    /// 哪天有人顺手用中文写了参数说明,这里会立刻红。
    #[test]
    fn help_text_is_ascii_only() {
        let mut command = <Cli as clap::CommandFactory>::command();
        command.build();

        let mut pending = vec![command];
        while let Some(current) = pending.pop() {
            let rendered = current.clone().render_long_help().to_string();
            assert!(
                rendered.is_ascii(),
                "`{}` 的帮助里混进了非 ASCII 文案:\n{rendered}",
                current.get_name()
            );
            pending.extend(current.get_subcommands().cloned());
        }
    }

    /// 新增的 curl 风味开关全部解析到 `TransportOptions` / `HttpConfig` 上。
    #[test]
    fn parses_the_curl_style_http_flags() {
        let cli = Cli::try_parse_from([
            "funget",
            "download",
            "http://x/y.bin",
            "-H",
            "X-Token: abc",
            "-H",
            "Accept:application/json",
            "-u",
            "alice:s3cret",
            "-A",
            "me/1.0",
            "--timeout",
            "7",
            "-x",
            "socks5://127.0.0.1:1080",
            "-k",
            "--cacert",
            "/tmp/a.pem",
            "--no-native-certs",
            "--no-location",
            "--max-redirs",
            "3",
            "-s",
        ])
        .expect("参数应当解析成功");

        let Command::Download(args) = cli.command else {
            panic!("应当解析为 download 子命令");
        };
        assert!(args.silent);
        assert_eq!(
            args.http.headers,
            vec![
                ("X-Token".to_string(), "abc".to_string()),
                // 冒号后没有空格也要认,值两侧的空格一律去掉。
                ("Accept".to_string(), "application/json".to_string()),
            ]
        );
        let user = args.http.user.as_ref().expect("应当解析出凭据");
        assert_eq!(
            (user.username.as_str(), user.password.as_str()),
            ("alice", "s3cret")
        );

        let transport = args.http.transport();
        assert!(transport.insecure);
        assert!(!transport.native_certs);
        assert!(!transport.follow_redirects);
        assert_eq!(transport.max_redirects, 3);
        assert_eq!(transport.proxy.as_deref(), Some("socks5://127.0.0.1:1080"));
        assert_eq!(transport.user_agent.as_deref(), Some("me/1.0"));
        assert_eq!(transport.ca_certs, vec![PathBuf::from("/tmp/a.pem")]);

        assert_eq!(args.http.http_config(3, 30).timeout, Duration::from_secs(7));
    }

    /// 不传 `--timeout` 时各子命令用自己的默认值 —— 共享结构体不能把 upload 的
    /// 60 秒悄悄改成 download 的 30 秒。
    #[test]
    fn timeout_defaults_stay_per_subcommand() {
        let cli = Cli::try_parse_from(["funget", "download", "http://x/y.bin"]).expect("解析");
        let Command::Download(args) = cli.command else {
            panic!("应当解析为 download 子命令");
        };
        assert!(args.http.timeout.is_none());
        assert_eq!(
            args.http.http_config(3, 30).timeout,
            Duration::from_secs(30)
        );

        let cli = Cli::try_parse_from(["funget", "upload", "a.bin", "http://x/u"]).expect("解析");
        let Command::Upload(args) = cli.command else {
            panic!("应当解析为 upload 子命令");
        };
        assert_eq!(args.http.timeout.unwrap_or(60), 60);
    }

    /// 默认不带 `-A` 时发自己的版本号,且默认跟随重定向(与 wget 一致)。
    #[test]
    fn transport_defaults_match_the_documented_behaviour() {
        let cli = Cli::try_parse_from(["funget", "info", "http://x/y.bin"]).expect("解析");
        let Command::Info(args) = cli.command else {
            panic!("应当解析为 info 子命令");
        };
        let transport = args.http.transport();
        assert_eq!(transport.user_agent.as_deref(), Some(USER_AGENT));
        assert!(transport.user_agent.expect("UA").starts_with("funget/"));
        assert!(transport.follow_redirects);
        assert_eq!(transport.max_redirects, 10);
        assert!(transport.native_certs && !transport.insecure);
        assert!(transport.proxy.is_none() && transport.ca_certs.is_empty());
    }

    /// 畸形的 `-H` / `-u` 是**用法错误、退出码 2**,而不是跑起来之后才失败。
    /// curl 对畸形的 `-H` 是静默忽略的,这里刻意更严。
    #[test]
    fn malformed_header_or_credentials_are_usage_errors() {
        for bad in [
            vec!["funget", "download", "http://x/y.bin", "-H", "no-colon"],
            // 冒号前为空 → 请求头没有名字。
            vec!["funget", "download", "http://x/y.bin", "-H", ": value"],
            vec!["funget", "download", "http://x/y.bin", "-u", "nocolon"],
            vec!["funget", "info", "http://x/y.bin", "-H", "no-colon"],
            vec!["funget", "upload", "a.bin", "http://x/u", "-u", "nocolon"],
        ] {
            assert_eq!(run(bad.clone()), 2, "{bad:?} 应当是用法错误");
        }

        // `-u user:` 是空密码(curl 的写法),不是错误。
        let cli = Cli::try_parse_from(["funget", "download", "http://x/y.bin", "-u", "bob:"])
            .expect("空密码应当被接受");
        let Command::Download(args) = cli.command else {
            panic!("应当解析为 download 子命令");
        };
        let user = args.http.user.expect("应当解析出凭据");
        assert_eq!(
            (user.username.as_str(), user.password.as_str()),
            ("bob", "")
        );
    }

    /// 小写方法名也接受 —— 比 typer 的 Literal 宽松一点,但不影响上面那条用法错误。
    #[test]
    fn method_accepts_lowercase() {
        let cli = Cli::try_parse_from(["funget", "upload", "a.bin", "http://x/u", "-m", "post"])
            .expect("小写方法名应当被接受");
        let Command::Upload(args) = cli.command else {
            panic!("应当解析为 upload 子命令");
        };
        assert_eq!(args.method.as_str(), "POST");
    }

    #[test]
    fn default_filename_blocks_query_injection_and_path_traversal() {
        for tricky in [
            "https://a.example?next=/evil.bin",
            "https://a.example?next=https://evil.com/pwned.sh",
            "https://a.example#frag/evil.bin",
            "https://a.example/dir/..",
            "https://a.example/dir/.",
            "https://a.example/..%5Cevil.exe",
            "https://a.example/..\\..\\evil.exe",
            "https://a.example/C:evil.exe",
        ] {
            if tricky.contains("%5C") {
                // 百分号编码的字符在本地只是普通文件名，不触发目录穿越。
                assert_eq!(default_filename(tricky), "..%5Cevil.exe");
            } else {
                assert_eq!(default_filename(tricky), "download", "输入: {tricky}");
            }
        }
    }

    #[test]
    fn sensitive_parse_errors_redact_credentials_and_tokens() {
        for (args, secret) in [
            (
                vec!["funget", "download", "http://x/y", "-u", "TOPSECRET_PW"],
                "TOPSECRET_PW",
            ),
            (
                vec!["funget", "download", "http://x/y", "--user=TOPSECRET_EQ"],
                "TOPSECRET_EQ",
            ),
            (
                vec![
                    "funget",
                    "upload",
                    "a.bin",
                    "http://x/u",
                    "-u",
                    "TOPSECRET_UP",
                ],
                "TOPSECRET_UP",
            ),
            (
                vec!["funget", "info", "http://x/y", "--header=TOPSECRET_INFO"],
                "TOPSECRET_INFO",
            ),
            (
                vec![
                    "funget",
                    "download",
                    "http://x/y",
                    "-H",
                    "Authorization Bearer TOPSECRET_TOK",
                ],
                "TOPSECRET_TOK",
            ),
            (
                vec!["funget", "download", "http://x/y", "-H", ": TOPSECRET_TOK"],
                "TOPSECRET_TOK",
            ),
            (
                vec![
                    "funget",
                    "download",
                    "http://x/y",
                    "-H",
                    "Authorization: bad\r\nTOPSECRET_TOK",
                ],
                "TOPSECRET_TOK",
            ),
            (
                vec![
                    "funget",
                    "download",
                    "http://x/y",
                    "-H",
                    "Bearer TOPSECRET_TOK:part2",
                ],
                "TOPSECRET_TOK",
            ),
        ] {
            let mut err = Cli::try_parse_from(args).unwrap_err();
            redact_sensitive_error(&mut err);
            let rendered = err.to_string();
            assert!(
                !rendered.contains(secret),
                "错误输出泄漏了凭据 {secret}: {rendered}"
            );
            assert!(
                rendered.contains("<redacted>"),
                "敏感参数错误应当显示 <redacted>: {rendered}"
            );
        }

        // 缺少参数值时不应当把空值伪装成 invalid value '<redacted>'。
        let mut missing =
            Cli::try_parse_from(["funget", "download", "http://x/y", "-u"]).unwrap_err();
        redact_sensitive_error(&mut missing);
        let missing_text = missing.to_string();
        assert!(
            missing_text.contains("a value is required") && !missing_text.contains("<redacted>"),
            "缺值报错不应被误改为 <redacted>: {missing_text}"
        );

        // 非敏感参数报错保持原值不被脱敏。
        let mut non_sensitive =
            Cli::try_parse_from(["funget", "upload", "a.bin", "http://x/u", "-m", "PATCH"])
                .unwrap_err();
        redact_sensitive_error(&mut non_sensitive);
        let ns_text = non_sensitive.to_string();
        assert!(
            ns_text.contains("PATCH") && !ns_text.contains("<redacted>"),
            "非敏感参数报错不应被脱敏: {ns_text}"
        );
    }

    #[test]
    fn invalid_headers_numeric_bounds_and_github_repo_are_usage_errors() {
        for bad in [
            vec!["funget", "download", "http://x/y", "-H", "Bad Name: val"],
            vec!["funget", "download", "http://x/y", "-H", "X-Key: a\r\nb"],
            vec!["funget", "download", "http://x/y", "--timeout", "0"],
            vec![
                "funget",
                "upload",
                "a.bin",
                "http://x/u",
                "--timeout",
                "9223372036854775808",
            ],
            vec!["funget", "download", "http://x/y", "-w", "0"],
            vec!["funget", "download", "http://x/y", "-b", "0"],
            vec!["funget", "upload", "a.bin", "http://x/u", "-c", "0"],
            vec!["funget", "upload", "a.bin", "http://x/u", "-c=-1"],
            vec!["funget", "upload", "a.bin", "http://x/u", "-r=-1"],
            vec!["funget", "download", "--github", "badrepo", "asset.bin"],
            vec!["funget", "download", "--github", "a/..", "asset.bin"],
        ] {
            assert_eq!(run(bad.clone()), 2, "{bad:?} 应当返回用法错误退出码 2");
        }
        // `upload -r 0` 表示不重试、`--timeout i64::MAX` 为允许上界，均应当被接受。
        assert!(
            Cli::try_parse_from(["funget", "upload", "a.bin", "http://x/u", "-r", "0"]).is_ok()
        );
        assert!(Cli::try_parse_from([
            "funget",
            "upload",
            "a.bin",
            "http://x/u",
            "--timeout",
            "9223372036854775807",
        ])
        .is_ok());
    }

    #[test]
    fn download_cli_enforces_sha256_verification() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let body = b"funget cli sha256 verification payload";
        let expected_sha = {
            let digest = ring::digest::digest(&ring::digest::SHA256, body);
            digest
                .as_ref()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for _ in 0..6 {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut req = [0u8; 1024];
                let n = stream.read(&mut req).unwrap_or(0);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                if !req[..n].starts_with(b"HEAD") {
                    let _ = stream.write_all(body);
                }
            }
        });

        let base = std::env::temp_dir().join(format!("funget-cli-sha-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&base);
        let out = base.join("asset.bin");
        let out_str = out.to_str().unwrap().to_string();
        let url = format!("http://{addr}/asset.bin");

        assert_eq!(
            run([
                "funget",
                "download",
                &url,
                "-o",
                &out_str,
                "--single",
                "-s",
                "--sha256",
                &expected_sha,
            ]),
            0
        );
        // 摘要不匹配时即使文件已存在被跳过，也必须返回退出码 1。
        let wrong_sha = "0".repeat(64);
        assert_eq!(
            run([
                "funget", "download", &url, "-o", &out_str, "--single", "-s", "--sha256",
                &wrong_sha,
            ]),
            1
        );

        let _ = std::fs::remove_dir_all(&base);
        drop(handle);
    }
}
