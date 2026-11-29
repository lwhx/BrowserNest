//! 核心业务调度器：统一管理环境增删改查、单开互斥启动、受控 CDP 探活、优雅关闭、回收站与快捷方式。

use crate::brave::{
    detect_brave, seed_brave_preferences, sync_profile_downloads_directory,
    update_stopped_profile_preferences, validate_brave_executable,
};
use crate::cdp::{
    build_cdp_url, find_available_cdp_port, find_available_cdp_port_avoiding,
    probe_verified_cdp_version, send_cdp_browser_close,
};
use crate::db::{Database, ProfilePageQuery, ProfileRow, ProfileSortOrder, SessionRow};
use crate::error::{CoreError, CoreResult};
use crate::ipc_registry::{BeginDecision, IpcRequestRegistry};
use crate::lease::TaskLeaseManager;
use crate::process::{
    activate_window, current_windows_session_id, enumerate_current_session_brave_processes,
    find_main_processes_for_profile, find_visible_top_level_windows,
    is_launched_brave_process_match, send_graceful_close_to_pid, spawn_detached_no_inherit,
    BraveProcessInfo,
};
use crate::storage::{
    check_no_reparse_points_in_ancestors, get_free_space_bytes, normalize_path_for_compare,
    paths_refer_same_target, to_extended_path, VerifiedStorage,
};
use crate::system::{
    backup_user_data_to_zip, build_backup_filename, clear_brave_regenerable_cache,
    compute_dir_size_bytes, create_brave_desktop_shortcut, get_auto_start_enabled,
    list_rollback_snapshots, prune_old_backups_for_profile, purge_rollback_snapshot,
    recover_interrupted_restore, restore_user_data_from_zip_with_options, set_auto_start_enabled,
    swap_rollback_snapshot_with_journal,
};
use crate::validation::{
    validate_and_normalize_name, validate_cdp_port, validate_ipc_request_id,
    validate_optional_notes, validate_optional_search_query, validate_optional_theme_color,
    validate_uuid,
};
use browsernest_protocol::{
    ActivityLogEntry, BackupRestoreResult, BackupResult, BraveInstallation, CacheCleanResult,
    CliProfilePage, CliProfileSummary, CloseResult, DeleteResult, DiskSizeStatus, ErrorCode,
    ErrorProfileAction, IpcRequest, IpcResponse, LeaseInfo, LeasePublicInfo, OpenAction,
    OpenResult, ProfileDetail, ProfileDetailPage, ProfileLifecycle, ProfileStatus, PurgeResult,
    RestoreResult, RollbackSnapshot, SnapshotPurgeResult, StorageInfo, TrashedProfile,
    CDP_LOOPBACK_HOST, MAX_FRAME_SIZE, MAX_LIST_PROFILES, PROTOCOL_VERSION,
};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

pub mod disk_usage;
pub mod runtime_monitor;
pub use disk_usage::{DiskUsageMetrics, DiskUsageService, DiskUsageSnapshot, SizeEventSink};
pub use runtime_monitor::{
    RuntimeEventSink, RuntimeMonitor, RuntimeMonitorMetrics, RuntimeSnapshot, RuntimeSnapshotTable,
    DEFAULT_SNAPSHOT_MAX_AGE,
};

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

/// 优雅关闭等待进程退出上限（10 秒）
const CLOSE_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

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
    /// 单开互斥与写操作串行锁，防止 GUI 与 CLI 并发操作冲突
    op_lock: Mutex<()>,
    /// 独立环境磁盘体积后台统计与缓存服务（列表查询零同步扫盘）
    disk_usage: Arc<DiskUsageService>,
    /// 统一浏览器运行状态监控服务（单核心实例唯一监控线程 + 进程索引 + 身份绑定 CDP 缓存）
    runtime_monitor: Arc<RuntimeMonitor>,
    /// 持久化 AI 任务独占租约管理器
    leases: TaskLeaseManager,
    /// 并发安全 IPC 请求去重与状态注册表
    ipc_registry: IpcRequestRegistry,
    /// 最近一次分配给受管环境的 CDP 端口（切号时优先轮换避开，防旧 AI 自动重连串号，Bug 03）
    last_cdp_port: Mutex<Option<u16>>,
}

