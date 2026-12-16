//! 合并引擎（§3.5 MG）：多视频按序拼接。
//!
//! 双模式（MG-02/03）：
//! - 模式 A 同参直拼：视频编码/分辨率/帧率/音频编码/采样率一致 **且视频流
//!   extradata（SPS/PPS）一致** → concat demuxer 零重编码直拼
//! - 模式 B 异参统一：逐段统一转码（编码器跟随 设置-转码 默认编码器、分辨率
//!   统一为各段最大值、音频 aac 48kHz 立体声）后再 concat 直拼
//!
//! 输出：MP4（默认）/MKV，`+faststart`；任务私有临时目录，结束清理（稳定性需求）。
//! 产物补内嵌封面：拼接只映射主视频与音轨，封面流不会进产物，故收尾时把首个
//! 带封面的源的封面流原样 copy 进去（不重编码）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::exec::{ChildGuard, Tool, ToolResolver};
use crate::model::MediaMeta;
use crate::{CoreError, Result};

/// 合并参数（合并面板内配置，不落 config.json，§3.5 说明）。
#[derive(Debug, Clone)]
pub struct MergeParams {
    pub inputs: Vec<PathBuf>,
    pub out_dir: PathBuf,
    /// 任务私有临时目录根（`<exe 同级>\temp\`，§3.7）——中间产物不得落在输出目录
    pub temp_dir: PathBuf,
    /// 任务私有临时目录名（`temp/<temp_subdir>/`）：由调用方生成并登记到
    /// AppState.merge_tmp，供「清空临时文件」精确豁免进行中的合并
    pub temp_subdir: String,
    /// 输出文件名（可编辑，默认 合并_<时间戳>）
    pub filename: String,
    /// 容器：mp4 | mkv
    pub container: String,
    /// 编码器：auto | libx265 | nvenc | amf（跟随 设置-转码 默认编码器）
    pub encoder_mode: String,
    pub collision_policy: String,
    /// 合并后可选后处理：音量归一化（MG-05，面板开关）
    pub normalize_audio: bool,
    pub max_gain_db: f32,
}

impl MergeParams {
    /// 目标扩展名（容器 → 扩展，与转码共用 `paths::container_extension`，C2）。
    pub fn extension(&self) -> &'static str {
        crate::paths::container_extension(&self.container)
    }
}

/// 同参判定（MG-02）：vcodec/height/fps/acodec/sample_rate **且 extradata（SPS/PPS）**
/// 一致；音频缺失视为一致仅当所有段都无音频。
///
/// extradata **未知即判定不一致**：探测拿不到 SPS/PPS 时无法证明"零重编码直拼安全"，
/// 此时走统一转码（模式 B）比冒险直拼更安全 —— concat demuxer 对 SPS 不一致的输入
/// **不会报错**，只会从第 2 段起花屏（实测确认）。
fn same_parameters(metas: &[MediaMeta]) -> bool {
    if metas.len() < 2 {
        return false;
    }
    let first = &metas[0];
    let v = |m: &MediaMeta| {
        (
            m.vcodec.clone(),
            // 宽度必须参与：同高不同画幅（4:3 与 16:9）直拼会花屏/错位。
            // extradata 对 H.264/HEVC 通常也覆盖尺寸，但不能只依赖它。
            m.width,
            m.height,
            m.fps.map(|f| (f * 100.0).round() as i64),
            m.extradata.clone(),
        )
    };
    let a = |m: &MediaMeta| {
        (
            m.acodec.clone(),
            m.sample_rate,
            // 声道数/音轨数必须参与判定：2.0 与 5.1 混拼、或双音轨段与单音轨段
            // 直拼，concat demuxer 不会报错但产物音轨/声道会错乱，且后续
            // 提取/增益只按主音轨处理，静默丢数据。
            m.audio_channels,
            m.audio_tracks,
        )
    };
    let ref_v = v(first);
    let ref_a = a(first);
    metas
        .iter()
        .all(|m| m.extradata.is_some() && v(m) == ref_v && a(m) == ref_a)
}

/// 各段时长合计（进度换算基准）。
fn total_duration(metas: &[MediaMeta]) -> f64 {
    metas.iter().filter_map(|m| m.duration_secs).sum()
}

/// 模式 B 的统一画布：取各段宽/高的最大值并偶数对齐。
///
/// 只统一高度不够——不同画幅的宽度仍会不同，concat `-c copy` 会把第二段
/// 用第一段的 SPS 解码，产物静默损坏。固定宽高 + pad 保比例才能保证每段
/// 参数一致（实测 720p+1080p 统一到 1920x1080 后可正常解码）。
fn merge_canvas(metas: &[MediaMeta]) -> (u32, u32) {
    let h = metas
        .iter()
        .filter_map(|m| m.height)
        .max()
        .unwrap_or(1080)
        .max(2)
        & !1;
    let fallback_w = (h.saturating_mul(16) / 9).max(2);
    let w = metas
        .iter()
        .filter_map(|m| m.width)
        .max()
        .unwrap_or(fallback_w)
        & !1;
    (w.max(2), h)
}

