//! Windows 桌面快捷方式生成与当前用户 `PATH` 环境变量管理。

use crate::error::{CoreError, CoreResult};
use crate::storage::{check_no_reparse_points_in_ancestors, get_free_space_bytes, normalize_path_for_compare, to_extended_path, to_wide_null, wide_buf_to_string};
use browsernest_protocol::{CliPathStatus, ErrorCode};
use std::fs;
use std::io::{Read, Write};
use std::os::windows::fs::MetadataExt;
use uuid::Uuid;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, LPARAM, WPARAM};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_WRITE, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE,
};
use zip::write::SimpleFileOptions;
use zip::ZipWriter;
use windows::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
};

/// 统计目录总体积（使用扩展长度路径与 `symlink_metadata`，过滤重解析点/Junction 防止循环引用）
pub fn compute_dir_size_bytes(dir: &Path) -> u64 {
    compute_dir_size_bounded(dir, 0)
}

fn compute_dir_size_bounded(dir: &Path, depth: usize) -> u64 {
    const MAX_DIR_DEPTH: usize = 64;
    if depth > MAX_DIR_DEPTH {
        return 0;
    }
    let ext = to_extended_path(dir);
    let Ok(dir_meta) = fs::symlink_metadata(&ext) else {
        return 0;
    };
    if dir_meta.file_attributes() & 0x400 != 0 {
        return 0;
    }
    let Ok(entries) = fs::read_dir(&ext) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&p) {
            // 严格跳过 Windows 符号链接与 Directory Junction（FILE_ATTRIBUTE_REPARSE_POINT = 0x400）
            if meta.file_attributes() & 0x400 != 0 || meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() {
                total = total.saturating_add(compute_dir_size_bounded(&p, depth + 1));
            }
        }
    }
    total
}

/// 读取当前用户注册表 `HKCU\Environment\Path`
///
/// 严格区分「键/值不存在（ERROR_FILE_NOT_FOUND）或值为空」与「真实注册表读取失败」：
/// 发生权限不足或系统错误时必须返回 `Err`，绝不返回空字符串以免后续写回时清空用户原有 PATH（Bug 09）。
fn read_user_path_raw() -> CoreResult<String> {
    let subkey = to_wide_null("Environment");
    let val_name = to_wide_null("Path");
    let mut hkey = HKEY::default();
    let res = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
    if res == ERROR_FILE_NOT_FOUND {
        return Ok(String::new());
    }
    if res != ERROR_SUCCESS {
        return Err(CoreError::new(
            ErrorCode::StorageError,
            format!("读取用户环境变量注册表键失败（错误码：{}），已中止 PATH 操作以防覆盖原有配置。", res.0),
        ));
    }

    let mut reg_type = REG_VALUE_TYPE::default();
    let mut len = 0u32;
    let q1 = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            Some(&mut reg_type),
            None,
            Some(&mut len),
        )
    };
    if q1 == ERROR_FILE_NOT_FOUND || (q1 == ERROR_SUCCESS && len == 0) {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        return Ok(String::new());
    }
    if q1 != ERROR_SUCCESS {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        return Err(CoreError::new(
            ErrorCode::StorageError,
            format!("查询用户 PATH 注册表值长度失败（错误码：{}），已中止操作以防覆盖原有配置。", q1.0),
        ));
    }

    let mut buf = vec![0u8; len as usize];
    let q2 = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(buf.as_mut_ptr()),
            Some(&mut len),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if q2 != ERROR_SUCCESS {
        return Err(CoreError::new(
            ErrorCode::StorageError,
            format!("读取用户 PATH 注册表值失败（错误码：{}），已中止操作以防覆盖原有配置。", q2.0),
        ));
    }

    let u16s: Vec<u16> = buf[..len as usize]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    Ok(wide_buf_to_string(&u16s))
}

/// 写入当前用户注册表 `HKCU\Environment\Path` 并广播 `WM_SETTINGCHANGE`
fn write_user_path_raw(new_path: &str) -> CoreResult<()> {
    let subkey = to_wide_null("Environment");
    let val_name = to_wide_null("Path");
    let data_w = to_wide_null(new_path);
    let data_bytes: Vec<u8> = data_w.iter().flat_map(|w| w.to_le_bytes()).collect();

    let mut hkey = HKEY::default();
    let res = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    if res != ERROR_SUCCESS {
        return Err(CoreError::new(
            ErrorCode::StorageError,
            "无法打开 HKCU\\Environment 注册表项。",
        ));
    }

    let set_res = unsafe {
        RegSetValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            0,
            REG_EXPAND_SZ,
            Some(&data_bytes),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if set_res != ERROR_SUCCESS {
        return Err(CoreError::new(
            ErrorCode::StorageError,
            "写入用户 PATH 环境变量失败。",
        ));
    }

    // 广播环境变量变更消息，使新打开的终端与 AI Agent 立即感知
    let env_w = to_wide_null("Environment");
    let mut _result = 0usize;
    unsafe {
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(env_w.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            2000,
            Some(&mut _result),
        );
    }
    Ok(())
}

/// 检查当前程序目录（`browsernest-cli.exe` 所在目录）是否已加入当前用户 `PATH`
pub fn get_cli_path_status() -> CoreResult<CliPathStatus> {
    let exe = std::env::current_exe().map_err(|e| {
        CoreError::new(ErrorCode::InternalError, format!("无法获取当前程序路径：{e}"))
    })?;
    let exe_dir = exe.parent().ok_or_else(|| {
        CoreError::new(ErrorCode::InternalError, "无法解析程序所在目录。")
    })?;
    let cli_exists = exe_dir.join("browsernest-cli.exe").exists();
    let target_norm = normalize_path_for_compare(exe_dir);
    let raw = read_user_path_raw()?;
    let in_user_path = raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|entry| normalize_path_for_compare(Path::new(entry)) == target_norm);

    Ok(CliPathStatus {
        exe_dir: exe_dir.to_string_lossy().to_string(),
        cli_exists,
        in_user_path,
    })
}

/// 将当前程序目录加入或移出当前用户 `PATH`
pub fn set_cli_in_user_path(enable: bool) -> CoreResult<CliPathStatus> {
    let status = get_cli_path_status()?;
    let exe_dir_path = Path::new(&status.exe_dir);
    let target_norm = normalize_path_for_compare(exe_dir_path);

    let raw = read_user_path_raw()?;
    let mut entries: Vec<String> = raw
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
        .collect();

    if enable {
        if !entries
            .iter()
            .any(|e| normalize_path_for_compare(Path::new(e)) == target_norm)
        {
            entries.push(status.exe_dir.clone());
            write_user_path_raw(&entries.join(";"))?;
        }
    } else {
        let before = entries.len();
        entries.retain(|e| normalize_path_for_compare(Path::new(e)) != target_norm);
        if entries.len() != before {
            write_user_path_raw(&entries.join(";"))?;
        }
    }

    get_cli_path_status()
}

/// 清理文件名中的非法 Windows 字符，生成安全的快捷方式文件名
fn sanitize_shortcut_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_end_matches('.');
    if trimmed.is_empty() {
        "BrowserNest-Profile".to_string()
    } else {
        trimmed.to_string()
    }
}

