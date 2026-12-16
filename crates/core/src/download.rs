//! 下载能力（§3.3 DL-01~DL-11 + DL-04 后处理 + §3.2 MD-06 产物解析）。
//!
//! - 参数构造（纯函数可测）：格式回落 / 排序串 / 画质上限 / MP4 统一 / 不覆盖 / 模板
//! - 进度解析（纯函数可测）：`--progress-template` 约定的 `@P|状态|百分比|速度|ETA`
//! - 执行：yt-dlp 子进程（--newline 逐行回调），取消杀进程树 + 清理输出残留
//! - 后处理（M1 基础版）：超画质上限降分辨率（libx265，QSV 协商留 M2）+ 音量归一化

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::config::{DownloadConfig, GeneralConfig};
use crate::exec::{decode_text, ChildGuard, Tool, ToolResolver};
use crate::model::MediaMeta;
use crate::probe;
use crate::{CoreError, Result};

/// 下载进度回调数据。
#[derive(Debug, Clone)]
pub struct Progress {
    pub percent: f32,
    pub speed: Option<String>,
    pub eta: Option<String>,
    pub file: Option<String>,
}

/// 下载参数（由 config 与用户选择组装）。
#[derive(Debug, Clone)]
pub struct DownloadParams {
    pub format_id: Option<String>,
    pub selected_has_audio: bool,
    pub audio_only: bool,
    pub out_dir: PathBuf,
    pub filename_template: String,
    pub embed_cover: bool,
    pub cookies_file: Option<PathBuf>,
    pub sections: Option<(String, String)>,
    /// yt-dlp `--js-runtimes` 取值（如 `deno:C:\tools\deno.exe`）。
    /// YouTube 组件必需；留空表示交给 yt-dlp 自行探测 PATH。
    pub js_runtime: Option<String>,
    /// yt-dlp `--ffmpeg-location` 取值（ffmpeg 可执行文件路径）。
    /// 合并容器、嵌入封面、时间范围裁剪、音轨提取都依赖 ffmpeg，而 yt-dlp
    /// 默认只在 PATH 与自身目录查找；托管模式（`<exe 同级>\tools\`）必须显式传入。
    pub ffmpeg_path: Option<String>,
    /// yt-dlp `--cache-dir` 取值（提取器缓存目录）。便携模式指到 EXE 同级，
    /// 避免默认落到系统缓存目录造成 EXE 之外残留。
    pub cache_dir: Option<PathBuf>,
}

/// 文件名模板 → yt-dlp 输出模板（DL-10）。
///
/// 播放列表在解析阶段已展开为逐集 URL，下载任务永远是单视频：
/// 这里不再有 playlist 模板分支，避免把 `%(playlist_title)s` 套到普通下载上。
pub fn output_template(tmpl: &str) -> &'static str {
    match tmpl {
        "标题+ID" => "%(title)s [%(id)s].%(ext)s",
        "UP主-标题" => "%(uploader)s - %(title)s.%(ext)s",
        "日期-标题" => "%(upload_date)s %(title)s.%(ext)s",
        _ => "%(title)s.%(ext)s",
    }
}

/// 长边上限（短边 max_h 的 16:9 对应长边，向上取整）。
///
/// yt-dlp 格式过滤器只能分别测试 width 和 height，用长边上限同时限制
/// 两个维度，可以兼容竖屏源（1080×1920 的 height=1920 不会被 `height<=1080`
/// 误排除）。与 download_video.bat 的 MAX_LONG 同语义。
fn long_side_cap(short_side: u32) -> u32 {
    ((short_side as u64) * 16).div_ceil(9) as u32
}

/// 默认格式串（画质上限 + 短边语义，兼容竖屏）。
///
/// 回落链只留三支：
/// 1. `bv*+ba`：上限内最佳视频 + 最佳音频（编码偏好交给 `-S`，见下）；
/// 2. `b`：站点不提供分离流时的单文件；
/// 3. 下载高度硬上限内 `bv*+ba`（软上限内一档都没有时才放宽到这里）。
///
/// 曾经在头部硬写 `[vcodec*=avc]`，本意是"优先 H.264 好直拷 MP4"，实则是**硬过滤**：
/// YouTube 的 avc1 只到 1080p，1440p 以上是 VP9/AV1，于是画质上限设 2K/4K 时
/// 第一支已命中 1080 的 avc 并就此停手，永远拿不到更高分辨率。编码偏好属于
/// "同等清晰度下怎么选"，该由排序串表达，不该写进筛选条件。
///
/// 关键：用 `[height<=MAX_LONG][width<=MAX_LONG]` 同时限制两维，竖屏 1080×1920
/// 也算 1080p（旧实现只用 `height<=max_h` 会把竖屏源排除到 480p）。
pub fn default_format(max_h: u32, max_dl_h: u32) -> String {
    let ml = long_side_cap(max_h);
    let mdl = long_side_cap(max_dl_h);
    format!(
        "bv*[height<={ml}][width<={ml}]+ba/\
         b[height<={ml}][width<={ml}]/\
         bv*[height<={mdl}][width<={mdl}]+ba/\
         bv*+ba/b"
    )
}

/// 排序串（DL-03）：先清晰度，后编码偏好。
///
/// `res` 必须排在 `vcodec` 之前：yt-dlp 的 ordered 字段里 `vcodec:h264` 是"上限"
/// 语义，分值高于它的 av01/vp9 会被打进劣档——若排在最前，1080 的 h264 会压过
/// 2160 的 av1，等于给分辨率封顶。放在 `res`/`fps` 之后，才是"同清晰度下偏好
/// H.264"，与 `--merge-output-format mp4` 的兼容目标一致。
///
/// `acodec:aac` 同理用于把 opus 压到 mp4a 之后（mp4 容器更认 m4a）。
pub const SORT_SPEC: &str = "lang,quality,res,fps,vcodec:h264,acodec:aac,size,proto,ext";