/// 输出路径（碰撞安全命名，同 TC-11；碰撞处理实现在 `paths::unique_output_path`）。
pub fn output_path(params: &MergeParams) -> Result<PathBuf> {
    let base = crate::transcode::sanitize_filename(&params.filename);
    crate::paths::unique_output_path(
        &params.out_dir,
        &base,
        params.extension(),
        &params.collision_policy,
    )
}

/// 模式 A 直拼参数（纯函数，单测覆盖流映射）。
///
/// 必须显式 `-map`：ffmpeg 自动选流按"视频取分辨率最高、音频取声道最多"，
/// 内嵌封面（attached_pic，也是视频流）常比主视频大，会被当成主视频选走；
/// 多音轨也会被挑走声道最多的那条。显式映射与其它链路同一口径：主视频 + 首条音轨。
fn concat_copy_args(
    list_file: &Path,
    out: &Path,
    container: &str,
    main_idx: Option<u32>,
) -> Vec<String> {
    let main_map = main_idx
        .map(|i| format!("0:{i}?"))
        .unwrap_or_else(|| "0:v:0?".into());
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        list_file.to_string_lossy().into_owned(),
        "-map".into(),
        main_map,
        "-map".into(),
        "0:a:0?".into(),
        "-c".into(),
        "copy".into(),
        "-map_metadata".into(),
        "0".into(),
    ];
    if container == "mp4" {
        args.push("-movflags".into());
        args.push("+faststart".into());
    }
    args.push("-y".into());
    args.push("-progress".into());
    args.push("pipe:1".into());
    args.push("-nostats".into());
    args.push("-loglevel".into());
    args.push("error".into());
    args.push(out.to_string_lossy().into_owned());
    args
}

/// 模式 A：concat demuxer 零重编码直拼。
#[allow(clippy::too_many_arguments)]
fn concat_copy(
    resolver: &ToolResolver,
    list_file: &Path,
    out: &Path,
    container: &str,
    main_idx: Option<u32>,
    cancel: &Arc<AtomicBool>,
    duration: f64,
    on_progress: &mut dyn FnMut(f32),
    on_log: &mut dyn FnMut(String),
) -> Result<()> {
    let args = concat_copy_args(list_file, out, container, main_idx);
    on_log("参数一致，直拼（零重编码）…".into());
    run_piped_progress(resolver, args, out, cancel, duration, on_progress, on_log)
}

/// 模式 B 单段统一转码（H.265 跟随编码器、分辨率统一、音频 aac 48k 立体声）。
///
/// `duration`：本段时长（秒），用于把 ffmpeg `out_time_us` 换算成段内百分比；
/// 调用方（merge_unified）已备好按段时长加权的区间映射，这里必须把时长传下去，
/// 传 0.0 会让 `run_piped_progress` 的进度换算整体跳过、映射成为死代码。
#[allow(clippy::too_many_arguments)]
fn transcode_segment(
    resolver: &ToolResolver,
    input: &Path,
    out: &Path,
    main_idx: Option<u32>,
    has_audio: bool,
    encoder_mode: &str,
    target_w: u32,
    target_h: u32,
    target_fps: Option<f64>,
    duration: f64,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(f32),
    on_log: &mut dyn FnMut(String),
) -> Result<()> {
    // 编码器参数走转码侧共享参数表（P2-7）；auto 落到默认分支即 libx265
    let (enc, mut enc_args) = crate::transcode::explicit_encoder_args(encoder_mode);
    // 段中间产物恒为 mp4，编码器恒为 H.265（libx265 / hevc_nvenc / hevc_amf），
    // 一律打 hvc1 标签（Apple 兼容）。此前只判 libx265，显式 nvenc/amf 时漏标被写成 hev1。
    enc_args.push("-tag:v:0".into());
    enc_args.push("hvc1".into());
    // 画布尺寸取偶（奇数宽高会让 libx265 报 chroma subsampling 错误）。
    // 宽高都必须固定：只统一高度时，不同画幅的宽度仍不同，concat -c copy
    // 会用第一段的 SPS 解第二段，产物静默损坏（实测）。
    let target_w = target_w.max(2) & !1;
    let target_h = target_h.max(2) & !1;
    // 主视频用 ffprobe 的**绝对流索引**映射（§11.1）：yt-dlp 产物的封面流常排在
    // 主视频前，`0:v:0` 会选中 mjpeg 封面，转出来的段就是一张图
    let main_map = main_idx
        .map(|i| format!("0:{i}"))
        .unwrap_or_else(|| "0:v:0".into());
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        // 合并没有手动旋转入口：禁用 autorotate，画面保持编码方向（尺寸与画布一致），
        // 源 display matrix 侧数据由 ffmpeg 原样带到段产物，播放器仍按原方向显示。
        // 注意 `-metadata:s:v rotate=0` 清不掉旋转（mov 封装只认 display matrix），
        // 添加 `-display_rotation 0` 反而会让带旋转标记的源（手机竖拍）横躺。
        "-noautorotate".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
    ];
    if !has_audio {
        args.extend([
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            "anullsrc=channel_layout=stereo:sample_rate=48000".into(),
        ]);
    }
    args.extend([
        "-map".into(),
        main_map,
        "-map".into(),
        (if has_audio { "0:a:0" } else { "1:a:0" }).into(),
        "-vf".into(),
        // 统一画布 + 统一 SAR/像素格式：concat -c copy 的每段必须参数完全一致。
        // 源小于画布时由 pad 补边（默认黑色），避免为了填满画布而拉伸画面。
        format!(
            "scale={target_w}:{target_h}:force_original_aspect_ratio=decrease:force_divisible_by=2,\
             pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2,setsar=1,format=yuv420p"
        ),
        "-c:v:0".into(),
        enc,
    ]);
    args.extend(enc_args);
    if let Some(fps) = target_fps.filter(|f| f.is_finite() && *f > 0.0) {
        // 帧率不统一时同样会导致 SPS/level 不一致；模式 B 显式统一。
        args.push("-r".into());
        args.push(format!("{fps:.6}"));
    }
    args.push("-c:a".into());
    args.push("aac".into());
    args.push("-ar".into());
    args.push("48000".into());
    args.push("-ac".into());
    args.push("2".into());
    if !has_audio {
        args.push("-shortest".into());
    }
    args.push("-map_metadata".into());
    args.push("0".into());
    // 中间段恒为 mp4，且随后会被 concat 直拼成最终产物（最终产物在 concat_copy 里
    // 按容器加 +faststart）。段上加 faststart 只是让中间文件白写一次 moov 重排，故不加。
    args.push("-y".into());
    args.push("-progress".into());
    args.push("pipe:1".into());
    args.push("-nostats".into());
    args.push("-loglevel".into());
    args.push("error".into());
    args.push(out.to_string_lossy().into_owned());

    on_log(format!("统一参数转码：{}", input.display()));
    run_piped_progress(resolver, args, out, cancel, duration, on_progress, on_log)
}

