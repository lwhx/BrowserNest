//! BrowserNest 共享协议定义：包含 Named Pipe 请求/响应、CLI 输出 DTO 与错误码映射。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 当前 Named Pipe 协议版本号
pub const PROTOCOL_VERSION: u32 = 1;

/// 单帧最大消息大小（1 MiB）
pub const MAX_FRAME_SIZE: usize = 1024 * 1024;

/// 活动环境列表单次返回上限
pub const MAX_LIST_PROFILES: usize = 2000;

/// 默认受控本地 CDP 端口（避开常见 Electron/IDE 抢占的 9222）
pub const DEFAULT_CDP_PORT: u16 = 19222;

/// 默认 CDP 绑定回环地址（严禁修改为 0.0.0.0）
pub const CDP_LOOPBACK_HOST: &str = "127.0.0.1";

/// 浏览器真实运行状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileStatus {
    Stopped,
    Starting,
    Running,
    Background,
    Unknown,
    Error,
}

impl ProfileStatus {
    /// 转为数据库存储字符串
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Background => "background",
            Self::Unknown => "unknown",
            Self::Error => "error",
        }
    }

    /// 从数据库字符串解析
    pub fn parse(s: &str) -> Self {
        match s {
            "stopped" => Self::Stopped,
            "starting" => Self::Starting,
            "running" => Self::Running,
            "background" => Self::Background,
            "error" => Self::Error,
            _ => Self::Unknown,
        }
    }
}

/// 环境生命周期状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProfileLifecycle {
    Creating,
    Active,
    Deleting,
    Deleted,
    Purged,
    Error,
}

impl ProfileLifecycle {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Creating => "creating",
            Self::Active => "active",
            Self::Deleting => "deleting",
            Self::Deleted => "deleted",
            Self::Purged => "purged",
            Self::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "creating" => Self::Creating,
            "active" => Self::Active,
            "deleting" => Self::Deleting,
            "deleted" => Self::Deleted,
            "purged" => Self::Purged,
            _ => Self::Error,
        }
    }
}

/// CLI 输出的环境精简概要（严格遵循 V2.0 JSON 契约）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliProfileSummary {
    pub id: String,
    pub name: String,
    pub status: ProfileStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cdp_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ws_endpoint: Option<String>,
    /// 当前活跃会话的唯一运行代次（供 AI 通过 list/resolve/status 校验浏览器是否重启，Bug 06）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
}

/// CLI 分页元数据包装响应（仅当显式传 `with_meta: true` 时返回；默认 `profile.list` 保持数组格式向后兼容）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliProfilePage {
    pub items: Vec<CliProfileSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total: Option<usize>,
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// 环境磁盘体积后台统计状态
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskSizeStatus {
    #[default]
    Pending,
    Scanning,
    Ready,
    Stale,
    Error,
}

/// 磁盘体积增量更新事件载荷（`profile-size-updated`）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileSizeUpdatedEvent {
    pub profile_id: String,
    pub size_bytes: u64,
    pub scan_status: DiskSizeStatus,
    pub revision: u64,
    #[serde(default)]
    pub storage_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calculated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// 运行状态增量变更事件载荷（`profile-runtime-changed`）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileRuntimeChangedEvent {
    pub profile_id: String,
    pub status: ProfileStatus,
    pub window_visible: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ws_endpoint: Option<String>,
    #[serde(default)]
    pub cdp_ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    pub revision: u64,
    #[serde(default)]
    pub storage_identity: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// GUI 使用的完整环境详情
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileDetail {
    pub id: String,
    pub name: String,
    pub accounts: Vec<String>,
    pub notes: Option<String>,
    pub default_url: Option<String>,
    pub theme_color: Option<String>,
    pub locked: bool,
    pub pinned: bool,
    pub size_bytes: u64,
    /// 磁盘体积统计状态（首次统计完成前为 `pending`，前端展示“待统计”）
    #[serde(default)]
    pub size_status: DiskSizeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_calculated_at: Option<String>,
    #[serde(default)]
    pub size_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_storage_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_error: Option<String>,
    pub lifecycle: ProfileLifecycle,
    pub status: ProfileStatus,
    #[serde(default)]
    pub runtime_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime_storage_identity: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub last_opened_at: Option<String>,
    pub downloads_dir: String,
    pub cdp_port: Option<u16>,
    pub cdp_url: Option<String>,
    pub ws_endpoint: Option<String>,
    /// 当前会话运行代次（供 GUI 切号二次确认精确校验）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    pub last_error: Option<String>,
}

/// 平台标签分类用于 GUI 分页筛选和账号标签的识别色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountPlatform {
    Xiaohongshu,
    Douyin,
    WechatChannels,
    Kuaishou,
    Bilibili,
}

