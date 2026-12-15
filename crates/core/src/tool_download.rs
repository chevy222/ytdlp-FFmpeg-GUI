//! 工具链托管下载（依赖页 下载/更新）：yt-dlp / deno 从官方 GitHub Release，
//! ffmpeg/ffprobe 从 gyan.dev release 构建；下载后原子激活（tmp + rename 覆盖）。
//!
//! 安装位置由调用方给定：依赖页「下载」固定装到 `<exe 同级>\tools\`，
//! 「更新」装到该工具**当前生效**的那个文件（设置里填的路径或托管副本）。
//!
//! "有没有新版本"的判定（版本 feed）：
//! - yt-dlp / deno：跟随 `releases/latest` 重定向取 tag；
//! - ffmpeg / ffprobe：gyan.dev 的 `release-version` 纯文本 feed（内容即当前
//!   release 版本号，如 `9.0.1`），与本地 `-version` 输出比对。
//!
//! 下载源（Windows x86_64）：
//! - yt-dlp.exe：https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe
//! - ffmpeg/ffprobe：https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip
//!   （303 跳转到当版 `packages/ffmpeg-<ver>-essentials_build.zip`；两工具同包：
//!   下载任一个都整包重下、两个一起装）
//! - deno.exe：https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip
//!
//! SHA-256：yt-dlp / deno 有 `.sha256` 旁路文件；gyan.dev 没有 → ffmpeg/ffprobe
//! 跳过产物校验，版本一致性由上面的版本 feed 比对保证。

use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::exec::Tool;

/// ffmpeg/ffprobe 的下载包（gyan.dev release 别名，恒指向最新 release）。
pub const FFMPEG_ZIP_URL: &str = "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip";
/// ffmpeg/ffprobe 的版本 feed：响应体即当前 release 版本号（如 `9.0.1`）。
pub const FFMPEG_VERSION_FEED: &str = "https://www.gyan.dev/ffmpeg/builds/release-version";
/// 人工查看/手动下载的构建页（依赖页"链接"按钮展示）。
pub const FFMPEG_BUILDS_PAGE: &str = "https://www.gyan.dev/ffmpeg/builds/";

/// 版本 feed 的种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionFeed {
    /// GitHub `releases/latest`：跟随重定向，取最终 URL 的 tag。
    GithubLatest(&'static str),
    /// 纯文本 feed：响应体就是版本号。
    Text(&'static str),
}

/// 可托管的工具类型（依赖页四个入口）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    YtDlp,
    Ffmpeg,
    Ffprobe,
    Deno,
}

impl ToolKind {
    /// 依赖页 data-tool 键（dependencies.* 配置键名）。
    pub fn from_config_key(key: &str) -> Option<Self> {
        match key {
            "yt_dlp_path" => Some(Self::YtDlp),
            "ffmpeg_path" => Some(Self::Ffmpeg),
            "ffprobe_path" => Some(Self::Ffprobe),
            "deno_path" => Some(Self::Deno),
            _ => None,
        }
    }

    /// 依赖页 data-tool 键（配置键名），与 [`Self::from_config_key`] 互逆。
    pub fn config_key(self) -> &'static str {
        match self {
            Self::YtDlp => "yt_dlp_path",
            Self::Ffmpeg => "ffmpeg_path",
            Self::Ffprobe => "ffprobe_path",
            Self::Deno => "deno_path",
        }
    }

    /// 同包伙伴：ffmpeg 与 ffprobe 出自同一个 zip，下载任一个都把另一个一并装上。
    pub fn bundle_mate(self) -> Option<Self> {
        match self {
            Self::Ffmpeg => Some(Self::Ffprobe),
            Self::Ffprobe => Some(Self::Ffmpeg),
            _ => None,
        }
    }

    /// 下载占位/取消键：同包工具共用一个（不能同时下两份同一个 zip）。
    pub fn bundle_key(self) -> &'static str {
        match self {
            Self::Ffmpeg | Self::Ffprobe => "ffmpeg",
            Self::YtDlp => "yt_dlp",
            Self::Deno => "deno",
        }
    }

    /// 激活后的文件名（下载源均为 Windows 构建，恒带 `.exe`）。
    pub fn exe_name(&self) -> &'static str {
        match self {
            Self::YtDlp => "yt-dlp.exe",
            Self::Ffmpeg => "ffmpeg.exe",
            Self::Ffprobe => "ffprobe.exe",
            Self::Deno => "deno.exe",
        }
    }

    /// 对应的 Tool（用于执行/校验）。
    pub fn tool(&self) -> Tool {
        match self {
            Self::YtDlp => Tool::YtDlp,
            Self::Ffmpeg => Tool::Ffmpeg,
            Self::Ffprobe => Tool::Ffprobe,
            Self::Deno => Tool::Deno,
        }
    }

    /// 下载 URL。
    ///
    /// ffmpeg/ffprobe 用 gyan.dev 的 release 别名包（303 跳转到当版
    /// `packages/ffmpeg-<ver>-essentials_build.zip`，ffmpeg 与 ffprobe 同包各取所需）。
    pub fn url(&self) -> &'static str {
        match self {
            Self::YtDlp => {
                "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe"
            }
            Self::Ffmpeg | Self::Ffprobe => FFMPEG_ZIP_URL,
            Self::Deno => {
                "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip"
            }
        }
    }

    /// SHA-256 校验文件 URL。
    ///
    /// - yt-dlp / deno：官方只发布汇总/报告式校验文件，**没有** `yt-dlp.exe.sha256`
    ///   这类单文件旁路资源；拿不到期望值时下载会硬失败（见 [`ToolDownloader::download`]）。
    /// - ffmpeg/ffprobe：gyan.dev 不提供校验文件 → 返回 None，下载后不做产物校验，
    ///   "有没有新版本"改由 `release-version` 文本比对保证（见 [`Self::version_feed`]）。
    pub fn sha_url(&self) -> Option<&'static str> {
        match self {
            Self::YtDlp => Some(
                "https://github.com/yt-dlp/yt-dlp/releases/latest/download/SHA2-256SUMS",
            ),
            Self::Ffmpeg | Self::Ffprobe => None,
            Self::Deno => Some(
                "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip.sha256sum",
            ),
        }
    }

    /// zip 压缩包内目标条目的**后缀**（大小写不敏感匹配）。
    ///
    /// gyan/BtbN 的包顶层目录带版本号（如 `ffmpeg-9.0.1-essentials_build/bin/ffmpeg.exe`），
    /// 写死完整路径会随版本失效，只能按后缀选条目。
    pub fn zip_entry_suffix(&self) -> Option<&'static str> {
        match self {
            Self::Ffmpeg => Some("bin/ffmpeg.exe"),
            Self::Ffprobe => Some("bin/ffprobe.exe"),
            Self::Deno => Some("deno.exe"),
            _ => None,
        }
    }

    /// 人工查看构建/发布页的地址（依赖页展示给用户，方便手动下载）。
    pub fn check_page_url(&self) -> &'static str {
        match self {
            Self::YtDlp => "https://github.com/yt-dlp/yt-dlp/releases/latest",
            Self::Ffmpeg | Self::Ffprobe => FFMPEG_BUILDS_PAGE,
            Self::Deno => "https://github.com/denoland/deno/releases/latest",
        }
    }

    /// 版本 feed（"有没有新版本"的数据源）。
    pub fn version_feed(&self) -> Option<VersionFeed> {
        match self {
            Self::YtDlp => Some(VersionFeed::GithubLatest(
                "https://github.com/yt-dlp/yt-dlp/releases/latest",
            )),
            Self::Deno => Some(VersionFeed::GithubLatest(
                "https://github.com/denoland/deno/releases/latest",
            )),
            // gyan.dev 的版本 feed：纯文本，内容即当前 release 版本号（如 `9.0.1`）
            Self::Ffmpeg | Self::Ffprobe => Some(VersionFeed::Text(FFMPEG_VERSION_FEED)),
        }
    }
}