/// 跑一次 ffmpeg 并换算进度；成功后校验 `out` 确实生成（三处调用共用的收尾）。
fn run_piped_progress(
    resolver: &ToolResolver,
    args: Vec<String>,
    out: &Path,
    cancel: &Arc<AtomicBool>,
    duration: f64,
    on_progress: &mut dyn FnMut(f32),
    on_log: &mut dyn FnMut(String),
) -> Result<()> {
    use std::process::Stdio;
    // 合并链路的所有 ffmpeg 执行（段转码/拼接/归一化）都走这里：命令行统一入日志
    on_log(crate::exec::display_command("ffmpeg", &args));
    let mut cmd = resolver.command(Tool::Ffmpeg)?;
    cmd.args(&args);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut guard = ChildGuard::spawn(&mut cmd)?;
    // 用 exec::stream_lines 统一处理管道：它在独立线程排空 stderr（否则 ffmpeg
    // 报错写满管道缓冲区后不再产出 stdout，父进程也跟着阻塞），并用
    // read_until + decode_text 逐行解码（`lines()` 遇非 UTF-8 会中断整条读取）。
    let outcome = crate::exec::stream_lines(&mut guard, cancel, None, |line| {
        if let Some(pct) = crate::transcode::progress_percent(line, duration, 99.0) {
            on_progress(pct);
        }
    })?;
    if outcome.killed || cancel.load(Ordering::Relaxed) {
        return Err(CoreError::Cancelled);
    }
    if !outcome.status.success() {
        // 错误原文随 Err 返回，由收尾统一落日志；这里再写一遍会让条目日志重复
        let err = if outcome.stderr.trim().is_empty() {
            "（无错误输出）".to_string()
        } else {
            outcome.stderr.trim().to_string()
        };
        return Err(CoreError::ProcessFailed {
            program: "ffmpeg".into(),
            code: outcome.status.code(),
            stderr: err,
        });
    }
    if !out.exists() {
        return Err(CoreError::Message("ffmpeg 结束但未生成输出文件".into()));
    }
    Ok(())
}

/// 合并主体：参数一致走模式 A 直拼，直拼失败（非取消）自动回落模式 B；
/// 参数不一致直接走模式 B。
#[allow(clippy::too_many_arguments)]
fn run_merge_inner(
    resolver: &ToolResolver,
    params: &MergeParams,
    metas: &[MediaMeta],
    tmp: &Path,
    out: &Path,
    same: bool,
    total: f64,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(f32),
    on_log: &mut dyn FnMut(String),
) -> Result<()> {
    if same {
        let list = tmp.join("list.txt");
        write_concat_list(&list, &params.inputs)?;
        // 先把结果落到局部变量再 match：避免在 match 的 scrutinee 里同时借用
        // on_progress / on_log（后续 arm 里还要再用它们，重借用语义容易踩坑）
        let direct = concat_copy(
            resolver,
            &list,
            out,
            &params.container,
            // concat demuxer 的流布局取自首文件：按首段探测到的主视频绝对索引映射
            metas.first().and_then(|m| m.video_stream_index),
            cancel,
            total,
            on_progress,
            on_log,
        );
        match direct {
            Ok(()) => return Ok(()),
            // 取消不是"失败"，绝不能回落重试：用户已经不想做了
            Err(CoreError::Cancelled) => return Err(CoreError::Cancelled),
            Err(e) => {
                // 参数一致只是直拼的**必要**条件：容器、时间基、编码标签仍可能让
                // `-c copy` 失败（MKV 源写 MP4、时间基差异过大等）。此时自动降级到
                // 模式 B（统一转码后拼接），而不是把整次合并判死 —— 与转码的
                // 层级回落（GpuQsv → HybridQsv → Software）同一思路。
                on_log(format!("直拼失败（{e}），自动改为统一参数转码后拼接…"));
            }
        }
    }
    merge_unified(
        resolver,
        params,
        metas,
        tmp,
        out,
        total,
        cancel,
        on_progress,
        on_log,
    )
}