/// 构造 yt-dlp 下载参数（纯函数）。
pub fn build_args(url: &str, p: &DownloadParams, cfg: &DownloadConfig) -> Vec<String> {
    let mut args: Vec<String> = crate::exec::ytdlp_common_args(
        p.cache_dir.as_deref(),
        p.js_runtime.as_deref(),
        p.cookies_file.as_deref(),
    );
    // 格式
    let format = match &p.format_id {
        Some(fid) if !fid.is_empty() => {
            if p.audio_only {
                format!("{}/bestaudio/best", fid)
            } else if p.selected_has_audio || fid.contains('+') {
                fid.clone()
            } else {
                format!("{}+ba/b", fid)
            }
        }
        _ => {
            if p.audio_only {
                "bestaudio/best".to_string()
            } else {
                default_format(cfg.max_h, cfg.max_dl_h)
            }
        }
    };
    args.push("--format".into());
    args.push(format);
    args.push("-S".into());
    args.push(SORT_SPEC.into());
    // 合并容器统一 MP4
    args.push("--merge-output-format".into());
    args.push("mp4".into());
    // 输出（播放列表已在解析阶段展开，下载任务一律按单视频命名）
    let tmpl = output_template(&p.filename_template);
    let out = p.out_dir.join(tmpl);
    args.push("-o".into());
    args.push(out.to_string_lossy().into_owned());
    // 不覆盖
    args.push("--no-overwrites".into());
    // 并发分片
    args.push("-N".into());
    args.push(cfg.fragments.to_string());
    // 重试
    args.push("--retries".into());
    args.push(cfg.retries.to_string());
    args.push("--retry-sleep".into());
    args.push("3".into());
    // 分片/文件访问重试（download_video.bat 同款：DASH/HLS 分片断流是高频失败点，
    // 只靠总重试会浪费整个任务的重试配额）
    args.push("--fragment-retries".into());
    args.push(cfg.retries.to_string());
    args.push("--file-access-retries".into());
    args.push(cfg.retries.to_string());
    // 封面/元数据
    if p.embed_cover {
        args.push("--embed-thumbnail".into());
        args.push("--embed-metadata".into());
        // 不写 --write-thumbnail：避免在输出目录多留一份封面文件（列表预览用的是
        // 解析阶段另存到 cache/thumbs/ 的缩略图，两者互不影响）。
        // 注意：--embed-thumbnail 仍会让 yt-dlp 自行获取一次封面用于嵌入，
        // 并不会复用 cache/thumbs/ 的缓存；此处的 --cookies 是给下载/嵌入用的。
    }
    // 音频仅提取
    if p.audio_only {
        args.push("-x".into());
        args.push("--audio-format".into());
        args.push("mp3".into());
        args.push("--audio-quality".into());
        args.push("0".into());
    }
    // 播放列表：解析阶段已展开为逐集任务，下载永远只处理当前 URL。
    // 不能再用全局 cfg.playlist 决定 --yes-playlist，否则父条目会把整个列表
    // 再下载一遍（同时各集条目也在下载）。
    args.push("--no-playlist".into());
    // 时间范围（DL-12）
    if let Some((start, end)) = &p.sections {
        args.push("--download-sections".into());
        args.push(format!("*{}-{}", start, end));
    }
    // 进度输出：逐行 + 固定分隔符模板（见 PROGRESS_TEMPLATE）。
    // 注意不能加 --no-progress，否则 yt-dlp 不输出进度行，percent 永远解析不到
    args.push("--newline".into());
    args.push("--progress-template".into());
    args.push(PROGRESS_TEMPLATE.into());
    // 连接假死保护：yt-dlp 默认无 socket 超时，断流/被墙时读操作可以无限等，
    // 任务表现为"进度不动、取消也杀不掉"。与解析链路（probe_url）保持同一口径。
    args.push("--socket-timeout".into());
    args.push("60".into());
    // 文件名安全
    args.push("--windows-filenames".into());
    args.push("--trim-filenames".into());
    args.push("120".into());
    // ffmpeg 位置（§3.6 依赖）：合并容器（--merge-output-format）、嵌入封面、
    // 时间范围裁剪（--download-sections，帮助里写明 "Needs ffmpeg"）、音轨提取
    // 都依赖 ffmpeg。yt-dlp 默认只在 PATH 与自身目录查找，托管模式下必须显式传入。
    if let Some(ff) = &p.ffmpeg_path {
        if !ff.is_empty() {
            args.push("--ffmpeg-location".into());
            args.push(ff.clone());
        }
    }
    // 其他
    args.push("--no-warnings".into());
    // 注意：不加 `--ignore-errors` —— 它会让"下载/后处理失败"仍以退出码 0 结束，
    // 使 run_download 的成功判定失效（失败任务会被当成完成）。见 §4 失败安全。
    // URL 最后
    args.push(url.to_string());
    args
}

/// 进度行模板（`--progress-template`）。
///
/// yt-dlp 的 README 明确写着"程序不应解析普通 stdout（格式可能变）"，应改用
/// `--print` / `--progress-template` 这类可稳定复现的输出。这里约定固定分隔符
/// `@P|状态|百分比|速度|ETA`：字段直接取 yt-dlp 格式化好的字符串，解析侧不做
/// 单位换算；`--newline` 下每次进度更新恰好一行。
const PROGRESS_TEMPLATE: &str =
    "download:@P|%(progress.status)s|%(progress._percent_str)s|%(progress._speed_str)s|%(progress._eta_str)s";
const PROGRESS_PREFIX: &str = "@P|";

/// 解析 yt-dlp 输出（纯函数）。进度行 `file = None`；`Destination` 行只带目标文件。
pub fn parse_progress_line(line: &str) -> Option<Progress> {
    let t = line.trim();
    // [download] Destination: <path>（切到下一条流时发出；percent 恒 0，调用方只取 file）
    if let Some(path) = t.strip_prefix("[download] Destination:") {
        return Some(Progress {
            percent: 0.0,
            speed: None,
            eta: None,
            file: Some(path.trim().to_string()),
        });
    }
    let mut it = t.strip_prefix(PROGRESS_PREFIX)?.split('|');
    // 只认 downloading：finished 行在 yt-dlp 后处理（合并/嵌封面）之前就发出，
    // 采信它的 100% 会让"后处理失败"显示成"100% → 失败"。
    if it.next()? != "downloading" {
        return None;
    }
    // ` 45.2%` / `  N/A%`（总量未知时 yt-dlp 给 N/A，解析失败即不更新进度）
    let percent = it
        .next()?
        .trim()
        .trim_end_matches('%')
        .trim()
        .parse::<f32>()
        .ok()?;
    let speed = it
        .next()
        .map(str::trim)
        .filter(|s| !s.starts_with("Unknown"));
    let eta = it
        .next()
        .map(str::trim)
        .filter(|s| !matches!(*s, "Unknown" | "NA"));
    Some(Progress {
        percent: percent.clamp(0.0, 100.0),
        speed: speed.map(str::to_string),
        eta: eta.map(str::to_string),
        file: None,
    })
}

fn push_unique(v: &mut Vec<PathBuf>, p: PathBuf) {
    if !v.contains(&p) {
        v.push(p);
    }
}

/// 文件"新近度"时间：优先**创建时间**，非 Windows / 拿不到时回退 mtime。
///
/// 清理残留时只认"本次任务启动之后"的文件。yt-dlp 会把输出文件的 mtime 设成
/// 服务器 Last-modified 头，按 mtime 判断会拿错文件（download_video.bat 的
/// `dir /o-d /t:c` 同款原因）。
fn file_newness(path: &Path) -> Option<std::time::SystemTime> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        // FILETIME：1601-01-01 起 100ns 间隔；与 UNIX 纪元差 11644473600 秒
        const WINDOWS_TO_UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;

        let md = std::fs::metadata(path).ok()?;
        let filetime = md.creation_time();
        if filetime < WINDOWS_TO_UNIX_EPOCH_100NS {
            return None;
        }
        let unix_100ns = filetime - WINDOWS_TO_UNIX_EPOCH_100NS;
        let seconds = unix_100ns / 10_000_000;
        let nanos = (unix_100ns % 10_000_000) * 100;
        Some(std::time::UNIX_EPOCH + std::time::Duration::new(seconds, nanos as u32))
    }
    #[cfg(not(windows))]
    {
        std::fs::metadata(path).and_then(|m| m.modified()).ok()
    }
}

