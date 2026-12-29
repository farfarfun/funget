//! 下载路径的行为契约测试。
//!
//! 这些测试锁的是「与 1.1.70 版 Python 实现逐条对齐」的那些行为,而不是
//! 「我觉得应该怎样」。每个测试上方注明它对应哪一条契约。

mod common;

use std::path::Path;

use common::{payload, Behavior, TestServer};
use funget_core::client::headers_from_pairs;
use funget_core::{
    download_auto, download_multi, download_single, DownloadOptions, HttpConfig, TransportOptions,
};

const MIB: usize = 1024 * 1024;

fn options(mutate: impl FnOnce(&mut DownloadOptions)) -> DownloadOptions {
    let mut options = DownloadOptions {
        progress: false,
        ..Default::default()
    };
    mutate(&mut options);
    options
}

fn sidecar(path: &Path) -> std::path::PathBuf {
    funget_core::resume::sidecar_path(path)
}

#[test]
fn multi_download_reproduces_the_bytes_exactly() {
    let body = payload(4 * MIB);
    let server = TestServer::start(body.clone());
    let dir = tempfile::tempdir().expect("创建临时目录");
    let target = dir.path().join("out.bin");

    let ok = download_multi(
        &server.url(),
        target.to_str().expect("路径"),
        &options(|o| {
            o.worker_num = 4;
            o.block_size = 1;
        }),
    );

    assert!(ok, "下载应当成功");
    assert_eq!(std::fs::read(&target).expect("读回文件"), body);
    // 真的走了多块并发,而不是悄悄退化成单线程。
    assert!(
        server.ranges().len() > 2,
        "期望多个 Range 请求,实际: {:?}",
        server.ranges()
    );
    assert!(!sidecar(&target).exists(), "成功后状态文件应当被删除");
}

/// 契约 4:文件已存在且大小一致则跳过,不重新下载。
#[test]
fn skips_when_the_local_file_is_already_complete() {
    let body = payload(3 * MIB);
    let server = TestServer::start(body.clone());
    let dir = tempfile::tempdir().expect("创建临时目录");
    let target = dir.path().join("out.bin");

    // 大小相同但内容不同:跳过逻辑只看大小,所以内容必须原封不动。
    let placeholder = vec![0xAAu8; body.len()];
    std::fs::write(&target, &placeholder).expect("预置文件");

    let ok = download_multi(
        &server.url(),
        target.to_str().expect("路径"),
        &options(|_| {}),
    );

    assert!(ok, "已完整的文件应当直接返回成功");
    assert_eq!(std::fs::read(&target).expect("读回文件"), placeholder);

    // overwrite=true 时必须真的重下。
    let ok = download_multi(
        &server.url(),
        target.to_str().expect("路径"),
        &options(|o| o.overwrite = true),
    );
    assert!(ok);
    assert_eq!(std::fs::read(&target).expect("读回文件"), body);
}

/// 契约 1:严格大于 10 MiB 且支持 Range 才走多线程。
#[test]
fn auto_select_uses_the_ten_mib_boundary() {
    let dir = tempfile::tempdir().expect("创建临时目录");

    // 恰好 10 MiB —— 单线程。只需一次 HEAD 和一次完整 GET。
    let server = TestServer::start(payload(10 * MIB));
    let target = dir.path().join("exactly.bin");
    assert!(download_auto(
        &server.url(),
        target.to_str().expect("路径"),
        None,
        &options(|_| {})
    ));
    assert!(server.ranges().is_empty());
    assert_eq!(server.request_count(), 2);

    // 10 MiB + 1 —— 多线程。
    let server = TestServer::start(payload(10 * MIB + 1));
    let target = dir.path().join("one_more.bin");
    assert!(download_auto(
        &server.url(),
        target.to_str().expect("路径"),
        None,
        &options(|_| {})
    ));
    assert!(
        server.ranges().len() > 1,
        "超过 10 MiB 应当走多线程,实际 Range 请求数: {}",
        server.ranges().len()
    );
}

/// 不支持 Range 的服务端必须退回单线程,而不是把整个文件重复写进每个分块。
#[test]
fn falls_back_to_a_single_block_without_range_support() {
    let body = payload(2 * MIB);
    let server = TestServer::start(body.clone());
    server.set_behavior(Behavior {
        supports_range: false,
        ..Default::default()
    });
    let dir = tempfile::tempdir().expect("创建临时目录");
    let target = dir.path().join("out.bin");

    let ok = download_multi(
        &server.url(),
        target.to_str().expect("路径"),
        &options(|o| {
            o.worker_num = 4;
            o.block_size = 1;
        }),
    );

    assert!(ok, "不支持 Range 时仍应下载成功");
    assert_eq!(std::fs::read(&target).expect("读回文件"), body);
}

/// 续传主路径:中断 → 保留状态 → 再跑一次补齐。
#[test]
fn resume_continues_from_the_sidecar() {
    let body = payload(4 * MIB);
    let server = TestServer::start(body.clone());
    // 每个分块只发 64 KiB 就断线。
    server.set_behavior(Behavior {
        truncate_body_at: Some(64 * 1024),
        ..Default::default()
    });

    let dir = tempfile::tempdir().expect("创建临时目录");
    let target = dir.path().join("out.bin");
    let config = |o: &mut DownloadOptions| {
        o.worker_num = 4;
        o.block_size = 1;
        o.max_retries = 0;
        o.resume = true;
        o.http = HttpConfig {
            max_retries: 0,
            ..HttpConfig::default()
        };
    };

    let ok = download_multi(
        &server.url(),
        target.to_str().expect("路径"),
        &options(config),
    );
    assert!(!ok, "传输被掐断,这一次应当失败");
    assert!(sidecar(&target).exists(), "失败后应当留下续传状态");
    let partial = std::fs::metadata(&target).expect("读取元数据").len();
    assert_eq!(partial, body.len() as u64, "预分配后文件应为完整大小");

    // 恢复正常,再跑一次。
    server.set_behavior(Behavior::default());
    let before = server.request_count();
    let ok = download_multi(
        &server.url(),
        target.to_str().expect("路径"),
        &options(config),
    );

    assert!(ok, "第二次应当补齐并成功");
    assert_eq!(std::fs::read(&target).expect("读回文件"), body);
    assert!(!sidecar(&target).exists(), "成功后状态文件应当被删除");

    // 续传的意义在于只补差额:第二次请求的 Range 必须从非 0 偏移开始。
    let resumed: Vec<String> = server.ranges().into_iter().skip(before).collect();
    assert!(
        resumed.iter().any(|range| !range.starts_with("bytes=0-")),
        "第二次应当从断点处继续,实际请求: {resumed:?}"
    );
}

/// 不开续传时失败必须把文件截断到 0。
///
/// 这是在修一个 Python 版就存在的静默损坏:分块写是定位写,只要最后一块写成功,
/// 文件大小就等于远端大小。下一次 `overwrite=False` 的调用会命中「已完整」检查,
/// 把一个中间有空洞的坏文件当成下载完成返回 `True`。
#[test]
fn failed_download_without_resume_leaves_no_usable_file() {
    let body = payload(4 * MIB);
    let server = TestServer::start(body.clone());
    server.set_behavior(Behavior {
        truncate_body_at: Some(16 * 1024),
        ..Default::default()
    });

    let dir = tempfile::tempdir().expect("创建临时目录");
    let target = dir.path().join("out.bin");
    let config = |o: &mut DownloadOptions| {
        o.worker_num = 4;
        o.block_size = 1;
        o.max_retries = 0;
        o.http = HttpConfig {
            max_retries: 0,
            ..HttpConfig::default()
        };
    };

    assert!(!download_multi(
        &server.url(),
        target.to_str().expect("路径"),
        &options(config)
    ));
    assert_eq!(
        std::fs::metadata(&target).expect("读取元数据").len(),
        0,
        "失败后残缺文件必须被截断,否则会被下一次调用误判为已完成"
    );
    assert!(!sidecar(&target).exists());

    // 关键断言:再调一次(overwrite=false)不能直接返回成功了事。
    server.set_behavior(Behavior::default());
    assert!(download_multi(
        &server.url(),
        target.to_str().expect("路径"),
        &options(config)
    ));
    assert_eq!(std::fs::read(&target).expect("读回文件"), body);
}