/// 模式 B：逐段统一转码（分辨率统一为各段最大值）后 concat 直拼。
#[allow(clippy::too_many_arguments)]
fn merge_unified(
    resolver: &ToolResolver,
    params: &MergeParams,
    metas: &[MediaMeta],
    tmp: &Path,
    out: &Path,
    seg_total: f64,
    cancel: &Arc<AtomicBool>,
    on_progress: &mut dyn FnMut(f32),
    on_log: &mut dyn FnMut(String),
) -> Result<()> {
    // 统一画布 + 统一帧率：concat -c copy 要求各段的分辨率/SAR/像素格式/SPS 一致。
    let (target_w, target_h) = merge_canvas(metas);
    let target_fps = metas.iter().filter_map(|m| m.fps).reduce(f64::max);
    on_log(format!(
        "统一画布：{target_w}×{target_h}{}",
        target_fps
            .map(|f| format!("，{f:.2}fps"))
            .unwrap_or_default()
    ));
    // 多音轨提示：直拼与统一转码都固定只保留首条音轨（`-map 0:a:0?`），
    // 与下载后处理 / 转码链路同属"静默丢数据"场景——那两处都有日志，这里不能漏。
    let multi_track = metas
        .iter()
        .filter(|m| m.audio_tracks.unwrap_or(0) > 1)
        .count();
    if multi_track > 0 {
        on_log(format!(
            "合并只保留各段主音轨：{multi_track}/{} 段源含多音轨（其余音轨不进入产物）",
            metas.len()
        ));
    }
    let segs: Vec<PathBuf> = (0..params.inputs.len())
        .map(|i| tmp.join(format!("seg_{:02}.mp4", i)))
        .collect();
    // 段进度映射到 0~85%：有总时长按各段时长加权，否则按段数均分
    let n = params.inputs.len() as f64;
    let mut base = 0.0f32;
    for (i, (p, seg)) in params.inputs.iter().zip(&segs).enumerate() {
        let d = metas[i].duration_secs.unwrap_or(0.0);
        let weight = if seg_total > 0.0 { d / seg_total } else { 1.0 / n };
        let span = ((weight * 85.0) as f32).max(0.5);
        let mut prog = |pct: f32| on_progress(base + pct * 0.01 * span);
        transcode_segment(
            resolver,
            p,
            seg,
            metas[i].video_stream_index,
            metas[i].audio_tracks.unwrap_or(0) > 0,
            &params.encoder_mode,
            target_w,
            target_h,
            target_fps,
            d,
            cancel,
            &mut prog,
            on_log,
        )?;
        base += (weight * 85.0) as f32;
    }
    let list = tmp.join("list.txt");
    write_concat_list(&list, &segs)?;
    let mut prog = |pct: f32| on_progress(85.0 + pct * 0.01 * 15.0);
    // 段产物布局固定：绝对索引 0 = 主视频、1 = 主音轨
    concat_copy(
        resolver,
        &list,
        out,
        &params.container,
        Some(0),
        cancel,
        seg_total,
        &mut prog,
        on_log,
    )
}

/// 合并清理守卫：函数返回（含取消/失败/panic）时清理任务临时目录与 0 字节占位产物。
///
/// 正常路径也依赖它：各分支不再手写 remove，避免"守卫 + 显式清理"两份逻辑漂移。
/// 成功时置 `keep_out = true` 保留产物（临时目录仍在 Drop 时清理）。
struct MergeCleanupGuard {
    tmp: PathBuf,
    out: Option<PathBuf>,
    keep_out: bool,
}

impl Drop for MergeCleanupGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.tmp);
        if !self.keep_out {
            if let Some(o) = &self.out {
                let _ = std::fs::remove_file(o);
            }
        }
    }
}

