//! 站点 Cookie 管理（§3.6 Cookie / §3.7 / DL-06）。
//!
//! - 存储：`config/cookies/<host>.txt`（Netscape 格式，yt-dlp 直接可用）。
//! - 匹配：精确 HOST → 站点级回退（父域/常见子域）→ X↔twitter 姊妹域名互退。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Result;

/// 单个 Cookie（WebView2 CookieManager 全字段，§3.7）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CookieEntry {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub expires: Option<f64>,
    pub http_only: bool,
    pub secure: bool,
}

/// 站点 Cookie 存储（按 HOST 分文件，Netscape 格式）。
#[derive(Debug, Clone)]
pub struct CookieStore {
    dir: PathBuf,
}

/// 导出到 Netscape 格式时的大小上限（防畸形 cookie 撑爆文件）。
const MAX_COOKIE_VALUE_LEN: usize = 4096;

impl CookieStore {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// 以"文件名主干"直接定位库文件（不再次归一）。
    /// 归一后的键与磁盘文件名同形；迁移/兼容旧文件时也靠它精确取用。
    fn file_for_key(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{}.txt", sanitize_host(key)))
    }

    /// 保存/覆盖某站点 cookie（Netscape 格式，原子写）。
    /// 临时名带 UUID：并发保存（多个站点同时登录）不会互踩同一个 .tmp 文件。
    /// 形态与 `paths::atomic_write_json` 保持同口径（`<正式名>.<随机>.tmp`）：
    /// 不加隐藏名前缀（Windows 上无意义），残留文件一眼能认出归属。
    pub fn save_host(&self, host: &str, cookies: Vec<CookieEntry>) -> Result<()> {
        // 同站再登录只覆盖同名同域同路径的条目，其余保留：
        // 归一后一个文件承载整站（含父域/姊妹域），整份覆盖会把上次登录的其他
        // 子域 cookie 一并抹掉（如 .youtube.com 的 SID 被 www 登录写没）。
        let key = site_key(host);
        let existing = self.read_key(&key)?;
        self.write_key(&key, &merge_cookie_entries(existing, cookies))
    }

    /// 原子写入某个键的库文件（调用方保证 entries 已合并）。
    fn write_key(&self, key: &str, entries: &[CookieEntry]) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let f = self.file_for_key(key);
        let tmp = f.with_file_name(format!(
            "{}.{}.tmp",
            sanitize_host(key),
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&tmp, netscape_format(entries))?;
        // rename 失败（目标被占用，Windows 常见）时清掉 UUID 命名的 tmp，
        // 否则这些 .tmp 会在 cookies 目录里长期累积（与 atomic_write_json 同口径）。
        if let Err(e) = std::fs::rename(&tmp, &f) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Ok(())
    }

    /// 读某个文件名主干对应的库文件（不做域名归一）。
    fn read_key(&self, key: &str) -> Result<Vec<CookieEntry>> {
        let f = self.file_for_key(key);
        if !f.exists() {
            return Ok(Vec::new());
        }
        let bytes = std::fs::read(f)?;
        Ok(netscape_parse(&decode_cookie_file(&bytes)))
    }

    /// 读取某站点 cookie（Netscape 格式）。
    /// 用字节读 + [`decode_cookie_file`]：`read_to_string` 遇 GBK 会整段失败，
    /// cookie 明明在却报"没有 cookie"（下载侧表现为"需要登录"）；而直接走
    /// `exec::decode_text` 又会把"恰好是合法 UTF-8 的 GBK 字节"静默解成乱码。
    pub fn load_host(&self, host: &str) -> Result<Vec<CookieEntry>> {
        self.read_key(&site_key(host))
    }

