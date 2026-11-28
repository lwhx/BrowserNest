//! 受控文件日志初始化与自动滚动清理模块（严格写入 `<exe目录>\data\logs`）。

use std::path::Path;
use std::time::{Duration, SystemTime};
pub use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;

/// 默认日志最长保留天数（自动清理超期历史日志，防止无限占盘，Bug 18）
const LOG_RETENTION_DAYS: u64 = 14;

/// 清理超过保留天数的历史滚动日志文件（仅匹配 `browsernest.log.*`）
pub fn cleanup_old_logs(logs_dir: &Path, retention_days: u64) {
    let Ok(entries) = std::fs::read_dir(logs_dir) else {
        return;
    };
    let max_age = Duration::from_secs(retention_days.saturating_mul(86_400));
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with("browsernest.log") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if let Ok(modified) = meta.modified() {
            if let Ok(age) = now.duration_since(modified) {
                if age > max_age {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
}

/// 初始化写入 `<logs_dir>` 的按天滚动文件日志，返回需在进程生命周期内保活的守卫。
/// 若全局订阅器已初始化过（`try_init()` 返回 `Err`），直接返回 `None` 绝不替换原有守卫（Bug 15）。
pub fn init_file_logging(logs_dir: &Path) -> Option<WorkerGuard> {
    let _ = std::fs::create_dir_all(logs_dir);
    cleanup_old_logs(logs_dir, LOG_RETENTION_DAYS);
    let file_appender = tracing_appender::rolling::daily(logs_dir, "browsernest.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(non_blocking)
        .try_init()
        .is_ok()
    {
        Some(guard)
    } else {
        // 全局订阅器已存在，不返回新守卫以免上层覆盖原守卫导致原日志写入线程被 Drop 停机
        drop(guard);
        None
    }
}
