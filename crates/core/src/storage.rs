//! 存储定位与路径安全管理：
//! - BrowserNest 本体数据（SQLite / 日志 / WebView2 / temp / storage-config.json）固定保存在本体程序所在目录的 `data` 文件夹中；
//! - Brave 用户数据（profiles / downloads / trash / backups）保持由用户在桌面端主动指定非 C 盘固定 NTFS 独立目录。

use crate::error::{CoreError, CoreResult};
use browsernest_protocol::ErrorCode;
use serde::{Deserialize, Serialize};
use std::ffi::OsStr;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{GetLastError, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, GetDriveTypeW, GetFileAttributesW, GetVolumeInformationW,
    GetVolumeNameForVolumeMountPointW, GetVolumePathNameW, FILE_ATTRIBUTE_REPARSE_POINT,
    INVALID_FILE_ATTRIBUTES,
};
use windows::Win32::System::SystemInformation::GetWindowsDirectoryW;

/// Win32 固定本地磁盘类型常量（DRIVE_FIXED）
const DRIVE_FIXED: u32 = 3;

/// 保存在 `<exe目录>\data\storage-config.json` 的 Brave 用户数据目录定位文件
pub const STORAGE_CONFIG_FILE: &str = "storage-config.json";

/// 写入 Brave 用户数据根目录的身份标识文件（兼容已有 V2.0 的 `.browsernest-root.json`）
pub const ROOT_MARKER_FILE: &str = ".browsernest-root.json";

/// 定位记录协议版本
pub const LOCATOR_SCHEMA_VERSION: u32 = 3;

/// 最低可用磁盘空间保护阈值（200 MiB）
pub const MIN_FREE_SPACE_BYTES: u64 = 200 * 1024 * 1024;

/// 保存在 `<exe目录>\data\storage-config.json` 中的 Brave 数据根定位记录
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageLocator {
    pub schema_version: u32,
    pub installation_id: String,
    /// Brave 用户数据根目录绝对路径（存放 profiles / trash / backups）
    pub data_root: String,
    pub volume_guid: String,
    pub volume_serial: u32,
}

/// 写入 `<browser_root>\.browsernest-root.json` 的磁盘根身份文件
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RootMarker {
    pub schema_version: u32,
    pub installation_id: String,
    pub created_at: String,
}

/// 经核验的可用非 C 盘固定 NTFS 卷信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EligibleVolume {
    pub drive_root: String,
    pub volume_guid: String,
    pub free_bytes: u64,
    pub suggested_path: String,
}

/// 已核验的运行时存储句柄（清晰分离本体 `app_data_dir` 与 Brave `data_root`）
#[derive(Debug, Clone)]
pub struct VerifiedStorage {
    /// BrowserNest 本体数据目录：固定为 `<exe所在目录>\data`
    pub app_data_dir: PathBuf,
    /// Brave 用户数据目录定位记录
    pub locator: StorageLocator,
    /// Brave 用户数据根目录（由用户指定的非 C 盘固定 NTFS 独立目录）
    pub data_root: PathBuf,
}

impl VerifiedStorage {
    /// SQLite 主数据库路径（位于 `<exe目录>\data\browsernest.sqlite3`）
    pub fn db_path(&self) -> PathBuf {
        self.app_data_dir.join("browsernest.sqlite3")
    }

    /// 日志目录路径（位于 `<exe目录>\data\logs`）
    pub fn logs_dir(&self) -> PathBuf {
        self.app_data_dir.join("logs")
    }

    /// Tauri WebView2 专用数据目录（位于 `<exe目录>\data\webview2`）
    pub fn webview2_dir(&self) -> PathBuf {
        self.app_data_dir.join("webview2")
    }

    /// 临时文件目录（位于 `<exe目录>\data\temp`）
    pub fn temp_dir(&self) -> PathBuf {
        self.app_data_dir.join("temp")
    }

    /// 全部 Brave 环境目录根（位于 `<browser_root>\profiles`）
    pub fn profiles_dir(&self) -> PathBuf {
        self.data_root.join("profiles")
    }

    /// 本地回收目录（位于 `<browser_root>\trash`）
    pub fn trash_dir(&self) -> PathBuf {
        self.data_root.join("trash")
    }

    /// 本地单环境冷备份目录（位于 `<browser_root>\backups`）
    pub fn backups_dir(&self) -> PathBuf {
        self.data_root.join("backups")
    }

    /// 推导指定 UUID 的环境根目录
    pub fn profile_dir(&self, uuid: &str) -> PathBuf {
        self.profiles_dir().join(uuid)
    }

    /// 推导指定 UUID 的 Brave `--user-data-dir`
    pub fn profile_user_data_dir(&self, uuid: &str) -> PathBuf {
        self.profile_dir(uuid).join("user-data")
    }

    /// 推导指定 UUID 的默认下载目录
    pub fn profile_downloads_dir(&self, uuid: &str) -> PathBuf {
        self.profile_dir(uuid).join("downloads")
    }

    /// 推导指定 UUID 删除后的回收目录路径
    pub fn profile_trash_dir(&self, uuid: &str) -> PathBuf {
        self.trash_dir().join(uuid)
    }

    /// 运行期实时复核存储根目录是否仍在线且卷身份/标识一致（Bug 01 & 12）
    pub fn verify_online(&self) -> CoreResult<()> {
        let _ = verify_locator(&self.app_data_dir, &self.locator)?;
        Ok(())
    }
}