/// GUI 分页环境列表响应（后端 SQLite 统一执行搜索/筛选/分页，附带全局统计与单开活跃环境）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileDetailPage {
    pub items: Vec<ProfileDetail>,
    /// 当前搜索与筛选条件下的总匹配条数
    pub total: usize,
    /// 实际返回的页码（从 1 开始；末页删空时自动校正）
    pub page: usize,
    pub page_size: usize,
    pub has_more: bool,
    /// 全部未删除环境总数
    pub total_all: usize,
    /// 故障环境总数
    pub error_count: usize,
    /// 已锁定环境总数
    pub locked_count: usize,
    /// 运行中/后台环境总数
    pub running_count: usize,
    /// 兼容旧客户端。恰好一个运行中或后台环境时返回。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_running: Option<ProfileDetail>,
    /// 跨页的运行中、后台及启动中环境。
    #[serde(default)]
    pub active_profiles: Vec<ProfileDetail>,
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub recent_opens: std::collections::HashMap<String, ProfileOpenSummary>,
    /// This page was read from metadata without a live runtime monitor.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub runtime_offline: bool,
    #[serde(default, skip_serializing_if = "std::collections::HashMap::is_empty")]
    pub account_platforms: std::collections::HashMap<String, AccountPlatform>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileOpenSummary {
    pub source: String,
    pub detail: String,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_name: Option<String>,
}

/// 回收站中的已删除环境项（含独立健康状态，单条异常不再拖垮整个回收站列表，Bug 04）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrashedProfile {
    pub id: String,
    pub name: String,
    pub notes: Option<String>,
    pub deleted_at: Option<String>,
    pub trash_dir_name: String,
    pub trash_path: String,
    pub size_bytes: u64,
    #[serde(default = "default_true")]
    pub healthy: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

/// 回收站恢复结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RestoreResult {
    pub ok: bool,
    pub id: String,
    pub name: String,
    pub renamed: bool,
}

/// 回收站彻底清除结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PurgeResult {
    pub ok: bool,
    pub id: String,
    pub freed_bytes: u64,
}

/// 清理可再生缓存结果（保留登录态）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheCleanResult {
    pub ok: bool,
    pub id: String,
    pub name: String,
    pub freed_bytes: u64,
    pub removed_dirs: usize,
}

/// 单环境冷备份结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupResult {
    pub ok: bool,
    pub id: String,
    pub name: String,
    pub backup_path: String,
    pub file_count: usize,
    pub size_bytes: u64,
}

/// 从冷备份 ZIP 恢复结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupRestoreResult {
    pub ok: bool,
    pub id: String,
    pub name: String,
    pub restored_files: usize,
}

/// 恢复前保留的历史快照条目（`.user-data-rollback-<uuid>`）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RollbackSnapshot {
    pub snapshot_name: String,
    pub full_path: String,
    pub size_bytes: u64,
    pub created_at: String,
}

/// 清理历史快照结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotPurgeResult {
    pub ok: bool,
    pub id: String,
    pub snapshot_name: String,
    pub freed_bytes: u64,
}

/// AI 任务租约完整凭证（仅在 `lease.acquire` / `lease.heartbeat` 时返回给持有者）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseInfo {
    pub ok: bool,
    pub lease_id: String,
    pub profile_id: String,
    pub profile_name: String,
    pub owner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    pub expires_at: String,
    pub remaining_secs: u64,
}

/// AI 任务租约公开脱敏视图（用于 `lease.status` 与冲突错误详情，严禁暴露 `lease_id`）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeasePublicInfo {
    pub profile_id: String,
    pub profile_name: String,
    pub owner: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    pub expires_at: String,
    pub remaining_secs: u64,
}

/// GUI / CLI 活动日志条目
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityLogEntry {
    pub id: i64,
    pub source: String,
    pub action: String,
    pub profile_id: Option<String>,
    pub profile_name: Option<String>,
    pub success: bool,
    pub detail: String,
    pub created_at: String,
}

/// 当前用户 PATH 注册状态
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CliPathStatus {
    pub exe_dir: String,
    pub cli_exists: bool,
    pub in_user_path: bool,
}

/// 打开环境的动作类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenAction {
    Started,
    Reused,
    ReopenedWindow,
}

/// 打开环境返回结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenResult {
    pub ok: bool,
    pub id: String,
    pub name: String,
    pub status: ProfileStatus,
    pub action: OpenAction,
    pub window_visible: bool,
    pub foreground: bool,
    pub cdp_host: String,
    pub cdp_port: u16,
    pub cdp_url: String,
    pub ws_endpoint: String,
    /// 本次浏览器会话的唯一运行代次（供 AI 客户端校验归属，防切号重连串号）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
}

/// 优雅关闭环境返回结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CloseResult {
    pub ok: bool,
    pub id: String,
    pub name: String,
    pub status: ProfileStatus,
    pub already_stopped: bool,
}

/// 删除环境返回结果
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteResult {
    pub ok: bool,
    pub id: String,
    pub name: String,
    pub trash_path: String,
}

/// Brave 安装检测信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BraveInstallation {
    pub found: bool,
    pub path: Option<String>,
    pub version: Option<String>,
    pub source: String,
    pub is_standard_path: bool,
}

fn default_true() -> bool {
    true
}