/// 获取当前用户真实桌面路径（优先读取 Windows `User Shell Folders\Desktop` 以兼容 OneDrive / 桌面重定向）
fn get_user_desktop_dir() -> CoreResult<PathBuf> {
    if let Some(reg_desktop) = read_desktop_from_user_shell_folders() {
        if reg_desktop.is_dir() {
            return Ok(reg_desktop);
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let desktop = PathBuf::from(profile).join("Desktop");
        if desktop.exists() && desktop.is_dir() {
            return Ok(desktop);
        }
    }
    Err(CoreError::new(
        ErrorCode::StorageUnavailable,
        "无法定位当前用户的桌面目录。",
    ))
}

fn read_desktop_from_user_shell_folders() -> Option<PathBuf> {
    let subkey = to_wide_null(r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders");
    let value_name = to_wide_null("Desktop");
    let mut hkey = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let mut val_type = REG_VALUE_TYPE::default();
    let mut byte_len = 0u32;
    let q1 = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        )
    };
    if q1 != ERROR_SUCCESS || byte_len == 0 {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        return None;
    }
    let mut buf = vec![0u8; byte_len as usize];
    let q2 = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut val_type),
            Some(buf.as_mut_ptr()),
            Some(&mut byte_len),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if q2 != ERROR_SUCCESS {
        return None;
    }
    let u16s: Vec<u16> = buf
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    let raw = wide_buf_to_string(&u16s);
    if raw.trim().is_empty() {
        return None;
    }
    // 展开 %USERPROFILE% / %OneDrive% 等常见环境变量占位符
    let mut expanded = raw;
    for var in ["USERPROFILE", "OneDrive", "OneDriveConsumer", "OneDriveCommercial"] {
        let token = format!("%{var}%");
        if expanded.to_ascii_lowercase().contains(&token.to_ascii_lowercase()) {
            if let Ok(val) = std::env::var(var) {
                let lower = expanded.to_ascii_lowercase();
                let t_lower = token.to_ascii_lowercase();
                if let Some(idx) = lower.find(&t_lower) {
                    let mut out = String::new();
                    out.push_str(&expanded[..idx]);
                    out.push_str(&val);
                    out.push_str(&expanded[idx + token.len()..]);
                    expanded = out;
                }
            }
        }
    }
    Some(PathBuf::from(expanded.trim()))
}

/// Create a shortcut targeting the controlled CLI, never Brave directly.
/// 若同名 `.lnk` 已被其他环境占用，自动附加短 UUID 后缀防止重名覆盖。
pub fn create_brave_desktop_shortcut(profile_name: &str, uuid: &str) -> CoreResult<String> {
    let desktop = get_user_desktop_dir()?;
    let safe_name = sanitize_shortcut_filename(profile_name);
    let short_id: String = uuid.chars().take(8).collect();
    let default_lnk = desktop.join(format!("Brave - {safe_name}.lnk"));
    let lnk_path = if default_lnk.exists() {
        // 若已存在同名快捷方式，检查其内容是否包含本 UUID；否则加短 UUID 避免覆盖其他环境的快捷方式
        let owned_by_self = fs::read(&default_lnk)
            .map(|bytes| {
                let ascii_match = bytes
                    .windows(uuid.len())
                    .any(|w| w.eq_ignore_ascii_case(uuid.as_bytes()));
                let utf16_uuid: Vec<u8> = uuid
                    .encode_utf16()
                    .flat_map(|c| c.to_le_bytes())
                    .collect();
                let utf16_match = bytes
                    .windows(utf16_uuid.len())
                    .any(|w| w == utf16_uuid.as_slice());
                ascii_match || utf16_match
            })
            .unwrap_or(false);
        if owned_by_self {
            default_lnk
        } else {
            desktop.join(format!("Brave - {safe_name} ({short_id}).lnk"))
        }
    } else {
        default_lnk
    };
    let cli_exe = std::env::current_exe()?.with_file_name("browsernest-cli.exe");
    if !cli_exe.is_file() {
        return Err(CoreError::new(ErrorCode::CoreUnavailable, "未找到同目录 browsernest-cli.exe，请先完成便携打包。"));
    }
    // No --switch by default: opening a shortcut must not silently interrupt another account.
    let args = format!("open --id {uuid} --json");

    // 通过环境变量传参给 PowerShell，杜绝任何字符串拼接注入风险
    let ps_script = r#"
$ws = New-Object -ComObject WScript.Shell
$sc = $ws.CreateShortcut($env:BN_LNK_PATH)
$sc.TargetPath = $env:BN_TARGET_EXE
$sc.Arguments = $env:BN_ARGS
$sc.WorkingDirectory = $env:BN_WORK_DIR
$sc.Description = $env:BN_DESC
$sc.IconLocation = "$env:BN_TARGET_EXE,0"
$sc.Save()
"#;

    let work_dir = cli_exe
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();

    let status = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", ps_script])
        .env("BN_LNK_PATH", &lnk_path)
        .env("BN_TARGET_EXE", &cli_exe)
        .env("BN_ARGS", &args)
        .env("BN_WORK_DIR", &work_dir)
        .env("BN_DESC", format!("BrowserNest 独立 Brave 环境：{profile_name}"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| {
            CoreError::new(
                ErrorCode::InternalError,
                format!("调用系统快捷方式创建接口失败：{e}"),
            )
        })?;

    if !status.success() || !lnk_path.exists() {
        return Err(CoreError::new(
            ErrorCode::StorageError,
            "创建桌面快捷方式失败。",
        ));
    }

    Ok(lnk_path.to_string_lossy().to_string())
}

/// 当前用户开机自启动注册表键与值名
const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "BrowserNest";

/// 查询是否已开启当前用户“开机静默自启到托盘”且指向当前可执行文件位置
pub fn get_auto_start_enabled() -> bool {
    let Ok(cur_exe) = std::env::current_exe() else {
        return false;
    };
    let expected = format!("\"{}\" --background", cur_exe.to_string_lossy()).to_lowercase();

    let subkey = to_wide_null(RUN_SUBKEY);
    let val_name = to_wide_null(RUN_VALUE_NAME);
    let mut hkey = HKEY::default();
    let res = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
    if res != ERROR_SUCCESS {
        return false;
    }

    let mut reg_type = REG_VALUE_TYPE::default();
    let mut len = 0u32;
    let q1 = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            Some(&mut reg_type),
            None,
            Some(&mut len),
        )
    };
    if q1 != ERROR_SUCCESS || len == 0 {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        return false;
    }

    let mut buf = vec![0u8; len as usize];
    let q2 = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(buf.as_mut_ptr()),
            Some(&mut len),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if q2 != ERROR_SUCCESS {
        return false;
    }

    let u16s: Vec<u16> = buf[..len as usize]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    let actual = wide_buf_to_string(&u16s).trim().to_lowercase();
    actual == expected
}

