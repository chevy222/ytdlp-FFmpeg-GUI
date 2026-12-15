//! 站点 Cookie 管理命令（设置-Cookie 页）；登录窗经 `save_cookies_inner` 直接调用（不走 IPC）。

use super::{ensure_main_window, err_string, CmdResult};
use crate::state::AppState;
use tauri::{AppHandle, Emitter, Manager};
use ytdlp_core::cookies::CookieStore;

#[tauri::command(async)]
pub fn list_cookies(
    app: AppHandle,
    win: tauri::WebviewWindow,
) -> CmdResult<Vec<serde_json::Value>> {
    ensure_main_window(&win)?;
    let state = app.state::<AppState>();
    let store = CookieStore::new(state.paths.cookies_dir());
    let mut out = Vec::new();
    for host in store.list_hosts().map_err(err_string)? {
        let count = store.load_host(&host).map_err(err_string)?.len();
        out.push(serde_json::json!({ "host": host, "count": count }));
    }
    Ok(out)
}

/// 保存 cookie 的核心逻辑（无窗口守卫，供 Rust 内部直接调用）。
///
/// `handle_login_done` 从登录窗上下文调用此函数——登录窗的 webview label
/// 不是 `main`，不能走命令层的 `ensure_main_window` 守卫；因此该能力不暴露
/// 为 IPC 命令，避免登录窗内的第三方页面覆写任意 host 的 cookie。
pub(crate) fn save_cookies_inner(
    app: &AppHandle,
    host: &str,
    cookies: Vec<ytdlp_core::cookies::CookieEntry>,
) -> CmdResult<()> {
    let state = app.state::<AppState>();
    let store = CookieStore::new(state.paths.cookies_dir());
    // 存到注册域键（youtube.com / x.com）；站内各子域共用一份
    store.save_host(host, cookies).map_err(err_string)?;
    let _ = app.emit("cookies:changed", ytdlp_core::cookies::site_key(host));
    Ok(())
}

#[tauri::command(async)]
pub fn delete_cookie(app: AppHandle, win: tauri::WebviewWindow, host: String) -> CmdResult<()> {
    ensure_main_window(&win)?;
    let state = app.state::<AppState>();
    // 与 save_cookies_inner 同口径：按注册域归一后删除，传子域/短链也能命中
    // （否则 delete_host 见文件不存在直接返回 Ok，用户以为删掉了、实际还在）。
    let store = CookieStore::new(state.paths.cookies_dir());
    store.delete_host(&host).map_err(err_string)?;
    let _ = app.emit("cookies:changed", ytdlp_core::cookies::site_key(&host));
    Ok(())
}