/// 一次安装的结果：落地路径 + 远端产物指纹（拿不到远端 `.sha256` 时为 None）。
#[derive(Debug, Clone)]
pub struct DownloadedTool {
    pub path: PathBuf,
    pub remote_sha256: Option<String>,
}

/// 一次下载的落地目标：工具 + 它要装到的绝对路径。
#[derive(Debug, Clone)]
pub struct InstallTarget {
    pub kind: ToolKind,
    pub dest: PathBuf,
}

/// 工具下载进度：阶段名 + 百分比；总大小未知时百分比为 None，改给字节数与速度。
#[derive(Debug, Clone, Copy)]
pub struct ToolProgress {
    pub phase: &'static str,
    /// 0..=1；HEAD 拿不到 `content-length` 时为 None（前端改显示"已下载 xx MB · 速度"）
    pub percent: Option<f32>,
    /// 已落盘字节数（仅"下载"阶段有意义）
    pub downloaded: u64,
    /// 估算速度，字节/秒（仅"下载"阶段）
    pub speed_bps: u64,
}

impl ToolProgress {
    /// 下载之外的阶段只有百分比。
    fn phase(phase: &'static str, percent: f32) -> Self {
        Self {
            phase,
            percent: Some(percent),
            downloaded: 0,
            speed_bps: 0,
        }
    }

    /// 下载阶段：百分比未知时传 None。
    fn downloading(percent: Option<f32>, downloaded: u64, speed_bps: u64) -> Self {
        Self {
            phase: "下载",
            percent,
            downloaded,
            speed_bps,
        }
    }
}

/// 单个工具的安装指纹：上一次由本程序安装到的位置 + 当时远端产物的 SHA-256。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstalledFingerprint {
    /// 安装目标（绝对路径）
    pub path: String,
    /// 远端产物 SHA-256：yt-dlp 是 exe 本身；ffmpeg / deno 是 zip 包
    pub sha256: String,
}

/// `tools/installed.json` 索引（key = 设置页的配置键名，如 `ffmpeg_path`）。
///
/// 只服务于「更新」的"有没有新版本"判定：文件丢失/损坏只会让下一次「更新」
/// 退化成"重新下载一次"，不影响安装，也不需要用户处理。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct InstalledIndex {
    entries: std::collections::BTreeMap<String, InstalledFingerprint>,
}

impl InstalledIndex {
    /// 索引文件路径（`<exe 同级>\tools\installed.json`）。
    pub fn file_in(tools_dir: &Path) -> PathBuf {
        tools_dir.join(INSTALLED_INDEX_FILE)
    }

    /// 读取索引（不存在/损坏 → 空表）。
    pub fn load(tools_dir: &Path) -> Self {
        std::fs::read_to_string(Self::file_in(tools_dir))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn get(&self, key: &str) -> Option<&InstalledFingerprint> {
        self.entries.get(key)
    }

    /// 记录一次安装（`sha256` 为空表示远端没给可校验的指纹，此时不记录）。
    pub fn record(&mut self, key: &str, path: &Path, sha256: &str) {
        if sha256.is_empty() {
            return;
        }
        self.entries.insert(
            key.to_string(),
            InstalledFingerprint {
                path: path.to_string_lossy().into_owned(),
                sha256: sha256.to_ascii_lowercase(),
            },
        );
    }

    /// 记录一次安装（**load + record + save 原子化**）。
    ///
    /// 前端允许同时"下载/更新"不同工具（取消键按工具隔离），两个人各自
    /// load → record → save 会互相覆盖：后写入者用陈旧索引把先写入者的指纹抹掉，
    /// 表现为"明明刚更新过，下次还提示有新版本 / 又下一遍 100MB"。
    /// 索引只影响「更新」的判定，失败只告警不阻断安装。
    pub fn record_install(
        tools_dir: &Path,
        key: &str,
        path: &Path,
        sha256: &str,
    ) -> Result<(), String> {
        static LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());
        let _guard = LOCK.lock();
        let mut index = Self::load(tools_dir);
        index.record(key, path, sha256);
        index.save(tools_dir)
    }

