use std::fs::{File, OpenOptions};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures_util::stream::{self, StreamExt};
use reqwest::header::{HeaderMap, HeaderValue, CONTENT_RANGE, ETAG, IF_RANGE, RANGE};
use reqwest::Method;

use crate::client::{backoff, Transport};
use crate::error::{Error, Result};
use crate::io::{already_complete, ensure_parent_dir, write_at};
use crate::probe::{
    if_range_validator, parse_content_range, range_after_size_detailed, RangeCheck,
};
use crate::progress::Progress;
use crate::resume::{self, BlockState, ResumeState, Tracker};

use super::{DownloadOptions, ResolvedProbe};

/// 最小分块大小,单位 MiB。对应 `MultiDownloader.__init__` 的 `min_block_size=1`。
pub const MIN_BLOCK_SIZE_MIB: u64 = 1;

/// 分块数量上限:防止恶意或异常远端 `Content-Length: u64::MAX` 在分配区间表时触发 OOM SIGABRT。
const MAX_BLOCKS: usize = 1_000_000;

/// 分块数量:`max(1, min(filesize/block, filesize/min_block))`。
///
/// 照搬 `MultiDownloader.__init__`(`download/multi.py:47`)。这个式子的效果是
/// 「块不小于 1 MiB」而不是「块大小等于 block_size」—— 看着别扭,但它是契约。
pub fn blocks_num(filesize: u64, block_size_mib: u64) -> u64 {
    if filesize == 0 || block_size_mib == 0 {
        return 1;
    }
    let block = block_size_mib.saturating_mul(1024 * 1024);
    let min_block = MIN_BLOCK_SIZE_MIB * 1024 * 1024;
    std::cmp::max(1, std::cmp::min(filesize / block, filesize / min_block))
}

fn try_ranges(filesize: u64, blocks: u64) -> Option<Vec<(u64, u64)>> {
    if filesize == 0 {
        return Some(Vec::new());
    }
    if blocks <= 1 {
        return Some(vec![(0, filesize - 1)]);
    }

    let count = usize::try_from(blocks).ok().filter(|&n| n <= MAX_BLOCKS)?;
    let mut list = Vec::new();
    list.try_reserve_exact(count).ok()?;

    let size = filesize / blocks;
    let last_byte = filesize - 1;
    for i in 0..blocks {
        let start = if i > 0 {
            i.saturating_mul(size).saturating_add(1)
        } else {
            0
        };
        let end = if i == blocks - 1 {
            last_byte
        } else {
            start.saturating_add(size).min(last_byte)
        };
        if start <= end {
            list.push((start, end));
        } else {
            log::warn!("跳过无效区间 {start}-{end}");
        }
    }
    Some(list)
}

/// 切分下载区间。
///
/// 逐字复刻 `MultiDownloader.__get_range`(`download/multi.py:62`),**包括**
/// `i > 0` 时那个 `start += 1` 造成的块长不齐:第 0 块是 `[0, size]` 共 size+1 字节,
/// 其后各块是 `[i*size+1, i*size+1+size]`。这不是笔误就是笔误,但它决定了
/// 每个块实际请求的字节区间;"修正"它会让新旧两版发出的 Range 请求对不上,
/// 差分验证也就失去了意义。
pub fn ranges(filesize: u64, blocks: u64) -> Vec<(u64, u64)> {
    try_ranges(filesize, blocks).unwrap_or_default()
}

pub(crate) async fn run(
    transport: &Transport,
    url: &str,
    filepath: &str,
    options: &DownloadOptions,
) -> bool {
    if options.worker_num == 0 {
        log::error!("worker_num 必须为正数");
        return false;
    }
    if options.block_size == 0 {
        log::error!("block_size 必须为正数");
        return false;
    }
    let resolved = super::resolve_probe(transport, url, options).await;
    let range_check = range_after_size_detailed(transport, url, &resolved.probe).await;
    run_prepared(
        transport,
        url,
        range_check.range.final_url.as_deref().unwrap_or(url),
        filepath,
        &resolved,
        &range_check,
        options,
    )
    .await
}

