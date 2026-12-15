//! ytdlp-core：平台无关核心层（可单元测试，不依赖 GUI / 外部进程）。
//!
//! 对应需求文档 §7 数据模型与 §3.7 目录存储约定：
//! - `model`：统一列表条目 MediaItem 与状态机
//! - `config`：config.json（用户设置，原子写，损坏回退默认）
//! - `history`：history.json（列表/队列/历史持久化）
//! - `paths`：exe 同级目录约定（config/ temp/ tools/ logs/）
//!
//! 设计原则（§1.3）：核心逻辑与界面分离；失败安全（不破坏原文件）；
//! JSON 原子写（临时文件 + rename）；列表即工作台。

pub mod cli;
pub mod config;
pub mod cookies;
pub mod download;
pub mod exec;
pub mod history;
pub mod log;
pub mod merge;
pub mod model;
pub mod paths;
pub mod probe;
pub mod thumbs;
pub mod timefmt;
pub mod tool_download;
pub mod transcode;
pub mod worker;

pub use model::{transition, ItemKind, MediaItem, RotAngle, Status};

/// 核心层统一错误类型。
#[derive(Debug, thiserror::Error)]
pub enum CoreError {
    #[error("I/O 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON 序列化/反序列化错误: {0}")]
    Json(#[from] serde_json::Error),
    #[error("非法状态迁移: {from:?} -> {to:?}")]
    InvalidTransition { from: Status, to: Status },
    #[error("配置损坏: {0}")]
    ConfigCorrupt(String),
    #[error("任务已取消")]
    Cancelled,
    /// 业务层的失败说明（已经组织成人话，直接展示）。
    #[error("{0}")]
    Message(String),
    #[error("进程执行超时（{program}，超过 {secs} 秒被终止）")]
    Timeout { program: String, secs: u64 },
    #[error("{}", process_failure_message(program, *code, stderr))]
    ProcessFailed {
        program: String,
        code: Option<i32>,
        stderr: String,
    },
}

pub type Result<T> = std::result::Result<T, CoreError>;

/// 子进程失败的用户可读描述：不暴露 `Some(7)` 这类 Rust 调试形态。
///
/// 错误输出为空时不再留一个空洞的 `stderr=`，而是明确告诉用户去哪儿看
/// （条目日志里有完整命令行与上下文）；有输出时原样附上，避免二次猜测。
fn process_failure_message(program: &str, code: Option<i32>, stderr: &str) -> String {
    let code_txt = match code {
        Some(c) => format!("退出码 {c}"),
        None => "未取得退出码".to_string(),
    };
    let detail = stderr.trim();
    if detail.is_empty() {
        format!(
            "进程执行失败（{program}，{code_txt}）：程序未输出错误信息，请查看该条目的日志（含完整命令行与上下文输出）"
        )
    } else {
        // 极端情况下 stderr 可能是几十 MB 的日志，截断避免把历史记录撑爆
        let capped: String = detail.chars().take(4000).collect();
        format!("进程执行失败（{program}，{code_txt}）：{capped}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_failure_message_never_shows_some() {
        let e = CoreError::ProcessFailed {
            program: "yt-dlp".into(),
            code: Some(7),
            stderr: String::new(),
        };
        let s = e.to_string();
        assert!(s.contains("退出码 7"), "{s}");
        assert!(!s.contains("Some("), "{s}");
        assert!(s.contains("日志"), "{s}");
    }

    #[test]
    fn process_failure_message_keeps_stderr() {
        let e = CoreError::ProcessFailed {
            program: "yt-dlp".into(),
            code: Some(1),
            stderr: "ERROR: Video unavailable".into(),
        };
        let s = e.to_string();
        assert!(s.contains("ERROR: Video unavailable"), "{s}");
        assert!(s.contains("退出码 1"), "{s}");
    }
}