/// 远端内容换了,旧状态必须整个作废,而不是把两个版本拼起来。
#[test]
fn stale_sidecar_is_discarded_when_the_etag_changes() {
    let first = payload(4 * MIB);
    let server = TestServer::start(first.clone());
    server.set_behavior(Behavior {
        truncate_body_at: Some(64 * 1024),
        ..Default::default()
    });

    let dir = tempfile::tempdir().expect("创建临时目录");
    let target = dir.path().join("out.bin");
    let config = |o: &mut DownloadOptions| {
        o.worker_num = 4;
        o.block_size = 1;
        o.max_retries = 0;
        o.resume = true;
        o.http = HttpConfig {
            max_retries: 0,
            ..HttpConfig::default()
        };
    };

    assert!(!download_multi(
        &server.url(),
        target.to_str().expect("路径"),
        &options(config)
    ));
    assert!(sidecar(&target).exists());

    // 同样长度、不同内容、不同 ETag —— 只有指纹校验能发现。
    let second: Vec<u8> = first.iter().map(|byte| byte ^ 0xFF).collect();
    server.set_body(second.clone());
    server.set_behavior(Behavior {
        etag: Some("\"v2\"".to_string()),
        ..Default::default()
    });

    assert!(download_multi(
        &server.url(),
        target.to_str().expect("路径"),
        &options(config)
    ));
    assert_eq!(
        std::fs::read(&target).expect("读回文件"),
        second,
        "ETag 变了就必须整个重下,不能混入上一版的字节"
    );
}

/// 单线程路径的续传:靠 sidecar 指纹 + If-Range 两道校验。
#[test]
fn single_download_resumes_and_restarts_correctly() {
    let body = payload(512 * 1024);
    let server = TestServer::start(body.clone());
    server.set_behavior(Behavior {
        truncate_body_at: Some(32 * 1024),
        ..Default::default()
    });

    let dir = tempfile::tempdir().expect("创建临时目录");
    let target = dir.path().join("out.bin");
    let config = |o: &mut DownloadOptions| {
        o.resume = true;
        o.max_retries = 0;
        o.http = HttpConfig {
            max_retries: 0,
            ..HttpConfig::default()
        };
    };

    assert!(!download_single(
        &server.url(),
        target.to_str().expect("路径"),
        &options(config)
    ));
    let partial = std::fs::metadata(&target).expect("读取元数据").len();
    assert_eq!(partial, 32 * 1024, "单线程是顺序写,文件长度就是已完成量");
    assert!(sidecar(&target).exists());

    // 模拟 Ctrl+C 前最后几次写入已落盘，状态文件还停在 32 KiB。
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(&target)
        .unwrap()
        .write_all(&[0xff; 4096])
        .unwrap();

    server.set_behavior(Behavior::default());
    let before = server.ranges().len();
    assert!(download_single(
        &server.url(),
        target.to_str().expect("路径"),
        &options(config)
    ));
    assert_eq!(std::fs::read(&target).expect("读回文件"), body);
    assert!(!sidecar(&target).exists());

    let resumed: Vec<String> = server.ranges().into_iter().skip(before).collect();
    assert!(
        resumed.iter().any(|range| range == "bytes=32768-"),
        "应当从 32768 处续传,实际: {resumed:?}"
    );
}

/// 服务端换了内容时,单线程续传要靠 If-Range 自动退回整文件重下。
#[test]
fn single_download_restarts_when_if_range_does_not_match() {
    let first = payload(256 * 1024);
    let server = TestServer::start(first.clone());
    server.set_behavior(Behavior {
        truncate_body_at: Some(16 * 1024),
        ..Default::default()
    });

    let dir = tempfile::tempdir().expect("创建临时目录");
    let target = dir.path().join("out.bin");
    let config = |o: &mut DownloadOptions| {
        o.resume = true;
        o.max_retries = 0;
        o.http = HttpConfig {
            max_retries: 0,
            ..HttpConfig::default()
        };
    };

    assert!(!download_single(
        &server.url(),
        target.to_str().expect("路径"),
        &options(config)
    ));

    // 长度不变、内容和 ETag 都变了。
    let second: Vec<u8> = first.iter().map(|byte| byte.wrapping_add(7)).collect();
    server.set_body(second.clone());
    server.set_behavior(Behavior {
        etag: Some("\"v2\"".to_string()),
        ..Default::default()
    });

    assert!(download_single(
        &server.url(),
        target.to_str().expect("路径"),
        &options(config)
    ));
    assert_eq!(std::fs::read(&target).expect("读回文件"), second);
}

/// 契约:调用方传入的 headers **覆盖** Range 等专属头。
///
/// 这个顺序来自 Python 的 `headers = {"Range": ...}; headers.update(self.headers)`。
/// 行为本身很别扭(等于让调用方能把分块下载搞坏),但它是冻结的契约,
/// 这里用测试把它钉死,免得日后被"顺手优化"掉。
#[test]
fn caller_headers_override_the_range_header() {
    let body = payload(2 * MIB);
    let server = TestServer::start(body);
    let dir = tempfile::tempdir().expect("创建临时目录");
    let target = dir.path().join("out.bin");

    let _ = download_multi(
        &server.url(),
        target.to_str().expect("路径"),
        &options(|o| {
            o.max_retries = 0;
            o.http = HttpConfig {
                headers: headers_from_pairs([("Range", "bytes=0-9")]),
                max_retries: 0,
                ..HttpConfig::default()
            };
        }),
    );

    assert!(
        server.ranges().iter().all(|range| range == "bytes=0-9"),
        "调用方的 Range 应当覆盖掉内部计算的分块区间,实际: {:?}",
        server.ranges()
    );
}

/// 契约 11:`auth` 走 Basic。
#[test]
fn basic_auth_is_sent() {
    let body = payload(64 * 1024);
    let server = TestServer::start(body.clone());
    let dir = tempfile::tempdir().expect("创建临时目录");
    let target = dir.path().join("out.bin");

    assert!(download_single(
        &server.url(),
        target.to_str().expect("路径"),
        &options(|o| {
            o.http = HttpConfig {
                auth: Some(funget_core::Auth {
                    username: "alice".into(),
                    password: "s3cret".into(),
                }),
                ..HttpConfig::default()
            };
        })
    ));

    // base64("alice:s3cret")
    assert_eq!(
        server.last_header("authorization").as_deref(),
        Some("Basic YWxpY2U6czNjcmV0")
    );
}

/// 契约 5:四个公开函数永不抛异常(Rust 侧即永不 panic),一律返回 bool。
#[test]
fn never_panics_on_hostile_input() {
    let dir = tempfile::tempdir().expect("创建临时目录");
    let target = dir.path().join("out.bin");
    let path = target.to_str().expect("路径");

    // 关掉重试:默认的 3 次指数退避会让每个坏 URL 空等约 20 秒,
    // 而这个测试要验的是「不 panic」,不是退避时长(那个由 `gives_up_after_exhausting_retries` 覆盖)。
    let fast = |o: &mut DownloadOptions| {
        o.max_retries = 0;
        o.http = HttpConfig {
            max_retries: 0,
            timeout: std::time::Duration::from_secs(2),
            ..HttpConfig::default()
        };
    };

    // 非法 URL、连不上的地址、各种零值参数
    for url in ["", "not a url", "http://", "http://127.0.0.1:1/x"] {
        assert!(!download_auto(url, path, None, &options(fast)));
        assert!(!download_multi(url, path, &options(fast)));
        assert!(!download_single(url, path, &options(fast)));
    }

    let server = TestServer::start(payload(1024));
    assert!(!download_multi(
        &server.url(),
        path,
        &options(|o| o.worker_num = 0)
    ));
    assert!(!download_multi(
        &server.url(),
        path,
        &options(|o| o.block_size = 0)
    ));
    assert!(!download_single(
        &server.url(),
        path,
        &options(|o| o.chunk_size = 0)
    ));

    // 空文件名 / 指向目录的路径
    assert!(!download_single(
        &server.url(),
        dir.path().to_str().expect("路径"),
        &options(|_| {})
    ));
}