/// `url` 与 `chunk_url` 的分工是这个函数最要紧的一点,改之前先读完这段:
///
/// - **`chunk_url`** 是重定向跟随完的地址,所有分块请求都打它。每个 worker 各自
///   从原始地址重走一遍重定向链,就是 N 条独立的链:N 次多余往返、预签名地址可能
///   在下载途中过期,理论上还会被分流到不同后端拼出坏文件。
/// - **`url`** 是调用方给的原始地址,**只用于续传指纹**。指纹必须用它:调用方那个
///   地址按定义是跨运行稳定的,而解析后的地址不是 —— CDN 每次可能给不同的边缘节点,
///   有些网关还会把每次请求重定向到一条一次性路径。拿它当指纹就会判定「不是同一份
///   文件」,续传白白失效。
///
///   (指纹存的是 `safe_url()`,query 会被抹掉,所以「同 host 同 path、只换签名」
///   那种预签名地址即使拿来当指纹也碰巧稳定。真正会踩到的是 host 或 path 变化那两类。)
pub(crate) async fn run_prepared(
    transport: &Transport,
    url: &str,
    chunk_url: &str,
    filepath: &str,
    resolved: &ResolvedProbe,
    range_check: &RangeCheck,
    options: &DownloadOptions,
) -> bool {
    let probe = &resolved.probe;
    let supports_range = range_check.range.supports;
    let chunk_url = transport.redirect_request_url(url, chunk_url);
    let path = Path::new(filepath);
    let filename = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let filesize = probe.size;

    if options.worker_num == 0 {
        log::error!("worker_num 必须为正数");
        return false;
    }
    if options.block_size == 0 {
        // Python 侧是 `MultiDownloader.__init__` 抛 ValueError、外层 try 吞掉后返回 False。
        log::error!("block_size 必须为正数");
        return false;
    }

    if filesize == 0 && resolved.reachable {
        return super::single::run(transport, url, filepath, Some(resolved.clone()), options).await;
    }

    let blocks = if supports_range {
        blocks_num(filesize, options.block_size)
    } else {
        log::info!("{filename} 不支持 Range 请求,退回单线程下载");
        1
    };

    // 契约 4,但多了一个条件:旁边不能有续传状态文件。
    // 状态文件存在就代表上一次没有正常收尾,此时「文件大小正好等于远端大小」
    // 恰恰是 Python 版会静默接受一个带空洞的损坏文件的那个洞(预分配/seek 写都会
    // 把文件撑到完整大小)。多这一个条件就把洞堵上了。
    if !options.overwrite && already_complete(path, filesize) && !resume::sidecar_exists(path) {
        log::info!("文件 {filepath} 已存在且大小一致,跳过下载");
        return true;
    }

    if let Err(error) = ensure_parent_dir(path) {
        log::error!("创建目录失败: {error}");
        return false;
    }

    let Some(range_list) = try_ranges(filesize, blocks).filter(|list| !list.is_empty()) else {
        log::error!("没有计算出有效的下载区间");
        return false;
    };

    // 续传与 overwrite 是正交的:overwrite 管「已完整的文件要不要重下」,
    // 续传管「没下完的文件要不要接着下」。指纹校验保证接着下也不会拼错。
    let restored = if options.resume {
        resume::load(path).filter(|state| {
            state.matches(
                // 原始 url,不是 chunk_url —— 指纹里的地址必须跨运行稳定。
                url,
                filesize,
                probe.etag.as_deref(),
                probe.last_modified.as_deref(),
                &range_list,
            )
        })
    } else {
        None
    };

    let target_intact = std::fs::metadata(path).map(|meta| meta.len()).ok() == Some(filesize);
    let (file, blocks_state) = match restored {
        Some(state) if target_intact => {
            let done = state.completed_bytes();
            log::info!("命中续传状态,已完成 {done}/{filesize} 字节");
            match OpenOptions::new().write(true).open(path) {
                Ok(file) => (file, state.blocks),
                Err(error) => {
                    log::error!("打开待续传文件失败: {error}");
                    return false;
                }
            }
        }
        other => {
            if other.is_some() {
                log::info!("目标文件与续传状态不一致,重新下载");
            }
            resume::remove(path);
            match create_target(path, filesize) {
                Ok(file) => (
                    file,
                    range_list
                        .iter()
                        .map(|&(start, end)| BlockState {
                            start,
                            end,
                            done: 0,
                        })
                        .collect(),
                ),
                Err(error) => {
                    log::error!("创建目标文件失败: {error}");
                    return false;
                }
            }
        }
    };

    let mut initial = ResumeState::new(
        // 同上:写进 sidecar 的必须是原始 url。
        url,
        filesize,
        probe.etag.clone(),
        probe.last_modified.clone(),
        &range_list,
    );
    initial.blocks = blocks_state.clone();
    let resumed_bytes = initial.completed_bytes();

    let tracker = Arc::new(Tracker::new(path, initial, options.resume));
    // 先把初始状态落盘:进程若在第一次节流窗口内就被杀,也至少知道「这个文件没下完」。
    tracker.flush();

    let total_blocks = blocks_state.len();
    let finished_blocks = blocks_state.iter().filter(|b| b.is_complete()).count();

    let progress = Progress::with_output(
        Some(filesize),
        &format!("{}|0/{total_blocks}|", options.prefix),
        options.progress,
        options.plain_progress,
    );
    progress.restore(resumed_bytes);

    let expected_etag = probe.etag.clone().or_else(|| range_check.etag.clone());
    let expected_last_modified = probe
        .last_modified
        .clone()
        .or_else(|| range_check.last_modified.clone());
    let if_range = if_range_validator(expected_etag.as_deref(), expected_last_modified.as_deref())
        .map(str::to_string);

    let file = Arc::new(file);
    let aborted = Arc::new(AtomicBool::new(false));
    let ctx = Arc::new(FetchContext {
        transport: transport.clone(),
        url: chunk_url.to_string(),
        file: Arc::clone(&file),
        filesize,
        whole_file: total_blocks == 1,
        if_range,
        expected_etag,
        max_retries: options.max_retries,
        progress: progress.clone(),
        tracker: Arc::clone(&tracker),
        aborted: Arc::clone(&aborted),
    });

    let pending: Vec<(usize, BlockState)> = blocks_state
        .into_iter()
        .enumerate()
        .filter(|(_, block)| !block.is_complete())
        .collect();

    let completed = stream::iter(pending.into_iter().map(|(index, block)| {
        let ctx = Arc::clone(&ctx);
        async move {
            let ok = fetch_block(&ctx, index, block).await;
            usize::from(ok)
        }
    }))
    .buffer_unordered(options.worker_num)
    .fold(finished_blocks, |acc, done| async move { acc + done })
    .await;

    progress.set_prefix(format!(
        "{}|{completed}/{total_blocks}|{filename}",
        options.prefix
    ));
    progress.finish();

    let was_aborted = aborted.load(Ordering::Acquire);
    if completed == total_blocks && !was_aborted {
        resume::remove(path);
        return true;
    }

    log::error!("下载失败:{completed}/{total_blocks} 个分块完成");
    if options.resume && !was_aborted {
        tracker.flush();
        log::info!("已保留续传状态,下次调用可从断点继续");
    } else {
        // 不开续传或检测到远端文件已变化时必须把残缺/过时文件截断并清掉 sidecar。
        // 预分配让它的大小正好等于远端大小,下一次 overwrite=False 的调用会命中「已完整」检查。
        if let Err(error) = file.set_len(0) {
            log::warn!("截断残缺文件失败: {error}");
        }
        resume::remove(path);
    }
    false
}