/// 开启或关闭当前用户开机静默自启动（以 `--background` 启动至系统托盘）
pub fn set_auto_start_enabled(enable: bool) -> CoreResult<bool> {
    let subkey = to_wide_null(RUN_SUBKEY);
    let val_name = to_wide_null(RUN_VALUE_NAME);
    let mut hkey = HKEY::default();

    let res = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    if res != ERROR_SUCCESS {
        return Err(CoreError::new(
            ErrorCode::StorageError,
            "无法访问当前用户开机自启动注册表项。",
        ));
    }

    if enable {
        let exe = std::env::current_exe().map_err(|e| {
            unsafe {
                let _ = RegCloseKey(hkey);
            }
            CoreError::new(ErrorCode::InternalError, format!("无法获取当前程序路径：{e}"))
        })?;
        let cmd = format!("\"{}\" --background", exe.to_string_lossy());
        let cmd_w = to_wide_null(&cmd);
        let bytes: Vec<u8> = cmd_w.iter().flat_map(|w| w.to_le_bytes()).collect();
        let set_res = unsafe {
            RegSetValueExW(hkey, PCWSTR(val_name.as_ptr()), 0, REG_SZ, Some(&bytes))
        };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        if set_res != ERROR_SUCCESS {
            return Err(CoreError::new(
                ErrorCode::StorageError,
                "写入开机自启动项失败。",
            ));
        }
        Ok(true)
    } else {
        let del_res = unsafe { RegDeleteValueW(hkey, PCWSTR(val_name.as_ptr())) };
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        // Bug 16：仅允许删除成功或键本就不存在，其他注册表权限/写入错误必须真实上报
        if del_res != ERROR_SUCCESS && del_res != ERROR_FILE_NOT_FOUND {
            return Err(CoreError::new(
                ErrorCode::StorageError,
                format!("关闭开机自启动失败（注册表错误码：{}）。", del_res.0),
            ));
        }
        Ok(false)
    }
}

/// 100% 可再生的 Brave/Chromium 缓存相对路径清单（严禁包含 Cookie / Login Data / Local Storage / Extensions）
const REGENERABLE_CACHE_REL_DIRS: &[&str] = &[
    "ShaderCache",
    "GrShaderCache",
    "GraphiteDawnCache",
    "Crashpad\\reports",
    "Default\\Cache",
    "Default\\Code Cache",
    "Default\\GPUCache",
    "Default\\DawnCache",
    "Default\\DawnGraphiteCache",
    "Default\\DawnWebGPUCache",
];

/// 仅清理可再生的 Brave 垃圾缓存（保留全部登录态、Cookie 与扩展），返回 `(释放字节数, 清理目录数)`
pub fn clear_brave_regenerable_cache(user_data_dir: &Path) -> CoreResult<(u64, usize)> {
    // Bug 14：目标 user-data 目录不存在时必须报错，避免误报“清理成功”
    if !to_extended_path(user_data_dir).is_dir() {
        return Err(CoreError::new(
            ErrorCode::StorageUnavailable,
            format!(
                "目标浏览器数据目录不存在，无法清理缓存：{}",
                user_data_dir.display()
            ),
        ));
    }
    check_no_reparse_points_in_ancestors(user_data_dir)?;

    let mut freed_bytes = 0u64;
    let mut removed_dirs = 0usize;

    for rel in REGENERABLE_CACHE_REL_DIRS {
        let target = user_data_dir.join(rel);
        let ext = to_extended_path(&target);
        if ext.exists() && ext.is_dir() {
            check_no_reparse_points_in_ancestors(&target)?;
            let size = compute_dir_size_bytes(&target);
            fs::remove_dir_all(&ext)?;
            freed_bytes = freed_bytes.saturating_add(size);
            removed_dirs += 1;
        }
    }

    Ok((freed_bytes, removed_dirs))
}

/// 判断冷备份时是否应跳过该相对路径（跳过可再生大缓存与进程锁文件，完整保留登录态与扩展）
fn should_skip_in_backup(rel_path: &str) -> bool {
    let lower = rel_path.replace('/', "\\").to_ascii_lowercase();
    for cache_dir in REGENERABLE_CACHE_REL_DIRS {
        let c = cache_dir.to_ascii_lowercase();
        if lower == c || lower.starts_with(&format!("{c}\\")) {
            return true;
        }
    }
    let file_name = lower.rsplit('\\').next().unwrap_or(&lower);
    matches!(
        file_name,
        "lockfile" | "singletonlock" | "singletoncookie" | "singletonsocket" | "devtoolsactiveport"
    )
}

/// 将已停止环境的 `user-data` 打包为轻量冷备份 `.zip`（自动排除垃圾缓存与锁文件），返回 `(文件数, 压缩包大小)`
const BACKUP_MANIFEST: &str = ".browsernest-backup.json";
const MAX_RESTORE_BYTES: u64 = 100 * 1024 * 1024 * 1024;
const MAX_RESTORE_FILES: usize = 500_000;

#[derive(serde::Serialize, serde::Deserialize)]
struct BackupManifest {
    version: u32,
    profile_id: String,
    file_count: usize,
    /// v2 新增：关键配置文件（如 `default/preferences`、`local state`）的 SHA-256 摘要，保障恢复完整性（Bug 04）
    #[serde(default)]
    key_sha256: std::collections::BTreeMap<String, String>,
}

/// 纯标准库实现标准 FIPS 180-4 SHA-256，返回 64 位小写十六进制摘要（零外部依赖）
pub fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, &chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    h.iter().map(|v| format!("{v:08x}")).collect()
}

fn is_key_backup_integrity_file(norm_lower_rel: &str) -> bool {
    matches!(
        norm_lower_rel,
        "default/preferences" | "local state" | "default/secure preferences"
    )
}

fn require_regular_tree_entry(path: &Path) -> CoreResult<std::fs::Metadata> {
    let meta = fs::symlink_metadata(to_extended_path(path))?;
    if meta.file_attributes() & 0x400 != 0 {
        return Err(CoreError::new(ErrorCode::UnsafePath, format!("备份路径包含重解析点：{}", path.display())));
    }
    Ok(meta)
}