/// 计算路径规范表示的确定性 64-bit FNV-1a 十六进制摘要（用于隔离多套便携安装实例的 Named Pipe 与互斥锁，Bug 02）
pub fn instance_path_fingerprint(path: &Path) -> String {
    let norm = canonical_path_for_compare(path);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in norm.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// 解析并初始化本体程序所在目录下的 `data` 目录（`<exe目录>\data`），同时验证可写性
pub fn app_data_dir_path() -> CoreResult<PathBuf> {
    let exe = std::env::current_exe().map_err(|e| {
        CoreError::new(ErrorCode::InternalError, format!("无法获取当前程序路径：{e}"))
    })?;
    let exe_dir = exe.parent().ok_or_else(|| {
        CoreError::new(ErrorCode::InternalError, "无法解析程序所在目录。")
    })?;

    Ok(exe_dir.join("data"))
}

pub fn resolve_and_prepare_app_data_dir() -> CoreResult<PathBuf> {
    let app_data_dir = app_data_dir_path()?;
    fs::create_dir_all(&app_data_dir).map_err(|e| {
        CoreError::new(
            ErrorCode::StorageUnavailable,
            format!(
                "无法在程序目录创建 data 文件夹（{}）：{e}。请将 BrowserNest 放在当前用户有写权限的目录（如 D:\\Apps\\BrowserNest）。",
                app_data_dir.display()
            ),
        )
    })?;

    for sub in ["logs", "webview2", "temp"] {
        fs::create_dir_all(app_data_dir.join(sub)).map_err(|e| {
            CoreError::new(
                ErrorCode::StorageUnavailable,
                format!("无法创建本体数据子目录 {sub}：{e}"),
            )
        })?;
    }

    // 探测写权限
    let probe = app_data_dir
        .join("temp")
        .join(format!(".app-probe-{}", Uuid::new_v4()));
    fs::write(&probe, b"ok").map_err(|e| {
        CoreError::new(
            ErrorCode::StorageUnavailable,
            format!(
                "程序数据目录 {} 不可写：{e}。请勿将程序放在受限的只读系统目录。",
                app_data_dir.display()
            ),
        )
    })?;
    let _ = fs::remove_file(&probe);

    Ok(app_data_dir)
}

/// 将 UTF-8 字符串转换为以空字符结尾的 UTF-16 切片
pub fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// 将路径安全转为 `\\?\` 扩展长度路径前缀，兼容普通盘符路径、UNC 网络共享路径（`\\?\UNC\...`）与相对路径
pub fn to_extended_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if raw.starts_with(r"\\?\") {
        return path.to_path_buf();
    }
    let normalized = raw.replace('/', "\\");
    if let Some(unc_rest) = normalized.strip_prefix(r"\\") {
        return PathBuf::from(format!(r"\\?\UNC\{unc_rest}"));
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let mut clean = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other.as_os_str()),
        }
    }
    let clean_s = clean.to_string_lossy().replace('/', "\\");
    if clean_s.starts_with(r"\\?\") {
        clean
    } else if let Some(unc_rest) = clean_s.strip_prefix(r"\\") {
        PathBuf::from(format!(r"\\?\UNC\{unc_rest}"))
    } else {
        PathBuf::from(format!(r"\\?\{clean_s}"))
    }
}

/// 规范化路径用于精确字符串比对（去除 `\\?\`、统一反斜杠、去除末尾反斜杠、转小写）
pub fn normalize_path_for_compare(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('/', "\\");
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let trimmed = stripped.trim_end_matches('\\');
    trimmed.to_lowercase()
}

/// 优先解析真实文件系统规范路径（展开 8.3 短文件名 / 盘符大小写 / subst 等），
/// 路径尚不存在时回退至字符串规范化比对（防等价路径误判）
pub fn canonical_path_for_compare(path: &Path) -> String {
    if let Ok(canon) = fs::canonicalize(path) {
        return normalize_path_for_compare(&canon);
    }
    if let Ok(canon) = fs::canonicalize(to_extended_path(path)) {
        return normalize_path_for_compare(&canon);
    }
    normalize_path_for_compare(path)
}

/// 判断两个路径是否指向同一真实文件系统目标
pub fn paths_refer_same_target(a: &Path, b: &Path) -> bool {
    canonical_path_for_compare(a) == canonical_path_for_compare(b)
}

/// 查询路径所在卷的根路径、卷 GUID、序列号与文件系统名称
#[derive(Debug, Clone)]
pub struct VolumeIdentity {
    pub mount_root: String,
    pub volume_guid: String,
    pub volume_serial: u32,
    pub fs_name: String,
    pub drive_type: u32,
}

/// 读取指定路径所在卷的身份信息
pub fn inspect_volume_for_path(path: &Path) -> CoreResult<VolumeIdentity> {
    let probe = find_existing_ancestor(path).ok_or_else(|| {
        CoreError::new(
            ErrorCode::UnsafePath,
            format!("无法定位路径所在磁盘卷：{}", path.display()),
        )
    })?;

    let probe_w = to_wide_null(&probe.to_string_lossy());
    let mut mount_buf = vec![0u16; 1024];
    let ok = unsafe { GetVolumePathNameW(PCWSTR(probe_w.as_ptr()), &mut mount_buf) };
    if ok.is_err() {
        return Err(CoreError::new(
            ErrorCode::StorageUnavailable,
            format!("获取卷挂载点失败：{}", path.display()),
        ));
    }
    let mount_root = wide_buf_to_string(&mount_buf);
    let mount_w = to_wide_null(&mount_root);

    let drive_type = unsafe { GetDriveTypeW(PCWSTR(mount_w.as_ptr())) };

    let mut guid_buf = vec![0u16; 256];
    let guid_ok =
        unsafe { GetVolumeNameForVolumeMountPointW(PCWSTR(mount_w.as_ptr()), &mut guid_buf) };
    if guid_ok.is_err() {
        return Err(CoreError::new(
            ErrorCode::StorageUnavailable,
            format!("无法获取卷唯一标识（Volume GUID）：{mount_root}"),
        ));
    }
    let volume_guid = wide_buf_to_string(&guid_buf);

    let mut serial: u32 = 0;
    let mut fs_buf = vec![0u16; 64];
    let info_ok = unsafe {
        GetVolumeInformationW(
            PCWSTR(mount_w.as_ptr()),
            None,
            Some(&mut serial),
            None,
            None,
            Some(&mut fs_buf),
        )
    };
    if info_ok.is_err() {
        return Err(CoreError::new(
            ErrorCode::StorageUnavailable,
            format!("无法读取卷文件系统信息：{mount_root}"),
        ));
    }
    let fs_name = wide_buf_to_string(&fs_buf);

    Ok(VolumeIdentity {
        mount_root,
        volume_guid,
        volume_serial: serial,
        fs_name,
        drive_type,
    })
}

/// 获取指定路径所在磁盘当前用户的剩余可用字节数
pub fn get_free_space_bytes(path: &Path) -> CoreResult<u64> {
    let probe = find_existing_ancestor(path).ok_or_else(|| {
        CoreError::new(
            ErrorCode::StorageUnavailable,
            format!("无法检查磁盘空间：{}", path.display()),
        )
    })?;
    let probe_w = to_wide_null(&probe.to_string_lossy());
    let mut free_available: u64 = 0;
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            PCWSTR(probe_w.as_ptr()),
            Some(&mut free_available),
            None,
            None,
        )
    };
    if ok.is_err() {
        return Err(CoreError::new(
            ErrorCode::StorageUnavailable,
            format!("读取磁盘剩余空间失败：{}", path.display()),
        ));
    }
    Ok(free_available)
}