    /// 已保存站点列表（按文件名排序，不含扩展名）。
    pub fn list_hosts(&self) -> Result<Vec<String>> {
        if !self.dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut hosts = Vec::new();
        for e in std::fs::read_dir(&self.dir)? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(host) = name.strip_suffix(".txt") {
                hosts.push(host.to_string());
            }
        }
        hosts.sort();
        Ok(hosts)
    }

    /// 删除某站点 cookie。
    pub fn delete_host(&self, host: &str) -> Result<()> {
        let f = self.file_for_key(&site_key(host));
        if f.exists() {
            std::fs::remove_file(f)?;
        }
        Ok(())
    }

    /// 把旧版按"精确 host"存下的文件并到注册域键下（启动时调用一次）。
    ///
    /// 旧版会留下 `www.youtube.com.txt`、`m.youtube.com.txt`、`youtu.be.txt` 等
    /// 同站多份文件；这里按 mtime 从旧到新合并（新值覆盖旧值），写入 `<注册域>.txt`
    /// 后删掉旧文件。返回合并过的站点数；已是新布局时返回 0，不做任何写入。
    pub fn migrate_legacy(&self) -> Result<usize> {
        if !self.dir.is_dir() {
            return Ok(0);
        }
        let mut groups: BTreeMap<String, Vec<(PathBuf, std::time::SystemTime)>> = BTreeMap::new();
        for e in std::fs::read_dir(&self.dir)? {
            let e = e?;
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(stem) = name.strip_suffix(".txt") else {
                continue;
            };
            if stem.ends_with(".tmp") || stem.contains('.') && stem.ends_with("tmp") {
                continue;
            }
            let mtime = e
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            groups
                .entry(site_key(stem))
                .or_default()
                .push((e.path(), mtime));
        }
        let mut migrated = 0usize;
        for (key, mut files) in groups {
            let target = self.file_for_key(&key);
            if files.len() == 1 && files[0].0 == target {
                continue;
            }
            files.sort_by_key(|(_, t)| *t);
            let mut merged: Vec<CookieEntry> = Vec::new();
            for (path, _) in &files {
                let bytes = std::fs::read(path)?;
                merged = merge_cookie_entries(merged, netscape_parse(&decode_cookie_file(&bytes)));
            }
            self.write_key(&key, &merged)?;
            for (path, _) in &files {
                if path != &target {
                    let _ = std::fs::remove_file(path);
                }
            }
            migrated += 1;
        }
        Ok(migrated)
    }

    /// 合并匹配候选域的 cookie（DL-06：精确 host → 父域/常见子域 → 姊妹域名互退）。
    ///
    /// 读失败**向上返回**，不当成"该站点没有 cookie"：静默降级会把
    /// "cookie 明明在、下载却报需要登录"变成无法排查的悬案。
    pub fn merged_entries(&self, host: &str) -> Result<Vec<CookieEntry>> {
        let mut entries: Vec<CookieEntry> = Vec::new();
        for h in cookie_candidates(host) {
            // 归一后通常只用第一个候选；旧版留下的 www/子域文件仍能在迁移前读到
            entries = merge_cookie_entries(entries, self.read_key(&h)?);
        }
        Ok(entries)
    }

    /// 为**某次任务**导出 cookie 文件（供 yt-dlp `--cookies`）。
    ///
    /// 这是纯读接口：库文件（`config/cookies/<host>.txt`）只读不改，合并结果写到
    /// 调用方给的任务私有路径。
    ///
    /// 旧实现把合并结果直接写回 `config/cookies/<host>.txt`，由此产生两个真实故障：
    /// 1) "读"带上了写副作用 —— 父域/姊妹域 cookie（如 `bilibili.com`、`twitter.com`
    ///    的）被永久合并进 `www.x.com.txt`，用户删过的 cookie 会"复活"；
    /// 2) 同一站点的第二个任务启动时截断第一个 yt-dlp 正在读的文件
    ///    （`fs::write` 先清空），表现为间歇性"需要登录"。
    pub fn export_for_task(&self, host: &str, dest: &Path) -> Result<Option<PathBuf>> {
        let entries = self.merged_entries(host)?;
        if entries.is_empty() {
            return Ok(None);
        }
        if let Some(dir) = dest.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(dest, netscape_format(&entries))?;
        Ok(Some(dest.to_path_buf()))
    }
}