/// 执行合并，返回输出路径；取消清理临时目录与输出残留（UL-06 适用合并）。
pub fn run_merge(
    resolver: &ToolResolver,
    params: &MergeParams,
    cancel: &Arc<AtomicBool>,
    mut on_progress: impl FnMut(f32),
    mut on_log: impl FnMut(String),
) -> Result<PathBuf> {
    if params.inputs.len() < 2 {
        return Err(CoreError::Io(std::io::Error::other(
            "合并至少需要 2 个输入",
        )));
    }

    // 1) 探测全部输入
    let mut metas = Vec::with_capacity(params.inputs.len());
    on_log("探测输入参数…".into());
    for p in &params.inputs {
        let m = crate::download::probe_output(resolver, p, &mut on_log)?;
        metas.push(m);
    }
    let total = total_duration(&metas);
    // 多音轨提示：直拼与统一转码都固定只保留首条音轨（`-map 0:a:0?`），
    // 与下载后处理 / 转码链路同属"静默丢数据"场景——那两处都有日志，这里不能漏。
    let multi_track = metas
        .iter()
        .filter(|m| m.audio_tracks.unwrap_or(0) > 1)
        .count();
    if multi_track > 0 {
        on_log(format!(
            "合并只保留各段主音轨：{multi_track}/{} 段源含多音轨（其余音轨不进入产物）",
            metas.len()
        ));
    }
    let same = same_parameters(&metas);
    if !same {
        on_log("输入参数不一致（编码/分辨率/帧率/音频/采样率），按统一模式处理".into());
    }

    // 2) 任务私有临时目录（§3.7：中间产物一律在 <exe 同级>\temp\，不污染输出目录）。
    // 目录名由调用方给定（MergeParams.temp_subdir）并登记在 AppState.merge_tmp：
    // 「清空临时文件」据此精确豁免，而不是"有任务在跑就跳过所有 merge_*"
    let tmp = params.temp_dir.join(&params.temp_subdir);
    std::fs::create_dir_all(&tmp)?;
    // RAII 兜底：所有返回路径（成功/取消/失败/panic）都由本守卫清理临时目录与
    // 0 字节占位产物，不会在用户输出目录留下"空产物"、也不在 temp/ 残留中间文件。
    let mut guard = MergeCleanupGuard {
        tmp: tmp.clone(),
        out: None,
        keep_out: false,
    };
    // 输出名放在最后抢占：output_path 内部 create_new 占位，提前占位会让
    // "探测失败"这类早退路径在用户输出目录留下 0 字节垃圾文件
    let out = output_path(params)?;
    guard.out = Some(out.clone());
    if params.normalize_audio {
        on_log("合并完成后做音量归一化…".into());
    }
    let result = run_merge_inner(
        resolver,
        params,
        &metas,
        &tmp,
        &out,
        same,
        total,
        cancel,
        &mut on_progress,
        &mut on_log,
    )
    .map(|()| out.clone());

    match result {
        Ok(mut o) => {
            // 音量归一化的中间产物也落任务私有临时目录（§3.7：中间产物不进输出
            // 目录、也不散落 temp/ 根），随 tmp 一并清理
            if params.normalize_audio {
                match post_normalize(
                    resolver,
                    &o,
                    params.max_gain_db,
                    &params.container,
                    &tmp,
                    cancel,
                    &mut on_log,
                ) {
                    Ok(n) => o = n,
                    Err(CoreError::Cancelled) => {
                        on_log("音量归一化已取消，清理输出".into());
                        return Err(CoreError::Cancelled);
                    }
                    Err(e) => {
                        on_log(format!("音量归一化失败，保留合并产物：{}", e));
                    }
                }
            }
            // 补内嵌封面：直拼与统一转码都只映射主视频/音轨，封面流不会进产物。
            // 取首个带封面的源原样 copy；坏封面（尺寸无效）跳过，失败只记日志、保留产物。
            if let Some((src, ci)) = params
                .inputs
                .iter()
                .zip(&metas)
                .find_map(|(p, m)| m.cover_stream_index.map(|ci| (p, ci)))
            {
                if crate::probe::cover_stream_usable(resolver, src, ci) {
                    match attach_cover(
                        resolver,
                        &o,
                        src,
                        ci,
                        &params.container,
                        &tmp,
                        cancel,
                        &mut on_log,
                    ) {
                        Ok(n) => o = n,
                        Err(CoreError::Cancelled) => {
                            on_log("补封面已取消，清理输出".into());
                            return Err(CoreError::Cancelled);
                        }
                        Err(e) => on_log(format!("补内嵌封面失败，保留合并产物：{e}")),
                    }
                } else {
                    on_log("源内嵌封面不可用（尺寸无效），产物不带封面".into());
                }
            }
            guard.keep_out = true;
            on_log(format!("合并完成：{}", o.display()));
            Ok(o)
        }
        Err(CoreError::Cancelled) => {
            on_log("合并已取消，清理临时目录与输出残留".into());
            Err(CoreError::Cancelled)
        }
        Err(e) => {
            // 错误原文由调用方收尾统一落日志，这里只交代清理结果
            on_log("合并失败，已清理临时目录与半成品".into());
            Err(e)
        }
    }
}