/// 获取 Windows 系统卷 GUID
fn get_windows_system_volume_guid() -> CoreResult<String> {
    let mut buf = vec![0u16; 512];
    let len = unsafe { GetWindowsDirectoryW(Some(&mut buf)) };
    if len == 0 {
        return Err(CoreError::new(
            ErrorCode::InternalError,
            "无法获取 Windows 系统目录。",
        ));
    }
    let win_dir = String::from_utf16_lossy(&buf[..len as usize]);
    let vol = inspect_volume_for_path(Path::new(&win_dir))?;
    Ok(vol.volume_guid)
}

/// 枚举本机所有符合条件（非 C 盘、非系统卷、固定本地 NTFS）的卷
pub fn list_eligible_volumes() -> Vec<EligibleVolume> {
    let sys_guid = get_windows_system_volume_guid().unwrap_or_default();
    let mut result = Vec::new();
    for letter in b'D'..=b'Z' {
        let root = format!("{}:\\", letter as char);
        let root_path = Path::new(&root);
        if !root_path.exists() {
            continue;
        }
        if let Ok(vol) = inspect_volume_for_path(root_path) {
            if vol.drive_type == DRIVE_FIXED
                && vol.fs_name.eq_ignore_ascii_case("NTFS")
                && !vol.volume_guid.eq_ignore_ascii_case(&sys_guid)
            {
                let free_bytes = get_free_space_bytes(root_path).unwrap_or(0);
                result.push(EligibleVolume {
                    drive_root: root.clone(),
                    volume_guid: vol.volume_guid,
                    free_bytes,
                    suggested_path: format!("{root}BrowserNestData"),
                });
            }
        }
    }
    result
}

/// 严格校验候选 Brave 用户数据根目录（必须为非 C 盘固定本地 NTFS 专用目录，且不得嵌套在程序安装目录内）
pub fn validate_candidate_data_root(
    raw_input: &str,
    allow_existing_marker: bool,
) -> CoreResult<(PathBuf, VolumeIdentity)> {
    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        return Err(CoreError::new(
            ErrorCode::UnsafePath,
            "Brave 用户数据目录路径不能为空。",
        ));
    }

    if trimmed.starts_with(r"\\") || trimmed.starts_with("//") || trimmed.starts_with(r"\??\") {
        return Err(CoreError::new(
            ErrorCode::UnsafePath,
            "禁止使用 UNC 网络路径、设备路径或扩展路径前缀。",
        ));
    }

    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(CoreError::new(
            ErrorCode::UnsafePath,
            "Brave 用户数据目录必须为绝对路径。",
        ));
    }

    let mut normal_segments = 0usize;
    let mut drive_letter: Option<char> = None;
    for comp in path.components() {
        match comp {
            Component::Prefix(prefix) => {
                let s = prefix.as_os_str().to_string_lossy();
                let mut chars = s.chars();
                if let (Some(ch), Some(':'), None) = (chars.next(), chars.next(), chars.next()) {
                    drive_letter = Some(ch.to_ascii_uppercase());
                } else {
                    return Err(CoreError::new(
                        ErrorCode::UnsafePath,
                        "仅支持本地标准盘符路径（例如 D:\\BrowserNestProfiles）。",
                    ));
                }
            }
            Component::RootDir => {}
            Component::Normal(_) => normal_segments += 1,
            Component::ParentDir | Component::CurDir => {
                return Err(CoreError::new(
                    ErrorCode::UnsafePath,
                    "路径不能包含 . 或 .. 相对跳转。",
                ));
            }
        }
    }

    if drive_letter == Some('C') {
        return Err(CoreError::new(
            ErrorCode::UnsafePath,
            "严格禁止将 C 盘作为 Brave 用户数据目录，请选择非系统盘目录。",
        ));
    }

    if normal_segments == 0 {
        return Err(CoreError::new(
            ErrorCode::UnsafePath,
            "禁止直接选择磁盘根目录，请指定专用子目录（例如 D:\\BrowserNestProfiles）。",
        ));
    }

    // 禁止将 Brave 用户数据根目录放置在程序安装目录内或其祖先目录中
    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            let norm_candidate = normalize_path_for_compare(&path);
            let norm_exe_dir = normalize_path_for_compare(exe_dir);
            if norm_candidate == norm_exe_dir
                || norm_candidate.starts_with(&format!("{norm_exe_dir}\\"))
                || norm_exe_dir.starts_with(&format!("{norm_candidate}\\"))
            {
                return Err(CoreError::new(
                    ErrorCode::UnsafePath,
                    "Brave 用户数据目录不能与程序安装目录重合或互相嵌套，请选择独立的非 C 盘目录。",
                ));
            }
        }
    }

    check_no_reparse_points_in_ancestors(&path)?;

    let vol = inspect_volume_for_path(&path)?;
    if vol.drive_type != DRIVE_FIXED {
        return Err(CoreError::new(
            ErrorCode::UnsafePath,
            format!("所选磁盘（{}）不是本地固定磁盘（禁止可移动盘或网络盘）。", vol.mount_root),
        ));
    }
    if !vol.fs_name.eq_ignore_ascii_case("NTFS") {
        return Err(CoreError::new(
            ErrorCode::UnsafePath,
            format!("所选磁盘文件系统为 {}，要求必须为 NTFS。", vol.fs_name),
        ));
    }

    let sys_guid = get_windows_system_volume_guid()?;
    if vol.volume_guid.eq_ignore_ascii_case(&sys_guid) {
        return Err(CoreError::new(
            ErrorCode::UnsafePath,
            "所选路径实际位于 Windows 系统卷，禁止使用系统卷存放数据。",
        ));
    }

    if Path::new("C:\\").exists() {
        if let Ok(c_vol) = inspect_volume_for_path(Path::new("C:\\")) {
            if vol.volume_guid.eq_ignore_ascii_case(&c_vol.volume_guid) {
                return Err(CoreError::new(
                    ErrorCode::UnsafePath,
                    "所选路径映射到 C 盘卷，已拒绝。",
                ));
            }
        }
    }

    let free = get_free_space_bytes(&path)?;
    if free < MIN_FREE_SPACE_BYTES {
        return Err(CoreError::new(
            ErrorCode::InsufficientSpace,
            format!(
                "目标磁盘可用空间不足（剩余 {} MiB，至少需要 {} MiB）。",
                free / (1024 * 1024),
                MIN_FREE_SPACE_BYTES / (1024 * 1024)
            ),
        ));
    }

    ensure_candidate_marker_policy(&path, allow_existing_marker)?;

    Ok((path, vol))
}

