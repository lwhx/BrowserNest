//! 核心业务调度器：统一管理环境增删改查、单开互斥启动、受控 CDP 探活、优雅关闭、回收站与快捷方式。

use crate::brave::{
    detect_brave, seed_brave_preferences, update_stopped_profile_preferences,
    validate_brave_executable,
};
use crate::cdp::{build_cdp_url, find_available_cdp_port, probe_verified_cdp_version};
use crate::db::{Database, ProfileRow, SessionRow};
use crate::error::{CoreError, CoreResult};
use crate::process::{
    activate_window, current_windows_session_id, enumerate_current_session_brave_processes,
    find_main_processes_for_profile, find_visible_top_level_windows, send_graceful_close_to_pid,
    spawn_detached_no_inherit, BraveProcessInfo,
};
use crate::storage::{
    check_no_reparse_points_in_ancestors, get_free_space_bytes, normalize_path_for_compare,
    to_extended_path, VerifiedStorage,
};
use crate::system::{
    backup_user_data_to_zip, build_backup_filename, clear_brave_regenerable_cache,
    compute_dir_size_bytes, create_brave_desktop_shortcut, get_auto_start_enabled,
    recover_interrupted_restore, restore_user_data_from_zip, set_auto_start_enabled,
};
use crate::validation::{
    validate_and_normalize_name, validate_cdp_port, validate_optional_notes,
    validate_optional_theme_color, validate_uuid,
};
use browsernest_protocol::{
    ActivityLogEntry, BackupRestoreResult, BackupResult, BraveInstallation, CacheCleanResult,
    CliProfileSummary, CloseResult, DeleteResult, ErrorCode, ErrorProfileAction, IpcRequest,
    IpcResponse, OpenAction, OpenResult, ProfileDetail, ProfileLifecycle, ProfileStatus,
    PurgeResult, RestoreResult, StorageInfo, TrashedProfile, CDP_LOOPBACK_HOST, MAX_LIST_PROFILES,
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
        let mgr = Self {
            storage,
            db,
            op_lock: Mutex::new(()),
            size_cache: Mutex::new(HashMap::new()),
        };
        mgr.recover_pending_operations()?;
        for row in mgr.db.list_active_profiles()? {
            let dir = mgr.storage.profile_user_data_dir(&row.id);
            if !dir.exists() {
                let all = enumerate_current_session_brave_processes()?;
                let (running, unknown) = mgr.has_any_process_using_profile(&all, &dir);
                if !running && !unknown {
                    recover_interrupted_restore(&dir)?;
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

    /// 启动时检查并恢复未完成的新建/删除操作（崩溃一致性保障）
    fn recover_pending_operations(&self) -> CoreResult<()> {
        let pending = self.db.list_pending_operations()?;
        if pending.is_empty() {
            return Ok(());
        }

        let all_brave = enumerate_current_session_brave_processes()?;
        for op in pending {
            let Some(profile) = self.db.get_profile(&op.profile_id)? else {
                continue;
            };
            let profile_dir = self.storage.profile_dir(&profile.id);
            let ext_profile_dir = to_extended_path(&profile_dir);

            match op.kind.as_str() {
                "create" => {
                    let user_data = self.storage.profile_user_data_dir(&profile.id);
                    let downloads = self.storage.profile_downloads_dir(&profile.id);
                    if op.phase == "prefs_seeded" && user_data.exists() && downloads.exists() {
                        let _ = self.db.commit_create_profile(&profile.id, &op.operation_id);
                    } else if !ext_profile_dir.exists() {
                        let _ = self
                            .db
                            .rollback_create_profile(&profile.id, &op.operation_id);
                    } else {
                        let _ = self.db.mark_profile_error(
                            &profile.id,
                            Some(&op.operation_id),
                            "上次新建环境被意外中断，已保留磁盘目录，请在列表中点击重试或人工移除。",
                        );
                    }
                }
                "delete" => {
                    let trash_dir = op
                        .target_path
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(PathBuf::from)
                        .unwrap_or_else(|| self.storage.profile_trash_dir(&profile.id));
                    let ext_trash = to_extended_path(&trash_dir);
                    if !ext_profile_dir.exists() && ext_trash.exists() {
                        let _ = self.db.commit_delete_profile(&profile.id, &op.operation_id);
                    } else if ext_profile_dir.exists() && !ext_trash.exists() {
                        let (matched, denied) = find_main_processes_for_profile(
                            &all_brave,
                            &self.storage.profile_user_data_dir(&profile.id),
                        );
                        if matched.is_empty() && !denied {
                            let _ = self.db.restore_profile_active(&profile.id);
                        } else {
                            let _ = self.db.mark_profile_error(
                                &profile.id,
                                Some(&op.operation_id),
                                "上次删除操作中断且目录状态需人工确认。",
                            );
                        }
                    } else {
                        let _ = self.db.mark_profile_error(
                            &profile.id,
                            Some(&op.operation_id),
                            "上次删除操作中断，源目录与回收目录状态冲突，已停止破坏性操作。",
                        );
                    }
                }
                _ => {}
            }
        }
        Ok(())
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
        let target_norm = normalize_path_for_compare(user_data_dir);
        let mut any_denied = false;
        for proc in all_brave {
            if proc.access_denied {
                any_denied = true;
                continue;
            }
            if let Some(ref ud) = proc.user_data_dir {
                if normalize_path_for_compare(Path::new(ud)) == target_norm {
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
                last_error,
            });
        }
        Ok(out)
    }

    /// 脱机读取 `<exe目录>\data\browsernest.sqlite3` 中已有的账号环境（仅在数据库文件已存在时读取，绝不新建或覆盖）
    pub fn read_offline_profiles_from_app_data(
        app_data_dir: &Path,
    ) -> CoreResult<Vec<ProfileDetail>> {
        let db_path = app_data_dir.join("browsernest.sqlite3");
        if !db_path.exists() || !db_path.is_file() {
            return Ok(Vec::new());
        }
        let db = Database::open(&db_path)?;
        let rows = db.list_live_profiles()?;
        let mut accounts_map = db.list_all_accounts_map()?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let last_error = if row.lifecycle == ProfileLifecycle::Error {
                db.get_latest_error_for_profile(&row.id)?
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
                last_error,
            });
        }
        Ok(out)
    }

    /// 脱机读取 `<exe目录>\data\browsernest.sqlite3` 中已有的活动记录（仅在数据库文件已存在时读取，绝不新建或覆盖）
    pub fn read_offline_activity_logs_from_app_data(
        app_data_dir: &Path,
        limit: usize,
    ) -> CoreResult<Vec<ActivityLogEntry>> {
        let db_path = app_data_dir.join("browsernest.sqlite3");
        if !db_path.exists() || !db_path.is_file() {
            return Ok(Vec::new());
        }
        let db = Database::open(&db_path)?;
        db.list_activity_logs(limit)
    }

    /// 列出全部活动环境精简信息（供 CLI `list` 使用，严格受 2000 条上限保护）
    pub fn list_cli_profiles(&self) -> CoreResult<Vec<CliProfileSummary>> {
        let rows = self.db.list_active_profiles()?;
        if rows.len() > MAX_LIST_PROFILES {
            return Err(CoreError::new(
                ErrorCode::ResponseTooLarge,
                format!("活动环境数量超过单次列表上限（{MAX_LIST_PROFILES}）。"),
            ));
        }
        let mut accounts_map = self.db.list_all_accounts_map()?;
        let all_brave = enumerate_current_session_brave_processes()?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let snap = self.inspect_profile_runtime(&row, &all_brave);
            let accounts = accounts_map.remove(&row.id).unwrap_or_default();
            out.push(CliProfileSummary {
                id: row.id,
                name: row.name,
                status: snap.status,
                accounts,
                matched_by: None,
                notes: row.notes,
                cdp_url: snap.cdp_url,
                ws_endpoint: snap.ws_endpoint,
            });
        }
        Ok(out)
    }

    /// 按完整规范化名称或绑定的账号标签（如 `抖音-01`、`小红书-01`）精确反查唯一活动浏览器环境
    pub fn resolve_profile(&self, exact_name: &str) -> CoreResult<CliProfileSummary> {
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
                Ok(CliProfileSummary {
                    id: row.id.clone(),
                    name: row.name.clone(),
                    status: snap.status,
                    accounts,
                    matched_by: Some((*matched_by).to_string()),
                    notes: row.notes.clone(),
                    cdp_url: snap.cdp_url,
                    ws_endpoint: snap.ws_endpoint,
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
        Ok(CliProfileSummary {
            id: row.id,
            name: row.name,
            status: snap.status,
            accounts,
            matched_by: None,
            notes: row.notes,
            cdp_url: snap.cdp_url,
            ws_endpoint: snap.ws_endpoint,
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
            last_error: None,
        })
    }

    /// 更新环境元信息（改名、账号标签列表、备注、主题色、锁定状态；绝不改动 UUID 与物理目录）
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

        let uuid = validate_uuid(raw_uuid)?;
        let (name, name_key) = validate_and_normalize_name(raw_name)?;
        let notes = validate_optional_notes(raw_notes)?;
        let theme_color = validate_optional_theme_color(raw_theme_color)?;

        let existing = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
        })?;
        if existing.lifecycle == ProfileLifecycle::Deleted {
            return Err(
                CoreError::new(ErrorCode::ProfileNotFound, "指定环境已删除。").with_id(&uuid),
            );
        }
        if let Some(owner) = self.db.find_identifier_conflict(&name_key, Some(&uuid))? {
            return Err(CoreError::new(
                ErrorCode::InvalidName,
                format!("名称「{name}」已被环境「{owner}」的名称或账号标签占用。"),
            ));
        }

        let accounts = self.validate_and_check_accounts(raw_accounts, Some(&uuid))?;

        self.db.update_profile_and_accounts(
            &uuid, &name, &name_key, notes.as_deref(), theme_color.as_deref(), locked, &accounts,
        )?;

        let all_brave = enumerate_current_session_brave_processes()?;
        let updated_row = self.db.get_profile(&uuid)?.unwrap();
        let snap = self.inspect_profile_runtime(&updated_row, &all_brave);
        if snap.status == ProfileStatus::Stopped {
            let _ = update_stopped_profile_preferences(
                &self.storage.profile_user_data_dir(&uuid),
                &name,
                theme_color.as_deref(),
            );
        }

        let account_labels = accounts.into_iter().map(|(l, _)| l).collect();
        let size_bytes = compute_dir_size_bytes(&self.storage.profile_dir(&uuid));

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
            last_error: None,
        })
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

        let uuid = validate_uuid(raw_uuid)?;
        let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
        })?;
        if row.lifecycle == ProfileLifecycle::Deleted {
            return Err(
                CoreError::new(ErrorCode::ProfileNotFound, "指定环境已被删除。").with_id(&uuid),
            );
        }
        if row.locked {
            return Err(CoreError::new(
                ErrorCode::ProfileLocked,
                format!("环境「{}」已开启防误删保护锁，请先解锁后再删除。", row.name),
            )
            .with_id(&uuid));
        }

        let profile_dir = self.storage.profile_dir(&uuid);
        let user_data_dir = self.storage.profile_user_data_dir(&uuid);
        check_no_reparse_points_in_ancestors(&profile_dir)?;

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
        let mut trash_dir = self.storage.profile_trash_dir(&uuid);
        if to_extended_path(&trash_dir).exists() {
            trash_dir = self
                .storage
                .trash_dir()
                .join(format!("{}-{}", uuid, chrono::Utc::now().timestamp()));
        }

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
        self.db.commit_delete_profile(&uuid, &op_id)?;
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

    /// 定位指定 UUID 在 `trash\` 下的真实回收目录（匹配 `<uuid>` 或 `<uuid>-*`）
    fn find_trash_dir_for_uuid(&self, uuid: &str) -> Option<(String, PathBuf)> {
        let trash_root = self.storage.trash_dir();
        let exact = trash_root.join(uuid);
        if to_extended_path(&exact).is_dir() {
            return Some((uuid.to_string(), exact));
        }
        let prefix = format!("{uuid}-");
        let entries = fs::read_dir(to_extended_path(&trash_root)).ok()?;
        let mut matches: Vec<(String, PathBuf)> = entries
            .flatten()
            .filter_map(|e| {
                let fname = e.file_name().to_string_lossy().to_string();
                if fname.starts_with(&prefix) && e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    Some((fname.clone(), trash_root.join(fname)))
                } else {
                    None
                }
            })
            .collect();
        matches.sort_by(|a, b| b.0.cmp(&a.0));
        matches.into_iter().next()
    }

    /// 列出回收站中可恢复或可彻底清理的环境目录
    pub fn list_trash_profiles(&self) -> CoreResult<Vec<TrashedProfile>> {
        let deleted_rows = self.db.list_deleted_profiles()?;
        let mut out = Vec::new();
        for row in deleted_rows {
            if let Some((dir_name, full_path)) = self.find_trash_dir_for_uuid(&row.id) {
                let size_bytes = compute_dir_size_bytes(&full_path);
                out.push(TrashedProfile {
                    id: row.id,
                    name: row.name,
                    notes: row.notes,
                    deleted_at: row.deleted_at,
                    trash_dir_name: dir_name,
                    trash_path: full_path.to_string_lossy().to_string(),
                    size_bytes,
                });
            }
        }
        Ok(out)
    }

    /// 从本地回收站恢复指定环境（若原名被占用自动附加 `-恢复` 后缀，保留原 UUID 与完整登录数据）
    pub fn restore_trashed_profile(&self, raw_uuid: &str) -> CoreResult<RestoreResult> {
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;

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

        let (_, trash_path) = self.find_trash_dir_for_uuid(&uuid).ok_or_else(|| {
            CoreError::new(
                ErrorCode::StorageUnavailable,
                "回收目录中已不存在该环境的磁盘文件，无法恢复。",
            )
            .with_id(&uuid)
        })?;

        check_no_reparse_points_in_ancestors(&trash_path)?;
        let target_profile_dir = self.storage.profile_dir(&uuid);
        if to_extended_path(&target_profile_dir).exists() {
            return Err(CoreError::new(
                ErrorCode::StorageError,
                "目标活动目录已存在，无法覆盖恢复。",
            )
            .with_id(&uuid));
        }

        // 若原名或账号标签已被其他活动环境占用，安全避免冲突
        let mut final_name = row.name.clone();
        let mut final_key = row.name_key.clone();
        let mut renamed = false;
        if self.db.find_identifier_conflict(&final_key, Some(&uuid))?.is_some() {
            let base: String = row.name.chars().take(65).collect();
            for idx in 1..=99 {
                let candidate = if idx == 1 {
                    format!("{base}-恢复")
                } else {
                    format!("{base}-恢复{idx}")
                };
                if let Ok((n, k)) = validate_and_normalize_name(&candidate) {
                    if self.db.find_identifier_conflict(&k, Some(&uuid))?.is_none() {
                        final_name = n;
                        final_key = k;
                        renamed = true;
                        break;
                    }
                }
            }
        }

        if self.db.find_identifier_conflict(&final_key, Some(&uuid))?.is_some() {
            return Err(CoreError::new(ErrorCode::InvalidName, "找不到可用的恢复名称，原回收站数据未移动。"));
        }
        // 过滤掉恢复期间已被其他活动环境占用的旧账号标签，防串号
        let old_labels = self.db.list_accounts_for_profile(&uuid)?;
        let mut kept_accounts = Vec::new();
        for lbl in old_labels {
            if let Ok((n, k)) = validate_and_normalize_name(&lbl) {
                if self.db.find_identifier_conflict(&k, Some(&uuid))?.is_none() {
                    kept_accounts.push((n, k));
                }
            }
        }

        fs::create_dir_all(to_extended_path(&self.storage.profiles_dir()))?;
        fs::rename(
            to_extended_path(&trash_path),
            to_extended_path(&target_profile_dir),
        )?;
        if let Err(err) = self.db.restore_deleted_profile_with_accounts(&uuid, &final_name, &final_key, &kept_accounts) {
            if let Err(rollback) = fs::rename(to_extended_path(&target_profile_dir), to_extended_path(&trash_path)) {
                return Err(CoreError::new(ErrorCode::StorageError, format!("恢复数据库失败，且目录回滚失败：{rollback}；请保留目录 {} 并人工恢复。原错误：{}", target_profile_dir.display(), err.message)));
            }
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

        let (_, trash_path) = self.find_trash_dir_for_uuid(&uuid).ok_or_else(|| {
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

    /// 处置处于 `error` 状态的故障环境（重试修复或人工移除）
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

        let user_data_dir = self.storage.profile_user_data_dir(&uuid);
        let downloads_dir = self.storage.profile_downloads_dir(&uuid);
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
                let profile_dir = self.storage.profile_dir(&uuid);
                let ext_src = to_extended_path(&profile_dir);
                let mut moved_to: Option<String> = None;
                if ext_src.exists() {
                    fs::create_dir_all(to_extended_path(&self.storage.trash_dir()))?;
                    let trash_dst = self
                        .storage
                        .trash_dir()
                        .join(format!("{}-err-{}", uuid, chrono::Utc::now().timestamp()));
                    fs::rename(&ext_src, to_extended_path(&trash_dst))?;
                    moved_to = Some(trash_dst.to_string_lossy().to_string());
                }
                self.db.mark_error_profile_deleted(&uuid)?;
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

    /// 清理指定已停止环境的可再生 Brave 垃圾缓存（保留全部 Cookie、登录态与扩展）
    pub fn clear_profile_cache(&self, raw_uuid: &str) -> CoreResult<CacheCleanResult> {
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;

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
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;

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
                format!("环境「{}」仍在运行或状态未明，请先完全关闭 Brave 再恢复备份。", row.name),
            )
            .with_id(&uuid));
        }

        if row.lifecycle != ProfileLifecycle::Active || row.locked {
            return Err(CoreError::new(ErrorCode::ProfileLocked, "恢复会覆盖浏览器数据，请先确认环境为活动状态并解除保护锁。"));
        }
        let restored_files = restore_user_data_from_zip(zip_path, &user_data_dir, &uuid)?;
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

    /// 按名称或账号标签（如 `抖音-01`）精确反查并一步打开对应浏览器（可选自动切号）
    pub fn open_profile_by_name(
        &self,
        exact_name: &str,
        switch_if_busy: bool,
        source: &str,
    ) -> CoreResult<OpenResult> {
        let resolved = match self.resolve_profile(exact_name) {
            Ok(r) => r,
            Err(e) => {
                let _ = self.db.record_activity(
                    source,
                    "open",
                    None,
                    Some(exact_name),
                    false,
                    &e.message,
                );
                return Err(e);
            }
        };
        self.open_profile_with_options(&resolved.id, switch_if_busy, source)
    }

    /// 内部无锁优雅关闭辅助（供 `--switch` 切号时在持有 `op_lock` 期间调用）
    fn graceful_close_unlocked(&self, uuid: &str, row_name: &str, pid: u32) -> CoreResult<()> {
        let user_data_dir = self.storage.profile_user_data_dir(uuid);
        let sent = send_graceful_close_to_pid(pid);
        if sent == 0 {
            return Err(CoreError::new(
                ErrorCode::CloseTimeout,
                format!("无法向「{row_name}」发送优雅关闭信号（可能仅剩无窗口后台进程），请手动退出该 Brave 后重试。"),
            )
            .with_id(uuid));
        }

        let deadline = Instant::now() + CLOSE_WAIT_TIMEOUT;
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
        let res = self.open_profile_inner(raw_uuid, switch_if_busy, source);
        match &res {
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
                    err.id.as_deref().or(Some(raw_uuid)),
                    None,
                    false,
                    &err.message,
                );
            }
        }
        res
    }

    fn open_profile_inner(
        &self,
        raw_uuid: &str,
        switch_if_busy: bool,
        source: &str,
    ) -> CoreResult<OpenResult> {
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;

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

        let user_data_dir = self.storage.profile_user_data_dir(&uuid);
        let downloads_dir = self.storage.profile_downloads_dir(&uuid);
        check_no_reparse_points_in_ancestors(&user_data_dir)?;
        if !user_data_dir.is_dir() || !user_data_dir.join("Default").join("Preferences").is_file() {
            return Err(CoreError::new(ErrorCode::StorageUnavailable, "环境数据缺失，请重新定位原数据目录或恢复备份。").with_id(&uuid));
        }

        // 1. 单开互斥检查（若 switch_if_busy=true 则自动优雅关闭占用中的旧环境）
        let all_brave = enumerate_current_session_brave_processes()?;
        let active_profiles = self.db.list_active_profiles()?;
        // Validate the entire snapshot before any destructive switch side effect.
        for profile in self.db.list_live_profiles()? {
            let data = self.storage.profile_user_data_dir(&profile.id);
            let (matched, unknown) = find_main_processes_for_profile(&all_brave, &data);
            if unknown || matched.len() > 1 || (profile.lifecycle != ProfileLifecycle::Active && !matched.is_empty()) {
                return Err(CoreError::new(ErrorCode::StateUnknown, "存在未能核验或非活动环境的 Brave 进程，已拒绝切号。").with_id(&profile.id));
            }
        }

        let mut target_snap: Option<RuntimeSnapshot> = None;
        for p in &active_profiles {
            let snap = self.inspect_profile_runtime(p, &all_brave);
            if p.id == uuid {
                target_snap = Some(snap);
            } else if matches!(
                snap.status,
                ProfileStatus::Running | ProfileStatus::Background | ProfileStatus::Starting
            ) {
                if switch_if_busy {
                    let proc = snap.main_proc.as_ref().ok_or_else(|| {
                        CoreError::new(
                            ErrorCode::StateUnknown,
                            format!("切号失败：无法定位正在运行的「{}」主进程。", p.name),
                        )
                        .with_id(&p.id)
                    })?;
                    self.graceful_close_unlocked(&p.id, &p.name, proc.pid)?;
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
                    })));
                }
            } else if snap.status == ProfileStatus::Unknown {
                return Err(CoreError::new(
                    ErrorCode::StateUnknown,
                    "存在无法核验权限的 Brave 进程，为防串号或端口冲突已拒绝启动。",
                )
                .with_id(&uuid));
            }
        }

        let snap = target_snap.unwrap_or(RuntimeSnapshot {
            status: ProfileStatus::Stopped,
            main_proc: None,
            cdp_port: None,
            cdp_url: None,
            ws_endpoint: None,
        });

        let configured_cdp_port = self.db.get_cdp_port()?;

        // 2. 目标环境已运行：直接前置窗口并核验受控本地 CDP，不弹新标签页
        if snap.status == ProfileStatus::Running {
            let proc = snap.main_proc.as_ref().ok_or_else(|| {
                CoreError::new(ErrorCode::StateUnknown, "无法定位目标主进程。").with_id(&uuid)
            })?;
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
            });
        }

        // 3. 目标环境仅后台运行：用同一目录唤起窗口，抑制子进程输出且不覆盖原主进程 PID
        if snap.status == ProfileStatus::Background {
            let existing_proc = snap.main_proc.as_ref().ok_or_else(|| {
                CoreError::new(ErrorCode::StateUnknown, "无法核验后台主进程。").with_id(&uuid)
            })?;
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

        // 4. 冷启动：优先使用配置的受控 CDP 端口；若被本机其他软件（如 IDE）占用，自动顺延寻找相邻空闲端口
        let active_cdp_port = find_available_cdp_port(configured_cdp_port, 20).ok_or_else(|| {
            CoreError::new(
                ErrorCode::CdpPortInUse,
                format!(
                    "本地受控 CDP 端口 127.0.0.1:{configured_cdp_port} 及相邻 20 个端口均被占用，请在设置中更换端口。"
                ),
            )
            .with_id(&uuid)
        })?;

        let brave_exe = self.require_brave_exe()?;
        // Active profiles must never silently become a fresh empty browser.
        fs::create_dir_all(to_extended_path(&downloads_dir))?;

        let gen_id = Uuid::new_v4().hyphenated().to_string();
        let now = chrono::Utc::now().to_rfc3339();
        let win_sid = current_windows_session_id().ok();
        self.db.upsert_session(&SessionRow {
            profile_id: uuid.clone(),
            generation_id: gen_id,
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
        spawn_detached_no_inherit(
            Path::new(&brave_exe),
            &[
                ud_arg,
                format!("--remote-debugging-address={CDP_LOOPBACK_HOST}"),
                format!("--remote-debugging-port={active_cdp_port}"),
                "--new-window".to_string(),
            ],
        )
        .map_err(|e| e.with_id(&uuid))?;

        // 5. 有界等待（20 秒）：同时核验主进程、顶层可见窗口与本地 CDP /json/version 就绪
        let deadline = Instant::now() + LAUNCH_WAIT_TIMEOUT;
        let mut last_seen_proc: Option<BraveProcessInfo> = None;
        let mut last_seen_window = false;

        loop {
            let cur_brave = enumerate_current_session_brave_processes()?;
            let (matched, _) = find_main_processes_for_profile(&cur_brave, &user_data_dir);
            if matched.len() > 1 {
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
                            });
                        }
                    }
                }
            }

            if Instant::now() >= deadline {
                if let Some(proc) = last_seen_proc {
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
        let _guard = self.op_lock.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "核心操作锁状态异常。")
        })?;

        let uuid = validate_uuid(raw_uuid)?;
        let row = self.db.get_profile(&uuid)?.ok_or_else(|| {
            CoreError::new(ErrorCode::ProfileNotFound, "指定环境不存在。").with_id(&uuid)
        })?;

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

        let res = self.graceful_close_unlocked(&uuid, &row.name, proc.pid);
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

    /// 按名称或账号标签精确反查并优雅关闭对应浏览器
    pub fn close_profile_by_name(&self, exact_name: &str, source: &str) -> CoreResult<CloseResult> {
        let resolved = self.resolve_profile(exact_name)?;
        self.close_profile_with_source(&resolved.id, source)
    }

    /// 单开模式下优雅关闭当前正在运行的唯一受管环境（若无运行中环境则幂等返回已停止）
    pub fn close_current_running_profile(&self, source: &str) -> CoreResult<CloseResult> {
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
            return self.close_profile_with_source(&id, source);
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

    /// 获取当前存储根信息、CDP 端口、托盘最小化与开机自启设置
    pub fn get_storage_info(&self) -> CoreResult<StorageInfo> {
        let free_bytes = get_free_space_bytes(&self.storage.data_root).ok();
        let cdp_port = self.db.get_cdp_port()?;
        let minimize_to_tray = self.db.get_minimize_to_tray()?;
        let auto_start = get_auto_start_enabled();
        Ok(StorageInfo {
            configured: true,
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

    /// Named Pipe 白名单方法分发器（严禁暴露删除、配置修改或写目录接口）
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

        let res: CoreResult<Value> = match req.method.as_str() {
            "profile.list" => self
                .list_cli_profiles()
                .and_then(|v| serde_json::to_value(v).map_err(CoreError::from)),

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
                if let Some(name) = req
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    self.open_profile_by_name(name, switch, "cli")
                        .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                } else {
                    let id = req.params.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    self.open_profile_with_options(id, switch, "cli")
                        .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                }
            }

            "profile.close" => {
                let current = req
                    .params
                    .get("current")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if current {
                    self.close_current_running_profile("cli")
                        .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                } else if let Some(name) = req
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    self.close_profile_by_name(name, "cli")
                        .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                } else {
                    let id = req.params.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    self.close_profile_with_source(id, "cli")
                        .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                }
            }

            "ui.activate" => {
                let activated = on_ui_activate();
                Ok(json!({ "ok": true, "activated": activated }))
            }

            other => Err(CoreError::new(
                ErrorCode::InvalidArgument,
                format!("拒绝未在白名单内的 IPC 方法：{other}"),
            )),
        };

        match res {
            Ok(val) => IpcResponse::ok(req.request_id, val),
            Err(e) => IpcResponse::err(req.request_id, e.to_payload()),
        }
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
}