    /// 原子写回索引。
    pub fn save(&self, tools_dir: &Path) -> Result<(), String> {
        let file = Self::file_in(tools_dir);
        crate::paths::atomic_write_json(&file, self)
            .map_err(|e| format!("写入 {} 失败：{e}", file.display()))
    }
}

/// 工具安装指纹索引文件名。
pub const INSTALLED_INDEX_FILE: &str = "installed.json";

/// 「远端没变过」判定：远端产物指纹与上次安装记录一致，且目标路径没变过。
///
/// 任一条件不满足（含拿不到远端指纹）都返回 false —— 宁可多下一次，
/// 也不要把"其实有新版本"误报成"已是最新"。
pub fn installed_matches(
    rec: Option<&InstalledFingerprint>,
    target: &Path,
    remote_sha: Option<&str>,
) -> bool {
    let (Some(rec), Some(remote)) = (rec, remote_sha) else {
        return false;
    };
    !rec.sha256.is_empty()
        && rec.path == target.to_string_lossy().as_ref()
        && rec.sha256.eq_ignore_ascii_case(remote)
}

/// 从 `curl -w %{url_effective}` 的结果里取版本号：`…/releases/tag/<tag>` → `<tag>`（去前缀 `v`）。
/// 滚动标签（`latest`）或不是版本形态的 tag 一律 None，避免拿它当版本比较。
pub fn parse_release_tag(effective_url: &str) -> Option<String> {
    let (_, tag) = effective_url.split_once("/tag/")?;
    let tag = tag.trim().trim_end_matches('/').trim_start_matches('v');
    if tag.is_empty() || !tag.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    Some(tag.to_string())
}

/// 在 zip 条目名列表里选第一个以 `suffix` 结尾（大小写不敏感）的条目。
///
/// 包的顶层目录带版本号（gyan：`ffmpeg-9.0.1-essentials_build/bin/ffmpeg.exe`；
/// deno 官方包内是裸 `deno.exe`），写死完整路径会随版本失效，只能按后缀选。
pub fn select_zip_entry<'a, I>(names: I, suffix: &str) -> Option<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let suffix = suffix.to_ascii_lowercase();
    names
        .into_iter()
        .find(|n| n.to_ascii_lowercase().ends_with(&suffix))
        .map(str::to_string)
}

/// 临时产物兜底清理守卫：`download` 的多条早退路径（SHA 校验失败、远端指纹获取
/// 失败、解压失败、激活失败）以及任务线程 panic 时，保证下载残包/解压文件被删除，
/// 不在 `temp/tool_dl/` 残留大体积文件（ffmpeg zip 约百 MB 级）。
///
/// 成功返回时同样由 Drop 清理（这些文件本就只是中间产物），无需逐个手动 remove。
#[derive(Default)]
struct TempArtifactGuard {
    paths: Vec<PathBuf>,
}

impl TempArtifactGuard {
    /// 登记一个待清理的临时产物路径。
    fn arm(&mut self, p: &Path) {
        self.paths.push(p.to_path_buf());
    }
}