pub fn backup_user_data_to_zip(
    user_data_dir: &Path,
    dest_zip_path: &Path,
    profile_id: &str,
) -> CoreResult<(usize, u64)> {
    check_no_reparse_points_in_ancestors(user_data_dir)?;
    if !user_data_dir.join("Default").join("Preferences").is_file() {
        return Err(CoreError::new(ErrorCode::StorageUnavailable, "环境数据缺失，拒绝创建不完整备份。"));
    }
    let parent = dest_zip_path.parent().ok_or_else(|| CoreError::new(ErrorCode::UnsafePath, "无效备份路径。"))?;
    check_no_reparse_points_in_ancestors(parent)?;
    fs::create_dir_all(to_extended_path(parent))?;
    let temp = parent.join(format!(".backup-{}.tmp", Uuid::new_v4()));
    let result = (|| -> CoreResult<(usize, u64)> {
        let file = fs::OpenOptions::new().write(true).create_new(true).open(to_extended_path(&temp))?;
        let mut zip = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated).unix_permissions(0o600).large_file(true);
        let mut count = 0usize;
        let mut total_bytes = 0u64;
        let mut key_sha256 = std::collections::BTreeMap::new();
        let free_space = get_free_space_bytes(parent)?;
        let mut stack = vec![(user_data_dir.to_path_buf(), String::new())];
        while let Some((dir, prefix)) = stack.pop() {
            for entry in fs::read_dir(to_extended_path(&dir))? {
                let entry = entry?;
                let fname = entry.file_name().into_string().map_err(|_| CoreError::new(ErrorCode::UnsafePath, "备份文件名不是有效 Unicode。"))?;
                let rel = if prefix.is_empty() { fname.clone() } else { format!("{prefix}/{fname}") };
                if should_skip_in_backup(&rel) { continue; }
                if rel.eq_ignore_ascii_case(BACKUP_MANIFEST) {
                    return Err(CoreError::new(ErrorCode::UnsafePath, "源目录包含保留备份清单名称。"));
                }
                let path = dir.join(&fname);
                let meta = require_regular_tree_entry(&path)?;
                if meta.is_dir() {
                    stack.push((path, rel));
                } else if meta.is_file() {
                    if count + 1 >= MAX_RESTORE_FILES {
                        return Err(CoreError::new(ErrorCode::StorageError, "备份文件数超出安全上限，已中止备份。"));
                    }
                    total_bytes = total_bytes
                        .checked_add(meta.len())
                        .ok_or_else(|| CoreError::new(ErrorCode::StorageError, "备份体积计算溢出。"))?;
                    if total_bytes > MAX_RESTORE_BYTES {
                        return Err(CoreError::new(ErrorCode::StorageError, "备份总体积超出安全上限，已中止备份。"));
                    }
                    if total_bytes.saturating_add(64 * 1024 * 1024) > free_space {
                        return Err(CoreError::new(ErrorCode::InsufficientSpace, "备份目标磁盘剩余空间不足，已中止备份。"));
                    }
                    let norm_lower = rel.replace('\\', "/").to_ascii_lowercase();
                    if is_key_backup_integrity_file(&norm_lower) {
                        let bytes = fs::read(to_extended_path(&path))?;
                        if bytes.len() as u64 != meta.len() {
                            return Err(CoreError::new(ErrorCode::StorageError, "备份过程中关键配置文件大小变化。"));
                        }
                        if serde_json::from_slice::<serde_json::Value>(&bytes).is_err() {
                            return Err(CoreError::new(
                                ErrorCode::StorageError,
                                format!("源环境关键配置文件 {rel} JSON 损坏，已中止创建无效备份。"),
                            ));
                        }
                        key_sha256.insert(norm_lower, sha256_hex(&bytes));
                        zip.start_file(&rel, options).map_err(|e| CoreError::new(ErrorCode::StorageError, format!("ZIP 条目写入失败：{e}")))?;
                        zip.write_all(&bytes)?;
                    } else {
                        let mut src = fs::File::open(to_extended_path(&path))?;
                        zip.start_file(&rel, options).map_err(|e| CoreError::new(ErrorCode::StorageError, format!("ZIP 条目写入失败：{e}")))?;
                        let copied = std::io::copy(&mut src, &mut zip)?;
                        if copied != meta.len() {
                            return Err(CoreError::new(ErrorCode::StorageError, "备份过程中源文件大小变化。"));
                        }
                    }
                    count += 1;
                } else {
                    return Err(CoreError::new(ErrorCode::UnsafePath, "无法备份特殊文件。"));
                }
            }
        }
        if count == 0 {
            return Err(CoreError::new(ErrorCode::StorageError, "拒绝空备份。"));
        }
        let manifest = BackupManifest {
            version: 2,
            profile_id: profile_id.to_owned(),
            file_count: count,
            key_sha256,
        };
        zip.start_file(BACKUP_MANIFEST, options).map_err(|e| CoreError::new(ErrorCode::StorageError, e.to_string()))?;
        zip.write_all(serde_json::to_string(&manifest)?.as_bytes())?;
        let finished = zip.finish().map_err(|e| CoreError::new(ErrorCode::StorageError, format!("ZIP 完成失败：{e}")))?;
        finished.sync_all()?;
        drop(finished);
        let file = fs::File::open(to_extended_path(&temp))?;
        let mut check = zip::ZipArchive::new(file).map_err(|e| CoreError::new(ErrorCode::StorageError, e.to_string()))?;
        if check.len() != count + 1 {
            return Err(CoreError::new(ErrorCode::StorageError, "备份文件清单数量不一致。"));
        }
        for i in 0..check.len() {
            let mut entry = check.by_index(i).map_err(|e| CoreError::new(ErrorCode::StorageError, e.to_string()))?;
            std::io::copy(&mut entry, &mut std::io::sink())?;
        }
        drop(check);
        let size = fs::metadata(to_extended_path(&temp))?.len();
        if dest_zip_path.exists() {
            return Err(CoreError::new(ErrorCode::StorageError, "同名备份已经存在。"));
        }
        fs::rename(to_extended_path(&temp), to_extended_path(dest_zip_path))?;
        Ok((count, size))
    })();
    if result.is_err() { let _ = fs::remove_file(to_extended_path(&temp)); }
    result
}

pub fn build_backup_filename(profile_name: &str) -> String {
    let safe = sanitize_shortcut_filename(profile_name);
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    format!("{safe}-{ts}-{}.zip", Uuid::new_v4())
}

/// 按环境 UUID 自动滚动清理超出保留上限的旧冷备份：
/// 只统计完整读取校验通过的归档（清单可解析、条目数一致、关键文件摘要匹配），损坏归档不计入保留额度也不删除；
/// 最新一份通过校验的归档始终受保护。
pub fn prune_old_backups_for_profile(
    backups_dir: &Path,
    profile_id: &str,
    keep_latest: usize,
) -> usize {
    if keep_latest == 0 || !backups_dir.is_dir() {
        return 0;
    }
    if check_no_reparse_points_in_ancestors(backups_dir).is_err() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(to_extended_path(backups_dir)) else {
        return 0;
    };
    let mut owned: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let is_zip = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
        if !is_zip {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(to_extended_path(&path)) else {
            continue;
        };
        if !meta.is_file() || (meta.file_attributes() & 0x400) != 0 {
            continue;
        }
        if !is_validated_backup_archive(&path, profile_id) {
            continue;
        }
        let mtime = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        owned.push((mtime, path));
    }
    if owned.len() <= keep_latest {
        return 0;
    }
    owned.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut removed = 0usize;
    for (_, old_path) in owned.into_iter().skip(keep_latest) {
        if fs::remove_file(to_extended_path(&old_path)).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// 完整读取归档并核对清单、条目数量与关键文件摘要，确认备份真正可恢复
fn is_validated_backup_archive(path: &Path, profile_id: &str) -> bool {
    let Ok(file) = fs::File::open(to_extended_path(path)) else {
        return false;
    };
    let Ok(mut archive) = zip::ZipArchive::new(file) else {
        return false;
    };
    let mut manifest: Option<BackupManifest> = None;
    for index in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(index) else {
            return false;
        };
        let Some(rel) = entry.enclosed_name() else {
            return false;
        };
        if rel.to_string_lossy().eq_ignore_ascii_case(BACKUP_MANIFEST) {
            if entry.size() > 16384 {
                return false;
            }
            let Ok(parsed) = serde_json::from_reader::<_, BackupManifest>(entry.take(16384)) else {
                return false;
            };
            manifest = Some(parsed);
            continue;
        }
        if std::io::copy(&mut entry, &mut std::io::sink()).is_err() {
            return false;
        }
    }
    let Some(manifest) = manifest else {
        return false;
    };
    if manifest.profile_id != profile_id || !matches!(manifest.version, 1 | 2) {
        return false;
    }
    if archive.len() != manifest.file_count + 1 {
        return false;
    }
    for (rel_key, expected_hash) in &manifest.key_sha256 {
        let mut bytes = Vec::new();
        if !read_archive_entry(&mut archive, rel_key, &mut bytes) {
            return false;
        }
        if !sha256_hex(&bytes).eq_ignore_ascii_case(expected_hash) {
            return false;
        }
    }
    true
}

/// 按规范化相对路径读取归档条目（大小写无关，与备份清单登记的键一致）
fn read_archive_entry(archive: &mut zip::ZipArchive<std::fs::File>, rel_key: &str, out: &mut Vec<u8>) -> bool {
    let count = archive.len();
    for index in 0..count {
        let Ok(mut entry) = archive.by_index(index) else {
            return false;
        };
        let matches = entry.enclosed_name().is_some_and(|name| {
            name.to_string_lossy().replace('\\', "/").to_ascii_lowercase() == rel_key
        });
        if matches {
            return std::io::copy(&mut entry, out).is_ok();
        }
    }
    false
}

/// Recover a restore interrupted between the two directory renames. Never
/// guess between multiple candidates or delete an existing snapshot.
pub fn recover_interrupted_restore(user_data_dir: &Path) -> CoreResult<()> {
    if user_data_dir.exists() { return Ok(()); }
    let parent = user_data_dir.parent().ok_or_else(|| CoreError::new(ErrorCode::UnsafePath, "环境目录无父路径。"))?;
    if !parent.is_dir() { return Ok(()); }
    check_no_reparse_points_in_ancestors(parent)?;
    let mut candidates = Vec::new();
    for entry in fs::read_dir(to_extended_path(parent))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if let Some(id) = name.strip_prefix(".user-data-rollback-") {
            if Uuid::parse_str(id).is_ok() {
                let old = parent.join(&name);
                let stage = parent.join(format!(".restore-staging-{id}"));
                if stage.is_dir() && old.join("Default").join("Preferences").is_file() {
                    check_no_reparse_points_in_ancestors(&old)?;
                    check_no_reparse_points_in_ancestors(&stage)?;
                    candidates.push((old, stage));
                }
            }
        }
    }
    if candidates.len() > 1 {
        return Err(CoreError::new(ErrorCode::StorageError, "存在多个中断恢复候选目录，请人工确认，原始数据未删除。"));
    }
    if let Some((old, stage)) = candidates.pop() {
        fs::rename(to_extended_path(&old), to_extended_path(user_data_dir))?;
        // 恢复原目录成功后安全清理配对的 .restore-staging-<id> 暂存目录，防止磁盘空间泄漏
        if check_no_reparse_points_in_ancestors(&stage).is_ok() {
            let _ = fs::remove_dir_all(to_extended_path(&stage));
        }
    }
    Ok(())
}

