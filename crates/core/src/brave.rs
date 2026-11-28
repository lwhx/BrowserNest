//! 本机官方 Brave 稳定版检测、PE 版本提取与 Profile 初始首选项预置。

use crate::error::{CoreError, CoreResult};
use crate::storage::{to_extended_path, to_wide_null, wide_buf_to_string};
use browsernest_protocol::{BraveInstallation, ErrorCode};
use serde_json::{json, Value};
use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use windows::core::PCWSTR;
use windows::Win32::Foundation::ERROR_SUCCESS;
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE,
    KEY_READ, REG_VALUE_TYPE,
};

#[repr(C)]
struct VsFixedFileInfo {
    dw_signature: u32,
    dw_struc_version: u32,
    dw_file_version_ms: u32,
    dw_file_version_ls: u32,
    dw_product_version_ms: u32,
    dw_product_version_ls: u32,
    dw_file_flags_mask: u32,
    dw_file_flags: u32,
    dw_file_os: u32,
    dw_file_type: u32,
    dw_file_subtype: u32,
    dw_file_date_ms: u32,
    dw_file_date_ls: u32,
}

#[link(name = "version")]
extern "system" {
    fn GetFileVersionInfoSizeW(lptstrfilename: *const u16, lpdwhandle: *mut u32) -> u32;
    fn GetFileVersionInfoW(
        lptstrfilename: *const u16,
        dwhandle: u32,
        dwlen: u32,
        lpdata: *mut c_void,
    ) -> i32;
    fn VerQueryValueW(
        pblock: *const c_void,
        lpsubblock: *const u16,
        lplpbuffer: *mut *mut c_void,
        pulen: *mut u32,
    ) -> i32;
}

/// 枚举官方常见的 Brave 安装路径
fn standard_brave_candidates() -> Vec<PathBuf> {
    let mut list = Vec::new();
    if let Ok(pf) = std::env::var("ProgramFiles") {
        list.push(
            PathBuf::from(pf)
                .join("BraveSoftware")
                .join("Brave-Browser")
                .join("Application")
                .join("brave.exe"),
        );
    }
    if let Ok(pf86) = std::env::var("ProgramFiles(x86)") {
        list.push(
            PathBuf::from(pf86)
                .join("BraveSoftware")
                .join("Brave-Browser")
                .join("Application")
                .join("brave.exe"),
        );
    }
    if let Ok(local_app) = std::env::var("LOCALAPPDATA") {
        list.push(
            PathBuf::from(local_app)
                .join("BraveSoftware")
                .join("Brave-Browser")
                .join("Application")
                .join("brave.exe"),
        );
    }
    list
}

/// 判断给定路径是否位于官方标准 Brave 安装目录下
pub fn is_standard_brave_path(path: &Path) -> bool {
    let target = path.to_string_lossy().to_lowercase();
    standard_brave_candidates()
        .iter()
        .any(|c| c.to_string_lossy().to_lowercase() == target)
}

/// 从 Windows 注册表 App Paths 查询 brave.exe
fn read_app_paths_brave(root: HKEY) -> Option<PathBuf> {
    let subkey = to_wide_null(r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\brave.exe");
    let mut hkey = HKEY::default();
    let res = unsafe { RegOpenKeyExW(root, PCWSTR(subkey.as_ptr()), 0, KEY_READ, &mut hkey) };
    if res != ERROR_SUCCESS {
        return None;
    }

    let mut reg_type = REG_VALUE_TYPE::default();
    let mut data_len: u32 = 0;
    let q1 = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR::null(),
            None,
            Some(&mut reg_type),
            None,
            Some(&mut data_len),
        )
    };
    if q1 != ERROR_SUCCESS || data_len == 0 {
        unsafe {
            let _ = RegCloseKey(hkey);
        }
        return None;
    }

    let mut buf = vec![0u8; data_len as usize];
    let q2 = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR::null(),
            None,
            Some(&mut reg_type),
            Some(buf.as_mut_ptr()),
            Some(&mut data_len),
        )
    };
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    if q2 != ERROR_SUCCESS {
        return None;
    }

    let u16s: Vec<u16> = buf[..data_len as usize]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| u16::from_le_bytes(c))
        .collect();
    let s = wide_buf_to_string(&u16s).trim_matches('"').to_string();
    if s.is_empty() {
        None
    } else {
        Some(PathBuf::from(s))
    }
}

