//! 工具链托管下载/更新与依赖自检（设置-依赖页）：下载计划、进度上报、版本/指纹比对。

use super::{ensure_main_window, CmdResult};
use crate::state::AppState;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};
use ytdlp_core::exec::{ToolResolver, ToolSource};
use ytdlp_core::log;
use ytdlp_core::tool_download::{
    installed_matches, InstallTarget, InstalledIndex, ToolDownloader, ToolKind, ToolProgress,
};
use ytdlp_core::transcode;

/// 硬件编码器探测（TC-16）：QSV/NVENC/AMF 可用性，供设置页标注。
/// 探测要起 ffmpeg 子进程（秒级），用 `spawn_blocking` 避免占住 async worker（A6）。
#[tauri::command]
pub async fn probe_hw_encoders(
    app: AppHandle,
    win: tauri::WebviewWindow,
) -> CmdResult<serde_json::Value> {
    ensure_main_window(&win)?;
    let state = app.state::<AppState>();
    let resolver = state.resolver();
    tauri::async_runtime::spawn_blocking(move || {
        transcode::detect_hw_encoders(&resolver)
            .map_err(|e| format!("探测编码器失败：{}", e))
            .map(|hw| serde_json::json!({ "qsv": hw.qsv, "nvenc": hw.nvenc, "amf": hw.amf }))
    })
    .await
    .map_err(|e| format!("探测编码器任务异常：{e}"))?
}

/// 依赖页「下载」结果。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolInstallResult {
    /// 该工具当前生效的路径（「下载」成功后前端写回设置输入框）
    pub path: String,
    /// 安装后（或当前）的版本号；工具不报版本时为 None
    pub version: Option<String>,
    /// 给用户看的一句话结论
    pub message: String,
    /// 同包工具（ffmpeg ↔ ffprobe）一并安装后的生效路径：前端同样写回设置
    pub mate: Option<ToolMateResult>,
}

/// 同包工具的安装结果（只带前端要写回设置的那一项）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolMateResult {
    /// 配置键（`ffmpeg_path` / `ffprobe_path`）
    pub tool: String,
    pub path: String,
}

/// 依赖页「检查」结果：只读，不下载、不改设置。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolCheckResult {
    /// dependencies.* 配置键（与前端 data-tool 同名）
    pub tool: String,
    /// 显示名（yt-dlp / ffmpeg / …）
    pub name: String,
    /// 当前生效路径；未找到为 None
    pub path: Option<String>,
    /// 当前这一份的来源：设置路径 / tools\ / 系统 PATH
    pub source: Option<String>,
    pub local_version: Option<String>,
    /// 远端最新版本；查询失败（网络）为 None
    pub latest_version: Option<String>,
    /// None = 远端不可查，无法判断
    pub has_update: Option<bool>,
    /// 给用户看的一句话结论
    pub message: String,
}

/// 「下载」的执行计划。
enum InstallPlan {
    /// 不需要下载，直接把结论返回前端
    Done(ToolInstallResult),
    /// 需要下载并安装到这些路径（主工具在前，同包伙伴在后）
    Download(Vec<InstallTarget>),
}

/// 依赖页"链接"弹窗展示的地址（觉得下载慢时用户可手动下载）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolUrlInfo {
    /// dependencies.* 配置键（与前端 data-tool 同名）
    pub tool: String,
    /// 显示名（yt-dlp / ffmpeg / …）
    pub name: String,
    /// 程序「下载/更新」实际使用的包地址
    pub download_url: String,
    /// 构建/发布页（人工查版本、手动下载的入口）
    pub check_url: String,
}