/// 从冷备份 ZIP 安全还原 `user-data`（防 Zip Slip 路径穿越 + 先解压暂存再原子替换，失败回滚原数据）
///
/// 当 `allow_legacy_without_manifest = true` 时，在人工显式确认的前提下兼容导入旧版无 `.browsernest-backup.json` 清单的合法 Brave 备份，
/// 但仍强制校验路径安全、防 Zip Slip、必含 `Default/Preferences`、大小与磁盘空间上限。
/// 解压并校验冷备份 ZIP，返回同卷暂存目录标识与文件数；不触碰现有环境目录。
pub(crate) fn stage_zip_for_restore(
    zip_path: &Path,
    user_data_dir: &Path,
    profile_id: &str,
    allow_legacy_without_manifest: bool,
) -> CoreResult<(Uuid, usize)> {
    let parent = user_data_dir.parent().ok_or_else(|| {
        CoreError::new(ErrorCode::UnsafePath, "无法解析环境目录父路径。")
    })?;
    check_no_reparse_points_in_ancestors(parent)?;
    // 支持原 user-data 意外丢失时直接从冷备份 ZIP 重建修复（Bug 12），但若父目录存在残留中断恢复目录则先尝试/要求处理
    fs::create_dir_all(to_extended_path(parent))?;
    if user_data_dir.exists() {
        check_no_reparse_points_in_ancestors(user_data_dir)?;
        if !user_data_dir.is_dir() {
            return Err(CoreError::new(
                ErrorCode::UnsafePath,
                "目标 user-data 路径不是有效目录，拒绝覆盖。",
            ));
        }
    } else {
        // 若原目录缺失且存在唯一中断恢复快照，拒绝盲覆盖；若确实干净丢失，允许从 ZIP 重建
        recover_interrupted_restore(user_data_dir)?;
    }
    if !zip_path.exists() || !zip_path.is_file() {
        return Err(CoreError::new(
            ErrorCode::StorageUnavailable,
            format!("备份文件不存在：{}", zip_path.display()),
        ));
    }

    let file = fs::File::open(to_extended_path(zip_path))?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| {
        CoreError::new(ErrorCode::StorageError, format!("无效的冷备份 ZIP 文件：{e}"))
    })?;

    if archive.is_empty() {
        return Err(CoreError::new(
            ErrorCode::StorageError,
            "所选 ZIP 备份为空，已拒绝恢复。",
        ));
    }

    // 校验备份清单与归属身份：大小写无关查找清单，找到多个或清单损坏时绝不回退为旧版无清单放行（防串号绕过）
    let mut manifest_indices = Vec::new();
    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|e| {
            CoreError::new(ErrorCode::StorageError, format!("读取 ZIP 目录项失败：{e}"))
        })?;
        if let Some(rel) = entry.enclosed_name() {
            if rel.to_string_lossy().eq_ignore_ascii_case(BACKUP_MANIFEST) {
                manifest_indices.push(i);
            }
        }
    }
    if manifest_indices.len() > 1 {
        return Err(CoreError::new(
            ErrorCode::InvalidArgument,
            "ZIP 中包含多个备份清单文件，疑似异常压缩包，已拒绝恢复。",
        ));
    }
    let manifest_opt: Option<BackupManifest> = if let Some(&idx) = manifest_indices.first() {
        let entry = archive.by_index(idx).map_err(|e| {
            CoreError::new(ErrorCode::StorageError, format!("读取备份清单失败：{e}"))
        })?;
        if entry.size() > 16384 {
            return Err(CoreError::new(ErrorCode::InvalidArgument, "备份清单过大。"));
        }
        let parsed: BackupManifest = serde_json::from_reader(entry.take(16384)).map_err(|e| {
            CoreError::new(
                ErrorCode::InvalidArgument,
                format!("备份清单 JSON 损坏，已拒绝恢复：{e}"),
            )
        })?;
        Some(parsed)
    } else if allow_legacy_without_manifest {
        None
    } else {
        return Err(CoreError::new(
            ErrorCode::InvalidArgument,
            "旧版或未知来源 ZIP 缺少环境身份清单，拒绝自动覆盖；如确认为旧版合法备份，请勾选“兼容导入旧版备份”后重试。",
        ));
    };
    if let Some(ref manifest) = manifest_opt {
        if !matches!(manifest.version, 1 | 2) || manifest.profile_id != profile_id {
            return Err(CoreError::new(ErrorCode::InvalidArgument, "备份 UUID 或清单版本与当前环境不一致，已拒绝覆盖。"));
        }
        if archive.len() > MAX_RESTORE_FILES || archive.len() != manifest.file_count + 1 {
            return Err(CoreError::new(ErrorCode::InvalidArgument, "备份文件数量不合法。"));
        }
    } else if archive.len() > MAX_RESTORE_FILES {
        return Err(CoreError::new(ErrorCode::InvalidArgument, "旧版备份文件数量超出安全上限。"));
    }
    let mut has_prefs = false;
    let mut total = 0u64;
    let mut names = std::collections::HashSet::new();
    for i in 0..archive.len() {
        let entry = archive.by_index(i).map_err(|e| CoreError::new(ErrorCode::StorageError, e.to_string()))?;
        let rel = entry.enclosed_name().ok_or_else(|| CoreError::new(ErrorCode::UnsafePath, "ZIP 包含越界路径。"))?;
        let norm = rel.to_string_lossy().replace('\\', "/").to_ascii_lowercase();
        for part in norm.split('/') {
            if part.is_empty() || part == "." || part == ".." || part.contains(':') || part.ends_with('.') || part.ends_with(' ') {
                return Err(CoreError::new(ErrorCode::UnsafePath, "ZIP 包含不安全的 Windows 路径。"));
            }
        }
        if !names.insert(norm.clone()) {
            return Err(CoreError::new(ErrorCode::UnsafePath, "ZIP 包含重复文件名。"));
        }
        if entry.unix_mode().is_some_and(|m| m & 0o170000 == 0o120000) {
            return Err(CoreError::new(ErrorCode::UnsafePath, "ZIP 包含符号链接。"));
        }
        if norm == "default/preferences" && !entry.is_dir() { has_prefs = true; }
        total = total.checked_add(entry.size()).ok_or_else(|| CoreError::new(ErrorCode::InvalidArgument, "解压大小溢出。"))?;
    }
    if !has_prefs || total > MAX_RESTORE_BYTES {
        return Err(CoreError::new(ErrorCode::InvalidArgument, "备份缺少 Preferences 或解压大小超限。"));
    }
    if get_free_space_bytes(parent)? < total.saturating_add(64 * 1024 * 1024) {
        return Err(CoreError::new(ErrorCode::InsufficientSpace, "剩余磁盘空间不足以安全恢复。"));
    }

    // 2. 解压至同卷同级暂存目录
    let txid = Uuid::new_v4();
    let staging_dir = parent.join(format!(".restore-staging-{txid}"));
    let ext_staging = to_extended_path(&staging_dir);
    fs::create_dir(&ext_staging)?;

    let mut restored_files = 0usize;
    let extract_res = (|| -> CoreResult<()> {
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| {
                CoreError::new(ErrorCode::StorageError, format!("读取 ZIP 条目失败：{e}"))
            })?;
            let Some(rel) = entry.enclosed_name() else {
                continue;
            };
            if rel.to_string_lossy().eq_ignore_ascii_case(BACKUP_MANIFEST) { continue; }
            let out_path = staging_dir.join(rel);
            let ext_out = to_extended_path(&out_path);
            if entry.is_dir() {
                fs::create_dir_all(&ext_out)?;
            } else {
                if let Some(p) = out_path.parent() {
                    fs::create_dir_all(to_extended_path(p))?;
                }
                let declared = entry.size();
                let mut dst = fs::OpenOptions::new().write(true).create_new(true).open(&ext_out)?;
                let copied = std::io::copy(&mut entry.by_ref().take(declared.saturating_add(1)), &mut dst)?;
                if copied != declared {
                    return Err(CoreError::new(ErrorCode::StorageError, "ZIP 条目解压大小不匹配。"));
                }
                dst.sync_all()?;
                restored_files += 1;
            }
        }
        Ok(())
    })();

    if let Err(e) = extract_res {
        let _ = fs::remove_dir_all(&ext_staging);
        return Err(e);
    }

    // Bug 04：内容完整性二次校验（校验 Default/Preferences、Local State 合法 JSON，并核对 v2 清单 SHA-256 哈希）
    let integrity_res = (|| -> CoreResult<()> {
        let prefs_bytes = fs::read(to_extended_path(&staging_dir.join("Default").join("Preferences")))?;
        if serde_json::from_slice::<serde_json::Value>(&prefs_bytes).is_err() {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "备份中的 Default/Preferences 不是合法 JSON，已拒绝恢复以防损坏原环境。",
            ));
        }
        let local_state_path = staging_dir.join("Local State");
        if to_extended_path(&local_state_path).is_file() {
            let ls_bytes = fs::read(to_extended_path(&local_state_path))?;
            if serde_json::from_slice::<serde_json::Value>(&ls_bytes).is_err() {
                return Err(CoreError::new(
                    ErrorCode::InvalidArgument,
                    "备份中的 Local State 不是合法 JSON，已拒绝恢复。",
                ));
            }
        }
        if let Some(ref manifest) = manifest_opt {
            if manifest.version >= 2 && !manifest.key_sha256.contains_key("default/preferences") {
                return Err(CoreError::new(
                    ErrorCode::InvalidArgument,
                    "v2 备份清单缺少关键文件 default/preferences 的 SHA-256 摘要，已拒绝恢复。",
                ));
            }
            for (rel_key, expected_hash) in &manifest.key_sha256 {
                let target_rel = match rel_key.as_str() {
                    "default/preferences" => staging_dir.join("Default").join("Preferences"),
                    "local state" => staging_dir.join("Local State"),
                    "default/secure preferences" => staging_dir.join("Default").join("Secure Preferences"),
                    _ => {
                        return Err(CoreError::new(
                            ErrorCode::UnsafePath,
                            format!("备份清单包含非受控的校验路径键：{rel_key}"),
                        ));
                    }
                };
                if !to_extended_path(&target_rel).is_file() {
                    return Err(CoreError::new(
                        ErrorCode::StorageError,
                        format!("备份缺失清单登记的关键文件 {rel_key}，完整性校验失败。"),
                    ));
                }
                let actual_bytes = fs::read(to_extended_path(&target_rel))?;
                let actual_hash = sha256_hex(&actual_bytes);
                if !actual_hash.eq_ignore_ascii_case(expected_hash) {
                    return Err(CoreError::new(
                        ErrorCode::StorageError,
                        format!("备份关键文件 {rel_key} SHA-256 校验不匹配，疑似损坏或被篡改，已拒绝恢复。"),
                    ));
                }
            }
        }
        Ok(())
    })();
    if let Err(e) = integrity_res {
        let _ = fs::remove_dir_all(&ext_staging);
        return Err(e);
    }

    Ok((txid, restored_files))
}