/// 把 cookie 列表格式化成 Netscape 文本。
fn netscape_format(cookies: &[CookieEntry]) -> String {
    let mut out = String::from("# Netscape HTTP Cookie File\n");
    for c in cookies {
        if c.value.len() > MAX_COOKIE_VALUE_LEN {
            // 静默丢弃会让"登录了但还是需要登录"变得不可解释：至少要留下痕迹
            crate::log::warn(format!(
                "cookie {}（域 {}）超过 {} 字节上限，已跳过导出",
                c.name, c.domain, MAX_COOKIE_VALUE_LEN
            ));
            continue;
        }
        let (domain, include_sub) = if c.domain.starts_with('.') {
            (c.domain.as_str(), "TRUE")
        } else {
            (c.domain.as_str(), "FALSE")
        };
        let secure = if c.secure { "TRUE" } else { "FALSE" };
        let expires = match c.expires {
            Some(e) => format!("{}", e as i64),
            None => String::new(),
        };
        // 制表/换行/回车都会破坏 Netscape 行的字段结构，统一替换为空格
        let value = c.value.replace(['\t', '\n', '\r'], " ");
        // HttpOnly 用 `#HttpOnly_` 前缀标记（curl / yt-dlp / MozillaCookieJar
        // 的通行写法），与 netscape_parse 的识别对称，否则 http_only 标志在
        // 第一次保存后永久丢失
        let prefix = if c.http_only { "#HttpOnly_" } else { "" };
        out.push_str(&format!(
            "{}{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            prefix, domain, include_sub, c.path, secure, expires, c.name, value
        ));
    }
    out
}

/// 解码用户手工保存的 cookie 文件（记事本"ANSI" = 中文 Windows 的 GBK）。
///
/// [`crate::exec::decode_text`] 让 UTF-8 优先，这对子进程输出是对的，对这类文件
/// 却会静默翻车：汉字的 GBK 双字节里有一批同时是合法 UTF-8 二字节序列
/// （`值` = `D6 B5` → U+05B5），文件"读成功了"，cookie 值却是乱的，表现成
/// "明明登录了还是提示需要登录"，且日志里没有任何异常。
///
/// 判据用**文件形态**而不是通用字符集猜测：Netscape 格式正文按规范只有 ASCII，
/// 非 ASCII 只可能出现在 domain/path/name/value 四处，而中文站点的值就是中文。
/// 于是"所有非 ASCII 字符都落在 UTF-8 二字节区间，且按 GBK 解能出中日韩文字"
/// 就是被误读的 GBK 文件的特征，据此改判。
///
/// 代价：值里只有纯拉丁/西里尔/希伯来文字且其 UTF-8 字节恰好组成合法 GBK 汉字对
/// 时会误判。实践中 cookie 值是会话令牌（ASCII），这个组合不会出现；反过来
/// 若把它做成无条件 GBK 优先，UTF-8 保存的中文 cookie 就会坏掉（两边都有实测
/// 用例，见 tests）。
fn decode_cookie_file(bytes: &[u8]) -> String {
    let as_text = crate::exec::decode_text(bytes);
    if !only_two_byte_band(&as_text) {
        return as_text;
    }
    let (gbk, _, had_errors) = encoding_rs::GBK.decode(bytes);
    if !had_errors && has_cjk(&gbk) {
        return gbk.into_owned();
    }
    as_text
}