/// 校验路径及其所有已存在祖先均不含 reparse point（符号链接/目录联接，包括指向不存在目标的断链 Junction 与长路径）
pub fn check_no_reparse_points_in_ancestors(path: &Path) -> CoreResult<()> {
    let mut cur = PathBuf::new();
    for comp in path.components() {
        cur.push(comp);
        if matches!(comp, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        // 使用扩展路径直接调用 GetFileAttributesW，禁止先调 cur.exists() 以防断链 Junction/符号链接被静默跳过
        let ext_cur = to_extended_path(&cur);
        let w = to_wide_null(&ext_cur.to_string_lossy());
        let attrs = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            let err = unsafe { GetLastError() };
            if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
                continue;
            }
            return Err(CoreError::new(
                ErrorCode::StorageUnavailable,
                format!("无法读取路径属性（Win32 错误 {:?}）：{}", err, cur.display()),
            ));
        }
        if (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(CoreError::new(
                ErrorCode::UnsafePath,
                format!("路径包含符号链接或目录联接（Reparse Point），已拒绝：{}", cur.display()),
            ));
        }
    }
    Ok(())
}

struct RebindPreflight {
    marker: Option<RootMarker>,
    source: Option<PathBuf>,
    relative_targets: Vec<(String, String)>,
}

fn preflight_rebind_validated_candidate(
    root: &Path,
    allow_existing_marker: bool,
    app_data_dir: &Path,
) -> CoreResult<RebindPreflight> {
    ensure_candidate_marker_policy(root, allow_existing_marker)?;
    let existing = existing_locator_for_rebind(app_data_dir)?;
    let db_path = app_data_dir.join("browsernest.sqlite3");
    let marker = read_root_marker(&root.join(ROOT_MARKER_FILE))?;
    let legacy_db = root.join("browsernest.sqlite3");
    let source = if regular_file_exists(&db_path)? {
        Some(db_path.clone())
    } else if existing.is_none() && marker.as_ref().is_some_and(|m| m.schema_version < LOCATOR_SCHEMA_VERSION)
        && regular_file_exists(&legacy_db)?
    {
        Some(legacy_db)
    } else if existing.is_some() || marker.is_some() {
        return Err(missing_metadata_db(&db_path));
    } else {
        ensure_missing_db_slot(&db_path)?;
        None
    };
    let mut relative_targets = Vec::new();
    if let Some(source) = &source {
        let conn = crate::db::Database::open_read_only(source)?;
        crate::db::Database::validate_metadata_schema(&conn)?;
        crate::manager::CoreManager::preflight_storage_rebind(&conn, root, existing.as_ref())?;
        let bound = crate::db::Database::read_setting(&conn, "storage_installation_id")?;
        let expected = existing.as_ref().map(|old| old.installation_id.as_str()).or(bound.as_deref());
        if let Some(expected) = expected {
            if !marker.as_ref().is_some_and(|m| m.installation_id == expected)
                || bound.as_deref().is_some_and(|id| id != expected)
            {
                return Err(CoreError::new(ErrorCode::StorageIdMismatch, "数据库与目标数据根身份不一致。"));
            }
        }
        relative_targets = validate_rebind_layout(&conn, root, existing.as_ref(), marker.as_ref())?;
    }
    Ok(RebindPreflight { marker, source, relative_targets })
}

fn ensure_candidate_marker_policy(root_path: &Path, allow_existing_marker: bool) -> CoreResult<()> {
    if !root_path.exists() {
        return Ok(());
    }
    if !root_path.is_dir() {
        return Err(CoreError::new(ErrorCode::UnsafePath, "目标路径是一个文件而非目录。"));
    }
    let marked = regular_file_exists(&root_path.join(ROOT_MARKER_FILE))?;
    if marked && !allow_existing_marker {
        return Err(CoreError::new(ErrorCode::UnsafePath, "目标目录已存在 BrowserNest 数据标识，请使用“关联已有目录”。"));
    }
    if !marked {
        let mut entries = fs::read_dir(root_path)?;
        if entries.next().is_some() {
            return Err(CoreError::new(ErrorCode::UnsafePath, "目标目录非空且不含 BrowserNest 标识文件，请选择空白目录或新建专用子目录。"));
        }
    }
    Ok(())
}

fn existing_locator_for_rebind(app_data_dir: &Path) -> CoreResult<Option<StorageLocator>> {
    match read_storage_locator_from_file(app_data_dir) {
        Ok(locator) => Ok(locator),
        Err(err) => {
            require_metadata_db(&app_data_dir.join("browsernest.sqlite3"))?;
            tracing::warn!("将依据数据库与目标根标识重新核验定位配置：{}", err.message);
            Ok(None)
        }
    }
}

fn read_root_marker(marker_path: &Path) -> CoreResult<Option<RootMarker>> {
    if !regular_file_exists(marker_path)? {
        return Ok(None);
    }
    let raw = fs::read_to_string(marker_path)?;
    let marker: RootMarker = serde_json::from_str(&raw)
        .map_err(|_| CoreError::new(ErrorCode::StorageIdMismatch, format!("{} 标识文件损坏。", marker_path.display())))?;
    if marker.installation_id.trim().is_empty() {
        return Err(CoreError::new(ErrorCode::StorageIdMismatch, format!("{} 缺少 installation_id。", marker_path.display())));
    }
    Ok(Some(marker))
}

/// 回收站条目名只能是一个目录名，且必须归属指定环境（`<uuid>` 或 `<uuid>-<时间>-<随机>`）
pub(crate) fn validate_trash_entry_name(name: &str, profile_id: &str) -> CoreResult<String> {
    crate::validation::validate_uuid(profile_id)?;
    let clean = name;
    let owned = clean == profile_id || clean.strip_prefix(profile_id).is_some_and(|rest| rest.starts_with('-'));
    if clean.ends_with([' ', '.']) || !owned || clean.contains(['\\', '/', ':']) || clean == "." || clean == ".." {
        return Err(CoreError::new(ErrorCode::UnsafePath, "回收站目录名格式非法或不属于该环境。").with_id(profile_id));
    }
    Ok(clean.to_string())
}