struct FetchContext {
    transport: Transport,
    url: String,
    file: Arc<File>,
    filesize: u64,
    whole_file: bool,
    if_range: Option<String>,
    expected_etag: Option<String>,
    max_retries: u32,
    progress: Progress,
    tracker: Arc<Tracker>,
    aborted: Arc<AtomicBool>,
}

enum FetchOutcome {
    Complete,
    Retry,
    Abort,
}

/// 新建目标文件并预分配到完整大小,让后续的定位写落在已分配的空间上。
fn create_target(path: &Path, filesize: u64) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    file.set_len(filesize)?;
    Ok(file)
}

/// 下载一个分块,失败按 `2^attempt` 秒退避重试。
///
/// 对应 `Worker.run()`。重试时**保留游标**,从已写入的位置继续,而不是从块首重来 ——
/// Python 版也是这个语义(`self.range_curser` 是实例状态)。
async fn fetch_block(ctx: &FetchContext, index: usize, block: BlockState) -> bool {
    let BlockState { start, end, .. } = block;
    let size = end - start + 1;
    let mut cursor = block.cursor();

    for attempt in 0..=ctx.max_retries {
        if ctx.aborted.load(Ordering::Acquire) {
            return false;
        }
        if attempt > 0 {
            tokio::time::sleep(backoff(attempt - 1)).await;
            if ctx.aborted.load(Ordering::Acquire) {
                return false;
            }
        }
        if cursor > end {
            return true;
        }

        match fetch_once(ctx, index, end, size, &mut cursor).await {
            Ok(FetchOutcome::Complete) => return true,
            Ok(FetchOutcome::Abort) => {
                ctx.aborted.store(true, Ordering::Release);
                return false;
            }
            Ok(FetchOutcome::Retry) => log::warn!(
                "分块 {start}-{end} 第 {} 次尝试未完成",
                u64::from(attempt) + 1
            ),
            Err(error) => log::warn!(
                "分块 {start}-{end} 第 {} 次尝试失败: {error}",
                u64::from(attempt) + 1
            ),
        }
    }
    false
}