/// 非 ASCII 字符是否**全部**落在 U+0080..U+07FF（UTF-8 二字节序列的取值区间）。
/// 出现三/四字节字符（汉字本身、emoji）就说明这份文本不可能是"GBK 被误读"的产物。
fn only_two_byte_band(s: &str) -> bool {
    let mut saw_non_ascii = false;
    for c in s.chars() {
        let u = c as u32;
        if u < 0x80 {
            continue;
        }
        if u > 0x7FF {
            return false;
        }
        saw_non_ascii = true;
    }
    saw_non_ascii
}

/// 是否含中日韩文字：基本汉字 U+4E00..U+9FFF、扩展 A U+3400..U+4DBF、
/// 兼容汉字 U+F900..U+FAFF、假名 U+3040..U+30FF、CJK 标点 U+3000..U+303F、
/// 全角形式 U+FF00..U+FFEF。GBK 正确解出中文时必定命中其中之一。
fn has_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c as u32,
            0x3000..=0x30FF
                | 0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xF900..=0xFAFF
                | 0xFF00..=0xFFEF
        )
    })
}

/// 从 Netscape 文本解析 cookie 列表。
fn netscape_parse(s: &str) -> Vec<CookieEntry> {
    let mut out = Vec::new();
    for raw in s.lines() {
        // 真注释行（以 # 开头且非 HttpOnly 标记）跳过。curl / Python
        // MozillaCookieJar / yt-dlp 用 `#HttpOnly_` 前缀标记 HttpOnly cookie，
        // 浏览器导出的会话 cookie（YouTube SID/HSID、B 站 SESSDATA）恰恰全是
        // HttpOnly —— 若当注释整条丢弃，导入后就只剩 JS 可见的几条，
        // "有 N 条 cookie"却仍然未登录。
        let raw = raw.trim();
        let (line, http_only) = if let Some(rest) = raw.strip_prefix("#HttpOnly_") {
            (rest.trim(), true)
        } else if raw.is_empty() || raw.starts_with('#') {
            continue;
        } else {
            (raw, false)
        };
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 7 {
            continue;
        }
        let domain = parts[0].to_string();
        let include_sub = parts[1] == "TRUE";
        let path = parts[2].to_string();
        let secure = parts[3] == "TRUE";
        let expires = if parts[4].is_empty() {
            None
        } else {
            parts[4].parse::<f64>().ok()
        };
        let name = parts[5].to_string();
        let value = parts[6].to_string();
        out.push(CookieEntry {
            name,
            value,
            domain: if include_sub && !domain.starts_with('.') {
                format!(".{}", domain)
            } else {
                domain
            },
            path,
            expires,
            http_only,
            secure,
        });
    }
    out
}

/// 从 URL 中提取 HOST（小写，去端口）。
pub fn host_from_url(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    Some(u.host_str()?.to_lowercase())
}