/// 合并产物音量归一化（MG-05）：probe 音量 → 增益至峰值 0dBFS（不超过上限），
/// 视频流 copy、音频重编码 aac；中间文件写在**任务私有临时目录**（调用方传入），
/// 成功后原子替换，崩溃残留随任务目录清理（不再散落 temp/ 根）。
fn post_normalize(
    resolver: &ToolResolver,
    input: &Path,
    max_gain_db: f32,
    container: &str,
    task_tmp: &Path,
    cancel: &Arc<AtomicBool>,
    on_log: &mut dyn FnMut(String),
) -> Result<PathBuf> {
    let meta = crate::download::probe_output(resolver, input, &mut *on_log)?;
    let Some(gain) = meta.audio_gain_db(true, max_gain_db) else {
        return Ok(input.to_path_buf());
    };
    let ext = input.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    std::fs::create_dir_all(task_tmp)?;
    let tmp = task_tmp.join(format!("norm_{}.{}", uuid::Uuid::new_v4(), ext));
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-map".into(),
        "0".into(),
        "-c:v".into(),
        "copy".into(),
        "-c:a".into(),
        "aac".into(),
        "-af".into(),
        format!("volume={:.2}dB", gain),
    ];
    // `-movflags` 只对 mp4/mov 系列封装有意义；MKV 下实测被静默忽略（exit 0、无告警），
    // 传了无害，但没必要 —— 这里只在非 mkv 时附加
    if container != "mkv" {
        args.push("-movflags".into());
        args.push("+faststart".into());
    }
    args.push("-y".into());
    args.push(tmp.to_string_lossy().into_owned());
    on_log(format!("音量归一化：+{:.1}dB", gain));
    run_piped_progress(resolver, args, &tmp, cancel, 0.0, &mut |_| {}, on_log)?;
    // 原子替换：rename 直接覆盖（Windows MOVEFILE_REPLACE_EXISTING），
    // 不再"先删后改名"（中途失败会连合并产物一起丢）
    if let Err(e) = std::fs::rename(&tmp, input) {
        let _ = std::fs::remove_file(&tmp);
        return Err(CoreError::Io(std::io::Error::other(format!(
            "音量归一化产物替换失败：{e}"
        ))));
    }
    Ok(input.to_path_buf())
}

/// 补封面的 ffmpeg 参数（封装方式随容器而定）：
/// - mp4：封面流按**绝对流索引**映射后原样 copy，并显式标回 `attached_pic`
///   （它在输出里是第二条视频流，不标的话播放器会当成第二路视频）。
/// - mkv：matroska 不保留视频流的 attached_pic（实测会落成一条普通视频轨），
///   只能走真附件 `-attach <封面文件>`（调用方已先把封面落成 jpg）。
fn cover_args(
    video: &Path,
    cover_src: &Path,
    cover_idx: u32,
    container: &str,
    cover_file: Option<&Path>,
    out: &Path,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-i".into(),
        video.to_string_lossy().into_owned(),
    ];
    match cover_file {
        Some(f) => args.extend([
            "-map".into(),
            "0".into(),
            "-c".into(),
            "copy".into(),
            "-attach".into(),
            f.to_string_lossy().into_owned(),
            "-metadata:s:t".into(),
            "mimetype=image/jpeg".into(),
            "-metadata:s:t".into(),
            "filename=cover.jpg".into(),
        ]),
        None => args.extend([
            "-i".into(),
            cover_src.to_string_lossy().into_owned(),
            "-map".into(),
            "0".into(),
            "-map".into(),
            format!("1:{cover_idx}"),
            "-c".into(),
            "copy".into(),
            "-disposition:v:1".into(),
            "attached_pic".into(),
        ]),
    }
    // `-movflags` 只对 mp4/mov 系列封装有意义（与 post_normalize 同口径）
    if container != "mkv" {
        args.push("-movflags".into());
        args.push("+faststart".into());
    }
    args.push("-y".into());
    args.push(out.to_string_lossy().into_owned());
    args
}

/// 合并产物补内嵌封面：封面 `-c copy` 原样封装（不重编码）。
/// 中间文件写**任务私有临时目录**，成功后原子替换；失败由调用方决定是否保留产物。
#[allow(clippy::too_many_arguments)]
fn attach_cover(
    resolver: &ToolResolver,
    video: &Path,
    cover_src: &Path,
    cover_idx: u32,
    container: &str,
    task_tmp: &Path,
    cancel: &Arc<AtomicBool>,
    on_log: &mut dyn FnMut(String),
) -> Result<PathBuf> {
    let ext = video.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    std::fs::create_dir_all(task_tmp)?;
    let id = uuid::Uuid::new_v4();
    let tmp = task_tmp.join(format!("cover_{id}.{ext}"));
    // mkv 走真附件：先把源里的封面落成 jpg（与列表缩略图同一份提取逻辑）
    let mut cover_file = None;
    if container == "mkv" {
        let f = task_tmp.join(format!("cover_src_{id}.jpg"));
        let ok = crate::thumbs::extract_cover(
            resolver,
            cover_src,
            &f,
            Some(cover_idx as usize),
            on_log,
        )
        .unwrap_or(false);
        if !ok {
            return Err(CoreError::Message("源封面提取失败，产物不带封面".into()));
        }
        cover_file = Some(f);
    }
    on_log(format!("补内嵌封面（取自 {}）…", cover_src.display()));
    run_piped_progress(
        resolver,
        cover_args(video, cover_src, cover_idx, container, cover_file.as_deref(), &tmp),
        &tmp,
        cancel,
        0.0,
        &mut |_| {},
        on_log,
    )?;
    // 原子替换：rename 直接覆盖（与 post_normalize 同一手法）
    if let Err(e) = std::fs::rename(&tmp, video) {
        let _ = std::fs::remove_file(&tmp);
        return Err(CoreError::Io(std::io::Error::other(format!(
            "封面封装产物替换失败：{e}"
        ))));
    }
    Ok(video.to_path_buf())
}