/// 读取 PE 文件版本信息（ProductVersion）
pub fn read_pe_version(path: &Path) -> Option<String> {
    let w = to_wide_null(&path.to_string_lossy());
    let mut handle = 0u32;
    let size = unsafe { GetFileVersionInfoSizeW(w.as_ptr(), &mut handle) };
    if size == 0 {
        return None;
    }

    let mut data = vec![0u8; size as usize];
    let ok = unsafe { GetFileVersionInfoW(w.as_ptr(), 0, size, data.as_mut_ptr().cast()) };
    if ok == 0 {
        return None;
    }

    let sub = to_wide_null("\\");
    let mut ptr: *mut c_void = std::ptr::null_mut();
    let mut len: u32 = 0;
    let q_ok = unsafe {
        VerQueryValueW(
            data.as_ptr().cast(),
            sub.as_ptr(),
            &mut ptr,
            &mut len,
        )
    };
    if q_ok == 0 || ptr.is_null() || (len as usize) < std::mem::size_of::<VsFixedFileInfo>() {
        return None;
    }

    let info = unsafe { &*(ptr as *const VsFixedFileInfo) };
    let major = (info.dw_product_version_ms >> 16) & 0xFFFF;
    let minor = info.dw_product_version_ms & 0xFFFF;
    let build = (info.dw_product_version_ls >> 16) & 0xFFFF;
    let rev = info.dw_product_version_ls & 0xFFFF;
    Some(format!("{major}.{minor}.{build}.{rev}"))
}

/// 严格校验一个候选路径是否为可信的 `brave.exe`
pub fn validate_brave_executable(path: &Path) -> CoreResult<BraveInstallation> {
    if !path.is_absolute() {
        return Err(CoreError::new(
            ErrorCode::BraveNotFound,
            "Brave 可执行文件路径必须为绝对路径。",
        ));
    }
    if !path.exists() || !path.is_file() {
        return Err(CoreError::new(
            ErrorCode::BraveNotFound,
            format!("未找到 Brave 可执行文件：{}", path.display()),
        ));
    }
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if file_name != "brave.exe" {
        return Err(CoreError::new(
            ErrorCode::InvalidArgument,
            "仅支持官方 Brave 稳定版（文件名必须为 brave.exe）。",
        ));
    }

    let version = read_pe_version(path);
    Ok(BraveInstallation {
        found: true,
        path: Some(path.to_string_lossy().to_string()),
        version,
        source: "validated".into(),
        is_standard_path: is_standard_brave_path(path),
    })
}

/// 自动探测本机 Brave 安装（优先使用已保存配置，其次 App Paths 注册表，最后标准安装目录）
pub fn detect_brave(saved_path: Option<&str>) -> BraveInstallation {
    if let Some(saved) = saved_path {
        let p = PathBuf::from(saved);
        if let Ok(mut inst) = validate_brave_executable(&p) {
            inst.source = "saved".into();
            return inst;
        }
    }

    for (root, src) in [
        (HKEY_CURRENT_USER, "registry_hkcu"),
        (HKEY_LOCAL_MACHINE, "registry_hklm"),
    ] {
        if let Some(p) = read_app_paths_brave(root) {
            if let Ok(mut inst) = validate_brave_executable(&p) {
                inst.source = src.into();
                return inst;
            }
        }
    }

    for cand in standard_brave_candidates() {
        if let Ok(mut inst) = validate_brave_executable(&cand) {
            inst.source = "standard_dir".into();
            return inst;
        }
    }

    BraveInstallation {
        found: false,
        path: None,
        version: None,
        source: "not_found".into(),
        is_standard_path: false,
    }
}

/// 将 `#RRGGBB` 转为 Chromium 主题配置使用的有符号 ARGB 整数
fn parse_hex_color_to_argb_i32(hex: &str) -> Option<i32> {
    let s = hex.strip_prefix('#')?;
    if s.len() != 6 {
        return None;
    }
    let rgb = u32::from_str_radix(s, 16).ok()?;
    let argb = 0xFF00_0000u32 | rgb;
    Some(argb as i32)
}