/// 文件名安全化（host 中不允许的字符替换，并把字母统一小写）。
///
/// 小写化保证"存/删/取"用同一文件名：`host_from_url` 已返回小写，但 `save_host`/
/// `list_hosts`/`delete_host` 的外部入参未必，大小写不一致会生成两份文件、匹配落空。
pub fn sanitize_host(host: &str) -> String {
    host.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else if c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// 归一键：把任意 host 收拢到"一个站点一份 Cookie"的注册域。
///
/// - `youtu.be` / `m.youtube.com` / `www.youtube.com` → `youtube.com`
/// - `twitter.com` → `x.com`（姊妹站用同一份登录态）
/// - 通用域名取 eTLD+1（`cdn.example.co.uk` → `example.co.uk`）；
///   IP、localhost、单标签主机原样保留。
///
/// 存、取、删、迁移共用这一个函数，保证"一个站点只有一份文件"。
pub fn site_key(host: &str) -> String {
    let h = host.trim().trim_matches('.').to_ascii_lowercase();
    if h.is_empty() {
        return h;
    }
    let base = registrable_domain(&h);
    match base.as_str() {
        "youtu.be" => "youtube.com".into(),
        "twitter.com" => "x.com".into(),
        _ => base,
    }
}

/// 常见两级公共后缀（不引整份 PSL：只列本站实际会碰到的 ccTLD 变体）。
const MULTI_LABEL_SUFFIXES: &[&str] = &[
    "co.uk", "org.uk", "ac.uk", "gov.uk", "com.cn", "net.cn", "org.cn", "gov.cn", "edu.cn",
    "com.hk", "com.tw", "com.sg", "com.au", "net.au", "co.jp", "co.kr", "co.nz", "co.za",
    "co.in", "com.br", "com.mx", "com.ar", "com.tr", "com.ru", "co.il", "com.vn", "com.my",
    "com.id", "co.id", "co.th", "com.ph", "com.pk", "com.sa", "com.eg", "com.ua", "com.pl",
];

/// 取可注册域（eTLD+1）。IP 字面量与单标签主机不裁剪。
fn registrable_domain(host: &str) -> String {
    let bare = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    if bare.parse::<std::net::IpAddr>().is_ok() {
        return bare.to_string();
    }
    let labels: Vec<&str> = bare.split('.').filter(|l| !l.is_empty()).collect();
    if labels.len() <= 2 {
        return bare.to_string();
    }
    let last2 = format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1]);
    let take = if MULTI_LABEL_SUFFIXES.contains(&last2.as_str()) { 3 } else { 2 };
    if labels.len() < take {
        return bare.to_string();
    }
    labels[labels.len() - take..].join(".")
}

/// Cookie 读取候选：注册域键优先，附带原 host 与旧的 `www.` 变体（兼容迁移前的文件）。
pub fn cookie_candidates(host: &str) -> Vec<String> {
    let raw = host.trim().trim_matches('.').to_ascii_lowercase();
    let key = site_key(&raw);
    let mut out = vec![key.clone()];
    let mut push = |s: String| {
        if !s.is_empty() && !out.contains(&s) {
            out.push(s);
        }
    };
    push(raw.clone());
    // 旧版把裸域存成 www.*（如 www.youtube.com.txt），迁移前仍要能读到
    if !raw.starts_with("www.") {
        push(format!("www.{raw}"));
    }
    out
}