impl CoreManager {
    /// 基于已核验的数据根目录创建核心管理器，并自动执行未决操作恢复
    pub fn new(storage: VerifiedStorage) -> CoreResult<Self> {
        let db = Arc::new(Database::open(&storage.db_path())?);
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
        let mgr = Self {
            storage,
            db,
            op_lock: Mutex::new(()),
            disk_usage,
            runtime_monitor,
            leases,
            ipc_registry: IpcRequestRegistry::new(),
            last_cdp_port: Mutex::new(None),
        };
        mgr.recover_pending_operations()?;
        mgr.sync_stopped_profiles_download_paths();
        // 启动自愈中断的冷备份恢复：覆盖 Active 与 Error 全部存活环境，且单条异常严格隔离绝不阻断核心启动
        let all_brave_boot = enumerate_current_session_brave_processes().unwrap_or_default();
        for row in mgr.db.list_live_profiles()? {
            let dir = mgr.storage.profile_user_data_dir(&row.id);
            if !dir.exists() {
                let (running, unknown) = mgr.has_any_process_using_profile(&all_brave_boot, &dir);
                if !running && !unknown {
                    if let Err(e) = recover_interrupted_restore(&dir) {
                        tracing::error!(
                            "启动自愈环境 {}（{}）中断备份恢复失败，已隔离为故障态不阻断核心启动: {}",
                            row.name,
                            row.id,
                            e.message
                        );
                        let _ = mgr.db.mark_profile_error(
                            &row.id,
                            None,
                            &format!("启动自愈中断的冷备份目录失败，请人工核验：{}", e.message),
                        );
                    }
                }
            }
        }
        tracing::info!(
            "BrowserNest 核心已就绪，app_data_dir={}, browser_root={}",
            mgr.storage.app_data_dir.display(),
            mgr.storage.data_root.display()
        );
        Ok(mgr)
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
        let rows = self.db.list_live_profiles()?;
        let all_brave = enumerate_current_session_brave_processes()?;
        for row in rows {
            let snap = self.inspect_profile_runtime(&row, &all_brave);
            if matches!(
                snap.status,
                ProfileStatus::Running
                    | ProfileStatus::Starting
                    | ProfileStatus::Background
                    | ProfileStatus::Unknown
            ) {
                return Ok(true);
            }
        }
        Ok(false)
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
                let profile_dir = self.storage.profile_dir(&profile.id);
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
                        let trash_dir = op
                            .target_path
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .map(PathBuf::from)
                            .unwrap_or_else(|| self.storage.profile_trash_dir(&profile.id));
                        let trash_name = trash_dir
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string());
                        let ext_trash = to_extended_path(&trash_dir);
                        if !ext_profile_dir.exists() && ext_trash.exists() {
                            self.db.commit_delete_profile(
                                &profile.id,
                                &op.operation_id,
                                trash_name.as_deref(),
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
                        let trash_dir = op
                            .target_path
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .map(|name| {
                                let p = PathBuf::from(name);
                                if p.is_absolute() {
                                    p
                                } else {
                                    self.storage.trash_dir().join(name)
                                }
                            })
                            .unwrap_or_else(|| self.storage.profile_trash_dir(&profile.id));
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
                    "swap_snapshot" => {
                        // 历史快照切换崩溃自愈（Bug 03）：若在两次 rename 之间断电导致 user-data 缺失，自动移回原目录
                        let user_data_dir = self.storage.profile_user_data_dir(&profile.id);
                        let ext_user = to_extended_path(&user_data_dir);
                        if ext_user.is_dir() {
                            self.db.delete_pending_operation(&op.operation_id)?;
                        } else if let Some(payload) = op.target_path.as_deref() {
                            let parsed: Value = serde_json::from_str(payload).unwrap_or_default();
                            let backup_name = parsed
                                .get("backup_name")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            if !backup_name.is_empty() && !backup_name.contains(['\\', '/', ':']) {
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

    /// 申请 AI 任务独占租约（持久化 + 保护单开全局运行席位 + 绑定当前运行代次）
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
        let gen_id = if matches!(snap.status, ProfileStatus::Running | ProfileStatus::Background) {
            self.verified_running_generation(&row.id, snap.main_proc.as_ref())?
        } else {
            None
        };

        self.leases
            .acquire(&self.db, &row.id, &row.name, owner, gen_id, ttl_secs)
    }

    /// 结合真实运行主进程 `(pid, creation_filetime)` 与 DB 会话记录核验当前运行代次；
    /// 若进程中途被外部关闭重启为新 PID/启动时间，返回区分于旧代次的外部代次标识以触发代次保护。
    fn verified_running_generation(
        &self,
        uuid: &str,
        main_proc: Option<&BraveProcessInfo>,
    ) -> CoreResult<Option<String>> {
        let Some(proc) = main_proc else {
            return Ok(None);
        };
        if let Some(session) = self.db.get_session(uuid)? {
            let pid_matches = session.pid == Some(proc.pid);
            let ctime_matches = match (&session.process_created_at, proc.creation_filetime) {
                (Some(s_ct), Some(p_ct)) => s_ct == &p_ct.to_string(),
                _ => false,
            };
            if pid_matches && ctime_matches {
                return Ok(Some(session.generation_id));
            }
        }
        Ok(Some(format!(
            "external-pid-{}-{}",
            proc.pid,
            proc.creation_filetime.unwrap_or(0)
        )))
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
        let (matched, any_denied) = find_main_processes_for_profile(all_brave, &user_data_dir);

        if matched.len() > 1 {
            return LocalRuntimeCheck {
                status: ProfileStatus::Unknown,
                main_proc: None,
                cdp_port: None,
                cdp_url: None,
                ws_endpoint: None,
            };
        }

        if let Some(proc) = matched.into_iter().next() {
            let windows = find_visible_top_level_windows(proc.pid);
            let status = if windows.is_empty() {
                ProfileStatus::Background
            } else {
                ProfileStatus::Running
            };

            let (cdp_url, ws_endpoint) = if let Some(port) = proc.cdp_port {
                if let Some(ver) = probe_verified_cdp_version(port, proc.pid, Duration::from_millis(400)) {
                    (Some(build_cdp_url(port)), ver.web_socket_debugger_url)
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            };

            return LocalRuntimeCheck {
                status,
                cdp_port: proc.cdp_port,
                cdp_url,
                ws_endpoint,
                main_proc: Some(proc),
            };
        }

        if any_denied {
            return LocalRuntimeCheck {
                status: ProfileStatus::Unknown,
                main_proc: None,
                cdp_port: None,
                cdp_url: None,
                ws_endpoint: None,
            };
        }

        LocalRuntimeCheck {
            status: ProfileStatus::Stopped,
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
        let mut any_denied = false;
        for proc in all_brave {
            if proc.access_denied {
                any_denied = true;
                continue;
            }
            if let Some(ref ud) = proc.user_data_dir {
                if paths_refer_same_target(Path::new(ud), user_data_dir) {
                    return (true, any_denied);
                }
            }
        }
        (false, any_denied)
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
            self.runtime_monitor.refresh_now()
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
    /// - 同一次调用内附带全局统计（`total_all` / `error_count` / `locked_count` / `running_count`）与跨页全局活跃环境 `active_running`；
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
        let eff_page = page.max(1);
        let eff_size = page_size.clamp(1, 200);
        let validated_search = validate_optional_search_query(search)?;
        let filter_key = filter.map(str::trim).unwrap_or("all");

        let (total_all, error_count, locked_count) = self.db.count_live_profile_stats()?;
        let rt_table = if force_runtime_refresh {
            self.runtime_monitor.refresh_now()
        } else {
            self.runtime_monitor.snapshot(DEFAULT_SNAPSHOT_MAX_AGE)
        };

        // 提取全局运行中/后台环境（单开模式下通常为 0 或 1 个）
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

        let mut page_res = self.db.query_profiles_page(&query)?;
        let mut total = page_res.total.unwrap_or(page_res.items.len());
        let mut actual_page = if total == 0 { 1 } else { eff_page };
        if total > 0 && actual_page > 1 && page_res.items.is_empty() {
            actual_page = total.div_ceil(eff_size).max(1);
            query.page = Some(actual_page);
            page_res = self.db.query_profiles_page(&query)?;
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

        // 遍历 running_ids 过滤掉在快照有效期内已删除/进入故障的陈旧条目，保证顶部活跃横幅与运行计数真实一致
        let mut active_running: Option<ProfileDetail> = None;
        let mut valid_running_count = 0usize;
        for run_id in &running_ids {
            if let Some(found) = items.iter().find(|p| &p.id == run_id) {
                if found.lifecycle == ProfileLifecycle::Active
                    && matches!(found.status, ProfileStatus::Running | ProfileStatus::Background)
                {
                    valid_running_count += 1;
                    if active_running.is_none() {
                        active_running = Some(found.clone());
                    }
                }
            } else if let Some(row) = self.db.get_profile(run_id)? {
                if row.lifecycle != ProfileLifecycle::Active {
                    continue;
                }
                let mut acc_map = std::collections::HashMap::new();
                acc_map.insert(row.id.clone(), self.db.list_accounts_for_profile(&row.id)?);
                if let Some(detail) = self
                    .assemble_gui_details(vec![row], acc_map, &rt_table, false)?
                    .into_iter()
                    .next()
                {
                    if matches!(detail.status, ProfileStatus::Running | ProfileStatus::Background) {
                        valid_running_count += 1;
                        if active_running.is_none() {
                            active_running = Some(detail);
                        }
                    }
                }
            }
        }

        Ok(ProfileDetailPage {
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
        let all = Self::read_offline_profiles_from_app_data(app_data_dir)?;
        let total_all = all.len();
        let error_count = all
            .iter()
            .filter(|p| p.lifecycle == ProfileLifecycle::Error)
            .count();
        let locked_count = all.iter().filter(|p| p.locked).count();
        let eff_size = page_size.clamp(1, 200);
        let q = validate_optional_search_query(search)?
            .map(|s| crate::validation::normalize_search_text(&s));
        let filter_key = filter.map(str::trim).unwrap_or("all");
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

        Ok(ProfileDetailPage {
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
        let generation_id = if matches!(
            snap.status,
            ProfileStatus::Running | ProfileStatus::Background | ProfileStatus::Starting
        ) {
            self.verified_running_generation(&uuid, snap.main_proc.as_ref())?
        } else {
            None
        };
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
        self.db.begin_delete_profile(&uuid, &op_id, &trash_str)?;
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
            let restore_conflict_err = self
                .db
                .list_pending_operations_for_profile(&row.id)?
                .into_iter()
                .find(|op| op.kind == "restore_trash" && op.last_error.is_some())
                .and_then(|op| op.last_error);

            match self.resolve_exact_trash_dir_for_profile(&row) {
                Ok(Some((dir_name, full_path))) => {
                    let size_bytes = compute_dir_size_bytes(&full_path);
                    let healthy = restore_conflict_err.is_none();
                    out.push(TrashedProfile {
                        id: row.id,
                        name: row.name,
                        notes: row.notes,
                        deleted_at: row.deleted_at,
                        trash_dir_name: dir_name,
                        trash_path: full_path.to_string_lossy().to_string(),
                        size_bytes,
                        healthy,
                        error_message: restore_conflict_err,
                    });
                }
                Ok(None) => {
                    if let Some(err_msg) = restore_conflict_err {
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

    /// 彻底清除回收站中的单个环境目录（释放磁盘空间；严格校验位于 `trash\` 内且无 reparse point）
    pub fn purge_trashed_profile(
        &self,
        raw_uuid: &str,
        gui_confirmed: bool,
    ) -> CoreResult<PurgeResult> {
        if !gui_confirmed {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "彻底清除回收站数据需要明确的用户确认。",
            ));
        }
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;
        self.ensure_storage_online()?;

        let uuid = validate_uuid(raw_uuid)?;
        let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "未找到该回收站记录。").with_id(&uuid)
        })?;
        if row.lifecycle != ProfileLifecycle::Deleted {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "只能彻底清除处于回收站中的已删除环境。",
            )
            .with_id(&uuid));
        }

        let (_, trash_path) = self
            .resolve_exact_trash_dir_for_profile(&row)?
            .ok_or_else(|| {
                CoreError::new(
                    ErrorCode::ProfileNotFound,
                    "回收目录中该文件已被清理。",
                )
                .with_id(&uuid)
            })?;

        // 严格防越界校验：确认待删目录严格位于 `<data_root>\trash\` 之下且无符号链接
        check_no_reparse_points_in_ancestors(&trash_path)?;
        let norm_trash_root = normalize_path_for_compare(&self.storage.trash_dir());
        let norm_target = normalize_path_for_compare(&trash_path);
        if !norm_target.starts_with(&format!("{norm_trash_root}\\")) {
            return Err(CoreError::new(
                ErrorCode::UnsafePath,
                "待清除路径不在受控回收目录内，已拒绝删除。",
            )
            .with_id(&uuid));
        }

        let freed_bytes = compute_dir_size_bytes(&trash_path);
        fs::remove_dir_all(to_extended_path(&trash_path))?;
        // 转为不可逆终态 purged，彻底防止旧副本重新出现在回收站列表（Bug 04）
        self.db.mark_profile_purged(&uuid)?;

        Ok(PurgeResult {
            ok: true,
            id: uuid,
            freed_bytes,
        })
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
            let restored_files = restore_user_data_from_zip_with_options(
                zip_path,
                &user_data_dir,
                &uuid,
                allow_legacy_without_manifest,
            )?;
            let downloads_dir = self.storage.profile_downloads_dir(&uuid);
            fs::create_dir_all(to_extended_path(&downloads_dir))?;
            sync_profile_downloads_directory(&user_data_dir, &downloads_dir)?;
            if row.lifecycle == ProfileLifecycle::Error {
                self.db.restore_profile_active(&uuid)?;
            }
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
        Ok(raw_list
            .into_iter()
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

        let op_id = Uuid::new_v4().hyphenated().to_string();
        let backup_name = format!(".user-data-rollback-{}", Uuid::new_v4());
        let journal = json!({
            "snapshot_name": snapshot_name,
            "backup_name": backup_name,
        })
        .to_string();
        self.db.begin_swap_snapshot(&uuid, &op_id, &journal)?;

        self.quiesce_size_scan_for_mutation(&uuid);
        let swap_res = swap_rollback_snapshot_with_journal(
            &profile_dir,
            &user_data_dir,
            snapshot_name,
            &backup_name,
            |phase| self.db.update_operation_phase(&op_id, phase, None),
        );
        if let Err(e) = swap_res {
            // 若原 user-data 仍然完好，清理未决记录；若目录确实已异常丢失则保留 pending_operation 供重启恢复
            if to_extended_path(&user_data_dir).is_dir() {
                let _ = self.db.delete_pending_operation(&op_id);
            }
            return Err(e);
        }
        self.db.delete_pending_operation(&op_id)?;

        sync_profile_downloads_directory(
            &user_data_dir,
            &self.storage.profile_downloads_dir(&uuid),
        )?;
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
        let freed_bytes = purge_rollback_snapshot(&profile_dir, snapshot_name)?;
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

    /// 单开启动或复用指定环境（GUI 默认入口，不自动切号）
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
            self.open_profile_unlocked(
                &row.id,
                switch_if_busy,
                expected_running_id,
                expected_running_generation_id,
                lease_id,
                source,
            )
        })();
        drop(_tr);
        if let Ok(ref opened) = res {
            self.runtime_monitor.invalidate_cdp_cache(&opened.id);
        }
        let _ = self.runtime_monitor.refresh_now();
        self.record_open_activity(source, exact_name, &res);
        res
    }

    fn record_open_activity(&self, source: &str, fallback_target: &str, res: &CoreResult<OpenResult>) {
        match res {
            Ok(ok) => {
                let action_text = match ok.action {
                    OpenAction::Started => "冷启动成功",
                    OpenAction::Reused => "复用前置窗口",
                    OpenAction::ReopenedWindow => "从后台重新唤起窗口",
                };
                let _ = self.db.record_activity(
                    source,
                    "open",
                    Some(&ok.id),
                    Some(&ok.name),
                    true,
                    &format!("{action_text}（CDP {}）", ok.cdp_url),
                );
            }
            Err(err) => {
                let _ = self.db.record_activity(
                    source,
                    "open",
                    err.id.as_deref().or(Some(fallback_target)),
                    None,
                    false,
                    &err.message,
                );
            }
        }
    }

    /// 内部无锁优雅关闭辅助（支持可见窗口 WM_CLOSE 与无窗口后台进程受控 CDP `Browser.close`，Bug 05）
    fn graceful_close_unlocked(
        &self,
        uuid: &str,
        row_name: &str,
        pid: u32,
        cdp_port: Option<u16>,
    ) -> CoreResult<()> {
        let user_data_dir = self.storage.profile_user_data_dir(uuid);
        let sent = send_graceful_close_to_pid(pid);
        if sent == 0 {
            let closed_via_cdp = cdp_port
                .is_some_and(|port| send_cdp_browser_close(port, pid, Duration::from_secs(3)));
            if !closed_via_cdp {
                return Err(CoreError::new(
                    ErrorCode::CloseTimeout,
                    format!("无法向「{row_name}」发送优雅关闭信号（仅剩无窗口且无可用受控 CDP 的后台进程），请手动退出该 Brave 后重试。"),
                )
                .with_id(uuid));
            }
        }

        let started_at = Instant::now();
        let mut cdp_close_attempted = sent == 0;
        let deadline = started_at + CLOSE_WAIT_TIMEOUT;
        loop {
            let cur = enumerate_current_session_brave_processes()?;
            let (still_running, unknown) = self.has_any_process_using_profile(&cur, &user_data_dir);
            if !still_running && !unknown {
                let now = chrono::Utc::now().to_rfc3339();
                let _ = self.db.upsert_session(&SessionRow {
                    profile_id: uuid.to_string(),
                    generation_id: Uuid::new_v4().hyphenated().to_string(),
                    pid: None,
                    process_created_at: None,
                    executable_path: None,
                    windows_session_id: current_windows_session_id().ok(),
                    cdp_port: None,
                    last_known_state: ProfileStatus::Stopped,
                    updated_at: now,
                });
                // 浏览器优雅关闭后立即失效该环境 CDP 缓存并异步重算体积
                self.runtime_monitor.invalidate_cdp_cache(uuid);
                self.invalidate_size_cache(uuid);
                return Ok(());
            }
            // Bug 10：WM_CLOSE 关闭可见窗口后若仍有后台扩展/托盘进程驻留，1.5 秒后自动补发一次受控 CDP Browser.close
            if !cdp_close_attempted
                && started_at.elapsed() >= Duration::from_millis(1500)
                && find_visible_top_level_windows(pid).is_empty()
            {
                cdp_close_attempted = true;
                if let Some(port) = cdp_port {
                    let _ = send_cdp_browser_close(port, pid, Duration::from_secs(3));
                }
            }
            if Instant::now() >= deadline {
                return Err(CoreError::new(
                    ErrorCode::CloseTimeout,
                    format!("切号时等待「{row_name}」优雅关闭超时（10 秒），请在窗口中确认关闭后重试。"),
                )
                .with_id(uuid));
            }
            thread::sleep(Duration::from_millis(250));
        }
    }

    /// 单开启动或复用指定环境：支持 `switch_if_busy` 自动优雅关闭旧环境并切换，同时记录活动日志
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
            self.open_profile_unlocked(
                raw_uuid,
                switch_if_busy,
                expected_running_id,
                expected_running_generation_id,
                lease_id,
                source,
            )
        })();
        drop(_tr);
        if let Ok(ref opened) = res {
            self.runtime_monitor.invalidate_cdp_cache(&opened.id);
        }
        // 释放 op_lock 后主动同步刷新 RuntimeMonitor 快照，确保后续查询立即看到最新态
        let _ = self.runtime_monitor.refresh_now();
        self.record_open_activity(source, raw_uuid, &res);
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
        // Bug 01：全局单开独占租约保护（只要有未过期租约，禁止其他任务抢占空席位或切号）
        self.leases
            .ensure_single_slot_access(&self.db, &uuid, lease_id)?;

        let user_data_dir = self.storage.profile_user_data_dir(&uuid);
        let downloads_dir = self.storage.profile_downloads_dir(&uuid);
        check_no_reparse_points_in_ancestors(&user_data_dir)?;
        if !user_data_dir.is_dir() || !user_data_dir.join("Default").join("Preferences").is_file() {
            return Err(CoreError::new(ErrorCode::StorageUnavailable, "环境数据缺失，请重新定位原数据目录或恢复备份。").with_id(&uuid));
        }

        // 1. 单开互斥检查（先完成全快照核验与新环境启动前置检查，再执行切号关闭，Bug 20）
        let all_brave = enumerate_current_session_brave_processes()?;
        let active_profiles = self.db.list_active_profiles()?;
        for profile in self.db.list_live_profiles()? {
            let data = self.storage.profile_user_data_dir(&profile.id);
            let (matched, unknown) = find_main_processes_for_profile(&all_brave, &data);
            if unknown || matched.len() > 1 || (profile.lifecycle != ProfileLifecycle::Active && !matched.is_empty()) {
                return Err(CoreError::new(ErrorCode::StateUnknown, "存在未能核验或非活动环境的 Brave 进程，已拒绝切号。").with_id(&profile.id));
            }
        }

        let configured_cdp_port = self.db.get_cdp_port()?;
        let mut target_snap: Option<LocalRuntimeCheck> = None;
        let mut other_running: Vec<(&ProfileRow, LocalRuntimeCheck)> = Vec::new();
        for p in &active_profiles {
            let snap = self.inspect_profile_runtime(p, &all_brave);
            if p.id == uuid {
                target_snap = Some(snap);
            } else if matches!(
                snap.status,
                ProfileStatus::Running | ProfileStatus::Background | ProfileStatus::Starting
            ) {
                other_running.push((p, snap));
            } else if snap.status == ProfileStatus::Unknown {
                return Err(CoreError::new(
                    ErrorCode::StateUnknown,
                    "存在无法核验权限的 Brave 进程，为防串号或端口冲突已拒绝启动。",
                )
                .with_id(&uuid));
            }
        }

        // Bug 20：若需要切号关闭其他浏览器，先预检新目标启动所需前置条件（Brave 可执行文件与 CDP 端口段），
        // 避免关掉旧浏览器后新目标却无法启动导致无浏览器可用。
        if !other_running.is_empty() && switch_if_busy {
            let _ = self.require_brave_exe()?;
            let other_holds_port_in_range = other_running.iter().any(|(_, s)| {
                s.cdp_port.is_some_and(|port| {
                    port >= configured_cdp_port && port <= configured_cdp_port.saturating_add(20)
                })
            });
            if !other_holds_port_in_range && find_available_cdp_port(configured_cdp_port, 20).is_none() {
                return Err(CoreError::new(
                    ErrorCode::CdpPortInUse,
                    format!(
                        "本地受控 CDP 端口 127.0.0.1:{configured_cdp_port} 及相邻 20 个端口均被外部占用，已拒绝切号以保留当前浏览器。"
                    ),
                )
                .with_id(&uuid));
            }
        }

        for (p, snap) in other_running {
            let running_gen = self.verified_running_generation(&p.id, snap.main_proc.as_ref())?;
            if switch_if_busy {
                // Bug 11：GUI 切号二次确认同时核验 expected_running_id 与运行代次 expected_running_generation_id
                let id_mismatch = expected_running_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some_and(|exp| exp != p.id);
                let gen_mismatch = expected_running_generation_id
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .is_some_and(|exp_gen| running_gen.as_deref() != Some(exp_gen));
                if id_mismatch || gen_mismatch {
                    return Err(CoreError::new(
                        ErrorCode::AnotherProfileRunning,
                        format!(
                            "运行中的环境或会话代次已变更为「{}」（原确认对象已过时），请重新确认是否切换。",
                            p.name
                        ),
                    )
                    .with_id(&uuid)
                    .with_details(json!({
                        "running_id": p.id,
                        "running_name": p.name,
                        "running_status": snap.status,
                        "running_generation_id": running_gen,
                        "stale_confirmation": true,
                    })));
                }
                let proc = snap.main_proc.as_ref().ok_or_else(|| {
                    CoreError::new(
                        ErrorCode::StateUnknown,
                        format!("切号失败：无法定位正在运行的「{}」主进程。", p.name),
                    )
                    .with_id(&p.id)
                })?;
                if let Some(old_port) = proc.cdp_port {
                    if let Ok(mut lp) = self.last_cdp_port.lock() {
                        *lp = Some(old_port);
                    }
                }
                self.graceful_close_unlocked(&p.id, &p.name, proc.pid, proc.cdp_port)?;
                let _ = self.db.record_activity(
                    source,
                    "close",
                    Some(&p.id),
                    Some(&p.name),
                    true,
                    &format!("因切号至「{}」自动优雅关闭", row.name),
                );
            } else {
                return Err(CoreError::new(
                    ErrorCode::AnotherProfileRunning,
                    format!(
                        "当前处于单开模式，已有其他环境正在运行：「{}」（{}）。请先关闭该环境后再切换。",
                        p.name,
                        snap.status.as_str()
                    ),
                )
                .with_id(&uuid)
                .with_details(json!({
                    "running_id": p.id,
                    "running_name": p.name,
                    "running_status": snap.status,
                    "running_generation_id": running_gen,
                })));
            }
        }

        let snap = target_snap.unwrap_or(LocalRuntimeCheck {
            status: ProfileStatus::Stopped,
            main_proc: None,
            cdp_port: None,
            cdp_url: None,
            ws_endpoint: None,
        });

        // 2. 目标环境已运行：先核验租约运行代次，再前置窗口并核验受控本地 CDP，不弹新标签页
        if snap.status == ProfileStatus::Running {
            let proc = snap.main_proc.as_ref().ok_or_else(|| {
                CoreError::new(ErrorCode::StateUnknown, "无法定位目标主进程。").with_id(&uuid)
            })?;
            let actual_gen = self.verified_running_generation(&uuid, Some(proc))?;
            self.leases
                .verify_generation_if_bound(&uuid, lease_id, actual_gen.as_deref())?;
            let windows = find_visible_top_level_windows(proc.pid);
            let foreground = windows.first().map(|&h| activate_window(h)).unwrap_or(false);

            let port = proc.cdp_port.ok_or_else(|| {
                CoreError::new(
                    ErrorCode::CdpNotReady,
                    "该环境正在运行，但启动时未开启受控本地 CDP 端口。请先关闭它，再通过 BrowserNest 重新打开。",
                )
                .with_id(&uuid)
            })?;
            let ver = probe_verified_cdp_version(port, proc.pid, Duration::from_secs(2)).ok_or_else(|| {
                CoreError::new(
                    ErrorCode::CdpNotReady,
                    format!("无法连接到该环境的本地 CDP 端点 127.0.0.1:{port}，请关闭浏览器后重试。"),
                )
                .with_id(&uuid)
            })?;
            let ws_endpoint = ver.web_socket_debugger_url.ok_or_else(|| {
                CoreError::new(
                    ErrorCode::CdpNotReady,
                    "本地 CDP 端点未返回 webSocketDebuggerUrl。",
                )
                .with_id(&uuid)
            })?;

            self.db.touch_last_opened(&uuid)?;
            self.save_verified_session(&uuid, proc, port, ProfileStatus::Running)?;
            let gen_id = self.db.get_session(&uuid)?.map(|s| s.generation_id);
            if let Some(ref g) = gen_id {
                let _ = self.leases.bind_generation(&self.db, &uuid, g);
            }
            if let Ok(mut lp) = self.last_cdp_port.lock() {
                *lp = Some(port);
            }

            return Ok(OpenResult {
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
                generation_id: gen_id,
            });
        }

        // 3. 目标环境仅后台运行：先核验租约运行代次，再用同一目录唤起窗口
        if snap.status == ProfileStatus::Background {
            let existing_proc = snap.main_proc.as_ref().ok_or_else(|| {
                CoreError::new(ErrorCode::StateUnknown, "无法核验后台主进程。").with_id(&uuid)
            })?;
            let actual_gen = self.verified_running_generation(&uuid, Some(existing_proc))?;
            self.leases
                .verify_generation_if_bound(&uuid, lease_id, actual_gen.as_deref())?;
            let port = existing_proc.cdp_port.ok_or_else(|| {
                CoreError::new(
                    ErrorCode::CdpNotReady,
                    "该环境处于后台残留且未开启受控 CDP，请先关闭后台进程再重新打开。",
                )
                .with_id(&uuid)
            })?;

            let brave = self.require_brave_exe()?;
            let ud_arg = format!("--user-data-dir={}", user_data_dir.to_string_lossy());
            spawn_detached_no_inherit(Path::new(&brave), &[ud_arg, "--new-window".to_string()])
                .map_err(|e| e.with_id(&uuid))?;

            let deadline = Instant::now() + LAUNCH_WAIT_TIMEOUT;
            loop {
                let windows = find_visible_top_level_windows(existing_proc.pid);
                if !windows.is_empty() {
                    if let Some(ver) = probe_verified_cdp_version(port, existing_proc.pid, Duration::from_millis(500)) {
                        if let Some(ws) = ver.web_socket_debugger_url {
                            let foreground = activate_window(windows[0]);
                            self.db.touch_last_opened(&uuid)?;
                            self.save_verified_session(
                                &uuid,
                                existing_proc,
                                port,
                                ProfileStatus::Running,
                            )?;
                            let gen_id = self.db.get_session(&uuid)?.map(|s| s.generation_id);
                            if let Some(ref g) = gen_id {
                                let _ = self.leases.bind_generation(&self.db, &uuid, g);
                            }
                            if let Ok(mut lp) = self.last_cdp_port.lock() {
                                *lp = Some(port);
                            }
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
                                generation_id: gen_id,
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
        }

        if snap.status == ProfileStatus::Unknown {
            return Err(CoreError::new(
                ErrorCode::StateUnknown,
                "无法安全确认该环境的进程归属，已拒绝启动。",
            )
            .with_id(&uuid));
        }

        // 4. 冷启动：优先避开上一个刚关闭环境使用的 CDP 端口（Bug 03），防止旧 AI 自动重连到新账号
        let avoid_port = self.last_cdp_port.lock().ok().and_then(|g| *g);
        let active_cdp_port =
            find_available_cdp_port_avoiding(configured_cdp_port, 20, avoid_port).ok_or_else(
                || {
                    CoreError::new(
                        ErrorCode::CdpPortInUse,
                        format!(
                            "本地受控 CDP 端口 127.0.0.1:{configured_cdp_port} 及相邻 20 个端口均被占用，请在设置中更换端口。"
                        ),
                    )
                    .with_id(&uuid)
                },
            )?;

        let brave_exe = self.require_brave_exe()?;
        // Active profiles must never silently become a fresh empty browser.
        fs::create_dir_all(to_extended_path(&downloads_dir))?;
        // 冷启动前同步下载路径以及运行期间曾修改的显示名/主题色到 Preferences（Bug 08 & 12）
        let _ = sync_profile_downloads_directory(&user_data_dir, &downloads_dir);
        let _ = update_stopped_profile_preferences(
            &user_data_dir,
            &row.name,
            row.theme_color.as_deref(),
        );

        let gen_id = Uuid::new_v4().hyphenated().to_string();
        let now = chrono::Utc::now().to_rfc3339();
        let win_sid = current_windows_session_id().ok();
        self.db.upsert_session(&SessionRow {
            profile_id: uuid.clone(),
            generation_id: gen_id.clone(),
            pid: None,
            process_created_at: None,
            executable_path: Some(brave_exe.clone()),
            windows_session_id: win_sid,
            cdp_port: Some(active_cdp_port),
            last_known_state: ProfileStatus::Starting,
            updated_at: now,
        })?;

        let ud_arg = format!("--user-data-dir={}", user_data_dir.to_string_lossy());
        // 以 bInheritHandles=FALSE + DETACHED_PROCESS 启动，彻底杜绝管道句柄继承与输出污染
        if let Err(e) = spawn_detached_no_inherit(
            Path::new(&brave_exe),
            &[
                ud_arg,
                format!("--remote-debugging-address={CDP_LOOPBACK_HOST}"),
                format!("--remote-debugging-port={active_cdp_port}"),
                "--new-window".to_string(),
            ],
        ) {
            // Bug 06：启动失败清理残留的 starting 会话记录，回置为 stopped
            let _ = self.db.upsert_session(&SessionRow {
                profile_id: uuid.clone(),
                generation_id: gen_id,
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

        // 5. 有界等待（20 秒）：同时核验主进程、顶层可见窗口与本地 CDP /json/version 就绪
        let deadline = Instant::now() + LAUNCH_WAIT_TIMEOUT;
        let mut last_seen_proc: Option<BraveProcessInfo> = None;
        let mut last_seen_window = false;
        let mut last_mismatched_proc: Option<BraveProcessInfo> = None;
        let expected_brave_exe = Path::new(&brave_exe);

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
                    reset_starting_session(&gen_id);
                    return Err(e);
                }
            };
            let (matched, _) = find_main_processes_for_profile(&cur_brave, &user_data_dir);
            if matched.len() > 1 {
                reset_starting_session(&gen_id);
                return Err(CoreError::new(ErrorCode::StateUnknown, "多个 Brave 主进程匹配同一环境，拒绝返回 CDP。").with_id(&uuid));
            }
            if let Some(candidate) = matched.into_iter().next() {
                if is_launched_brave_process_match(&candidate, active_cdp_port, expected_brave_exe) {
                    let proc = candidate;
                    let windows = find_visible_top_level_windows(proc.pid);
                    last_seen_window = !windows.is_empty();
                    last_seen_proc = Some(proc.clone());

                    if !windows.is_empty() {
                        if let Some(ver) =
                            probe_verified_cdp_version(active_cdp_port, proc.pid, Duration::from_millis(500))
                        {
                            if let Some(ws) = ver.web_socket_debugger_url {
                                let foreground = activate_window(windows[0]);
                                self.db.touch_last_opened(&uuid)?;
                                self.save_verified_session(
                                    &uuid,
                                    &proc,
                                    active_cdp_port,
                                    ProfileStatus::Running,
                                )?;
                                let bound_gen = self.db.get_session(&uuid)?.map(|s| s.generation_id);
                                if let Some(ref g) = bound_gen {
                                    let _ = self.leases.bind_generation(&self.db, &uuid, g);
                                }
                                if let Ok(mut lp) = self.last_cdp_port.lock() {
                                    *lp = Some(active_cdp_port);
                                }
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
                                    generation_id: bound_gen,
                                });
                            }
                        }
                    }
                } else {
                    last_mismatched_proc = Some(candidate);
                }
            }

            if Instant::now() >= deadline {
                if let Some(proc) = last_seen_proc {
                    if let Ok(mut lp) = self.last_cdp_port.lock() {
                        *lp = Some(active_cdp_port);
                    }
                    if !last_seen_window {
                        let _ = self.save_verified_session(
                            &uuid,
                            &proc,
                            active_cdp_port,
                            ProfileStatus::Background,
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
                reset_starting_session(&gen_id);
                if let Some(mismatched) = last_mismatched_proc {
                    tracing::warn!(
                        profile_id = %uuid,
                        pid = mismatched.pid,
                        actual_port = ?mismatched.cdp_port,
                        expected_port = active_cdp_port,
                        actual_exe = ?mismatched.exe_path,
                        expected_exe = %brave_exe,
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

    /// 向已核验的受管环境发送优雅关闭（`WM_CLOSE`），等待进程退出（不强杀）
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
        self.leases
            .ensure_single_slot_access(&self.db, &uuid, lease_id)?;

        let all_brave = enumerate_current_session_brave_processes()?;
        let snap = self.inspect_profile_runtime(&row, &all_brave);
        let cur_gen = self.verified_running_generation(&uuid, snap.main_proc.as_ref())?;
        self.leases
            .verify_generation_if_bound(&uuid, lease_id, cur_gen.as_deref())?;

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

        if let Some(old_port) = proc.cdp_port {
            if let Ok(mut lp) = self.last_cdp_port.lock() {
                *lp = Some(old_port);
            }
        }
        let res = self.graceful_close_unlocked(&uuid, &row.name, proc.pid, proc.cdp_port);
        match res {
            Ok(()) => {
                let _ = self.db.record_activity(
                    source,
                    "close",
                    Some(&uuid),
                    Some(&row.name),
                    true,
                    "已发送 WM_CLOSE 并确认进程完全退出",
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
                return Err(CoreError::new(ErrorCode::StateUnknown, "发现多个运行环境，请明确指定 UUID。"));
            }
            if let Some(id) = running.pop() {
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

    /// 查询单开模式下当前正在运行（或后台/启动中）的唯一受管环境：
    /// 直接从 `RuntimeMonitor` 索引 O(1) 读取，不扫描全部环境列表；
    /// 枚举失败、存在不可读权限进程、未知冲突或多开异常时一律优先报 `StateUnknown`，绝不短路绕过！
    pub fn get_active_profile(&self) -> CoreResult<Value> {
        let rt_table = self.runtime_monitor.snapshot(DEFAULT_SNAPSHOT_MAX_AGE);
        if let Some(ref err_msg) = rt_table.enumeration_failed {
            return Err(CoreError::new(ErrorCode::StateUnknown, err_msg.clone()));
        }
        if rt_table.any_access_denied || !rt_table.unknown_profile_ids.is_empty() {
            return Err(CoreError::new(
                ErrorCode::StateUnknown,
                "存在无法核验归属的未知权限或多进程冲突 Brave 进程，无法确认当前是否存在唯一活动受管环境。",
            ));
        }

        // 将 Running / Background / Starting 全部纳入单开冲突校验
        if rt_table.active_profile_ids.len() > 1 {
            return Err(CoreError::new(
                ErrorCode::StateUnknown,
                format!(
                    "检测到 {} 个受管 Brave 环境同时运行或正在启动，违背单开模式约束，请手动检查并关闭多余窗口。",
                    rt_table.active_profile_ids.len()
                ),
            ));
        }

        if let Some(active_id) = rt_table.active_profile_ids.first() {
            let snap = rt_table.by_profile.get(active_id).cloned().ok_or_else(|| {
                CoreError::new(ErrorCode::StateUnknown, "活动环境运行态快照缺失。")
            })?;
            let row = self.db.get_profile(active_id)?.ok_or_else(|| {
                CoreError::new(ErrorCode::ProfileNotFound, "活动环境数据库记录不存在。")
            })?;
            if row.lifecycle != ProfileLifecycle::Active {
                return Err(CoreError::new(
                    ErrorCode::StateUnknown,
                    format!(
                        "检测到非活动生命周期（{}）的环境「{}」仍有关联运行态，请人工检查后重试。",
                        row.lifecycle.as_str(),
                        row.name
                    ),
                )
                .with_id(&row.id));
            }
            let accounts = self.db.list_accounts_for_profile(&row.id)?;
            let summary = CliProfileSummary {
                id: row.id,
                name: row.name,
                status: snap.status,
                accounts,
                matched_by: None,
                notes: row.notes,
                cdp_url: snap.cdp_url,
                ws_endpoint: snap.ws_endpoint,
                generation_id: snap.generation_id,
            };
            return Ok(json!({
                "ok": true,
                "active": summary,
            }));
        }

        Ok(json!({
            "ok": true,
            "active": Value::Null,
        }))
    }

    /// 系统健康诊断（直接复用 `RuntimeMonitor` 索引，不受环境总数或分页限制影响）
    pub fn run_doctor(&self) -> CoreResult<Value> {
        let storage = self.get_storage_info()?;
        let brave = self.get_brave_installation()?;
        let lease = self.get_lease_status()?;
        let (active_profile, active_error) = match self.get_active_profile() {
            Ok(val) => (val["active"].clone(), None),
            Err(e) => (Value::Null, Some(e.message)),
        };
        let next_free_cdp_port = find_available_cdp_port(storage.cdp_port, 20);
        let healthy =
            storage.configured && storage.storage_online && brave.found && active_error.is_none();
        Ok(json!({
            "ok": true,
            "healthy": healthy,
            "storage": storage,
            "brave": brave,
            "active_profile": active_profile,
            "active_error": active_error,
            "active_lease": lease,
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
