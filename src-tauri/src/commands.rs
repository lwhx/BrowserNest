//! Tauri 前端命令接口：重 I/O 与长耗时操作均通过 `async fn + spawn_blocking` 执行，确保界面丝滑不卡顿。

use browsernest_core::brave::detect_brave;
use browsernest_core::ipc::start_pipe_server;
use browsernest_core::logging::WorkerGuard;
use browsernest_core::storage::{
    canonical_path_for_compare, check_no_reparse_points_in_ancestors, commit_storage_locator,
    app_data_dir_path, list_eligible_volumes, prepare_data_root_without_saving,
    resolve_and_prepare_app_data_dir, restore_missing_metadata_db, EligibleVolume, METADATA_DB_BACKUP_DIR,
};
use browsernest_core::system::{
    get_auto_start_enabled, get_cli_path_status, set_cli_in_user_path,
};
use browsernest_core::manager::GuiProfileFilters;
use browsernest_core::validation::AccountPlatform;
use browsernest_core::CoreManager;
use browsernest_protocol::{
    ActivityLogEntry, BackupRestoreResult, BackupResult, BraveInstallation, CacheCleanResult,
    CliPathStatus, CloseResult, DeleteResult, ErrorCode, ErrorPayload, ErrorProfileAction,
    IpcRequest, OpenResult, ProfileDetail, ProfileDetailPage, PurgeResult, RestoreResult,
    RollbackSnapshot, SnapshotPurgeResult, StorageInfo, TrashedProfile, DEFAULT_CDP_PORT,
};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tauri::{AppHandle, Emitter, State};

pub struct AppState {
    pub core: Arc<RwLock<Option<Arc<CoreManager>>>>,
    pub pipe_started: Arc<AtomicBool>,
    pub webview2_dir: Arc<RwLock<PathBuf>>,
    pub init_error: Arc<RwLock<Option<String>>>,
    pub minimize_to_tray: Arc<AtomicBool>,
    /// 保持 tracing_appender 非阻塞日志线程存活直至进程退出（不再在切换目录时覆盖替换）
    #[allow(dead_code)]
    pub log_guard: Arc<Mutex<Option<WorkerGuard>>>,
}

impl AppState {
    /// 获取已就绪的 CoreManager，未配置存储根时返回 `SETUP_REQUIRED`
    pub fn require_core(&self) -> Result<Arc<CoreManager>, ErrorPayload> {
        let guard = self
            .core
            .read()
            .map_err(|_| ErrorPayload::new(ErrorCode::InternalError, "核心状态锁异常。"))?;
        guard.clone().ok_or_else(|| {
            ErrorPayload::new(
                ErrorCode::SetupRequired,
                "请先在「设置」中选择一个非 C 盘数据根目录。",
            )
        })
    }
}

type CmdResult<T> = Result<T, ErrorPayload>;

/// 在独立阻塞线程池执行同步核心调用，避免阻塞 Tauri 主事件循环
async fn run_blocking<T, F>(f: F) -> CmdResult<T>
where
    T: Send + 'static,
    F: FnOnce() -> CmdResult<T> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|e| ErrorPayload::new(ErrorCode::InternalError, format!("后台任务异常：{e}")))?
}

#[tauri::command]
pub async fn list_profiles(
    state: State<'_, AppState>,
    refresh_sizes: Option<bool>,
    force_runtime_refresh: Option<bool>,
) -> CmdResult<Vec<ProfileDetail>> {
    let maybe_core = state
        .core
        .read()
        .map_err(|_| ErrorPayload::new(ErrorCode::InternalError, "核心状态锁异常。"))?
        .clone();
    let Some(core) = maybe_core else {
        return run_blocking(move || {
            let app_data_dir = resolve_and_prepare_app_data_dir().map_err(|e| e.to_payload())?;
            CoreManager::read_offline_profiles_from_app_data(&app_data_dir)
                .map_err(|e| e.to_payload())
        })
        .await;
    };
    let force_sizes = refresh_sizes.unwrap_or(false);
    let force_rt = force_runtime_refresh.unwrap_or(false);
    run_blocking(move || {
        core.list_profiles_with_mode(force_rt, force_sizes)
            .map_err(|e| e.to_payload())
    })
    .await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)] // Preserve the existing flat Tauri command arguments.