/// 取消/失败共用的残留清理（§UL-06）：
/// - `false`（失败）：只删 `.part`/`.ytdl` 半成品，保留已成功落盘的文件。
///
/// 只处理"修改时间不早于本次启动"（`started`）的文件：`--no-overwrites` 下重复
/// 下载会复用输出目录里的既有文件（yt-dlp 报 "has already been downloaded"），
/// 那种文件绝不能在取消时被删掉。同理，拿不到 mtime 时按"不是本次产物"处理 ——
/// 宁可留下一个半成品，也不误删用户文件。`.part`/`.ytdl` 同样受时间窗约束：
/// 输出目录里可能有浏览器或其它工具留下的同名 `.part`（并非本任务产物）。
fn cleanup_task_outputs(
    paths: &[PathBuf],
    started: std::time::SystemTime,
    delete_completed: bool,
) {
    let is_new = |p: &Path| -> bool { file_newness(p).map(|t| t >= started).unwrap_or(false) };
    for p in paths {
        if delete_completed && p.is_file() && is_new(p) {
            let _ = std::fs::remove_file(p);
        }
        let (Some(dir), Some(name)) = (p.parent(), p.file_name().and_then(|s| s.to_str())) else {
            continue;
        };
        let part_prefix = format!("{name}.part");
        let ytdl_name = format!("{name}.ytdl");
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let ep = entry.path();
            let en = match ep.file_name().and_then(|s| s.to_str()) {
                Some(s) => s.to_string(),
                None => continue,
            };
            if (en.starts_with(&part_prefix) || en == ytdl_name) && is_new(&ep) {
                let _ = std::fs::remove_file(&ep);
            }
        }
    }
}

/// 下载结果。
#[derive(Debug, Clone)]
pub struct DownloadOutcome {
    pub output_paths: Vec<PathBuf>,
    /// 本次没有任何新下载，"产物"是 yt-dlp 报"已下载过"的既有文件。
    /// 调用方此时**不应**再对它做后处理（否则会原地重编码覆盖用户既有文件）。
    pub preexisting: bool,
}

/// 执行下载（阻塞；逐行回调进度；取消置位后杀进程树）。
/// `on_log`：接收实际执行的完整 yt-dlp 命令行（条目日志展示用）。
/// `temp_dir`：exe 同级 temp 目录（所有运行时文件必须落在这里，禁止用系统 temp）。
#[allow(clippy::too_many_arguments)]
pub fn run_download(
    resolver: &ToolResolver,
    url: &str,
    p: &DownloadParams,
    cfg: &DownloadConfig,
    temp_dir: &Path,
    cancel: &Arc<AtomicBool>,
    mut on_progress: impl FnMut(Progress),
    mut on_log: impl FnMut(String),
) -> Result<DownloadOutcome> {
    let started = std::time::SystemTime::now();
    let mut args = build_args(url, p, cfg);
    // --print-to-file：yt-dlp 把「最终产物路径 | 本次是否真的下载/合并过」写入此文件
    // （UTF-8 无 BOM）。产物定位与"是否既有文件"都以它为准，参考 download_video.bat
    // 的 LASTFILE 机制。
    // 临时文件必须落在 exe 同级 temp 目录（需求：所有产生的文件都存 exe 同级），
    // 禁止用 std::env::temp_dir()（会写到 AppData\Local\Temp）。
    //
    // 文件名用 UUID：并发下载（默认并发 3）共用同一个 temp 目录，任何"进程 id +
    // 时间戳"式的命名都会撞名（同一进程内 pid 相同，毫秒级时间戳也常相同），
    // 两条任务就会读到对方写进去的产物路径 —— 后处理与 path 回填都会指错文件。
    // 用 UUID 也顺带避开"上次崩溃残留 + pid 回收"读到陈旧内容的可能。
    let print_file = temp_dir.join(format!("ytdlp-print-{}.txt", uuid::Uuid::new_v4()));
    // 任何提前返回（含 stream_lines 的 `?`/panic）都要清掉这个临时文件
    struct TempFileGuard(PathBuf);
    impl Drop for TempFileGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let _print_guard = TempFileGuard(print_file.clone());
    // build_args 末尾固定是 URL（保持"URL 最后"的 yt-dlp 参数约定）；
    // 把 --print-to-file 插到它**之前**，而不是追加在其后。
    if let Some(url_arg) = args.pop() {
        args.push("--print-to-file".into());
        args.push(PRINT_TEMPLATE.into());
        args.push(print_file.to_string_lossy().into_owned());
        args.push(url_arg);
    }
    on_log(crate::exec::display_command("yt-dlp", &args));
    let mut cmd = resolver.command(Tool::YtDlp)?;
    cmd.args(&args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut guard = ChildGuard::spawn(&mut cmd)?;

    // [download] Destination: <中间/最终文件>（清理与兜底定位用）
    let mut dest_paths: Vec<PathBuf> = Vec::new();
    // 最近若干行 stdout：yt-dlp 偶尔把失败原因只打在标准输出（或 stderr 为空），
    // 只报退码等于叫用户猜；失败时把这段末尾一并带进错误信息。
    let mut stdout_tail: std::collections::VecDeque<String> = std::collections::VecDeque::new();

    // 逐行读取交给 exec::stream_lines：它同时排空 stderr（不排空 → 管道写满后
    // yt-dlp 阻塞在写错误行上、父进程阻塞在读 stdout 上，双向死锁），并且用
    // read_until + decode_text 逐行解码（`lines()` 遇 GBK 字节会中断整条读取）。
    // 取消由它内部的看门狗线程落实：yt-dlp 卡住不再输出时，本线程正阻塞在读管道，
    // 只有旁路线程才能把"取消"变成真正的进程树终止。
    let outcome = crate::exec::stream_lines(&mut guard, cancel, None, |line| {
        stdout_tail.push_back(line.to_string());
        if stdout_tail.len() > 40 {
            stdout_tail.pop_front();
        }
        if let Some(prog) = parse_progress_line(line) {
            if let Some(f) = &prog.file {
                push_unique(&mut dest_paths, PathBuf::from(f));
            }
            on_progress(prog);
        }
    })?;

    if outcome.killed || cancel.load(Ordering::Relaxed) {
        // 取消：清掉本次已经落盘的产物与分片残留。否则"取消"之后输出目录里
        // 仍会多出一个视频，与用户对"取消"的预期不符。
        let mut paths = dest_paths.clone();
        paths.extend(read_print_file(&print_file).into_iter().map(|(p, _)| p));
        cleanup_task_outputs(&paths, started, true);
        return Err(CoreError::Cancelled);
    }
    if !outcome.status.success() {
        // 失败（非取消）：只清 `.part`/`.ytdl` 半成品残留，**不动**已完成的产物 ——
        // 播放列表可能部分成功，删掉成功项的文件会误伤（与取消语义不同）。
        cleanup_task_outputs(&dest_paths, started, false);
        return Err(CoreError::ProcessFailed {
            program: "yt-dlp".into(),
            code: outcome.status.code(),
            stderr: failure_detail(&outcome.stderr, &stdout_tail),
        });
    }

    // 产物定位（MD-06）：`--print-to-file` 权威 —— yt-dlp 在 after_move 阶段写入
    // 最终路径，"已下载过"的既有文件同样会写；它写不出来时再退回 Destination 行。
    // 两者都只认 yt-dlp 自己给出的路径，不扫输出目录：并发下载共用目录时可能拿到
    // 别人的产物，还会把"失败"伪装成"疑似成功"。
    let printed = read_print_file(&print_file);
    let mut output_paths: Vec<PathBuf> = printed.iter().map(|(p, _)| p.clone()).collect();
    if output_paths.is_empty() {
        output_paths.extend(dest_paths.iter().filter(|p| p.is_file()).cloned());
    }
    if output_paths.is_empty() {
        return Err(CoreError::Message(format!(
            "下载结束但未找到本次任务的产物文件（输出目录内既有文件未被改动）。{}",
            failure_detail(&outcome.stderr, &stdout_tail)
        )));
    }
    // 本次没有产生新文件（yt-dlp 自报"未真正下载/合并"）→ 不做后处理，避免原地
    // 重编码覆盖用户既有文件。
    let preexisting = !printed.is_empty() && printed.iter().all(|(_, fresh)| !*fresh);
    Ok(DownloadOutcome {
        output_paths,
        preexisting,
    })
}

/// `--print-to-file` 模板：最终路径 + yt-dlp 自己给出的"本次是否真的下载/合并过"。
///
/// `__real_download` 为 True 表示产物是本次新建（合并分支即使各分流早已存在、
/// 只是现在才合并，也会置 True）；False / NA（单文件"已下载过"时该键不存在）
/// 表示文件原本就在。用它判定比解析 "has already been downloaded" / Merger 行可靠。
const PRINT_TEMPLATE: &str = "after_move:%(filepath)s|%(__real_download)s";

/// 读取 `--print-to-file` 的结果：每行 `路径|是否本次新建`，只收仍存在的文件。
fn read_print_file(path: &Path) -> Vec<(PathBuf, bool)> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    decode_text(&bytes)
        .lines()
        .filter_map(|l| {
            // 路径里不会有 `|`（--windows-filenames），从右切一次最稳
            let (p, fresh) = l.trim().rsplit_once('|')?;
            let pb = PathBuf::from(p.trim());
            pb.is_file().then_some((pb, fresh.trim() == "True"))
        })
        .collect()
}