/// 在首次新建环境时，向 `<user_data_dir>\Default\Preferences` 预置下载目录、Profile 名称与主题色。
///
/// 仅在 `Default\Preferences` 尚不存在时写入，避免覆写用户后续在 Brave 内手动调整的偏好设置。
pub fn seed_brave_preferences(
    user_data_dir: &Path,
    downloads_dir: &Path,
    profile_name: &str,
    theme_color: Option<&str>,
) -> CoreResult<()> {
    let default_dir = to_extended_path(&user_data_dir.join("Default"));
    fs::create_dir_all(&default_dir)?;

    let prefs_path = default_dir.join("Preferences");
    if prefs_path.exists() {
        return Ok(());
    }

    let dl_str = downloads_dir.to_string_lossy().to_string();
    let mut root = json!({
        "download": {
            "default_directory": dl_str,
            "directory_upgrade": true,
            "prompt_for_download": false
        },
        "savefile": {
            "default_directory": dl_str
        },
        "profile": {
            "name": profile_name
        }
    });

    if let Some(hex) = theme_color {
        if let Some(argb) = parse_hex_color_to_argb_i32(hex) {
            if let Some(obj) = root.as_object_mut() {
                obj.insert(
                    "browser".into(),
                    json!({
                        "theme": {
                            "user_color2": argb,
                            "color_variant2": 1
                        }
                    }),
                );
            }
        }
    }

    let content = serde_json::to_string_pretty(&root)?;
    fs::write(&prefs_path, content)?;
    Ok(())
}

/// 当用户在桌面端修改环境名称或主题色且环境处于已停止状态时，温和更新 `Preferences` 中的显示名和主题色（不破坏其他字段）
pub fn update_stopped_profile_preferences(
    user_data_dir: &Path,
    profile_name: &str,
    theme_color: Option<&str>,
) -> CoreResult<()> {
    let prefs_path = to_extended_path(&user_data_dir.join("Default").join("Preferences"));
    if !prefs_path.exists() {
        return Ok(());
    }
    let raw = fs::read_to_string(&prefs_path).map_err(|e| {
        CoreError::new(
            ErrorCode::StorageError,
            format!("读取 Brave Preferences 失败（可能被外部程序占用）：{e}"),
        )
    })?;
    let mut root: Value = serde_json::from_str(&raw).map_err(|e| {
        CoreError::new(
            ErrorCode::StorageError,
            format!("解析 Brave Preferences JSON 失败（文件可能已损坏）：{e}"),
        )
    })?;

    if let Some(obj) = root.as_object_mut() {
        let profile_obj = obj
            .entry("profile")
            .or_insert_with(|| json!({}));
        if let Some(p) = profile_obj.as_object_mut() {
            p.insert("name".into(), Value::String(profile_name.to_string()));
        }

        if let Some(hex) = theme_color {
            if let Some(argb) = parse_hex_color_to_argb_i32(hex) {
                let browser_obj = obj.entry("browser").or_insert_with(|| json!({}));
                if let Some(b) = browser_obj.as_object_mut() {
                    let theme_obj = b.entry("theme").or_insert_with(|| json!({}));
                    if let Some(t) = theme_obj.as_object_mut() {
                        t.insert("user_color2".into(), json!(argb));
                        t.insert("color_variant2".into(), json!(1));
                    }
                }
            }
        } else if let Some(b) = obj.get_mut("browser").and_then(|v| v.as_object_mut()) {
            // 用户主动清除主题色时，同步移除 Brave Preferences 中的自定义配色
            if let Some(t) = b.get_mut("theme").and_then(|v| v.as_object_mut()) {
                t.remove("user_color2");
                t.remove("color_variant2");
            }
        }
    }

    // 先写入同目录临时文件并刷盘，再 rename 原子替换；失败时明确向上报错而不静默吞错
    let tmp_path = to_extended_path(&user_data_dir.join("Default").join("Preferences.tmp"));
    let serialized = serde_json::to_string(&root)?;
    let write_res = (|| -> CoreResult<()> {
        fs::write(&tmp_path, serialized)?;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&tmp_path)?
            .sync_all()?;
        fs::rename(&tmp_path, &prefs_path)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(CoreError::new(
            ErrorCode::StorageError,
            format!("写入 Brave Preferences 失败（配置未生效）：{}", e.message),
        ));
    }
    Ok(())
}