impl Drop for TempArtifactGuard {
    fn drop(&mut self) {
        for p in &self.paths {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// 工具托管下载器。
#[derive(Debug, Clone)]
pub struct ToolDownloader {
    pub tools_dir: PathBuf,
    pub temp_dir: PathBuf,
    /// 取消标志（下载中点"取消"置 true → kill curl）
    pub cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

impl ToolDownloader {
    /// `tools_dir`：`<exe 同级>\tools\`；`temp_dir`：`<exe 同级>\temp\tool_dl\`。
    pub fn new(tools_dir: impl Into<PathBuf>, temp_dir: impl Into<PathBuf>) -> Self {
        Self {
            tools_dir: tools_dir.into(),
            temp_dir: temp_dir.into(),
            cancel: None,
        }
    }

    /// 构造 curl 命令：如实记录完整命令行（写进程日志 `logs/app-*.log`）。
    /// 不加 `--proxy`：curl 自行读取 `http(s)_proxy` 环境变量，系统代理由网络层处理。
    fn curl(&self, args: &[&str]) -> std::process::Command {
        let v: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        crate::log::info(format!(
            "[命令] {}",
            crate::exec::display_command("curl", &v)
        ));
        let mut cmd = std::process::Command::new("curl");
        cmd.args(&v);
        cmd
    }

    /// 设置取消标志。
    pub fn with_cancel(
        mut self,
        cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Self {
        self.cancel = cancel;
        self
    }

    /// 托管副本的目标路径（`tools\<工具名>`）——「下载」的固定落点。
    pub fn target_path(&self, kind: ToolKind) -> PathBuf {
        self.tools_dir.join(kind.exe_name())
    }

    /// 该工具是否已经有托管副本。
    pub fn is_installed(&self, kind: ToolKind) -> bool {
        self.target_path(kind).is_file()
    }

    /// 远端最新版本号（按工具的版本 feed 查询）。
    /// feed 取不到 / 网络失败返回 None（调用方回退指纹或按"需要更新"处理）。
    pub fn latest_version(&self, kind: ToolKind) -> Option<String> {
        self.latest_version_result(kind).ok()
    }

    /// 同 [`Self::latest_version`]，但把失败原因带出来（依赖页「检查」要显示给用户）。
    pub fn latest_version_result(&self, kind: ToolKind) -> Result<String, String> {
        let feed = kind
            .version_feed()
            .ok_or_else(|| "该工具没有版本查询地址".to_string())?;
        match feed {
            VersionFeed::Text(url) => {
                let mut cmd = self.curl(&["-sS", "--fail", "--max-time", "20", url]);
                crate::exec::hide_console(&mut cmd);
                let out = cmd
                    .output()
                    .map_err(|e| format!("无法调用 curl：{e}"))?;
                if !out.status.success() {
                    return Err(curl_failure_reason(&out));
                }
                let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
                if v.is_empty() {
                    Err("版本 feed 返回空内容".into())
                } else {
                    Ok(v)
                }
            }
            VersionFeed::GithubLatest(url) => {
                std::fs::create_dir_all(&self.temp_dir)
                    .map_err(|e| format!("创建临时目录失败：{e}"))?;
                // 文件名带工具名：同时点两个工具的"检查/下载"时互不覆盖（进程 id 是同一个）
                let head = self.temp_dir.join(format!(
                    "head-{}-{}.txt",
                    kind.exe_name(),
                    std::process::id()
                ));
                let head_str = head.to_string_lossy().into_owned();
                let mut cmd = self.curl(&[
                    "-sSIL",
                    "--fail",
                    "--max-time",
                    "20",
                    "-o",
                    head_str.as_str(),
                    "-w",
                    "%{url_effective}",
                    url,
                ]);
                crate::exec::hide_console(&mut cmd);
                let out = cmd.output();
                let _ = std::fs::remove_file(&head);
                let out = out.map_err(|e| format!("无法调用 curl：{e}"))?;
                if !out.status.success() {
                    return Err(curl_failure_reason(&out));
                }
                parse_release_tag(&String::from_utf8_lossy(&out.stdout))
                    .ok_or_else(|| "无法从 release 重定向里解析版本号".to_string())
            }
        }
    }

    /// 远端产物 SHA-256（校验文件；404/网络失败/格式不识别返回 None）。
    pub fn remote_sha(&self, kind: ToolKind) -> Option<String> {
        let url = kind.sha_url()?;
        // 校验值拿不到就拒绝安装；短暂限流/抖动用 curl 自身重试兜一下
        let mut cmd = self.curl(&[
            "-L",
            "--fail",
            "-sS",
            "--max-time",
            "20",
            "--retry",
            "2",
            "--retry-delay",
            "1",
            url,
        ]);
        crate::exec::hide_console(&mut cmd);
        let output = cmd.output().ok()?;
        if !output.status.success() {
            return None;
        }
        parse_checksum(kind, &String::from_utf8_lossy(&output.stdout))
    }

    /// 下载并安装：`targets[0]` 是主工具（决定下载源与校验方式），其余须是它的
    /// 同包伙伴（ffmpeg ↔ ffprobe）——同一个包只下一次，各自激活到自己的目标路径。
    /// `on_progress`：阶段与百分比（总大小未知时给已下载字节数与速度）。
    pub fn download(
        &self,
        targets: &[InstallTarget],
        on_progress: &mut dyn FnMut(ToolProgress),
    ) -> Result<Vec<DownloadedTool>, String> {
        let primary = targets.first().ok_or("内部错误：没有安装目标")?.kind;
        // 只有主工具的同包伙伴才能搭车（同一个 zip 里各取所需）
        if targets[1..].iter().any(|t| primary.bundle_mate() != Some(t.kind)) {
            return Err("内部错误：非同包工具不能一起安装".into());
        }
        // 目标目录可能是托管 `tools\`，也可能是用户自填位置 → 提前建好并尽早报错
        for t in targets {
            if let Some(dir) = t.dest.parent() {
                std::fs::create_dir_all(dir).map_err(|e| format!("创建目标目录失败：{e}"))?;
            }
        }
        std::fs::create_dir_all(&self.temp_dir).map_err(|e| format!("创建临时目录失败：{e}"))?;

        let (raw, verify_zip) = self.download_artifact(primary, on_progress)?;
        // 下载残包 + 解压产物的兜底清理（成功/失败/panic 统一由 Drop 处理）
        let mut guard = TempArtifactGuard::default();
        guard.arm(&raw);

        on_progress(ToolProgress::phase("校验", 0.0));
        let digest = sha256_hex(&raw).map_err(|e| format!("计算 SHA-256 失败：{e}"))?;
        // 期望值：有 `.sha256` 旁路文件的工具（yt-dlp / deno），取不到期望值 = 硬失败，
        // 绝不"空即放行"——否则攻击者只要让那一次 .sha256 请求失败（403 限流 / DNS /
        // 404）就能让整步校验静默跳过。ffmpeg/ffprobe 的 sha_url() 本身为 None（设计如此，
        // 由 release-version feed 兜底），不在此列。
        let want = match primary.sha_url() {
            Some(_) => self.remote_sha(primary).ok_or_else(|| {
                "SHA-256 校验：无法获取远端期望值（网络失败/限流），拒绝安装".to_string()
            })?,
            None => String::new(),
        };
        if !want.is_empty() && !digest.eq_ignore_ascii_case(&want) {
            return Err(format!(
                "SHA-256 校验失败：期望 {} 实际 {}",
                &want[..16.min(want.len())],
                &digest[..16]
            ));
        }
        on_progress(ToolProgress::phase("校验", 1.0));

        // 解压或直取
        if verify_zip {
            on_progress(ToolProgress::phase("解压", 0.0));
            let mut extracted = Vec::with_capacity(targets.len());
            for t in targets {
                let suffix = t
                    .kind
                    .zip_entry_suffix()
                    .ok_or_else(|| "内部错误：zip 型工具缺少目标条目后缀".to_string())?;
                let file = self.extract_from_zip(&raw, suffix)?;
                guard.arm(&file);
                extracted.push(file);
            }
            on_progress(ToolProgress::phase("解压", 1.0));
            for (t, src) in targets.iter().zip(&extracted) {
                self.activate(src, &t.dest, on_progress)?;
            }
        } else {
            self.activate(&raw, &targets[0].dest, on_progress)?;
        }
        on_progress(ToolProgress::phase("完成", 1.0));
        let remote_sha256 = if want.is_empty() { None } else { Some(want) };
        Ok(targets
            .iter()
            .map(|t| DownloadedTool {
                path: t.dest.clone(),
                remote_sha256: remote_sha256.clone(),
            })
            .collect())
    }

    /// 下载原始文件到 temp，返回 (路径, 是否为 zip)。
    fn download_artifact(
        &self,
        kind: ToolKind,
        on_progress: &mut dyn FnMut(ToolProgress),
    ) -> Result<(PathBuf, bool), String> {
        let is_zip = kind.zip_entry_suffix().is_some();
        let ext = if is_zip { "zip" } else { "bin" };
        // 文件名带 UUID：同一工具的重复下载/两条任务残留不会互相踩（pid 在同一
        // 进程内相同，不足以区分；上次崩溃留下的同名半成品也会被误当"续传"）。
        let raw = self.temp_dir.join(format!(
            "{}-{}.{}",
            kind.exe_name(),
            uuid::Uuid::new_v4(),
            ext
        ));
        let url = kind.url();
        // 先问总大小：拿不到（CDN 不给 content-length）时进度退化为阶段提示，不影响下载
        let total = self.remote_size(url).filter(|t| *t > 0);

        on_progress(ToolProgress::phase("连接", 0.0));
        // 用系统 curl（Windows 10+ 自带 curl.exe）下载，避免 TLS 库交叉编译问题。
        // 超时/重试必须显式给：curl 默认不设总时长上限，对端半死时这条命令会一直挂着，
        // 用户只能点"取消"（而且工具下载的取消是轮询实现，依赖这里的 try_wait 循环）。
        let out_str = raw.to_string_lossy().into_owned();
        let mut cmd = self.curl(&[
            "-L",
            "--fail",
            "-sS",
            "--connect-timeout",
            "20",
            "--retry",
            "3",
            "--retry-delay",
            "2",
            "--max-time",
            "3600",
            "-o",
            out_str.as_str(),
            url,
        ]);
        // stderr 必须 pipe：否则 wait_with_output 拿不到 curl 的报错，
        // 下载失败时用户只能看到"下载失败 <url>"而无任何原因。
        // -sS 已静默进度，出错才输出，短文本不会撑爆管道缓冲。
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        crate::exec::hide_console(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| format!("无法调用 curl：{e}"))?;
        // curl -sS 自身不输出进度，这里按已写入的字节数估算进度上报，
        // 否则整个下载过程前端只能停在 0%（大文件动辄几分钟）。
        on_progress(ToolProgress::downloading(total.map(|_| 0.0), 0, 0));
        let mut last_pct = 0.0f32;
        let mut last_done = 0u64;
        let mut last_tick = std::time::Instant::now();
        let mut last_report = std::time::Instant::now();
        // 瞬时速度噪声大（150ms 采样），指数平滑后再给前端
        let mut speed_ema = 0.0f64;
        // 轮询等待 + 检查取消标志（点"取消"则 kill）
        loop {
            if let Some(flag) = &self.cancel {
                if flag.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = std::fs::remove_file(&raw);
                    return Err("已取消".to_string());
                }
            }
            let now = std::time::Instant::now();
            let done = std::fs::metadata(&raw).map(|m| m.len()).unwrap_or(0);
            let dt = now.duration_since(last_tick).as_secs_f64();
            last_tick = now;
            if done > last_done && dt > 0.0 {
                let inst = (done - last_done) as f64 / dt;
                speed_ema = if speed_ema <= 0.0 {
                    inst
                } else {
                    speed_ema * 0.7 + inst * 0.3
                };
                last_done = done;
            }
            match total {
                Some(total) => {
                    let pct = (done as f64 / total as f64).min(1.0) as f32;
                    // 限流：每前进 1% 才上报一次，避免 150ms 一条事件打爆前端
                    if pct - last_pct >= 0.01 {
                        last_pct = pct;
                        on_progress(ToolProgress::downloading(Some(pct), done, speed_ema as u64));
                    }
                }
                // 总大小未知（HEAD 拿不到 content-length）：百分比无从算起，
                // 改报"已下载字节数 + 速度"，约每 0.4s 一条
                None => {
                    if now.duration_since(last_report) >= std::time::Duration::from_millis(400) {
                        last_report = now;
                        on_progress(ToolProgress::downloading(None, done, speed_ema as u64));
                    }
                }
            }
            match child
                .try_wait()
                .map_err(|e| format!("curl 等待失败：{e}"))?
            {
                Some(_) => break,
                None => std::thread::sleep(std::time::Duration::from_millis(150)),
            }
        }
        let output = child
            .wait_with_output()
            .map_err(|e| format!("curl 读取输出失败：{e}"))?;
        if !output.status.success() {
            let _ = std::fs::remove_file(&raw);
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(if err.is_empty() {
                format!("下载失败 {url}")
            } else {
                format!("下载失败 {url}: {}", friendly_curl_error(&err))
            });
        }
        let done = std::fs::metadata(&raw).map(|m| m.len()).unwrap_or(0);
        if done == 0 {
            let _ = std::fs::remove_file(&raw);
            return Err(format!("下载失败 {url}: 文件为空"));
        }
        // 与声明大小对账：curl 已能识别截断（exit 18），这里只是把不一致留个痕迹，
        // 便于事后判断"包坏了"还是"网络断了"
        if let Some(total) = total {
            if done != total {
                crate::log::warn(format!(
                    "{url} 实收 {done} 字节，声明 {total} 字节（按已下载内容继续，SHA-256 仍会校验）"
                ));
            }
        }
        on_progress(ToolProgress::downloading(total.map(|_| 1.0), done, speed_ema as u64));
        Ok((raw, is_zip))
    }

    /// 查询远端文件总大小（HEAD 跟随重定向）。
    /// 取不到（CDN 不给 content-length / 网络异常）返回 None，调用方退化为阶段提示。
    fn remote_size(&self, url: &str) -> Option<u64> {
        let mut cmd = self.curl(&["-sSIL", "--fail", "--max-time", "20", url]);
        crate::exec::hide_console(&mut cmd);
        let out = cmd.output().ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        last_content_length(&text)
    }

    /// 从 zip 提取目标条目（按 `suffix` 后缀匹配、大小写不敏感）到 temp 目录。
    fn extract_from_zip(&self, zip_path: &Path, suffix: &str) -> Result<PathBuf, String> {
        let file = std::fs::File::open(zip_path).map_err(|e| format!("打开压缩包失败：{e}"))?;
        let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("解析压缩包失败：{e}"))?;
        // 先收集条目名再挑（顶层目录带版本号，如 ffmpeg-9.0.1-essentials_build/bin/ffmpeg.exe）
        let names: Vec<String> = (0..archive.len())
            .filter_map(|i| archive.by_index(i).ok().map(|f| f.name().to_string()))
            .collect();
        let matched = select_zip_entry(names.iter().map(String::as_str), suffix)
            .ok_or_else(|| format!("压缩包内未找到以 {suffix} 结尾的条目"))?;
        let mut entry = archive
            .by_name(&matched)
            .map_err(|e| format!("压缩包内打开 {matched} 失败：{e}"))?;
        // 临时名带 UUID：同进程内对同一工具的并发解压（下载 + 更新同时进行）
        // 不会互踩同一个 extract 文件（pid 在同一进程内相同，不足以区分）
        let out = self.temp_dir.join(format!(
            "extract-{}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4(),
            std::path::Path::new(&matched)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("out")
        ));
        let mut file = std::fs::File::create(&out).map_err(|e| format!("创建解压文件失败：{e}"))?;
        std::io::copy(&mut entry, &mut file).map_err(|e| format!("解压失败：{e}"))?;
        Ok(out)
    }

    /// 激活：写到目标同目录的 `<文件名>.tmp` 再 rename 覆盖
    /// （同目录才能保证 rename 是原子替换；用户自填目录不可写时在这里报错）。
    ///
    /// rename 在 Windows 上是 `MoveFileExW(REPLACE_EXISTING)`：**目标被其他进程
    /// 打开且未共享删除**就失败 —— 更新正在被转码/下载使用的 ffmpeg 时必然撞上。
    /// 这里重试几次并把失败翻译成用户看得懂的原因（旧实现只回一句"拒绝访问"）。
    fn activate(
        &self,
        src: &Path,
        dest: &Path,
        on_progress: &mut dyn FnMut(ToolProgress),
    ) -> Result<(), String> {
        on_progress(ToolProgress::phase("安装", 0.5));
        let dir = dest
            .parent()
            .ok_or_else(|| format!("无效的目标路径：{}", dest.display()))?;
        let name = dest
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("无效的目标文件名：{}", dest.display()))?;
        // 临时名带进程号 + UUID：同工具并发安装（下载/更新按钮）时不会互相写到
        // 同一个 `.tmp` 覆盖对方的字节；此前只用 pid，两方在进程内并发会撞名。
        let tmp = dir.join(format!(
            "{name}.{}.{}.tmp",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::copy(src, &tmp)
            .map_err(|e| format!("写入 {} 失败（目标目录不可写？）：{e}", tmp.display()))?;
        let mut last_err: Option<std::io::Error> = None;
        for attempt in 0..5 {
            match std::fs::rename(&tmp, dest) {
                Ok(()) => {
                    on_progress(ToolProgress::phase("安装", 1.0));
                    return Ok(());
                }
                Err(e) => {
                    if attempt < 4 {
                        crate::log::warn(format!(
                            "激活 {} 第 {} 次失败（{}），500ms 后重试",
                            dest.display(),
                            attempt + 1,
                            e
                        ));
                        std::thread::sleep(std::time::Duration::from_millis(500));
                    }
                    last_err = Some(e);
                }
            }
        }
        let _ = std::fs::remove_file(&tmp);
        Err(format!(
            "激活工具失败：{}。该文件可能正被运行中的任务占用（转码/下载在用它），请结束相关任务后重试",
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "未知原因".into())
        ))
    }
}

/// 从校验文件文本里取**目标产物**的 SHA-256。
///
/// - yt-dlp：`SHA2-256SUMS` 每行形如 `<hex>  <filename>`，第一行是 `yt-dlp` 本体，
///   必须按文件名选中 `yt-dlp.exe` 那一行（不能取全文第一个 token）；
/// - deno：`.sha256sum` 是报告格式（`Algorithm : SHA256` / `Hash : <hex>`），
///   取 `Hash` 行；
/// - ffmpeg/ffprobe：没有校验文件。
fn parse_checksum(kind: ToolKind, text: &str) -> Option<String> {
    fn hex_64(s: &str) -> Option<String> {
        let s = s.trim();
        if s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit()) {
            Some(s.to_ascii_lowercase())
        } else {
            None
        }
    }
    match kind {
        ToolKind::YtDlp => text.lines().find_map(|line| {
            let mut fields = line.split_whitespace();
            let hash = fields.next()?;
            // sha256sum 的二进制模式会在文件名前加 `*`
            let name = fields.next()?.trim_start_matches('*');
            if name == "yt-dlp.exe" {
                hex_64(hash)
            } else {
                None
            }
        }),
        ToolKind::Deno => text.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            if key.trim().eq_ignore_ascii_case("Hash") {
                hex_64(value)
            } else {
                None
            }
        }),
        ToolKind::Ffmpeg | ToolKind::Ffprobe => None,
    }
}