/// 失败详情：stderr 为空时带上 stdout 末尾（yt-dlp 常把原因打在标准输出），
/// 都不为空时也要有一句可读的交代，而不是只丢一个退出码。
fn failure_detail(stderr: &str, tail: &std::collections::VecDeque<String>) -> String {
    if !stderr.trim().is_empty() {
        return stderr.to_string();
    }
    let tail = tail.iter().cloned().collect::<Vec<_>>().join("\n");
    if tail.trim().is_empty() {
        "yt-dlp 未输出错误信息".to_string()
    } else {
        format!("yt-dlp 未输出错误信息；最后输出：\n{tail}")
    }
}

/// 后处理（DL-04 M1 基础版）：超画质上限降分辨率 + 音量归一化。
/// 返回最终产物路径（处理失败时返回原路径并附告警日志）。
/// `on_progress`：按探测到的源时长换算的百分比（0~100）。
#[allow(clippy::too_many_arguments)]
pub fn post_process(
    resolver: &ToolResolver,
    input: &Path,
    work_dir: &Path,
    cfg: &DownloadConfig,
    general: &GeneralConfig,
    cancel: &Arc<AtomicBool>,
    mut on_progress: impl FnMut(f32),
    mut on_log: impl FnMut(String),
) -> Result<(PathBuf, MediaMeta)> {
    // 先解析产物（MD-06 与后处理共用一次探测）
    let probe = probe::probe_local(resolver, input, &mut on_log)
        .map_err(|e| CoreError::Io(std::io::Error::other(format!("产物解析失败：{}", e))))?;
    let meta = &probe.meta;
    // C4：纯音频产物（`-x` 的 mp3/m4a/aac 等）无视频流，`video_stream_index` 为 None。
    // 用产物自身判定比外部传 audio_only 更可靠（不依赖调用方传值，防漏传/错传）。
    let audio_only = meta.video_stream_index.is_none();
    if meta.audio_tracks.unwrap_or(0) > 1 {
        // 多音轨是静默丢数据的场景：-map 0:a:0? 只保留第一条，用户应当知情
        on_log(format!(
            "源含 {} 条音轨，后处理只保留第 1 条（其余音轨不进入产物）",
            meta.audio_tracks.unwrap_or(0)
        ));
    }

    // 画质上限按**短边**（§6 max_h 语义；竖屏源依赖 width 采集，MD-02/P0-2），
    // 缩放表达式用旋转不变量 min(iw,ih)（与 TC-05 同源），竖屏源不再被砍短边
    let need_downscale = meta
        .short_edge()
        .map(|s| s > cfg.max_h && cfg.max_h > 0)
        .unwrap_or(false);
    // 只处理主音频：-map 0:a:0? 只保留第一条音轨，其余抛弃，
    // volumedetect 峰值与增益目标始终是同一条流。
    let need_gain = meta.needs_audio_gain(general.normalize_audio);

    if !need_downscale && !need_gain {
        return Ok((input.to_path_buf(), meta.clone()));
    }

    // 目标容器：视频统一 mp4；仅音频**跟随源扩展名**（mp3 下载仍出 mp3）。
    // 旧实现固定出 .m4a：mp3 遇音量归一化会被改成 m4a，并丢掉内嵌封面。
    let final_ext = if audio_only {
        input
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_else(|| "m4a".to_string())
    } else {
        "mp4".to_string()
    };
    std::fs::create_dir_all(work_dir)?;
    let out = work_dir.join(format!("post-{}.{}", uuid::Uuid::new_v4(), final_ext));
    // 宽高各自取偶（trunc */2*2）；短边超上限时等比缩小且不放大（与转码链路同一份系数）
    let vf = if need_downscale {
        let s = crate::transcode::scale_factor(0, cfg.max_h);
        Some(format!("scale='trunc(iw*{s}/2)*2':'trunc(ih*{s}/2)*2'"))
    } else {
        None
    };
    let main_idx = meta.video_stream_index;
    let cover_idx = meta.cover_stream_index;

    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
    ];
    if audio_only {
        // C4：纯音频产物只映射主音轨 + 封面流（封面原样 copy），不碰 -vf 等视频参数
        // （对无视频流的输入要么报错要么无意义）。音量增益由后面的 -af volume 统一处理。
        args.push("-map".into());
        args.push("0:a:0?".into());
        if let Some(ci) = cover_idx {
            args.push("-map".into());
            args.push(format!("0:{ci}?"));
            args.push("-c:v".into());
            args.push("copy".into());
        }
    } else {
        match (&vf, cover_idx) {
            // 主视频需要滤镜 + 存在封面流：简单滤镜 `-vf` 与第二条视频流的 `copy`
            // 不能共存（ffmpeg：Filtering and streamcopy cannot be used together），
            // 且 `0:m:attached_pic?` 本身不是合法流说明符。
            // 因此主视频走 filter_complex 打标签，封面按**绝对流索引**映射后原样 copy。
            (Some(filter), Some(ci)) => {
                let src = main_idx
                    .map(|i| format!("0:{i}"))
                    .unwrap_or_else(|| "0:v:0".to_string());
                args.push("-filter_complex".into());
                args.push(format!("[{src}]{filter}[v]"));
                args.push("-map".into());
                args.push("[v]".into());
                args.push("-map".into());
                args.push("0:a:0?".into());
                args.push("-map".into());
                args.push(format!("0:{ci}?"));
                args.push("-c:v:0".into());
                args.push("libx265".into());
                args.push("-crf".into());
                args.push("23".into());
                args.push("-preset".into());
                args.push("medium".into());
                // 必须带 `:v:0`：不带流后缀的 `-tag:v` 会落到 mjpeg 封面流上，
                // mp4 封装直接报 `Tag hvc1 incompatible with output codec id '7'`
                args.push("-tag:v:0".into());
                args.push("hvc1".into());
                args.push("-c:v:1".into());
                args.push("copy".into());
            }
            _ => {
                if let Some(filter) = &vf {
                    args.push("-vf".into());
                    args.push(filter.clone());
                }
                args.push("-map".into());
                args.push(
                    main_idx
                        .map(|i| format!("0:{i}?"))
                        .unwrap_or_else(|| "0:v:0?".to_string()),
                );
                args.push("-map".into());
                args.push("0:a:0?".into());
                if let Some(ci) = cover_idx {
                    args.push("-map".into());
                    args.push(format!("0:{ci}?"));
                    args.push("-c:v:1".into());
                    args.push("copy".into());
                }
                args.push("-c:v:0".into());
                args.push(if need_downscale { "libx265" } else { "copy" }.into());
                if need_downscale {
                    args.push("-crf".into());
                    args.push("23".into());
                    args.push("-preset".into());
                    args.push("medium".into());
                    args.push("-tag:v:0".into());
                    args.push("hvc1".into());
                }
            }
        }
    }
    // 音频（增益到峰值 0dBFS，MAXGAIN 封顶 24dB，TC-07 语义）
    // applied_gain 记录实际写入 ffmpeg 的增益值，成功后回写到 meta.audio_volume，
    // 否则用户再点转码时会用旧探测值再放大一次（音量翻倍）。
    let mut applied_gain: f32 = 0.0;
    if let Some(gain) = meta.audio_gain_db(general.normalize_audio, general.max_gain_db) {
        let max_v = meta.audio_volume.max_volume_db.unwrap_or(0.0);
        on_log(format!(
            "音量归一化：max_volume {:.1}dB → +{:.1}dB 增益",
            max_v, gain
        ));
        args.push("-af".into());
        args.push(format!("volume={:.2}dB", gain));
        applied_gain = gain;
    }
    if audio_only {
        // 仅音频：增益必须重编码，编码器跟随目标容器；未施加增益时原样 copy
        if applied_gain > 0.0 {
            args.extend(audio_only_codec_args(&final_ext, meta.audio_bitrate_kbps()));
        } else {
            args.push("-c:a".into());
            args.push("copy".into());
        }
    } else {
        args.push("-c:a".into());
        // MP4 容器不支持 opus/vorbis/flac 等音频编码，源音轨不兼容（如 webm/opus）时
        // `-c:a copy` 会让 ffmpeg 报 "codec not currently supported in container"，
        // 而失败会被静默吞成"保留原文件"→ 降分辨率被悄悄跳过。按容器做兼容性判定，
        // 不兼容则重编码 aac（与 transcode 链路同款口径）。
        let mp4_audio_ok = matches!(
            meta.acodec.as_deref(),
            Some("aac" | "mp3" | "ac3" | "eac3" | "alac" | "mp2")
        );
        // 用实际增益判断：max_gain_db=0 时 need_gain 仍为 true，但 gain=0，
        // 此时不应无谓地重编码音频（损失质量）。
        if applied_gain > 0.0 || !mp4_audio_ok {
            args.push("aac".into());
            // 音频码率跟随源，clamp 64-192k（MediaMeta::audio_bitrate_kbps，bat 同款）
            let abr = meta.audio_bitrate_kbps();
            args.push("-b:a".into());
            args.push(format!("{}k", abr));
        } else {
            args.push("copy".into());
        }
    }
    // `-movflags` 只属于 mp4/mov 系列封装，其它容器传了会直接报未知选项
    if matches!(final_ext.as_str(), "mp4" | "m4a" | "mov") {
        args.push("-movflags".into());
        args.push("+faststart".into());
    }
    // 进度走 stdout（与转码链路同口径），日志压到 error 级。
    // 默认 info 级会持续向 stderr 写进度行：管道缓冲区（各平台 64KiB 量级）写满后
    // 子进程阻塞在 write 上，父进程若只 try_wait 而不排空管道，就会无限等下去
    // （任一 4 分钟以上的素材都能写满）。因此这里既压低输出量，也改用
    // exec::stream_lines（内置 stderr 排空线程 + 取消看门狗）。
    args.push("-progress".into());
    args.push("pipe:1".into());
    args.push("-nostats".into());
    args.push("-loglevel".into());
    args.push("error".into());
    args.push("-y".into());
    args.push(out.to_string_lossy().into_owned());
    on_log(crate::exec::display_command("ffmpeg", &args));

    let mut cmd = resolver.command(Tool::Ffmpeg)?;
    cmd.args(&args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut guard = ChildGuard::spawn(&mut cmd)?;
    let duration = meta.duration_secs.unwrap_or(0.0);
    let outcome = crate::exec::stream_lines(&mut guard, cancel, None, |line| {
        if let Some(pct) = crate::transcode::progress_percent(line, duration, 100.0) {
            on_progress(pct);
        }
    })?;
    if outcome.killed || cancel.load(Ordering::Relaxed) {
        let _ = std::fs::remove_file(&out);
        return Err(CoreError::Cancelled);
    }
    if !outcome.status.success() {
        let err = outcome.stderr;
        on_log(format!("后处理失败（保留原文件）：{}", err.trim()));
        let _ = std::fs::remove_file(&out);
        return Ok((input.to_path_buf(), meta.clone()));
    }
    // 产物校验（§1.3：校验成功后才原子替换）——视频产物检查主视频流，
    // 纯音频产物（C4）检查主音频流，否则纯音频归一化产物会被误判失败、删掉。
    if !verify_media(resolver, &out, audio_only, &mut on_log) {
        on_log("后处理产物校验失败（保留原文件）".to_string());
        let _ = std::fs::remove_file(&out);
        return Ok((input.to_path_buf(), meta.clone()));
    }
    // 成功路径：把实际应用的增益回写到 meta.audio_volume，否则条目里存的还是
    // 放大前的探测值，用户再点转码会重复放大（音量翻倍）。
    let mut final_meta = meta.clone();
    if applied_gain > 0.0 {
        if let Some(v) = final_meta.audio_volume.max_volume_db {
            // 增益目标是峰值 0dBFS，clamp 到 0.0 避免浮点误差产生正值
            final_meta.audio_volume.max_volume_db = Some((v + applied_gain).min(0.0));
        }
    }
    let same_ext = input
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case(&final_ext))
        .unwrap_or(false);
    if same_ext {
        // temp 与输出目录可能跨盘：先复制到同目录的唯一暂存名，再原子替换原文件。
        let staging = input.with_file_name(format!(".post-{}.tmp", uuid::Uuid::new_v4()));
        if let Err(e) = copy_cancellable(&out, &staging, cancel) {
            let _ = std::fs::remove_file(&staging);
            let _ = std::fs::remove_file(&out);
            if matches!(e, CoreError::Cancelled) {
                return Err(CoreError::Cancelled);
            }
            on_log(format!("后处理产物复制失败（保留原文件）：{e}"));
            return Ok((input.to_path_buf(), meta.clone()));
        }
        if cancel.load(Ordering::Relaxed) {
            let _ = std::fs::remove_file(&staging);
            let _ = std::fs::remove_file(&out);
            return Err(CoreError::Cancelled);
        }
        if let Err(e) = std::fs::rename(&staging, input) {
            on_log(format!("后处理产物替换失败（保留原文件）：{e}"));
            let _ = std::fs::remove_file(&staging);
            let _ = std::fs::remove_file(&out);
            return Ok((input.to_path_buf(), meta.clone()));
        }
        let _ = std::fs::remove_file(&out);
        return Ok((input.to_path_buf(), final_meta));
    }
    let out_dir = input.parent().unwrap_or_else(|| Path::new("."));
    let base = input
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".into());
    let final_path = match crate::paths::unique_output_path(
        out_dir,
        &base,
        &final_ext,
        &general.collision_policy,
    ) {
        Ok(path) => path,
        Err(e) => {
            on_log(format!("后处理产物命名失败（保留原文件）：{e}"));
            let _ = std::fs::remove_file(&out);
            return Ok((input.to_path_buf(), meta.clone()));
        }
    };
    if let Err(e) = copy_cancellable(&out, &final_path, cancel) {
        let _ = std::fs::remove_file(&final_path);
        let _ = std::fs::remove_file(&out);
        if matches!(e, CoreError::Cancelled) {
            return Err(CoreError::Cancelled);
        }
        on_log(format!("后处理产物落地失败（保留原文件）：{e}"));
        return Ok((input.to_path_buf(), meta.clone()));
    }
    if cancel.load(Ordering::Relaxed) {
        let _ = std::fs::remove_file(&final_path);
        let _ = std::fs::remove_file(&out);
        return Err(CoreError::Cancelled);
    }
    let _ = std::fs::remove_file(&out);
    if let Err(e) = std::fs::remove_file(input) {
        on_log(format!(
            "原始下载产物删除失败（可手动删除 {}）：{e}",
            input.display()
        ));
    }
    Ok((final_path, final_meta))
}