pub fn restore_user_data_from_zip(
    zip_path: &Path,
    user_data_dir: &Path,
    profile_id: &str,
) -> CoreResult<usize> {
    restore_user_data_from_zip_with_options(zip_path, user_data_dir, profile_id, false)
}

/// 从冷备份 ZIP 安全还原 `user-data`（先解压暂存再原子替换，失败回滚原数据）
pub fn restore_user_data_from_zip_with_options(
    zip_path: &Path,
    user_data_dir: &Path,
    profile_id: &str,
    allow_legacy_without_manifest: bool,
) -> CoreResult<usize> {
    let (txid, restored_files) = stage_zip_for_restore(zip_path, user_data_dir, profile_id, allow_legacy_without_manifest)?;
    let parent = user_data_dir.parent().ok_or_else(|| {
        CoreError::new(ErrorCode::UnsafePath, "无法解析环境目录父路径。")
    })?;
    let ext_staging = to_extended_path(&parent.join(format!(".restore-staging-{txid}")));
    let rollback_dir = parent.join(format!(".user-data-rollback-{txid}"));
    let ext_user_data = to_extended_path(user_data_dir);
    let ext_rollback = to_extended_path(&rollback_dir);
    let had_old = ext_user_data.exists();
    if had_old {
        if let Err(e) = fs::rename(&ext_user_data, &ext_rollback) {
            let _ = fs::remove_dir_all(&ext_staging);
            return Err(CoreError::new(
                ErrorCode::ProfileBusy,
                format!("无法替换现有数据目录（可能仍有进程占用）：{e}"),
            ));
        }
    }
    if let Err(e) = fs::rename(&ext_staging, &ext_user_data) {
        if had_old {
            if let Err(rollback_error) = fs::rename(&ext_rollback, &ext_user_data) {
                return Err(CoreError::new(ErrorCode::StorageError, format!("恢复失败且回滚失败：{rollback_error}。原数据保留在 {}，请勿启动该环境。原错误：{e}", rollback_dir.display())));
            }
        }
        let _ = fs::remove_dir_all(&ext_staging);
        return Err(CoreError::new(ErrorCode::StorageError, format!("启用恢复目录失败，已回滚原数据：{e}")));
    }
    Ok(restored_files)
}


