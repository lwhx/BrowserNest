//! 非 C 盘受控日志初始化模块（严格写入 `<data_root>\logs`，不落 C 盘）。

use std::path::Path;
pub use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;

/// 初始化写入 `<logs_dir>` 的按天滚动文件日志，返回需在进程生命周期内保活的守卫
pub fn init_file_logging(logs_dir: &Path) -> Option<WorkerGuard> {
    let _ = std::fs::create_dir_all(logs_dir);
    let file_appender = tracing_appender::rolling::daily(logs_dir, "browsernest.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(file_appender);

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(non_blocking)
        .try_init();

    Some(guard)
}