/// 契约 8:写之前先 mkdir -p。
#[test]
fn creates_missing_parent_directories() {
    let body = payload(128 * 1024);
    let server = TestServer::start(body.clone());
    let dir = tempfile::tempdir().expect("创建临时目录");
    let target = dir.path().join("a/b/c/out.bin");

    assert!(download_single(
        &server.url(),
        target.to_str().expect("路径"),
        &options(|_| {})
    ));
    assert_eq!(std::fs::read(&target).expect("读回文件"), body);
}

/// 服务端持续返回 5xx 时要重试、最终返回 false,而不是卡死或 panic。
#[test]
fn gives_up_after_exhausting_retries() {
    let server = TestServer::start(payload(64 * 1024));
    server.set_behavior(Behavior {
        status_override: Some(503),
        ..Default::default()
    });
    let dir = tempfile::tempdir().expect("创建临时目录");
    let target = dir.path().join("out.bin");

    assert!(!download_single(
        &server.url(),
        target.to_str().expect("路径"),
        &options(|o| {
            o.max_retries = 1;
            o.http = HttpConfig {
                max_retries: 1,
                ..HttpConfig::default()
            };
        })
    ));
}

// ---------------------------------------------------------------------------
// 重定向。以下四条锁的是 1.1.72 修掉的那个缺陷:并发分块曾经让每个 worker 各自
// 从原始地址重走一遍重定向链。
// ---------------------------------------------------------------------------

/// 起一对服务:`origin` 只回 302,真正的字节在返回的那个 `TestServer` 上。
fn redirecting_pair(body: Vec<u8>) -> (TestServer, TestServer) {
    let origin = TestServer::start(Vec::new());
    let target = TestServer::start(body);
    origin.set_behavior(Behavior {
        redirect_to: Some(target.url()),
        ..Default::default()
    });
    (origin, target)
}

/// 分块请求打到源站的 Range 请求数 —— 把 Range 支持探测那一发排除掉。
///
/// 探测本身就带 `Range: bytes=0-100`(`probe.rs` 里是写死的),它是**解析**重定向的
/// 那一次请求,正是修复之后仍然应该打到源站的;要数的是分块请求有没有漏过来。
fn chunk_ranges(server: &TestServer) -> Vec<String> {
    server
        .ranges()
        .into_iter()
        .filter(|range| range != "bytes=0-100")
        .collect()
}

/// 重定向只在探测时解析一次,之后所有分块都打解析后的地址。
///
/// 这一条是修复前后的分水岭:改 `worker_num` 不能改变源站收到的请求数。修复前
/// 源站会收到 `2 + 分块数` 次请求(每个分块一条独立的重定向链)。
#[test]
fn redirect_is_resolved_once_regardless_of_concurrency() {
    let body = payload(5 * MIB);
    let (origin, target) = redirecting_pair(body.clone());
    let dir = tempfile::tempdir().expect("创建临时目录");

    for worker_num in [1usize, 8] {
        let out = dir.path().join(format!("out-{worker_num}.bin"));
        let before = origin.request_count();

        let ok = download_multi(
            &origin.url(),
            out.to_str().expect("路径"),
            &options(|o| {
                o.worker_num = worker_num;
                o.block_size = 1;
            }),
        );

        assert!(ok, "worker_num={worker_num} 时下载应当成功");
        assert_eq!(
            std::fs::read(&out).expect("读回文件"),
            body,
            "worker_num={worker_num} 时内容应当逐字节一致"
        );
        // 恒为 2:HEAD 探大小 + GET 探 Range。两者都是解析重定向的请求,与并发数无关。
        assert_eq!(
            origin.request_count() - before,
            2,
            "worker_num={worker_num} 时源站请求数应当恒为 2,实际 {}",
            origin.request_count() - before
        );
    }

    // 分块请求一个都不许落在源站上。
    assert!(
        chunk_ranges(&origin).is_empty(),
        "源站不该收到分块请求,实际: {:?}",
        chunk_ranges(&origin)
    );
    // 反面确认:分块确实发生了,只是全打在解析后的地址上。
    assert!(
        chunk_ranges(&target).len() > 2,
        "期望多个分块落在解析后的地址上,实际: {:?}",
        chunk_ranges(&target)
    );
}

#[test]
fn authenticated_chunks_follow_the_clients_redirect_policy() {
    let body = payload(2 * MIB);
    let (origin, target) = redirecting_pair(body.clone());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("out.bin");
    assert!(download_multi(
        &origin.url(),
        path.to_str().unwrap(),
        &options(|o| {
            o.block_size = 1;
            o.http.auth = Some(funget_core::Auth {
                username: "alice".into(),
                password: "test".into(),
            });
        })
    ));
    assert_eq!(std::fs::read(path).unwrap(), body);
    assert!(origin.last_header("authorization").is_some());
    assert!(target.last_header("authorization").is_none());
}

#[test]
fn info_distinguishes_an_empty_resource_from_a_missing_one() {
    let server = TestServer::start(Vec::new());
    let info = || funget_core::file_info(&server.url(), "file.bin", &options(|_| {}));
    assert_eq!(info().unwrap().filesize, 0);
    server.set_behavior(Behavior {
        status_override: Some(404),
        ..Default::default()
    });
    assert!(matches!(
        info(),
        Err(funget_core::Error::Status { status: 404 })
    ));
}

/// 续传指纹必须记**原始**地址:重定向目标换了也要认出是同一份文件。
///
/// 这是「指纹不能用解析后的地址」那条注释的回归网。第二次运行时源站指向另一个
/// **路径**(而不是只换端口)—— `safe_url()` 只取 host,换端口在它眼里是同一个
/// 地址,那样这条测试就什么都证明不了了。
#[test]
fn resume_survives_a_changed_redirect_target() {
    let body = payload(4 * MIB);
    let (origin, first) = redirecting_pair(body.clone());
    // 每个分块只发 64 KiB 就断线。
    first.set_behavior(Behavior {
        truncate_body_at: Some(64 * 1024),
        ..Default::default()
    });

    let dir = tempfile::tempdir().expect("创建临时目录");
    let target = dir.path().join("out.bin");
    let config = |o: &mut DownloadOptions| {
        o.worker_num = 4;
        o.block_size = 1;
        o.max_retries = 0;
        o.resume = true;
        o.http = HttpConfig {
            max_retries: 0,
            ..HttpConfig::default()
        };
    };

    let ok = download_multi(
        &origin.url(),
        target.to_str().expect("路径"),
        &options(config),
    );
    assert!(!ok, "传输被掐断,这一次应当失败");
    assert!(sidecar(&target).exists(), "失败后应当留下续传状态");

    // 换成一个**完全不同**的后端、而且路径也不同,模拟 CDN 换了边缘节点。
    let second = TestServer::start(body.clone());
    origin.set_behavior(Behavior {
        redirect_to: Some(second.url_at("edge-2/payload.bin")),
        ..Default::default()
    });

    let ok = download_multi(
        &origin.url(),
        target.to_str().expect("路径"),
        &options(config),
    );
    assert!(ok, "换了重定向目标之后应当补齐并成功");
    assert_eq!(std::fs::read(&target).expect("读回文件"), body);
    assert!(!sidecar(&target).exists(), "成功后状态文件应当被删除");

    // 真的命中了续传:每个分块都从断点处继续,没有任何一块从块首重来。
    // 指纹若改用解析后的地址,这里会看到 `bytes=0-...`(第 0 块从头重下)。
    let resumed = chunk_ranges(&second);
    assert!(!resumed.is_empty(), "第二次应当发出分块请求");
    assert!(
        resumed.iter().all(|range| !range.starts_with("bytes=0-")),
        "每个分块都该从断点继续,实际请求: {resumed:?}"
    );
}