/// 校验并解析受控的恢复前保底快照目录（仅允许 `.user-data-rollback-<uuid>`）
pub(crate) fn resolve_validated_rollback_snapshot(profile_dir: &Path, snapshot_name: &str) -> CoreResult<PathBuf> {
    let trimmed = snapshot_name.trim();
    let Some(id) = trimmed.strip_prefix(".user-data-rollback-") else {
        return Err(CoreError::new(ErrorCode::UnsafePath, "非法快照目录名。"));
    };
    if Uuid::parse_str(id).is_err() || trimmed.contains(['\\', '/', ':']) {
        return Err(CoreError::new(ErrorCode::UnsafePath, "快照目录名格式非法。"));
    }
    let path = profile_dir.join(trimmed);
    check_no_reparse_points_in_ancestors(&path)?;
    if !to_extended_path(&path).is_dir() {
        return Err(CoreError::new(ErrorCode::ProfileNotFound, "指定的历史快照已不存在。"));
    }
    Ok(path)
}

/// 列出指定环境目录下的所有恢复前保底快照（`.user-data-rollback-<uuid>`）
pub fn list_rollback_snapshots(profile_dir: &Path) -> CoreResult<Vec<(String, PathBuf, u64, String)>> {
    if !to_extended_path(profile_dir).is_dir() {
        return Ok(Vec::new());
    }
    check_no_reparse_points_in_ancestors(profile_dir)?;
    let mut out = Vec::new();
    for entry in fs::read_dir(to_extended_path(profile_dir))? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(id) = name.strip_prefix(".user-data-rollback-") else {
            continue;
        };
        if Uuid::parse_str(id).is_err() {
            continue;
        }
        let full = profile_dir.join(&name);
        let Ok(meta) = fs::symlink_metadata(to_extended_path(&full)) else {
            continue;
        };
        if meta.file_attributes() & 0x400 != 0 || !meta.is_dir() {
            continue;
        }
        let size = compute_dir_size_bytes(&full);
        let modified = meta
            .modified()
            .ok()
            .map(chrono::DateTime::<chrono::Utc>::from)
            .map(|dt| dt.to_rfc3339())
            .unwrap_or_default();
        out.push((name, full, size, modified));
    }
    out.sort_by(|a, b| b.3.cmp(&a.3));
    Ok(out)
}

/// 将指定恢复前快照重新切换回当前环境的 `user-data`（支持外部持久化事务回调 + 严格核验回滚结果，Bug 03 & 16）
pub fn swap_rollback_snapshot_into_user_data(
    profile_dir: &Path,
    user_data_dir: &Path,
    snapshot_name: &str,
) -> CoreResult<()> {
    let backup_name = format!(".user-data-rollback-{}", Uuid::new_v4());
    swap_rollback_snapshot_with_journal(profile_dir, user_data_dir, snapshot_name, &backup_name, |_| Ok(()))
}

pub fn swap_rollback_snapshot_with_journal<F>(
    profile_dir: &Path,
    user_data_dir: &Path,
    snapshot_name: &str,
    backup_current_name: &str,
    mut on_phase: F,
) -> CoreResult<()>
where
    F: FnMut(&str) -> CoreResult<()>,
{
    let snap_dir = resolve_validated_rollback_snapshot(profile_dir, snapshot_name)?;
    check_no_reparse_points_in_ancestors(user_data_dir)?;
    if !snap_dir.join("Default").join("Preferences").is_file() {
        return Err(CoreError::new(
            ErrorCode::StorageUnavailable,
            "该快照缺少 Default/Preferences，拒绝切换恢复。",
        ));
    }

    let ext_user = to_extended_path(user_data_dir);
    let ext_snap = to_extended_path(&snap_dir);
    let backup_current = profile_dir.join(backup_current_name);
    let ext_backup = to_extended_path(&backup_current);
    let had_current = ext_user.exists();

    if had_current {
        fs::rename(&ext_user, &ext_backup).map_err(|e| {
            CoreError::new(ErrorCode::ProfileBusy, format!("无法移动当前数据目录：{e}"))
        })?;
        if let Err(phase_err) = on_phase("snapshot_moved_old") {
            if let Err(rollback_err) = fs::rename(&ext_backup, &ext_user) {
                return Err(CoreError::new(
                    ErrorCode::StorageError,
                    format!(
                        "记录快照切换阶段失败（{}），且自动回滚原目录失败（{rollback_err}）！原数据保留在 {}，请人工核验。",
                        phase_err.message,
                        backup_current.display()
                    ),
                ));
            }
            return Err(phase_err);
        }
    }
    if let Err(e) = fs::rename(&ext_snap, &ext_user) {
        if had_current {
            if let Err(rollback_err) = fs::rename(&ext_backup, &ext_user) {
                return Err(CoreError::new(
                    ErrorCode::StorageError,
                    format!(
                        "切换到历史快照失败（{e}），且自动回滚原目录也失败（{rollback_err}）！原数据保留在 {}，请勿启动该环境并人工核验。",
                        backup_current.display()
                    ),
                ));
            }
        }
        return Err(CoreError::new(
            ErrorCode::StorageError,
            format!("切换到历史快照失败，已核验原数据目录恢复完好：{e}"),
        ));
    }
    // 磁盘切换已成功生效，记录阶段告警不伪报为切换失败
    if let Err(phase_err) = on_phase("snapshot_swapped") {
        tracing::warn!(
            "快照切换已在磁盘生效，但更新 snapshot_swapped 阶段记录失败: {}",
            phase_err.message
        );
    }
    Ok(())
}