/// 同步已停机环境的 `Preferences` 中的默认下载路径（用于更换数据根目录或冷启动前纠偏）
pub fn sync_profile_downloads_directory(
    user_data_dir: &Path,
    downloads_dir: &Path,
) -> CoreResult<()> {
    let prefs_path = to_extended_path(&user_data_dir.join("Default").join("Preferences"));
    if !prefs_path.exists() {
        return Ok(());
    }
    let raw = fs::read_to_string(&prefs_path)?;
    let mut root: Value = serde_json::from_str(&raw)?;

    let dl_str = downloads_dir.to_string_lossy().to_string();
    let mut changed = false;
    if let Some(obj) = root.as_object_mut() {
        let dl_obj = obj.entry("download").or_insert_with(|| json!({}));
        if let Some(d) = dl_obj.as_object_mut() {
            if d.get("default_directory").and_then(|v| v.as_str()) != Some(dl_str.as_str()) {
                d.insert("default_directory".into(), Value::String(dl_str.clone()));
                changed = true;
            }
        }
        let sf_obj = obj.entry("savefile").or_insert_with(|| json!({}));
        if let Some(s) = sf_obj.as_object_mut() {
            if s.get("default_directory").and_then(|v| v.as_str()) != Some(dl_str.as_str()) {
                s.insert("default_directory".into(), Value::String(dl_str));
                changed = true;
            }
        }
    }

    if !changed {
        return Ok(());
    }

    let tmp_path = to_extended_path(&user_data_dir.join("Default").join("Preferences.dl.tmp"));
    let serialized = serde_json::to_string(&root)?;
    let write_res = (|| -> CoreResult<()> {
        fs::write(&tmp_path, serialized)?;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&tmp_path)?
            .sync_all()?;
        fs::rename(&tmp_path, &prefs_path)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(CoreError::new(
            ErrorCode::StorageError,
            format!("同步 Brave 默认下载目录失败：{}", e.message),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn test_preferences_theme_clear_and_download_sync() {
        let base = std::env::temp_dir().join(format!("bn_brave_prefs_{}", Uuid::new_v4()));
        let ud = base.join("user-data");
        let dl1 = base.join("dl1");
        let dl2 = base.join("dl2");
        fs::create_dir_all(&ud).unwrap();

        seed_brave_preferences(&ud, &dl1, "账号-01", Some("#E11D48")).unwrap();
        let prefs_file = ud.join("Default").join("Preferences");
        let v1: Value = serde_json::from_str(&fs::read_to_string(&prefs_file).unwrap()).unwrap();
        assert!(v1["browser"]["theme"]["user_color2"].is_i64());
        assert_eq!(v1["download"]["default_directory"], dl1.to_string_lossy().as_ref());

        // Bug 20：清除主题色应移除 user_color2 / color_variant2
        update_stopped_profile_preferences(&ud, "账号-01-改", None).unwrap();
        let v2: Value = serde_json::from_str(&fs::read_to_string(&prefs_file).unwrap()).unwrap();
        assert_eq!(v2["profile"]["name"], "账号-01-改");
        assert!(v2["browser"]["theme"].get("user_color2").is_none());

        // Bug 12：同步下载路径应更新 download 与 savefile
        sync_profile_downloads_directory(&ud, &dl2).unwrap();
        let v3: Value = serde_json::from_str(&fs::read_to_string(&prefs_file).unwrap()).unwrap();
        assert_eq!(v3["download"]["default_directory"], dl2.to_string_lossy().as_ref());
        assert_eq!(v3["savefile"]["default_directory"], dl2.to_string_lossy().as_ref());

        let _ = fs::remove_dir_all(&base);
    }
}