/// 合并 cookie：同名 + 同域 + 同路径视为同一条，后者覆盖前者。
fn merge_cookie_entries(
    mut base: Vec<CookieEntry>,
    incoming: Vec<CookieEntry>,
) -> Vec<CookieEntry> {
    for c in incoming {
        match base
            .iter()
            .position(|e| e.name == c.name && e.domain == c.domain && e.path == c.path)
        {
            Some(i) => base[i] = c,
            None => base.push(c),
        }
    }
    base
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn ck(name: &str, value: &str, domain: &str) -> CookieEntry {
        CookieEntry {
            name: name.into(),
            value: value.into(),
            domain: domain.into(),
            path: "/".into(),
            expires: None,
            http_only: true,
            secure: true,
        }
    }

    #[test]
    fn host_from_url_works() {
        assert_eq!(
            host_from_url("https://www.BiLiBiLi.com/video/BV1xx?a=1").as_deref(),
            Some("www.bilibili.com")
        );
        assert_eq!(
            host_from_url("https://x.com/status/1").as_deref(),
            Some("x.com")
        );
        assert!(host_from_url("not a url").is_none());
    }

    #[test]
    fn site_key_normalizes_registrable_domain() {
        assert_eq!(site_key("www.bilibili.com"), "bilibili.com");
        assert_eq!(site_key("space.bilibili.com"), "bilibili.com");
        assert_eq!(site_key("m.youtube.com"), "youtube.com");
        assert_eq!(site_key("youtu.be"), "youtube.com");
        assert_eq!(site_key("www.twitter.com"), "x.com");
        assert_eq!(site_key("twitter.com"), "x.com");
        assert_eq!(site_key("cdn.example.co.uk"), "example.co.uk");
        assert_eq!(site_key("127.0.0.1"), "127.0.0.1");
        assert_eq!(site_key("localhost"), "localhost");
    }

    #[test]
    fn candidates_key_first_then_legacy_variants() {
        let c = cookie_candidates("www.bilibili.com");
        assert_eq!(c[0], "bilibili.com");
        assert!(c.contains(&"www.bilibili.com".to_string()));
        // 短链与主站归一到同一份
        assert_eq!(cookie_candidates("youtu.be")[0], "youtube.com");
        assert_eq!(cookie_candidates("twitter.com")[0], "x.com");
        // 去重
        assert_eq!(
            c.len(),
            c.iter().collect::<std::collections::HashSet<_>>().len()
        );
    }

    #[test]
    fn save_merges_same_site_into_one_file() {
        let root = tempdir().unwrap();
        let store = CookieStore::new(root.path().join("cookies"));
        store
            .save_host("youtube.com", vec![ck("SID", "v1", ".youtube.com")])
            .unwrap();
        store
            .save_host("www.youtube.com", vec![ck("VISITOR", "v2", "youtube.com")])
            .unwrap();
        // 整站只有一份文件
        assert_eq!(store.list_hosts().unwrap(), vec!["youtube.com".to_string()]);
        // 短链域名取到同一份
        assert_eq!(store.load_host("youtu.be").unwrap().len(), 2);
        assert_eq!(store.load_host("m.youtube.com").unwrap().len(), 2);
        // 任一别名删除都命中同一文件
        store.delete_host("youtu.be").unwrap();
        assert!(store.list_hosts().unwrap().is_empty());
    }

    #[test]
    fn migrate_legacy_folds_old_host_files() {
        let root = tempdir().unwrap();
        let dir = root.path().join("cookies");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("youtube.com.txt"),
            netscape_format(&[ck("SID", "old", ".youtube.com")]),
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(
            dir.join("www.youtube.com.txt"),
            netscape_format(&[ck("VISITOR", "v2", "youtube.com")]),
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        // 最新的一份里 SID 已换值：合并应按 mtime 新值覆盖旧值
        std::fs::write(
            dir.join("youtu.be.txt"),
            netscape_format(&[ck("SID", "new", ".youtube.com")]),
        )
        .unwrap();
        let store = CookieStore::new(&dir);
        assert_eq!(store.migrate_legacy().unwrap(), 1);
        assert_eq!(store.list_hosts().unwrap(), vec!["youtube.com".to_string()]);
        let entries = store.load_host("youtube.com").unwrap();
        assert_eq!(entries.len(), 2);
        let sid = entries.iter().find(|c| c.name == "SID").unwrap();
        assert_eq!(sid.value, "new");
        // 再次迁移不做事
        assert_eq!(store.migrate_legacy().unwrap(), 0);
    }

    #[test]
    fn candidates_use_registrable_domain_under_cc_tld() {
        let c = cookie_candidates("cdn.example.co.uk");
        assert_eq!(c[0], "example.co.uk");
        assert!(!c.contains(&"co.uk".to_string()));
        assert!(!c.contains(&"uk".to_string()));
    }


    #[test]
    fn save_load_delete_roundtrip() {
        let root = tempdir().unwrap();
        let store = CookieStore::new(root.path().join("cookies"));
        store
            .save_host("youtube.com", vec![ck("SID", "abc", ".youtube.com")])
            .unwrap();
        assert_eq!(store.list_hosts().unwrap(), vec!["youtube.com".to_string()]);
        let loaded = store.load_host("youtube.com").unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "SID");
        store.delete_host("youtube.com").unwrap();
        assert!(store.list_hosts().unwrap().is_empty());
    }

    #[test]
    fn merged_entries_keep_distinct_cookie_paths() {
        let root = tempdir().unwrap();
        let store = CookieStore::new(root.path().join("cookies"));
        let mut root_cookie = ck("SID", "root", ".example.com");
        root_cookie.path = "/".into();
        let mut api_cookie = ck("SID", "api", ".example.com");
        api_cookie.path = "/api".into();
        store
            .save_host("example.com", vec![root_cookie, api_cookie])
            .unwrap();
        let entries = store.merged_entries("example.com").unwrap();
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn export_netscape_merges_and_formats() {
        let root = tempdir().unwrap();
        let store = CookieStore::new(root.path().join("cookies"));
        store
            .save_host("youtube.com", vec![ck("SID", "v1", ".youtube.com")])
            .unwrap();
        // host-only cookie（无前导点）应输出 FALSE；同站再存是并集，不是覆盖
        store
            .save_host("www.youtube.com", vec![ck("VISITOR", "v2", "youtube.com")])
            .unwrap();
        let dest = root.path().join("temp/task/cookies.txt");
        let out = store.export_for_task("youtu.be", &dest).unwrap();
        assert!(out.is_some());
        let text = std::fs::read_to_string(out.unwrap()).unwrap();
        assert!(text.contains(".youtube.com\tTRUE\t/\tTRUE\t\tSID\tv1"));
        assert!(text.contains("youtube.com\tFALSE\t/\tTRUE\t\tVISITOR\tv2"));
        // 纯读接口：导出不得改写库文件；且只存在归一后的那一份
        let lib = std::fs::read_to_string(root.path().join("cookies/youtube.com.txt")).unwrap();
        assert!(lib.contains("SID") && lib.contains("VISITOR"), "{lib}");
        assert!(!root.path().join("cookies/www.youtube.com.txt").exists());
    }

    #[test]
    fn export_netscape_session_cookie_empty_expires() {
        let root = tempdir().unwrap();
        let store = CookieStore::new(root.path().join("cookies"));
        // expires=None（会话 cookie）：expires 字段必须为空，不能是 0
        store
            .save_host("example.com", vec![ck("SESS", "v", ".example.com")])
            .unwrap();
        let dest = root.path().join("temp/task/cookies.txt");
        let out = store.export_for_task("example.com", &dest).unwrap();
        let text = std::fs::read_to_string(out.unwrap()).unwrap();
        assert!(text.contains("\tTRUE\t/\tTRUE\t\tSESS\tv"), "got: {text}");
        assert!(!text.contains("TRUE\t0\tSESS"));
    }

    #[test]
    fn export_netscape_none_when_empty() {
        let root = tempdir().unwrap();
        let store = CookieStore::new(root.path().join("cookies"));
        let dest = root.path().join("temp/task/cookies.txt");
        assert!(store.export_for_task("nope.com", &dest).unwrap().is_none());
        // 没有任何 cookie 时不应创建空文件
        assert!(!dest.exists());
    }

    #[test]
    fn gbk_cookie_file_still_readable() {
        // 用户在记事本里另存为 ANSI（中文 Windows 即 GBK）后仍要能读出 cookie
        let root = tempdir().unwrap();
        let dir = root.path().join("cookies");
        std::fs::create_dir_all(&dir).unwrap();
        let line = "# Netscape HTTP Cookie File\n.example.com\tTRUE\t/\tTRUE\t\tSESS\t值\n";
        let (gbk, _, _) = encoding_rs::GBK.encode(line);
        std::fs::write(dir.join("example.com.txt"), gbk.as_ref()).unwrap();
        let store = CookieStore::new(&dir);
        let loaded = store.load_host("example.com").unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "SESS");
        assert_eq!(loaded[0].value, "值");
    }

    /// 只换编码、其余一律与上面那条测试同形的 cookie 行（保证两边可比）。
    fn sess_line(value: &str) -> String {
        format!("# Netscape HTTP Cookie File\n.example.com\tTRUE\t/\tTRUE\t\tSESS\t{value}\n")
    }

    fn write_cookie_file(dir: &Path, bytes: &[u8]) {
        std::fs::write(dir.join("example.com.txt"), bytes).unwrap();
    }

    fn load_value(dir: &Path) -> Vec<CookieEntry> {
        CookieStore::new(dir).load_host("example.com").unwrap()
    }

    #[test]
    fn utf8_cookie_file_is_not_rewritten_as_gbk() {
        // 与 GBK 那条互为反向：改判必须有依据，不能一律偏向 GBK，
        // 否则"记事本另存为 UTF-8"这条路径反而坏掉
        let root = tempdir().unwrap();
        let dir = root.path().join("cookies");
        std::fs::create_dir_all(&dir).unwrap();
        write_cookie_file(&dir, sess_line("值").as_bytes());
        let loaded = load_value(&dir);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].value, "值");
    }

    #[test]
    fn multi_char_gbk_cookie_file_readable() {
        // 多个汉字时字节流通常不再是合法 UTF-8，走的是 decode_text 的 GBK 分支；
        // 与单字（歧义分支）两条路径都要通
        let root = tempdir().unwrap();
        let dir = root.path().join("cookies");
        std::fs::create_dir_all(&dir).unwrap();
        let line = sess_line("学习近值");
        let gbk = encoding_rs::GBK.encode(line.as_str()).0.to_vec();
        write_cookie_file(&dir, &gbk);
        assert_eq!(load_value(&dir)[0].value, "学习近值");
    }

    #[test]
    fn utf16_and_bom_cookie_files_readable() {
        let root = tempdir().unwrap();
        let dir = root.path().join("cookies");
        std::fs::create_dir_all(&dir).unwrap();
        let line = sess_line("值");

        // UTF-8 BOM：记事本"UTF-8"另存在 Win10 1903+ 默认带 BOM
        let mut bom8 = vec![0xEF, 0xBB, 0xBF];
        bom8.extend_from_slice(line.as_bytes());
        write_cookie_file(&dir, &bom8);
        assert_eq!(load_value(&dir)[0].value, "值");

        // UTF-16LE：PowerShell 的 `>` 重定向默认产物
        let mut le: Vec<u8> = vec![0xFF, 0xFE];
        le.extend(line.encode_utf16().flat_map(|u| u.to_le_bytes()));
        write_cookie_file(&dir, &le);
        assert_eq!(load_value(&dir)[0].value, "值");

        // UTF-16BE
        let mut be: Vec<u8> = vec![0xFE, 0xFF];
        be.extend(line.encode_utf16().flat_map(|u| u.to_be_bytes()));
        write_cookie_file(&dir, &be);
        assert_eq!(load_value(&dir)[0].value, "值");
    }

    #[test]
    fn ascii_cookie_file_is_untouched() {
        // 绝大多数真实 cookie 全是 ASCII：这条守住了改判逻辑不去动正常文件
        let root = tempdir().unwrap();
        let dir = root.path().join("cookies");
        std::fs::create_dir_all(&dir).unwrap();
        write_cookie_file(&dir, sess_line("CAISxgJ1q6Ft5B2yfSjIr5bK").as_bytes());
        let loaded = load_value(&dir);
        assert_eq!(loaded[0].value, "CAISxgJ1q6Ft5B2yfSjIr5bK");
        assert_eq!(loaded[0].domain, ".example.com");
    }

    #[test]
    fn gbk_misread_signature_is_detected() {
        // 歧义的来源：值 的 GBK 编码 D6 B5 同时是合法 UTF-8 的 U+05B5
        assert_eq!(std::str::from_utf8(&[0xD6, 0xB5]).unwrap(), "\u{5b5}");
        assert!(only_two_byte_band("\u{5b5}"));
        assert!(!only_two_byte_band("值")); // 三字节汉字不是这个特征
        assert!(!only_two_byte_band("pure ascii"));
        assert!(has_cjk("值"));
        assert!(!has_cjk("\u{5b5}"));
    }
}