fn write_concat_list(path: &Path, inputs: &[PathBuf]) -> Result<()> {
    let mut content = String::new();
    for p in inputs {
        let escaped = concat_list_path(p);
        content.push_str(&format!("file '{}'\n", escaped));
    }
    std::fs::write(path, content)?;
    Ok(())
}

/// concat 列表里的路径归一化。
///
/// ffmpeg 的 concat 解析器把 `\` 当作转义符：Windows 路径 `C:\temp\a.mp4`
/// 里的 `\t`/`\a` 会被解释成制表/响铃，实测直接报
/// `Impossible to open '...concat-test?.mp4'`。因此 Windows 下统一写成 `/`。
/// 单引号仍按 concat 文件规范转义。
fn concat_list_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    #[cfg(windows)]
    let s = s.replace('\\', "/");
    #[cfg(not(windows))]
    let s = s.into_owned();
    s.replace('\'', "'\\''")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::AudioVolume;

    fn meta(
        vcodec: &str,
        h: u32,
        fps: f64,
        acodec: &str,
        sr: u32,
        ext: &str,
        dur: f64,
    ) -> MediaMeta {
        MediaMeta {
            vcodec: Some(vcodec.into()),
            height: Some(h),
            fps: Some(fps),
            acodec: Some(acodec.into()),
            sample_rate: Some(sr),
            extradata: Some(ext.into()),
            duration_secs: Some(dur),
            audio_volume: AudioVolume::default(),
            ..Default::default()
        }
    }

    #[test]
    fn same_params_true_when_identical() {
        let ms = vec![
            meta("h264", 1080, 30.0, "aac", 48000, "aabb", 10.0),
            meta("h264", 1080, 30.0, "aac", 48000, "aabb", 20.0),
        ];
        assert!(same_parameters(&ms));
    }

    #[test]
    fn same_params_false_on_extradata_diff() {
        let ms = vec![
            meta("h264", 1080, 30.0, "aac", 48000, "aabb", 10.0),
            meta("h264", 1080, 30.0, "aac", 48000, "ccdd", 20.0),
        ];
        assert!(!same_parameters(&ms));
    }

    #[test]
    fn same_params_false_on_res_diff() {
        let ms = vec![
            meta("h264", 1080, 30.0, "aac", 48000, "aabb", 10.0),
            meta("h264", 720, 30.0, "aac", 48000, "aabb", 20.0),
        ];
        assert!(!same_parameters(&ms));
    }

    #[test]
    fn same_params_false_on_sample_rate_diff() {
        let ms = vec![
            meta("h264", 1080, 30.0, "aac", 48000, "aabb", 10.0),
            meta("h264", 1080, 30.0, "aac", 44100, "aabb", 20.0),
        ];
        assert!(!same_parameters(&ms));
    }

    #[test]
    fn same_params_false_on_width_diff() {
        // 同高不同宽（4:3 vs 16:9）不能直拼，concat 会花屏
        let mut a = meta("h264", 1080, 30.0, "aac", 48000, "aabb", 10.0);
        a.width = Some(1920);
        let mut b = meta("h264", 1080, 30.0, "aac", 48000, "aabb", 20.0);
        b.width = Some(1440);
        assert!(!same_parameters(&[a, b]));
    }

    #[test]
    fn merge_canvas_takes_max_and_even() {
        let mut a = meta("h264", 720, 30.0, "aac", 48000, "aabb", 10.0);
        a.width = Some(1280);
        let mut b = meta("h264", 1080, 30.0, "aac", 48000, "aabb", 20.0);
        b.width = Some(1920);
        assert_eq!(merge_canvas(&[a, b]), (1920, 1080));

        // 竖屏 + 横屏：取最大宽高，输出正方形画布 + pad
        let mut portrait = meta("h264", 1920, 30.0, "aac", 48000, "aabb", 10.0);
        portrait.width = Some(1080);
        let mut landscape = meta("h264", 1080, 30.0, "aac", 48000, "aabb", 10.0);
        landscape.width = Some(1920);
        assert_eq!(merge_canvas(&[portrait, landscape]), (1920, 1920));

        // 奇数尺寸统一收偶
        let mut odd = meta("h264", 719, 30.0, "aac", 48000, "aabb", 10.0);
        odd.width = Some(1279);
        assert_eq!(merge_canvas(&[odd]), (1278, 718));
    }

    #[test]
    fn merge_canvas_falls_back_when_dims_missing() {
        assert_eq!(merge_canvas(&[MediaMeta::default()]), (1920, 1080));
    }

    #[test]
    fn same_params_false_when_extradata_unknown() {
        // 探测拿不到 SPS/PPS 时不能宣称"参数一致"（否则直拼可能花屏且 ffmpeg 不报错），
        // 必须退回统一转码路径
        let mut a = meta("h264", 1080, 30.0, "aac", 48000, "aabb", 10.0);
        a.extradata = None;
        let b = meta("h264", 1080, 30.0, "aac", 48000, "aabb", 20.0);
        assert!(!same_parameters(&[a, b]));
    }

    /// 测试用合并参数（默认 mp4 / auto）。
    fn merge_params_mk(dir: &Path) -> MergeParams {
        MergeParams {
            inputs: vec![],
            out_dir: dir.to_path_buf(),
            temp_dir: dir.join("temp"),
            temp_subdir: "merge_test".into(),
            filename: "合并_x".into(),
            container: "mp4".into(),
            encoder_mode: "auto".into(),
            collision_policy: "auto_inc".into(),
            normalize_audio: false,
            max_gain_db: 24.0,
        }
    }

    #[test]
    fn output_path_auto_inc() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = merge_params_mk(dir.path());
        p.filename = "合并_20260917".into();
        let a = output_path(&p).unwrap();
        std::fs::write(&a, b"x").unwrap();
        let b = output_path(&p).unwrap();
        assert_eq!(b.file_name().unwrap(), "合并_20260917 (1).mp4");
    }

    #[test]
    fn output_path_skip() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = merge_params_mk(dir.path());
        p.filename = "合并_x".into();
        p.container = "mkv".into();
        p.collision_policy = "skip".into();
        let a = output_path(&p).unwrap();
        std::fs::write(&a, b"x").unwrap();
        assert!(output_path(&p).is_err());
    }

    #[test]
    fn cover_args_mp4_maps_stream_and_marks_attached_pic() {
        let a = cover_args(
            Path::new("merged.mp4"),
            Path::new("src.mp4"),
            2,
            "mp4",
            None,
            Path::new("out.mp4"),
        );
        let joined = a.join(" ");
        // 产物全流 copy + 封面按绝对索引映射，并标回 attached_pic
        assert!(joined.contains("-map 0 -map 1:2"), "{joined}");
        assert!(joined.contains("-c copy"), "{joined}");
        assert!(joined.contains("-disposition:v:1 attached_pic"), "{joined}");
        assert!(joined.contains("-movflags +faststart"), "{joined}");
    }

    #[test]
    fn cover_args_mkv_uses_real_attachment() {
        let a = cover_args(
            Path::new("m.mkv"),
            Path::new("s.mkv"),
            2,
            "mkv",
            Some(Path::new("cover.jpg")),
            Path::new("o.mkv"),
        );
        let joined = a.join(" ");
        // mkv：真附件，不映射封面流、不加 faststart
        assert!(joined.contains("-attach cover.jpg"), "{joined}");
        assert!(joined.contains("-metadata:s:t mimetype=image/jpeg"), "{joined}");
        assert!(!joined.contains("-map 1:"), "{joined}");
        assert!(!joined.contains("faststart"), "{joined}");
    }

    #[test]
    fn concat_copy_args_explicitly_maps_main_video_and_first_audio() {
        let a = concat_copy_args(Path::new("list.txt"), Path::new("out.mp4"), "mp4", Some(2));
        let j = a.join(" ");
        assert!(j.contains("-map 0:2? -map 0:a:0? -c copy"), "{j}");
        assert!(j.contains("-movflags +faststart"), "{j}");
        // 未知主视频索引时兜底首条视频流；仍只映射首条音轨
        let b = concat_copy_args(Path::new("l.txt"), Path::new("o.mkv"), "mkv", None);
        let jb = b.join(" ");
        assert!(jb.contains("-map 0:v:0? -map 0:a:0?"), "{jb}");
        assert!(!jb.contains("faststart"), "{jb}");
    }

    #[test]
    fn concat_list_escapes_quote() {
        let dir = tempfile::tempdir().unwrap();
        let list = dir.path().join("list.txt");
        write_concat_list(&list, &[PathBuf::from("a'b.mp4")]).unwrap();
        let s = std::fs::read_to_string(&list).unwrap();
        assert_eq!(s, "file 'a'\\''b.mp4'\n");
    }

    #[cfg(windows)]
    #[test]
    fn concat_list_uses_forward_slashes_on_windows() {
        // ffmpeg concat 解析器把反斜杠当转义符：\t / \a 会让列表直接打不开。
        assert_eq!(
            concat_list_path(Path::new(r"C:\temp\a.mp4")),
            "C:/temp/a.mp4"
        );
        assert_eq!(
            concat_list_path(Path::new(r"C:\temp\a'b.mp4")),
            "C:/temp/a'\\''b.mp4"
        );
    }
}