/// 单次取块,逐条对应 `Worker._download_chunk`。
async fn fetch_once(
    ctx: &FetchContext,
    index: usize,
    end: u64,
    size: u64,
    cursor: &mut u64,
) -> Result<FetchOutcome> {
    let mut extra = HeaderMap::new();
    let range = format!("bytes={}-{end}", *cursor);
    extra.insert(
        RANGE,
        HeaderValue::from_str(&range)
            .map_err(|_| Error::invalid(format!("无法构造 Range 请求头: {range}")))?,
    );
    if let Some(validator) = &ctx.if_range {
        if let Ok(value) = HeaderValue::from_str(validator) {
            extra.insert(IF_RANGE, value);
        }
    }

    // retries=0 是刻意的:Python 的 Worker 用的是**裸** session(`download/work.py:47`),
    // 不挂 urllib3.Retry,重试全由外层 `fetch_block` 负责。挂两层会让退避次数翻倍。
    let response = ctx.transport.send(Method::GET, &ctx.url, 0, &extra).await?;
    let status = response.status().as_u16();

    // 416 不抛异常、直接算这次没成,交给外层决定要不要重试 —— 与 Python 一致。
    if status == 416 {
        return Ok(FetchOutcome::Retry);
    }
    if status >= 400 {
        return Err(Error::Status { status });
    }
    if status != 200 && status != 206 {
        log::warn!("意外的状态码: {status}");
        return Ok(FetchOutcome::Retry);
    }

    let limit = if status == 200 {
        // 服务端无视了 Range,把整个文件发过来了。只有整文件单块才能安全重头接收;
        // 多分块下收到 200(例如 If-Range 不匹配)必须中止,避免把不同版本拼进同一个文件。
        if !ctx.whole_file {
            if ctx.if_range.is_some() {
                log::error!("远端资源在分块下载期间已变化(If-Range 回退 200),中止下载");
                return Ok(FetchOutcome::Abort);
            }
            return Ok(FetchOutcome::Retry);
        }
        if let Some(content_length) = response.content_length() {
            if content_length != size {
                log::error!("整文件 200 响应长度不符: 期望 {size}, 实际 {content_length}");
                return Ok(FetchOutcome::Abort);
            }
        }
        if *cursor > 0 {
            let prev = *cursor;
            *cursor = 0;
            ctx.tracker.rewind(index);
            ctx.tracker.flush();
            ctx.progress.rewind(prev);
            log::info!("服务端返回完整 200 响应,从头重新下载");
        }
        end
    } else {
        // 206 Partial Content:核对 ETag 与 Content-Range,防止拼接不同版本或写错偏移。
        if let (Some(expected), Some(actual)) = (
            ctx.expected_etag.as_deref(),
            response.headers().get(ETAG).and_then(|v| v.to_str().ok()),
        ) {
            if actual.trim() != expected.trim() {
                log::error!("分块响应 ETag 已变化(期望 {expected}, 实际 {actual}),中止下载");
                return Ok(FetchOutcome::Abort);
            }
        }
        let Some(cr) = response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range)
        else {
            log::warn!("分块 206 响应缺少或包含非法 Content-Range");
            return Ok(FetchOutcome::Retry);
        };
        if cr.total.is_some_and(|total| total != ctx.filesize) || cr.end >= ctx.filesize {
            log::error!("分块响应总长度与探测结果不符,中止下载");
            return Ok(FetchOutcome::Abort);
        }
        if cr.start != *cursor {
            log::warn!(
                "分块响应 Content-Range 起始偏移不符: 期望 {}, 实际 {}",
                *cursor,
                cr.start
            );
            return Ok(FetchOutcome::Retry);
        }
        cr.end.min(end)
    };

    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        if ctx.aborted.load(Ordering::Acquire) {
            return Ok(FetchOutcome::Abort);
        }
        let chunk = chunk?;
        if chunk.is_empty() {
            continue;
        }
        if *cursor > limit {
            break;
        }
        // 服务端可能多给,按区间右界裁掉(对应 Python 的 `chunk[: end - curser + 1]`),
        // 先 `.min(chunk.len() as u64)` 避免 32 位平台上 `as usize` 截断。
        let room = (limit - *cursor + 1).min(chunk.len() as u64) as usize;
        let chunk = if chunk.len() > room {
            &chunk[..room]
        } else {
            &chunk[..]
        };

        write_at(&ctx.file, chunk, *cursor)?;
        let written = chunk.len() as u64;
        *cursor += written;
        ctx.progress.inc(written);
        ctx.tracker.advance(index, written);

        if *cursor > limit {
            break;
        }
    }

    Ok(if *cursor > end {
        FetchOutcome::Complete
    } else {
        FetchOutcome::Retry
    })
}