/// `follow_redirects = false` 时 302 不跟随,下载失败且不留下残缺文件。
#[test]
fn redirects_can_be_disabled() {
    let (origin, _target) = redirecting_pair(payload(5 * MIB));
    let dir = tempfile::tempdir().expect("创建临时目录");
    let out = dir.path().join("out.bin");

    assert!(!download_multi(
        &origin.url(),
        out.to_str().expect("路径"),
        &options(|o| {
            o.max_retries = 0;
            o.http = HttpConfig {
                max_retries: 0,
                transport: TransportOptions {
                    follow_redirects: false,
                    ..TransportOptions::default()
                },
                ..HttpConfig::default()
            };
        })
    ));
    assert!(!out.exists(), "探测不到大小就不该落地任何文件");
}

/// `max_redirects` 真的接到了 reqwest 上:0 跳上限连一跳都不许。
#[test]
fn redirect_limit_is_enforced() {
    let body = payload(5 * MIB);
    let (origin, _target) = redirecting_pair(body.clone());
    let dir = tempfile::tempdir().expect("创建临时目录");
    let config = |max_redirects: usize| {
        move |o: &mut DownloadOptions| {
            o.block_size = 1;
            o.max_retries = 0;
            o.http = HttpConfig {
                max_retries: 0,
                transport: TransportOptions {
                    max_redirects,
                    ..TransportOptions::default()
                },
                ..HttpConfig::default()
            };
        }
    };

    let blocked = dir.path().join("blocked.bin");
    assert!(!download_multi(
        &origin.url(),
        blocked.to_str().expect("路径"),
        &options(config(0))
    ));

    // 同一对服务、同一份配置,只把上限放到 1 就该成功 —— 失败确实来自上限本身,
    // 而不是这对服务压根连不通。
    let allowed = dir.path().join("allowed.bin");
    assert!(download_multi(
        &origin.url(),
        allowed.to_str().expect("路径"),
        &options(config(1))
    ));
    assert_eq!(std::fs::read(&allowed).expect("读回文件"), body);
}

// ---------------------------------------------------------------------------
// 回归测试：覆盖协议边界、断线恢复、竞态、一致性保护与变异测试暴露的盲区。
// ---------------------------------------------------------------------------

struct RawHttpRequest {
    method: String,
    headers: Vec<(String, String)>,
}

impl RawHttpRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn header_count(&self, name: &str) -> usize {
        self.headers.iter().filter(|(k, _)| k == name).count()
    }
}

async fn read_raw_request(stream: &mut tokio::net::TcpStream) -> Option<RawHttpRequest> {
    use tokio::io::AsyncReadExt;

    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let n = stream.read(&mut tmp).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.split("\r\n");
    let method = lines
        .next()?
        .split(' ')
        .next()
        .unwrap_or_default()
        .to_string();
    let headers = lines
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
        .collect();
    Some(RawHttpRequest { method, headers })
}

fn spawn_raw_server<F, Fut>(handler: F) -> String
where
    F: Fn(tokio::net::TcpStream) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    use std::sync::Arc;
    use tokio::net::TcpListener;

    let handler = Arc::new(handler);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("创建测试运行时");
        rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("监听端口");
            tx.send(listener.local_addr().expect("取地址"))
                .expect("回传地址");
            while let Ok((stream, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                tokio::spawn(async move { h(stream).await });
            }
        });
    });
    let addr = rx.recv().expect("等待就绪");
    format!("http://{addr}/payload.bin")
}