/// 从 curl `-I` 输出里取最后一个 `content-length`。
/// 带 `-L` 时输出含每一次跳转的响应头，只有最终响应的大小是真实文件大小。
fn last_content_length(headers: &str) -> Option<u64> {
    headers
        .lines()
        .filter_map(|l| {
            let (k, v) = l.split_once(':')?;
            if k.trim().eq_ignore_ascii_case("content-length") {
                v.trim().parse::<u64>().ok()
            } else {
                None
            }
        })
        .next_back()
}

fn sha256_hex(path: &Path) -> Result<String, std::io::Error> {
    use sha2::Digest;
    use std::io::BufReader;
    let file = std::fs::File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// 把 curl 原始报错补一句"该往哪儿查"，原文照留便于排查。
pub fn friendly_curl_error(err: &str) -> String {
    let mut s = err.trim().to_string();
    let low = s.to_ascii_lowercase();
    if low.contains("could not connect")
        || low.contains("failed to connect")
        || low.contains("connection refused")
    {
        s.push_str("（网络不可达：请检查网络连接，或确认代理软件已开启\"系统代理\"）");
    } else if low.contains("timed out") || low.contains("timeout") {
        s.push_str("（连接超时：请检查网络或代理节点）");
    } else if low.contains("certificate") || low.contains("ssl") {
        s.push_str("（TLS/证书错误：请检查系统时间，或代理是否劫持了 HTTPS）");
    } else if low.contains("404") || low.contains("not found") {
        s.push_str("（远端地址不存在：可能发布改名，请点「链接」查看下载页）");
    }
    s
}

/// 从 curl 的失败输出里拼出可读原因。
///
/// `-sS` 只保证"有 stderr"，但部分分支（`-sIL` 取头）出错时 stderr 仍可能为空，
/// 只剩退出码——直接抛 `curl 退出码 Some(7)` 等于没说，故按退出码补一条人话。
fn curl_failure_reason(out: &std::process::Output) -> String {
    let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let code = out.status.code();
    let mut s = if err.is_empty() {
        match code {
            Some(7) => "连接失败（curl 7：连不上目标主机或代理）".to_string(),
            Some(6) => "域名解析失败（curl 6：DNS 查不到主机）".to_string(),
            Some(28) => "连接超时（curl 28）".to_string(),
            Some(35) | Some(60) => "TLS/证书校验失败（curl 35/60）".to_string(),
            Some(22) => "远端返回错误状态码（curl 22，如 404）".to_string(),
            Some(c) => format!("curl 退出码 {c}"),
            None => "curl 被异常终止（无退出码）".to_string(),
        }
    } else {
        friendly_curl_error(&err)
    };
    let connect_like = code == Some(7)
        || s.contains("Could not connect")
        || s.contains("Failed to connect")
        || s.contains("网络不可达");
    if connect_like {
        s.push_str("（本次由 curl 直连，未带 --proxy）");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn config_key_roundtrip() {
        assert_eq!(
            ToolKind::from_config_key("yt_dlp_path"),
            Some(ToolKind::YtDlp)
        );
        assert_eq!(ToolKind::from_config_key("deno_path"), Some(ToolKind::Deno));
        assert_eq!(ToolKind::from_config_key("nope"), None);
    }

    #[test]
    fn bundle_mates_share_one_package() {
        assert_eq!(ToolKind::Ffmpeg.bundle_mate(), Some(ToolKind::Ffprobe));
        assert_eq!(ToolKind::Ffprobe.bundle_mate(), Some(ToolKind::Ffmpeg));
        assert_eq!(ToolKind::YtDlp.bundle_mate(), None);
        assert_eq!(ToolKind::Deno.bundle_mate(), None);
        // 同包共用一个占位/取消键：不能同时下两份同一个 zip
        assert_eq!(ToolKind::Ffmpeg.bundle_key(), ToolKind::Ffprobe.bundle_key());
        assert_ne!(ToolKind::Deno.bundle_key(), ToolKind::YtDlp.bundle_key());
        // 配置键与 from_config_key 互逆
        for k in [
            ToolKind::YtDlp,
            ToolKind::Ffmpeg,
            ToolKind::Ffprobe,
            ToolKind::Deno,
        ] {
            assert_eq!(ToolKind::from_config_key(k.config_key()), Some(k));
        }
    }

    #[test]
    fn urls_and_entries() {
        assert!(ToolKind::YtDlp.url().ends_with("yt-dlp.exe"));
        // ffmpeg/ffprobe 走 gyan.dev 的 release 别名包，两工具同 URL 各取所需
        assert_eq!(ToolKind::Ffmpeg.url(), FFMPEG_ZIP_URL);
        assert_eq!(ToolKind::Ffprobe.url(), FFMPEG_ZIP_URL);
        // gyan.dev 没有 .sha256 旁路文件 → 产物校验跳过，版本靠 release-version 比对
        assert_eq!(ToolKind::Ffmpeg.sha_url(), None);
        // 官方没有单文件 .sha256 旁路资源，必须指向汇总/报告文件
        let yt_dlp_sha = ToolKind::YtDlp.sha_url().unwrap();
        assert!(yt_dlp_sha.ends_with("SHA2-256SUMS"));
        let deno_sha = ToolKind::Deno.sha_url().unwrap();
        assert!(deno_sha.ends_with(".zip.sha256sum"));
        assert_eq!(
            ToolKind::Ffmpeg.version_feed(),
            Some(VersionFeed::Text(FFMPEG_VERSION_FEED))
        );
        assert_eq!(ToolKind::Ffmpeg.zip_entry_suffix(), Some("bin/ffmpeg.exe"));
        assert_eq!(
            ToolKind::Ffprobe.zip_entry_suffix(),
            Some("bin/ffprobe.exe")
        );
        assert_eq!(ToolKind::Deno.zip_entry_suffix(), Some("deno.exe"));
        assert_eq!(ToolKind::YtDlp.exe_name(), "yt-dlp.exe");
    }

    #[test]
    fn select_zip_entry_matches_suffix_case_insensitive() {
        let names = [
            "ffmpeg-9.0.1-essentials_build/",
            "ffmpeg-9.0.1-essentials_build/bin/",
            "ffmpeg-9.0.1-essentials_build/BIN/FFMPEG.EXE",
            "ffmpeg-9.0.1-essentials_build/doc/ffmpeg.txt",
        ];
        // 大小写不敏感；同名目录不应误配（目录名以 / 结尾不会命中 .exe 后缀）
        assert_eq!(
            select_zip_entry(names, "bin/ffmpeg.exe").as_deref(),
            Some("ffmpeg-9.0.1-essentials_build/BIN/FFMPEG.EXE")
        );
        assert_eq!(
            select_zip_entry(["deno.exe", "LICENSE"], "deno.exe").as_deref(),
            Some("deno.exe")
        );
        assert_eq!(select_zip_entry(["a/ffprobe.exe"], "bin/ffmpeg.exe"), None);
    }

    #[test]
    fn parse_checksum_selects_target_asset() {
        let sum = "1".repeat(64);
        let exe = "2".repeat(64);
        // SHA2-256SUMS 第一行是 yt-dlp 本体，必须按文件名选 .exe
        let text = format!("{sum}  yt-dlp\n{exe}  yt-dlp.exe\n{sum}  yt-dlp.tar.gz\n");
        assert_eq!(
            parse_checksum(ToolKind::YtDlp, &text).as_deref(),
            Some(exe.as_str())
        );
        // 二进制模式的文件名前缀 `*`
        let text = format!("{sum}  yt-dlp\n{exe} *yt-dlp.exe\n");
        assert_eq!(
            parse_checksum(ToolKind::YtDlp, &text).as_deref(),
            Some(exe.as_str())
        );
    }

    #[test]
    fn parse_checksum_deno_report_format() {
        let hash = "a0c3101b4158d1dfb7d6a78a7bf0f3de80c96bb423c152beec8beb22786f2238";
        // deno 的 .sha256sum 是报告格式，且使用 CRLF
        let text = format!(
            "\r\nAlgorithm : SHA256\r\nHash      : {}\r\nPath      : C:\\a\\deno.zip\r\n",
            hash.to_uppercase()
        );
        assert_eq!(parse_checksum(ToolKind::Deno, &text).as_deref(), Some(hash));
        assert!(parse_checksum(ToolKind::Ffmpeg, &text).is_none());
    }

    #[test]
    fn parse_checksum_rejects_bad_hash() {
        let text = "abc  yt-dlp.exe\n";
        assert!(parse_checksum(ToolKind::YtDlp, text).is_none());
        let text = "Hash : not-a-hash\n";
        assert!(parse_checksum(ToolKind::Deno, text).is_none());
    }

    #[test]
    fn downloader_target_path() {
        let dl = ToolDownloader::new("/x/tools", "/x/temp");
        assert_eq!(
            dl.target_path(ToolKind::Deno),
            PathBuf::from("/x/tools/deno.exe")
        );
    }

    #[test]
    fn last_content_length_takes_final_hop() {
        // GitHub → S3 的两次跳转：302 只有 content-length: 0，最终响应才是文件大小
        let head = concat!(
            "HTTP/2 302\r\ncontent-length: 0\r\nlocation: https://example/x\r\n\r\n",
            "HTTP/2 200\r\nContent-Length: 172693744\r\n",
        );
        assert_eq!(last_content_length(head), Some(172693744));
        // 没有该头（分块传输 / HEAD 被拒）→ None，进度退化为阶段提示
        assert_eq!(
            last_content_length("HTTP/2 200\r\ntransfer-encoding: chunked\r\n"),
            None
        );
    }

    #[test]
    fn parse_release_tag_reads_version_only() {
        let yt_dlp = "https://github.com/yt-dlp/yt-dlp/releases/tag/2026.08.19\n";
        assert_eq!(parse_release_tag(yt_dlp).as_deref(), Some("2026.08.19"));
        // deno 的 tag 带 v 前缀
        let deno = "https://github.com/denoland/deno/releases/tag/v2.9.7";
        assert_eq!(parse_release_tag(deno).as_deref(), Some("2.9.7"));
        // BtbN 是滚动发布，tag 恒为 latest → 没有版本可比
        let btb = "https://github.com/BtbN/FFmpeg-Builds/releases/tag/latest";
        assert_eq!(parse_release_tag(btb), None);
        assert_eq!(parse_release_tag("https://github.com/yt-dlp/yt-dlp"), None);
    }

    #[test]
    fn installed_index_roundtrip() {
        let root = tempdir().unwrap();
        let tools = root.path().join("tools");
        std::fs::create_dir_all(&tools).unwrap();
        let mut idx = InstalledIndex::load(&tools);
        assert!(idx.get("ffmpeg_path").is_none());

        let target = tools.join("ffmpeg.exe");
        idx.record("ffmpeg_path", &target, "ABCDEF01");
        // 空指纹（远端没给 .sha256）不记录
        idx.record("deno_path", &tools.join("deno.exe"), "");
        idx.save(&tools).unwrap();

        let back = InstalledIndex::load(&tools);
        let rec = back.get("ffmpeg_path").unwrap();
        assert_eq!(PathBuf::from(&rec.path), target);
        assert_eq!(rec.sha256, "abcdef01");
        assert!(back.get("deno_path").is_none());
        // 索引缺失/损坏时退化为空表（不影响安装，只是下次更新会重新比一次）
        std::fs::write(InstalledIndex::file_in(&tools), "{ not json").unwrap();
        assert!(InstalledIndex::load(&tools).get("ffmpeg_path").is_none());
    }

    #[test]
    fn installed_matches_requires_same_path_and_sha() {
        let target = PathBuf::from("/x/tools/ffmpeg.exe");
        let rec = InstalledFingerprint {
            path: "/x/tools/ffmpeg.exe".to_string(),
            sha256: "abc123".to_string(),
        };
        assert!(installed_matches(Some(&rec), &target, Some("abc123")));
        assert!(installed_matches(Some(&rec), &target, Some("ABC123")));
        // 远端有新构建 → 需要更新
        assert!(!installed_matches(Some(&rec), &target, Some("def456")));
        // 用户改过设置、目标换到别处 → 记录失效，需要更新
        assert!(!installed_matches(
            Some(&rec),
            Path::new("/y/ffmpeg.exe"),
            Some("abc123")
        ));
        // 没有记录 / 拿不到远端指纹 → 一律按"需要更新"处理（宁可多下一次）
        assert!(!installed_matches(None, &target, Some("abc123")));
        assert!(!installed_matches(Some(&rec), &target, None));
    }
}