/// 四个工具的下载/版本检查地址（纯常量，无网络请求）。
#[tauri::command]
pub fn tool_urls(win: tauri::WebviewWindow) -> CmdResult<Vec<ToolUrlInfo>> {
    ensure_main_window(&win)?;
    let keys = ["yt_dlp_path", "ffmpeg_path", "ffprobe_path", "deno_path"];
    let mut out = Vec::with_capacity(keys.len());
    for key in keys {
        let kind =
            ToolKind::from_config_key(key).ok_or_else(|| format!("内部错误：未知工具键 {key}"))?;
        out.push(ToolUrlInfo {
            tool: key.to_string(),
            name: kind.tool().name().to_string(),
            download_url: kind.url().to_string(),
            check_url: kind.check_page_url().to_string(),
        });
    }
    Ok(out)
}

/// 依赖页「检查」：查当前生效的那一份（路径/来源/版本）与远端最新版本，
/// **只读**——不下载、不写配置。远端查不到（网络）时把原因写进 message。
#[tauri::command]
pub async fn check_tool(
    app: AppHandle,
    win: tauri::WebviewWindow,
    tool: String,
) -> CmdResult<ToolCheckResult> {
    ensure_main_window(&win)?;
    let kind = ToolKind::from_config_key(&tool).ok_or_else(|| format!("未知工具键：{tool}"))?;
    let state = app.state::<AppState>();
    let resolver = state.resolver();
    let tools_dir = state.paths.tools_dir();
    let temp_dir = state.paths.temp_dir().join("tool_dl");
    // 查版本要起 curl（秒级），放阻塞线程，别占 async worker（A6）
    tauri::async_runtime::spawn_blocking(move || {
        let dl = ToolDownloader::new(tools_dir, temp_dir);
        let name = kind.tool().name().to_string();
        let resolved = resolver.resolve_with_source(kind.tool()).ok();
        let (path, source_label, local_version) = match &resolved {
            Some((p, src)) => (
                Some(p.to_string_lossy().into_owned()),
                Some(
                    match src {
                        ToolSource::Configured => "设置路径",
                        ToolSource::Managed => "tools\\",
                        ToolSource::Path => "系统 PATH",
                    }
                    .to_string(),
                ),
                ytdlp_core::exec::tool_version_at(kind.tool(), p, resolver.tmp_dir()),
            ),
            None => (None, None, None),
        };
        let (latest_version, latest_err) = match dl.latest_version_result(kind) {
            Ok(v) => (Some(v), None),
            Err(e) => (None, Some(e)),
        };
        let has_update = latest_version
            .as_ref()
            .map(|remote| match &local_version {
                Some(l) => !ytdlp_core::exec::versions_equal(l, remote),
                None => true,
            });
        let local_desc = match (&local_version, &source_label) {
            (Some(v), Some(s)) => format!("当前 {v}（{s}）"),
            (None, Some(s)) => format!("版本未知（{s}）"),
            _ => "未找到（设置路径 / tools\\ / 系统 PATH 均未命中）".to_string(),
        };
        let mut message = format!("{name}：{local_desc}");
        match (&latest_version, has_update) {
            (Some(remote), Some(true)) => {
                if source_label.as_deref() == Some("系统 PATH") {
                    message.push_str(&format!(
                        "；远端最新 {remote}。点「下载」会装一份到 tools\\ 并改用它（不动系统 PATH 里的那份）"
                    ));
                } else if path.is_none() {
                    message.push_str(&format!("；远端最新 {remote}。点「下载」安装到 tools\\"));
                } else {
                    message.push_str(&format!("；远端最新 {remote}。点「下载」更新当前这一份"));
                }
            }
            (Some(_), _) => message.push_str("；已是最新"),
            _ => {
                if let Some(e) = latest_err {
                    message.push_str(&format!("；远端版本查询失败：{e}"));
                }
            }
        }
        Ok(ToolCheckResult {
            tool,
            name,
            path,
            source: source_label,
            local_version,
            latest_version,
            has_update,
            message,
        })
    })
    .await
    .map_err(|e| format!("检查任务异常：{e}"))?
}

