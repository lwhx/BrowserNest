//! 核心业务调度器：统一管理环境增删改查、单开互斥启动、受控 CDP 探活、优雅关闭、回收站与快捷方式。

use crate::brave::{
    detect_brave, seed_brave_preferences, sync_profile_downloads_directory,
    update_stopped_profile_preferences, validate_brave_executable,
};
use crate::cdp::{
    build_cdp_url, is_local_port_in_use, probe_verified_cdp_version, send_cdp_browser_close,
    CdpPortPool, CdpPortReservation, CDP_PORT_OFFSETS,
};
use crate::db::{Database, ProfilePageQuery, ProfileRow, ProfileSortOrder, SessionRow};
use crate::error::{CoreError, CoreResult};
use crate::ipc_registry::{BeginDecision, IpcRequestRegistry};
use crate::lease::{RuntimeLeaseGuard, TaskLeaseManager};
use crate::process::{
    activate_window, current_windows_session_id, enumerate_current_session_brave_processes,
    find_main_processes_for_profile, find_visible_top_level_windows,
    is_verified_brave_main, send_graceful_close_to_pid, spawn_detached_no_inherit,
    BraveExitHandle, BraveProcessInfo,
    has_unidentified_brave, process_uses_profile_dir, unique_profile_main, ProcessIdentity,
};
use crate::storage::{
    check_no_reparse_points_in_ancestors, get_free_space_bytes, normalize_path_for_compare, validate_trash_entry_name,
    relative_trash_target, to_extended_path, VerifiedStorage,
};
use crate::system::{
    backup_user_data_to_zip, build_backup_filename, clear_brave_regenerable_cache,
    compute_dir_size_bytes, create_brave_desktop_shortcut, get_auto_start_enabled,
    list_rollback_snapshots, prune_old_backups_for_profile, recover_interrupted_restore,
    resolve_validated_rollback_snapshot, set_auto_start_enabled, stage_zip_for_restore,
};
use crate::validation::{
    classify_account_platform, validate_and_normalize_name, validate_cdp_port, validate_ipc_request_id,
    validate_optional_notes, validate_optional_search_query, validate_optional_theme_color,
    validate_uuid, AccountPlatform,
};
use browsernest_protocol::{
    ActivityLogEntry, BackupRestoreResult, BackupResult, BraveInstallation, CacheCleanResult,
    CliProfilePage, CliProfileSummary, CloseResult, DeleteResult, DiskSizeStatus, ErrorCode,
    ErrorProfileAction, IpcRequest, IpcResponse, LeaseInfo, LeasePublicInfo, OpenAction,
    OpenResult, ProfileDetail, ProfileDetailPage, ProfileLifecycle, ProfileOpenSummary, ProfileStatus,
    PurgeResult, RestoreResult, RollbackSnapshot, SnapshotPurgeResult, StorageInfo, TrashedProfile,
    CDP_LOOPBACK_HOST, MAX_FRAME_SIZE, MAX_LIST_PROFILES, PROTOCOL_VERSION,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub mod disk_usage;
pub mod runtime_monitor;
mod storage_lifecycle;
use storage_lifecycle::DataReplacement;
pub use disk_usage::{DiskUsageMetrics, DiskUsageService, DiskUsageSnapshot, SizeEventSink};
pub use runtime_monitor::{
    RuntimeEventSink, RuntimeMonitor, RuntimeMonitorMetrics, RuntimeSnapshot, RuntimeSnapshotTable,
    DEFAULT_SNAPSHOT_MAX_AGE,
};

#[derive(Default)]
pub struct GuiProfileFilters<'a> {
    pub search: Option<&'a str>,
    pub status: Option<&'a str>,
    pub platform: Option<AccountPlatform>,
}

fn account_platforms_for_profiles(items: &[ProfileDetail]) -> HashMap<String, AccountPlatform> {
    items
        .iter()
        .flat_map(|item| &item.accounts)
        .filter_map(|label| classify_account_platform(label).map(|platform| (label.clone(), platform)))
        .collect()
}

fn remove_historical_cdp_urls(summaries: &mut HashMap<String, ProfileOpenSummary>) {
    for summary in summaries.values_mut() {
        let port_suffix = summary.detail.rsplit_once("（CDP http://127.0.0.1:");
        if let Some((detail, _)) = port_suffix.filter(|(_, tail)| {
            tail.strip_suffix('）').is_some_and(|port| port.parse::<u16>().is_ok())
        }) {
            summary.detail.truncate(detail.len());
        }
    }
}

/// 浏览器启动及 CDP 就绪等待上限（20 秒）
const LAUNCH_WAIT_TIMEOUT: Duration = Duration::from_secs(20);

/// 零分配流式 JSON 字节计数写入器：超过 `max_bytes` 立即中断序列化，避免分配近 1 MiB 临时缓冲区
struct BoundedByteCounter {
    written: usize,
    max_bytes: usize,
    exceeded: bool,
}

impl std::io::Write for BoundedByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let next = self.written.saturating_add(buf.len());
        if next > self.max_bytes {
            self.exceeded = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "json payload exceeded max byte limit",
            ));
        }
        self.written = next;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// 流式核验 JSON 序列化体积是否不超过 `max_bytes`（零堆内存复制）
fn check_json_byte_limit<T: serde::Serialize>(val: &T, max_bytes: usize) -> CoreResult<()> {
    let mut counter = BoundedByteCounter {
        written: 0,
        max_bytes,
        exceeded: false,
    };
    match serde_json::to_writer(&mut counter, val) {
        Ok(()) => Ok(()),
        Err(_) if counter.exceeded => Err(CoreError::new(
            ErrorCode::ResponseTooLarge,
            format!(
                "列表响应体积超过 {max_bytes} 字节（1 MiB 协议帧安全上限），请调小 --limit（如 --limit 50）或配合 --search / --cursor 分页查询。"
            ),
        )),
        Err(e) => Err(CoreError::from(e)),
    }
}

/// 退出核验的总时间，包括发送关闭请求的时间。
const CLOSE_WAIT_TIMEOUT: Duration = Duration::from_secs(20);

const CLOSE_METHOD_GRACE: Duration = Duration::from_secs(2);

/// Wait for the original process after each asynchronous request. CDP is also
/// retried after WM_CLOSE, which may dismiss a window without exiting Brave.
fn request_brave_exit(
    port: Option<u16>,
    mut send_cdp: impl FnMut(u16) -> bool,
    close_windows: impl FnOnce() -> bool,
    mut wait_for_exit: impl FnMut(Duration) -> CoreResult<bool>,
) -> CoreResult<(bool, bool)> {
    if wait_for_exit(Duration::ZERO)? {
        return Ok((true, false));
    }
    let cdp_sent = port.is_some_and(&mut send_cdp);
    if wait_for_exit(if cdp_sent { CLOSE_METHOD_GRACE } else { Duration::ZERO })? {
        return Ok((true, cdp_sent));
    }
    let window_sent = close_windows();
    if wait_for_exit(if window_sent { CLOSE_METHOD_GRACE } else { Duration::ZERO })? {
        return Ok((true, cdp_sent || window_sent));
    }
    let retried_cdp = port.is_some_and(&mut send_cdp);
    let sent = cdp_sent || window_sent || retried_cdp;
    let exited = wait_for_exit(if sent { CLOSE_WAIT_TIMEOUT } else { Duration::ZERO })?;
    Ok((exited, sent))
}

/// 关键操作专用的单次实时进程核验结果（绝不替代统一查询快照）
#[derive(Debug, Clone)]
struct LocalRuntimeCheck {
    status: ProfileStatus,
    main_proc: Option<BraveProcessInfo>,
    cdp_port: Option<u16>,
    cdp_url: Option<String>,
    ws_endpoint: Option<String>,
}

/// 单实例核心管理器
pub struct CoreManager {
    storage: VerifiedStorage,
    db: Arc<Database>,
    /// 启停与写操作串行锁，防止 GUI 与 CLI 并发操作冲突
    op_lock: Mutex<()>,
    /// 独立环境磁盘体积后台统计与缓存服务（列表查询零同步扫盘）
    disk_usage: Arc<DiskUsageService>,
    /// 统一浏览器运行状态监控服务（单核心实例唯一监控线程 + 进程索引 + 身份绑定 CDP 缓存）
    runtime_monitor: Arc<RuntimeMonitor>,
    /// 持久化 AI 任务独占租约管理器
    leases: TaskLeaseManager,
    /// 并发安全 IPC 请求去重与状态注册表
    ipc_registry: IpcRequestRegistry,
    cdp_ports: CdpPortPool,
}

impl CoreManager {
    /// 基于已核验的数据根目录创建核心管理器，并自动执行未决操作恢复
    pub fn new(storage: VerifiedStorage) -> CoreResult<Self> {
        let manager = Self::open_for_rebind(storage)?;
        manager.recover_storage_operations()?;
        Ok(manager)
    }

