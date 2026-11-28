//! 核心业务调度器：统一管理环境增删改查、单开互斥启动、受控 CDP 探活、优雅关闭、回收站与快捷方式。

use crate::brave::{
    detect_brave, seed_brave_preferences, sync_profile_downloads_directory,
    update_stopped_profile_preferences, validate_brave_executable,
};
use crate::cdp::{
    build_cdp_url, find_available_cdp_port, find_available_cdp_port_avoiding,
    probe_verified_cdp_version, send_cdp_browser_close,
};
use crate::db::{Database, ProfileRow, SessionRow};
use crate::error::{CoreError, CoreResult};
use crate::ipc_registry::{BeginDecision, IpcRequestRegistry};
use crate::lease::TaskLeaseManager;
use crate::process::{
    activate_window, current_windows_session_id, enumerate_current_session_brave_processes,
    find_main_processes_for_profile, find_visible_top_level_windows, send_graceful_close_to_pid,
    spawn_detached_no_inherit, BraveProcessInfo,
};
use crate::storage::{
    check_no_reparse_points_in_ancestors, get_free_space_bytes, normalize_path_for_compare,
    paths_refer_same_target, to_extended_path, VerifiedStorage,
};
use crate::system::{
    backup_user_data_to_zip, build_backup_filename, clear_brave_regenerable_cache,
    compute_dir_size_bytes, create_brave_desktop_shortcut, get_auto_start_enabled,
    list_rollback_snapshots, purge_rollback_snapshot, recover_interrupted_restore,
    restore_user_data_from_zip_with_options, set_auto_start_enabled,
    swap_rollback_snapshot_with_journal,
};
use crate::validation::{
    validate_and_normalize_name, validate_cdp_port, validate_optional_notes,
    validate_optional_theme_color, validate_uuid,
};
use browsernest_protocol::{
    ActivityLogEntry, BackupRestoreResult, BackupResult, BraveInstallation, CacheCleanResult,
    CliProfileSummary, CloseResult, DeleteResult, ErrorCode, ErrorProfileAction, IpcRequest,
    IpcResponse, LeaseInfo, LeasePublicInfo, OpenAction, OpenResult, ProfileDetail,
    ProfileLifecycle, ProfileStatus, PurgeResult, RestoreResult, RollbackSnapshot,
    SnapshotPurgeResult, StorageInfo, TrashedProfile, CDP_LOOPBACK_HOST, MAX_LIST_PROFILES,
    PROTOCOL_VERSION,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

/// 浏览器启动及 CDP 就绪等待上限（20 秒）
const LAUNCH_WAIT_TIMEOUT: Duration = Duration::from_secs(20);

/// 优雅关闭等待进程退出上限（10 秒）
const CLOSE_WAIT_TIMEOUT: Duration = Duration::from_secs(10);

/// 环境磁盘体积内存缓存有效期（60 秒，避免 4 秒轮询频繁递归扫盘）
const SIZE_CACHE_TTL: Duration = Duration::from_secs(60);

/// 单次实时核验的环境运行态快照
#[derive(Debug, Clone)]
struct RuntimeSnapshot {
    status: ProfileStatus,
    main_proc: Option<BraveProcessInfo>,
    cdp_port: Option<u16>,
    cdp_url: Option<String>,
    ws_endpoint: Option<String>,
}

/// 单实例核心管理器
pub struct CoreManager {
    storage: VerifiedStorage,
    db: Database,
    /// 单开互斥与写操作串行锁，防止 GUI 与 CLI 并发操作冲突
    op_lock: Mutex<()>,
    /// 环境目录体积 TTL 缓存（uuid -> (bytes, captured_at)）
    size_cache: Mutex<HashMap<String, (u64, Instant)>>,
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
        let db = Database::open(&storage.db_path())?;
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
        let mgr = Self {
            storage,
            db,
            op_lock: Mutex::new(()),
            size_cache: Mutex::new(HashMap::new()),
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

    /// 读取带 60 秒 TTL 缓存的环境磁盘占用体积
    fn get_profile_size_cached(&self, uuid: &str, force_refresh: bool) -> u64 {
        if !force_refresh {
            if let Ok(cache) = self.size_cache.lock() {
                if let Some(&(bytes, ts)) = cache.get(uuid) {
                    if ts.elapsed() < SIZE_CACHE_TTL {
                        return bytes;
                    }
                }
            }
        }
        let bytes = compute_dir_size_bytes(&self.storage.profile_dir(uuid));
        if let Ok(mut cache) = self.size_cache.lock() {
            cache.insert(uuid.to_string(), (bytes, Instant::now()));
        }
        bytes
    }

    /// 主动失效某环境的体积缓存
    fn invalidate_size_cache(&self, uuid: &str) {
        if let Ok(mut cache) = self.size_cache.lock() {
            cache.remove(uuid);
        }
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
            let resolved = self.resolve_profile_unlocked(id_or_name.0)?;
            self.db.get_profile(&resolved.id)?.ok_or_else(|| {
                CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。")
            })?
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
                _ => true,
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

    /// 核验单个环境的实时运行状态与 CDP 可达性
    fn inspect_profile_runtime(
        &self,
        profile: &ProfileRow,
        all_brave: &[BraveProcessInfo],
    ) -> RuntimeSnapshot {
        if profile.lifecycle == ProfileLifecycle::Error {
            return RuntimeSnapshot {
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
            return RuntimeSnapshot {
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

            return RuntimeSnapshot {
                status,
                cdp_port: proc.cdp_port,
                cdp_url,
                ws_endpoint,
                main_proc: Some(proc),
            };
        }

        if any_denied {
            return RuntimeSnapshot {
                status: ProfileStatus::Unknown,
                main_proc: None,
                cdp_port: None,
                cdp_url: None,
                ws_endpoint: None,
            };
        }

        RuntimeSnapshot {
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

    /// 列出全部未删除的环境详情（默认复用 60 秒磁盘体积缓存）
    pub fn list_profiles(&self) -> CoreResult<Vec<ProfileDetail>> {
        self.list_profiles_with_options(false)
    }

    /// 列出全部未删除的环境详情，`refresh_sizes = true` 时强制重算磁盘占用
    pub fn list_profiles_with_options(&self, refresh_sizes: bool) -> CoreResult<Vec<ProfileDetail>> {
        let rows = self.db.list_live_profiles()?;
        let mut accounts_map = self.db.list_all_accounts_map()?;
        let all_brave = enumerate_current_session_brave_processes()?;
        let mut out = Vec::with_capacity(rows.len());

        for row in rows {
            let snap = self.inspect_profile_runtime(&row, &all_brave);
            let last_error = if row.lifecycle == ProfileLifecycle::Error {
                self.db.get_latest_error_for_profile(&row.id)?
            } else {
                None
            };
            let downloads_dir = self
                .storage
                .profile_downloads_dir(&row.id)
                .to_string_lossy()
                .to_string();
            let size_bytes = self.get_profile_size_cached(&row.id, refresh_sizes);
            let accounts = accounts_map.remove(&row.id).unwrap_or_default();
            let generation_id = if matches!(
                snap.status,
                ProfileStatus::Running | ProfileStatus::Background | ProfileStatus::Starting
            ) {
                self.db.get_session(&row.id)?.map(|s| s.generation_id)
            } else {
                None
            };

            out.push(ProfileDetail {
                id: row.id,
                name: row.name,
                accounts,
                notes: row.notes,
                default_url: row.default_url,
                theme_color: row.theme_color,
                locked: row.locked,
                pinned: row.pinned,
                size_bytes,
                lifecycle: row.lifecycle,
                status: snap.status,
                created_at: row.created_at,
                updated_at: row.updated_at,
                last_opened_at: row.last_opened_at,
                downloads_dir,
                cdp_port: snap.cdp_port,
                cdp_url: snap.cdp_url,
                ws_endpoint: snap.ws_endpoint,
                generation_id,
                last_error,
            });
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
                lifecycle: row.lifecycle,
                status: ProfileStatus::Stopped,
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

    /// 列出全部活动环境精简信息（供 CLI `list` 使用，严格受 2000 条上限保护）
    pub fn list_cli_profiles(&self) -> CoreResult<Vec<CliProfileSummary>> {
        self.list_cli_profiles_filtered(None, None, None)
    }

    /// 支持按页码、每页条数与关键词过滤的活动环境列表（分页按稳定 UUID 排序防漂移，并补齐 generation_id，Bug 05 & 06）
    pub fn list_cli_profiles_filtered(
        &self,
        page: Option<usize>,
        limit: Option<usize>,
        search: Option<&str>,
    ) -> CoreResult<Vec<CliProfileSummary>> {
        let rows = self.db.list_active_profiles()?;
        if page.is_none() && limit.is_none() && search.is_none() && rows.len() > MAX_LIST_PROFILES {
            return Err(CoreError::new(
                ErrorCode::ResponseTooLarge,
                format!("活动环境数量超过单次列表上限（{MAX_LIST_PROFILES}），请使用 --page 和 --limit 分页查询。"),
            ));
        }
        let mut accounts_map = self.db.list_all_accounts_map()?;
        let all_brave = enumerate_current_session_brave_processes()?;
        let q = search.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty());

        let mut filtered: Vec<CliProfileSummary> = Vec::with_capacity(rows.len());
        for row in rows {
            let accounts = accounts_map.remove(&row.id).unwrap_or_default();
            if let Some(ref kw) = q {
                let matched = row.name.to_lowercase().contains(kw)
                    || row.id.to_lowercase().contains(kw)
                    || row
                        .notes
                        .as_deref()
                        .is_some_and(|n| n.to_lowercase().contains(kw))
                    || accounts.iter().any(|a| a.to_lowercase().contains(kw));
                if !matched {
                    continue;
                }
            }
            let snap = self.inspect_profile_runtime(&row, &all_brave);
            let generation_id = if matches!(
                snap.status,
                ProfileStatus::Running | ProfileStatus::Background | ProfileStatus::Starting
            ) {
                self.db.get_session(&row.id)?.map(|s| s.generation_id)
            } else {
                None
            };
            filtered.push(CliProfileSummary {
                id: row.id,
                name: row.name,
                status: snap.status,
                accounts,
                matched_by: None,
                notes: row.notes,
                cdp_url: snap.cdp_url,
                ws_endpoint: snap.ws_endpoint,
                generation_id,
            });
        }

        if page.is_some() || limit.is_some() {
            // Bug 05：分页查询采用不可变 UUID 字典序，避免翻页期间打开环境变更 last_opened_at 导致跨页重复或遗漏
            filtered.sort_by(|a, b| a.id.cmp(&b.id));
            let page_num = page.unwrap_or(1).max(1);
            let page_size = limit.unwrap_or(100).clamp(1, 500);
            let start = (page_num - 1).saturating_mul(page_size);
            if start >= filtered.len() {
                return Ok(Vec::new());
            }
            let end = (start + page_size).min(filtered.len());
            return Ok(filtered[start..end].to_vec());
        }

        Ok(filtered)
    }

    /// 按完整规范化名称或绑定的账号标签（如 `抖音-01`、`小红书-01`）精确反查唯一活动浏览器环境
    pub fn resolve_profile(&self, exact_name: &str) -> CoreResult<CliProfileSummary> {
        self.resolve_profile_unlocked(exact_name)
    }

    fn resolve_profile_unlocked(&self, exact_name: &str) -> CoreResult<CliProfileSummary> {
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
            1 => {
                let (row, matched_by) = &merged[0];
                let accounts = self.db.list_accounts_for_profile(&row.id)?;
                let all_brave = enumerate_current_session_brave_processes()?;
                let snap = self.inspect_profile_runtime(row, &all_brave);
                let generation_id = if matches!(
                    snap.status,
                    ProfileStatus::Running | ProfileStatus::Background | ProfileStatus::Starting
                ) {
                    self.db.get_session(&row.id)?.map(|s| s.generation_id)
                } else {
                    None
                };
                Ok(CliProfileSummary {
                    id: row.id.clone(),
                    name: row.name.clone(),
                    status: snap.status,
                    accounts,
                    matched_by: Some((*matched_by).to_string()),
                    notes: row.notes.clone(),
                    cdp_url: snap.cdp_url,
                    ws_endpoint: snap.ws_endpoint,
                    generation_id,
                })
            }
            _ => Err(CoreError::new(
                ErrorCode::AmbiguousName,
                format!("检测到多个环境匹配到同一名称/账号标签：{exact_name}"),
            )),
        }
    }

    /// 按 UUID 查询指定环境的实时核验状态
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
        let all_brave = enumerate_current_session_brave_processes()?;
        let snap = self.inspect_profile_runtime(&row, &all_brave);
        let generation_id = if matches!(
            snap.status,
            ProfileStatus::Running | ProfileStatus::Background | ProfileStatus::Starting
        ) {
            self.db.get_session(&row.id)?.map(|s| s.generation_id)
        } else {
            None
        };
        Ok(CliProfileSummary {
            id: row.id,
            name: row.name,
            status: snap.status,
            accounts,
            matched_by: None,
            notes: row.notes,
            cdp_url: snap.cdp_url,
            ws_endpoint: snap.ws_endpoint,
            generation_id,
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
        let size_bytes = compute_dir_size_bytes(&self.storage.profile_dir(&uuid));

        Ok(ProfileDetail {
            id: uuid,
            name,
            accounts: account_labels,
            notes,
            default_url: None,
            theme_color,
            locked,
            pinned: false,
            size_bytes,
            lifecycle: ProfileLifecycle::Active,
            status: ProfileStatus::Stopped,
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
        let size_bytes = compute_dir_size_bytes(&self.storage.profile_dir(&uuid));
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
            size_bytes,
            lifecycle: updated_row.lifecycle,
            status: snap.status,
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

        let ext_src = to_extended_path(&profile_dir);
        let ext_dst = to_extended_path(&trash_dir);
        if ext_src.exists() {
            if let Err(e) = fs::rename(&ext_src, &ext_dst) {
                let _ = self.db.restore_profile_active(&uuid);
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
        self.invalidate_size_cache(&uuid);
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
                self.invalidate_size_cache(&uuid);
                Ok(json!({ "ok": true, "id": uuid, "action": "removed", "trash_path": moved_to }))
            }
        }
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
        let res = {
            let _guard = self.op_lock.lock().map_err(|_| {
                CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
            })?;
            let resolved = self.resolve_profile_unlocked(exact_name)?;
            self.open_profile_unlocked(
                &resolved.id,
                switch_if_busy,
                expected_running_id,
                expected_running_generation_id,
                lease_id,
                source,
            )
        };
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
        let res = {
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
        };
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
        let mut target_snap: Option<RuntimeSnapshot> = None;
        let mut other_running: Vec<(&ProfileRow, RuntimeSnapshot)> = Vec::new();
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

        let snap = target_snap.unwrap_or(RuntimeSnapshot {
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
            if let Some(proc) = matched.into_iter().next().filter(|p| p.cdp_port == Some(active_cdp_port)
                && p.exe_path.as_deref().map(|s| normalize_path_for_compare(Path::new(s))) == Some(normalize_path_for_compare(Path::new(&brave_exe)))) {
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
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;
        self.close_profile_unlocked(raw_uuid, lease_id, source)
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
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;
        let resolved = self.resolve_profile_unlocked(exact_name)?;
        self.close_profile_unlocked(&resolved.id, lease_id, source)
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
            return self.close_profile_unlocked(&id, lease_id, source);
        }
        Ok(CloseResult {
            ok: true,
            id: String::new(),
            name: String::new(),
            status: ProfileStatus::Stopped,
            already_stopped: true,
        })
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

    /// Named Pipe 白名单方法分发器（内置并发安全 `IpcRequestRegistry` 去重与持久化 `TaskLeaseManager` 租约保护）
    pub fn dispatch_ipc_request<F>(&self, req: IpcRequest, on_ui_activate: F) -> IpcResponse
    where
        F: Fn() -> bool,
    {
        if req.version != PROTOCOL_VERSION {
            return IpcResponse::err(
                req.request_id,
                CoreError::new(
                    ErrorCode::IncompatibleProtocol,
                    format!(
                        "不支持的协议版本 {}（当前核心支持版本 {}）。",
                        req.version, PROTOCOL_VERSION
                    ),
                )
                .to_payload(),
            );
        }

        // 查询历史/进行中 request_id 执行状态（区分 in_progress / completed / failed / not_found）
        if req.method == "request.status" {
            let target_id = req
                .params
                .get("request_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if target_id.trim().is_empty() {
                return IpcResponse::err(
                    req.request_id,
                    CoreError::new(ErrorCode::InvalidArgument, "request.status 必须提供 request_id。")
                        .to_payload(),
                );
            }
            return IpcResponse::ok(req.request_id, self.ipc_registry.query_status(target_id));
        }

        // Bug 02 & 09：执行前原子占位 `in_progress` 并比对 method + canonical(params) 指纹
        let should_track = matches!(
            req.method.as_str(),
            "profile.open" | "profile.close" | "lease.acquire" | "lease.heartbeat" | "lease.release"
        );
        if should_track {
            match self
                .ipc_registry
                .begin_or_replay(&req.request_id, &req.method, &req.params)
            {
                BeginDecision::Proceed => {}
                BeginDecision::Replay(cached) => return cached,
                BeginDecision::Reject(err) => return IpcResponse::err(req.request_id, err),
            }
        }

        let res: CoreResult<Value> = match req.method.as_str() {
            "profile.list" => {
                let page = req
                    .params
                    .get("page")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize);
                let limit = req
                    .params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize);
                let search = req.params.get("search").and_then(|v| v.as_str());
                self.list_cli_profiles_filtered(page, limit, search)
                    .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
            }

            "profile.resolve" => {
                let name = req
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                self.resolve_profile(name)
                    .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
            }

            "profile.status" => {
                let id = req.params.get("id").and_then(|v| v.as_str()).unwrap_or("");
                self.get_profile_status(id)
                    .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
            }

            "profile.open" => {
                let switch = req
                    .params
                    .get("switch")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let expected_running_id = req
                    .params
                    .get("expected_running_id")
                    .and_then(|v| v.as_str());
                let expected_running_generation_id = req
                    .params
                    .get("expected_running_generation_id")
                    .and_then(|v| v.as_str());
                let lease_id = req.params.get("lease_id").and_then(|v| v.as_str());
                if let Some(name) = req
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    self.open_profile_by_name_guarded(
                        name,
                        switch,
                        expected_running_id,
                        expected_running_generation_id,
                        lease_id,
                        "cli",
                    )
                    .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                } else {
                    let id = req.params.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    self.open_profile_guarded(
                        id,
                        switch,
                        expected_running_id,
                        expected_running_generation_id,
                        lease_id,
                        "cli",
                    )
                    .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                }
            }

            "profile.close" => {
                let current = req
                    .params
                    .get("current")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let lease_id = req.params.get("lease_id").and_then(|v| v.as_str());
                if current {
                    self.close_current_running_profile_guarded(lease_id, "cli")
                        .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                } else if let Some(name) = req
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    self.close_profile_by_name_guarded(name, lease_id, "cli")
                        .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                } else {
                    let id = req.params.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    self.close_profile_guarded(id, lease_id, "cli")
                        .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                }
            }

            "lease.acquire" => {
                let owner = req
                    .params
                    .get("owner")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let ttl_secs = req.params.get("ttl_secs").and_then(|v| v.as_u64());
                let target = if let Some(name) = req
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    (name, true)
                } else {
                    (
                        req.params.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                        false,
                    )
                };
                self.acquire_lease(target, owner, ttl_secs)
                    .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
            }

            "lease.heartbeat" => {
                let lease_id = req
                    .params
                    .get("lease_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let ttl_secs = req.params.get("ttl_secs").and_then(|v| v.as_u64());
                self.heartbeat_lease(lease_id, ttl_secs)
                    .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
            }

            "lease.release" => {
                let lease_id = req
                    .params
                    .get("lease_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                self.release_lease(lease_id)
            }

            "lease.status" => self.get_lease_status().map(|opt| {
                json!({
                    "ok": true,
                    "active": opt.is_some(),
                    "lease": opt,
                })
            }),

            "ui.activate" => {
                let activated = on_ui_activate();
                Ok(json!({ "ok": true, "activated": activated }))
            }

            other => Err(CoreError::new(
                ErrorCode::InvalidArgument,
                format!("拒绝未在白名单内的 IPC 方法：{other}"),
            )),
        };

        let response = match res {
            Ok(val) => IpcResponse::ok(req.request_id.clone(), val),
            Err(e) => IpcResponse::err(req.request_id.clone(), e.to_payload()),
        };
        if should_track {
            self.ipc_registry.finish(&req.request_id, &response);
        }
        response
    }

    fn require_brave_exe(&self) -> CoreResult<String> {
        let inst = self.get_brave_installation()?;
        inst.path.ok_or_else(|| {
            CoreError::new(
                ErrorCode::BraveNotFound,
                "未检测到本机官方 Brave 稳定版，请先安装 Brave 或在设置中手动选择 brave.exe。",
            )
        })
    }

    fn save_verified_session(
        &self,
        uuid: &str,
        proc: &BraveProcessInfo,
        cdp_port: u16,
        state: ProfileStatus,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let created = proc.creation_filetime.map(|v| v.to_string());
        let gen_id = self.db.get_session(uuid)?
            .filter(|s| (s.pid.is_none() && s.last_known_state == ProfileStatus::Starting)
                || (s.pid == Some(proc.pid) && s.process_created_at == created))
            .map(|s| s.generation_id)
            .unwrap_or_else(|| Uuid::new_v4().hyphenated().to_string());
        self.db.upsert_session(&SessionRow {
            profile_id: uuid.to_string(),
            generation_id: gen_id,
            pid: Some(proc.pid),
            process_created_at: proc.creation_filetime.map(|v| v.to_string()),
            executable_path: proc.exe_path.clone(),
            windows_session_id: Some(proc.session_id),
            cdp_port: Some(cdp_port),
            last_known_state: state,
            updated_at: now,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_offline_read_existing_data_db_without_storage_config() {
        let app_data = std::env::temp_dir().join(format!("bn-offline-read-{}", Uuid::new_v4()));
        fs::create_dir_all(&app_data).unwrap();

        // 1. 尚无数据库文件时：脱机读取返回空，且绝不自动新建空库文件
        let empty = CoreManager::read_offline_profiles_from_app_data(&app_data).unwrap();
        assert!(empty.is_empty());
        assert!(!app_data.join("browsernest.sqlite3").exists());

        // 2. 模拟备份恢复的 data\browsernest.sqlite3（无 storage-config.json）：
        //    程序可直接读出全部已有账号与绑定标签，绝不覆盖数据
        let db = Database::open(&app_data.join("browsernest.sqlite3")).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        let p = ProfileRow {
            id: Uuid::new_v4().hyphenated().to_string(),
            name: "矩阵-01".into(),
            name_key: "矩阵-01".into(),
            notes: Some("备份测试".into()),
            default_url: None,
            theme_color: Some("#E11D48".into()),
            locked: false,
            pinned: true,
            lifecycle: ProfileLifecycle::Creating,
            created_at: now.clone(),
            updated_at: now,
            last_opened_at: None,
            deleted_at: None,
            trash_dir_name: None,
        };
        let op = Uuid::new_v4().hyphenated().to_string();
        db.begin_create_profile(&p, &op).unwrap();
        db.commit_create_profile(&p.id, &op).unwrap();
        db.set_profile_pinned(&p.id, true).unwrap();
        db.replace_profile_accounts(&p.id, &[("抖音-01".into(), "抖音-01".into())])
            .unwrap();
        drop(db);

        let profiles = CoreManager::read_offline_profiles_from_app_data(&app_data).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "矩阵-01");
        assert_eq!(profiles[0].accounts, vec!["抖音-01".to_string()]);
        assert_eq!(profiles[0].notes.as_deref(), Some("备份测试"));
        assert!(profiles[0].pinned);

        let _ = fs::remove_dir_all(&app_data);
    }

    /// 测试辅助：基于当前临时目录的真实 NTFS 卷信息构建合法 VerifiedStorage（含 .browsernest-root.json），
    /// 使所有单元测试都在真实 `verify_online()` 开启的情况下运行。
    fn make_real_test_storage(
        app_data: &Path,
        data_root: &Path,
        installation_id: &str,
    ) -> VerifiedStorage {
        use crate::storage::{
            inspect_volume_for_path, RootMarker, StorageLocator, ROOT_MARKER_FILE,
        };
        fs::create_dir_all(app_data).unwrap();
        fs::create_dir_all(data_root.join("profiles")).unwrap();
        fs::create_dir_all(data_root.join("trash")).unwrap();
        fs::create_dir_all(data_root.join("backups")).unwrap();
        let marker = RootMarker {
            schema_version: 3,
            installation_id: installation_id.to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        fs::write(
            data_root.join(ROOT_MARKER_FILE),
            serde_json::to_string_pretty(&marker).unwrap(),
        )
        .unwrap();
        let vol = inspect_volume_for_path(data_root).unwrap();
        VerifiedStorage {
            app_data_dir: app_data.to_path_buf(),
            data_root: data_root.to_path_buf(),
            locator: StorageLocator {
                schema_version: 3,
                installation_id: installation_id.to_string(),
                data_root: data_root.to_string_lossy().to_string(),
                volume_guid: vol.volume_guid,
                volume_serial: vol.volume_serial,
            },
        }
    }

    #[test]
    fn test_error_recovery_lock_trash_precision_lease_and_ipc_dedup() {
        let base = std::env::temp_dir().join(format!("bn-mgr-sec-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let data_root = base.join("data_root");
        let storage = make_real_test_storage(&app_data, &data_root, "inst-sec-1");

        let mgr = CoreManager::new(storage.clone()).unwrap();
        let created = mgr
            .create_profile("主号-01", &["抖音-01".into()], None, Some("#E11D48"), true)
            .unwrap();
        let id = created.id.clone();

        // Bug 03：故障移除必须校验保护锁
        mgr.db.mark_profile_error(&id, None, "模拟故障").unwrap();
        let err_remove = mgr
            .resolve_error_profile(&id, ErrorProfileAction::Remove, true)
            .unwrap_err();
        assert_eq!(err_remove.code, ErrorCode::ProfileLocked);

        // Bug 02：目录移至回收站后，故障重试不得盲建空白目录
        let orig_dir = storage.profile_dir(&id);
        let trash_old = storage.trash_dir().join(&id);
        fs::rename(&orig_dir, &trash_old).unwrap();
        let err_retry = mgr
            .resolve_error_profile(&id, ErrorProfileAction::Retry, true)
            .unwrap_err();
        assert_eq!(err_retry.code, ErrorCode::StorageUnavailable);
        assert!(!orig_dir.exists());
        fs::rename(&trash_old, &orig_dir).unwrap();
        mgr.db.restore_profile_active(&id).unwrap();

        // Bug 08 & 09：AI 任务租约保护 + IPC request_id 幂等去重与查询
        let lease_req_id = Uuid::new_v4().hyphenated().to_string();
        let req1 = IpcRequest {
            version: PROTOCOL_VERSION,
            request_id: lease_req_id.clone(),
            method: "lease.acquire".into(),
            params: json!({ "name": "抖音-01", "owner": "agent-a", "ttl_secs": 120 }),
        };
        let resp1 = mgr.dispatch_ipc_request(req1.clone(), || false);
        assert!(resp1.error.is_none());
        let lease_id = resp1.result.as_ref().unwrap()["lease_id"]
            .as_str()
            .unwrap()
            .to_string();

        // 同一 request_id 重放直接命中缓存，不会报 ProfileBusy
        let resp1_dup = mgr.dispatch_ipc_request(req1, || false);
        assert!(resp1_dup.error.is_none());
        assert_eq!(
            resp1_dup.result.as_ref().unwrap()["lease_id"].as_str().unwrap(),
            lease_id
        );

        // request.status 可查回已缓存响应
        let status_resp = mgr.dispatch_ipc_request(
            IpcRequest {
                version: PROTOCOL_VERSION,
                request_id: Uuid::new_v4().hyphenated().to_string(),
                method: "request.status".into(),
                params: json!({ "request_id": lease_req_id }),
            },
            || false,
        );
        assert_eq!(status_resp.result.unwrap()["found"], json!(true));

        // 租约有效期内，另一个任务无法抢占租约或未带 lease_id 删除
        let err_lease2 = mgr
            .acquire_lease(("抖音-01", true), "agent-b", Some(60))
            .unwrap_err();
        assert_eq!(err_lease2.code, ErrorCode::ProfileBusy);
        mgr.release_lease(&lease_id).unwrap();

        // Bug 04：回收站存在旧副本 `<uuid>` 时，删除写入带时间戳的新目录名，恢复必须精准恢复新版而非旧版
        mgr.update_profile(&id, "主号-01", &["抖音-01".into()], None, None, false)
            .unwrap();
        fs::create_dir_all(storage.trash_dir().join(&id)).unwrap();
        fs::write(storage.trash_dir().join(&id).join("marker.txt"), b"OLD_STALE").unwrap();
        fs::write(storage.profile_dir(&id).join("marker.txt"), b"NEW_LATEST").unwrap();

        let del = mgr.delete_profile(&id, true).unwrap();
        assert_ne!(
            PathBuf::from(&del.trash_path)
                .file_name()
                .unwrap()
                .to_string_lossy(),
            id
        );
        let restored = mgr.restore_trashed_profile(&id).unwrap();
        assert!(restored.ok);
        assert_eq!(
            fs::read(storage.profile_dir(&id).join("marker.txt")).unwrap(),
            b"NEW_LATEST"
        );

        // Bug 05：模拟回收站恢复在 rename 后崩溃（磁盘在 profiles，DB 仍是 deleted + pending restore_trash），重启自动协调完成恢复
        let del2 = mgr.delete_profile(&id, true).unwrap();
        let trash_name2 = PathBuf::from(&del2.trash_path)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let crash_op = Uuid::new_v4().hyphenated().to_string();
        mgr.db
            .begin_restore_trash_profile(&id, &crash_op, &trash_name2)
            .unwrap();
        fs::rename(storage.trash_dir().join(&trash_name2), storage.profile_dir(&id)).unwrap();
        drop(mgr);

        let mgr_restarted = CoreManager::new(storage).unwrap();
        let recovered = mgr_restarted.db.get_profile(&id).unwrap().unwrap();
        assert_eq!(recovered.lifecycle, ProfileLifecycle::Active);
        assert!(mgr_restarted
            .db
            .list_pending_operations_for_profile(&id)
            .unwrap()
            .is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_round3_lease_slot_guard_persistence_purged_snapshot_crash_and_missing_dir_restore() {
        let base = std::env::temp_dir().join(format!("bn-r3-test-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let data_root = base.join("data_root");
        let storage = make_real_test_storage(&app_data, &data_root, "inst-r3-1");

        let mgr = CoreManager::new(storage.clone()).unwrap();
        let p_a = mgr
            .create_profile("账号A", &["抖音-A".into()], Some("备注A"), None, false)
            .unwrap();
        let p_b = mgr
            .create_profile("账号B", &["抖音-B".into()], Some("备注B"), None, false)
            .unwrap();

        // Bug 01 & 07 & 10：申请 A 租约（不启动浏览器），任务 B 企图打开 B 必须被拦；status 绝不泄露 lease_id；改标签被拦
        let lease = mgr
            .acquire_lease((&p_a.id, false), "agent-alpha", Some(120))
            .unwrap();
        let pub_status = mgr.dispatch_ipc_request(
            IpcRequest {
                version: PROTOCOL_VERSION,
                request_id: Uuid::new_v4().hyphenated().to_string(),
                method: "lease.status".into(),
                params: json!({}),
            },
            || false,
        );
        let pub_str = serde_json::to_string(&pub_status).unwrap();
        assert!(!pub_str.contains(&lease.lease_id));

        let err_open_b = mgr.open_profile(&p_b.id).unwrap_err();
        assert_eq!(err_open_b.code, ErrorCode::ProfileBusy);
        assert!(
            !serde_json::to_string(&err_open_b.details)
                .unwrap()
                .contains(&lease.lease_id)
        );

        let err_edit_a = mgr
            .update_profile(&p_a.id, "账号A改", &["抖音-A2".into()], None, None, false)
            .unwrap_err();
        assert_eq!(err_edit_a.code, ErrorCode::ProfileBusy);

        // Bug 08：模拟核心重启，持久化租约依然有效
        drop(mgr);
        let mgr = CoreManager::new(storage.clone()).unwrap();
        assert!(mgr.get_lease_status().unwrap().is_some());
        assert_eq!(mgr.open_profile(&p_b.id).unwrap_err().code, ErrorCode::ProfileBusy);
        mgr.release_lease(&lease.lease_id).unwrap();

        // Bug 09：同 request_id 发不同方法必须被拒绝
        let rid = Uuid::new_v4().hyphenated().to_string();
        let _ = mgr.dispatch_ipc_request(
            IpcRequest {
                version: PROTOCOL_VERSION,
                request_id: rid.clone(),
                method: "lease.acquire".into(),
                params: json!({ "id": p_a.id, "owner": "agent-c", "ttl_secs": 60 }),
            },
            || false,
        );
        let mismatch = mgr.dispatch_ipc_request(
            IpcRequest {
                version: PROTOCOL_VERSION,
                request_id: rid.clone(),
                method: "profile.close".into(),
                params: json!({ "id": p_a.id }),
            },
            || false,
        );
        assert_eq!(mismatch.error.unwrap().code, ErrorCode::InvalidArgument);
        let st = mgr.dispatch_ipc_request(
            IpcRequest {
                version: PROTOCOL_VERSION,
                request_id: Uuid::new_v4().hyphenated().to_string(),
                method: "request.status".into(),
                params: json!({ "request_id": rid }),
            },
            || false,
        );
        assert_eq!(st.result.unwrap()["state"], json!("completed"));
        // 清理 agent-c 租约
        let cur_lease_raw = mgr.db.get_setting("active_task_lease_v1").unwrap().unwrap();
        let cur_lease_id = serde_json::from_str::<Value>(&cur_lease_raw).unwrap()["lease_id"]
            .as_str()
            .unwrap()
            .to_string();
        mgr.release_lease(&cur_lease_id).unwrap();

        // Bug 12 & 13 & 23：备份 → 删除原 user-data → 从备份重建恢复 → 原子上锁 → 禁止清快照
        let backup = mgr.backup_profile(&p_a.id).unwrap();
        let ud_a = storage.profile_user_data_dir(&p_a.id);
        fs::remove_dir_all(&ud_a).unwrap();
        assert!(!ud_a.exists());
        let restored_bk = mgr
            .restore_profile_from_backup(&p_a.id, Path::new(&backup.backup_path))
            .unwrap();
        assert!(restored_bk.restored_files >= 1);
        assert!(ud_a.join("Default").join("Preferences").is_file());

        // 再恢复一次制造保底快照，再原子上锁，验证 Bug 13 & 23
        let _ = mgr
            .restore_profile_from_backup(&p_a.id, Path::new(&backup.backup_path))
            .unwrap();
        let snaps = mgr.list_profile_rollback_snapshots(&p_a.id).unwrap();
        assert!(!snaps.is_empty());
        mgr.set_profile_locked(&p_a.id, true).unwrap();
        let row_after_lock = mgr.db.get_profile(&p_a.id).unwrap().unwrap();
        assert!(row_after_lock.locked);
        assert_eq!(row_after_lock.notes.as_deref(), Some("备注A"));
        assert_eq!(
            mgr.purge_profile_rollback_snapshot(&p_a.id, &snaps[0].snapshot_name, true)
                .unwrap_err()
                .code,
            ErrorCode::ProfileLocked
        );

        // Bug 03：模拟快照切换在移动原 user-data 后崩溃，重启核心自动把备份移回 user-data
        let crash_backup = format!(".user-data-rollback-{}", Uuid::new_v4());
        let crash_op = Uuid::new_v4().hyphenated().to_string();
        mgr.db
            .begin_swap_snapshot(
                &p_a.id,
                &crash_op,
                &json!({ "snapshot_name": snaps[0].snapshot_name, "backup_name": crash_backup }).to_string(),
            )
            .unwrap();
        fs::rename(&ud_a, storage.profile_dir(&p_a.id).join(&crash_backup)).unwrap();
        assert!(!ud_a.exists());
        drop(mgr);

        let mgr = CoreManager::new(storage.clone()).unwrap();
        assert!(ud_a.join("Default").join("Preferences").is_file());
        assert!(mgr.db.list_pending_operations_for_profile(&p_a.id).unwrap().is_empty());

        // Bug 04：永久清理回收站后转为 purged，即使磁盘存在旧同 UUID 副本也绝不再复活
        fs::create_dir_all(storage.trash_dir().join(&p_b.id)).unwrap();
        let _ = mgr.delete_profile(&p_b.id, true).unwrap();
        let _ = mgr.purge_trashed_profile(&p_b.id, true).unwrap();
        let row_b = mgr.db.get_profile(&p_b.id).unwrap().unwrap();
        assert_eq!(row_b.lifecycle, ProfileLifecycle::Purged);
        let trash_list = mgr.list_trash_profiles().unwrap();
        assert!(!trash_list.iter().any(|t| t.id == p_b.id));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_round4_storage_offline_guard_pagination_future_schema_and_instance_isolation() {
        use crate::storage::{instance_path_fingerprint, ROOT_MARKER_FILE};

        let base = std::env::temp_dir().join(format!("bn-r4-test-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let data_root = base.join("data_root");
        let storage = make_real_test_storage(&app_data, &data_root, "inst-r4-1");
        let mgr = CoreManager::new(storage.clone()).unwrap();

        // Bug 02：不同便携安装目录必须生成不同的实例指纹
        assert_ne!(
            instance_path_fingerprint(&base.join("install_prod").join("data")),
            instance_path_fingerprint(&base.join("install_test").join("data"))
        );

        // Bug 09：分页与关键词过滤
        for idx in 1..=5 {
            let label = if idx <= 3 {
                format!("小红书-0{idx}")
            } else {
                format!("抖音-0{idx}")
            };
            mgr.create_profile(&format!("矩阵-0{idx}"), &[label], None, None, false)
                .unwrap();
        }
        let page1 = mgr
            .list_cli_profiles_filtered(Some(1), Some(2), None)
            .unwrap();
        assert_eq!(page1.len(), 2);
        let xhs_only = mgr
            .list_cli_profiles_filtered(None, None, Some("小红书"))
            .unwrap();
        assert_eq!(xhs_only.len(), 3);

        // Bug 01 & 12：模拟运行期间存储根标识消失（磁盘掉线/盘符被替换），立即反映离线并阻断写操作
        assert!(mgr.get_storage_info().unwrap().storage_online);
        let marker_file = data_root.join(ROOT_MARKER_FILE);
        let saved_marker = fs::read(&marker_file).unwrap();
        fs::remove_file(&marker_file).unwrap();
        assert!(!mgr.get_storage_info().unwrap().storage_online);
        assert_eq!(
            mgr.create_profile("离线新建", &[], None, None, false)
                .unwrap_err()
                .code,
            ErrorCode::StorageIdMismatch
        );
        fs::write(&marker_file, saved_marker).unwrap();
        assert!(mgr.get_storage_info().unwrap().storage_online);

        // Bug 13：拒绝打开高于当前支持版本的未来数据库 schema
        let future_db = base.join("future.sqlite3");
        {
            let conn = rusqlite::Connection::open(&future_db).unwrap();
            conn.pragma_update(None, "user_version", 99).unwrap();
        }
        assert_eq!(
            Database::open(&future_db).err().unwrap().code,
            ErrorCode::IncompatibleProtocol
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_round6_recovery_isolation_error_backup_rescue_pagination_and_readonly_offline() {
        let base = std::env::temp_dir().join(format!("bn-r6-test-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let data_root = base.join("data_root");
        let storage = make_real_test_storage(&app_data, &data_root, "inst-r6-1");
        let mgr = CoreManager::new(storage.clone()).unwrap();

        // 1. Bug 02：删除「小红书-01」(A) → 新建同名活动环境(B) → 注入 A 的 restore_trash 源/目标同时存在冲突 → 重启核心必须成功不崩
        let p_a = mgr
            .create_profile("小红书-01", &["矩阵-A".into()], None, None, false)
            .unwrap();
        mgr.delete_profile(&p_a.id, true).unwrap();
        let p_b = mgr
            .create_profile("小红书-01", &["矩阵-B".into()], None, None, false)
            .unwrap();

        let trash_name_a = mgr
            .db
            .get_profile(&p_a.id)
            .unwrap()
            .unwrap()
            .trash_dir_name
            .unwrap();
        let conflict_op = Uuid::new_v4().hyphenated().to_string();
        mgr.db
            .begin_restore_trash_profile(&p_a.id, &conflict_op, &trash_name_a)
            .unwrap();
        // 制造源（trash）与目标（profiles）同时存在
        fs::create_dir_all(storage.profile_dir(&p_a.id)).unwrap();
        drop(mgr);

        // 重建核心不能因 UNIQUE constraint failed 崩溃
        let mgr = CoreManager::new(storage.clone()).unwrap();
        let live_after_restart = mgr.list_profiles().unwrap();
        assert!(live_after_restart.iter().any(|p| p.id == p_b.id));
        let row_a_after = mgr.db.get_profile(&p_a.id).unwrap().unwrap();
        assert_eq!(row_a_after.lifecycle, ProfileLifecycle::Deleted);
        let ops_a = mgr.db.list_pending_operations_for_profile(&p_a.id).unwrap();
        assert!(ops_a.iter().any(|op| op.last_error.is_some()));

        // 2. Bug 04：回收站单条异常隔离（A 异常 + C 正常，list_trash_profiles 返回 2 条且 C 正常可用）
        let p_c = mgr
            .create_profile("正常回收环境", &[], None, None, false)
            .unwrap();
        mgr.delete_profile(&p_c.id, true).unwrap();
        let trash_items = mgr.list_trash_profiles().unwrap();
        let item_a = trash_items.iter().find(|t| t.id == p_a.id).unwrap();
        let item_c = trash_items.iter().find(|t| t.id == p_c.id).unwrap();
        assert!(!item_a.healthy);
        assert!(item_a.error_message.is_some());
        assert!(item_c.healthy);
        assert!(item_c.error_message.is_none());

        // 3. Bug 01：故障环境允许同 UUID 有效冷备份自救并自动恢复为 Active
        let backup_b = mgr.backup_profile(&p_b.id).unwrap();
        mgr.db
            .mark_profile_error(&p_b.id, None, "模拟 Preferences 损坏故障")
            .unwrap();
        let ud_b = storage.profile_user_data_dir(&p_b.id);
        fs::remove_dir_all(&ud_b).unwrap();
        let rescued = mgr
            .restore_profile_from_backup(&p_b.id, Path::new(&backup_b.backup_path))
            .unwrap();
        assert!(rescued.restored_files >= 1);
        assert_eq!(
            mgr.db.get_profile(&p_b.id).unwrap().unwrap().lifecycle,
            ProfileLifecycle::Active
        );
        assert!(ud_b.join("Default").join("Preferences").is_file());

        // 4. Bug 13：租约保护期内清理缓存被拦截为 ProfileBusy
        let lease = mgr.acquire_lease((&p_b.id, false), "agent-r6", Some(60)).unwrap();
        assert_eq!(
            mgr.clear_profile_cache(&p_b.id).unwrap_err().code,
            ErrorCode::ProfileBusy
        );
        mgr.release_lease(&lease.lease_id).unwrap();

        // 5. Bug 05 & 06：稳定 UUID 分页不受翻页期间 touch_last_opened 影响，且含 generation_id 字段
        let p_d = mgr.create_profile("分页-D", &[], None, None, false).unwrap();
        let p_e = mgr.create_profile("分页-E", &[], None, None, false).unwrap();
        let page1 = mgr.list_cli_profiles_filtered(Some(1), Some(2), None).unwrap();
        // 翻页期间变更某条记录的 last_opened_at
        mgr.db.touch_last_opened(&p_e.id).unwrap();
        let page2 = mgr.list_cli_profiles_filtered(Some(2), Some(2), None).unwrap();
        let mut ids: Vec<String> = page1.iter().chain(page2.iter()).map(|x| x.id.clone()).collect();
        let total = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), total, "分页结果不应因 last_opened_at 变化出现重复");
        assert!(ids.contains(&p_b.id) && ids.contains(&p_d.id) && ids.contains(&p_e.id));
        assert!(page1.iter().all(|x| x.generation_id.is_none()));

        // 6. Bug 14：脱机纯只读查询绝不改写数据库文件（只读文件属性下仍可读取）
        drop(mgr);
        let db_file = app_data.join("browsernest.sqlite3");
        let mut perms = fs::metadata(&db_file).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&db_file, perms).unwrap();
        let offline_profiles = CoreManager::read_offline_profiles_from_app_data(&app_data).unwrap();
        assert!(offline_profiles.len() >= 3);
        let _offline_logs =
            CoreManager::read_offline_activity_logs_from_app_data(&app_data, 10).unwrap();
        // 恢复写权限便于清理临时目录
        let mut perms = fs::metadata(&db_file).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(&db_file, perms).unwrap();

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_round7_security_online_guard_purged_lifecycle_and_snapshot_isolation() {
        use crate::storage::{to_extended_path, ROOT_MARKER_FILE};
        use std::io::Write;

        // 1. to_extended_path 兼容 UNC 与相对路径
        assert_eq!(
            to_extended_path(Path::new(r"\\server\share\backup.zip")),
            PathBuf::from(r"\\?\UNC\server\share\backup.zip")
        );
        let rel_ext = to_extended_path(Path::new(r".\foo\bar.zip"));
        assert!(rel_ext.to_string_lossy().starts_with(r"\\?\"));
        assert!(!rel_ext.to_string_lossy().contains(r"\.\"));

        let base = std::env::temp_dir().join(format!("bn-r7-test-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let data_root = base.join("data_root");
        let storage = make_real_test_storage(&app_data, &data_root, "inst-r7-1");
        let mgr = CoreManager::new(storage.clone()).unwrap();

        let p1 = mgr
            .create_profile("环境-R7-1", &[], None, None, false)
            .unwrap();
        let p2 = mgr
            .create_profile("环境-R7-2", &[], None, None, false)
            .unwrap();

        // 2. 大小写清单 .BROWSERNEST-BACKUP.JSON 即使开启 allow_legacy_without_manifest 也不可绕过 profile_id 校验
        let spoof_zip = base.join("spoof-upper-manifest.zip");
        {
            let file = fs::File::create(&spoof_zip).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file(".BROWSERNEST-BACKUP.JSON", opts).unwrap();
            zip.write_all(
                json!({
                    "version": 2,
                    "profile_id": p2.id,
                    "created_at": "2026-01-01T00:00:00Z",
                    "file_count": 1,
                    "key_sha256": {}
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
            zip.start_file("Default/Preferences", opts).unwrap();
            zip.write_all(br#"{"profile":{"name":"spoof"}}"#).unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(
            mgr.restore_profile_from_backup_with_options(&p1.id, &spoof_zip, true)
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );

        // 3. Error 环境禁止走普通 delete_profile 与 clear_profile_cache
        mgr.db
            .mark_profile_error(&p1.id, None, "模拟故障态")
            .unwrap();
        assert_eq!(
            mgr.delete_profile(&p1.id, true).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            mgr.clear_profile_cache(&p1.id).unwrap_err().code,
            ErrorCode::InvalidArgument
        );

        // 4. 存储根离线时 resolve_error_profile / backup_profile / update_profile 全部拒绝写操作
        let marker = data_root.join(ROOT_MARKER_FILE);
        let saved_marker = fs::read(&marker).unwrap();
        fs::remove_file(&marker).unwrap();
        assert_eq!(
            mgr.resolve_error_profile(&p1.id, ErrorProfileAction::Remove, true)
                .unwrap_err()
                .code,
            ErrorCode::StorageIdMismatch
        );
        assert_eq!(
            mgr.backup_profile(&p2.id).unwrap_err().code,
            ErrorCode::StorageIdMismatch
        );
        assert_eq!(
            mgr.update_profile(&p2.id, "离线改名", &[], None, None, false)
                .unwrap_err()
                .code,
            ErrorCode::StorageIdMismatch
        );
        fs::write(&marker, saved_marker).unwrap();

        // 5. purged 终态禁止 set_profile_pinned，且 mark_profile_purged 清理 pending_operations
        mgr.delete_profile(&p2.id, true).unwrap();
        mgr.purge_trashed_profile(&p2.id, true).unwrap();
        assert_eq!(
            mgr.set_profile_pinned(&p2.id, true).unwrap_err().code,
            ErrorCode::ProfileNotFound
        );
        assert!(mgr
            .db
            .list_pending_operations_for_profile(&p2.id)
            .unwrap()
            .is_empty());

        // 6. CoreManager::new 遇到某环境存在多个中断恢复候选目录时隔离为 Error，绝不阻断核心启动
        let p3 = mgr
            .create_profile("环境-R7-3", &[], None, None, false)
            .unwrap();
        let p3_ud = storage.profile_user_data_dir(&p3.id);
        let p3_dir = storage.profile_dir(&p3.id);
        fs::remove_dir_all(&p3_ud).unwrap();
        for _ in 0..2 {
            let txid = Uuid::new_v4().hyphenated().to_string();
            let rb = p3_dir.join(format!(".user-data-rollback-{txid}"));
            let stg = p3_dir.join(format!(".restore-staging-{txid}"));
            fs::create_dir_all(rb.join("Default")).unwrap();
            fs::write(rb.join("Default").join("Preferences"), "{}").unwrap();
            fs::create_dir_all(&stg).unwrap();
        }
        drop(mgr);

        let mgr = CoreManager::new(storage.clone()).unwrap();
        assert_eq!(
            mgr.db.get_profile(&p3.id).unwrap().unwrap().lifecycle,
            ProfileLifecycle::Error
        );

        let _ = fs::remove_dir_all(&base);
    }
}