pub(crate) fn relative_trash_target(target: Option<&str>, profile_id: &str, trash_roots: &[&Path]) -> CoreResult<String> {
    let raw = target.unwrap_or(profile_id);
    let path = Path::new(raw);
    if path.is_absolute() {
        let parent = path.parent().map(normalize_path_for_compare);
        if !trash_roots.iter().any(|root| parent.as_deref() == Some(&normalize_path_for_compare(root))) {
            return Err(CoreError::new(ErrorCode::UnsafePath, "旧版回收目标不属于已核验的回收站。").with_id(profile_id));
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
        return validate_trash_entry_name(name, profile_id);
    }
    validate_trash_entry_name(raw, profile_id)
}

pub(crate) fn directory_exists(path: &Path) -> CoreResult<bool> {
    check_no_reparse_points_in_ancestors(path)?;
    match fs::symlink_metadata(to_extended_path(path)) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(CoreError::new(ErrorCode::UnsafePath, format!("路径不是目录：{}", path.display()))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn missing_rebind_path(path: &Path) -> CoreError {
    CoreError::new(ErrorCode::StorageIdMismatch, format!("目标缺少完整数据：{}。请移动整个 Brave 数据根目录。", path.display()))
}

fn compare_relocated_tree(old: &Path, candidate: &Path) -> CoreResult<()> {
    let mut pending = vec![(old.to_path_buf(), candidate.to_path_buf())];
    while let Some((src, dst)) = pending.pop() {
        if !directory_exists(&dst)? {
            return Err(missing_rebind_path(&dst));
        }
        for entry in fs::read_dir(to_extended_path(&src))? {
            let entry = entry?;
            let old_path = src.join(entry.file_name());
            let new_path = dst.join(entry.file_name());
            check_no_reparse_points_in_ancestors(&old_path)?;
            let metadata = entry.metadata()?;
            if metadata.is_dir() {
                pending.push((old_path, new_path));
            } else if !regular_file_exists(&new_path)? || fs::metadata(to_extended_path(&new_path))?.len() != metadata.len() {
                return Err(missing_rebind_path(&new_path));
            }
        }
    }
    Ok(())
}

fn validate_rebind_layout(
    conn: &rusqlite::Connection,
    root: &Path,
    old_locator: Option<&StorageLocator>,
    marker: Option<&RootMarker>,
) -> CoreResult<Vec<(String, String)>> {
    let trash = root.join("trash");
    let old_root = old_locator.map(|old| Path::new(&old.data_root));
    let old_trash = old_root.map(|old| old.join("trash"));
    let mut accepted_trash_roots = vec![trash.as_path()];
    if let Some(old) = &old_trash { accepted_trash_roots.push(old); }
    let relocated = old_root.is_none_or(|old| normalize_path_for_compare(old) != normalize_path_for_compare(root));
    for name in ["profiles", "trash", "backups"] {
        let target = root.join(name);
        let present = directory_exists(&target)?;
        if relocated && marker.is_some_and(|m| m.schema_version >= LOCATOR_SCHEMA_VERSION) && !present {
            return Err(missing_rebind_path(&target));
        }
    }
    if let Some(old) = old_locator.filter(|_| relocated) {
        if let Ok(verified) = verify_locator(Path::new(""), old) {
            for name in ["profiles", "trash", "backups"] {
                let prior = verified.data_root.join(name);
                if directory_exists(&prior)? {
                    compare_relocated_tree(&prior, &root.join(name))?;
                }
            }
        }
    }

    let mut operations = std::collections::HashMap::<String, (String, Option<String>)>::new();
    let mut relative_targets = Vec::new();
    let mut stmt = conn.prepare("SELECT operation_id, profile_id, kind, target_path FROM pending_operations")?;
    let ops = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, Option<String>>(3)?)))?;
    for op in ops {
        let (operation_id, id, kind, target) = op?;
        crate::validation::validate_uuid(&id)?;
        if matches!(kind.as_str(), "delete" | "restore_trash") {
            let name = relative_trash_target(target.as_deref(), &id, &accepted_trash_roots)?;
            if target.as_deref() != Some(&name) {
                relative_targets.push((operation_id, name.clone()));
            }
            operations.insert(id, (kind, Some(name)));
        } else if matches!(kind.as_str(), "create" | "swap_snapshot" | "restore_backup" | "purge_trash" | "purge_snapshot") {
            operations.insert(id, (kind, target));
        } else {
            return Err(CoreError::new(ErrorCode::StorageError, "无法识别数据库中的未完成操作。"));
        }
    }
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let trash_column = if version >= 5 { "trash_dir_name" } else { "NULL" };
    let mut stmt = conn.prepare(&format!("SELECT id, lifecycle, {trash_column} FROM profiles WHERE lifecycle <> 'purged'"))?;
    let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?)))?;
    for row in rows {
        let (id, lifecycle, trash_name) = row?;
        crate::validation::validate_uuid(&id)?;
        let profile = root.join("profiles").join(&id);
        let has_profile = directory_exists(&profile)?;
        let pending = operations.get(&id);
        let kind = pending.map(|(kind, _)| kind.as_str());
        if matches!(kind, Some("delete" | "restore_trash")) || lifecycle == "deleted" {
            if kind == Some("purge_trash") { continue; }
            let name = pending.and_then(|(_, name)| name.as_deref()).or(trash_name.as_deref());
            let has_trash = if let Some(name) = name {
                let name = relative_trash_target(Some(name), &id, &accepted_trash_roots)?;
                directory_exists(&trash.join(name))?
            } else if directory_exists(&trash)? {
                let mut found = false;
                for entry in fs::read_dir(to_extended_path(&trash))? {
                    let entry = entry?;
                    if validate_trash_entry_name(&entry.file_name().to_string_lossy(), &id).is_ok() {
                        found |= directory_exists(&entry.path())?;
                    }
                }
                found
            } else { false };
            if !has_trash && !(kind.is_some() && has_profile) {
                return Err(missing_rebind_path(&trash.join(&id)));
            }
        } else if lifecycle == "active" && !matches!(kind, Some("restore_backup" | "swap_snapshot")) {
            let prefs = profile.join("user-data").join("Default").join("Preferences");
            if !regular_file_exists(&prefs)? { return Err(missing_rebind_path(&prefs)); }
        } else if !has_profile && kind != Some("create") {
            return Err(missing_rebind_path(&profile));
        }
    }
    Ok(relative_targets)
}

/// 两阶段配置阶段 1：先执行只读预检，通过后才准备目录、迁移旧库并写入根标识；不覆盖 `storage-config.json`
pub fn prepare_data_root_without_saving(
    raw_input: &str,
    allow_existing_marker: bool,
) -> CoreResult<VerifiedStorage> {
    let (root_path, vol) = validate_candidate_data_root(raw_input, allow_existing_marker)?;
    prepare_validated_data_root(&root_path, vol, &app_data_dir_path()?, allow_existing_marker)
}