/// 仅音频后处理的音频编码参数：编码器跟随目标容器（施加增益时必须重编码）。
///
/// 码率跟随源（clamp 64-192k，`MediaMeta::audio_bitrate_kbps`）；无损/PCM 不吃码率参数。
fn audio_only_codec_args(ext: &str, abr_kbps: u32) -> Vec<String> {
    let codec = match ext {
        "mp3" => "libmp3lame",
        "flac" => "flac",
        "wav" => "pcm_s16le",
        "opus" | "ogg" => "libopus",
        _ => "aac",
    };
    let mut args = vec!["-c:a".to_string(), codec.to_string()];
    if !matches!(codec, "flac" | "pcm_s16le") {
        args.push("-b:a".into());
        args.push(format!("{abr_kbps}k"));
    }
    args
}

fn copy_cancellable(src: &Path, dst: &Path, cancel: &Arc<AtomicBool>) -> Result<u64> {
    use std::io::{Read, Write};
    let mut reader = std::fs::File::open(src)?;
    let mut writer = std::fs::File::create(dst)?;
    let mut buf = vec![0u8; 1024 * 1024];
    let mut total = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(CoreError::Cancelled);
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            return Ok(total);
        }
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
}

/// 产物校验：ffprobe 能解析且存在主流（视频产物查首条非封面视频流 `V:0`，纯音频产物查 `a:0`）。
fn verify_media(
    resolver: &ToolResolver,
    path: &Path,
    audio_only: bool,
    on_log: &mut dyn FnMut(String),
) -> bool {
    let p = path.to_string_lossy().into_owned();
    let stream = if audio_only { "a:0" } else { "V:0" };
    let args: Vec<&str> = vec![
        "-v",
        "error",
        "-select_streams",
        stream,
        "-show_entries",
        "stream=codec_name",
        "-of",
        "csv=p=0",
        p.as_str(),
    ];
    // 如实记录校验命令（产物校验属于业务链路，进条目日志）
    let owned: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    on_log(crate::exec::display_command("ffprobe", &owned));
    match crate::exec::run_tool_capture(resolver, Tool::Ffprobe, &args) {
        Ok(out) => !decode_text(&out.stdout).trim().is_empty(),
        Err(_) => false,
    }
}

