// 生产发布模式下隐藏 Windows 控制台黑框
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod commands;

use browsernest_core::ipc::{send_pipe_request, try_acquire_single_instance, CLI_IPC_TIMEOUT};
use browsernest_core::logging::init_file_logging;
use browsernest_core::storage::{load_and_verify_storage, resolve_and_prepare_app_data_dir};
use browsernest_core::CoreManager;
use browsernest_protocol::{ErrorCode, IpcRequest, PROTOCOL_VERSION};
use commands::{ensure_pipe_server_started, AppState};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tauri::menu::{MenuBuilder, MenuItemBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use uuid::Uuid;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let is_background = args.iter().any(|a| a == "--background");

    // 1. 同用户同会话单实例互斥锁；已有实例运行时发送 ui.activate 唤醒原窗口
    let _instance_guard = match try_acquire_single_instance() {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            if !is_background {
                let req = IpcRequest {
                    version: PROTOCOL_VERSION,
                    request_id: Uuid::new_v4().hyphenated().to_string(),
                    method: "ui.activate".into(),
                    params: json!({}),
                };
                let _ = send_pipe_request(&req, CLI_IPC_TIMEOUT);
            }
            return;
        }
        Err(e) => {
            eprintln!("[BrowserNest] 单实例互斥锁初始化失败: {}", e);
            return;
        }
    };

    // 2. BrowserNest 本体数据固定位于 `<exe目录>\data`（日志、WebView2、SQLite 全部归置在此）
    let mut initial_core: Option<Arc<CoreManager>> = None;
    let mut initial_error: Option<String> = None;
    let mut initial_minimize_to_tray = true;

    let app_data_dir = match resolve_and_prepare_app_data_dir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("[BrowserNest] 无法准备程序 data 目录: {}", e.message);
            return;
        }
    };
    let initial_log_guard = init_file_logging(&app_data_dir.join("logs"));
    let initial_wv2_dir = Some(app_data_dir.join("webview2"));

    match load_and_verify_storage() {
        Ok(storage) => match CoreManager::new(storage) {
            Ok(c) => {
                initial_minimize_to_tray = c.get_minimize_to_tray().unwrap_or(true);
                initial_core = Some(Arc::new(c));
            }
            Err(e) => {
                tracing::error!("核心引擎初始化失败: {}", e);
                initial_error = Some(e.message);
            }
        },
        Err(e) => {
            if is_background {
                eprintln!("[BrowserNest] 后台核心未就绪: {}", e.message);
                return;
            }
            if e.code != ErrorCode::SetupRequired {
                initial_error = Some(e.message);
            }
        }
    }

    let core_slot = Arc::new(RwLock::new(initial_core));
    let pipe_started = Arc::new(AtomicBool::new(false));
    let wv2_slot = Arc::new(RwLock::new(
        initial_wv2_dir.clone().unwrap_or_default(),
    ));
    let init_error_slot = Arc::new(RwLock::new(initial_error));
    let minimize_flag = Arc::new(AtomicBool::new(initial_minimize_to_tray));
    let log_guard_slot = Arc::new(Mutex::new(initial_log_guard));

    let core_for_setup = Arc::clone(&core_slot);
    let core_for_event = Arc::clone(&core_slot);
    let pipe_for_setup = Arc::clone(&pipe_started);
    let wv2_for_setup = Arc::clone(&wv2_slot);
    let minimize_for_event = Arc::clone(&minimize_flag);

    tauri::Builder::default()
        .manage(AppState {
            core: core_slot,
            pipe_started,
            webview2_dir: wv2_slot,
            init_error: init_error_slot,
            minimize_to_tray: minimize_flag,
            log_guard: log_guard_slot,
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_profiles,
            commands::list_profiles_page,
            commands::rescan_profile_sizes,
            commands::create_profile,
            commands::update_profile,
            commands::open_profile,
            commands::close_profile,
            commands::delete_profile,
            commands::resolve_error_profile,
            commands::set_profile_pinned,
            commands::set_profile_locked,
            commands::clear_profile_cache,
            commands::backup_profile,
            commands::pick_and_restore_backup,
            commands::list_rollback_snapshots,
            commands::restore_rollback_snapshot,
            commands::purge_rollback_snapshot,
            commands::list_activity_logs,
            commands::clear_activity_logs,
            commands::set_auto_start,
            commands::list_trash_profiles,
            commands::restore_trashed_profile,
            commands::purge_trashed_profile,
            commands::create_desktop_shortcut,
            commands::get_brave_installation,
            commands::set_brave_installation,
            commands::pick_brave_executable,
            commands::get_storage_info,
            commands::get_eligible_volumes,
            commands::get_init_error,
            commands::configure_data_root,
            commands::backup_metadata_database,
            commands::restore_missing_metadata_database,
            commands::set_cdp_port,
            commands::set_minimize_to_tray,
            commands::query_cli_path_status,
            commands::toggle_cli_user_path,
            commands::open_allowed_folder,
        ])
        .setup(move |app| {
            if let Ok(guard) = core_for_setup.read() {
                if let Some(core) = guard.as_ref() {
                    commands::attach_core_event_sinks(app.handle(), core);
                    if is_background {
                        core.set_background_low_priority(true);
                    }
                }
            }
            setup_tray(app.handle(), Arc::clone(&wv2_for_setup), Arc::clone(&core_for_setup))?;

            ensure_pipe_server_started(
                app.handle(),
                &core_for_setup,
                &pipe_for_setup,
                &wv2_for_setup,
            );

            if !is_background {
                open_main_window(app.handle(), initial_wv2_dir.as_deref());
            }
            Ok(())
        })
        .on_window_event(move |window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "main" {
                    if minimize_for_event.load(Ordering::SeqCst) {
                        // 开启“关闭最小化到托盘”时仅隐藏窗口，同时降低后台磁盘扫描优先级
                        api.prevent_close();
                        if let Ok(guard) = core_for_event.read() {
                            if let Some(core) = guard.as_ref() {
                                core.set_background_low_priority(true);
                            }
                        }
                        let _ = window.hide();
                    } else {
                        let core_opt = core_for_event.read().ok().and_then(|g| g.clone());
                        let busy = core_opt
                            .as_ref()
                            .is_some_and(|c| c.is_busy_with_critical_op());
                        if busy {
                            // 关键磁盘任务（备份/恢复/删除/切号）执行期间拦截窗口直接关闭，并通知前端弹出提示
                            api.prevent_close();
                            let _ = window.emit("close-blocked-busy", ());
                            tracing::warn!(
                                "检测到关键磁盘任务正在执行，已拦截主窗口关闭退出请求，请等待任务完成。"
                            );
                        } else {
                            if let Some(core) = core_opt {
                                core.shutdown_background_services();
                            }
                            window.app_handle().exit(0);
                        }
                    }
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("运行 BrowserNest 桌面应用失败");
}

/// 按需创建或前置显示主窗口（同时恢复后台任务正常优先级）
pub fn open_main_window(app: &AppHandle, webview2_dir: Option<&Path>) -> bool {
    if let Some(state) = app.try_state::<AppState>() {
        if let Ok(guard) = state.core.read() {
            if let Some(core) = guard.as_ref() {
                core.set_background_low_priority(false);
            }
        }
    }
    if let Some(existing) = app.get_webview_window("main") {
        let _ = existing.unminimize();
        let _ = existing.show();
        let _ = existing.set_focus();
        return true;
    }

    let mut builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("BrowserNest - Brave 账号与 AI 受控协作")
        .inner_size(1060.0, 720.0)
        .min_inner_size(860.0, 560.0)
        .center();

    if let Some(dir) = webview2_dir {
        if !dir.as_os_str().is_empty() {
            let _ = std::fs::create_dir_all(dir);
            builder = builder.data_directory(dir.to_path_buf());
        }
    }

    match builder.build() {
        Ok(win) => {
            let _ = win.show();
            let _ = win.set_focus();
            true
        }
        Err(e) => {
            tracing::error!("创建 WebView2 主窗口失败: {}", e);
            false
        }
    }
}

/// 初始化系统托盘图标、左键直显主窗口与右键菜单（退出前检查是否有进行中的关键磁盘任务，Bug 07）
fn setup_tray(
    app: &AppHandle,
    wv2_slot: Arc<RwLock<PathBuf>>,
    core_slot: Arc<RwLock<Option<Arc<CoreManager>>>>,
) -> tauri::Result<()> {
    let show_item = MenuItemBuilder::with_id("show", "打开 BrowserNest 主窗口").build(app)?;
    let quit_item =
        MenuItemBuilder::with_id("quit", "退出管理器（不关闭运行中的 Brave）").build(app)?;
    let menu = MenuBuilder::new(app)
        .items(&[&show_item, &quit_item])
        .build()?;

    let wv2_for_menu = Arc::clone(&wv2_slot);
    let wv2_for_click = Arc::clone(&wv2_slot);
    let core_for_quit = Arc::clone(&core_slot);

    let mut tray_builder = TrayIconBuilder::new()
        .tooltip("BrowserNest（Brave 多环境管理 · 本地 CDP）")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(move |tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let dir = wv2_for_click.read().ok().map(|d| d.clone());
                open_main_window(tray.app_handle(), dir.as_deref());
            }
        })
        .on_menu_event(move |app, event| match event.id().as_ref() {
            "show" => {
                let dir = wv2_for_menu.read().ok().map(|d| d.clone());
                open_main_window(app, dir.as_deref());
            }
            "quit" => {
                // Bug 07：检查是否正在执行备份/恢复/删除/切号等关键任务，避免强退中断磁盘写入
                let core_opt = core_for_quit.read().ok().and_then(|g| g.clone());
                let busy = core_opt
                    .as_ref()
                    .is_some_and(|c| c.is_busy_with_critical_op());
                if busy {
                    tracing::warn!("检测到有正在进行的备份/恢复/切换关键任务，已拦截托盘立即退出。");
                    let dir = wv2_for_menu.read().ok().map(|d| d.clone());
                    open_main_window(app, dir.as_deref());
                    return;
                }
                if let Some(core) = core_opt {
                    core.shutdown_background_services();
                }
                app.exit(0);
            }
            _ => {}
        });

    if let Some(icon) = app.default_window_icon() {
        tray_builder = tray_builder.icon(icon.clone());
    }

    let _ = tray_builder.build(app)?;
    Ok(())
}