/// 依赖页「下载」：安装到 `tools\`，或就地更新当前生效的那一份
/// （设置里填的路径 / `tools\` 托管副本；当前用系统 PATH 的则装一份托管副本）。
/// 下载前先比对版本，已是最新就直接返回，不重复下载。
#[tauri::command]
pub async fn download_tool(
    app: AppHandle,
    state: State<'_, AppState>,
    win: tauri::WebviewWindow,
    tool: String,
) -> CmdResult<ToolInstallResult> {
    ensure_main_window(&win)?;
    let kind = ToolKind::from_config_key(&tool).ok_or_else(|| format!("未知工具键：{tool}"))?;
    let tools_dir = state.paths.tools_dir();
    // 注册取消标志（前端点"取消"置 true）。同一工具不允许并发下载：
    // 用 try_register_cancel **原子**"判定并占用"——已存在即返回 None，
    // 避免 is_some()+register 之间两次并发调用都拿到同一 flag 各下载一份。
    // 同包工具共用一个取消键：ffmpeg 与 ffprobe 是同一个安装包，不能同时下两份
    let cancel_key = format!("tool-dl-{}", kind.bundle_key());
    let flag = state.try_register_cancel(&cancel_key).ok_or_else(|| {
        if kind.bundle_mate().is_some() {
            "ffmpeg / ffprobe 正在下载中（同属一个安装包，不能同时下载两份）".to_string()
        } else {
            "该工具正在下载中".to_string()
        }
    })?;
    let dl = ToolDownloader::new(tools_dir.clone(), state.paths.temp_dir().join("tool_dl"));
    let ctx = ToolInstallCtx {
        app: &app,
        state: state.inner(),
        dl: &dl,
        tools_dir: tools_dir.as_path(),
        key: tool.as_str(),
    };

    let outcome = run_tool_install(&ctx, kind, &flag).await;
    // 无论成功/失败/取消（含"已是最新"这类早退）都清理取消标志，
    // 否则注册表条目泄漏，之后每次点按钮都报"该工具正在下载中"
    state.cancels.lock().remove(&cancel_key);
    outcome
}

/// 「下载 / 更新」共用的调用上下文（免得把同一批参数串成一长排）。
struct ToolInstallCtx<'a> {
    app: &'a AppHandle,
    state: &'a AppState,
    dl: &'a ToolDownloader,
    tools_dir: &'a Path,
    /// 配置键名（`yt_dlp_path` 等）：进度事件与安装指纹都用它作标识
    key: &'a str,
}

async fn run_tool_install(
    ctx: &ToolInstallCtx<'_>,
    kind: ToolKind,
    cancel: &Arc<AtomicBool>,
) -> CmdResult<ToolInstallResult> {
    let app = ctx.app.clone();
    let dl = ctx.dl.clone().with_cancel(Some(cancel.clone()));
    let resolver = ctx.state.resolver();
    let tools_dir = ctx.tools_dir.to_path_buf();
    let key = ctx.key.to_string();
    // 「下载」全流程都在阻塞线程里：查最新版本、查远端指纹是 curl 网络往返
    // （秒级），下载与解压是分钟级 IO。放在 async 执行器上会占住 worker
    // （执行器线程数 ≈ CPU 核数），把其它异步命令一起拖慢。
    tauri::async_runtime::spawn_blocking(move || {
        install_blocking(&app, &dl, &resolver, kind, &tools_dir, &key)
    })
    .await
    .map_err(|e| format!("下载任务异常：{e}"))?
}