#[cfg(test)]
mod tests {
    use super::{blocks_num, ranges};

    #[test]
    fn block_count_matches_python_formula() {
        let mib = 1024 * 1024;
        // 256 MiB / 32 MiB 块 → min(8, 256) = 8
        assert_eq!(blocks_num(256 * mib, 32), 8);
        // 块比文件还大 → min(0, N) = 0 → 被 max(1, _) 抬成 1
        assert_eq!(blocks_num(5 * mib, 100), 1);
        // 不足 1 MiB 的文件:min(0, 0) → 1
        assert_eq!(blocks_num(1000, 1), 1);
        assert_eq!(blocks_num(0, 100), 1);
        // block_size 为 0 不能把除法炸掉
        assert_eq!(blocks_num(100 * mib, 0), 1);
    }

    #[test]
    fn single_block_covers_whole_file() {
        assert_eq!(ranges(1000, 1), vec![(0, 999)]);
        assert_eq!(ranges(0, 4), Vec::new());
    }

    #[test]
    fn reproduces_the_off_by_one_split() {
        // 1000 字节切 4 块,size = 250。
        // 第 0 块 [0,250];其后 start = i*250+1,末块右界收到 999。
        assert_eq!(
            ranges(1000, 4),
            vec![(0, 250), (251, 501), (501, 751), (751, 999)]
        );
    }

    #[test]
    fn ranges_cover_every_byte() {
        // 不管切得多怪,每个字节都得被至少一个区间覆盖,否则文件会留洞。
        for (filesize, blocks) in [(1000u64, 4u64), (1024 * 1024 * 7, 3), (12345, 7)] {
            let list = ranges(filesize, blocks);
            let mut covered = vec![false; filesize as usize];
            for (start, end) in list {
                for byte in covered
                    .iter_mut()
                    .take(end as usize + 1)
                    .skip(start as usize)
                {
                    *byte = true;
                }
            }
            assert!(
                covered.iter().all(|&seen| seen),
                "{filesize} 字节切 {blocks} 块时存在未覆盖的字节"
            );
        }
    }

    #[test]
    fn ranges_never_ooms_or_exceeds_filesize() {
        // 超大块数不能触发 Vec::with_capacity 溢出/SIGABRT。
        assert!(ranges(u64::MAX, u64::MAX).is_empty());
        assert!(ranges(100, u32::MAX as u64).is_empty());

        // 块数接近或超过文件字节数时,任何区间右界都不得越过 filesize - 1。
        for (filesize, blocks) in [(1u64, 3u64), (3, 3), (10, 10), (100, 100)] {
            let list = ranges(filesize, blocks);
            assert!(!list.is_empty());
            for (start, end) in list {
                assert!(start <= end && end < filesize, "区间越界: ({start}, {end})");
            }
        }
    }
}