pub async fn list_profiles_page(
    state: State<'_, AppState>,
    page: Option<usize>,
    page_size: Option<usize>,
    search: Option<String>,
    filter: Option<String>,
    platform: Option<AccountPlatform>,
    refresh_sizes: Option<bool>,
    force_runtime_refresh: Option<bool>,
) -> CmdResult<ProfileDetailPage> {
    let maybe_core = state
        .core
        .read()
        .map_err(|_| ErrorPayload::new(ErrorCode::InternalError, "核心状态锁异常。"))?
        .clone();
    let pg = page.unwrap_or(1).max(1);
    let sz = page_size.unwrap_or(24).clamp(1, 200);
    let Some(core) = maybe_core else {
        return run_blocking(move || {
            let app_data_dir = resolve_and_prepare_app_data_dir().map_err(|e| e.to_payload())?;
            CoreManager::read_offline_profiles_page_filtered(
                &app_data_dir,
                pg,
                sz,
                GuiProfileFilters { search: search.as_deref(), status: filter.as_deref(), platform },
            )
            .map_err(|e| e.to_payload())
        })
        .await;
    };
    let force_sizes = refresh_sizes.unwrap_or(false);
    let force_rt = force_runtime_refresh.unwrap_or(false);
    run_blocking(move || {
        core.list_profiles_gui_page_filtered(
            pg,
            sz,
            GuiProfileFilters { search: search.as_deref(), status: filter.as_deref(), platform },
            force_rt,
            force_sizes,
        )
        .map_err(|e| e.to_payload())
    })
    .await
}

#[tauri::command]
pub async fn rescan_profile_sizes(
    state: State<'_, AppState>,
    ids: Option<Vec<String>>,
) -> CmdResult<usize> {
    let core = state.require_core()?;
    run_blocking(move || {
        core.rescan_profile_sizes(ids)
            .map_err(|e| e.to_payload())
    })
    .await
}

/// 为 CoreManager 绑定前端增量事件推送（`profile-size-updated` 与 `profile-runtime-changed`）
pub fn attach_core_event_sinks(app: &AppHandle, core: &CoreManager) {
    let ah_size = app.clone();
    core.set_size_event_sink(Arc::new(move |ev| {
        let _ = ah_size.emit("profile-size-updated", ev);
    }));
    let ah_rt = app.clone();
    core.set_runtime_event_sink(Arc::new(move |ev| {
        let _ = ah_rt.emit("profile-runtime-changed", ev);
    }));
}

#[tauri::command]
pub async fn create_profile(
    state: State<'_, AppState>,
    name: String,
    accounts: Vec<String>,
    notes: Option<String>,
    theme_color: Option<String>,
    locked: bool,
) -> CmdResult<ProfileDetail> {
    let core = state.require_core()?;
    run_blocking(move || {
        core.create_profile(
            &name,
            &accounts,
            notes.as_deref(),
            theme_color.as_deref(),
            locked,
        )
        .map_err(|e| e.to_payload())
    })
    .await
}

#[tauri::command]
pub async fn update_profile(
    state: State<'_, AppState>,
    id: String,
    name: String,
    accounts: Vec<String>,
    notes: Option<String>,
    theme_color: Option<String>,
    locked: bool,
) -> CmdResult<ProfileDetail> {
    let core = state.require_core()?;
    run_blocking(move || {
        core.update_profile(
            &id,
            &name,
            &accounts,
            notes.as_deref(),
            theme_color.as_deref(),
            locked,
        )
        .map_err(|e| e.to_payload())
    })
    .await
}