/// 「下载」的阻塞执行体（在阻塞线程里调用）。
fn install_blocking(
    app: &AppHandle,
    dl: &ToolDownloader,
    resolver: &ToolResolver,
    kind: ToolKind,
    tools_dir: &Path,
    key: &str,
) -> CmdResult<ToolInstallResult> {
    let targets = match plan_download(dl, resolver, kind, tools_dir, key)? {
        InstallPlan::Done(done) => return Ok(done),
        InstallPlan::Download(targets) => targets,
    };
    // 动词用"已更新/已安装"取决于下载前目标是否已存在，必须在激活前取
    let existed: Vec<bool> = targets.iter().map(|t| t.dest.is_file()).collect();
    let tool_key = key.to_string();
    let mut prog = |p: ToolProgress| {
        let _ = app.emit(
            "tool:progress",
            serde_json::json!({
                "tool": tool_key,
                "phase": p.phase,
                "percent": p.percent,
                "downloaded": p.downloaded,
                "speed": p.speed_bps,
            }),
        );
    };
    let done = dl.download(&targets, &mut prog)?;

    // 逐个收尾：读版本、记指纹。ffmpeg/ffprobe 没有远端指纹可记，
    // "有没有新版本"由 release-version 文本比对保证。
    let mut parts = Vec::with_capacity(done.len());
    let mut primary_version = None;
    let mut mate = None;
    for (i, ((t, d), existed)) in targets.iter().zip(&done).zip(existed).enumerate() {
        let version = ytdlp_core::exec::tool_version_at(t.kind.tool(), &d.path, resolver.tmp_dir());
        if let Some(sha) = &d.remote_sha256 {
            // load + record + save 走原子方法：两个工具并发"下载"时，
            // 后写入者不会用陈旧索引把先写入者的指纹抹掉。
            if let Err(e) =
                InstalledIndex::record_install(tools_dir, t.kind.config_key(), &d.path, sha)
            {
                log::warn(format!("安装指纹写入失败（只影响下次「下载」的判断）：{e}"));
            }
        }
        let name = t.kind.tool().name();
        let vs = version
            .as_deref()
            .map(|v| format!("（{v}）"))
            .unwrap_or_default();
        let verb = if existed { "已更新到" } else { "已安装到" };
        parts.push(format!("{name}{vs}{verb} {}", d.path.display()));
        if i == 0 {
            primary_version = version;
        } else {
            mate = Some(ToolMateResult {
                tool: t.kind.config_key().to_string(),
                path: d.path.to_string_lossy().into_owned(),
            });
        }
    }
    Ok(ToolInstallResult {
        path: done[0].path.to_string_lossy().into_owned(),
        version: primary_version,
        message: parts.join("；"),
        mate,
    })
}

/// 目标选择：设置里填的路径 / `tools\` 托管副本 → 就地更新；
/// 当前用的是系统 PATH 或根本没找到 → 装到 `tools\`（不越界改系统安装）。
fn install_target(dl: &ToolDownloader, resolver: &ToolResolver, kind: ToolKind) -> PathBuf {
    match resolver.resolve_with_source(kind.tool()) {
        Ok((p, ToolSource::Configured)) | Ok((p, ToolSource::Managed)) => p,
        _ => dl.target_path(kind),
    }
}

/// 当前这一份是否已是最新：是则返回本地版本号（拿不到版本号时为空串）。
/// 有版本号的（yt-dlp / deno / ffmpeg 系）比版本号；拿不到版本号的比远端产物指纹。
fn current_version(
    dl: &ToolDownloader,
    resolver: &ToolResolver,
    kind: ToolKind,
    tools_dir: &Path,
    key: &str,
    target: &Path,
) -> Option<String> {
    if !target.is_file() {
        return None;
    }
    let local = ytdlp_core::exec::tool_version_at(kind.tool(), target, resolver.tmp_dir());
    let unchanged = match (&local, dl.latest_version(kind)) {
        (Some(l), Some(remote)) => ytdlp_core::exec::versions_equal(l, &remote),
        _ => {
            let remote = dl.remote_sha(kind);
            let index = InstalledIndex::load(tools_dir);
            installed_matches(index.get(key), target, remote.as_deref())
        }
    };
    unchanged.then(|| local.unwrap_or_default())
}

