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
pub fn resolve_and_prepare_app_data_dir() -> CoreResult<PathBuf> {
    let exe = std::env::current_exe().map_err(|e| {
        CoreError::new(ErrorCode::InternalError, format!("无法获取当前程序路径：{e}"))
    })?;
    let exe_dir = exe.parent().ok_or_else(|| {
        CoreError::new(ErrorCode::InternalError, "无法解析程序所在目录。")
    })?;

    let app_data_dir = exe_dir.join("data");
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

    if path.exists() {
        if !path.is_dir() {
            return Err(CoreError::new(
                ErrorCode::UnsafePath,
                "目标路径是一个文件而非目录。",
            ));
        }
        let marker_path = path.join(ROOT_MARKER_FILE);
        if marker_path.exists() {
            if !allow_existing_marker {
                return Err(CoreError::new(
                    ErrorCode::UnsafePath,
                    "目标目录已存在 BrowserNest 数据标识，请使用“关联已有目录”。",
                ));
            }
        } else {
            let mut entries = fs::read_dir(&path)?;
            if entries.next().is_some() {
                return Err(CoreError::new(
                    ErrorCode::UnsafePath,
                    "目标目录非空且不含 BrowserNest 标识文件，请选择空白目录或新建专用子目录。",
                ));
            }
        }
    }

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

/// 两阶段配置阶段 1：校验并准备 Brave 用户数据根目录，但不立即覆盖 `storage-config.json`
pub fn prepare_data_root_without_saving(
    raw_input: &str,
    allow_existing_marker: bool,
) -> CoreResult<VerifiedStorage> {
    let app_data_dir = resolve_and_prepare_app_data_dir()?;
    let (root_path, vol) = validate_candidate_data_root(raw_input, allow_existing_marker)?;

    // 防止已有环境被误绑定到无关目录；若 storage-config.json 内容损坏，允许回退依靠数据库中的
    // storage_installation_id 与目标目录 .browsernest-root.json 合法重建配置，打破无法修复死循环（Bug 11）。
    let existing = match read_storage_locator_from_file(&app_data_dir) {
        Ok(loc) => loc,
        Err(e) => {
            tracing::warn!(
                "检测到 storage-config.json 损坏（{}），将依据数据库与目标根标识重新校验并重建配置。",
                e.message
            );
            None
        }
    };
    let db_path = app_data_dir.join("browsernest.sqlite3");
    let marker_path = root_path.join(ROOT_MARKER_FILE);
    if let Some(ref old) = existing {
        let marker: RootMarker = serde_json::from_str(&fs::read_to_string(&marker_path).map_err(|_| {
            CoreError::new(ErrorCode::StorageIdMismatch, "已有环境只能重新定位到保留原身份标识的完整数据目录。")
        })?)?;
        if marker.installation_id != old.installation_id {
            return Err(CoreError::new(ErrorCode::StorageIdMismatch, "目标数据根身份与原目录不同，已拒绝重新绑定。"));
        }
    }
    if db_path.is_file() {
        let db = crate::db::Database::open(&db_path)?;
        let rows = db.list_live_profiles()?;
        if !rows.is_empty() && !marker_path.is_file() {
            return Err(CoreError::new(ErrorCode::StorageIdMismatch, "已有数据库不能绑定空白数据目录。"));
        }
        if let Some(bound) = db.get_setting("storage_installation_id")? {
            let marker_raw = fs::read_to_string(&marker_path).map_err(|_| {
                CoreError::new(
                    ErrorCode::StorageIdMismatch,
                    "目标目录缺少 .browsernest-root.json 标识，已有数据库不能绑定不匹配的空白目录。",
                )
            })?;
            let marker: RootMarker = serde_json::from_str(&marker_raw).map_err(|_| {
                CoreError::new(
                    ErrorCode::StorageIdMismatch,
                    "目标目录中的 .browsernest-root.json 标识文件损坏。",
                )
            })?;
            if bound != marker.installation_id {
                return Err(CoreError::new(ErrorCode::StorageIdMismatch, "数据库与目标数据根身份不一致。"));
            }
        }
        for row in rows {
            if row.lifecycle == browsernest_protocol::ProfileLifecycle::Active {
                let prefs = root_path.join("profiles").join(&row.id).join("user-data").join("Default").join("Preferences");
                check_no_reparse_points_in_ancestors(&prefs)?;
                if !prefs.is_file() {
                    return Err(CoreError::new(ErrorCode::StorageIdMismatch, format!("目标数据目录缺少环境 {}，拒绝重新定位。", row.name)));
                }
            }
        }
    }
    fs::create_dir_all(&root_path)?;
    for sub in ["profiles", "trash", "backups"] {
        fs::create_dir_all(root_path.join(sub))?;
    }

    let probe_file = root_path.join(format!(".write-probe-{}", Uuid::new_v4()));
    fs::write(&probe_file, b"ok").map_err(|e| {
        CoreError::new(
            ErrorCode::StorageUnavailable,
            format!("所选 Brave 用户数据目录不可写：{e}"),
        )
    })?;
    let _ = fs::remove_file(&probe_file);

    // 仅在 `<exe目录>\data\browsernest.sqlite3` 完全不存在时，兼容迁入旧版 Brave 目录中的数据库；
    // 先完成旧库迁移再落盘新的 .browsernest-root.json，防止迁移失败时在空白目录残留半成品标识文件。
    let _ = migrate_legacy_db_if_missing(&app_data_dir, &root_path)?;

    let marker_path = root_path.join(ROOT_MARKER_FILE);
    let installation_id = if marker_path.exists() {
        let content = fs::read_to_string(&marker_path)?;
        let marker: RootMarker = serde_json::from_str(&content).map_err(|_| {
            CoreError::new(
                ErrorCode::StorageIdMismatch,
                "已有目录中的 .browsernest-root.json 标识文件损坏。",
            )
        })?;
        marker.installation_id
    } else {
        let id = Uuid::new_v4().hyphenated().to_string();
        let marker = RootMarker {
            schema_version: LOCATOR_SCHEMA_VERSION,
            installation_id: id.clone(),
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        fs::write(&marker_path, serde_json::to_string_pretty(&marker)?)?;
        id
    };

    let locator = StorageLocator {
        schema_version: LOCATOR_SCHEMA_VERSION,
        installation_id,
        data_root: root_path.to_string_lossy().to_string(),
        volume_guid: vol.volume_guid,
        volume_serial: vol.volume_serial,
    };

    Ok(VerifiedStorage {
        app_data_dir,
        locator,
        data_root: root_path,
    })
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

    // 使用 SQLite VACUUM INTO 生成包含已提交 WAL 内容的完整一致快照，避免直接拷贝主库与 WAL 不一致
    let tmp_db = app_data_dir.join(format!(".db-migration-{}.sqlite3", Uuid::new_v4()));
    let result = (|| -> CoreResult<()> {
        let conn = rusqlite::Connection::open_with_flags(
            &legacy_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute(
            "VACUUM INTO ?1",
            rusqlite::params![tmp_db.to_string_lossy().as_ref()],
        )?;
        let check = rusqlite::Connection::open_with_flags(
            &tmp_db,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let integrity: String = check.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if integrity != "ok" {
            return Err(CoreError::new(
                ErrorCode::StorageError,
                "旧数据库迁移完整性检查失败。",
            ));
        }
        drop(check);
        // Windows 下 FlushFileBuffers(sync_all) 需要写权限句柄，不能使用只读 File::open
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&tmp_db)?
            .sync_all()?;
        fs::rename(&tmp_db, &target_db)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp_db);
    }
    result?;
    Ok(true)
}

/// 读取并核验当前程序目录下的 `data` 与已配置的 Brave 用户数据目录（GUI 和 CLI 共用唯一入口）。
///
/// 规则：
/// 1. BrowserNest 本体数据永远位于 `<exe目录>\data`；
/// 2. Brave 用户数据目录从 `<exe目录>\data\storage-config.json` 读取并严格核验；
/// 3. 若尚未配置 Brave 用户数据目录，返回 `SETUP_REQUIRED`，提示在桌面端选择非 C 盘目录。
pub fn load_and_verify_storage() -> CoreResult<VerifiedStorage> {
    let app_data_dir = resolve_and_prepare_app_data_dir()?;

    let locator = read_storage_locator_from_file(&app_data_dir)?.ok_or_else(|| {
        CoreError::new(
            ErrorCode::SetupRequired,
            "尚未完成首次 Brave 用户数据目录配置，请先打开 BrowserNest 桌面端选择非 C 盘 Brave 用户数据目录。",
        )
    })?;

    verify_locator(&app_data_dir, &locator)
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

    let marker_path = root_path.join(ROOT_MARKER_FILE);
    if !marker_path.exists() {
        return Err(CoreError::new(
            ErrorCode::StorageIdMismatch,
            format!("Brave 用户数据目录缺少身份标识文件：{ROOT_MARKER_FILE}"),
        ));
    }
    let marker_raw = fs::read_to_string(&marker_path)?;
    let marker: RootMarker = serde_json::from_str(&marker_raw).map_err(|_| {
        CoreError::new(
            ErrorCode::StorageIdMismatch,
            "Brave 用户数据目录身份标识文件格式损坏。",
        )
    })?;
    if marker.installation_id != locator.installation_id {
        return Err(CoreError::new(
            ErrorCode::StorageIdMismatch,
            "Brave 用户数据目录 installation_id 与配置记录不匹配，已拒绝访问。",
        ));
    }

    for sub in ["profiles", "trash", "backups"] {
        let p = root_path.join(sub);
        if !p.exists() {
            fs::create_dir_all(&p)?;
        }
    }

    Ok(VerifiedStorage {
        app_data_dir: app_data_dir.to_path_buf(),
        locator: locator.clone(),
        data_root: root_path,
    })
}

/// 从 `<exe目录>\data\storage-config.json` 读取定位配置
fn read_storage_locator_from_file(app_data_dir: &Path) -> CoreResult<Option<StorageLocator>> {
    let cfg_path = app_data_dir.join(STORAGE_CONFIG_FILE);
    if !cfg_path.exists() {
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