#[tauri::command]
pub async fn open_profile(
    state: State<'_, AppState>,
    id: String,
    switch_if_busy: Option<bool>,
    expected_running_id: Option<String>,
    expected_running_generation_id: Option<String>,
) -> CmdResult<OpenResult> {
    let core = state.require_core()?;
    let switch = switch_if_busy.unwrap_or(false);
    run_blocking(move || {
        core.open_profile_guarded(
            &id,
            switch,
            expected_running_id.as_deref(),
            expected_running_generation_id.as_deref(),
            None,
            "gui",
        )
        .map_err(|e| e.to_payload())
    })
    .await
}

#[tauri::command]
pub async fn set_profile_locked(
    state: State<'_, AppState>,
    id: String,
    locked: bool,
) -> CmdResult<bool> {
    let core = state.require_core()?;
    run_blocking(move || {
        core.set_profile_locked(&id, locked)
            .map_err(|e| e.to_payload())
    })
    .await
}

#[tauri::command]
pub async fn close_profile(state: State<'_, AppState>, id: String) -> CmdResult<CloseResult> {
    let core = state.require_core()?;
    run_blocking(move || core.close_profile(&id).map_err(|e| e.to_payload())).await
}

#[tauri::command]
pub async fn delete_profile(
    state: State<'_, AppState>,
    id: String,
    confirmed: bool,
) -> CmdResult<DeleteResult> {
    let core = state.require_core()?;
    run_blocking(move || {
        core.delete_profile(&id, confirmed)
            .map_err(|e| e.to_payload())
    })
    .await
}

#[tauri::command]
pub async fn resolve_error_profile(
    state: State<'_, AppState>,
    id: String,
    action: ErrorProfileAction,
    confirmed: bool,
) -> CmdResult<Value> {
    let core = state.require_core()?;
    run_blocking(move || {
        core.resolve_error_profile(&id, action, confirmed)
            .map_err(|e| e.to_payload())
    })
    .await
}

#[tauri::command]
pub fn set_profile_pinned(
    state: State<'_, AppState>,
    id: String,
    pinned: bool,
) -> CmdResult<bool> {
    state
        .require_core()?
        .set_profile_pinned(&id, pinned)
        .map_err(|e| e.to_payload())
}