/// 针对已校验候选根执行准备阶段：只读预检 → 创建目录/迁移旧库/换算回收目标 → 写入根标识（不覆盖定位记录）
pub(crate) fn prepare_validated_data_root(
    root_path: &Path,
    vol: VolumeIdentity,
    app_data_dir: &Path,
    allow_existing_marker: bool,
) -> CoreResult<VerifiedStorage> {
    let RebindPreflight { marker, source, relative_targets } =
        preflight_rebind_validated_candidate(root_path, allow_existing_marker, app_data_dir)?;
    let db_path = app_data_dir.join("browsernest.sqlite3");
    let marker_path = root_path.join(ROOT_MARKER_FILE);
    let installation_id = marker.as_ref().map(|m| m.installation_id.clone())
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    fs::create_dir_all(app_data_dir)?;
    fs::create_dir_all(root_path)?;
    let probe_file = root_path.join(format!(".write-probe-{}", Uuid::new_v4()));
    fs::write(&probe_file, b"ok").map_err(|e| CoreError::new(ErrorCode::StorageUnavailable, format!("所选 Brave 用户数据目录不可写：{e}")))?;
    let _ = fs::remove_file(&probe_file);

    match source {
        Some(path) if path != db_path => {
            migrate_legacy_db_if_missing(app_data_dir, root_path)?;
        }
        Some(_) => {}
        None => {
            ensure_missing_db_slot(&db_path)?;
            let staged = app_data_dir.join(format!(".db-setup-{}.sqlite3", Uuid::new_v4()));
            let result = (|| -> CoreResult<()> {
                let db = crate::db::Database::open(&staged)?;
                drop(db);
                publish_new_database(&staged, &db_path)
            })();
            let _ = fs::remove_file(&staged);
            result?;
        }
    }
    if !relative_targets.is_empty() {
        let db = crate::db::Database::open_existing(&db_path)?;
        let mut conn = db.connect()?;
        let tx = conn.transaction()?;
        for (operation_id, name) in relative_targets {
            tx.execute("UPDATE pending_operations SET target_path = ?1 WHERE operation_id = ?2", rusqlite::params![name, operation_id])?;
        }
        tx.commit()?;
    }
    if marker.is_none() {
        let marker = RootMarker {
            schema_version: LOCATOR_SCHEMA_VERSION,
            installation_id: installation_id.clone(),
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        let temp = root_path.join(format!(".root-marker-{}.tmp", Uuid::new_v4()));
        let result = (|| -> CoreResult<()> {
            use std::io::Write;
            let mut file = fs::OpenOptions::new().create_new(true).write(true).open(&temp)?;
            file.write_all(&serde_json::to_vec_pretty(&marker)?)?;
            file.sync_all()?;
            drop(file);
            fs::hard_link(&temp, &marker_path)?;
            Ok(())
        })();
        let _ = fs::remove_file(&temp);
        result?;
    }
    for sub in ["profiles", "trash", "backups"] {
        fs::create_dir_all(root_path.join(sub))?;
    }
    let db = crate::db::Database::open_existing(&db_path)?;
    if db.get_setting("storage_installation_id")?.is_none() {
        db.set_setting("storage_installation_id", &installation_id)?;
    }

    let locator = StorageLocator {
        schema_version: LOCATOR_SCHEMA_VERSION,
        installation_id,
        data_root: root_path.to_string_lossy().to_string(),
        volume_guid: vol.volume_guid,
        volume_serial: vol.volume_serial,
    };
    Ok(VerifiedStorage { app_data_dir: app_data_dir.to_path_buf(), locator, data_root: root_path.to_path_buf() })
}

/// 两阶段配置阶段 2：将已核验通过的定位配置原子写入 `<exe目录>\data\storage-config.json`
pub fn commit_storage_locator(storage: &VerifiedStorage) -> CoreResult<()> {
    save_storage_locator_to_file(&storage.app_data_dir, &storage.locator)
}

/// 初始化或关联指定的 Brave 用户数据根目录，并将定位配置写入 `<exe目录>\data\storage-config.json`
pub fn initialize_or_attach_data_root(
    raw_input: &str,
    allow_existing_marker: bool,
) -> CoreResult<VerifiedStorage> {
    let verified = prepare_data_root_without_saving(raw_input, allow_existing_marker)?;
    commit_storage_locator(&verified)?;
    Ok(verified)
}

pub(crate) fn require_metadata_db(path: &Path) -> CoreResult<()> {
    if regular_file_exists(path)? {
        return Ok(());
    }
    Err(missing_metadata_db(path))
}

fn missing_metadata_db(path: &Path) -> CoreError {
    CoreError::new(ErrorCode::StorageUnavailable,
        format!("元数据库缺失（{}）。请在设置中使用本安装的元数据库备份恢复。", path.display()))
}

/// 若 `<exe目录>\data\browsernest.sqlite3` 不存在，但所关联的旧 Brave 根目录中存在旧版数据库，
/// 则无损复制迁移至 `data\` 目录（保留原文件不删）；若 `data\browsernest.sqlite3` 已存在，绝不覆盖。
pub fn migrate_legacy_db_if_missing(app_data_dir: &Path, legacy_root: &Path) -> CoreResult<bool> {
    let target_db = app_data_dir.join("browsernest.sqlite3");
    if target_db.exists() {
        return Ok(false);
    }

    let legacy_db = legacy_root.join("browsernest.sqlite3");
    if !legacy_db.exists() || !legacy_db.is_file() {
        return Ok(false);
    }

    let conn = crate::db::Database::open_read_only(&legacy_db)?;
    write_sqlite_snapshot(&conn, &target_db, quick_check)?;
    Ok(true)
}

fn regular_file_exists(path: &Path) -> CoreResult<bool> {
    check_no_reparse_points_in_ancestors(path)?;
    match fs::symlink_metadata(to_extended_path(path)) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(CoreError::new(ErrorCode::UnsafePath, format!("路径不是普通文件：{}", path.display()))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn ensure_missing_db_slot(path: &Path) -> CoreResult<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    for target in [path.to_path_buf(), path.with_file_name(format!("{name}-wal")),
        path.with_file_name(format!("{name}-shm")), path.with_file_name(format!("{name}-journal"))] {
        if regular_file_exists(&target)? {
            return Err(CoreError::new(ErrorCode::StorageError,
                format!("目标已有数据库或 SQLite 日志，请先将其保存在其他位置：{}", target.display())));
        }
    }
    Ok(())
}

fn publish_new_database(staged: &Path, target: &Path) -> CoreResult<()> {
    fs::OpenOptions::new().write(true).open(staged)?.sync_all()?;
    // NTFS hard link creation is atomic and fails if a destination already exists.
    fs::hard_link(to_extended_path(staged), to_extended_path(target))?;
    Ok(())
}

fn write_sqlite_snapshot(
    source: &rusqlite::Connection,
    target: &Path,
    validate: impl FnOnce(&rusqlite::Connection) -> CoreResult<()>,
) -> CoreResult<()> {
    ensure_missing_db_slot(target)?;
    let temp = target.with_file_name(format!(".db-copy-{}.sqlite3", Uuid::new_v4()));
    let result = (|| -> CoreResult<()> {
        source.execute("VACUUM INTO ?1", [temp.to_string_lossy().as_ref()])?;
        let check = crate::db::Database::open_read_only(&temp)?;
        validate(&check)?;
        drop(check);
        ensure_missing_db_slot(target)?;
        publish_new_database(&temp, target)
    })();
    let _ = fs::remove_file(&temp);
    result
}

fn quick_check(conn: &rusqlite::Connection) -> CoreResult<()> {
    let status: String = conn.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if status == "ok" {
        Ok(())
    } else {
        Err(CoreError::new(ErrorCode::StorageError, "元数据库未通过 SQLite quick_check。"))
    }
}

fn validate_metadata_snapshot(conn: &rusqlite::Connection, id: &str) -> CoreResult<()> {
    quick_check(conn)?;
    crate::db::Database::validate_metadata_schema(conn)?;
    let mut foreign_keys = conn.prepare("PRAGMA foreign_key_check")?;
    if foreign_keys.query([])?.next()?.is_some() {
        return Err(CoreError::new(ErrorCode::StorageError, "元数据库备份包含无效的外键引用。"));
    }
    if crate::db::Database::read_setting(conn, "storage_installation_id")?.as_deref() != Some(id) {
        return Err(CoreError::new(ErrorCode::StorageIdMismatch, "元数据库备份与当前安装身份不一致。"));
    }
    Ok(())
}

pub const METADATA_DB_BACKUP_DIR: &str = "db-backups";
pub(crate) fn backup_metadata_db(storage: &VerifiedStorage, conn: &rusqlite::Connection) -> CoreResult<PathBuf> {
    let dir = storage.app_data_dir.join(METADATA_DB_BACKUP_DIR);
    check_no_reparse_points_in_ancestors(&dir)?;
    fs::create_dir_all(to_extended_path(&dir))?;
    let path = dir.join(format!("browsernest-metadata-{}-{}.sqlite3", chrono::Utc::now().format("%Y%m%dT%H%M%SZ"), Uuid::new_v4()));
    write_sqlite_snapshot(conn, &path, |snapshot| validate_metadata_snapshot(snapshot, &storage.locator.installation_id))?;
    Ok(path)
}

/// Recover metadata while the GUI owns the installation mutex and has no active core.
pub fn restore_missing_metadata_db(app_data_dir: &Path, backup: &Path) -> CoreResult<VerifiedStorage> {
    let locator = read_storage_locator_from_file(app_data_dir)?.ok_or_else(|| {
        CoreError::new(ErrorCode::SetupRequired, "找不到现有定位记录，无法核验备份的安装身份。")
    })?;
    let storage = verify_locator(app_data_dir, &locator)?;
    let target = storage.db_path();
    ensure_missing_db_slot(&target)?;
    let source = crate::db::Database::open_read_only(backup)?;
    validate_metadata_snapshot(&source, &locator.installation_id)?;
    let marker = read_root_marker(&storage.data_root.join(ROOT_MARKER_FILE))?;
    validate_rebind_layout(&source, &storage.data_root, Some(&locator), marker.as_ref())?;
    crate::manager::CoreManager::preflight_storage_rebind(&source, &storage.data_root, Some(&locator))?;
    write_sqlite_snapshot(&source, &target, |snapshot| validate_metadata_snapshot(snapshot, &locator.installation_id))?;
    Ok(storage)
}

/// 读取并核验当前程序目录下的 `data` 与已配置的 Brave 用户数据目录（GUI 和 CLI 共用唯一入口）。
///
/// 规则：
/// 1. BrowserNest 本体数据永远位于 `<exe目录>\data`；
/// 2. Brave 用户数据目录从 `<exe目录>\data\storage-config.json` 读取并严格核验；
/// 3. 若尚未配置 Brave 用户数据目录，返回 `SETUP_REQUIRED`，提示在桌面端选择非 C 盘目录。
pub fn load_and_verify_storage() -> CoreResult<VerifiedStorage> {
    load_configured_storage(&app_data_dir_path()?)
}

fn load_configured_storage(app_data_dir: &Path) -> CoreResult<VerifiedStorage> {
    let locator = read_storage_locator_from_file(app_data_dir)?.ok_or_else(|| {
        CoreError::new(
            ErrorCode::SetupRequired,
            "尚未完成首次 Brave 用户数据目录配置，请先打开 BrowserNest 桌面端选择非 C 盘 Brave 用户数据目录。",
        )
    })?;

    require_metadata_db(&app_data_dir.join("browsernest.sqlite3"))?;
    verify_locator(app_data_dir, &locator)
}

/// 核验给定的定位记录与当前磁盘状态是否一致
pub fn verify_locator(
    app_data_dir: &Path,
    locator: &StorageLocator,
) -> CoreResult<VerifiedStorage> {
    let root_path = PathBuf::from(&locator.data_root);
    if !root_path.exists() || !root_path.is_dir() {
        return Err(CoreError::new(
            ErrorCode::StorageUnavailable,
            format!(
                "Brave 用户数据目录不存在或磁盘未连接：{}。请恢复原磁盘或在桌面端重新定位。",
                locator.data_root
            ),
        ));
    }

    check_no_reparse_points_in_ancestors(&root_path)?;

    let vol = inspect_volume_for_path(&root_path)?;
    if vol.drive_type != DRIVE_FIXED || !vol.fs_name.eq_ignore_ascii_case("NTFS") {
        return Err(CoreError::new(
            ErrorCode::StorageUnavailable,
            "Brave 用户数据目录所在卷不再是本地固定 NTFS 磁盘。",
        ));
    }

    if !vol.volume_guid.eq_ignore_ascii_case(&locator.volume_guid)
        || vol.volume_serial != locator.volume_serial
    {
        return Err(CoreError::new(
            ErrorCode::StorageIdMismatch,
            format!(
                "Brave 用户数据目录所在卷身份不匹配（可能更换了磁盘或盘符漂移）：{}。请在桌面端重新定位。",
                locator.data_root
            ),
        ));
    }

    let marker = read_root_marker(&root_path.join(ROOT_MARKER_FILE))?.ok_or_else(|| {
        CoreError::new(ErrorCode::StorageIdMismatch, format!("Brave 用户数据目录缺少身份标识文件：{ROOT_MARKER_FILE}"))
    })?;
    if marker.installation_id != locator.installation_id {
        return Err(CoreError::new(
            ErrorCode::StorageIdMismatch,
            "Brave 用户数据目录 installation_id 与配置记录不匹配，已拒绝访问。",
        ));
    }

    for name in ["profiles", "trash", "backups"] {
        let sub = root_path.join(name);
        if !directory_exists(&sub)? {
            fs::create_dir_all(to_extended_path(&sub))?;
        }
    }
    Ok(VerifiedStorage {
        app_data_dir: app_data_dir.to_path_buf(),
        locator: locator.clone(),
        data_root: root_path,
    })
}

/// 从 `<exe目录>\data\storage-config.json` 读取定位配置
pub(crate) fn read_storage_locator_from_file(app_data_dir: &Path) -> CoreResult<Option<StorageLocator>> {
    let cfg_path = app_data_dir.join(STORAGE_CONFIG_FILE);
    if !regular_file_exists(&cfg_path)? {
        return Ok(None);
    }
    let raw = fs::read_to_string(&cfg_path)?;
    let locator: StorageLocator = serde_json::from_str(&raw).map_err(|e| {
        CoreError::new(
            ErrorCode::StorageIdMismatch,
            format!("{} 内容损坏：{e}", cfg_path.display()),
        )
    })?;
    Ok(Some(locator))
}

/// 将定位配置原子写入 `<exe目录>\data\storage-config.json` 并复读验证
fn save_storage_locator_to_file(app_data_dir: &Path, locator: &StorageLocator) -> CoreResult<()> {
    let cfg_path = app_data_dir.join(STORAGE_CONFIG_FILE);
    let tmp_path = app_data_dir.join(format!(".storage-config-{}.tmp", Uuid::new_v4()));
    let content = serde_json::to_string_pretty(locator)?;
    {
        use std::io::Write;
        let mut file = fs::OpenOptions::new().create_new(true).write(true).open(&tmp_path)?;
        file.write_all(content.as_bytes())?;
        file.sync_all()?;
    }
    if let Err(e) = fs::rename(&tmp_path, &cfg_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e.into());
    }

    let reread = read_storage_locator_from_file(app_data_dir)?;
    match reread {
        Some(r)
            if r.installation_id == locator.installation_id
                && r.data_root == locator.data_root =>
        {
            Ok(())
        }
        _ => Err(CoreError::new(
            ErrorCode::StorageError,
            "storage-config.json 写入后复读校验不一致。",
        )),
    }
}

/// 向上查找第一个存在的祖先目录
fn find_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = path.to_path_buf();
    loop {
        if cur.exists() {
            return Some(cur);
        }
        if !cur.pop() {
            return None;
        }
    }
}