/// 存储目录状态信息（区分 BrowserNest 本体数据目录与 Brave 用户数据目录）
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageInfo {
    pub configured: bool,
    /// 运行期实时核验的存储卷在线状态（磁盘掉线或卷身份漂移时为 false）
    #[serde(default = "default_true")]
    pub storage_online: bool,
    /// BrowserNest 本体数据目录（固定为 `<exe所在目录>\data`，存放数据库、日志、WebView2）
    pub app_data_dir: String,
    /// Brave 独立用户数据根目录（非 C 盘固定 NTFS，存放 profiles / downloads / trash / backups）
    pub data_root: Option<String>,
    pub trash_dir: Option<String>,
    pub backups_dir: Option<String>,
    pub free_bytes: Option<u64>,
    pub installation_id: Option<String>,
    pub cdp_port: u16,
    pub minimize_to_tray: bool,
    pub auto_start: bool,
}

/// 标准错误码集合（与 V2.0 文档 7.2 退出码一一对应）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    // 退出码 2：参数错误
    InvalidArgument,
    InvalidUuid,
    InvalidName,
    InvalidUrl,

    // 退出码 3：资源不存在
    ProfileNotFound,
    NameNotFound,

    // 退出码 4：状态冲突或单开互斥
    AnotherProfileRunning,
    ProfileBusy,
    ProfileLocked,
    StateUnknown,
    AmbiguousName,

    // 退出码 5：浏览器与 CDP 启动/关闭失败
    BraveNotFound,
    CdpPortInUse,
    CdpNotReady,
    LaunchFailed,
    WindowNotReady,
    LaunchTimeout,
    CloseTimeout,

    // 退出码 6：核心通信异常
    CoreUnavailable,
    IpcTimeout,
    IncompatibleProtocol,
    SessionMismatch,

    // 退出码 7：存储安全与内部错误
    StorageError,
    UnsafePath,
    ResponseTooLarge,
    InternalError,

    // 退出码 8：首次配置与存储环境异常
    SetupRequired,
    StorageUnavailable,
    StorageIdMismatch,
    InsufficientSpace,
}

impl ErrorCode {
    /// 获取 CLI 退出码
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::InvalidArgument
            | Self::InvalidUuid
            | Self::InvalidName
            | Self::InvalidUrl => 2,

            Self::ProfileNotFound | Self::NameNotFound => 3,

            Self::AnotherProfileRunning
            | Self::ProfileBusy
            | Self::ProfileLocked
            | Self::StateUnknown
            | Self::AmbiguousName => 4,

            Self::BraveNotFound
            | Self::CdpPortInUse
            | Self::CdpNotReady
            | Self::LaunchFailed
            | Self::WindowNotReady
            | Self::LaunchTimeout
            | Self::CloseTimeout => 5,

            Self::CoreUnavailable
            | Self::IpcTimeout
            | Self::IncompatibleProtocol
            | Self::SessionMismatch => 6,

            Self::StorageError
            | Self::UnsafePath
            | Self::ResponseTooLarge
            | Self::InternalError => 7,

            Self::SetupRequired
            | Self::StorageUnavailable
            | Self::StorageIdMismatch
            | Self::InsufficientSpace => 8,
        }
    }
}

/// 统一结构化错误载荷
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorPayload {
    pub ok: bool,
    pub code: ErrorCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl ErrorPayload {
    /// 创建标准错误载荷
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            ok: false,
            code,
            message: message.into(),
            id: None,
            details: None,
        }
    }

    /// 附加环境 UUID
    pub fn with_id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// 附加诊断详情（如单开冲突时当前运行的环境信息）
    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }
}

/// Named Pipe IPC 请求包
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IpcRequest {
    pub version: u32,
    pub request_id: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

/// Named Pipe IPC 响应包
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcResponse {
    pub version: u32,
    pub request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorPayload>,
}

impl IpcResponse {
    /// 构造成功响应
    pub fn ok(request_id: String, result: Value) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            request_id,
            result: Some(result),
            error: None,
        }
    }

    /// 构造错误响应
    pub fn err(request_id: String, error: ErrorPayload) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            request_id,
            result: None,
            error: Some(error),
        }
    }
}

/// 故障环境处置动作
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorProfileAction {
    Retry,
    Remove,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_exit_codes_match_spec() {
        assert_eq!(ErrorCode::InvalidUuid.exit_code(), 2);
        assert_eq!(ErrorCode::ProfileNotFound.exit_code(), 3);
        assert_eq!(ErrorCode::AnotherProfileRunning.exit_code(), 4);
        assert_eq!(ErrorCode::CdpPortInUse.exit_code(), 5);
        assert_eq!(ErrorCode::CoreUnavailable.exit_code(), 6);
        assert_eq!(ErrorCode::ResponseTooLarge.exit_code(), 7);
        assert_eq!(ErrorCode::SetupRequired.exit_code(), 8);
    }

    #[test]
    fn test_ipc_request_rejects_unknown_fields() {
        let raw = r#"{"version":1,"request_id":"1","method":"profile.list","params":{},"evil":true}"#;
        let parsed: Result<IpcRequest, _> = serde_json::from_str(raw);
        assert!(parsed.is_err());
    }
}