/// 是否视频扩展名。
/// 媒体文件扩展名判定（视频 + 音频）：产物定位与目录扫描共用同一份口径，
/// 避免"拖入单个 mp3 能加、含 mp3 的目录加不进"的三处口径漂移。
pub fn is_media_file(p: &Path) -> bool {
    matches!(
        p.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_lowercase())
            .as_deref(),
        Some(
            "mp4"
                | "mkv"
                | "mov"
                | "webm"
                | "avi"
                | "flv"
                | "ts"
                | "m4v"
                | "mp3"
                | "m4a"
                | "aac"
                | "flac"
                | "opus"
                | "wav"
                | "ogg"
        )
    )
}

/// 解析产物元数据（MD-06 下载完成产物解析；与本地文件相同链路）。
/// `on_log`：ffprobe/ffmpeg 命令行回传（条目日志展示用；不关心可传 no-op）。
pub fn probe_output(
    resolver: &ToolResolver,
    path: &Path,
    on_log: impl FnMut(String),
) -> Result<MediaMeta> {
    let p = probe::probe_local(resolver, path, on_log)
        .map_err(|e| CoreError::Io(std::io::Error::other(format!("产物解析失败：{}", e))))?;
    Ok(p.meta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DownloadConfig;

    fn params() -> DownloadParams {
        DownloadParams {
            format_id: None,
            selected_has_audio: false,
            audio_only: false,
            out_dir: PathBuf::from("D:/videos"),
            filename_template: "纯标题".into(),
            embed_cover: true,
            cookies_file: None,
            sections: None,
            js_runtime: None,
            ffmpeg_path: None,
            cache_dir: None,
        }
    }

    #[test]
    fn output_template_mapping() {
        assert_eq!(output_template("纯标题"), "%(title)s.%(ext)s");
        assert_eq!(
            output_template("标题+ID"),
            "%(title)s [%(id)s].%(ext)s"
        );
        assert_eq!(
            output_template("UP主-标题"),
            "%(uploader)s - %(title)s.%(ext)s"
        );
        assert_eq!(
            output_template("日期-标题"),
            "%(upload_date)s %(title)s.%(ext)s"
        );
        assert_eq!(output_template("未知"), "%(title)s.%(ext)s");
    }

    #[test]
    fn default_format_includes_max_h() {
        let f = default_format(1080, 2160);
        // 长边上限 = 1080*16/9 ≈ 1920，同时限制 height 和 width（兼容竖屏）
        assert!(f.contains("height<=1920"), "{}", f);
        assert!(f.contains("width<=1920"), "{}", f);
        // 编码偏好交给 -S，格式串里不得再硬过滤 avc（否则 1440p+ 永远取不到）
        assert!(!f.contains("vcodec*=avc"), "{}", f);
        assert!(f.contains("bv*+ba/b"), "{}", f);
        let f = default_format(720, 2160);
        assert!(f.contains("height<=1280"), "{}", f); // 720*16/9=1280
        // 2160 上限：长边 3840，供软上限落空时放宽
        let f = default_format(2160, 2160);
        assert!(f.contains("height<=3840"), "{}", f);
    }

    #[test]
    fn sort_spec_puts_resolution_before_codec() {
        let res = SORT_SPEC.find("res").expect("排序串应含 res");
        let vcodec = SORT_SPEC.find("vcodec").expect("排序串应含 vcodec");
        assert!(res < vcodec, "res 必须排在 vcodec 前：{SORT_SPEC}");
    }

    #[test]
    fn build_args_defaults() {
        let args = build_args(
            "https://example.com/v",
            &params(),
            &DownloadConfig::default(),
        );
        let joined = args.join(" ");
        assert!(joined.contains("--format"));
        // 格式链：清晰度由 -f 的上限管，编码偏好交给 -S（res 先于 vcodec）
        assert!(!joined.contains("vcodec*=avc"), "{}", joined);
        assert!(joined.contains("height<=1920"), "{}", joined);
        assert!(joined.contains("width<=1920"), "{}", joined);
        assert!(joined.contains("lang,quality,res,fps,vcodec:h264"), "{}", joined);
        assert!(joined.contains("--merge-output-format mp4"));
        assert!(joined.contains("--no-overwrites"));
        assert!(joined.contains("-N 4"));
        // 重试三件套（download_video.bat 同款：分片/文件访问单独配额）
        assert!(joined.contains("--retries 3"));
        assert!(joined.contains("--fragment-retries 3"));
        assert!(joined.contains("--file-access-retries 3"));
        assert!(joined.contains("--embed-thumbnail"));
        assert!(joined.contains("--no-playlist"));
        assert!(joined.contains("--newline"));
        assert!(joined.contains("--progress-template download:@P|%(progress.status)s"));
        assert!(joined.ends_with("https://example.com/v"));
        // --ignore-errors 会让失败仍以 0 退出，不能加（否则失败被当成功）
        assert!(!joined.contains("--ignore-errors"), "{}", joined);
    }

    #[test]
    fn build_args_ignores_global_playlist_flag() {
        // 播放列表在解析阶段已展开：下载参数必须永远是 --no-playlist，
        // 输出模板也不能带 playlist 字段（否则父条目会再下载一遍整个列表）。
        let cfg = DownloadConfig {
            playlist: true,
            ..Default::default()
        };
        let args = build_args("https://example.com/list", &params(), &cfg);
        let joined = args.join(" ");
        assert!(joined.contains("--no-playlist"), "{}", joined);
        assert!(!joined.contains("--yes-playlist"), "{}", joined);
        assert!(!joined.contains("playlist_title"), "{}", joined);
        assert!(!joined.contains("playlist_index"), "{}", joined);
    }

    #[test]
    fn build_args_passes_js_runtime() {
        let mut p = params();
        assert!(!build_args("u", &p, &DownloadConfig::default())
            .join(" ")
            .contains("--js-runtimes"));
        p.js_runtime = Some("deno:C:\\tools\\deno.exe".into());
        let joined = build_args("u", &p, &DownloadConfig::default()).join(" ");
        assert!(
            joined.contains("--js-runtimes deno:C:\\tools\\deno.exe"),
            "{}",
            joined
        );
    }

    #[test]
    fn build_args_passes_ffmpeg_location() {
        let mut p = params();
        assert!(!build_args("u", &p, &DownloadConfig::default())
            .join(" ")
            .contains("--ffmpeg-location"));
        p.ffmpeg_path = Some("C:\\tools\\ffmpeg.exe".into());
        let joined = build_args("u", &p, &DownloadConfig::default()).join(" ");
        assert!(
            joined.contains("--ffmpeg-location C:\\tools\\ffmpeg.exe"),
            "{}",
            joined
        );
    }

    #[test]
    fn file_newness_sees_fresh_files_only() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.mp4");
        std::fs::write(&old, b"x").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let since = file_newness(&old).unwrap() + std::time::Duration::from_millis(1);
        let new = dir.path().join("new.mp4");
        std::fs::write(&new, b"x").unwrap();
        // 取消清理只认"本次启动之后"的文件，既有文件不得被判为本次产物
        assert!(file_newness(&new).unwrap() >= since);
        assert!(file_newness(&old).unwrap() < since);
    }

    #[test]
    fn cancellable_copy_preserves_source_and_honors_flag() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.bin");
        let dst = dir.path().join("dst.bin");
        std::fs::write(&src, vec![7u8; 2048]).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        assert_eq!(copy_cancellable(&src, &dst, &cancel).unwrap(), 2048);
        assert_eq!(std::fs::read(&dst).unwrap(), vec![7u8; 2048]);
        cancel.store(true, Ordering::Relaxed);
        assert!(matches!(
            copy_cancellable(&src, &dst, &cancel),
            Err(CoreError::Cancelled)
        ));
        assert_eq!(std::fs::read(&src).unwrap(), vec![7u8; 2048]);
    }

    #[test]
    fn build_args_selected_format() {
        let mut p = params();
        p.format_id = Some("137".into());
        let args = build_args("u", &p, &DownloadConfig::default());
        let joined = args.join(" ");
        assert!(joined.contains("137+ba/b"));
    }

    #[test]
    fn build_args_selected_progressive_format() {
        let mut p = params();
        p.format_id = Some("18".into());
        p.selected_has_audio = true;
        let args = build_args("u", &p, &DownloadConfig::default());
        assert!(args.join(" ").contains("--format 18 "));
    }

    #[test]
    fn build_args_audio_only() {
        let mut p = params();
        p.audio_only = true;
        p.format_id = Some("140".into());
        let args = build_args("u", &p, &DownloadConfig::default());
        let joined = args.join(" ");
        assert!(joined.contains("-x"));
        assert!(joined.contains("--audio-format mp3"));
        assert!(joined.contains("140/bestaudio/best"));
    }

    #[test]
    fn parse_progress_template_line() {
        // `--progress-template` 实测输出：字段是 yt-dlp 格式化好的字符串（带对齐空格）
        let p = parse_progress_line("@P|downloading| 45.2%|  1.02MiB/s|00:02").unwrap();
        assert!((p.percent - 45.2).abs() < 0.01);
        assert_eq!(p.speed.as_deref(), Some("1.02MiB/s"));
        assert_eq!(p.eta.as_deref(), Some("00:02"));
        assert!(p.file.is_none());

        // 首行：速度/ETA 都是 Unknown → 不给值，百分比照常
        let p = parse_progress_line("@P|downloading|  0.0%|Unknown B/s|Unknown").unwrap();
        assert_eq!(p.percent, 0.0);
        assert!(p.speed.is_none() && p.eta.is_none());

        // ETA 超过 1 小时是 H:MM:SS，原样透传
        let p = parse_progress_line("@P|downloading| 12.3%|  1.23MiB/s|1:23:45").unwrap();
        assert_eq!(p.eta.as_deref(), Some("1:23:45"));

        // finished 行在后处理之前发出，不采信（否则"100% → 失败"）
        assert!(parse_progress_line("@P|finished|100.0%|885.98KiB/s|NA").is_none());
        // 总量未知：百分比是 N/A，解析不出数字就不更新进度
        assert!(parse_progress_line("@P|downloading|  N/A%|Unknown B/s|Unknown").is_none());
    }

    #[test]
    fn parse_progress_destination() {
        let p = parse_progress_line("[download] Destination: D:/videos/测试视频.mp4").unwrap();
        assert_eq!(p.file.as_deref(), Some("D:/videos/测试视频.mp4"));
        assert_eq!(p.percent, 0.0);
    }

    #[test]
    fn parse_progress_ignores_other_lines() {
        assert!(parse_progress_line("[youtube] abc: Downloading webpage").is_none());
        assert!(parse_progress_line("[Merger] Merging formats into \"a.mp4\"").is_none());
        assert!(parse_progress_line("[download] a.mp4 has already been downloaded").is_none());
        assert!(parse_progress_line("").is_none());
    }

    #[test]
    fn read_print_file_keeps_existing_paths_only() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.mp4");
        std::fs::write(&real, b"x").unwrap();
        let list = dir.path().join("print.txt");
        // yt-dlp 在 Windows 下用 os.linesep 追加写入（CRLF），两种换行都要认；
        // 第二行是已删除的文件，第三行是"已下载过"（__real_download=NA）
        std::fs::write(
            &list,
            format!(
                "{}|True\r\n{}|False\n{}|NA\n",
                real.display(),
                dir.path().join("gone.mp4").display(),
                real.display()
            ),
        )
        .unwrap();
        assert_eq!(
            read_print_file(&list),
            vec![(real.clone(), true), (real, false)]
        );
        assert!(read_print_file(&dir.path().join("不存在.txt")).is_empty());
    }

    #[test]
    fn audio_only_codec_follows_container() {
        assert_eq!(
            audio_only_codec_args("mp3", 128),
            vec!["-c:a", "libmp3lame", "-b:a", "128k"]
        );
        assert_eq!(audio_only_codec_args("flac", 128), vec!["-c:a", "flac"]);
        assert_eq!(
            audio_only_codec_args("m4a", 192),
            vec!["-c:a", "aac", "-b:a", "192k"]
        );
    }

    #[test]
    fn is_media_file_detects_exts() {
        assert!(is_media_file(Path::new("a.MP4")));
        assert!(is_media_file(Path::new("a.mkv")));
        assert!(!is_media_file(Path::new("a.jpg")));
        assert!(is_media_file(Path::new("a.mp3")));
        assert!(is_media_file(Path::new("a.m4a")));
        assert!(!is_media_file(Path::new("a.jpg")));
    }

    #[test]
    fn cleanup_task_outputs_respects_task_time_window() {
        // R3 回归：`.part` 分片与正式产物一样只删"本任务时间窗内新写的"。
        // 输出目录里可能有浏览器/其它工具留下的同名 `.part`（并非本任务产物），
        // 按名前缀一概删除会误伤；更早启动的并发任务的分片同样受时间窗保护
        // （file_newness 在 Windows 上取创建时间，语义 = "本任务开始后建的"）。
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("video.mp4");
        std::fs::write(&dest, b"x").unwrap();
        let part = dir.path().join("video.mp4.part");
        std::fs::write(&part, b"partial").unwrap();

        // started 取"未来 1 小时"：目录里所有文件都早于它，一律按非本次产物处理
        let started = std::time::SystemTime::now() + Duration::from_secs(3600);
        cleanup_task_outputs(std::slice::from_ref(&dest), started, true);
        assert!(dest.exists(), "早于任务开始的正式产物不应被删除");
        assert!(part.exists(), "早于任务开始的 .part 不应被删除");

        // started 取"过去 1 小时"：目录里的文件都是任务期间新写的，全部清理
        let started = std::time::SystemTime::now() - Duration::from_secs(3600);
        cleanup_task_outputs(std::slice::from_ref(&dest), started, true);
        assert!(!dest.exists(), "本任务的正式产物应被清理");
        assert!(!part.exists(), "本任务时间窗内的 .part 应被清理");
    }
}