/// 将以 0 终止的 UTF-16 缓冲区转为 String
pub fn wide_buf_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

#[cfg(test)]
#[path = "storage_tests.rs"]
mod storage_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rejects_c_drive_unc_and_traversal() {
        assert!(validate_candidate_data_root(r"C:\BrowserNestData", false).is_err());
        assert!(validate_candidate_data_root(r"\\server\share\data", false).is_err());
        assert!(validate_candidate_data_root(r"D:\foo\..\bar", false).is_err());
        assert!(validate_candidate_data_root(r"D:\", false).is_err());
        assert!(validate_candidate_data_root(r"\\?\D:\BrowserNestData", false).is_err());
    }

    #[test]
    fn test_extended_path_conversion() {
        let ext = to_extended_path(Path::new(r"D:\BrowserNestData\profiles\abc"));
        assert_eq!(ext.to_string_lossy(), r"\\?\D:\BrowserNestData\profiles\abc");
    }

    #[test]
    fn test_storage_locator_file_roundtrip() {
        let dir = std::env::temp_dir().join(format!("bn-storage-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let loc = StorageLocator {
            schema_version: LOCATOR_SCHEMA_VERSION,
            installation_id: "inst-test-1".to_string(),
            data_root: r"D:\BrowserNestData".to_string(),
            volume_guid: r"\\?\Volume{00000000-0000-0000-0000-000000000000}\".to_string(),
            volume_serial: 12345,
        };
        save_storage_locator_to_file(&dir, &loc).unwrap();
        let loaded = read_storage_locator_from_file(&dir).unwrap().unwrap();
        assert_eq!(loaded.installation_id, loc.installation_id);
        assert_eq!(loaded.data_root, loc.data_root);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_legacy_db_migration_never_overwrites_existing_data_db() {
        let base = std::env::temp_dir().join(format!("bn-migrate-test-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let legacy_root = base.join("legacy_root");
        fs::create_dir_all(&app_data).unwrap();
        fs::create_dir_all(&legacy_root).unwrap();

        let legacy = rusqlite::Connection::open(legacy_root.join("browsernest.sqlite3")).unwrap();
        legacy.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE sample(value TEXT); INSERT INTO sample VALUES ('LEGACY_CONTENT');").unwrap();

        // 1. Consistent migration includes committed WAL data.
        let migrated = migrate_legacy_db_if_missing(&app_data, &legacy_root).unwrap();
        assert!(migrated);
        let copied = rusqlite::Connection::open(app_data.join("browsernest.sqlite3")).unwrap();
        let value: String = copied.query_row("SELECT value FROM sample", [], |r| r.get(0)).unwrap();
        assert_eq!(value, "LEGACY_CONTENT");
        drop(copied);
        drop(legacy);
        assert!(legacy_root.join("browsernest.sqlite3").exists());

        // 2. 目标 data\browsernest.sqlite3 已存在时：绝不覆盖现有 data 内容
        fs::write(app_data.join("browsernest.sqlite3"), b"CURRENT_DATA_BACKUP").unwrap();
        fs::write(legacy_root.join("browsernest.sqlite3"), b"OTHER_CONTENT").unwrap();
        let migrated_again = migrate_legacy_db_if_missing(&app_data, &legacy_root).unwrap();
        assert!(!migrated_again);
        assert_eq!(
            fs::read(app_data.join("browsernest.sqlite3")).unwrap(),
            b"CURRENT_DATA_BACKUP"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