/// 彻底清理单个历史保底快照释放磁盘空间
pub fn purge_rollback_snapshot(profile_dir: &Path, snapshot_name: &str) -> CoreResult<u64> {
    let snap_dir = resolve_validated_rollback_snapshot(profile_dir, snapshot_name)?;
    let freed = compute_dir_size_bytes(&snap_dir);
    fs::remove_dir_all(to_extended_path(&snap_dir))?;
    Ok(freed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use uuid::Uuid;

    const BACKUP_MANIFEST: &str = ".browsernest-backup.json";

    #[test]
    fn test_restore_rejects_non_brave_zip_and_restores_valid_backup() {
        let base = std::env::temp_dir().join(format!("bn_zip_test_{}", Uuid::new_v4()));
        let user_data = base.join("user-data");
        fs::create_dir_all(&user_data).unwrap();
        fs::write(user_data.join("keep.txt"), b"original").unwrap();

        // 1. 非 Brave 普通 ZIP 必须被拒绝且原数据完好
        let bad_zip = base.join("not-a-backup.zip");
        {
            let f = fs::File::create(&bad_zip).unwrap();
            let mut z = ZipWriter::new(f);
            z.start_file("photo.txt", SimpleFileOptions::default()).unwrap();
            z.write_all(b"hello").unwrap();
            z.finish().unwrap();
        }
        let err = restore_user_data_from_zip(&bad_zip, &user_data, "profile-a").unwrap_err();
        assert_eq!(err.code, ErrorCode::InvalidArgument);
        assert!(user_data.join("keep.txt").exists());

        // 2. 合法 Brave 备份 ZIP 应完整恢复
        let good_zip = base.join("valid-backup.zip");
        {
            let f = fs::File::create(&good_zip).unwrap();
            let mut z = ZipWriter::new(f);
            z.start_file("Local State", SimpleFileOptions::default()).unwrap();
            z.write_all(b"{}").unwrap();
            z.start_file("Default/Preferences", SimpleFileOptions::default())
                .unwrap();
            z.write_all(b"{\"profile\":{\"name\":\"test\"}}").unwrap();
            z.start_file(BACKUP_MANIFEST, SimpleFileOptions::default()).unwrap();
            z.write_all(br#"{"version":1,"profile_id":"profile-a","file_count":2}"#).unwrap();
            z.finish().unwrap();
        }
        assert!(restore_user_data_from_zip(&good_zip, &user_data, "profile-b").is_err());
        assert!(user_data.join("keep.txt").exists());
        let count = restore_user_data_from_zip(&good_zip, &user_data, "profile-a").unwrap();
        assert_eq!(count, 2);
        assert!(user_data.join("Local State").exists());
        assert!(user_data.join("Default").join("Preferences").exists());

        // 3. Bug 24 & 15：无清单旧版 ZIP 默认拒绝；勾选兼容导入后可恢复并生成保底快照，且支持列举/回退/清理
        let legacy_zip = base.join("legacy-backup.zip");
        {
            let f = fs::File::create(&legacy_zip).unwrap();
            let mut z = ZipWriter::new(f);
            z.start_file("Default/Preferences", SimpleFileOptions::default())
                .unwrap();
            z.write_all(b"{\"profile\":{\"name\":\"legacy\"}}").unwrap();
            z.finish().unwrap();
        }
        assert!(restore_user_data_from_zip(&legacy_zip, &user_data, "profile-a").is_err());
        let cnt = restore_user_data_from_zip_with_options(&legacy_zip, &user_data, "profile-a", true)
            .unwrap();
        assert_eq!(cnt, 1);
        let snaps = list_rollback_snapshots(&base).unwrap();
        assert!(snaps.len() >= 2);
        let target_snap = snaps[0].0.clone();
        swap_rollback_snapshot_into_user_data(&base, &user_data, &target_snap).unwrap();
        let snaps_after = list_rollback_snapshots(&base).unwrap();
        let freed = purge_rollback_snapshot(&base, &snaps_after[0].0).unwrap();
        assert!(freed > 0);

        // 4. Bug 04：SHA-256 标准 NIST 测试向量 & 篡改校验拒绝 + 损坏 JSON 拒绝
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let tampered_zip = base.join("tampered-v2.zip");
        {
            let f = fs::File::create(&tampered_zip).unwrap();
            let mut z = ZipWriter::new(f);
            z.start_file("Default/Preferences", SimpleFileOptions::default())
                .unwrap();
            z.write_all(b"{\"profile\":{\"name\":\"tampered\"}}").unwrap();
            z.start_file(BACKUP_MANIFEST, SimpleFileOptions::default())
                .unwrap();
            // 故意写入错误的 SHA-256
            z.write_all(
                br#"{"version":2,"profile_id":"profile-a","file_count":1,"key_sha256":{"default/preferences":"0000000000000000000000000000000000000000000000000000000000000000"}}"#,
            )
            .unwrap();
            z.finish().unwrap();
        }
        assert_eq!(
            restore_user_data_from_zip(&tampered_zip, &user_data, "profile-a")
                .unwrap_err()
                .code,
            ErrorCode::StorageError
        );

        let broken_json_zip = base.join("broken-json.zip");
        {
            let f = fs::File::create(&broken_json_zip).unwrap();
            let mut z = ZipWriter::new(f);
            z.start_file("Default/Preferences", SimpleFileOptions::default())
                .unwrap();
            z.write_all(b"{not-valid-json").unwrap();
            z.finish().unwrap();
        }
        assert_eq!(
            restore_user_data_from_zip_with_options(&broken_json_zip, &user_data, "profile-a", true)
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );

        // 5. Bug 14：不存在的目录清理缓存必须返回 StorageUnavailable
        assert_eq!(
            clear_brave_regenerable_cache(&base.join("non-existent-ud"))
                .unwrap_err()
                .code,
            ErrorCode::StorageUnavailable
        );

        let _ = fs::remove_dir_all(&base);
    }
}

    /// 存储审计回归：滚动清理只统计通过完整性校验的归档，损坏归档不占用保留额度也不被删除，最新有效备份受保护
    #[test]
    fn storage_audit_backup_prune_counts_only_validated_archives_and_protects_latest() {
        let base = std::env::temp_dir().join(format!("bn-prune-audit-{}", Uuid::new_v4()));
        fs::create_dir_all(&base).unwrap();
        let profile_id = "00000000-0000-4000-8000-0000000000aa";
        let mut valid_paths = Vec::new();
        for index in 0..3 {
            let path = base.join(format!("valid-{index}.zip"));
            {
                let file = fs::File::create(&path).unwrap();
                let mut zip = zip::ZipWriter::new(file);
                let options = zip::write::SimpleFileOptions::default();
                zip.start_file("Default/Preferences", options).unwrap();
                zip.write_all(b"{\"profile\":{}}").unwrap();
                zip.start_file(BACKUP_MANIFEST, options).unwrap();
                zip.write_all(
                    format!(
                        "{{\"version\":2,\"profile_id\":\"{profile_id}\",\"file_count\":1,\"key_sha256\":{{\"default/preferences\":\"{}\"}}}}",
                        sha256_hex(b"{\"profile\":{}}")
                    )
                    .as_bytes(),
                )
                .unwrap();
                zip.finish().unwrap();
            }
            valid_paths.push(path);
        }
        // 损坏归档：清单可解析但内容被截断，完整读取时校验失败
        let broken = base.join("broken.zip");
        {
            let file = fs::File::create(&broken).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("Default/Preferences", options).unwrap();
            zip.write_all(b"{\"profile\":{\"tampered\":true}}").unwrap();
            zip.start_file(BACKUP_MANIFEST, options).unwrap();
            zip.write_all(
                format!(
                    "{{\"version\":2,\"profile_id\":\"{profile_id}\",\"file_count\":1,\"key_sha256\":{{\"default/preferences\":\"{}\"}}}}",
                    sha256_hex(b"{}")
                )
                .as_bytes(),
            )
            .unwrap();
            zip.finish().unwrap();
        }
        // 无关归档：属于其他环境
        let foreign = base.join("foreign.zip");
        {
            let file = fs::File::create(&foreign).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let options = zip::write::SimpleFileOptions::default();
            zip.start_file("Default/Preferences", options).unwrap();
            zip.write_all(b"{}").unwrap();
            zip.start_file(BACKUP_MANIFEST, options).unwrap();
            zip.write_all(br#"{"version":2,"profile_id":"other","file_count":1}"#).unwrap();
            zip.finish().unwrap();
        }
        let removed = prune_old_backups_for_profile(&base, profile_id, 2);
        assert_eq!(removed, 1, "只应清理超出额度的有效归档");
        assert!(broken.exists(), "损坏归档必须保留给人工核验");
        assert!(foreign.exists(), "其他环境的归档绝不能被清理");
        assert_eq!(valid_paths.iter().filter(|path| path.exists()).count(), 2);
        // 最新有效备份始终受保护
        let newest = valid_paths.iter().filter(|path| path.exists()).max_by_key(|path| {
            fs::metadata(path).unwrap().modified().unwrap()
        }).unwrap();
        assert!(newest.exists());
        assert_eq!(prune_old_backups_for_profile(&base, profile_id, 2), 0);

        fs::remove_dir_all(base).unwrap();
    }