/// 「下载」的前置判断（联网的只有"查版本号"或"查产物指纹"一步）。
///
/// ffmpeg 与 ffprobe 出自同一个包：任一需要更新都整包重下，两个一起装；
/// 主工具已是最新但伙伴缺失/落后时同样要下（上次可能只装成了一个）。
fn plan_download(
    dl: &ToolDownloader,
    resolver: &ToolResolver,
    kind: ToolKind,
    tools_dir: &Path,
    key: &str,
) -> CmdResult<InstallPlan> {
    let name = kind.tool().name();
    let target = install_target(dl, resolver, kind);
    if let Some(version) = current_version(dl, resolver, kind, tools_dir, key, &target) {
        let mate_stale = kind.bundle_mate().is_some_and(|m| {
            let mate_target = install_target(dl, resolver, m);
            current_version(dl, resolver, m, tools_dir, m.config_key(), &mate_target).is_none()
        });
        if !mate_stale {
            let vs = if version.is_empty() {
                String::new()
            } else {
                format!("（{version}）")
            };
            return Ok(InstallPlan::Done(ToolInstallResult {
                path: target.to_string_lossy().into_owned(),
                version: if version.is_empty() { None } else { Some(version) },
                message: format!("{name}{vs}已是最新，无需下载"),
                mate: None,
            }));
        }
    }
    let mut targets = vec![InstallTarget { kind, dest: target }];
    if let Some(m) = kind.bundle_mate() {
        targets.push(InstallTarget {
            kind: m,
            dest: install_target(dl, resolver, m),
        });
    }
    Ok(InstallPlan::Download(targets))
}

/// 取消进行中的工具下载（前端点"取消"按钮）。
#[tauri::command]
pub fn cancel_tool_download(
    win: tauri::WebviewWindow,
    state: State<'_, AppState>,
    tool: String,
) -> CmdResult<()> {
    ensure_main_window(&win)?;
    let kind = ToolKind::from_config_key(&tool).ok_or_else(|| format!("未知工具键：{tool}"))?;
    // 与 download_tool 同一个键（同包工具共用）
    let key = format!("tool-dl-{}", kind.bundle_key());
    if let Some(flag) = state.cancel_flag(&key) {
        flag.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    Ok(())
}

/// 依赖自检项（前端显示）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ToolStatus {
    pub tool: String,
    pub path: Option<String>,
    pub version: Option<String>,
    pub ok: bool,
}

#[tauri::command]
pub async fn probe_dependencies(
    app: AppHandle,
    win: tauri::WebviewWindow,
) -> CmdResult<Vec<ToolStatus>> {
    ensure_main_window(&win)?;
    let state = app.state::<AppState>();
    let resolver = state.resolver();
    // 每个工具要起子进程取版本（yt-dlp --version / ffmpeg -version …，各自带
    // 截止时间），放 blocking 线程，避免占住 async worker（A6）。
    tauri::async_runtime::spawn_blocking(move || {
        // 四个工具并行探测：串行时病态环境下（杀软扫描/网络盘）依赖页最坏要
        // 等 4×截止时间；并行后最坏约等于单次的截止时间
        let handles: Vec<_> = [
            ytdlp_core::exec::Tool::YtDlp,
            ytdlp_core::exec::Tool::Ffmpeg,
            ytdlp_core::exec::Tool::Ffprobe,
            ytdlp_core::exec::Tool::Deno,
        ]
        .into_iter()
        .map(|tool| {
            let resolver = resolver.clone();
            std::thread::spawn(move || {
                let resolved = resolver.resolve(tool);
                let (path, version, ok) = match &resolved {
                    Ok(p) => {
                        let v = ytdlp_core::exec::tool_version(&resolver, tool);
                        (Some(p.to_string_lossy().into_owned()), v, true)
                    }
                    Err(_) => (None, None, false),
                };
                ToolStatus {
                    tool: tool.name().to_string(),
                    path,
                    version,
                    ok,
                }
            })
        })
        .collect();
        // 按原工具顺序汇总；线程 panic（理论上不可达）时给该工位一个占位
        Ok(handles
            .into_iter()
            .map(|h| {
                h.join().unwrap_or_else(|_| ToolStatus {
                    tool: "探测线程异常".into(),
                    path: None,
                    version: None,
                    ok: false,
                })
            })
            .collect())
    })
    .await
    .map_err(|e| format!("依赖自检任务异常：{e}"))?
}