    /// Assemble the core before publishing a changed locator. Filesystem recovery starts after publication.
    pub fn open_for_rebind(storage: VerifiedStorage) -> CoreResult<Self> {
        {
            let conn = Database::open_read_only(&storage.db_path())?;
            Database::validate_metadata_schema(&conn)?;
            if Database::read_setting(&conn, "storage_installation_id")?.is_some_and(|id| id != storage.locator.installation_id) {
                return Err(CoreError::new(ErrorCode::StorageIdMismatch, "数据库与 Brave 数据根身份不一致。"));
            }
        }
        let db = Arc::new(Database::open_existing(&storage.db_path())?);
        if let Some(bound) = db.get_setting("storage_installation_id")? {
            if bound != storage.locator.installation_id {
                return Err(CoreError::new(ErrorCode::StorageIdMismatch, "数据库与 Brave 数据根身份不一致。"));
            }
        } else {
            for row in db.list_active_profiles()? {
                let prefs = storage.profile_user_data_dir(&row.id).join("Default").join("Preferences");
                if !prefs.is_file() {
                    return Err(CoreError::new(ErrorCode::StorageIdMismatch, format!("数据根缺少环境 {}，拒绝绑定。", row.name)));
                }
            }
            db.set_setting("storage_installation_id", &storage.locator.installation_id)?;
        }
        let leases = TaskLeaseManager::load_from_db(&db)?;
        let ipc_registry = IpcRequestRegistry::load_from_db(&db)?;
        let custom_ttl = db
            .get_setting("disk_usage_ttl_secs")
            .ok()
            .flatten()
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&secs| secs >= 30)
            .map(Duration::from_secs);
        let disk_usage = Arc::new(DiskUsageService::new(storage.clone(), custom_ttl));
        let storage_identity = disk_usage.storage_identity().to_string();
        let runtime_monitor = Arc::new(RuntimeMonitor::new(
            storage.clone(),
            Arc::clone(&db),
            storage_identity,
        ));
        Ok(Self {
            storage,
            db,
            op_lock: Mutex::new(()),
            disk_usage,
            runtime_monitor,
            leases,
            ipc_registry,
            cdp_ports: CdpPortPool::default(),
        })
    }

    pub fn recover_storage_operations(&self) -> CoreResult<()> {
        self.ensure_storage_online()?;
        self.recover_pending_operations()?;
        self.create_scheduled_metadata_backup();
        // 启动自愈中断的冷备份恢复：覆盖 Active 与 Error 全部存活环境，且单条异常严格隔离绝不阻断核心启动
        let all_brave_boot = enumerate_current_session_brave_processes().ok();
        for row in self.db.list_live_profiles()? {
            if self.pending_data_replacement(&row.id)?.is_some() { continue; }
            let dir = self.storage.profile_user_data_dir(&row.id);
            if let Some(processes) = all_brave_boot.as_ref().filter(|_| !dir.exists()) {
                let (running, unknown) = self.has_any_process_using_profile(processes, &dir);
                if !running && !unknown {
                    if let Err(e) = recover_interrupted_restore(&dir) {
                        tracing::error!(
                            "启动自愈环境 {}（{}）中断备份恢复失败，已隔离为故障态不阻断核心启动: {}",
                            row.name,
                            row.id,
                            e.message
                        );
                        let _ = self.db.mark_profile_error(
                            &row.id,
                            None,
                            &format!("启动自愈中断的冷备份目录失败，请人工核验：{}", e.message),
                        );
                    }
                }
            }
        }
        self.sync_stopped_profiles_download_paths();
        tracing::info!(
            "BrowserNest 核心已就绪，app_data_dir={}, browser_root={}",
            self.storage.app_data_dir.display(),
            self.storage.data_root.display()
        );
        Ok(())
    }

    /// 每日一次通过 SQLite 一致性操作生成元数据库备份（24 小时内已有备份则跳过；失败只告警绝不阻断启动）
    fn create_scheduled_metadata_backup(&self) {
        const KEY: &str = "last_metadata_backup_at";
        const INTERVAL_SECS: i64 = 24 * 60 * 60;
        let now = chrono::Utc::now().timestamp();
        if let Ok(Some(raw)) = self.db.get_setting(KEY) {
            if raw.parse::<i64>().is_ok_and(|at| now.saturating_sub(at) < INTERVAL_SECS) {
                return;
            }
        }
        match self.backup_metadata_db() {
            Ok(path) => {
                tracing::info!("元数据库备份已生成：{}", path.display());
                let _ = self.db.set_setting(KEY, &now.to_string());
            }
            Err(err) => tracing::warn!("元数据库自动备份失败（不影响使用）：{}", err.message),
        }
    }

    pub fn backup_metadata_db(&self) -> CoreResult<PathBuf> {
        let _guard = self.op_lock.lock().map_err(|_| CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。"))?;
        let conn = self.db.connect()?;
        crate::storage::backup_metadata_db(&self.storage, &conn)
    }

    /// 注入磁盘体积增量更新事件推送回调
    pub fn set_size_event_sink(&self, sink: SizeEventSink) {
        self.disk_usage.set_event_sink(sink);
    }

    /// 注入运行状态增量变更事件推送回调（`profile-runtime-changed`）
    pub fn set_runtime_event_sink(&self, sink: RuntimeEventSink) {
        self.runtime_monitor.set_event_sink(sink);
    }

    /// 软件最小化到托盘时降低后台磁盘扫描与运行态监控频率，窗口恢复时解除节流
    pub fn set_background_low_priority(&self, low_priority: bool) {
        self.disk_usage.set_low_priority_mode(low_priority);
        self.runtime_monitor.set_low_priority_mode(low_priority);
    }

    /// 读取运行监控服务统计指标（供监控与性能测试验证）
    pub fn runtime_monitor_metrics(&self) -> RuntimeMonitorMetrics {
        self.runtime_monitor.metrics()
    }

    /// 显式执行一次 Single-Flight 合并运行态采集
    pub fn refresh_runtime_snapshot(&self) -> Arc<RuntimeSnapshotTable> {
        self.runtime_monitor.refresh_now()
    }

    #[cfg(test)]
    pub(crate) fn replace_runtime_monitor_for_test(&mut self, monitor: Arc<RuntimeMonitor>) {
        self.runtime_monitor.shutdown();
        self.runtime_monitor = monitor;
    }

    /// 异步触发磁盘体积重新统计（严格校验外部传入的 UUID 仅限 DB 存活环境，立即返回已排程数量）
    pub fn rescan_profile_sizes(&self, profile_ids: Option<Vec<String>>) -> CoreResult<usize> {
        let live_ids: std::collections::HashSet<String> = self
            .db
            .list_live_profiles()?
            .into_iter()
            .map(|r| r.id)
            .collect();
        let ids: Vec<String> = match profile_ids {
            Some(list) if !list.is_empty() => {
                let mut valid = Vec::with_capacity(list.len().min(live_ids.len()));
                for raw in list {
                    let uuid = validate_uuid(&raw)?;
                    if live_ids.contains(&uuid) {
                        valid.push(uuid);
                    }
                }
                valid
            }
            _ => live_ids.into_iter().collect(),
        };
        Ok(self.disk_usage.request_rescan(&ids, true))
    }

    /// 仅核验是否存在运行中/启动中/后台/状态未明的受管环境（绝不触发任何磁盘体积扫描，供重定位数据目录校验）
    pub fn has_any_active_runtime_profiles(&self) -> CoreResult<bool> {
        let all_brave = enumerate_current_session_brave_processes()?;
        if all_brave.iter().any(|proc| proc.access_denied) {
            return Ok(true);
        }
        for row in self.db.list_live_profiles()? {
            let directory = self.storage.profile_user_data_dir(&row.id);
            if self.has_any_process_using_profile(&all_brave, &directory).0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// 无已绑定核心时，从只读数据库识别仍使用已知 UUID 的 Brave 进程。
    pub fn has_live_profile_processes_for_rebind(app_data_dir: &Path) -> CoreResult<bool> {
        let (rows, _) = Database::read_offline_live_profiles(&app_data_dir.join("browsernest.sqlite3"))?;
        if rows.is_empty() {
            return Ok(false);
        }
        let known: std::collections::HashSet<_> = rows.iter().map(|row| row.id.as_str()).collect();
        let processes = enumerate_current_session_brave_processes()?;
        Ok(processes.iter().any(|proc| {
            proc.access_denied || proc.user_data_dir.as_deref().is_some_and(|directory| {
                let path = Path::new(directory);
                let named = |path: &Path, name: &str| {
                    path.file_name().and_then(|part| part.to_str()).is_some_and(|part| part.eq_ignore_ascii_case(name))
                };
                let Some(profile_dir) = path.parent() else { return false };
                named(path, "user-data")
                    && profile_dir.parent().is_some_and(|parent| named(parent, "profiles"))
                    && profile_dir.file_name().and_then(|part| part.to_str())
                        .and_then(|id| validate_uuid(id).ok()).is_some_and(|id| known.contains(id.as_str()))
            })
        }))
    }

    pub(crate) fn preflight_storage_rebind(
        conn: &rusqlite::Connection,
        candidate: &Path,
        existing: Option<&crate::storage::StorageLocator>,
    ) -> CoreResult<()> {
        let current = Database::read_setting(conn, "active_task_leases_v2")?;
        let legacy = Database::read_setting(conn, "active_task_lease_v1")?;
        let legacy = legacy.as_deref().filter(|raw| !raw.trim().is_empty());
        let leases: Vec<crate::lease::PersistedLease> = match (current.as_deref(), legacy) {
            (Some(raw), None) => serde_json::from_str(raw)?,
            (None, Some(raw)) => vec![serde_json::from_str(raw)?],
            (None, None) => Vec::new(),
            (Some(_), Some(_)) => return Err(CoreError::new(ErrorCode::StorageError, "同时发现新旧租约记录，无法核验租约。")),
        };
        if leases.iter().any(|lease| !lease.is_expired()) {
            return Err(CoreError::new(ErrorCode::ProfileBusy, "仍有有效的环境租约，请释放或等待到期后再重新定位。"));
        }
        let mut stmt = conn.prepare("SELECT id FROM profiles")?;
        let ids = stmt.query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<std::collections::HashSet<_>, _>>()?;
        let mut roots = vec![normalize_path_for_compare(candidate)];
        if let Some(locator) = existing {
            roots.push(normalize_path_for_compare(Path::new(&locator.data_root)));
        }
        let busy = enumerate_current_session_brave_processes()?.iter().any(|proc| {
            proc.access_denied || proc.user_data_dir.as_deref().is_some_and(|directory| {
                let normalized = crate::storage::canonical_path_for_compare(Path::new(directory));
                if roots.iter().any(|root| normalized.starts_with(&format!("{root}\\"))) {
                    return true;
                }
                let path = Path::new(&normalized);
                path.ancestors().filter_map(|part| part.file_name()?.to_str())
                    .any(|part| ids.contains(part) || part.get(..36).is_some_and(|id| ids.contains(id)))
            })
        });
        if busy {
            return Err(CoreError::new(ErrorCode::ProfileBusy, "仍有已知环境在运行或进程归属无法核验，请完全退出后重试。"));
        }
        Ok(())
    }

    /// 读取磁盘体积服务运行指标（供监控与性能测试验证）
    pub fn disk_usage_metrics(&self) -> DiskUsageMetrics {
        self.disk_usage.metrics()
    }

    /// 优雅停止全部后台服务线程（切换存储根目录或退出软件时调用）
    pub fn shutdown_background_services(&self) {
        self.runtime_monitor.shutdown();
        self.disk_usage.shutdown();
    }

    /// 主动失效某环境的体积缓存并安排后台高优先级重算
    fn invalidate_size_cache(&self, uuid: &str) {
        self.disk_usage.invalidate_and_rescan(uuid, true);
    }

    /// 在对环境目录执行替换/清缓存等变更前暂停并等待在途扫描退出（释放 Windows 目录句柄）
    fn quiesce_size_scan_for_mutation(&self, uuid: &str) {
        self.disk_usage
            .quiesce_for_mutation(uuid, Duration::from_secs(3));
    }

    /// 删除环境前/后：取消待处理及在途磁盘扫描任务、等待句柄释放并移除缓存，防止旧结果回写
    fn cancel_size_cache(&self, uuid: &str) {
        self.disk_usage
            .cancel_and_remove(uuid, Duration::from_secs(3));
    }

    /// 获取已核验的存储句柄
    pub fn storage(&self) -> &VerifiedStorage {
        &self.storage
    }

    /// 运行期实时复核存储根是否在线且卷身份/标识一致（防盘符漂移或磁盘掉线后误写，Bug 01）
    pub fn ensure_storage_online(&self) -> CoreResult<()> {
        self.storage.verify_online()
    }

    /// 检查当前是否正在执行备份、恢复、删除、切号等关键串行操作（供托盘退出前保护，Bug 07）
    pub fn is_busy_with_critical_op(&self) -> bool {
        self.op_lock.try_lock().is_err()
    }

    /// 启动时检查并恢复未完成的新建/删除/恢复/快照切换操作（单条环境恢复异常严格隔离，绝不阻断核心启动，Bug 02）
    fn recover_pending_operations(&self) -> CoreResult<()> {
        let pending = self.db.list_pending_operations()?;
        if pending.is_empty() {
            return Ok(());
        }

        let all_brave = enumerate_current_session_brave_processes()?;
        for op in pending {
            let single_res: CoreResult<()> = (|| {
                let Some(profile) = self.db.get_profile(&op.profile_id)? else {
                    let _ = self.db.delete_pending_operation(&op.operation_id);
                    return Ok(());
                };
                validate_uuid(&profile.id)?;
                let profile_dir = self.storage.profile_dir(&profile.id);
                check_no_reparse_points_in_ancestors(&profile_dir)?;
                let ext_profile_dir = to_extended_path(&profile_dir);

                match op.kind.as_str() {
                    "create" => {
                        let user_data = self.storage.profile_user_data_dir(&profile.id);
                        let downloads = self.storage.profile_downloads_dir(&profile.id);
                        if op.phase == "prefs_seeded" && user_data.exists() && downloads.exists() {
                            self.db.commit_create_profile(&profile.id, &op.operation_id)?;
                        } else if !ext_profile_dir.exists() {
                            self.db
                                .rollback_create_profile(&profile.id, &op.operation_id)?;
                        } else {
                            self.db.mark_profile_error(
                                &profile.id,
                                Some(&op.operation_id),
                                "上次新建环境被意外中断，已保留磁盘目录，请在列表中点击重试或人工移除。",
                            )?;
                        }
                    }
                    "delete" => {
                        let trash_root = self.storage.trash_dir();
                        let trash_name = relative_trash_target(op.target_path.as_deref(), &profile.id, &[&trash_root])?;
                        let trash_dir = trash_root.join(&trash_name);
                        check_no_reparse_points_in_ancestors(&trash_dir)?;
                        let ext_trash = to_extended_path(&trash_dir);
                        if !ext_profile_dir.exists() && crate::storage::directory_exists(&trash_dir)? {
                            self.db.commit_delete_profile(
                                &profile.id,
                                &op.operation_id,
                                Some(&trash_name),
                            )?;
                        } else if ext_profile_dir.exists() && !ext_trash.exists() {
                            let (matched, denied) = find_main_processes_for_profile(
                                &all_brave,
                                &self.storage.profile_user_data_dir(&profile.id),
                            );
                            if matched.is_empty() && !denied {
                                self.db.restore_profile_active(&profile.id)?;
                            } else {
                                self.db.mark_profile_error(
                                    &profile.id,
                                    Some(&op.operation_id),
                                    "上次删除操作中断且目录状态需人工确认。",
                                )?;
                            }
                        } else {
                            self.db.mark_profile_error(
                                &profile.id,
                                Some(&op.operation_id),
                                "上次删除操作中断，源目录与回收目录状态冲突，已停止破坏性操作。",
                            )?;
                        }
                    }
                    "restore_trash" => {
                        // Bug 02：回收站恢复崩溃自愈。冲突时绝不将 deleted 环境硬改回 error（防止与新同名活动环境撞唯一索引 uq_profiles_live_name）
                        let trash_root = self.storage.trash_dir();
                        let trash_name = relative_trash_target(op.target_path.as_deref(), &profile.id, &[&trash_root])?;
                        let trash_dir = trash_root.join(trash_name);
                        check_no_reparse_points_in_ancestors(&trash_dir)?;
                        let ext_trash = to_extended_path(&trash_dir);
                        if ext_profile_dir.exists() && !ext_trash.exists() {
                            if profile.lifecycle == ProfileLifecycle::Deleted {
                                let (final_name, final_key, _) =
                                    self.pick_safe_restore_name(&profile)?;
                                let kept = self.filter_non_conflicting_accounts(&profile.id)?;
                                self.db.restore_deleted_profile_with_accounts(
                                    &profile.id,
                                    Some(&op.operation_id),
                                    &final_name,
                                    &final_key,
                                    &kept,
                                )?;
                            } else {
                                self.db.delete_pending_operation(&op.operation_id)?;
                            }
                        } else if !ext_profile_dir.exists() && ext_trash.exists() {
                            self.db.delete_pending_operation(&op.operation_id)?;
                        } else {
                            self.db.record_pending_operation_error(
                                &op.operation_id,
                                "上次回收站恢复被意外中断，活动目录与回收站目录同时存在，已保留回收站状态等待人工核验。",
                            )?;
                        }
                    }
                    "purge_trash" | "purge_snapshot" => {
                        let (running, unknown) = if op.kind == "purge_trash" {
                            let (source, stage) = self.purge_paths(&op)?;
                            let mut checked = self.has_any_process_using_profile(&all_brave, &source.join("user-data"));
                            let staged = self.has_any_process_using_profile(&all_brave, &stage.join("user-data"));
                            checked.0 |= staged.0;
                            checked.1 |= staged.1;
                            checked
                        } else {
                            self.has_any_process_using_profile(&all_brave, &self.storage.profile_user_data_dir(&profile.id))
                        };
                        if running || unknown {
                            return Err(CoreError::new(ErrorCode::ProfileBusy, "浏览器仍在使用环境目录，暂缓清理。"));
                        }
                        self.leases.ensure_profile_mutable(&self.db, &profile.id, None)?;
                        self.resume_purge(&op)?;
                    }
                    "restore_backup" | "swap_snapshot" if op.phase == "replacement_ready" => {
                        let user_data = self.storage.profile_user_data_dir(&profile.id);
                        let (running, unknown) = self.has_any_process_using_profile(&all_brave, &user_data);
                        if running || unknown {
                            return Err(CoreError::new(ErrorCode::ProfileBusy, "浏览器仍在使用环境目录，暂缓恢复。"));
                        }
                        self.leases.ensure_profile_mutable(&self.db, &profile.id, None)?;
                        self.finish_data_replacement(&op)?;
                    }
                    "swap_snapshot" => {
                        // 历史快照切换崩溃自愈（Bug 03）：若在两次 rename 之间断电导致 user-data 缺失，自动移回原目录
                        let user_data_dir = self.storage.profile_user_data_dir(&profile.id);
                        let (running, unknown) = self.has_any_process_using_profile(&all_brave, &user_data_dir);
                        if running || unknown {
                            return Err(CoreError::new(ErrorCode::ProfileBusy, "浏览器仍在使用环境目录，暂缓恢复。"));
                        }
                        let ext_user = to_extended_path(&user_data_dir);
                        if ext_user.is_dir() {
                            self.db.delete_pending_operation(&op.operation_id)?;
                        } else if let Some(payload) = op.target_path.as_deref() {
                            let parsed: Value = serde_json::from_str(payload).unwrap_or_default();
                            let backup_name = parsed
                                .get("backup_name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if backup_name.strip_prefix(".user-data-rollback-").is_some_and(|id| validate_uuid(id).is_ok()) {
                                let backup_dir = profile_dir.join(backup_name);
                                let ext_backup = to_extended_path(&backup_dir);
                                if ext_backup.is_dir() {
                                    check_no_reparse_points_in_ancestors(&backup_dir)?;
                                    fs::rename(&ext_backup, &ext_user)?;
                                    self.db.delete_pending_operation(&op.operation_id)?;
                                    return Ok(());
                                }
                            }
                            self.db.mark_profile_error(
                                &profile.id,
                                Some(&op.operation_id),
                                "上次历史快照切换被意外中断且无法自动找回备份目录，请人工核验环境目录。",
                            )?;
                        }
                    }
                    _ => {}
                }
                Ok(())
            })();

            if let Err(err) = single_res {
                tracing::error!(
                    "恢复挂起操作 {}（环境 {}，类型 {}）失败，已隔离故障以保障其余正常环境可用: {}",
                    op.operation_id,
                    op.profile_id,
                    op.kind,
                    err.message
                );
                let _ = self
                    .db
                    .record_pending_operation_error(&op.operation_id, &err.message);
            }
        }
        Ok(())
    }

    /// 同步所有已停机活动环境的 Brave `Preferences` 默认下载路径（进程枚举失败时必须中止写盘，Bug 05）
    pub fn sync_stopped_profiles_download_paths(&self) {
        let Ok(rows) = self.db.list_active_profiles() else {
            return;
        };
        let all_brave = match enumerate_current_session_brave_processes() {
            Ok(list) => list,
            Err(e) => {
                tracing::warn!("枚举 Brave 进程失败，中止下载路径自动同步以避免误改运行中配置: {}", e.message);
                return;
            }
        };
        for row in rows {
            if !matches!(self.pending_data_replacement(&row.id), Ok(None)) {
                continue;
            }
            let user_data_dir = self.storage.profile_user_data_dir(&row.id);
            let downloads_dir = self.storage.profile_downloads_dir(&row.id);
            if !user_data_dir.is_dir() {
                continue;
            }
            let (has_proc, denied) = self.has_any_process_using_profile(&all_brave, &user_data_dir);
            if !has_proc && !denied {
                if let Err(e) = sync_profile_downloads_directory(&user_data_dir, &downloads_dir) {
                    tracing::warn!("同步环境 {} 下载路径失败: {}", row.name, e.message);
                }
            }
        }
    }

    /// 申请 AI 任务独占租约（按环境持久化并绑定当前运行代次）
    pub fn acquire_lease(
        &self,
        id_or_name: (&str, bool),
        owner: &str,
        ttl_secs: Option<u64>,
    ) -> CoreResult<LeaseInfo> {
        let _op_guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;

        let row = if id_or_name.1 {
            let (r, _) = self.resolve_profile_row_by_name(id_or_name.0)?;
            r
        } else {
            let uuid = validate_uuid(id_or_name.0)?;
            let r = self.db.get_profile(&uuid)?.ok_or_else(|| {
                CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
            })?;
            if r.lifecycle != ProfileLifecycle::Active {
                return Err(CoreError::new(ErrorCode::ProfileNotFound, "仅允许为活动环境申请租约。").with_id(&uuid));
            }
            r
        };

        // 实时核验进程状态，仅当目标确实仍在运行且主进程与 DB 会话一致时才绑定当前 generation_id
        let all_brave = enumerate_current_session_brave_processes()?;
        let snap = self.inspect_profile_runtime(&row, &all_brave);
        let gen_id = snap.main_proc.as_ref()
            .map(|proc| self.verified_running_generation(&row.id, proc))
            .transpose()?;

        self.leases
            .acquire(&self.db, &row.id, &row.name, owner, gen_id, ttl_secs)
    }

    /// 结合真实运行主进程 `(pid, creation_filetime)` 与 DB 会话记录核验当前运行代次；
    /// 若进程中途被外部关闭重启为新 PID/启动时间，返回区分于旧代次的外部代次标识以触发代次保护。
    fn verified_running_generation(
        &self,
        uuid: &str,
        proc: &BraveProcessInfo,
    ) -> CoreResult<String> {
        if proc.creation_filetime.is_none() {
            return Err(CoreError::new(
                ErrorCode::StateUnknown,
                "无法核验浏览器进程的启动时间。",
            )
            .with_id(uuid));
        }
        let session = self.db.get_session(uuid)?;
        Ok(runtime_monitor::resolve_verified_generation(session.as_ref(), proc))
    }

    /// 续期当前 AI 任务租约心跳
    pub fn heartbeat_lease(&self, lease_id: &str, ttl_secs: Option<u64>) -> CoreResult<LeaseInfo> {
        self.leases.heartbeat(&self.db, lease_id, ttl_secs)
    }

    /// 主动释放 AI 任务租约
    pub fn release_lease(&self, lease_id: &str) -> CoreResult<Value> {
        self.leases.release(&self.db, lease_id)
    }

    /// 查询当前活动租约的脱敏公开状态（绝不暴露 `lease_id`）
    pub fn get_lease_status(&self) -> CoreResult<Option<LeasePublicInfo>> {
        self.leases.public_status(&self.db)
    }

    /// 查询全部活动租约的脱敏状态。
    pub fn get_lease_statuses(&self) -> CoreResult<Vec<LeasePublicInfo>> {
        self.leases.public_statuses(&self.db)
    }

    /// 核验单个环境的实时运行状态与 CDP 可达性（专供打开/关闭/删除/切号等关键操作）
    fn inspect_profile_runtime(
        &self,
        profile: &ProfileRow,
        all_brave: &[BraveProcessInfo],
    ) -> LocalRuntimeCheck {
        if profile.lifecycle == ProfileLifecycle::Error {
            return LocalRuntimeCheck {
                status: ProfileStatus::Error,
                main_proc: None,
                cdp_port: None,
                cdp_url: None,
                ws_endpoint: None,
            };
        }

        let user_data_dir = self.storage.profile_user_data_dir(&profile.id);
        let identity = self.process_identity();
        let mut occupants = all_brave.iter().filter(|proc| process_uses_profile_dir(proc, &user_data_dir)).peekable();
        let occupied = occupants.peek().is_some();
        if let Some(proc) = unique_profile_main(occupants, &user_data_dir, &identity) {
            if let Ok(handle) = BraveExitHandle::open(proc) {
                let windows = find_visible_top_level_windows(proc.pid);
                let ws_endpoint = proc.cdp_port.and_then(|port| {
                    probe_verified_cdp_version(port, proc.pid, Duration::from_millis(400))?.web_socket_debugger_url
                });
                if handle.exited().ok() == Some(false) {
                    return LocalRuntimeCheck {
                        status: if windows.is_empty() { ProfileStatus::Background } else { ProfileStatus::Running },
                        cdp_port: proc.cdp_port,
                        cdp_url: ws_endpoint.as_ref().zip(proc.cdp_port).map(|(_, port)| build_cdp_url(port)),
                        ws_endpoint,
                        main_proc: Some(proc.clone()),
                    };
                }
            }
        }
        LocalRuntimeCheck {
            status: if occupied || has_unidentified_brave(all_brave, &self.verified_mains(all_brave)) {
                ProfileStatus::Unknown
            } else {
                ProfileStatus::Stopped
            },
            main_proc: None,
            cdp_port: None,
            cdp_url: None,
            ws_endpoint: None,
        }
    }

    /// 检查是否仍有属于指定 `user_data_dir` 的任何 Brave 进程
    fn has_any_process_using_profile(
        &self,
        all_brave: &[BraveProcessInfo],
        user_data_dir: &Path,
    ) -> (bool, bool) {
        (
            all_brave.iter().any(|proc| process_uses_profile_dir(proc, user_data_dir)),
            has_unidentified_brave(all_brave, &self.verified_mains(all_brave)),
        )
    }

    /// 本机全部已验证的 Brave 主进程（用于把读不到命令行的子进程归属到其主进程）
    fn verified_mains(&self, all_brave: &[BraveProcessInfo]) -> Vec<BraveProcessInfo> {
        let identity = self.process_identity();
        all_brave
            .iter()
            .filter(|proc| {
                !proc.is_child_type
                    && is_verified_brave_main(proc, &identity)
                    && proc.user_data_dir.is_some()
            })
            .cloned()
            .collect()
    }

    /// 列出全部未删除的环境详情（零同步扫盘、共享 RuntimeMonitor 快照）
    pub fn list_profiles(&self) -> CoreResult<Vec<ProfileDetail>> {
        self.list_profiles_with_mode(false, false)
    }

    /// 兼容旧签名：列出全部未删除的环境详情
    pub fn list_profiles_with_options(&self, refresh_sizes: bool) -> CoreResult<Vec<ProfileDetail>> {
        self.list_profiles_with_mode(false, refresh_sizes)
    }

    /// 列出全部未删除的环境详情：
    /// - `force_runtime_refresh = false` 时直接 O(1) 读取 `RuntimeMonitor` 共享快照，不重复枚举进程；
    /// - `force_runtime_refresh = true` 时通过 Single-Flight 合并刷新实时运行快照；
    /// - 磁盘体积始终由 `DiskUsageService` 异步后台统计，绝不阻塞列表返回。
    pub fn list_profiles_with_mode(
        &self,
        force_runtime_refresh: bool,
        refresh_sizes: bool,
    ) -> CoreResult<Vec<ProfileDetail>> {
        let (rows, mut accounts_map) = self.db.list_live_profiles_with_accounts()?;
        let row_ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        let error_ids: Vec<String> = rows
            .iter()
            .filter(|r| r.lifecycle == ProfileLifecycle::Error)
            .map(|r| r.id.clone())
            .collect();
        let mut latest_errors = self.db.list_latest_errors_for_profiles(&error_ids)?;
        let mut size_snaps = self.disk_usage.get_snapshots_batch(&row_ids);
        let rt_table = if force_runtime_refresh {
            self.runtime_monitor.refresh_now_with_cdp()
        } else {
            self.runtime_monitor.snapshot(DEFAULT_SNAPSHOT_MAX_AGE)
        };
        let mut out = Vec::with_capacity(rows.len());
        let mut high_priority_ids: Vec<String> = Vec::new();
        let mut normal_priority_ids: Vec<String> = Vec::new();

        for (idx, row) in rows.into_iter().enumerate() {
            let ud_str = self
                .storage
                .profile_user_data_dir(&row.id)
                .to_string_lossy()
                .to_string();
            let snap = rt_table.get_or_default(&row.id, row.lifecycle, ud_str);
            let last_error = if row.lifecycle == ProfileLifecycle::Error {
                latest_errors.remove(&row.id)
            } else {
                snap.last_error
            };
            let downloads_dir = self
                .storage
                .profile_downloads_dir(&row.id)
                .to_string_lossy()
                .to_string();
            let size_snap = size_snaps
                .remove(&row.id)
                .unwrap_or_else(|| self.disk_usage.get_snapshot(&row.id));
            let is_high = idx < 24
                || matches!(
                    snap.status,
                    ProfileStatus::Running | ProfileStatus::Background | ProfileStatus::Starting
                );
            if refresh_sizes
                || matches!(
                    size_snap.scan_status,
                    DiskSizeStatus::Pending | DiskSizeStatus::Stale | DiskSizeStatus::Error
                )
            {
                if is_high {
                    high_priority_ids.push(row.id.clone());
                } else {
                    normal_priority_ids.push(row.id.clone());
                }
            }
            let accounts = accounts_map.remove(&row.id).unwrap_or_default();

            out.push(ProfileDetail {
                id: row.id,
                name: row.name,
                accounts,
                notes: row.notes,
                default_url: row.default_url,
                theme_color: row.theme_color,
                locked: row.locked,
                pinned: row.pinned,
                size_bytes: size_snap.size_bytes,
                size_status: size_snap.scan_status,
                size_calculated_at: size_snap.calculated_at,
                size_revision: size_snap.revision,
                size_storage_identity: Some(size_snap.storage_identity),
                size_error: size_snap.last_error,
                lifecycle: row.lifecycle,
                status: snap.status,
                runtime_revision: snap.revision,
                runtime_storage_identity: Some(rt_table.runtime_identity.clone()),
                created_at: row.created_at,
                updated_at: row.updated_at,
                last_opened_at: row.last_opened_at,
                downloads_dir,
                cdp_port: snap.cdp_port,
                cdp_url: snap.cdp_url,
                ws_endpoint: snap.ws_endpoint,
                generation_id: snap.generation_id,
                last_error,
            });
        }

        if refresh_sizes {
            let _ = self.disk_usage.request_rescan(&high_priority_ids, true);
            let _ = self.disk_usage.request_rescan(&normal_priority_ids, false);
        } else if !high_priority_ids.is_empty() || !normal_priority_ids.is_empty() {
            let _ = self
                .disk_usage
                .schedule_missing_or_stale(&high_priority_ids, &normal_priority_ids);
        }

        Ok(out)
    }

    /// 纯只读脱机读取 `<exe目录>\data\browsernest.sqlite3` 中已有的账号环境（绝不建表、不迁移、不写盘，Bug 14）
    pub fn read_offline_profiles_from_app_data(
        app_data_dir: &Path,
    ) -> CoreResult<Vec<ProfileDetail>> {
        let db_path = app_data_dir.join("browsernest.sqlite3");
        if !db_path.exists() || !db_path.is_file() {
            return Ok(Vec::new());
        }
        let (rows, mut accounts_map) = Database::read_offline_live_profiles(&db_path)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let last_error = if row.lifecycle == ProfileLifecycle::Error {
                Database::read_offline_latest_error_for_profile(&db_path, &row.id)?
            } else {
                None
            };
            let accounts = accounts_map.remove(&row.id).unwrap_or_default();
            out.push(ProfileDetail {
                id: row.id,
                name: row.name,
                accounts,
                notes: row.notes,
                default_url: row.default_url,
                theme_color: row.theme_color,
                locked: row.locked,
                pinned: row.pinned,
                size_bytes: 0,
                size_status: DiskSizeStatus::Pending,
                size_calculated_at: None,
                size_revision: 0,
                size_storage_identity: None,
                size_error: None,
                lifecycle: row.lifecycle,
                status: ProfileStatus::Stopped,
                runtime_revision: 0,
                runtime_storage_identity: None,
                created_at: row.created_at,
                updated_at: row.updated_at,
                last_opened_at: row.last_opened_at,
                downloads_dir: String::new(),
                cdp_port: None,
                cdp_url: None,
                ws_endpoint: None,
                generation_id: None,
                last_error,
            });
        }
        Ok(out)
    }

    /// 纯只读脱机读取 `<exe目录>\data\browsernest.sqlite3` 中已有的活动记录（绝不写盘，Bug 14）
    pub fn read_offline_activity_logs_from_app_data(
        app_data_dir: &Path,
        limit: usize,
    ) -> CoreResult<Vec<ActivityLogEntry>> {
        let db_path = app_data_dir.join("browsernest.sqlite3");
        if !db_path.exists() || !db_path.is_file() {
            return Ok(Vec::new());
        }
        Database::read_offline_activity_logs(&db_path, limit)
    }

    /// 列出全部活动环境精简信息（供 CLI `list` 使用，严格受 2000 条与 1 MiB 协议帧上限保护）
    pub fn list_cli_profiles(&self) -> CoreResult<Vec<CliProfileSummary>> {
        self.list_cli_profiles_filtered(None, None, None)
    }

    /// 支持按页码、每页条数与关键词过滤的活动环境列表（向后兼容旧签名，底层全量下推至 SQLite 索引与分页）
    pub fn list_cli_profiles_filtered(
        &self,
        page: Option<usize>,
        limit: Option<usize>,
        search: Option<&str>,
    ) -> CoreResult<Vec<CliProfileSummary>> {
        self.list_cli_profiles_page(page, limit, None, search, false)
            .map(|p| p.items)
    }

    /// 统一 CLI / IPC SQL 下推分页查询：
    /// - 全部筛选、Unicode NFKC 搜索、排序与 `LIMIT/OFFSET` 或游标 `id > cursor` 在 SQLite 单次只读快照内执行；
    /// - 仅按当前页 UUID 集合批量加载账号标签，绝不扫描全表数万行标签；
    /// - 脱离 DB 锁后 O(1) 读取 `RuntimeMonitor` 共享快照组装状态与 CDP；
    /// - 对真实序列化 JSON 字节大小执行 1 MiB 单帧安全保护（预留 32 KiB 封包余量），超限明确返回 `ResponseTooLarge`。
    pub fn list_cli_profiles_page(
        &self,
        page: Option<usize>,
        limit: Option<usize>,
        cursor: Option<&str>,
        search: Option<&str>,
        with_meta: bool,
    ) -> CoreResult<CliProfilePage> {
        if page == Some(0) {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "页码 `--page` 必须从 1 开始。",
            ));
        }
        if limit == Some(0) {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "每页数量 `--limit` 必须大于 0（建议 1..=500）。",
            ));
        }
        let valid_cursor = match cursor.map(str::trim).filter(|s| !s.is_empty()) {
            Some(raw_cur) => Some(validate_uuid(raw_cur)?),
            None => None,
        };
        if valid_cursor.is_some() && page.is_some() {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "不能同时指定 `--cursor` 与 `--page`，请选择其中一种分页方式。",
            ));
        }

        let trimmed_search = validate_optional_search_query(search)?;
        let is_paginated = page.is_some() || limit.is_some() || valid_cursor.is_some();

        // 无分页无搜索时，先用索引快速计数，超 2000 条直接拒载而绝不把全表拉入内存
        if !is_paginated && trimmed_search.is_none() {
            let total_active = self.db.count_active_profiles()?;
            if total_active > MAX_LIST_PROFILES {
                return Err(CoreError::new(
                    ErrorCode::ResponseTooLarge,
                    format!(
                        "活动环境数量（{total_active}）超过单次列表上限（{MAX_LIST_PROFILES}），请使用 --page 和 --limit（或 --cursor）分页查询。"
                    ),
                ));
            }
        }

        let query = if is_paginated {
            let page_size = limit.unwrap_or(100).clamp(1, 500);
            ProfilePageQuery {
                page: if valid_cursor.is_some() {
                    None
                } else {
                    Some(page.unwrap_or(1))
                },
                limit: Some(page_size),
                cursor: valid_cursor,
                search: trimmed_search,
                lifecycle: Some(ProfileLifecycle::Active),
                pinned: None,
                locked: None,
                ids_filter: None,
                sort: ProfileSortOrder::UuidAsc,
                include_total: with_meta,
            }
        } else {
            // 无分页（全量或纯搜索）：仍通过 LIMIT MAX_LIST_PROFILES + 1 防止结果集失控
            ProfilePageQuery {
                page: None,
                limit: Some(MAX_LIST_PROFILES),
                cursor: None,
                search: trimmed_search,
                lifecycle: Some(ProfileLifecycle::Active),
                pinned: None,
                locked: None,
                ids_filter: None,
                sort: ProfileSortOrder::PinnedRecentDesc,
                include_total: with_meta,
            }
        };

        let mut page_res = self.db.query_profiles_page(&query)?;
        if !is_paginated && page_res.has_more {
            return Err(CoreError::new(
                ErrorCode::ResponseTooLarge,
                format!(
                    "匹配的活动环境数量超过单次列表上限（{MAX_LIST_PROFILES}），请使用 --page 和 --limit（或 --cursor）分页查询。"
                ),
            ));
        }

        // 脱离 DB 锁后 O(1) 读取 RuntimeMonitor 共享快照，无锁嵌套且零额外进程枚举
        let rt_table = self.runtime_monitor.snapshot(DEFAULT_SNAPSHOT_MAX_AGE);
        let mut items: Vec<CliProfileSummary> = Vec::with_capacity(page_res.items.len());
        for row in page_res.items {
            let accounts = page_res
                .accounts_by_profile
                .remove(&row.id)
                .unwrap_or_default();
            let ud_str = self
                .storage
                .profile_user_data_dir(&row.id)
                .to_string_lossy()
                .to_string();
            let snap = rt_table.get_or_default(&row.id, row.lifecycle, ud_str);
            items.push(CliProfileSummary {
                id: row.id,
                name: row.name,
                status: snap.status,
                accounts,
                matched_by: None,
                notes: row.notes,
                cdp_url: snap.cdp_url,
                ws_endpoint: snap.ws_endpoint,
                generation_id: snap.generation_id,
            });
        }

        let result = CliProfilePage {
            items,
            total: page_res.total,
            has_more: page_res.has_more,
            next_cursor: page_res.next_cursor,
        };

        // 零分配流式测算真实 JSON 序列化字节体积（预留 32 KiB 给外层 IpcResponse 封包，超限即刻中止序列化）
        const MAX_IPC_LIST_PAYLOAD_BYTES: usize = MAX_FRAME_SIZE - 32 * 1024;
        if with_meta {
            check_json_byte_limit(&result, MAX_IPC_LIST_PAYLOAD_BYTES)?;
        } else {
            check_json_byte_limit(&result.items, MAX_IPC_LIST_PAYLOAD_BYTES)?;
        }

        Ok(result)
    }

    /// 面向 GUI 的统一 SQL 分页查询入口（直接复用 `query_profiles_page` + `RuntimeMonitor` + `DiskUsageService`）
    #[allow(clippy::type_complexity)]
    pub fn list_profiles_page(
        &self,
        query: &ProfilePageQuery,
        force_runtime_refresh: bool,
        refresh_sizes: bool,
    ) -> CoreResult<(Vec<ProfileDetail>, Option<usize>, bool, Option<String>)> {
        let mut page_res = self.db.query_profiles_page(query)?;
        let page_ids: Vec<String> = page_res.items.iter().map(|r| r.id.clone()).collect();
        let error_ids: Vec<String> = page_res
            .items
            .iter()
            .filter(|r| r.lifecycle == ProfileLifecycle::Error)
            .map(|r| r.id.clone())
            .collect();
        let mut latest_errors = self.db.list_latest_errors_for_profiles(&error_ids)?;
        let mut size_snaps = self.disk_usage.get_snapshots_batch(&page_ids);
        let rt_table = if force_runtime_refresh {
            self.runtime_monitor.refresh_now()
        } else {
            self.runtime_monitor.snapshot(DEFAULT_SNAPSHOT_MAX_AGE)
        };
        let mut out = Vec::with_capacity(page_res.items.len());
        let mut high_priority_ids: Vec<String> = Vec::new();
        let mut normal_priority_ids: Vec<String> = Vec::new();

        for (idx, row) in page_res.items.into_iter().enumerate() {
            let ud_str = self
                .storage
                .profile_user_data_dir(&row.id)
                .to_string_lossy()
                .to_string();
            let snap = rt_table.get_or_default(&row.id, row.lifecycle, ud_str);
            let last_error = if row.lifecycle == ProfileLifecycle::Error {
                latest_errors.remove(&row.id)
            } else {
                snap.last_error
            };
            let downloads_dir = self
                .storage
                .profile_downloads_dir(&row.id)
                .to_string_lossy()
                .to_string();
            let size_snap = size_snaps
                .remove(&row.id)
                .unwrap_or_else(|| self.disk_usage.get_snapshot(&row.id));
            let is_high = idx < 24
                || matches!(
                    snap.status,
                    ProfileStatus::Running | ProfileStatus::Background | ProfileStatus::Starting
                );
            if refresh_sizes
                || matches!(
                    size_snap.scan_status,
                    DiskSizeStatus::Pending | DiskSizeStatus::Stale | DiskSizeStatus::Error
                )
            {
                if is_high {
                    high_priority_ids.push(row.id.clone());
                } else {
                    normal_priority_ids.push(row.id.clone());
                }
            }
            let accounts = page_res
                .accounts_by_profile
                .remove(&row.id)
                .unwrap_or_default();

            out.push(ProfileDetail {
                id: row.id,
                name: row.name,
                accounts,
                notes: row.notes,
                default_url: row.default_url,
                theme_color: row.theme_color,
                locked: row.locked,
                pinned: row.pinned,
                size_bytes: size_snap.size_bytes,
                size_status: size_snap.scan_status,
                size_calculated_at: size_snap.calculated_at,
                size_revision: size_snap.revision,
                size_storage_identity: Some(size_snap.storage_identity),
                size_error: size_snap.last_error,
                lifecycle: row.lifecycle,
                status: snap.status,
                runtime_revision: snap.revision,
                runtime_storage_identity: Some(rt_table.runtime_identity.clone()),
                created_at: row.created_at,
                updated_at: row.updated_at,
                last_opened_at: row.last_opened_at,
                downloads_dir,
                cdp_port: snap.cdp_port,
                cdp_url: snap.cdp_url,
                ws_endpoint: snap.ws_endpoint,
                generation_id: snap.generation_id,
                last_error,
            });
        }

        if refresh_sizes {
            let _ = self.disk_usage.request_rescan(&high_priority_ids, true);
            let _ = self.disk_usage.request_rescan(&normal_priority_ids, false);
        } else if !high_priority_ids.is_empty() || !normal_priority_ids.is_empty() {
            let _ = self
                .disk_usage
                .schedule_missing_or_stale(&high_priority_ids, &normal_priority_ids);
        }

        Ok((out, page_res.total, page_res.has_more, page_res.next_cursor))
    }

    /// 面向桌面端 GUI 的完整 SQL 搜索/筛选/分页查询：
    /// - 仅向 SQLite 拉取当前页记录与当前页账号标签，避免 1000+ 环境一次性渲染全量卡片；
    /// - 同一次调用内附带全局统计（`total_all` / `error_count` / `locked_count` / `running_count`）与跨页活动环境 `active_profiles`；
    /// - 若因删除末尾项导致当前页为空且总匹配数 > 0，自动校正回最后一页。
    pub fn list_profiles_gui_page(
        &self,
        page: usize,
        page_size: usize,
        search: Option<&str>,
        filter: Option<&str>,
        force_runtime_refresh: bool,
        refresh_sizes: bool,
    ) -> CoreResult<ProfileDetailPage> {
        self.list_profiles_gui_page_filtered(
            page,
            page_size,
            GuiProfileFilters { search, status: filter, platform: None },
            force_runtime_refresh,
            refresh_sizes,
        )
    }

    pub fn list_profiles_gui_page_filtered(
        &self,
        page: usize,
        page_size: usize,
        filters: GuiProfileFilters<'_>,
        force_runtime_refresh: bool,
        refresh_sizes: bool,
    ) -> CoreResult<ProfileDetailPage> {
        let eff_page = page.max(1);
        let eff_size = page_size.clamp(1, 200);
        let validated_search = validate_optional_search_query(filters.search)?;
        let filter_key = filters.status.map(str::trim).unwrap_or("all");

        let (total_all, error_count, locked_count) = self.db.count_live_profile_stats()?;
        let rt_table = if force_runtime_refresh {
            self.runtime_monitor.refresh_now_with_cdp()
        } else {
            self.runtime_monitor.snapshot(DEFAULT_SNAPSHOT_MAX_AGE)
        };

        // 保留运行中筛选的既有语义，活动概览另包含启动中的环境。
        let running_ids: Vec<String> = rt_table
            .active_profile_ids
            .iter()
            .filter(|id| {
                rt_table
                    .by_profile
                    .get(*id)
                    .is_some_and(|s| matches!(s.status, ProfileStatus::Running | ProfileStatus::Background))
            })
            .cloned()
            .collect();

        let (lifecycle_filter, locked_filter, ids_filter) = match filter_key {
            "" | "all" => (None, None, None),
            "error" => (Some(ProfileLifecycle::Error), None, None),
            "locked" => (None, Some(true), None),
            "running" => (Some(ProfileLifecycle::Active), None, Some(running_ids.clone())),
            other => {
                return Err(CoreError::new(
                    ErrorCode::InvalidArgument,
                    format!("不支持的筛选条件：{other}"),
                ));
            }
        };

        let mut query = ProfilePageQuery {
            page: Some(eff_page),
            limit: Some(eff_size),
            cursor: None,
            search: validated_search,
            lifecycle: lifecycle_filter,
            pinned: None,
            locked: locked_filter,
            ids_filter,
            sort: ProfileSortOrder::PinnedRecentDesc,
            include_total: true,
        };

        let mut page_res = self.db.query_profiles_page_by_platform(&query, filters.platform)?;
        let mut total = page_res.total.unwrap_or(page_res.items.len());
        let mut actual_page = if total == 0 { 1 } else { eff_page };
        if total > 0 && actual_page > 1 && page_res.items.is_empty() {
            actual_page = total.div_ceil(eff_size).max(1);
            query.page = Some(actual_page);
            page_res = self.db.query_profiles_page_by_platform(&query, filters.platform)?;
            total = page_res.total.unwrap_or(page_res.items.len());
            if total == 0 {
                actual_page = 1;
            }
        }

        let items = self.assemble_gui_details(
            page_res.items,
            page_res.accounts_by_profile,
            &rt_table,
            refresh_sizes,
        )?;

        let page_ids: std::collections::HashSet<_> = items.iter().map(|p| p.id.as_str()).collect();
        let outside_page: Vec<_> = rt_table.active_profile_ids.iter()
            .filter(|id| !page_ids.contains(id.as_str()))
            .cloned()
            .collect();
        let outside = self.db.query_profiles_page(&ProfilePageQuery {
            page: None,
            limit: None,
            cursor: None,
            search: None,
            lifecycle: Some(ProfileLifecycle::Active),
            pinned: None,
            locked: None,
            ids_filter: Some(outside_page),
            sort: ProfileSortOrder::UuidAsc,
            include_total: false,
        })?;
        let mut active_profiles = self.assemble_gui_details(
            outside.items,
            outside.accounts_by_profile,
            &rt_table,
            false,
        )?;
        active_profiles.extend(items.iter().filter(|p| {
            p.lifecycle == ProfileLifecycle::Active && matches!(p.status,
                ProfileStatus::Running | ProfileStatus::Background | ProfileStatus::Starting)
        }).cloned());
        active_profiles.sort_unstable_by(|a, b| a.id.cmp(&b.id));
        let mut running = active_profiles.iter().filter(|p| {
            matches!(p.status, ProfileStatus::Running | ProfileStatus::Background)
        });
        let first_running = running.next();
        let valid_running_count = usize::from(first_running.is_some()) + running.count();
        let active_running = first_running.filter(|_| valid_running_count == 1).cloned();
        let ids: Vec<_> = items.iter().map(|item| item.id.as_str()).collect();
        let mut recent_opens = self.db.list_profile_open_summaries(&ids)?;
        remove_historical_cdp_urls(&mut recent_opens);

        Ok(ProfileDetailPage {
            account_platforms: account_platforms_for_profiles(&items),
            items,
            total,
            page: actual_page,
            page_size: eff_size,
            has_more: page_res.has_more,
            total_all,
            error_count,
            locked_count,
            running_count: valid_running_count,
            active_running,
            active_profiles,
            recent_opens,
            runtime_offline: false,
        })
    }

    fn assemble_gui_details(
        &self,
        rows: Vec<ProfileRow>,
        mut accounts_map: std::collections::HashMap<String, Vec<String>>,
        rt_table: &RuntimeSnapshotTable,
        refresh_sizes: bool,
    ) -> CoreResult<Vec<ProfileDetail>> {
        let row_ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        let error_ids: Vec<String> = rows
            .iter()
            .filter(|r| r.lifecycle == ProfileLifecycle::Error)
            .map(|r| r.id.clone())
            .collect();
        let mut latest_errors = self.db.list_latest_errors_for_profiles(&error_ids)?;
        let mut size_snaps = self.disk_usage.get_snapshots_batch(&row_ids);
        let mut out = Vec::with_capacity(rows.len());
        let mut high_priority_ids: Vec<String> = Vec::new();
        let mut normal_priority_ids: Vec<String> = Vec::new();

        for (idx, row) in rows.into_iter().enumerate() {
            let ud_str = self
                .storage
                .profile_user_data_dir(&row.id)
                .to_string_lossy()
                .to_string();
            let snap = rt_table.get_or_default(&row.id, row.lifecycle, ud_str);
            let last_error = if row.lifecycle == ProfileLifecycle::Error {
                latest_errors.remove(&row.id)
            } else {
                snap.last_error
            };
            let downloads_dir = self
                .storage
                .profile_downloads_dir(&row.id)
                .to_string_lossy()
                .to_string();
            let size_snap = size_snaps
                .remove(&row.id)
                .unwrap_or_else(|| self.disk_usage.get_snapshot(&row.id));
            let is_high = idx < 24
                || matches!(
                    snap.status,
                    ProfileStatus::Running | ProfileStatus::Background | ProfileStatus::Starting
                );
            if refresh_sizes
                || matches!(
                    size_snap.scan_status,
                    DiskSizeStatus::Pending | DiskSizeStatus::Stale | DiskSizeStatus::Error
                )
            {
                if is_high {
                    high_priority_ids.push(row.id.clone());
                } else {
                    normal_priority_ids.push(row.id.clone());
                }
            }
            let accounts = accounts_map.remove(&row.id).unwrap_or_default();

            out.push(ProfileDetail {
                id: row.id,
                name: row.name,
                accounts,
                notes: row.notes,
                default_url: row.default_url,
                theme_color: row.theme_color,
                locked: row.locked,
                pinned: row.pinned,
                size_bytes: size_snap.size_bytes,
                size_status: size_snap.scan_status,
                size_calculated_at: size_snap.calculated_at,
                size_revision: size_snap.revision,
                size_storage_identity: Some(size_snap.storage_identity),
                size_error: size_snap.last_error,
                lifecycle: row.lifecycle,
                status: snap.status,
                runtime_revision: snap.revision,
                runtime_storage_identity: Some(rt_table.runtime_identity.clone()),
                created_at: row.created_at,
                updated_at: row.updated_at,
                last_opened_at: row.last_opened_at,
                downloads_dir,
                cdp_port: snap.cdp_port,
                cdp_url: snap.cdp_url,
                ws_endpoint: snap.ws_endpoint,
                generation_id: snap.generation_id,
                last_error,
            });
        }

        if refresh_sizes {
            let _ = self.disk_usage.request_rescan(&high_priority_ids, true);
            let _ = self.disk_usage.request_rescan(&normal_priority_ids, false);
        } else if !high_priority_ids.is_empty() || !normal_priority_ids.is_empty() {
            let _ = self
                .disk_usage
                .schedule_missing_or_stale(&high_priority_ids, &normal_priority_ids);
        }

        Ok(out)
    }

    /// 纯只读脱机分页读取（未绑定存储根时供 GUI 分页只读预览，绝不建表/迁移/写盘）
    pub fn read_offline_profiles_page_from_app_data(
        app_data_dir: &Path,
        page: usize,
        page_size: usize,
        search: Option<&str>,
        filter: Option<&str>,
    ) -> CoreResult<ProfileDetailPage> {
        Self::read_offline_profiles_page_filtered(
            app_data_dir,
            page,
            page_size,
            GuiProfileFilters { search, status: filter, platform: None },
        )
    }

    pub fn read_offline_profiles_page_filtered(
        app_data_dir: &Path,
        page: usize,
        page_size: usize,
        filters: GuiProfileFilters<'_>,
    ) -> CoreResult<ProfileDetailPage> {
        let all = Self::read_offline_profiles_from_app_data(app_data_dir)?;
        let total_all = all.len();
        let error_count = all
            .iter()
            .filter(|p| p.lifecycle == ProfileLifecycle::Error)
            .count();
        let locked_count = all.iter().filter(|p| p.locked).count();
        let eff_size = page_size.clamp(1, 200);
        let q = validate_optional_search_query(filters.search)?
            .map(|s| crate::validation::normalize_search_text(&s));
        let filter_key = filters.status.map(str::trim).unwrap_or("all");
        if !matches!(filter_key, "" | "all" | "error" | "locked" | "running") {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                format!("不支持的筛选条件：{filter_key}"),
            ));
        }

        let filtered: Vec<ProfileDetail> = all
            .into_iter()
            .filter(|p| match filter_key {
                "error" => p.lifecycle == ProfileLifecycle::Error,
                "locked" => p.locked,
                "running" => false,
                _ => true,
            })
            .filter(|p| {
                filters.platform.is_none_or(|platform| {
                    p.accounts.iter().any(|label| classify_account_platform(label) == Some(platform))
                })
            })
            .filter(|p| {
                let Some(ref kw) = q else {
                    return true;
                };
                crate::validation::normalize_search_text(&p.name).contains(kw)
                    || p.id.to_lowercase().contains(kw)
                    || p.notes
                        .as_deref()
                        .is_some_and(|n| crate::validation::normalize_search_text(n).contains(kw))
                    || p.accounts
                        .iter()
                        .any(|a| crate::validation::normalize_search_text(a).contains(kw))
            })
            .collect();

        let total = filtered.len();
        let mut actual_page = if total == 0 { 1 } else { page.max(1) };
        let mut start = (actual_page - 1).saturating_mul(eff_size);
        if total > 0 && actual_page > 1 && start >= total {
            actual_page = total.div_ceil(eff_size).max(1);
            start = (actual_page - 1).saturating_mul(eff_size);
        }
        let end = start.saturating_add(eff_size).min(total);
        let items = if start < total {
            filtered[start..end].to_vec()
        } else {
            Vec::new()
        };

        let mut recent_opens = HashMap::new();
        if !items.is_empty() {
            let db_path = app_data_dir.join("browsernest.sqlite3");
            let conn = Database::open_read_only(&db_path)?;
            let ids: Vec<_> = items.iter().map(|item| item.id.as_str()).collect();
            recent_opens = Database::read_profile_open_summaries(&conn, &ids)?;
            // An old installation or restored database may be read before its first online startup.
            let mut legacy = HashMap::new();
            for log in Database::read_offline_activity_logs(&db_path, 200)? {
                if log.action != "open" || !log.success {
                    continue;
                }
                let Some(id) = log.profile_id.filter(|id| ids.contains(&id.as_str())) else {
                    continue;
                };
                legacy.entry(id).or_insert(ProfileOpenSummary {
                    source: log.source,
                    detail: log.detail,
                    created_at: log.created_at,
                    profile_name: log.profile_name,
                });
            }
            for (id, summary) in legacy {
                if recent_opens.get(&id).is_none_or(|stored| stored.created_at < summary.created_at) {
                    recent_opens.insert(id, summary);
                }
            }
        }
        remove_historical_cdp_urls(&mut recent_opens);
        Ok(ProfileDetailPage {
            account_platforms: account_platforms_for_profiles(&items),
            items,
            total,
            page: actual_page,
            page_size: eff_size,
            has_more: end < total,
            total_all,
            error_count,
            locked_count,
            running_count: 0,
            active_running: None,
            active_profiles: Vec::new(),
            recent_opens,
            runtime_offline: true,
        })
    }

    /// 按完整规范化名称或绑定的账号标签（如 `抖音-01`、`小红书-01`）精确反查唯一活动浏览器环境
    pub fn resolve_profile(&self, exact_name: &str) -> CoreResult<CliProfileSummary> {
        self.resolve_profile_unlocked(exact_name)
    }

    /// 纯数据库精确名称/账号标签解析（不访问 RuntimeMonitor，供持 `op_lock` 的写路径安全调用，彻底杜绝锁序交叉）
    fn resolve_profile_row_by_name(
        &self,
        exact_name: &str,
    ) -> CoreResult<(ProfileRow, &'static str)> {
        let (_, key) = validate_and_normalize_name(exact_name)?;
        let by_name = self.db.find_active_by_name_key(&key)?;
        let by_account = self.db.find_active_by_account_key(&key)?;

        let mut merged: Vec<(ProfileRow, &'static str)> = Vec::new();
        for r in by_name {
            merged.push((r, "name"));
        }
        for r in by_account {
            if !merged.iter().any(|(existing, _)| existing.id == r.id) {
                merged.push((r, "account"));
            }
        }

        match merged.len() {
            0 => Err(CoreError::new(
                ErrorCode::NameNotFound,
                format!("未找到名称或账号标签完全匹配的活动环境：{exact_name}"),
            )),
            1 => Ok(merged.into_iter().next().unwrap()),
            _ => Err(CoreError::new(
                ErrorCode::AmbiguousName,
                format!("检测到多个环境匹配到同一名称/账号标签：{exact_name}"),
            )),
        }
    }

    fn resolve_profile_unlocked(&self, exact_name: &str) -> CoreResult<CliProfileSummary> {
        let (row, matched_by) = self.resolve_profile_row_by_name(exact_name)?;
        let accounts = self.db.list_accounts_for_profile(&row.id)?;
        let rt_table = self.runtime_monitor.snapshot(DEFAULT_SNAPSHOT_MAX_AGE);
        let ud_str = self
            .storage
            .profile_user_data_dir(&row.id)
            .to_string_lossy()
            .to_string();
        let snap = rt_table.get_or_default(&row.id, row.lifecycle, ud_str);
        Ok(CliProfileSummary {
            id: row.id,
            name: row.name,
            status: snap.status,
            accounts,
            matched_by: Some(matched_by.to_string()),
            notes: row.notes,
            cdp_url: snap.cdp_url,
            ws_endpoint: snap.ws_endpoint,
            generation_id: snap.generation_id,
        })
    }

    /// 按 UUID 查询指定环境的统一运行状态快照（共享 RuntimeMonitor，不重复枚举进程）
    pub fn get_profile_status(&self, raw_uuid: &str) -> CoreResult<CliProfileSummary> {
        let uuid = validate_uuid(raw_uuid)?;
        let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(
                ErrorCode::ProfileNotFound,
                "指定 UUID 对应的活动环境不存在。",
            )
            .with_id(&uuid)
        })?;
        if row.lifecycle != ProfileLifecycle::Active {
            return Err(CoreError::new(
                ErrorCode::ProfileNotFound,
                format!("指定环境当前不可用（生命周期：{}）。", row.lifecycle.as_str()),
            )
            .with_id(&uuid));
        }

        let accounts = self.db.list_accounts_for_profile(&row.id)?;
        let rt_table = self.runtime_monitor.snapshot(DEFAULT_SNAPSHOT_MAX_AGE);
        let ud_str = self
            .storage
            .profile_user_data_dir(&row.id)
            .to_string_lossy()
            .to_string();
        let snap = rt_table.get_or_default(&row.id, row.lifecycle, ud_str);
        Ok(CliProfileSummary {
            id: row.id,
            name: row.name,
            status: snap.status,
            accounts,
            matched_by: None,
            notes: row.notes,
            cdp_url: snap.cdp_url,
            ws_endpoint: snap.ws_endpoint,
            generation_id: snap.generation_id,
        })
    }

    /// 校验并归一化一组账号标签（去重 + 检查与所有其他环境的名称/标签不冲突）
    fn validate_and_check_accounts(
        &self,
        raw_accounts: &[String],
        exclude_profile_id: Option<&str>,
    ) -> CoreResult<Vec<(String, String)>> {
        if raw_accounts.len() > 50 {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "单个浏览器环境最多绑定 50 个账号标签。",
            ));
        }
        let mut normalized: Vec<(String, String)> = Vec::new();
        for raw in raw_accounts {
            if raw.trim().is_empty() {
                continue;
            }
            let (label, label_key) = validate_and_normalize_name(raw)?;
            if normalized.iter().any(|(_, k)| k == &label_key) {
                continue;
            }
            if let Some(owner) = self
                .db
                .find_identifier_conflict(&label_key, exclude_profile_id)?
            {
                return Err(CoreError::new(
                    ErrorCode::InvalidName,
                    format!("账号标签「{label}」已被环境「{owner}」占用，不能重复绑定以防串号。"),
                ));
            }
            normalized.push((label, label_key));
        }
        Ok(normalized)
    }

    /// 新建独立 Brave 环境（遵循 pending_operations 分阶段事务，支持同时绑定多个平台账号标签）
    pub fn create_profile(
        &self,
        raw_name: &str,
        raw_accounts: &[String],
        raw_notes: Option<&str>,
        raw_theme_color: Option<&str>,
        locked: bool,
    ) -> CoreResult<ProfileDetail> {
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;
        self.ensure_storage_online()?;

        let (name, name_key) = validate_and_normalize_name(raw_name)?;
        let notes = validate_optional_notes(raw_notes)?;
        let theme_color = validate_optional_theme_color(raw_theme_color)?;

        if let Some(owner) = self.db.find_identifier_conflict(&name_key, None)? {
            return Err(CoreError::new(
                ErrorCode::InvalidName,
                format!("名称「{name}」已被环境「{owner}」的名称或账号标签占用。"),
            ));
        }

        let accounts = self.validate_and_check_accounts(raw_accounts, None)?;

        check_no_reparse_points_in_ancestors(&self.storage.profiles_dir())?;

        let uuid = Uuid::new_v4().hyphenated().to_string();
        let op_id = Uuid::new_v4().hyphenated().to_string();
        let now = chrono::Utc::now().to_rfc3339();
        let row = ProfileRow {
            id: uuid.clone(),
            name: name.clone(),
            name_key,
            notes: notes.clone(),
            default_url: None,
            theme_color: theme_color.clone(),
            locked,
            pinned: false,
            lifecycle: ProfileLifecycle::Creating,
            created_at: now.clone(),
            updated_at: now,
            last_opened_at: None,
            deleted_at: None,
            trash_dir_name: None,
        };

        self.db.begin_create_profile(&row, &op_id)?;
        if !accounts.is_empty() {
            if let Err(e) = self.db.replace_profile_accounts(&uuid, &accounts) {
                let _ = self.db.rollback_create_profile(&uuid, &op_id);
                return Err(e);
            }
        }

        let user_data_dir = self.storage.profile_user_data_dir(&uuid);
        let downloads_dir = self.storage.profile_downloads_dir(&uuid);
        let create_dirs_res = (|| -> CoreResult<()> {
            fs::create_dir_all(to_extended_path(&user_data_dir))?;
            fs::create_dir_all(to_extended_path(&downloads_dir))?;
            Ok(())
        })();

        if let Err(e) = create_dirs_res {
            let _ = self.db.mark_profile_error(&uuid, Some(&op_id), &e.message);
            return Err(e.with_id(&uuid));
        }
        self.db
            .update_operation_phase(&op_id, "dirs_created", None)?;

        if let Err(e) = seed_brave_preferences(
            &user_data_dir,
            &downloads_dir,
            &name,
            theme_color.as_deref(),
        ) {
            let _ = self.db.mark_profile_error(&uuid, Some(&op_id), &e.message);
            return Err(e.with_id(&uuid));
        }
        self.db
            .update_operation_phase(&op_id, "prefs_seeded", None)?;

        self.db.commit_create_profile(&uuid, &op_id)?;
        let _ = self.db.record_activity(
            "gui",
            "create",
            Some(&uuid),
            Some(&name),
            true,
            "已创建独立非 C 盘 Brave 环境",
        );

        let account_labels = accounts.into_iter().map(|(l, _)| l).collect();
        self.invalidate_size_cache(&uuid);
        let size_snap = self.disk_usage.get_snapshot(&uuid);

        Ok(ProfileDetail {
            id: uuid,
            name,
            accounts: account_labels,
            notes,
            default_url: None,
            theme_color,
            locked,
            pinned: false,
            size_bytes: size_snap.size_bytes,
            size_status: size_snap.scan_status,
            size_calculated_at: size_snap.calculated_at,
            size_revision: size_snap.revision,
            size_storage_identity: Some(size_snap.storage_identity),
            size_error: size_snap.last_error,
            lifecycle: ProfileLifecycle::Active,
            status: ProfileStatus::Stopped,
            runtime_revision: 0,
            runtime_storage_identity: Some(self.runtime_monitor.runtime_identity().to_string()),
            created_at: row.created_at.clone(),
            updated_at: row.created_at,
            last_opened_at: None,
            downloads_dir: downloads_dir.to_string_lossy().to_string(),
            cdp_port: None,
            cdp_url: None,
            ws_endpoint: None,
            generation_id: None,
            last_error: None,
        })
    }

    /// 更新环境元信息（改名、账号标签列表、备注、主题色、锁定状态；租约保护期间禁止变更账号标签与元信息，Bug 10 & 17）
    pub fn update_profile(
        &self,
        raw_uuid: &str,
        raw_name: &str,
        raw_accounts: &[String],
        raw_notes: Option<&str>,
        raw_theme_color: Option<&str>,
        locked: bool,
    ) -> CoreResult<ProfileDetail> {
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;
        self.ensure_storage_online()?;

        let uuid = validate_uuid(raw_uuid)?;
        self.ensure_no_data_replacement(&uuid)?;
        let (name, name_key) = validate_and_normalize_name(raw_name)?;
        let notes = validate_optional_notes(raw_notes)?;
        let theme_color = validate_optional_theme_color(raw_theme_color)?;

        let existing = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
        })?;
        if matches!(existing.lifecycle, ProfileLifecycle::Deleted | ProfileLifecycle::Purged) {
            return Err(
                CoreError::new(ErrorCode::ProfileNotFound, "指定环境已删除。").with_id(&uuid),
            );
        }
        // Bug 10：租约期间禁止修改环境名称或账号标签，避免破坏 AI 正在依赖的 --name 稳定映射
        self.leases.ensure_profile_mutable(&self.db, &uuid, None)?;

        if let Some(owner) = self.db.find_identifier_conflict(&name_key, Some(&uuid))? {
            return Err(CoreError::new(
                ErrorCode::InvalidName,
                format!("名称「{name}」已被环境「{owner}」的名称或账号标签占用。"),
            ));
        }

        let accounts = self.validate_and_check_accounts(raw_accounts, Some(&uuid))?;
        let old_accounts: Vec<(String, String)> = self
            .db
            .list_accounts_for_profile(&uuid)?
            .into_iter()
            .filter_map(|lbl| validate_and_normalize_name(&lbl).ok())
            .collect();

        // 在写入数据库前预先枚举当前会话进程，避免写库后进程枚举失败导致状态不一致
        let all_brave = enumerate_current_session_brave_processes()?;

        self.db.update_profile_and_accounts(
            &uuid, &name, &name_key, notes.as_deref(), theme_color.as_deref(), locked, &accounts,
        )?;

        let updated_row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "更新后无法读取环境记录。").with_id(&uuid)
        })?;
        let snap = self.inspect_profile_runtime(&updated_row, &all_brave);
        if snap.status == ProfileStatus::Stopped {
            // Bug 12 & 17：Brave Preferences 写入失败时立即回滚数据库至旧元信息，保持 DB 与磁盘配置强一致
            if let Err(pref_err) = update_stopped_profile_preferences(
                &self.storage.profile_user_data_dir(&uuid),
                &name,
                theme_color.as_deref(),
            ) {
                let rollback_res = self.db.update_profile_and_accounts(
                    &uuid,
                    &existing.name,
                    &existing.name_key,
                    existing.notes.as_deref(),
                    existing.theme_color.as_deref(),
                    existing.locked,
                    &old_accounts,
                );
                if let Err(rb_err) = rollback_res {
                    tracing::error!(
                        "更新环境 {} Preferences 失败且数据库回滚失败: {}",
                        uuid,
                        rb_err.message
                    );
                }
                return Err(pref_err);
            }
        }

        let account_labels = accounts.into_iter().map(|(l, _)| l).collect();
        let size_snap = self.disk_usage.get_snapshot(&uuid);
        let generation_id = snap.main_proc.as_ref()
            .map(|proc| self.verified_running_generation(&uuid, proc))
            .transpose()?;
        let last_error = if updated_row.lifecycle == ProfileLifecycle::Error {
            self.db.get_latest_error_for_profile(&uuid)?
        } else {
            None
        };

        Ok(ProfileDetail {
            id: updated_row.id,
            name: updated_row.name,
            accounts: account_labels,
            notes: updated_row.notes,
            default_url: updated_row.default_url,
            theme_color: updated_row.theme_color,
            locked: updated_row.locked,
            pinned: updated_row.pinned,
            size_bytes: size_snap.size_bytes,
            size_status: size_snap.scan_status,
            size_calculated_at: size_snap.calculated_at,
            size_revision: size_snap.revision,
            size_storage_identity: Some(size_snap.storage_identity),
            size_error: size_snap.last_error,
            lifecycle: updated_row.lifecycle,
            status: snap.status,
            runtime_revision: 0,
            runtime_storage_identity: Some(self.runtime_monitor.runtime_identity().to_string()),
            created_at: updated_row.created_at,
            updated_at: updated_row.updated_at,
            last_opened_at: updated_row.last_opened_at,
            downloads_dir: self
                .storage
                .profile_downloads_dir(&uuid)
                .to_string_lossy()
                .to_string(),
            cdp_port: snap.cdp_port,
            cdp_url: snap.cdp_url,
            ws_endpoint: snap.ws_endpoint,
            generation_id,
            last_error,
        })
    }

    /// 独立原子切换防误删保护锁（绝不覆盖名称、备注或账号标签，Bug 23）
    pub fn set_profile_locked(&self, raw_uuid: &str, locked: bool) -> CoreResult<bool> {
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;
        let uuid = validate_uuid(raw_uuid)?;
        self.leases.ensure_profile_mutable(&self.db, &uuid, None)?;
        self.db.set_profile_locked(&uuid, locked)?;
        Ok(locked)
    }

    /// 安全删除环境：校验未锁定且无任何进程残留后，同卷移入 `trash\<uuid>`
    pub fn delete_profile(&self, raw_uuid: &str, gui_confirmed: bool) -> CoreResult<DeleteResult> {
        if !gui_confirmed {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "删除环境需要明确的用户确认。",
            ));
        }

        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;
        self.ensure_storage_online()?;

        let uuid = validate_uuid(raw_uuid)?;
        self.ensure_no_data_replacement(&uuid)?;
        if self.db.list_pending_operations_for_profile(&uuid)?.iter().any(|op| op.kind == "purge_snapshot") {
            return Err(CoreError::new(ErrorCode::ProfileBusy, "请先完成历史快照清理。"));
        }
        let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
        })?;
        if matches!(row.lifecycle, ProfileLifecycle::Deleted | ProfileLifecycle::Purged) {
            return Err(
                CoreError::new(ErrorCode::ProfileNotFound, "指定环境已被删除。").with_id(&uuid),
            );
        }
        if row.lifecycle != ProfileLifecycle::Active {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "故障或非活动状态环境请使用故障处置接口移除，禁止走普通删除流程。",
            )
            .with_id(&uuid));
        }
        if row.locked {
            return Err(CoreError::new(
                ErrorCode::ProfileLocked,
                format!("环境「{}」已开启防误删保护锁，请先解锁后再删除。", row.name),
            )
            .with_id(&uuid));
        }
        self.leases.ensure_profile_mutable(&self.db, &uuid, None)?;

        let profile_dir = self.storage.profile_dir(&uuid);
        let user_data_dir = self.storage.profile_user_data_dir(&uuid);
        check_no_reparse_points_in_ancestors(&profile_dir)?;
        check_no_reparse_points_in_ancestors(&user_data_dir)?;
        check_no_reparse_points_in_ancestors(&self.storage.trash_dir())?;

        // Bug 01：禁止在活动环境物理目录缺失时直接静默标记为 deleted（避免磁盘异常或路径错误误删记录）
        if !to_extended_path(&profile_dir).is_dir() {
            return Err(CoreError::new(
                ErrorCode::StorageUnavailable,
                format!(
                    "环境「{}」的磁盘目录不存在（{}），已拒绝将其标记为已删除，请先检查磁盘连接或重新定位数据目录。",
                    row.name,
                    profile_dir.display()
                ),
            )
            .with_id(&uuid));
        }

        let all_brave = enumerate_current_session_brave_processes()?;
        let (has_proc, denied) = self.has_any_process_using_profile(&all_brave, &user_data_dir);
        if denied {
            return Err(CoreError::new(
                ErrorCode::StateUnknown,
                "检测到无法核验权限的 Brave 进程，出于安全考虑禁止删除该环境。",
            )
            .with_id(&uuid));
        }
        if has_proc {
            return Err(CoreError::new(
                ErrorCode::ProfileBusy,
                format!(
                    "环境「{}」仍有运行中或后台残留的 Brave 进程，请先完全关闭后再删除。",
                    row.name
                ),
            )
            .with_id(&uuid));
        }

        fs::create_dir_all(to_extended_path(&self.storage.trash_dir()))?;
        let mut trash_dir_name = uuid.clone();
        let mut trash_dir = self.storage.trash_dir().join(&trash_dir_name);
        if to_extended_path(&trash_dir).exists() {
            trash_dir_name = format!("{}-{}-{}", uuid, chrono::Utc::now().timestamp(), Uuid::new_v4().simple());
            trash_dir = self.storage.trash_dir().join(&trash_dir_name);
        }
        check_no_reparse_points_in_ancestors(&trash_dir)?;

        let op_id = Uuid::new_v4().hyphenated().to_string();
        let trash_str = trash_dir.to_string_lossy().to_string();
        self.db.begin_delete_profile(&uuid, &op_id, &trash_dir_name)?;
        self.db
            .update_operation_phase(&op_id, "moving_to_trash", None)?;

        // 删除移动目录前先取消并等待在途体积扫描释放 Windows 目录句柄，避免 fs::rename 报句柄占用
        self.cancel_size_cache(&uuid);
        let ext_src = to_extended_path(&profile_dir);
        let ext_dst = to_extended_path(&trash_dir);
        if ext_src.exists() {
            if let Err(e) = fs::rename(&ext_src, &ext_dst) {
                let _ = self.db.restore_profile_active(&uuid);
                self.invalidate_size_cache(&uuid);
                return Err(CoreError::new(
                    ErrorCode::ProfileBusy,
                    format!("移入回收目录失败（可能有文件或后台进程仍占用目录）：{e}"),
                )
                .with_id(&uuid));
            }
        }

        self.db.update_operation_phase(&op_id, "moved", None)?;
        self.db
            .commit_delete_profile(&uuid, &op_id, Some(&trash_dir_name))?;
        self.cancel_size_cache(&uuid);
        let _ = self.db.record_activity(
            "gui",
            "delete",
            Some(&uuid),
            Some(&row.name),
            true,
            "已移入本地回收站",
        );

        Ok(DeleteResult {
            ok: true,
            id: uuid,
            name: row.name,
            trash_path: trash_str,
        })
    }

    /// 精确解析回收站记录对应的真实回收目录（优先严格使用数据库持久化的 `trash_dir_name`，禁止在多副本间模糊猜选）
    fn resolve_exact_trash_dir_for_profile(
        &self,
        row: &ProfileRow,
    ) -> CoreResult<Option<(String, PathBuf)>> {
        let trash_root = self.storage.trash_dir();
        if let Some(ref saved_name) = row.trash_dir_name {
            let clean = saved_name.trim();
            if clean.is_empty()
                || clean.contains(['\\', '/', ':'])
                || clean == "."
                || clean == ".."
            {
                return Err(CoreError::new(
                    ErrorCode::UnsafePath,
                    "数据库中记录的回收站目录名格式非法。",
                )
                .with_id(&row.id));
            }
            let full = trash_root.join(clean);
            if to_extended_path(&full).is_dir() {
                check_no_reparse_points_in_ancestors(&full)?;
                return Ok(Some((clean.to_string(), full)));
            }
            return Ok(None);
        }

        // 兼容历史旧库记录（无 trash_dir_name 列）：仅当回收站中存在唯一匹配目录时才允许定位，多副本拒绝猜测
        let prefix = format!("{}-", row.id);
        let Ok(entries) = fs::read_dir(to_extended_path(&trash_root)) else {
            return Ok(None);
        };
        let mut candidates: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let fname = e.file_name().to_string_lossy().to_string();
                let is_match = fname == row.id || fname.starts_with(&prefix);
                if is_match && e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    Some((fname.clone(), trash_root.join(fname)))
                } else {
                    None
                }
            })
            .collect();
        if candidates.len() > 1 {
            return Err(CoreError::new(
                ErrorCode::StorageError,
                format!(
                    "回收站中发现多个归属 {} 的旧版本目录且缺少精确记录，为防止恢复/清理错误版本已拒绝自动选择，请人工核对 trash 目录。",
                    row.id
                ),
            )
            .with_id(&row.id));
        }
        if let Some((name, path)) = candidates.pop() {
            check_no_reparse_points_in_ancestors(&path)?;
            return Ok(Some((name, path)));
        }
        Ok(None)
    }

    /// 检查回收站是否存在任意归属该 UUID 的目录（用于故障重试防盲建空白目录）
    fn any_trash_dir_exists_for_uuid(&self, uuid: &str) -> bool {
        let trash_root = self.storage.trash_dir();
        if to_extended_path(&trash_root.join(uuid)).exists() {
            return true;
        }
        let prefix = format!("{uuid}-");
        fs::read_dir(to_extended_path(&trash_root))
            .ok()
            .map(|entries| {
                entries.flatten().any(|e| {
                    let fname = e.file_name().to_string_lossy().to_string();
                    fname == uuid || fname.starts_with(&prefix)
                })
            })
            .unwrap_or(false)
    }

    /// 为回收站恢复挑选不与现有环境/标签冲突的安全名称
    fn pick_safe_restore_name(&self, row: &ProfileRow) -> CoreResult<(String, String, bool)> {
        let mut final_name = row.name.clone();
        let mut final_key = row.name_key.clone();
        let mut renamed = false;
        if self
            .db
            .find_identifier_conflict(&final_key, Some(&row.id))?
            .is_some()
        {
            let base: String = row.name.chars().take(65).collect();
            for idx in 1..=99 {
                let candidate = if idx == 1 {
                    format!("{base}-恢复")
                } else {
                    format!("{base}-恢复{idx}")
                };
                if let Ok((n, k)) = validate_and_normalize_name(&candidate) {
                    if self.db.find_identifier_conflict(&k, Some(&row.id))?.is_none() {
                        final_name = n;
                        final_key = k;
                        renamed = true;
                        break;
                    }
                }
            }
        }
        if self
            .db
            .find_identifier_conflict(&final_key, Some(&row.id))?
            .is_some()
        {
            return Err(CoreError::new(
                ErrorCode::InvalidName,
                "找不到可用的恢复名称，原回收站数据未移动。",
            ));
        }
        Ok((final_name, final_key, renamed))
    }

    /// 过滤掉恢复期间已被其他活动环境占用的旧账号标签，防串号
    fn filter_non_conflicting_accounts(&self, uuid: &str) -> CoreResult<Vec<(String, String)>> {
        let old_labels = self.db.list_accounts_for_profile(uuid)?;
        let mut kept_accounts = Vec::new();
        for lbl in old_labels {
            if let Ok((n, k)) = validate_and_normalize_name(&lbl) {
                if self.db.find_identifier_conflict(&k, Some(uuid))?.is_none() {
                    kept_accounts.push((n, k));
                }
            }
        }
        Ok(kept_accounts)
    }

    /// 列出回收站中可恢复或可彻底清理的环境目录（单条记录目录冲突/异常独立标注，绝不拖垮整个回收站列表，Bug 03 & 04）
    pub fn list_trash_profiles(&self) -> CoreResult<Vec<TrashedProfile>> {
        let deleted_rows = self.db.list_deleted_profiles()?;
        let mut out = Vec::new();
        for row in deleted_rows {
            let pending_ops = self.db.list_pending_operations_for_profile(&row.id)?;
            let pending_error = pending_ops.into_iter().find_map(|op| match op.kind.as_str() {
                "purge_trash" => Some(op.last_error.unwrap_or_else(|| "彻底清理尚未完成，可重试清理或重启 BrowserNest。".to_string())),
                "restore_trash" => op.last_error,
                _ => None,
            });

            match self.resolve_exact_trash_dir_for_profile(&row) {
                Ok(Some((dir_name, full_path))) => {
                    let size_bytes = compute_dir_size_bytes(&full_path);
                    let healthy = pending_error.is_none();
                    out.push(TrashedProfile {
                        id: row.id,
                        name: row.name,
                        notes: row.notes,
                        deleted_at: row.deleted_at,
                        trash_dir_name: dir_name,
                        trash_path: full_path.to_string_lossy().to_string(),
                        size_bytes,
                        healthy,
                        error_message: pending_error,
                    });
                }
                Ok(None) => {
                    if let Some(err_msg) = pending_error {
                        out.push(TrashedProfile {
                            id: row.id,
                            name: row.name,
                            notes: row.notes,
                            deleted_at: row.deleted_at,
                            trash_dir_name: row.trash_dir_name.unwrap_or_default(),
                            trash_path: String::new(),
                            size_bytes: 0,
                            healthy: false,
                            error_message: Some(err_msg),
                        });
                    }
                }
                Err(e) => {
                    out.push(TrashedProfile {
                        id: row.id,
                        name: row.name,
                        notes: row.notes,
                        deleted_at: row.deleted_at,
                        trash_dir_name: row.trash_dir_name.unwrap_or_default(),
                        trash_path: String::new(),
                        size_bytes: 0,
                        healthy: false,
                        error_message: Some(e.message),
                    });
                }
            }
        }
        Ok(out)
    }

    /// 从本地回收站恢复指定环境（持久化 pending_operations 事务防崩溃丢失，精确目录定位不猜副本）
    pub fn restore_trashed_profile(&self, raw_uuid: &str) -> CoreResult<RestoreResult> {
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;
        self.ensure_storage_online()?;

        let uuid = validate_uuid(raw_uuid)?;
        if self.db.list_pending_operations_for_profile(&uuid)?.iter()
            .any(|op| matches!(op.kind.as_str(), "purge_trash" | "restore_backup" | "swap_snapshot"))
        {
            return Err(CoreError::new(ErrorCode::ProfileBusy, "回收站条目有未完成的操作，请重启 BrowserNest 后重试。"));
        }
        let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "回收站中未找到该环境记录。").with_id(&uuid)
        })?;
        if row.lifecycle != ProfileLifecycle::Deleted {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "该环境当前不在回收站中。",
            )
            .with_id(&uuid));
        }

        let (trash_dir_name, trash_path) = self
            .resolve_exact_trash_dir_for_profile(&row)?
            .ok_or_else(|| {
                CoreError::new(
                    ErrorCode::StorageUnavailable,
                    "回收目录中已不存在该环境的磁盘文件，无法恢复。",
                )
                .with_id(&uuid)
            })?;

        check_no_reparse_points_in_ancestors(&trash_path)?;
        let target_profile_dir = self.storage.profile_dir(&uuid);
        check_no_reparse_points_in_ancestors(&target_profile_dir)?;
        if to_extended_path(&target_profile_dir).exists() {
            return Err(CoreError::new(
                ErrorCode::StorageError,
                "目标活动目录已存在，无法覆盖恢复。",
            )
            .with_id(&uuid));
        }

        let (final_name, final_key, renamed) = self.pick_safe_restore_name(&row)?;
        let kept_accounts = self.filter_non_conflicting_accounts(&uuid)?;

        let op_id = Uuid::new_v4().hyphenated().to_string();
        self.db
            .begin_restore_trash_profile(&uuid, &op_id, &trash_dir_name)?;

        if let Err(e) = fs::create_dir_all(to_extended_path(&self.storage.profiles_dir())) {
            let _ = self.db.delete_pending_operation(&op_id);
            return Err(CoreError::from(e));
        }
        if let Err(e) = fs::rename(
            to_extended_path(&trash_path),
            to_extended_path(&target_profile_dir),
        ) {
            let _ = self.db.delete_pending_operation(&op_id);
            return Err(CoreError::from(e));
        }
        let _ = self
            .db
            .update_operation_phase(&op_id, "moved_to_profiles", None);

        if let Err(err) = self.db.restore_deleted_profile_with_accounts(
            &uuid,
            Some(&op_id),
            &final_name,
            &final_key,
            &kept_accounts,
        ) {
            if let Err(rollback) = fs::rename(
                to_extended_path(&target_profile_dir),
                to_extended_path(&trash_path),
            ) {
                return Err(CoreError::new(
                    ErrorCode::StorageError,
                    format!(
                        "恢复数据库失败，且目录回滚失败：{rollback}；请保留目录 {} 并人工恢复。原错误：{}",
                        target_profile_dir.display(),
                        err.message
                    ),
                ));
            }
            let _ = self.db.delete_pending_operation(&op_id);
            return Err(err);
        }
        self.invalidate_size_cache(&uuid);

        Ok(RestoreResult {
            ok: true,
            id: uuid,
            name: final_name,
            renamed,
        })
    }

    /// 彻底清除回收站目录；先分离目录，再删除暂存内容并提交终态。
    pub fn purge_trashed_profile(&self, raw_uuid: &str, gui_confirmed: bool) -> CoreResult<PurgeResult> {
        if !gui_confirmed {
            return Err(CoreError::new(ErrorCode::InvalidArgument, "彻底清除回收站数据需要明确的用户确认。"));
        }
        let _guard = self.op_lock.lock().map_err(|_| CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。"))?;
        self.ensure_storage_online()?;
        let uuid = validate_uuid(raw_uuid)?;
        let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "未找到该回收站记录。").with_id(&uuid)
        })?;
        if row.lifecycle == ProfileLifecycle::Purged {
            return Ok(PurgeResult { ok: true, id: uuid, freed_bytes: 0 });
        }
        if row.lifecycle != ProfileLifecycle::Deleted {
            return Err(CoreError::new(ErrorCode::InvalidArgument, "只能彻底清除处于回收站中的已删除环境。").with_id(&uuid));
        }
        let pending = self.db.list_pending_operations_for_profile(&uuid)?;
        let op = if let Some(op) = pending.iter().find(|op| op.kind == "purge_trash") {
            op.clone()
        } else {
            if !pending.is_empty() {
                return Err(CoreError::new(ErrorCode::ProfileBusy, "回收站条目有未完成的恢复操作。"));
            }
            let (name, _) = self.resolve_exact_trash_dir_for_profile(&row)?
                .ok_or_else(|| CoreError::new(ErrorCode::ProfileNotFound, "回收目录中该文件已被清理。").with_id(&uuid))?;
            self.begin_purge(&uuid, "purge_trash", &name)?
        };
        let freed_bytes = self.resume_purge(&op)?;
        Ok(PurgeResult { ok: true, id: uuid, freed_bytes })
    }

    /// 为指定环境在桌面生成独立 Brave 快捷方式（脱离 BrowserNest 也可直接双击使用）
    pub fn create_desktop_shortcut(&self, raw_uuid: &str, with_cdp: bool) -> CoreResult<String> {
        let uuid = validate_uuid(raw_uuid)?;
        let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
        })?;
        if row.lifecycle != ProfileLifecycle::Active {
            return Err(CoreError::new(
                ErrorCode::ProfileNotFound,
                "只能为活动状态的环境创建桌面快捷方式。",
            )
            .with_id(&uuid));
        }

        // Both legacy shortcut options now use the same controlled core entry point.
        let _ = with_cdp;
        self.require_brave_exe()?;
        create_brave_desktop_shortcut(&row.name, &uuid)
    }

    /// 处置处于 `error` 状态的故障环境（区分故障来源禁止盲建空白目录，移除强制校验保护锁）
    pub fn resolve_error_profile(
        &self,
        raw_uuid: &str,
        action: ErrorProfileAction,
        gui_confirmed: bool,
    ) -> CoreResult<Value> {
        if !gui_confirmed {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "故障环境处置需要明确的用户确认。",
            ));
        }
        let res = (|| -> CoreResult<Value> {
            let _guard = self.op_lock.lock().map_err(|_| {
                CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
            })?;
            self.ensure_storage_online()?;

            let uuid = validate_uuid(raw_uuid)?;
            self.ensure_no_data_replacement(&uuid)?;
            let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
                CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
            })?;
            if row.lifecycle != ProfileLifecycle::Error {
                return Err(CoreError::new(
                    ErrorCode::InvalidArgument,
                    "该环境当前不处于 error 故障状态。",
                )
                .with_id(&uuid));
            }

            let profile_dir = self.storage.profile_dir(&uuid);
            let user_data_dir = self.storage.profile_user_data_dir(&uuid);
            let downloads_dir = self.storage.profile_downloads_dir(&uuid);
            check_no_reparse_points_in_ancestors(&profile_dir)?;
            check_no_reparse_points_in_ancestors(&user_data_dir)?;

            let all_brave = enumerate_current_session_brave_processes()?;
            let (has_proc, denied) = self.has_any_process_using_profile(&all_brave, &user_data_dir);
            if has_proc || denied {
                return Err(CoreError::new(
                    ErrorCode::ProfileBusy,
                    "该故障环境仍有关联或无法核验的 Brave 进程，请先关闭浏览器再操作。",
                )
                .with_id(&uuid));
            }

            match action {
                ErrorProfileAction::Retry => {
                    let pending = self.db.list_pending_operations_for_profile(&uuid)?;
                    let has_create_op = pending.iter().any(|op| op.kind == "create");
                    let has_delete_or_restore_op = pending
                        .iter()
                        .any(|op| op.kind == "delete" || op.kind == "restore_trash");

                    let prefs_ok = user_data_dir.join("Default").join("Preferences").is_file();
                    if prefs_ok {
                        // 磁盘原数据完好：仅确保下载目录存在并恢复 active，不覆写用户数据
                        fs::create_dir_all(to_extended_path(&downloads_dir))?;
                        self.db.restore_profile_active(&uuid)?;
                        self.invalidate_size_cache(&uuid);
                        return Ok(json!({ "ok": true, "id": uuid, "action": "restored" }));
                    }

                    // 严格区分故障来源：严禁对删除中断、恢复中断或回收站已有数据的环境盲建空白目录
                    if has_delete_or_restore_op || self.any_trash_dir_exists_for_uuid(&uuid) {
                        return Err(CoreError::new(
                            ErrorCode::StorageUnavailable,
                            "检测到该故障来源于删除/恢复中断，或回收站中仍存有原数据目录；为防止生成空白环境冒名顶替，已禁止自动新建空白目录，请检查回收站或人工恢复。",
                        )
                        .with_id(&uuid));
                    }

                    if !has_create_op {
                        return Err(CoreError::new(
                            ErrorCode::StorageUnavailable,
                            "该环境不是新建中断且磁盘核心数据（Default/Preferences）已缺失，拒绝生成空白环境；请先从冷备份恢复或确认移除。",
                        )
                        .with_id(&uuid));
                    }

                    // 确认为 create 阶段中断且无历史数据：允许继续完成初始化
                    fs::create_dir_all(to_extended_path(&user_data_dir))?;
                    fs::create_dir_all(to_extended_path(&downloads_dir))?;
                    seed_brave_preferences(
                        &user_data_dir,
                        &downloads_dir,
                        &row.name,
                        row.theme_color.as_deref(),
                    )?;
                    self.db.restore_profile_active(&uuid)?;
                    self.invalidate_size_cache(&uuid);
                    Ok(json!({ "ok": true, "id": uuid, "action": "restored" }))
                }
                ErrorProfileAction::Remove => {
                    // 统一保护锁与租约校验：故障移除严禁绕过防误删保护锁
                    if row.locked {
                        return Err(CoreError::new(
                            ErrorCode::ProfileLocked,
                            format!("环境「{}」已开启防误删保护锁，请先解锁后再移除。", row.name),
                        )
                        .with_id(&uuid));
                    }
                    self.leases.ensure_profile_mutable(&self.db, &uuid, None)?;

                    // 移动故障目录前先取消并等待在途体积扫描释放目录句柄
                    self.cancel_size_cache(&uuid);
                    let ext_src = to_extended_path(&profile_dir);
                    let mut moved_to: Option<String> = None;
                    let mut moved_dst_path: Option<PathBuf> = None;
                    let mut trash_dir_name: Option<String> = None;
                    if ext_src.exists() {
                        check_no_reparse_points_in_ancestors(&self.storage.trash_dir())?;
                        fs::create_dir_all(to_extended_path(&self.storage.trash_dir()))?;
                        let dir_name = format!(
                            "{}-err-{}-{}",
                            uuid,
                            chrono::Utc::now().timestamp(),
                            Uuid::new_v4().simple()
                        );
                        let trash_dst = self.storage.trash_dir().join(&dir_name);
                        check_no_reparse_points_in_ancestors(&trash_dst)?;
                        fs::rename(&ext_src, to_extended_path(&trash_dst))?;
                        moved_to = Some(trash_dst.to_string_lossy().to_string());
                        moved_dst_path = Some(trash_dst);
                        trash_dir_name = Some(dir_name);
                    }
                    if let Err(db_err) = self
                        .db
                        .mark_error_profile_deleted(&uuid, trash_dir_name.as_deref())
                    {
                        if let Some(dst) = moved_dst_path {
                            if let Err(rb_err) = fs::rename(to_extended_path(&dst), &ext_src) {
                                return Err(CoreError::new(
                                    ErrorCode::StorageError,
                                    format!(
                                        "标记故障环境已删除失败（{}），且目录回滚失败（{rb_err}）；原目录已移至 {}，请人工核验。",
                                        db_err.message,
                                        dst.display()
                                    ),
                                )
                                .with_id(&uuid));
                            }
                        }
                        return Err(db_err);
                    }
                    self.cancel_size_cache(&uuid);
                    Ok(json!({ "ok": true, "id": uuid, "action": "removed", "trash_path": moved_to }))
                }
            }
        })();
        if res.is_ok() {
            // 释放 op_lock 后刷新运行态快照，避免故障恢复/移除后界面短暂看到脏 Error 快照
            let _ = self.runtime_monitor.refresh_now();
        }
        res
    }

    /// 置顶或取消置顶指定环境
    pub fn set_profile_pinned(&self, raw_uuid: &str, pinned: bool) -> CoreResult<bool> {
        let uuid = validate_uuid(raw_uuid)?;
        self.db.set_profile_pinned(&uuid, pinned)?;
        Ok(pinned)
    }

    /// 清理指定已停止环境的可再生 Brave 垃圾缓存（保留全部 Cookie、登录态与扩展；受租约与存储在线保护，Bug 13）
    pub fn clear_profile_cache(&self, raw_uuid: &str) -> CoreResult<CacheCleanResult> {
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;
        self.ensure_storage_online()?;

        let uuid = validate_uuid(raw_uuid)?;
        self.leases.ensure_profile_mutable(&self.db, &uuid, None)?;
        let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
        })?;
        if row.lifecycle != ProfileLifecycle::Active {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                format!("仅允许清理活动环境的缓存（当前状态：{}）。", row.lifecycle.as_str()),
            )
            .with_id(&uuid));
        }
        let user_data_dir = self.storage.profile_user_data_dir(&uuid);
        check_no_reparse_points_in_ancestors(&user_data_dir)?;

        let all_brave = enumerate_current_session_brave_processes()?;
        let (has_proc, denied) = self.has_any_process_using_profile(&all_brave, &user_data_dir);
        if has_proc || denied {
            return Err(CoreError::new(
                ErrorCode::ProfileBusy,
                format!("环境「{}」仍在运行或状态未明，请先完全关闭 Brave 再清理缓存。", row.name),
            )
            .with_id(&uuid));
        }

        self.quiesce_size_scan_for_mutation(&uuid);
        let (freed_bytes, removed_dirs) = clear_brave_regenerable_cache(&user_data_dir)?;
        self.invalidate_size_cache(&uuid);
        let _ = self.db.record_activity(
            "gui",
            "clear_cache",
            Some(&uuid),
            Some(&row.name),
            true,
            &format!(
                "清理 {removed_dirs} 个缓存目录，释放 {:.1} MB（登录态已完整保留）",
                freed_bytes as f64 / (1024.0 * 1024.0)
            ),
        );

        Ok(CacheCleanResult {
            ok: true,
            id: uuid,
            name: row.name,
            freed_bytes,
            removed_dirs,
        })
    }

    /// 将指定已停止环境的核心登录态与配置冷备份到非 C 盘 `.zip` 文件（自动排除可再生缓存与锁文件）
    pub fn backup_profile(&self, raw_uuid: &str) -> CoreResult<BackupResult> {
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;
        self.ensure_storage_online()?;

        let uuid = validate_uuid(raw_uuid)?;
        self.ensure_no_data_replacement(&uuid)?;
        let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
        })?;
        let user_data_dir = self.storage.profile_user_data_dir(&uuid);
        check_no_reparse_points_in_ancestors(&user_data_dir)?;

        let all_brave = enumerate_current_session_brave_processes()?;
        let (has_proc, denied) = self.has_any_process_using_profile(&all_brave, &user_data_dir);
        if has_proc || denied {
            return Err(CoreError::new(
                ErrorCode::ProfileBusy,
                format!("环境「{}」仍在运行或状态未明，请先完全关闭 Brave 再执行冷备份。", row.name),
            )
            .with_id(&uuid));
        }

        if row.lifecycle != ProfileLifecycle::Active {
            return Err(CoreError::new(ErrorCode::ProfileNotFound, "仅允许备份活动环境。"));
        }
        let backups_dir = self.storage.backups_dir();
        let zip_name = build_backup_filename(&row.name);
        let dest_zip = backups_dir.join(zip_name);
        let (file_count, size_bytes) = backup_user_data_to_zip(&user_data_dir, &dest_zip, &uuid)?;
        // 每个环境自动保留最近 10 份含清单冷备份，防止非 C 盘备份目录长期无限膨胀
        let pruned = prune_old_backups_for_profile(&backups_dir, &uuid, 10);
        if pruned > 0 {
            tracing::info!("环境 {} 自动滚动清理了 {} 份历史旧备份", row.name, pruned);
        }
        let backup_path = dest_zip.to_string_lossy().to_string();

        let _ = self.db.record_activity(
            "gui",
            "backup",
            Some(&uuid),
            Some(&row.name),
            true,
            &format!(
                "冷备份完成（{file_count} 个文件，{:.1} MB）→ {backup_path}",
                size_bytes as f64 / (1024.0 * 1024.0)
            ),
        );

        Ok(BackupResult {
            ok: true,
            id: uuid,
            name: row.name,
            backup_path,
            file_count,
            size_bytes,
        })
    }

    /// 从冷备份 ZIP 恢复指定已停止环境的 `user-data`（防 Zip Slip 校验，失败自动回滚原数据）
    pub fn restore_profile_from_backup(
        &self,
        raw_uuid: &str,
        zip_path: &Path,
    ) -> CoreResult<BackupRestoreResult> {
        self.restore_profile_from_backup_with_options(raw_uuid, zip_path, false)
    }

    pub fn restore_profile_from_backup_with_options(
        &self,
        raw_uuid: &str,
        zip_path: &Path,
        allow_legacy_without_manifest: bool,
    ) -> CoreResult<BackupRestoreResult> {
        let res = (|| -> CoreResult<BackupRestoreResult> {
            let _guard = self.op_lock.lock().map_err(|_| {
                CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
            })?;
            self.ensure_storage_online()?;

            let uuid = validate_uuid(raw_uuid)?;
            let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
                CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
            })?;
            self.leases.ensure_profile_mutable(&self.db, &uuid, None)?;
            let user_data_dir = self.storage.profile_user_data_dir(&uuid);
            let profile_dir = self.storage.profile_dir(&uuid);
            check_no_reparse_points_in_ancestors(&profile_dir)?;
            let all_brave = enumerate_current_session_brave_processes()?;
            let (has_proc, denied) = self.has_any_process_using_profile(&all_brave, &user_data_dir);
            if has_proc || denied {
                return Err(CoreError::new(
                    ErrorCode::ProfileBusy,
                    format!("环境「{}」仍在运行或状态未明，请先完全关闭 Brave 再恢复备份。", row.name),
                )
                .with_id(&uuid));
            }

            // Bug 01：允许对已解锁的 Active 或 Error 故障环境从同 UUID 有效冷备份恢复自救
            if row.locked {
                return Err(CoreError::new(
                    ErrorCode::ProfileLocked,
                    "恢复会覆盖浏览器数据，请先解除该环境的防误删保护锁。",
                ));
            }
            if !matches!(row.lifecycle, ProfileLifecycle::Active | ProfileLifecycle::Error) {
                return Err(CoreError::new(
                    ErrorCode::InvalidArgument,
                    format!(
                        "仅允许对活动或故障状态的环境执行冷备份恢复（当前状态：{}）。",
                        row.lifecycle.as_str()
                    ),
                ));
            }
            self.quiesce_size_scan_for_mutation(&uuid);
            let request = crate::storage::canonical_path_for_compare(zip_path);
            let restored_files = if let Some(op) = self.pending_data_replacement(&uuid)? {
                self.retry_data_replacement(&op, "restore_backup", &request)?
            } else {
                let (operation_id, files) = stage_zip_for_restore(
                    zip_path, &user_data_dir, &uuid, allow_legacy_without_manifest,
                )?;
                let replacement = DataReplacement {
                    input_name: format!(".restore-staging-{operation_id}"),
                    backup_name: format!(".user-data-rollback-{operation_id}"),
                    had_current: crate::storage::directory_exists(&user_data_dir)?,
                    request,
                    restored_files: files,
                };
                let stage = profile_dir.join(&replacement.input_name);
                if let Err(err) = self.record_data_replacement(&uuid, &operation_id.to_string(), "restore_backup", &replacement) {
                    let _ = fs::remove_dir_all(to_extended_path(&stage));
                    return Err(err);
                }
                self.resume_data_replacement(&uuid, &operation_id.to_string(), &replacement)?;
                files
            };
            self.invalidate_size_cache(&uuid);
            let _ = self.db.record_activity(
                "gui",
                "restore_backup",
                Some(&uuid),
                Some(&row.name),
                true,
                &format!("从备份恢复 {restored_files} 个文件 ← {}", zip_path.display()),
            );

            Ok(BackupRestoreResult {
                ok: true,
                id: uuid,
                name: row.name,
                restored_files,
            })
        })();
        if res.is_ok() {
            // 释放 op_lock 后同步刷新运行态快照，确保故障自救后状态立刻由 Error 变为 Stopped
            let _ = self.runtime_monitor.refresh_now();
        }
        res
    }

    /// 列出指定环境目录中的历史恢复前保底快照（`.user-data-rollback-<uuid>`）
    pub fn list_profile_rollback_snapshots(
        &self,
        raw_uuid: &str,
    ) -> CoreResult<Vec<RollbackSnapshot>> {
        let uuid = validate_uuid(raw_uuid)?;
        let _row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
        })?;
        let profile_dir = self.storage.profile_dir(&uuid);
        let raw_list = list_rollback_snapshots(&profile_dir)?;
        let pending = self.db.list_pending_operations_for_profile(&uuid)?;
        Ok(raw_list
            .into_iter()
            .filter(|(name, _, _, _)| !pending.iter().any(|op| op.kind == "purge_snapshot" && op.target_path.as_deref() == Some(name)))
            .map(|(name, full, size, created_at)| RollbackSnapshot {
                snapshot_name: name,
                full_path: full.to_string_lossy().to_string(),
                size_bytes: size,
                created_at,
            })
            .collect())
    }

    /// 将指定环境切换回某个历史保底快照（使用持久化 `swap_snapshot` 事务防崩溃丢失，Bug 03 & 16）
    pub fn restore_profile_rollback_snapshot(
        &self,
        raw_uuid: &str,
        snapshot_name: &str,
    ) -> CoreResult<Value> {
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;
        self.ensure_storage_online()?;

        let uuid = validate_uuid(raw_uuid)?;
        let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
        })?;
        if row.lifecycle != ProfileLifecycle::Active || row.locked {
            return Err(CoreError::new(
                ErrorCode::ProfileLocked,
                "切换历史快照会替换浏览器数据，请先确认环境为活动状态并解除保护锁。",
            )
            .with_id(&uuid));
        }
        self.leases.ensure_profile_mutable(&self.db, &uuid, None)?;

        let profile_dir = self.storage.profile_dir(&uuid);
        let user_data_dir = self.storage.profile_user_data_dir(&uuid);
        let all_brave = enumerate_current_session_brave_processes()?;
        let (has_proc, denied) = self.has_any_process_using_profile(&all_brave, &user_data_dir);
        if has_proc || denied {
            return Err(CoreError::new(
                ErrorCode::ProfileBusy,
                "环境仍在运行或进程状态未知，请先关闭浏览器后再切换快照。",
            )
            .with_id(&uuid));
        }

        let snapshot_name = snapshot_name.trim();
        self.quiesce_size_scan_for_mutation(&uuid);
        if let Some(op) = self.pending_data_replacement(&uuid)? {
            self.retry_data_replacement(&op, "swap_snapshot", snapshot_name)?;
        } else {
            if self.db.list_pending_operations_for_profile(&uuid)?.iter().any(|op| op.kind == "purge_snapshot" && op.target_path.as_deref() == Some(snapshot_name)) {
                return Err(CoreError::new(ErrorCode::ProfileBusy, "此快照正在清理。"));
            }
            resolve_validated_rollback_snapshot(&profile_dir, snapshot_name)?;
            let operation_id = Uuid::new_v4().to_string();
            let replacement = DataReplacement {
                input_name: snapshot_name.to_owned(),
                backup_name: format!(".user-data-rollback-{operation_id}"),
                had_current: crate::storage::directory_exists(&user_data_dir)?,
                request: snapshot_name.to_owned(),
                restored_files: 0,
            };
            self.record_data_replacement(&uuid, &operation_id, "swap_snapshot", &replacement)?;
            self.resume_data_replacement(&uuid, &operation_id, &replacement)?;
        }
        self.invalidate_size_cache(&uuid);
        let _ = self.db.record_activity(
            "gui",
            "restore_snapshot",
            Some(&uuid),
            Some(&row.name),
            true,
            &format!("已回退至恢复前快照 {snapshot_name}"),
        );
        Ok(json!({ "ok": true, "id": uuid, "snapshot_name": snapshot_name }))
    }

    /// 彻底清理指定环境的单个恢复前保底快照（严格校验防误删保护锁、租约与运行态，Bug 13）
    pub fn purge_profile_rollback_snapshot(
        &self,
        raw_uuid: &str,
        snapshot_name: &str,
        gui_confirmed: bool,
    ) -> CoreResult<SnapshotPurgeResult> {
        if !gui_confirmed {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "清理历史快照需要明确确认。",
            ));
        }
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;
        self.ensure_storage_online()?;
        let uuid = validate_uuid(raw_uuid)?;
        self.ensure_no_data_replacement(&uuid)?;
        let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
        })?;
        if !matches!(row.lifecycle, ProfileLifecycle::Active | ProfileLifecycle::Error) {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                format!("仅允许清理活动或故障环境的历史快照（当前状态：{}）。", row.lifecycle.as_str()),
            )
            .with_id(&uuid));
        }
        if row.locked {
            return Err(CoreError::new(
                ErrorCode::ProfileLocked,
                format!("环境「{}」已开启防误删保护锁，禁止永久删除其历史恢复快照，请先解锁。", row.name),
            )
            .with_id(&uuid));
        }
        self.leases.ensure_profile_mutable(&self.db, &uuid, None)?;

        let profile_dir = self.storage.profile_dir(&uuid);
        let user_data_dir = self.storage.profile_user_data_dir(&uuid);
        let all_brave = enumerate_current_session_brave_processes()?;
        let (has_proc, denied) = self.has_any_process_using_profile(&all_brave, &user_data_dir);
        if has_proc || denied {
            return Err(CoreError::new(
                ErrorCode::ProfileBusy,
                "环境仍在运行或进程状态未知，请先关闭浏览器后再清理历史快照。",
            )
            .with_id(&uuid));
        }
        self.quiesce_size_scan_for_mutation(&uuid);
        let snapshot_name = snapshot_name.trim();
        let pending = self.db.list_pending_operations_for_profile(&uuid)?;
        let op = if let Some(op) = pending.iter().find(|op| op.kind == "purge_snapshot" && op.target_path.as_deref() == Some(snapshot_name)) {
            op.clone()
        } else {
            resolve_validated_rollback_snapshot(&profile_dir, snapshot_name)?;
            self.begin_purge(&uuid, "purge_snapshot", snapshot_name)?
        };
        let freed_bytes = self.resume_purge(&op)?;
        self.invalidate_size_cache(&uuid);
        Ok(SnapshotPurgeResult {
            ok: true,
            id: uuid,
            snapshot_name: snapshot_name.to_string(),
            freed_bytes,
        })
    }

    /// 列出最近 GUI / CLI 活动记录
    pub fn list_activity_logs(&self, limit: usize) -> CoreResult<Vec<ActivityLogEntry>> {
        self.db.list_activity_logs(limit)
    }

    /// 清空活动记录
    pub fn clear_activity_logs(&self) -> CoreResult<()> {
        self.db.clear_activity_logs()
    }

    /// 设置开机静默自启动（驻留托盘）
    pub fn set_auto_start(&self, enabled: bool) -> CoreResult<bool> {
        set_auto_start_enabled(enabled)
    }

    /// 启动或复用指定环境（GUI 默认入口）
    pub fn open_profile(&self, raw_uuid: &str) -> CoreResult<OpenResult> {
        self.open_profile_with_options(raw_uuid, false, "gui")
    }

    /// 按名称或账号标签（如 `抖音-01`）在单次 `op_lock` 串行事务内完成精确反查与打开，消除 TOCTOU 竞态
    pub fn open_profile_by_name(
        &self,
        exact_name: &str,
        switch_if_busy: bool,
        source: &str,
    ) -> CoreResult<OpenResult> {
        self.open_profile_by_name_guarded(exact_name, switch_if_busy, None, None, None, source)
    }

    pub fn open_profile_by_name_guarded(
        &self,
        exact_name: &str,
        switch_if_busy: bool,
        expected_running_id: Option<&str>,
        expected_running_generation_id: Option<&str>,
        lease_id: Option<&str>,
        source: &str,
    ) -> CoreResult<OpenResult> {
        let _tr = self.runtime_monitor.enter_transition();
        let res = (|| -> CoreResult<OpenResult> {
            let _guard = self.op_lock.lock().map_err(|_| {
                CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
            })?;
            let (row, _) = self.resolve_profile_row_by_name(exact_name)?;
            let result = self.open_profile_unlocked(
                &row.id,
                switch_if_busy,
                expected_running_id,
                expected_running_generation_id,
                lease_id,
                source,
            );
            if result.is_ok() {
                self.record_open_activity(source, exact_name, true, &result);
            }
            result
        })();
        drop(_tr);
        if let Ok(ref opened) = res {
            self.runtime_monitor.invalidate_cdp_cache(&opened.id);
        }
        let _ = self.runtime_monitor.refresh_now();
        if res.is_err() {
            self.record_open_activity(source, exact_name, true, &res);
        }
        res
    }

    fn record_open_activity(
        &self,
        source: &str,
        target: &str,
        by_name: bool,
        res: &CoreResult<OpenResult>,
    ) {
        match res {
            Ok(ok) => {
                let action_text = match ok.action {
                    OpenAction::Started => "冷启动成功",
                    OpenAction::Reused => "复用前置窗口",
                    OpenAction::ReopenedWindow => "从后台重新唤起窗口",
                };
                let mut detail = format!("{action_text}（CDP {}）", ok.cdp_url);
                if by_name {
                    detail = format!("通过「{}」打开 · {detail}", target.trim());
                }
                let _ = self.db.record_activity(
                    source,
                    "open",
                    Some(&ok.id),
                    Some(&ok.name),
                    true,
                    &detail,
                );
            }
            Err(err) => {
                let _ = self.db.record_activity(
                    source,
                    "open",
                    err.id.as_deref().or(Some(target)),
                    None,
                    false,
                    &err.message,
                );
            }
        }
    }

    /// 请求指定 Brave 主进程退出，并确认该环境已完全停止。
    fn graceful_close_unlocked(
        &self,
        uuid: &str,
        row_name: &str,
        proc: &BraveProcessInfo,
    ) -> CoreResult<()> {
        let dir = self.storage.profile_user_data_dir(uuid);
        let main = BraveExitHandle::open(proc).map_err(|e| e.with_id(uuid))?;
        let deadline = Instant::now() + CLOSE_WAIT_TIMEOUT;
        let (exited, sent) = request_brave_exit(
            proc.cdp_port,
            |port| {
                let budget = deadline.saturating_duration_since(Instant::now()).min(CLOSE_METHOD_GRACE);
                let result = send_cdp_browser_close(port, proc.pid, budget, || main.exited().ok() == Some(false));
                tracing::debug!(profile_id = uuid, pid = proc.pid, delivered = result.is_ok(), reason = result.err(), "Brave CDP exit request");
                result.is_ok()
            },
            || {
                let sent = main.exited().ok() == Some(false) && send_graceful_close_to_pid(proc.pid) > 0;
                tracing::debug!(profile_id = uuid, pid = proc.pid, delivered = sent, "Brave WM_CLOSE fallback");
                sent
            },
            |wait| main.wait_for_exit(wait.min(deadline.saturating_duration_since(Instant::now()))),
        )?;
        if !exited {
            let reason = if sent { "process_still_running" } else { "no_request_delivered" };
            tracing::warn!(profile_id = uuid, pid = proc.pid, reason, "Brave exit verification failed");
            return Err(CoreError::new(
                ErrorCode::CloseTimeout,
                if sent {
                    format!("已发送退出请求，但「{row_name}」的 Brave 主进程仍在运行。请在 Brave 中确认退出。")
                } else {
                    format!("无法向「{row_name}」发送退出请求，请通过 Brave 菜单退出后重试。")
                },
            ).with_id(uuid).with_details(json!({"reason": reason})));
        }

        loop {
            let processes = enumerate_current_session_brave_processes()?;
            let foreign_occupant = processes.iter().any(|other| {
                other.session_id != proc.session_id && process_uses_profile_dir(other, &dir)
            });
            if foreign_occupant {
                tracing::warn!(profile_id = uuid, reason = "foreign_session_occupant", "无法确认 Brave 环境目录已释放");
                return Err(CoreError::new(ErrorCode::StateUnknown, "Brave 主进程已退出，但其他 Windows 会话仍占用环境目录。")
                    .with_id(uuid).with_details(json!({"reason": "foreign_session_occupant"})));
            }
            let (running, unknown) = self.has_any_process_using_profile(&processes, &dir);
            if !running && !unknown {
                    if let Ok(raw) = fs::read_to_string(to_extended_path(&dir.join("Default").join("Preferences"))) {
                        if serde_json::from_str::<Value>(&raw).is_ok_and(|prefs| prefs["profile"]["exit_type"] == "Crashed") {
                            tracing::warn!(profile_id = uuid, "Brave 已退出，但未记录正常退出状态");
                        }
                    }
                self.record_profile_stopped(uuid, proc.cdp_port)?;
                return Ok(());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let reason = if running { "directory_still_occupied" } else { "directory_occupancy_unknown" };
                tracing::warn!(profile_id = uuid, reason, "无法确认 Brave 环境目录已释放");
                return Err(CoreError::new(
                    if running { ErrorCode::CloseTimeout } else { ErrorCode::StateUnknown },
                    format!("Brave 主进程已退出，但无法确认「{row_name}」的环境目录已释放。"),
                ).with_id(uuid).with_details(json!({"reason": reason})));
            }
            thread::sleep(remaining.min(Duration::from_millis(250)));
        }
    }

    /// 进程已确认退出后，回置会话记录并释放端口、失效 CDP 缓存、异步重算体积
    fn record_profile_stopped(&self, uuid: &str, cdp_port: Option<u16>) -> CoreResult<()> {
        let saved = self.db.upsert_session(&SessionRow {
            profile_id: uuid.to_string(),
            generation_id: Uuid::new_v4().hyphenated().to_string(),
            pid: None,
            process_created_at: None,
            executable_path: None,
            windows_session_id: current_windows_session_id().ok(),
            cdp_port: None,
            last_known_state: ProfileStatus::Stopped,
            updated_at: chrono::Utc::now().to_rfc3339(),
        });
        if let Some(port) = cdp_port {
            self.cdp_ports.record_closed(port);
        }
        self.runtime_monitor.invalidate_cdp_cache(uuid);
        self.invalidate_size_cache(uuid);
        saved
    }

    /// 启动或复用指定环境，支持显式替换其他环境，同时记录活动日志
    pub fn open_profile_with_options(
        &self,
        raw_uuid: &str,
        switch_if_busy: bool,
        source: &str,
    ) -> CoreResult<OpenResult> {
        self.open_profile_guarded(raw_uuid, switch_if_busy, None, None, None, source)
    }

    /// 带切号期望对象与运行代次校验（`expected_running_id` / `expected_running_generation_id`）及 AI 租约校验的安全打开入口
    pub fn open_profile_guarded(
        &self,
        raw_uuid: &str,
        switch_if_busy: bool,
        expected_running_id: Option<&str>,
        expected_running_generation_id: Option<&str>,
        lease_id: Option<&str>,
        source: &str,
    ) -> CoreResult<OpenResult> {
        let _tr = self.runtime_monitor.enter_transition();
        let res = (|| -> CoreResult<OpenResult> {
            let _guard = self.op_lock.lock().map_err(|_| {
                CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
            })?;
            let result = self.open_profile_unlocked(
                raw_uuid,
                switch_if_busy,
                expected_running_id,
                expected_running_generation_id,
                lease_id,
                source,
            );
            if result.is_ok() {
                self.record_open_activity(source, raw_uuid, false, &result);
            }
            result
        })();
        drop(_tr);
        if let Ok(ref opened) = res {
            self.runtime_monitor.invalidate_cdp_cache(&opened.id);
        }
        // 释放 op_lock 后主动同步刷新 RuntimeMonitor 快照，确保后续查询立即看到最新态
        let _ = self.runtime_monitor.refresh_now();
        if res.is_err() {
            self.record_open_activity(source, raw_uuid, false, &res);
        }
        res
    }

    fn open_profile_unlocked(
        &self,
        raw_uuid: &str,
        switch_if_busy: bool,
        expected_running_id: Option<&str>,
        expected_running_generation_id: Option<&str>,
        lease_id: Option<&str>,
        source: &str,
    ) -> CoreResult<OpenResult> {
        let uuid = validate_uuid(raw_uuid)?;
        self.ensure_no_data_replacement(&uuid)?;
        let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(
                ErrorCode::ProfileNotFound,
                "指定 UUID 对应的活动环境不存在。",
            )
            .with_id(&uuid)
        })?;
        if row.lifecycle != ProfileLifecycle::Active {
            return Err(CoreError::new(
                ErrorCode::ProfileNotFound,
                format!("环境当前状态不可启动（{}）。", row.lifecycle.as_str()),
            )
            .with_id(&uuid));
        }

        // Bug 01：启动或切号前实时复核存储根在线
        self.ensure_storage_online()?;
        let mut lease_guard = self.leases.guard_runtime(&self.db)?;
        lease_guard.authorize(&uuid, lease_id)?;

        let user_data_dir = self.storage.profile_user_data_dir(&uuid);
        let downloads_dir = self.storage.profile_downloads_dir(&uuid);
        check_no_reparse_points_in_ancestors(&user_data_dir)?;
        if !user_data_dir.is_dir() || !user_data_dir.join("Default").join("Preferences").is_file() {
            return Err(CoreError::new(ErrorCode::StorageUnavailable, "环境数据缺失，请重新定位原数据目录或恢复备份。").with_id(&uuid));
        }

        let (all_brave, snap) = self.collect_open_runtime(&row)?;
        self.cdp_ports.observe(all_brave.iter().filter(|proc| !proc.is_child_type).filter_map(|proc| {
            Some((proc.cdp_port?, (proc.pid, proc.creation_filetime?)))
        }));

        // 显式切号（switch_if_busy）：无论目标是否已运行，都必须在 op_lock 内先核验并关闭来源，
        // 绝不能因为目标已 Running/Background 而静默跳过来源（expected_running_id / generation 不得被忽略）。
        let switch_source = if switch_if_busy {
            self.find_switch_source(&uuid, &all_brave, expected_running_id, expected_running_generation_id, &lease_guard)?
        } else {
            None
        };

        // 目标环境已运行：先核验租约运行代次，再前置窗口并核验受控本地 CDP，不弹新标签页
        if snap.status == ProfileStatus::Running {
            let proc = snap.main_proc.as_ref().ok_or_else(|| {
                CoreError::new(ErrorCode::StateUnknown, "无法定位目标主进程。").with_id(&uuid)
            })?;
            let actual_gen = self.verified_running_generation(&uuid, proc)?;
            lease_guard.verify_generation(&uuid, lease_id, Some(&actual_gen))?;
            let target = BraveExitHandle::open(proc).map_err(|e| e.with_id(&uuid))?;
            let port = proc.cdp_port.ok_or_else(|| {
                CoreError::new(
                    ErrorCode::CdpNotReady,
                    "该环境正在运行，但启动时未开启受控本地 CDP 端口。请先关闭它，再通过 BrowserNest 重新打开。",
                )
                .with_id(&uuid)
            })?;
            self.ensure_brave_alive(&target, &uuid)?;
            let mut ws_endpoint = self.probe_open_endpoint(proc, port, &uuid)?;
            self.ensure_brave_alive(&target, &uuid)?;
            let closed_source = self.close_switch_source(switch_source, &row.name, source)?;
            return (|| {
            self.ensure_brave_alive(&target, &uuid)?;
            if closed_source.is_some() {
                ws_endpoint = self.probe_open_endpoint(proc, port, &uuid)?;
                self.ensure_brave_alive(&target, &uuid)?;
            }
            let windows = find_visible_top_level_windows(proc.pid);
            let foreground = windows.first().map(|&h| activate_window(h)).unwrap_or(false);
            self.db.touch_last_opened(&uuid)?;
            self.save_verified_session(&uuid, proc, port, ProfileStatus::Running, &actual_gen)?;
            lease_guard.bind_generation(&uuid, &actual_gen)?;

            Ok(OpenResult {
                ok: true,
                id: uuid,
                name: row.name,
                status: ProfileStatus::Running,
                action: OpenAction::Reused,
                window_visible: !windows.is_empty(),
                foreground,
                cdp_host: CDP_LOOPBACK_HOST.to_string(),
                cdp_port: port,
                cdp_url: build_cdp_url(port),
                ws_endpoint,
                generation_id: Some(actual_gen),
            })
            })().map_err(|error| Self::closed_source_error(error, closed_source));
        }

        // 3. 目标环境仅后台运行：先核验租约运行代次，再用同一目录唤起窗口
        if snap.status == ProfileStatus::Background {
            let existing_proc = snap.main_proc.as_ref().ok_or_else(|| {
                CoreError::new(ErrorCode::StateUnknown, "无法核验后台主进程。").with_id(&uuid)
            })?;
            let actual_gen = self.verified_running_generation(&uuid, existing_proc)?;
            lease_guard.verify_generation(&uuid, lease_id, Some(&actual_gen))?;
            let port = existing_proc.cdp_port.ok_or_else(|| {
                CoreError::new(
                    ErrorCode::CdpNotReady,
                    "该环境处于后台残留且未开启受控 CDP，请先关闭后台进程再重新打开。",
                )
                .with_id(&uuid)
            })?;

            let target = BraveExitHandle::open(existing_proc).map_err(|e| e.with_id(&uuid))?;
            let brave = self.require_brave_exe()?;
            self.ensure_brave_alive(&target, &uuid)?;
            let closed_source = self.close_switch_source(switch_source, &row.name, source)?;
            return (|| {
            self.ensure_brave_alive(&target, &uuid)?;
            let ud_arg = format!("--user-data-dir={}", user_data_dir.to_string_lossy());
            spawn_detached_no_inherit(Path::new(&brave), &[ud_arg, "--new-window".to_string()])
                .map_err(|e| e.with_id(&uuid))?;

            let deadline = Instant::now() + LAUNCH_WAIT_TIMEOUT;
            loop {
                self.ensure_brave_alive(&target, &uuid)?;
                let windows = find_visible_top_level_windows(existing_proc.pid);
                if !windows.is_empty() {
                    if let Some(ver) = probe_verified_cdp_version(port, existing_proc.pid, Duration::from_millis(500)) {
                        if let Some(ws) = ver.web_socket_debugger_url {
                            self.ensure_brave_alive(&target, &uuid)?;
                            let foreground = activate_window(windows[0]);
                            self.db.touch_last_opened(&uuid)?;
                            self.save_verified_session(
                                &uuid,
                                existing_proc,
                                port,
                                ProfileStatus::Running,
                                &actual_gen,
                            )?;
                            lease_guard.bind_generation(&uuid, &actual_gen)?;
                            return Ok(OpenResult {
                                ok: true,
                                id: uuid,
                                name: row.name,
                                status: ProfileStatus::Running,
                                action: OpenAction::ReopenedWindow,
                                window_visible: true,
                                foreground,
                                cdp_host: CDP_LOOPBACK_HOST.to_string(),
                                cdp_port: port,
                                cdp_url: build_cdp_url(port),
                                ws_endpoint: ws,
                                generation_id: Some(actual_gen),
                            });
                        }
                    }
                }
                if Instant::now() >= deadline {
                    return Err(CoreError::new(
                        ErrorCode::WindowNotReady,
                        "已向后台 Brave 请求打开窗口，但在等待时间内未检测到可见窗口。",
                    )
                    .with_id(&uuid));
                }
                thread::sleep(Duration::from_millis(250));
            }
            })().map_err(|error| Self::closed_source_error(error, closed_source));
        }

        if snap.status == ProfileStatus::Unknown {
            return Err(CoreError::new(
                ErrorCode::StateUnknown,
                "无法安全确认该环境的进程归属，已拒绝启动。",
            )
            .with_id(&uuid));
        }

        let (in_use, _) = self.has_any_process_using_profile(&all_brave, &user_data_dir);
        if in_use {
            return Err(CoreError::new(ErrorCode::StateUnknown, "环境仍有 Brave 子进程，请等待其退出后再打开。")
                .with_id(&uuid));
        }
        let gen_id = Uuid::new_v4().hyphenated().to_string();
        lease_guard.verify_generation(&uuid, lease_id, Some(&gen_id))?;
        let configured_port = self.db.get_cdp_port()?;
        let occupied: Vec<u16> = all_brave.iter().filter_map(|proc| proc.cdp_port).collect();
        let mut reservation = self
            .cdp_ports
            .reserve(configured_port, &occupied, is_local_port_in_use)
            .ok_or_else(|| {
                let end = configured_port.saturating_add(CDP_PORT_OFFSETS);
                CoreError::new(
                    ErrorCode::CdpPortInUse,
                    format!("CDP 端口 {configured_port}–{end} 暂无可用端口。请等待端口释放或在设置中调整起始端口。"),
                )
                .with_id(&uuid)
            })?;

        let brave_exe = self.require_brave_exe()?;
        lease_guard.ensure_valid(&uuid, lease_id)?;
        lease_guard.verify_generation(&uuid, lease_id, Some(&gen_id))?;
        // Active profiles must never silently become a fresh empty browser.
        fs::create_dir_all(to_extended_path(&downloads_dir))?;
        // 冷启动前同步下载路径以及运行期间曾修改的显示名/主题色到 Preferences（Bug 08 & 12）
        let _ = sync_profile_downloads_directory(&user_data_dir, &downloads_dir);
        let _ = update_stopped_profile_preferences(
            &user_data_dir,
            &row.name,
            row.theme_color.as_deref(),
        );

        let closed_source = self.close_switch_source(switch_source, &row.name, source)?;
        self.launch_profile_and_wait(row, &user_data_dir, &brave_exe, &gen_id, &mut reservation, &mut lease_guard)
            .map_err(|error| Self::closed_source_error(error, closed_source))
    }

    /// 受管进程的身份判定策略：官方 brave.exe 路径 + 当前 Windows 会话
    fn process_identity(&self) -> ProcessIdentity {
        let executable = self
            .get_brave_installation()
            .ok()
            .and_then(|installation| installation.path)
            .map(std::path::PathBuf::from);
        ProcessIdentity::verified(executable).unwrap_or(ProcessIdentity::Unverified)
    }

    /// 在 op_lock 内关闭已核验的切号来源并记录活动日志；返回来源 ID 供后续失败归因。
    fn close_switch_source(
        &self,
        candidate: Option<(ProfileRow, BraveProcessInfo)>,
        target_name: &str,
        source: &str,
    ) -> CoreResult<Option<String>> {
        let Some((source_row, proc)) = candidate else {
            return Ok(None);
        };
        let result = self.graceful_close_unlocked(&source_row.id, &source_row.name, &proc);
        let message = match &result {
            Ok(()) => format!("切换到「{target_name}」时优雅关闭"),
            Err(error) => error.message.clone(),
        };
        let _ = self.db.record_activity(
            source,
            "close",
            Some(&source_row.id),
            Some(&source_row.name),
            result.is_ok(),
            &message,
        );
        result?;
        Ok(Some(source_row.id))
    }

    /// 来源已关闭后目标失败：调用方必须知道来源已不在运行，绝不能静默吞掉这一事实。
    fn closed_source_error(mut error: CoreError, closed_source: Option<String>) -> CoreError {
        if let Some(id) = closed_source {
            error.message = format!("来源环境已关闭，目标环境操作失败。{}", error.message);
            error.details = Some(json!({ "closed_source_id": id, "cause": error.details }));
        }
        error
    }

    /// 核验目标主进程在切号 / 复用期间仍然存活（句柄绑定 PID + 启动时间，不受 PID 复用影响）
    fn ensure_brave_alive(&self, handle: &BraveExitHandle, uuid: &str) -> CoreResult<()> {
        if handle.exited()? {
            return Err(CoreError::new(ErrorCode::StateUnknown, "核验期间 Brave 主进程已退出，请重试。").with_id(uuid));
        }
        Ok(())
    }

    /// 重新探测已运行目标的本地 CDP 端点（关闭来源等耗时操作之后绝不复用旧地址）
    fn probe_open_endpoint(&self, proc: &BraveProcessInfo, port: u16, uuid: &str) -> CoreResult<String> {
        probe_verified_cdp_version(port, proc.pid, Duration::from_secs(2))
            .and_then(|ver| ver.web_socket_debugger_url)
            .ok_or_else(|| {
                CoreError::new(
                    ErrorCode::CdpNotReady,
                    format!("无法连接到该环境的本地 CDP 端点 127.0.0.1:{port}，请关闭浏览器后重试。"),
                )
                .with_id(uuid)
            })
    }

    fn collect_open_runtime(&self, row: &ProfileRow) -> CoreResult<(Vec<BraveProcessInfo>, LocalRuntimeCheck)> {
        let deadline = Instant::now() + Duration::from_millis(800);
        loop {
            let processes = enumerate_current_session_brave_processes()?;
            let check = self.inspect_profile_runtime(row, &processes);
            // A short-lived sandbox process can be observed before its command line is readable.
            if check.status != ProfileStatus::Unknown
                || !has_unidentified_brave(&processes, &self.verified_mains(&processes))
                || Instant::now() >= deadline
            {
                return Ok((processes, check));
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// 在操作锁内选择唯一切换来源并核验来源租约。
    fn find_switch_source(
        &self,
        target_id: &str,
        all_brave: &[BraveProcessInfo],
        expected_id: Option<&str>,
        expected_generation: Option<&str>,
        lease_guard: &RuntimeLeaseGuard<'_>,
    ) -> CoreResult<Option<(ProfileRow, BraveProcessInfo)>> {
        let expected_id = expected_id.map(validate_uuid).transpose()?;
        let identity = self.process_identity();
        let mut candidates = Vec::new();
        for profile in self.db.list_active_profiles()? {
            if profile.id == target_id || expected_id.as_ref().is_some_and(|id| *id != profile.id) {
                continue;
            }
            let data_dir = self.storage.profile_user_data_dir(&profile.id);
            let mut occupants = all_brave.iter().filter(|proc| process_uses_profile_dir(proc, &data_dir)).peekable();
            let may_be_running = occupants.peek().is_some();
            if let Some(proc) = unique_profile_main(occupants, &data_dir, &identity) {
                candidates.push((profile, proc.clone()));
            } else if may_be_running {
                // 该目录仍有占用者但无法核验唯一主进程：来源身份不明确。
                return Err(CoreError::new(
                    ErrorCode::AnotherProfileRunning,
                    "切换来源的环境仍有无法核验身份的 Brave 进程，请先关闭该环境。",
                )
                .with_id(&profile.id)
                .with_details(json!({"reason": "source_identity_unknown"})));
            }
        }
        if candidates.len() > 1 {
            let ids: Vec<_> = candidates.iter().map(|(row, _)| &row.id).take(100).collect();
            return Err(CoreError::new(ErrorCode::AnotherProfileRunning, "存在多个运行环境，请使用 --from-id 指定切换来源。")
                .with_id(target_id)
                .with_details(json!({"candidate_ids": ids, "candidate_count": candidates.len()})));
        }
        let candidate = candidates.pop();
        if let Some((ref profile, ref proc)) = candidate {
            let generation = self.verified_running_generation(&profile.id, proc)?;
            if expected_generation.is_some_and(|expected| generation != expected) {
                return Err(CoreError::new(ErrorCode::AnotherProfileRunning, "切换来源的运行代次已改变，请重新确认。")
                    .with_id(target_id)
                    .with_details(json!({"stale_confirmation": true, "running_id": profile.id, "running_generation_id": generation})));
            }
            lease_guard.authorize(&profile.id, None)?;
        } else if expected_id.is_some() || expected_generation.is_some() {
            return Err(CoreError::new(ErrorCode::AnotherProfileRunning, "指定的切换来源已停止或不存在。")
                .with_id(target_id)
                .with_details(json!({"stale_confirmation": true})));
        }
        Ok(candidate)
    }

    fn launch_profile_and_wait(
        &self,
        row: ProfileRow,
        user_data_dir: &Path,
        brave_exe: &str,
        gen_id: &str,
        reservation: &mut CdpPortReservation<'_>,
        lease_guard: &mut RuntimeLeaseGuard<'_>,
    ) -> CoreResult<OpenResult> {
        let uuid = row.id.clone();
        let active_cdp_port = reservation.port();
        let now = chrono::Utc::now().to_rfc3339();
        let win_sid = Some(current_windows_session_id()?);
        self.db.upsert_session(&SessionRow {
            profile_id: uuid.clone(),
            generation_id: gen_id.to_string(),
            pid: None,
            process_created_at: None,
            executable_path: Some(brave_exe.to_string()),
            windows_session_id: win_sid,
            cdp_port: Some(active_cdp_port),
            last_known_state: ProfileStatus::Starting,
            updated_at: now,
        })?;

        let ud_arg = format!("--user-data-dir={}", user_data_dir.to_string_lossy());
        // 以 bInheritHandles=FALSE + DETACHED_PROCESS 启动，彻底杜绝管道句柄继承与输出污染
        let launched_pid = match spawn_detached_no_inherit(
            Path::new(brave_exe),
            &[
                ud_arg,
                format!("--remote-debugging-address={CDP_LOOPBACK_HOST}"),
                format!("--remote-debugging-port={active_cdp_port}"),
                "--new-window".to_string(),
            ],
        ) {
            Ok(pid) => pid,
            Err(e) => {
                // Bug 06：启动失败清理残留的 starting 会话记录，回置为 stopped
            let _ = self.db.upsert_session(&SessionRow {
                profile_id: uuid.clone(),
                generation_id: gen_id.to_string(),
                pid: None,
                process_created_at: None,
                executable_path: None,
                windows_session_id: win_sid,
                cdp_port: None,
                last_known_state: ProfileStatus::Stopped,
                updated_at: chrono::Utc::now().to_rfc3339(),
            });
                return Err(e.with_id(&uuid));
            }
        };

        reservation.mark_launched();

        // 5. 有界等待（20 秒）：同时核验主进程、顶层可见窗口与本地 CDP /json/version 就绪
        let deadline = Instant::now() + LAUNCH_WAIT_TIMEOUT;
        let mut last_seen_proc: Option<BraveProcessInfo> = None;
        let mut last_seen_window = false;
        let mut last_mismatched_proc: Option<BraveProcessInfo> = None;

        let reset_starting_session = |gen: &str| {
            let _ = self.db.upsert_session(&SessionRow {
                profile_id: uuid.clone(),
                generation_id: gen.to_string(),
                pid: None,
                process_created_at: None,
                executable_path: None,
                windows_session_id: win_sid,
                cdp_port: None,
                last_known_state: ProfileStatus::Stopped,
                updated_at: chrono::Utc::now().to_rfc3339(),
            });
        };

        loop {
            let cur_brave = match enumerate_current_session_brave_processes() {
                Ok(v) => v,
                Err(e) => {
                    reset_starting_session(gen_id);
                    return Err(e);
                }
            };
            let (matched, _) = find_main_processes_for_profile(&cur_brave, user_data_dir);
            if matched.len() > 1 {
                reset_starting_session(gen_id);
                return Err(CoreError::new(ErrorCode::StateUnknown, "多个 Brave 主进程匹配同一环境，拒绝返回 CDP。").with_id(&uuid));
            }
            if let Some(candidate) = matched.into_iter().next() {
                if candidate.pid == launched_pid
                    && candidate.cdp_port == Some(active_cdp_port)
                    && is_verified_brave_main(&candidate, &self.process_identity())
                {
                    let proc = candidate;
                    let handle = BraveExitHandle::open(&proc).map_err(|e| e.with_id(&uuid))?;
                    let windows = find_visible_top_level_windows(proc.pid);
                    last_seen_window = !windows.is_empty();
                    last_seen_proc = Some(proc.clone());

                    if !windows.is_empty() {
                        if let Some(ver) =
                            probe_verified_cdp_version(active_cdp_port, proc.pid, Duration::from_millis(500))
                        {
                            if let Some(ws) = ver.web_socket_debugger_url {
                                if handle.exited()? {
                                    continue;
                                }
                                let foreground = activate_window(windows[0]);
                                self.db.touch_last_opened(&uuid)?;
                                self.save_verified_session(
                                    &uuid,
                                    &proc,
                                    active_cdp_port,
                                    ProfileStatus::Running,
                                    gen_id,
                                )?;
                                lease_guard.bind_generation(&uuid, gen_id)?;
                                return Ok(OpenResult {
                                    ok: true,
                                    id: uuid,
                                    name: row.name,
                                    status: ProfileStatus::Running,
                                    action: OpenAction::Started,
                                    window_visible: true,
                                    foreground,
                                    cdp_host: CDP_LOOPBACK_HOST.to_string(),
                                    cdp_port: active_cdp_port,
                                    cdp_url: build_cdp_url(active_cdp_port),
                                    ws_endpoint: ws,
                                    generation_id: Some(gen_id.to_string()),
                                });
                            }
                        }
                    }
                } else {
                    last_mismatched_proc = Some(candidate);
                }
            }

            if Instant::now() >= deadline {
                if let Some(proc) = last_seen_proc.filter(|proc| {
                    BraveExitHandle::open(proc).is_ok_and(|handle| handle.exited().ok() == Some(false))
                }) {
                    if !last_seen_window {
                        let _ = self.save_verified_session(
                            &uuid,
                            &proc,
                            active_cdp_port,
                            ProfileStatus::Background,
                            gen_id,
                        );
                        return Err(CoreError::new(
                            ErrorCode::WindowNotReady,
                            "Brave 主进程已启动，但在超时时间内未检测到可见窗口（当前为 background 状态）。",
                        )
                        .with_id(&uuid));
                    } else {
                        let _ = self.save_verified_session(
                            &uuid,
                            &proc,
                            active_cdp_port,
                            ProfileStatus::Running,
                            gen_id,
                        );
                        return Err(CoreError::new(
                            ErrorCode::CdpNotReady,
                            format!(
                                "Brave 窗口已打开，但本地受控 CDP 端点 127.0.0.1:{active_cdp_port} 在超时内未就绪。"
                            ),
                        )
                        .with_id(&uuid));
                    }
                }
                // 未检测到主进程超时退出前，将残留的 starting 会话记录清理回置为 stopped
                reset_starting_session(gen_id);
                if let Some(mismatched) = last_mismatched_proc {
                    tracing::warn!(
                        profile_id = %uuid,
                        pid = mismatched.pid,
                        actual_port = ?mismatched.cdp_port,
                        expected_port = active_cdp_port,
                        "检测到归属该环境的 Brave 主进程，但可执行文件路径或 CDP 端口与本次启动请求不匹配"
                    );
                    return Err(CoreError::new(
                        ErrorCode::LaunchTimeout,
                        format!(
                            "启动 Brave 超时：检测到归属该环境的主进程（PID {}），但其程序路径或 CDP 端口与本次启动参数不匹配。",
                            mismatched.pid
                        ),
                    )
                    .with_id(&uuid));
                }
                return Err(CoreError::new(
                    ErrorCode::LaunchTimeout,
                    "启动 Brave 超时（20 秒内未检测到归属该环境的主进程）。",
                )
                .with_id(&uuid));
            }
            thread::sleep(Duration::from_millis(250));
        }
    }

    /// 请求已核验的 Brave 环境正常退出并等待进程结束。
    pub fn close_profile(&self, raw_uuid: &str) -> CoreResult<CloseResult> {
        self.close_profile_with_source(raw_uuid, "gui")
    }

    pub fn close_profile_with_source(&self, raw_uuid: &str, source: &str) -> CoreResult<CloseResult> {
        self.close_profile_guarded(raw_uuid, None, source)
    }

    pub fn close_profile_guarded(
        &self,
        raw_uuid: &str,
        lease_id: Option<&str>,
        source: &str,
    ) -> CoreResult<CloseResult> {
        let _tr = self.runtime_monitor.enter_transition();
        let res = (|| -> CoreResult<CloseResult> {
            let _guard = self.op_lock.lock().map_err(|_| {
                CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
            })?;
            self.close_profile_unlocked(raw_uuid, lease_id, source)
        })();
        drop(_tr);
        let _ = self.runtime_monitor.refresh_now();
        res
    }

    fn close_profile_unlocked(
        &self,
        raw_uuid: &str,
        lease_id: Option<&str>,
        source: &str,
    ) -> CoreResult<CloseResult> {
        let uuid = validate_uuid(raw_uuid)?;
        let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
        })?;
        let lease_guard = self.leases.guard_runtime(&self.db)?;
        lease_guard.authorize(&uuid, lease_id)?;

        let all_brave = enumerate_current_session_brave_processes()?;
        let snap = self.inspect_profile_runtime(&row, &all_brave);
        if snap.status == ProfileStatus::Stopped {
            return Ok(CloseResult {
                ok: true,
                id: uuid,
                name: row.name,
                status: ProfileStatus::Stopped,
                already_stopped: true,
            });
        }
        if snap.status == ProfileStatus::Unknown {
            return Err(CoreError::new(
                ErrorCode::StateUnknown,
                "无法安全核验该环境的进程归属，已拒绝执行关闭操作。",
            )
            .with_id(&uuid));
        }

        let proc = snap.main_proc.ok_or_else(|| {
            CoreError::new(ErrorCode::StateUnknown, "无法定位要关闭的 Brave 主进程。")
                .with_id(&uuid)
        })?;

        // A bound lease must match the live session generation before the browser is touched.
        lease_guard.ensure_valid(&uuid, lease_id)?;
        let generation = self.verified_running_generation(&uuid, &proc)?;
        lease_guard.verify_generation(&uuid, lease_id, Some(&generation))?;
        let res = self.graceful_close_unlocked(&uuid, &row.name, &proc);
        match res {
            Ok(()) => {
                let _ = self.db.record_activity(
                    source,
                    "close",
                    Some(&uuid),
                    Some(&row.name),
                    true,
                    "已确认 Brave 进程完全退出",
                );
                Ok(CloseResult {
                    ok: true,
                    id: uuid,
                    name: row.name,
                    status: ProfileStatus::Stopped,
                    already_stopped: false,
                })
            }
            Err(e) => {
                let _ = self.db.record_activity(
                    source,
                    "close",
                    Some(&uuid),
                    Some(&row.name),
                    false,
                    &e.message,
                );
                Err(e)
            }
        }
    }

    /// 在单次 `op_lock` 串行事务内按名称或账号标签精确反查并优雅关闭对应浏览器
    pub fn close_profile_by_name(&self, exact_name: &str, source: &str) -> CoreResult<CloseResult> {
        self.close_profile_by_name_guarded(exact_name, None, source)
    }

    pub fn close_profile_by_name_guarded(
        &self,
        exact_name: &str,
        lease_id: Option<&str>,
        source: &str,
    ) -> CoreResult<CloseResult> {
        let _tr = self.runtime_monitor.enter_transition();
        let res = (|| -> CoreResult<CloseResult> {
            let _guard = self.op_lock.lock().map_err(|_| {
                CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
            })?;
            let (row, _) = self.resolve_profile_row_by_name(exact_name)?;
            self.close_profile_unlocked(&row.id, lease_id, source)
        })();
        drop(_tr);
        let _ = self.runtime_monitor.refresh_now();
        res
    }

    /// 在单次 `op_lock` 串行事务内查询并优雅关闭当前正在运行的唯一受管环境（消除状态竞争）
    pub fn close_current_running_profile(&self, source: &str) -> CoreResult<CloseResult> {
        self.close_current_running_profile_guarded(None, source)
    }

    pub fn close_current_running_profile_guarded(
        &self,
        lease_id: Option<&str>,
        source: &str,
    ) -> CoreResult<CloseResult> {
        self.close_current_running_profile_pinned(lease_id, source, |_| Ok(()))
    }

    /// 同 [`Self::close_current_running_profile_guarded`]，但在 `op_lock` 内解析出唯一目标后立即调用 `on_target`，
    /// 供 IPC 层把目标固定到请求日志——重放同一 `request_id` 时绝不重新选择（可能已变化的）目标。
    fn close_current_running_profile_pinned(
        &self,
        lease_id: Option<&str>,
        source: &str,
        on_target: impl FnOnce(&str) -> CoreResult<()>,
    ) -> CoreResult<CloseResult> {
        let _tr = self.runtime_monitor.enter_transition();
        let res = (|| -> CoreResult<CloseResult> {
            let _guard = self.op_lock.lock().map_err(|_| {
                CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
            })?;
            let active_profiles = self.db.list_active_profiles()?;
            let all_brave = enumerate_current_session_brave_processes()?;
            let mut running = Vec::new();
            for p in active_profiles {
                let snap = self.inspect_profile_runtime(&p, &all_brave);
                if snap.status == ProfileStatus::Unknown {
                    return Err(CoreError::new(ErrorCode::StateUnknown, "当前运行环境无法确认，拒绝关闭。"));
                }
                if matches!(snap.status, ProfileStatus::Running | ProfileStatus::Background | ProfileStatus::Starting) {
                    running.push(p.id);
                }
            }
            if running.len() > 1 {
                running.sort_unstable();
                let count = running.len();
                running.truncate(100);
                return Err(CoreError::new(ErrorCode::AnotherProfileRunning, "发现多个运行环境，请使用 close --id 指定环境。")
                    .with_details(json!({"candidate_ids": running, "candidate_count": count})));
            }
            if let Some(id) = running.pop() {
                on_target(&id)?;
                self.close_profile_unlocked(&id, lease_id, source)
            } else {
                Ok(CloseResult {
                    ok: true,
                    id: String::new(),
                    name: String::new(),
                    status: ProfileStatus::Stopped,
                    already_stopped: true,
                })
            }
        })();
        drop(_tr);
        let _ = self.runtime_monitor.refresh_now();
        res
    }

    /// 检测本机 Brave 安装信息
    pub fn get_brave_installation(&self) -> CoreResult<BraveInstallation> {
        let saved = self.db.get_setting("brave_path")?;
        Ok(detect_brave(saved.as_deref()))
    }

    /// 手动设置并校验 Brave 可执行文件路径
    pub fn set_brave_installation(&self, raw_path: &str) -> CoreResult<BraveInstallation> {
        let trimmed = raw_path.trim();
        let path = Path::new(trimmed);
        let mut info = validate_brave_executable(path)?;
        self.db.set_setting("brave_path", trimmed)?;
        info.source = "saved".into();
        Ok(info)
    }

    /// 获取当前存储根信息、在线健康状态、CDP 端口、托盘最小化与开机自启设置（Bug 12）
    pub fn get_storage_info(&self) -> CoreResult<StorageInfo> {
        let storage_online = self.storage.verify_online().is_ok();
        let free_bytes = if storage_online {
            get_free_space_bytes(&self.storage.data_root).ok()
        } else {
            None
        };
        let cdp_port = self.db.get_cdp_port()?;
        let minimize_to_tray = self.db.get_minimize_to_tray()?;
        let auto_start = get_auto_start_enabled();
        Ok(StorageInfo {
            configured: true,
            storage_online,
            app_data_dir: self.storage.app_data_dir.to_string_lossy().to_string(),
            data_root: Some(self.storage.data_root.to_string_lossy().to_string()),
            trash_dir: Some(self.storage.trash_dir().to_string_lossy().to_string()),
            backups_dir: Some(self.storage.backups_dir().to_string_lossy().to_string()),
            free_bytes,
            installation_id: Some(self.storage.locator.installation_id.clone()),
            cdp_port,
            minimize_to_tray,
            auto_start,
        })
    }

    /// 保持旧命令的单结果结构。多候选时提示调用者选择目标。
    pub fn get_active_profile(&self) -> CoreResult<Value> {
        let snapshot = self.runtime_monitor.snapshot(DEFAULT_SNAPSHOT_MAX_AGE);
        let (mut items, total) = self.active_profile_page(&snapshot, 1, 1)?;
        if total > 1 {
            return Err(CoreError::new(
                ErrorCode::AnotherProfileRunning,
                "存在多个活动环境，请使用 active --all 或 status --id 查询。",
            ).with_details(json!({"active_count": total})));
        }
        Ok(json!({"ok": true, "active": items.pop()}))
    }

    pub fn get_active_profiles(&self, page: Option<usize>, limit: Option<usize>) -> CoreResult<Value> {
        let page = page.unwrap_or(1);
        let limit = limit.unwrap_or(50).min(500);
        if page == 0 || limit == 0 {
            return Err(CoreError::new(ErrorCode::InvalidArgument, "页码和每页数量必须大于 0。"));
        }
        let snapshot = self.runtime_monitor.snapshot(DEFAULT_SNAPSHOT_MAX_AGE);
        let (items, total) = self.active_profile_page(&snapshot, page, limit)?;
        let result = json!({
            "ok": true,
            "items": items,
            "total": total,
            "page": page,
            "limit": limit,
            "has_more": page.saturating_mul(limit) < total,
        });
        check_json_byte_limit(&result, MAX_FRAME_SIZE - 32 * 1024)?;
        Ok(result)
    }

    fn active_profile_page(
        &self,
        snapshot: &RuntimeSnapshotTable,
        page: usize,
        limit: usize,
    ) -> CoreResult<(Vec<CliProfileSummary>, usize)> {
        if let Some(ref err_msg) = snapshot.enumeration_failed {
            return Err(CoreError::new(ErrorCode::StateUnknown, err_msg.clone()));
        }
        if snapshot.any_access_denied || !snapshot.unknown_profile_ids.is_empty() {
            return Err(CoreError::new(ErrorCode::StateUnknown, "存在无法核验归属或进程冲突的 Brave 环境。"));
        }
        let mut result = self.db.query_profiles_page(&ProfilePageQuery {
            page: Some(page),
            limit: Some(limit),
            cursor: None,
            search: None,
            lifecycle: Some(ProfileLifecycle::Active),
            pinned: None,
            locked: None,
            ids_filter: Some(snapshot.active_profile_ids.clone()),
            sort: ProfileSortOrder::UuidAsc,
            include_total: true,
        })?;
        let mut items = Vec::with_capacity(result.items.len());
        for row in result.items {
            let snap = snapshot.by_profile.get(&row.id).ok_or_else(|| {
                CoreError::new(ErrorCode::StateUnknown, "活动环境运行态快照缺失。")
            })?;
            let accounts = result.accounts_by_profile.remove(&row.id).unwrap_or_default();
            items.push(CliProfileSummary {
                id: row.id,
                name: row.name,
                status: snap.status,
                accounts,
                matched_by: None,
                notes: row.notes,
                cdp_url: snap.cdp_url.clone(),
                ws_endpoint: snap.ws_endpoint.clone(),
                generation_id: snap.generation_id.clone(),
            });
        }
        Ok((items, result.total.unwrap_or(0)))
    }

    /// 系统健康诊断。多环境同时运行属于正常状态。
    pub fn run_doctor(&self) -> CoreResult<Value> {
        let storage = self.get_storage_info()?;
        let brave = self.get_brave_installation()?;
        let mut leases = self.leases.public_statuses(&self.db)?;
        let active_lease_count = leases.len();
        let lease = if active_lease_count == 1 { leases.pop() } else { None };
        let snapshot = self.runtime_monitor.snapshot(DEFAULT_SNAPSHOT_MAX_AGE);
        let (active_profile, active_count, active_error) = match self.active_profile_page(&snapshot, 1, 1) {
            Ok((mut items, total)) => (if total == 1 { items.pop() } else { None }, total, None),
            Err(e) => (None, 0, Some(e.message)),
        };
        let occupied: Vec<_> = snapshot.by_profile.values().filter_map(|snap| snap.cdp_port).collect();
        let next_free_cdp_port = self.cdp_ports.find(storage.cdp_port, &occupied, is_local_port_in_use);
        let healthy = storage.configured && storage.storage_online && brave.found && active_error.is_none();
        Ok(json!({
            "ok": true,
            "healthy": healthy,
            "storage": storage,
            "brave": brave,
            "active_profile": active_profile,
            "active_count": active_count,
            "active_query": "active --all",
            "active_error": active_error,
            "active_lease": lease,
            "active_lease_count": active_lease_count,
            "next_free_cdp_port": next_free_cdp_port,
        }))
    }

    /// 设置受控本地 CDP 端口
    pub fn set_cdp_port(&self, port: u16) -> CoreResult<u16> {
        let valid = validate_cdp_port(port)?;
        self.db.set_cdp_port(valid)?;
        Ok(valid)
    }

    /// 读取关闭主窗口最小化到托盘配置
    pub fn get_minimize_to_tray(&self) -> CoreResult<bool> {
        self.db.get_minimize_to_tray()
    }

    /// 设置关闭主窗口最小化到托盘配置
    pub fn set_minimize_to_tray(&self, enabled: bool) -> CoreResult<bool> {
        self.db.set_minimize_to_tray(enabled)?;
        Ok(enabled)
    }
}

impl Drop for CoreManager {
    fn drop(&mut self) {
        self.runtime_monitor.shutdown();
        self.disk_usage.shutdown();
    }
}

mod ipc_dispatch;

#[cfg(test)]
mod tests;