#[tauri::command]
pub async fn clear_profile_cache(
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<CacheCleanResult> {
    let core = state.require_core()?;
    run_blocking(move || core.clear_profile_cache(&id).map_err(|e| e.to_payload())).await
}

#[tauri::command]
pub async fn backup_profile(state: State<'_, AppState>, id: String) -> CmdResult<BackupResult> {
    let core = state.require_core()?;
    run_blocking(move || core.backup_profile(&id).map_err(|e| e.to_payload())).await
}

#[tauri::command]
pub async fn pick_and_restore_backup(
    state: State<'_, AppState>,
    id: String,
    allow_legacy_without_manifest: Option<bool>,
) -> CmdResult<Option<BackupRestoreResult>> {
    let core = state.require_core()?;
    let backups_dir = core.storage().backups_dir();
    let allow_legacy = allow_legacy_without_manifest.unwrap_or(false);
    run_blocking(move || {
        let mut picker = rfd::FileDialog::new()
            .set_title("选择要恢复的 BrowserNest 冷备份 ZIP 文件")
            .add_filter("冷备份压缩包", &["zip"]);
        if backups_dir.exists() {
            picker = picker.set_directory(&backups_dir);
        }
        let Some(zip_file) = picker.pick_file() else {
            return Ok(None);
        };
        let res = core
            .restore_profile_from_backup_with_options(&id, &zip_file, allow_legacy)
            .map_err(|e| e.to_payload())?;
        Ok(Some(res))
    })
    .await
}

#[tauri::command]
pub async fn list_rollback_snapshots(
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<Vec<RollbackSnapshot>> {
    let core = state.require_core()?;
    run_blocking(move || {
        core.list_profile_rollback_snapshots(&id)
            .map_err(|e| e.to_payload())
    })
    .await
}

#[tauri::command]
pub async fn restore_rollback_snapshot(
    state: State<'_, AppState>,
    id: String,
    snapshot_name: String,
) -> CmdResult<serde_json::Value> {
    let core = state.require_core()?;
    run_blocking(move || {
        core.restore_profile_rollback_snapshot(&id, &snapshot_name)
            .map_err(|e| e.to_payload())
    })
    .await
}

#[tauri::command]
pub async fn purge_rollback_snapshot(
    state: State<'_, AppState>,
    id: String,
    snapshot_name: String,
    confirmed: bool,
) -> CmdResult<SnapshotPurgeResult> {
    let core = state.require_core()?;
    run_blocking(move || {
        core.purge_profile_rollback_snapshot(&id, &snapshot_name, confirmed)
            .map_err(|e| e.to_payload())
    })
    .await
}

#[tauri::command]
pub fn list_activity_logs(
    state: State<'_, AppState>,
    limit: Option<usize>,
) -> CmdResult<Vec<ActivityLogEntry>> {
    let guard = state
        .core
        .read()
        .map_err(|_| ErrorPayload::new(ErrorCode::InternalError, "核心状态锁异常。"))?;
    let Some(core) = guard.as_ref() else {
        let app_data_dir = resolve_and_prepare_app_data_dir().map_err(|e| e.to_payload())?;
        return CoreManager::read_offline_activity_logs_from_app_data(
            &app_data_dir,
            limit.unwrap_or(100),
        )
        .map_err(|e| e.to_payload());
    };
    core.list_activity_logs(limit.unwrap_or(100))
        .map_err(|e| e.to_payload())
}

#[tauri::command]
pub fn clear_activity_logs(state: State<'_, AppState>) -> CmdResult<()> {
    state
        .require_core()?
        .clear_activity_logs()
        .map_err(|e| e.to_payload())
}

#[tauri::command]
pub fn set_auto_start(state: State<'_, AppState>, enabled: bool) -> CmdResult<bool> {
    state
        .require_core()?
        .set_auto_start(enabled)
        .map_err(|e| e.to_payload())
}

#[tauri::command]
pub async fn list_trash_profiles(state: State<'_, AppState>) -> CmdResult<Vec<TrashedProfile>> {
    let maybe_core = state
        .core
        .read()
        .map_err(|_| ErrorPayload::new(ErrorCode::InternalError, "核心状态锁异常。"))?
        .clone();
    let Some(core) = maybe_core else {
        return Ok(Vec::new());
    };
    run_blocking(move || core.list_trash_profiles().map_err(|e| e.to_payload())).await
}

#[tauri::command]
pub async fn restore_trashed_profile(
    state: State<'_, AppState>,
    id: String,
) -> CmdResult<RestoreResult> {
    let core = state.require_core()?;
    run_blocking(move || {
        core.restore_trashed_profile(&id)
            .map_err(|e| e.to_payload())
    })
    .await
}

#[tauri::command]
pub async fn purge_trashed_profile(
    state: State<'_, AppState>,
    id: String,
    confirmed: bool,
) -> CmdResult<PurgeResult> {
    let core = state.require_core()?;
    run_blocking(move || {
        core.purge_trashed_profile(&id, confirmed)
            .map_err(|e| e.to_payload())
    })
    .await
}

#[tauri::command]
pub async fn create_desktop_shortcut(
    state: State<'_, AppState>,
    id: String,
    with_cdp: bool,
) -> CmdResult<String> {
    let core = state.require_core()?;
    run_blocking(move || {
        core.create_desktop_shortcut(&id, with_cdp)
            .map_err(|e| e.to_payload())
    })
    .await
}

#[tauri::command]
pub fn get_brave_installation(state: State<'_, AppState>) -> CmdResult<BraveInstallation> {
    let guard = state
        .core
        .read()
        .map_err(|_| ErrorPayload::new(ErrorCode::InternalError, "核心状态锁异常。"))?;
    if let Some(core) = guard.as_ref() {
        core.get_brave_installation().map_err(|e| e.to_payload())
    } else {
        Ok(detect_brave(None))
    }
}

#[tauri::command]
pub fn set_brave_installation(
    state: State<'_, AppState>,
    path: String,
) -> CmdResult<BraveInstallation> {
    state
        .require_core()?
        .set_brave_installation(&path)
        .map_err(|e| e.to_payload())
}

#[tauri::command]
pub async fn pick_brave_executable(
    state: State<'_, AppState>,
) -> CmdResult<Option<BraveInstallation>> {
    let core = state.require_core()?;
    run_blocking(move || {
        let picked = rfd::FileDialog::new()
            .set_title("选择官方 Brave 浏览器可执行文件（brave.exe）")
            .add_filter("Brave 可执行文件", &["exe"])
            .pick_file();

        let Some(file) = picked else {
            return Ok(None);
        };
        let path_str = file.to_string_lossy().to_string();
        let inst = core
            .set_brave_installation(&path_str)
            .map_err(|e| e.to_payload())?;
        Ok(Some(inst))
    })
    .await
}

#[tauri::command]
pub fn get_storage_info(state: State<'_, AppState>) -> CmdResult<StorageInfo> {
    let guard = state
        .core
        .read()
        .map_err(|_| ErrorPayload::new(ErrorCode::InternalError, "核心状态锁异常。"))?;
    if let Some(core) = guard.as_ref() {
        core.get_storage_info().map_err(|e| e.to_payload())
    } else {
        let app_data_dir = resolve_and_prepare_app_data_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        Ok(StorageInfo {
            configured: false,
            storage_online: false,
            app_data_dir,
            data_root: None,
            trash_dir: None,
            backups_dir: None,
            free_bytes: None,
            installation_id: None,
            cdp_port: DEFAULT_CDP_PORT,
            minimize_to_tray: state.minimize_to_tray.load(Ordering::SeqCst),
            auto_start: get_auto_start_enabled(),
        })
    }
}

#[tauri::command]
pub fn get_eligible_volumes() -> CmdResult<Vec<EligibleVolume>> {
    Ok(list_eligible_volumes())
}

#[tauri::command]
pub fn get_init_error(state: State<'_, AppState>) -> CmdResult<Option<String>> {
    let guard = state
        .init_error
        .read()
        .map_err(|_| ErrorPayload::new(ErrorCode::InternalError, "状态锁异常。"))?;
    Ok(guard.clone())
}

#[tauri::command]
pub async fn configure_data_root(
    app: AppHandle,
    state: State<'_, AppState>,
    path: Option<String>,
) -> CmdResult<Option<StorageInfo>> {
    let core_slot = Arc::clone(&state.core);
    let wv2_slot = Arc::clone(&state.webview2_dir);
    let init_err_slot = Arc::clone(&state.init_error);
    let minimize_slot = Arc::clone(&state.minimize_to_tray);
    let pipe_started = Arc::clone(&state.pipe_started);
    let app_handle = app.clone();

    run_blocking(move || {
        let chosen_path = match path {
            Some(p) if !p.trim().is_empty() => p.trim().to_string(),
            _ => {
                let volumes = list_eligible_volumes();
                let mut picker = rfd::FileDialog::new()
                    .set_title("选择非 C 盘 Brave 用户数据目录（请勿选择 C 盘或磁盘根目录）");
                if let Some(first) = volumes.first() {
                    let start = PathBuf::from(&first.drive_root);
                    if start.exists() {
                        picker = picker.set_directory(start);
                    }
                }
                let Some(folder) = picker.pick_folder() else {
                    return Ok(None);
                };
                folder.to_string_lossy().to_string()
            }
        };

        let mut core_guard = core_slot
            .write()
            .map_err(|_| ErrorPayload::new(ErrorCode::InternalError, "核心状态锁异常。"))?;
        if let Some(core) = core_guard.as_ref() {
            if Arc::strong_count(core) != 1 {
                return Err(ErrorPayload::new(
                    ErrorCode::ProfileBusy,
                    "仍有 GUI 或 CLI 任务使用当前核心，请稍后重试。",
                ));
            }
            if !core.get_lease_statuses().map_err(|e| e.to_payload())?.is_empty() {
                return Err(ErrorPayload::new(
                    ErrorCode::ProfileBusy,
                    "仍有有效的环境租约，请释放后再重新定位数据目录。",
                ));
            }
            // 实时核验所有环境的进程归属，避免切换时仍有浏览器写入旧目录。
            if core
                .has_any_active_runtime_profiles()
                .map_err(|e| e.to_payload())?
            {
                return Err(ErrorPayload::new(
                    ErrorCode::ProfileBusy,
                    "请先确认全部运行中或后台环境已停止，再重新定位数据目录。",
                ));
            }
        }
        let verified =
            prepare_data_root_without_saving(&chosen_path, true).map_err(|e| e.to_payload())?;
        let verified_for_commit = verified.clone();
        let new_wv2 = verified.webview2_dir();
        let new_core = Arc::new(CoreManager::open_for_rebind(verified).map_err(|e| e.to_payload())?);
        let info = new_core.get_storage_info().map_err(|e| e.to_payload())?;
        // 在文件恢复前提交 locator，防止 DB 中的日志状态领先于 locator 指向的数据。
        commit_storage_locator(&verified_for_commit).map_err(|e| e.to_payload())?;
        // 先停止旧核心的后台扫描与运行态监控服务，再为新核心绑定事件回调，杜绝旧核心尾帧事件倒灌新实例
        if let Some(old_core) = core_guard.take() {
            old_core.shutdown_background_services();
        }
        if let Err(err) = new_core.recover_storage_operations() {
            tracing::warn!("定位配置已提交，未决文件操作将稍后重试：{}", err.message);
        }
        attach_core_event_sinks(&app_handle, &new_core);
        minimize_slot.store(info.minimize_to_tray, Ordering::SeqCst);
        *core_guard = Some(new_core);
        drop(core_guard);
        if let Ok(mut wv) = wv2_slot.write() {
            *wv = new_wv2;
        }
        if let Ok(mut err_w) = init_err_slot.write() {
            *err_w = None;
        }

        ensure_pipe_server_started(&app_handle, &core_slot, &pipe_started, &wv2_slot);
        let _ = app_handle.emit("profiles-changed", ());

        Ok(Some(info))
    })
    .await
}

#[tauri::command]
pub async fn backup_metadata_database(state: State<'_, AppState>) -> CmdResult<String> {
    let core = state.require_core()?;
    run_blocking(move || core.backup_metadata_db()
        .map(|path| path.to_string_lossy().into_owned())
        .map_err(|err| err.to_payload())).await
}

#[tauri::command]
pub async fn restore_missing_metadata_database(app: AppHandle, state: State<'_, AppState>) -> CmdResult<Option<StorageInfo>> {
    let core_slot = Arc::clone(&state.core);
    let webview2_slot = Arc::clone(&state.webview2_dir);
    let init_error = Arc::clone(&state.init_error);
    let minimize = Arc::clone(&state.minimize_to_tray);
    let pipe_started = Arc::clone(&state.pipe_started);
    run_blocking(move || {
        let app_data = app_data_dir_path().map_err(|err| err.to_payload())?;
        let mut picker = rfd::FileDialog::new().set_title("选择本安装的元数据库备份").add_filter("SQLite", &["sqlite3"]);
        let backup_dir = app_data.join(METADATA_DB_BACKUP_DIR);
        if backup_dir.is_dir() {
            picker = picker.set_directory(backup_dir);
        }
        let Some(backup) = picker.pick_file() else { return Ok(None) };
        let mut guard = core_slot.write()
            .map_err(|_| ErrorPayload::new(ErrorCode::InternalError, "核心状态锁异常。"))?;
        if guard.is_some() {
            return Err(ErrorPayload::new(ErrorCode::ProfileBusy, "核心仍在运行，当前元数据库不能覆盖。"));
        }
        let storage = restore_missing_metadata_db(&app_data, &backup).map_err(|err| err.to_payload())?;
        let core = Arc::new(CoreManager::new(storage).map_err(|err| {
            ErrorPayload::new(err.code, format!("元数据库已恢复。核心启动失败，请重启 BrowserNest：{}", err.message))
        })?);
        let info = core.get_storage_info().map_err(|err| err.to_payload())?;
        attach_core_event_sinks(&app, &core);
        minimize.store(info.minimize_to_tray, Ordering::SeqCst);
        *guard = Some(core);
        drop(guard);
        if let Ok(mut error) = init_error.write() {
            *error = None;
        }
        ensure_pipe_server_started(&app, &core_slot, &pipe_started, &webview2_slot);
        let _ = app.emit("profiles-changed", ());
        Ok(Some(info))
    }).await
}

/// 保证 Named Pipe 服务端只启动一次，并始终分发到当前最新的 CoreManager
pub fn ensure_pipe_server_started(
    app: &AppHandle,
    core_slot: &Arc<RwLock<Option<Arc<CoreManager>>>>,
    pipe_started: &Arc<AtomicBool>,
    wv2_slot: &Arc<RwLock<PathBuf>>,
) {
    if pipe_started
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }

    let core_ref = Arc::clone(core_slot);
    let wv2_ref = Arc::clone(wv2_slot);
    let app_handle = app.clone();

    let handler = Arc::new(move |req: IpcRequest| {
        let maybe_core = core_ref.read().ok().and_then(|g| g.clone());
        match maybe_core {
            Some(core) => {
                let method = req.method.clone();
                let ah = app_handle.clone();
                let ah_emit = app_handle.clone();
                let wv = wv2_ref.clone();
                let resp = core.dispatch_ipc_request(req, move || {
                    // 始终切回 Tauri 主线程（Win32 COM STA）执行建窗与前置，防止后台线程建窗异常
                    let ah_ui = ah.clone();
                    let dir = wv.read().ok().map(|d| d.clone());
                    ah.run_on_main_thread(move || {
                        crate::open_main_window(&ah_ui, dir.as_deref());
                    })
                    .is_ok()
                });
                // AI / CLI 触发状态变更后实时通知桌面前端刷新，无需等待定时轮询
                if resp.error.is_none()
                    && matches!(
                        method.as_str(),
                        "profile.open" | "profile.close" | "lease.acquire" | "lease.release"
                    )
                {
                    let _ = ah_emit.emit("profiles-changed", ());
                }
                resp
            }
            None => {
                if req.method == "ui.activate" {
                    let ah_ui = app_handle.clone();
                    let dir = wv2_ref.read().ok().map(|d| d.clone());
                    let activated = app_handle
                        .run_on_main_thread(move || {
                            crate::open_main_window(&ah_ui, dir.as_deref());
                        })
                        .is_ok();
                    return browsernest_protocol::IpcResponse::ok(
                        req.request_id,
                        serde_json::json!({ "ok": true, "activated": activated }),
                    );
                }
                browsernest_protocol::IpcResponse::err(
                    req.request_id,
                    ErrorPayload::new(
                        ErrorCode::SetupRequired,
                        "请先在 BrowserNest 桌面端的「设置」中选择非 C 盘数据根目录。",
                    ),
                )
            }
        }
    });

    if let Err(e) = start_pipe_server(handler) {
        pipe_started.store(false, Ordering::SeqCst);
        tracing::error!("启动 Named Pipe 服务端失败: {}", e);
    }
}

#[tauri::command]
pub fn set_cdp_port(state: State<'_, AppState>, port: u16) -> CmdResult<u16> {
    state
        .require_core()?
        .set_cdp_port(port)
        .map_err(|e| e.to_payload())
}

#[tauri::command]
pub fn set_minimize_to_tray(state: State<'_, AppState>, enabled: bool) -> CmdResult<bool> {
    let saved = state
        .require_core()?
        .set_minimize_to_tray(enabled)
        .map_err(|e| e.to_payload())?;
    state.minimize_to_tray.store(saved, Ordering::SeqCst);
    Ok(saved)
}

#[tauri::command]
pub fn query_cli_path_status() -> CmdResult<CliPathStatus> {
    get_cli_path_status().map_err(|e| e.to_payload())
}

#[tauri::command]
pub fn toggle_cli_user_path(enable: bool) -> CmdResult<CliPathStatus> {
    set_cli_in_user_path(enable).map_err(|e| e.to_payload())
}

/// 仅允许在资源管理器中打开本体 `data` 目录或受控 Brave 用户数据根目录及其子目录（防 `..` 穿越与符号链接绕过，Bug 10）
#[tauri::command]
pub fn open_allowed_folder(state: State<'_, AppState>, target: String) -> CmdResult<()> {
    let trimmed = target.trim();
    if trimmed.is_empty() || trimmed.starts_with(r"\\") || trimmed.starts_with("//") {
        return Err(ErrorPayload::new(
            ErrorCode::UnsafePath,
            "目标目录路径非法。",
        ));
    }
    let target_path = Path::new(trimmed);
    if !target_path.is_absolute()
        || target_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::CurDir))
    {
        return Err(ErrorPayload::new(
            ErrorCode::UnsafePath,
            "目标路径禁止包含相对跳转（. 或 ..），已拒绝打开。",
        ));
    }
    check_no_reparse_points_in_ancestors(target_path).map_err(|e| e.to_payload())?;

    let norm_target = canonical_path_for_compare(target_path);
    let app_data = resolve_and_prepare_app_data_dir().map_err(|e| e.to_payload())?;
    let norm_app = canonical_path_for_compare(&app_data);
    let in_app_data =
        norm_target == norm_app || norm_target.starts_with(&format!("{norm_app}\\"));

    let in_browser_root = if let Ok(core) = state.require_core() {
        let norm_root = canonical_path_for_compare(&core.storage().data_root);
        norm_target == norm_root || norm_target.starts_with(&format!("{norm_root}\\"))
    } else {
        false
    };

    if !in_app_data && !in_browser_root {
        return Err(ErrorPayload::new(
            ErrorCode::UnsafePath,
            "仅允许打开 BrowserNest 本体 data 目录或受控 Brave 用户数据目录及其子目录。",
        ));
    }

    if !target_path.exists() {
        std::fs::create_dir_all(target_path).map_err(|e| {
            ErrorPayload::new(ErrorCode::StorageError, format!("创建目标目录失败：{e}"))
        })?;
        check_no_reparse_points_in_ancestors(target_path).map_err(|e| e.to_payload())?;
        // 目录创建后再次基于真实规范路径复核归属，杜绝 TOCTOU 越界
        let recheck = canonical_path_for_compare(target_path);
        let still_in_app = recheck == norm_app || recheck.starts_with(&format!("{norm_app}\\"));
        let still_in_root = if let Ok(core) = state.require_core() {
            let norm_root = canonical_path_for_compare(&core.storage().data_root);
            recheck == norm_root || recheck.starts_with(&format!("{norm_root}\\"))
        } else {
            false
        };
        if !still_in_app && !still_in_root {
            return Err(ErrorPayload::new(
                ErrorCode::UnsafePath,
                "创建目录后真实路径超出受控白名单，已拒绝打开。",
            ));
        }
    }
    if !target_path.is_dir() {
        return Err(ErrorPayload::new(
            ErrorCode::UnsafePath,
            "目标路径不是有效目录。",
        ));
    }

    Command::new("explorer.exe")
        .arg(target_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            ErrorPayload::new(ErrorCode::InternalError, format!("打开资源管理器失败：{e}"))
        })?;
    Ok(())
}