/// 不支持 Range 的服务端在 `download_multi` 中途断线后，自动重试与 `--resume` 都必须能恢复。
#[test]
fn multi_non_range_disconnect_recovers_on_retry_and_resume() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::AsyncWriteExt;

    let body = Arc::new(payload(256 * 1024));
    let get_count = Arc::new(AtomicUsize::new(0));
    let body_c = Arc::clone(&body);
    let gc = Arc::clone(&get_count);

    let url = spawn_raw_server(move |mut stream| {
        let body = Arc::clone(&body_c);
        let gc = Arc::clone(&gc);
        async move {
            let Some(req) = read_raw_request(&mut stream).await else {
                return;
            };
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"nr1\"\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            if req.method == "HEAD" {
                return;
            }
            // 第 1 次 GET 是 probe_range_support；第 2 次 GET 模拟中途断线，之后恢复正常。
            let n = gc.fetch_add(1, Ordering::SeqCst);
            if n == 1 {
                let _ = stream.write_all(&body[..32 * 1024]).await;
            } else {
                let _ = stream.write_all(&body).await;
            }
            let _ = stream.flush().await;
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let retry_out = dir.path().join("retry.bin");
    assert!(download_multi(
        &url,
        retry_out.to_str().unwrap(),
        &options(|o| {
            o.max_retries = 1;
            o.http.max_retries = 0;
        })
    ));
    assert_eq!(std::fs::read(&retry_out).unwrap(), *body);

    // 模拟 --resume 场景：第 1 次断线留下 sidecar，第 2 次重跑应当从 200 OK 正常恢复并删掉 sidecar。
    get_count.store(0, Ordering::SeqCst);
    let resume_out = dir.path().join("resume.bin");
    assert!(!download_multi(
        &url,
        resume_out.to_str().unwrap(),
        &options(|o| {
            o.max_retries = 0;
            o.http.max_retries = 0;
            o.resume = true;
        })
    ));
    assert!(sidecar(&resume_out).exists());
    assert!(download_multi(
        &url,
        resume_out.to_str().unwrap(),
        &options(|o| {
            o.max_retries = 0;
            o.http.max_retries = 0;
            o.resume = true;
        })
    ));
    assert_eq!(std::fs::read(&resume_out).unwrap(), *body);
    assert!(!sidecar(&resume_out).exists());
}

/// `HEAD` 返回 403/405（如对象存储预签名 GET 链接）但 `GET` 返回 200 时，所有下载路径都应成功；
/// 且传 `known_size`（`filesize`）时不得再发出任何 `HEAD` 请求。
#[test]
fn head_403_with_get_200_and_known_size_skips_head() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::AsyncWriteExt;

    let body = Arc::new(payload(64 * 1024));
    let head_hits = Arc::new(AtomicUsize::new(0));
    let body_c = Arc::clone(&body);
    let hh = Arc::clone(&head_hits);

    let url = spawn_raw_server(move |mut stream| {
        let body = Arc::clone(&body_c);
        let hh = Arc::clone(&hh);
        async move {
            let Some(req) = read_raw_request(&mut stream).await else {
                return;
            };
            if req.method == "HEAD" {
                hh.fetch_add(1, Ordering::SeqCst);
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                return;
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body).await;
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let p_single = dir.path().join("single.bin");
    assert!(download_single(
        &url,
        p_single.to_str().unwrap(),
        &options(|o| {
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));
    assert_eq!(std::fs::read(&p_single).unwrap(), *body);

    let p_auto = dir.path().join("auto.bin");
    assert!(download_auto(
        &url,
        p_auto.to_str().unwrap(),
        None,
        &options(|o| {
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));
    assert_eq!(std::fs::read(&p_auto).unwrap(), *body);

    // 传入 known_size 时不得发 HEAD。
    head_hits.store(0, Ordering::SeqCst);
    let p_known = dir.path().join("known.bin");
    assert!(download_single(
        &url,
        p_known.to_str().unwrap(),
        &options(|o| {
            o.known_size = Some(body.len() as u64);
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));
    assert_eq!(head_hits.load(Ordering::SeqCst), 0);
    assert_eq!(std::fs::read(&p_known).unwrap(), *body);

    // known_size=Some(0) 按大小未知处理，会触发探测并成功下载。
    let p_zero = dir.path().join("zero_known.bin");
    assert!(download_multi(
        &url,
        p_zero.to_str().unwrap(),
        &options(|o| {
            o.known_size = Some(0);
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));
    assert_eq!(std::fs::read(&p_zero).unwrap(), *body);

    // HEAD 405 + GET 200 的 0 字节文件在 multi 路径也应委托单线程并成功。
    let empty_url = spawn_raw_server(|mut stream| async move {
        let Some(req) = read_raw_request(&mut stream).await else {
            return;
        };
        if req.method == "HEAD" {
            let _ = stream
                .write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            return;
        }
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
    });
    let p_empty = dir.path().join("empty.bin");
    assert!(download_multi(
        &empty_url,
        p_empty.to_str().unwrap(),
        &options(|o| {
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));
    assert_eq!(std::fs::read(&p_empty).unwrap(), b"");
}

/// `HEAD` 返回 200 但不带 `Content-Length` 时，必须回退到 `GET` 读取大小。
#[test]
fn head_without_content_length_falls_back_to_get() {
    use std::sync::Arc;
    use tokio::io::AsyncWriteExt;

    let body = Arc::new(payload(4096));
    let body_c = Arc::clone(&body);
    let url = spawn_raw_server(move |mut stream| {
        let body = Arc::clone(&body_c);
        async move {
            let Some(req) = read_raw_request(&mut stream).await else {
                return;
            };
            if req.method == "HEAD" {
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                    .await;
                return;
            }
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body).await;
        }
    });

    let info = funget_core::file_info(&url, "a.bin", &options(|_| {})).expect("探测应当成功");
    assert_eq!(info.filesize, body.len() as u64);
}

/// 真实 TOCTOU 场景：HEAD 看到旧 ETag（命中 sidecar 并发出 If-Range），随后 GET 瞬间资源已改版且长度变化，
/// 服务端按 If-Range 回完整 200 OK，单线程续传应刷新长度并成功落盘新版文件。
#[test]
fn single_resume_handles_toctou_if_range_200_with_changed_size() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncWriteExt;

    let v1 = Arc::new(payload(64 * 1024));
    let v2 = Arc::new(payload(80 * 1024));
    let seen_if_range = Arc::new(Mutex::new(Vec::<String>::new()));
    let get_calls = Arc::new(AtomicUsize::new(0));

    let v1_c = Arc::clone(&v1);
    let v2_c = Arc::clone(&v2);
    let sir = Arc::clone(&seen_if_range);
    let gc = Arc::clone(&get_calls);

    let url = spawn_raw_server(move |mut stream| {
        let v1 = Arc::clone(&v1_c);
        let v2 = Arc::clone(&v2_c);
        let sir = Arc::clone(&sir);
        let gc = Arc::clone(&gc);
        async move {
            let Some(req) = read_raw_request(&mut stream).await else {
                return;
            };
            if req.method == "HEAD" {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                    v1.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                return;
            }
            if let Some(ir) = req.header("if-range") {
                sir.lock().unwrap().push(ir.to_string());
            }
            let call = gc.fetch_add(1, Ordering::SeqCst);
            if call == 0 {
                // 首次下载传到 16 KiB 中断。
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"v1\"\r\nConnection: close\r\n\r\n",
                    v1.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&v1[..16 * 1024]).await;
            } else {
                // 续传 GET 收到 If-Range: "v1"，但此时远端已换成更长的 v2 -> 回完整 200 OK。
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: \"v2\"\r\nConnection: close\r\n\r\n",
                    v2.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&v2).await;
            }
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("toctou.bin");
    let cfg = |o: &mut DownloadOptions| {
        o.resume = true;
        o.max_retries = 0;
        o.http.max_retries = 0;
    };

    assert!(!download_single(
        &url,
        target.to_str().unwrap(),
        &options(cfg)
    ));
    assert!(download_single(
        &url,
        target.to_str().unwrap(),
        &options(cfg)
    ));
    assert_eq!(seen_if_range.lock().unwrap().as_slice(), ["\"v1\""]);
    assert_eq!(std::fs::read(&target).unwrap(), *v2);
    assert!(!sidecar(&target).exists());
}

/// 弱 ETag (`W/"..."`) 不得放进 `If-Range`，应当退回 `Last-Modified` 让 RFC 合规服务端顺利续传；
/// 同时验证 `Content-Range: bytes offset-end/*` 被接受而错误偏移被拒绝。
#[test]
fn single_resume_skips_weak_etag_and_validates_content_range() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncWriteExt;

    let body = Arc::new(payload(64 * 1024));
    let lm = "Wed, 21 Oct 2025 07:28:00 GMT";
    let seen_if_range = Arc::new(Mutex::new(Vec::<String>::new()));
    let mode = Arc::new(AtomicUsize::new(0)); // 0=truncate, 1=bad Content-Range, 2=valid 206 with /*

    let body_c = Arc::clone(&body);
    let sir = Arc::clone(&seen_if_range);
    let mode_c = Arc::clone(&mode);

    let url = spawn_raw_server(move |mut stream| {
        let body = Arc::clone(&body_c);
        let sir = Arc::clone(&sir);
        let mode = Arc::clone(&mode_c);
        async move {
            let Some(req) = read_raw_request(&mut stream).await else {
                return;
            };
            if req.method == "HEAD" {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: W/\"weak1\"\r\nLast-Modified: {lm}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                return;
            }
            if let Some(ir) = req.header("if-range") {
                sir.lock().unwrap().push(ir.to_string());
            }
            let current_mode = mode.load(Ordering::SeqCst);
            if current_mode == 0 {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: W/\"weak1\"\r\nLast-Modified: {lm}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body[..16 * 1024]).await;
            } else if current_mode == 1 {
                let slice = &body[16 * 1024..];
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes 0-{}/{}\r\nConnection: close\r\n\r\n",
                    slice.len(),
                    slice.len() - 1,
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(slice).await;
            } else if current_mode == 3 {
                // start 与 end 匹配但总长度不匹配 -> 必须拒绝。
                let start = 16 * 1024;
                let slice = &body[start..];
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{}/{}\r\nETag: W/\"weak1\"\r\nConnection: close\r\n\r\n",
                    slice.len(),
                    body.len() - 1,
                    body.len() * 2
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(slice).await;
            } else {
                let start = 16 * 1024;
                let slice = &body[start..];
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{}/*\r\nETag: W/\"weak1\"\r\nConnection: close\r\n\r\n",
                    slice.len(),
                    body.len() - 1
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(slice).await;
            }
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("weak.bin");
    let cfg = |o: &mut DownloadOptions| {
        o.resume = true;
        o.max_retries = 0;
        o.http.max_retries = 0;
    };

    assert!(!download_single(
        &url,
        target.to_str().unwrap(),
        &options(cfg)
    ));
    mode.store(1, Ordering::SeqCst);
    assert!(!download_single(
        &url,
        target.to_str().unwrap(),
        &options(cfg)
    ));
    mode.store(3, Ordering::SeqCst);
    assert!(!download_single(
        &url,
        target.to_str().unwrap(),
        &options(cfg)
    ));
    mode.store(2, Ordering::SeqCst);
    assert!(download_single(
        &url,
        target.to_str().unwrap(),
        &options(cfg)
    ));

    assert_eq!(std::fs::read(&target).unwrap(), *body);
    let headers = seen_if_range.lock().unwrap();
    assert!(!headers.is_empty());
    assert!(
        headers.iter().all(|h| h == lm),
        "应当用 Last-Modified 而不是弱 ETag: {headers:?}"
    );

    // 只有弱 ETag（无 Last-Modified）时：不发 If-Range，且 206 响应 ETag 变化时必须拒绝。
    let weak_only_if_range = Arc::new(Mutex::new(Vec::<String>::new()));
    let w_sir = Arc::clone(&weak_only_if_range);
    let w_body = Arc::clone(&body);
    let w_phase = Arc::new(AtomicUsize::new(0));
    let w_phase_c = Arc::clone(&w_phase);
    let weak_only_url = spawn_raw_server(move |mut stream| {
        let sir = Arc::clone(&w_sir);
        let body = Arc::clone(&w_body);
        let phase = Arc::clone(&w_phase_c);
        async move {
            let Some(req) = read_raw_request(&mut stream).await else {
                return;
            };
            if req.method == "HEAD" {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: W/\"v1\"\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                return;
            }
            if let Some(ir) = req.header("if-range") {
                sir.lock().unwrap().push(ir.to_string());
            }
            if phase.load(Ordering::SeqCst) == 0 {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: W/\"v1\"\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body[..16 * 1024]).await;
            } else {
                let start = 16 * 1024;
                let slice = &body[start..];
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{}/{}\r\nETag: W/\"v2\"\r\nConnection: close\r\n\r\n",
                    slice.len(),
                    body.len() - 1,
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(slice).await;
            }
        }
    });
    let weak_only_target = dir.path().join("weak_only.bin");
    assert!(!download_single(
        &weak_only_url,
        weak_only_target.to_str().unwrap(),
        &options(cfg)
    ));
    w_phase.store(1, Ordering::SeqCst);
    assert!(!download_single(
        &weak_only_url,
        weak_only_target.to_str().unwrap(),
        &options(cfg)
    ));
    assert!(
        weak_only_if_range.lock().unwrap().is_empty(),
        "仅弱 ETag 时不应发送 If-Range"
    );
}

/// 单线程下载：校验干净截断的短响应失败、以及跳过已有文件 / overwrite / sidecar 守卫。
#[test]
fn single_download_detects_clean_short_body_and_honors_skip_guard() {
    use tokio::io::AsyncWriteExt;

    let body = payload(32 * 1024);
    let server = TestServer::start(body.clone());
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("skip.bin");

    let placeholder = vec![0xCCu8; body.len()];
    std::fs::write(&target, &placeholder).unwrap();
    assert!(download_single(
        &server.url(),
        target.to_str().unwrap(),
        &options(|_| {})
    ));
    assert_eq!(std::fs::read(&target).unwrap(), placeholder);

    // 存在 sidecar 时即便大小一致也不能跳过。
    std::fs::write(sidecar(&target), b"{}").unwrap();
    assert!(download_single(
        &server.url(),
        target.to_str().unwrap(),
        &options(|_| {})
    ));
    assert_eq!(std::fs::read(&target).unwrap(), body);
    assert!(!sidecar(&target).exists());

    // overwrite=true 时必须覆盖。
    std::fs::write(&target, &placeholder).unwrap();
    assert!(download_single(
        &server.url(),
        target.to_str().unwrap(),
        &options(|o| o.overwrite = true)
    ));
    assert_eq!(std::fs::read(&target).unwrap(), body);

    // 服务端 HEAD 宣称 1024 字节，但 GET 只干净返回 512 字节（Content-Length: 512，无 TCP 报错）-> 应判定不完整失败。
    let short_url = spawn_raw_server(|mut stream| async move {
        let Some(req) = read_raw_request(&mut stream).await else {
            return;
        };
        if req.method == "HEAD" {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1024\r\nConnection: close\r\n\r\n")
                .await;
            return;
        }
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 512\r\nConnection: close\r\n\r\n")
            .await;
        let _ = stream.write_all(&[0x55u8; 512]).await;
    });
    let short_out = dir.path().join("short.bin");
    assert!(!download_single(
        &short_url,
        short_out.to_str().unwrap(),
        &options(|o| {
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));
}

/// 多线程一致性与边界保护：
/// 1. 下载中途 ETag 漂移必须立刻中止、截断文件并删除 sidecar，绝不拼出坏文件；
/// 2. 206 偏移不符、少 1 字节必须拒绝；多给尾字节必须裁切；
/// 3. 目标文件残缺时必须丢弃旧 sidecar 重下；已完成的分块续传时应跳过；
/// 4. 远端 `Content-Length: u64::MAX` 必须优雅返回 `false` 而非 OOM SIGABRT。
#[test]
fn multi_protects_integrity_against_drift_bad_ranges_and_extreme_sizes() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::AsyncWriteExt;

    let v1 = Arc::new(payload(2 * MIB));
    let v2: Arc<Vec<u8>> = Arc::new(v1.iter().map(|b| b ^ 0xFF).collect());

    // 1. 下载中途远端 ETag 改变（即使忽略 If-Range 仍返回 206 + 新 ETag）-> 必须中止失败。
    let v1_c = Arc::clone(&v1);
    let v2_c = Arc::clone(&v2);
    let chunk_seq = Arc::new(AtomicUsize::new(0));
    let cs = Arc::clone(&chunk_seq);
    let drift_url = spawn_raw_server(move |mut stream| {
        let v1 = Arc::clone(&v1_c);
        let v2 = Arc::clone(&v2_c);
        let cs = Arc::clone(&cs);
        async move {
            let Some(req) = read_raw_request(&mut stream).await else {
                return;
            };
            let is_probe = req.method == "HEAD" || req.header("range") == Some("bytes=0-100");
            let (body, etag) = if is_probe || cs.fetch_add(1, Ordering::SeqCst) == 0 {
                (v1.as_slice(), "\"v1\"")
            } else {
                (v2.as_slice(), "\"v2\"")
            };
            if req.method == "HEAD" {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                return;
            }
            let spec = req.header("range").unwrap().strip_prefix("bytes=").unwrap();
            let (s, e) = spec.split_once('-').unwrap();
            let (start, end): (usize, usize) = (s.parse().unwrap(), e.parse().unwrap());
            let slice = &body[start..=end];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nETag: {etag}\r\nConnection: close\r\n\r\n",
                slice.len(),
                body.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(slice).await;
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let drift_out = dir.path().join("drift.bin");
    assert!(!download_multi(
        &drift_url,
        drift_out.to_str().unwrap(),
        &options(|o| {
            o.worker_num = 1;
            o.block_size = 1;
            o.resume = true;
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));
    assert_eq!(std::fs::metadata(&drift_out).unwrap().len(), 0);
    assert!(!sidecar(&drift_out).exists());

    // 2a. 206 返回错误起始偏移 -> 必须失败。
    let v1_b = Arc::clone(&v1);
    let bad_offset_url = spawn_raw_server(move |mut stream| {
        let v1 = Arc::clone(&v1_b);
        async move {
            let Some(req) = read_raw_request(&mut stream).await else {
                return;
            };
            if req.method == "HEAD" {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    v1.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                return;
            }
            let spec = req.header("range").unwrap().strip_prefix("bytes=").unwrap();
            let (s, e) = spec.split_once('-').unwrap();
            let (start, end): (usize, usize) = (s.parse().unwrap(), e.parse().unwrap());
            let len = end - start + 1;
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {len}\r\nContent-Range: bytes 0-{}/{}\r\nConnection: close\r\n\r\n",
                len - 1,
                v1.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&v1[..len]).await;
        }
    });
    assert!(!download_multi(
        &bad_offset_url,
        dir.path().join("bad_offset.bin").to_str().unwrap(),
        &options(|o| {
            o.worker_num = 1;
            o.block_size = 1;
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));

    // 2b. 206 少给 1 字节 -> 必须失败（不能把 *cursor == end 误判完成）。
    let short_block_url = spawn_raw_server(|mut stream| async move {
        let Some(req) = read_raw_request(&mut stream).await else {
            return;
        };
        if req.method == "HEAD" {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n")
                .await;
            return;
        }
        if req.header("range") == Some("bytes=0-100") {
            let _ = stream
                .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 101\r\nContent-Range: bytes 0-100/4096\r\nConnection: close\r\n\r\n")
                .await;
            let _ = stream.write_all(&[1u8; 101]).await;
            return;
        }
        let _ = stream
            .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 4095\r\nContent-Range: bytes 0-4094/4096\r\nConnection: close\r\n\r\n")
            .await;
        let _ = stream.write_all(&[1u8; 4095]).await;
    });
    assert!(!download_multi(
        &short_block_url,
        dir.path().join("short_block.bin").to_str().unwrap(),
        &options(|o| {
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));

    // 2c. 206 多给多余字节 -> 应裁切到区间右界并成功落盘正确内容。
    let v1_over = Arc::clone(&v1);
    let over_url = spawn_raw_server(move |mut stream| {
        let v1 = Arc::clone(&v1_over);
        async move {
            let Some(req) = read_raw_request(&mut stream).await else {
                return;
            };
            if req.method == "HEAD" {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    v1.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                return;
            }
            let spec = req.header("range").unwrap().strip_prefix("bytes=").unwrap();
            let (s, e) = spec.split_once('-').unwrap();
            let (start, end): (usize, usize) = (s.parse().unwrap(), e.parse().unwrap());
            let mut slice = v1[start..=end].to_vec();
            if req.header("range") != Some("bytes=0-100") {
                slice.extend_from_slice(&[0xEEu8; 64]);
            }
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nConnection: close\r\n\r\n",
                slice.len(),
                v1.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&slice).await;
        }
    });
    let over_out = dir.path().join("over.bin");
    assert!(download_multi(
        &over_url,
        over_out.to_str().unwrap(),
        &options(|o| {
            o.worker_num = 2;
            o.block_size = 1;
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));
    assert_eq!(std::fs::read(&over_out).unwrap(), *v1);

    // 3a. sidecar 存在但目标文件被截断 -> 不能按损坏目标续传，必须重新完整下载。
    let server = TestServer::start((*v1).clone());
    let broken_out = dir.path().join("broken_target.bin");
    let block_ranges = funget_core::download::ranges(v1.len() as u64, 2);
    let mut state = funget_core::resume::ResumeState::new(
        &server.url(),
        v1.len() as u64,
        Some("\"v1\"".to_string()),
        None,
        &block_ranges,
    );
    state.blocks[0].done = state.blocks[0].end - state.blocks[0].start + 1;
    std::fs::write(&broken_out, b"too short").unwrap();
    funget_core::resume::save(&broken_out, &state).unwrap();
    assert!(download_multi(
        &server.url(),
        broken_out.to_str().unwrap(),
        &options(|o| {
            o.worker_num = 2;
            o.block_size = 1;
            o.resume = true;
        })
    ));
    assert_eq!(std::fs::read(&broken_out).unwrap(), *v1);

    // 3b. 目标文件完整且块 0 已 100% 完成 -> 续传时只应请求块 1，跳过块 0。
    let partial_out = dir.path().join("half_done.bin");
    let mut prefilled = vec![0u8; v1.len()];
    let b0_end = block_ranges[0].1 as usize;
    prefilled[..=b0_end].copy_from_slice(&v1[..=b0_end]);
    std::fs::write(&partial_out, &prefilled).unwrap();
    funget_core::resume::save(&partial_out, &state).unwrap();
    let before = server.ranges().len();
    assert!(download_multi(
        &server.url(),
        partial_out.to_str().unwrap(),
        &options(|o| {
            o.worker_num = 2;
            o.block_size = 1;
            o.resume = true;
        })
    ));
    assert_eq!(std::fs::read(&partial_out).unwrap(), *v1);
    let new_ranges: Vec<String> = server
        .ranges()
        .into_iter()
        .skip(before)
        .filter(|r| r != "bytes=0-100")
        .collect();
    assert_eq!(
        new_ranges.len(),
        1,
        "块 0 已完成不应重复请求: {new_ranges:?}"
    );
    assert!(!new_ranges[0].starts_with("bytes=0-"));

    // 4. 远端 Content-Length: u64::MAX -> 优雅返回 false，绝不 SIGABRT。
    let huge_url = spawn_raw_server(|mut stream| async move {
        let Some(req) = read_raw_request(&mut stream).await else {
            return;
        };
        if req.method == "HEAD" {
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                u64::MAX
            );
            let _ = stream.write_all(head.as_bytes()).await;
            return;
        }
        let _ = stream
            .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 1\r\nContent-Range: bytes 0-0/*\r\nConnection: close\r\n\r\nx")
            .await;
    });
    assert!(!download_multi(
        &huge_url,
        dir.path().join("huge.bin").to_str().unwrap(),
        &options(|o| {
            o.block_size = 1;
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));
}

/// 同时传 `auth` 和 `headers["Authorization"]` 时，线上只应发出一个 `Authorization` 头且值为 Basic 凭据。
#[test]
fn basic_auth_replaces_existing_authorization_header() {
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncWriteExt;

    let seen = Arc::new(Mutex::new(Vec::<(usize, Option<String>)>::new()));
    let sc = Arc::clone(&seen);
    let url = spawn_raw_server(move |mut stream| {
        let sc = Arc::clone(&sc);
        async move {
            let Some(req) = read_raw_request(&mut stream).await else {
                return;
            };
            sc.lock().unwrap().push((
                req.header_count("authorization"),
                req.header("authorization").map(str::to_string),
            ));
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntest")
                .await;
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("auth.bin");
    assert!(download_single(
        &url,
        target.to_str().unwrap(),
        &options(|o| {
            o.http.headers = headers_from_pairs([("Authorization", "Bearer old")]);
            o.http.auth = Some(funget_core::Auth {
                username: "alice".into(),
                password: "s3cret".into(),
            });
        })
    ));
    let entries = seen.lock().unwrap();
    assert!(!entries.is_empty());
    for (count, value) in entries.iter() {
        assert_eq!(*count, 1, "不应发出重复的 Authorization 头: {entries:?}");
        assert_eq!(value.as_deref(), Some("Basic YWxpY2U6czNjcmV0"));
    }
}

/// 无 `Content-Length` 的非空 `Transfer-Encoding: chunked` 流应成功落盘，
/// 且当 `200 OK` 切到未知长度 chunked 流时即便中途断开也不得残留旧 sidecar。
#[test]
fn single_download_chunked_non_empty_succeeds_and_clears_stale_sidecar() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::io::AsyncWriteExt;

    let mode = Arc::new(AtomicUsize::new(0)); // 0=complete chunked, 1=broken chunked after truncate
    let mode_c = Arc::clone(&mode);
    let url = spawn_raw_server(move |mut stream| {
        let mode = Arc::clone(&mode_c);
        async move {
            let Some(req) = read_raw_request(&mut stream).await else {
                return;
            };
            if req.method == "HEAD" {
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")
                    .await;
                return;
            }
            if mode.load(Ordering::SeqCst) == 0 {
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
                    )
                    .await;
            } else {
                // 截断的 chunked 响应：没有终止块 `0\r\n\r\n` -> 触发流错误。
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n10\r\nshort",
                    )
                    .await;
            }
        }
    });

    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("chunked.bin");
    assert!(download_single(
        &url,
        target.to_str().unwrap(),
        &options(|o| {
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));
    assert_eq!(std::fs::read(&target).unwrap(), b"hello world");

    // 预置一个旧 sidecar + 完整长度旧文件，随后在未知长度 chunked 流中失败 -> 旧 sidecar 必须被清除。
    let target2 = dir.path().join("chunked_stale.bin");
    let old_state =
        funget_core::resume::ResumeState::new(&url, 64, Some("\"old\"".into()), None, &[(0, 63)]);
    std::fs::write(&target2, vec![0xAAu8; 64]).unwrap();
    funget_core::resume::save(&target2, &old_state).unwrap();
    assert!(sidecar(&target2).exists());

    mode.store(1, Ordering::SeqCst);
    assert!(!download_single(
        &url,
        target2.to_str().unwrap(),
        &options(|o| {
            o.resume = true;
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));
    assert!(
        !sidecar(&target2).exists(),
        "截断目标改下未知长度 chunked 流后不应残留旧 sidecar"
    );
}

/// `known_size = Some(pos)` 应驱动多线程实际分块并跳过 HEAD，`known_size = Some(0)` 仍应探测并在 404 时失败。
#[test]
fn known_size_drives_multi_split_and_zero_still_probes() {
    use tokio::io::AsyncWriteExt;

    let body = payload(2 * 1024 * 1024 + 512);
    let server = TestServer::start(body.clone());
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("known_multi.bin");

    assert!(download_multi(
        &server.url(),
        target.to_str().unwrap(),
        &options(|o| {
            o.worker_num = 2;
            o.block_size = 1;
            o.known_size = Some(body.len() as u64);
        })
    ));
    assert_eq!(std::fs::read(&target).unwrap(), body);
    let data_ranges: Vec<String> = server
        .ranges()
        .into_iter()
        .filter(|r| r != "bytes=0-100")
        .collect();
    assert!(
        data_ranges.len() >= 2,
        "known_size 应驱动多线程分块请求: {data_ranges:?}"
    );

    // `known_size = Some(0)` 必须按未知大小处理，探测到真实大小并正常多线程分块。
    let zero_target = dir.path().join("known_zero_multi.bin");
    let before_zero = server.ranges().len();
    assert!(download_multi(
        &server.url(),
        zero_target.to_str().unwrap(),
        &options(|o| {
            o.worker_num = 2;
            o.block_size = 1;
            o.known_size = Some(0);
        })
    ));
    assert_eq!(std::fs::read(&zero_target).unwrap(), body);
    let zero_ranges: Vec<String> = server
        .ranges()
        .into_iter()
        .skip(before_zero)
        .filter(|r| r != "bytes=0-100")
        .collect();
    assert!(
        zero_ranges.len() >= 2,
        "known_size = Some(0) 应当探测真实大小后分块: {zero_ranges:?}"
    );

    let not_found_url = spawn_raw_server(|mut stream| async move {
        let _ = read_raw_request(&mut stream).await;
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
    });
    assert!(!download_multi(
        &not_found_url,
        dir.path().join("zero_404.bin").to_str().unwrap(),
        &options(|o| {
            o.known_size = Some(0);
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));
}

/// 多线程下载：
/// 1. 强 ETag / 弱 ETag 退回 Last-Modified 发 `If-Range`，收到 `200 OK` 时立即中止且不重试、清理文件与 sidecar；
/// 2. `206` 返回 `Content-Range` 超界 (`/*` 且 `end >= filesize`) 或总长度不符时立即中止；
/// 3. 不支持 Range 的 `whole_file` `200 OK` 返回变化的 `Content-Length` 时立即中止。
#[test]
fn multi_if_range_200_fast_aborts_and_content_range_bounds_enforced() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncWriteExt;

    let dir = tempfile::tempdir().unwrap();
    let body = Arc::new(payload(2 * 1024 * 1024 + 256));
    let lm = "Wed, 21 Oct 2025 07:28:00 GMT";

    // 1. 弱 ETag + Last-Modified -> 发送 Last-Modified 作为 If-Range，收到 200 立即中止且不重试。
    let seen_if_range = Arc::new(Mutex::new(Vec::<String>::new()));
    let block_hits = Arc::new(AtomicUsize::new(0));
    let b1 = Arc::clone(&body);
    let sir1 = Arc::clone(&seen_if_range);
    let hits1 = Arc::clone(&block_hits);
    let url_200 = spawn_raw_server(move |mut stream| {
        let body = Arc::clone(&b1);
        let sir = Arc::clone(&sir1);
        let hits = Arc::clone(&hits1);
        async move {
            let Some(req) = read_raw_request(&mut stream).await else {
                return;
            };
            if req.method == "HEAD" {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: W/\"weak\"\r\nLast-Modified: {lm}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                return;
            }
            if req.header("range") == Some("bytes=0-100") {
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: 101\r\nContent-Range: bytes 0-100/{}\r\nETag: W/\"weak\"\r\nLast-Modified: {lm}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&body[..101]).await;
                return;
            }
            if let Some(ir) = req.header("if-range") {
                sir.lock().unwrap().push(ir.to_string());
            }
            hits.fetch_add(1, Ordering::SeqCst);
            // 服务端判定 If-Range 不匹配，返回 200 OK。
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(&body[..1024]).await;
        }
    });

    let target_200 = dir.path().join("if_range_200.bin");
    assert!(!download_multi(
        &url_200,
        target_200.to_str().unwrap(),
        &options(|o| {
            o.worker_num = 1;
            o.block_size = 1;
            o.resume = true;
            o.max_retries = 2;
            o.http.max_retries = 2;
        })
    ));
    assert_eq!(
        block_hits.load(Ordering::SeqCst),
        1,
        "If-Range 触发 200 OK 时应快速中止而不是重试"
    );
    assert_eq!(seen_if_range.lock().unwrap().as_slice(), [lm]);
    assert_eq!(std::fs::metadata(&target_200).unwrap().len(), 0);
    assert!(!sidecar(&target_200).exists());

    // 2. 206 返回 `Content-Range: bytes 0-5000/*`（超界）与总长度不符 -> 立即中止。
    for bad_cr in [
        "bytes 0-5000/*".to_string(),
        format!("bytes 0-4095/{}", 999999),
    ] {
        let bad_cr_c = bad_cr.clone();
        let bad_url = spawn_raw_server(move |mut stream| {
            let bad_cr = bad_cr_c.clone();
            async move {
                let Some(req) = read_raw_request(&mut stream).await else {
                    return;
                };
                if req.method == "HEAD" {
                    let _ = stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                    return;
                }
                if req.header("range") == Some("bytes=0-100") {
                    let _ = stream
                        .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 101\r\nContent-Range: bytes 0-100/4096\r\nConnection: close\r\n\r\n")
                        .await;
                    let _ = stream.write_all(&[0u8; 101]).await;
                    return;
                }
                let head = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: 4096\r\nContent-Range: {bad_cr}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&[0u8; 4096]).await;
            }
        });
        let out = dir.path().join(if bad_cr.contains('*') {
            "oob_star.bin"
        } else {
            "oob_total.bin"
        });
        assert!(!download_multi(
            &bad_url,
            out.to_str().unwrap(),
            &options(|o| {
                o.worker_num = 1;
                o.block_size = 1;
                o.max_retries = 0;
                o.http.max_retries = 0;
            })
        ));
    }

    // 3. 不支持 Range 的 whole_file 200 OK 返回变化后的 Content-Length -> 中止。
    let drift_url = spawn_raw_server(|mut stream| async move {
        let Some(req) = read_raw_request(&mut stream).await else {
            return;
        };
        if req.method == "HEAD" {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n")
                .await;
            return;
        }
        if req.header("range") == Some("bytes=0-100") {
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n")
                .await;
            let _ = stream.write_all(&[1u8; 4096]).await;
            return;
        }
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8192\r\nConnection: close\r\n\r\n")
            .await;
        let _ = stream.write_all(&[2u8; 8192]).await;
    });
    assert!(!download_multi(
        &drift_url,
        dir.path().join("whole_drift.bin").to_str().unwrap(),
        &options(|o| {
            o.worker_num = 1;
            o.block_size = 1;
            o.max_retries = 0;
            o.http.max_retries = 0;
        })
    ));
}
