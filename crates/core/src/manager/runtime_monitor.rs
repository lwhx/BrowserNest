//! 统一浏览器运行状态监控服务（RuntimeMonitor）
//!
//! 设计要点：
//! - 每个 `CoreManager` 实例仅维护唯一 1 条后台自适应监控线程，所有查询接口共享同一份原子快照；
//! - 每次采集仅执行 1 次 Windows Brave 进程枚举并按规范化 `user_data_dir` 构建哈希索引，将匹配复杂度由 O(N×P) 降为 O(N+P)；
//! - 进程状态与 CDP 探活分离缓存：CDP 缓存严格绑定 `(profile_id, pid, process_created_at, generation_id, cdp_port, ws_endpoint)` 六元组身份，
//!   任何字段变化立即失效，绝不将旧账号 CDP 误返给新账号；
//! - 并发刷新请求采用 Single-Flight 合并，多个同时到达的查询共享同一次采集结果；
//! - 绝不在持有 DB 锁或状态写锁时执行 Windows 枚举、窗口检测或 CDP 网络请求；
//! - 仅在状态/进程身份/代次/窗口/CDP 发生变化时推送 `profile-runtime-changed` 增量事件（携带 `revision` 与 `storage_identity`）。

use crate::brave::detect_brave;
use crate::cdp::{build_cdp_url, probe_verified_cdp_version};
use crate::db::{Database, SessionRow};
use crate::error::CoreResult;
use crate::process::{
    enumerate_current_session_brave_processes, find_visible_top_level_windows,
    has_unidentified_brave, is_verified_brave_main, unique_profile_main, BraveExitHandle, BraveProcessInfo,
    ProcessIdentity,
};
use crate::storage::{canonical_path_for_compare, VerifiedStorage};
use browsernest_protocol::{ProfileLifecycle, ProfileRuntimeChangedEvent, ProfileStatus};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// 启动/关闭/切号过渡态高频采集周期（300 ms）
const INTERVAL_TRANSITION: Duration = Duration::from_millis(300);
/// 存在运行中/后台环境时的采集周期（1.5 s）
const INTERVAL_ACTIVE: Duration = Duration::from_millis(1500);
/// 全部环境停止且窗口可见时的采集周期（6 s）
const INTERVAL_IDLE_VISIBLE: Duration = Duration::from_secs(6);
/// 隐藏到托盘且无活动环境时的低频采集周期（20 s）
const INTERVAL_IDLE_TRAY: Duration = Duration::from_secs(20);
/// 存储离线初始退避周期与最大退避上限
const INTERVAL_OFFLINE_BASE: Duration = Duration::from_secs(10);
const INTERVAL_OFFLINE_MAX: Duration = Duration::from_secs(30);

/// CDP 探活缓存有效期（仅当进程六元组身份未变化时复用）
const CDP_CACHE_TTL: Duration = Duration::from_secs(10);

/// 普通查询允许复用的默认运行快照新鲜度上限（10 秒，配合后台自适应采集与操作后立即主动刷新）
pub const DEFAULT_SNAPSHOT_MAX_AGE: Duration = Duration::from_secs(10);

/// 运行状态增量变更事件回调
pub type RuntimeEventSink = Arc<dyn Fn(ProfileRuntimeChangedEvent) + Send + Sync>;

/// 可注入的进程枚举提供者（默认使用真实 Windows 快照枚举，测试可注入模拟故障与 PID 复用场景）
pub type ProcessEnumerator = Arc<dyn Fn() -> CoreResult<Vec<BraveProcessInfo>> + Send + Sync>;

/// 可注入的窗口可见性探测提供者
pub type WindowProbe = Arc<dyn Fn(u32) -> bool + Send + Sync>;

/// 可注入的受控 CDP 探活提供者（返回 `Option<ws_endpoint>`）
pub type CdpProbe = Arc<dyn Fn(u16, u32) -> Option<String> + Send + Sync>;

/// 单个环境的完整运行态快照（含进程、窗口、代次与 CDP 身份）
#[derive(Debug, Clone)]
pub struct RuntimeSnapshot {
    pub profile_id: String,
    pub status: ProfileStatus,
    pub pid: Option<u32>,
    pub process_created_at: Option<String>,
    pub executable_path: Option<String>,
    pub user_data_dir: String,
    pub windows_session_id: Option<u32>,
    pub generation_id: Option<String>,
    pub window_visible: bool,
    pub cdp_port: Option<u16>,
    pub cdp_url: Option<String>,
    pub ws_endpoint: Option<String>,
    pub cdp_ready: bool,
    pub verified_at: String,
    pub revision: u64,
    pub last_error: Option<String>,
}

impl RuntimeSnapshot {
    /// 构造默认停机快照（供未出现在表中的环境兜底）
    pub fn stopped(profile_id: &str, user_data_dir: String, revision: u64) -> Self {
        Self {
            profile_id: profile_id.to_string(),
            status: ProfileStatus::Stopped,
            pid: None,
            process_created_at: None,
            executable_path: None,
            user_data_dir,
            windows_session_id: None,
            generation_id: None,
            window_visible: false,
            cdp_port: None,
            cdp_url: None,
            ws_endpoint: None,
            cdp_ready: false,
            verified_at: chrono::Utc::now().to_rfc3339(),
            revision,
            last_error: None,
        }
    }

    /// 对比两次快照的核心运行态字段是否发生实质变化（决定是否推送增量事件）
    fn core_state_changed(&self, other: &Self) -> bool {
        self.status != other.status
            || self.pid != other.pid
            || self.process_created_at != other.process_created_at
            || self.generation_id != other.generation_id
            || self.window_visible != other.window_visible
            || self.cdp_port != other.cdp_port
            || self.cdp_url != other.cdp_url
            || self.ws_endpoint != other.ws_endpoint
            || self.cdp_ready != other.cdp_ready
            || self.last_error != other.last_error
    }

    fn to_changed_event(&self, storage_identity: &str) -> ProfileRuntimeChangedEvent {
        ProfileRuntimeChangedEvent {
            profile_id: self.profile_id.clone(),
            status: self.status,
            window_visible: self.window_visible,
            cdp_port: self.cdp_port,
            cdp_url: self.cdp_url.clone(),
            ws_endpoint: self.ws_endpoint.clone(),
            cdp_ready: self.cdp_ready,
            generation_id: self.generation_id.clone(),
            revision: self.revision,
            storage_identity: storage_identity.to_string(),
            last_error: self.last_error.clone(),
        }
    }
}

/// 全局原子替换的运行态快照表（读操作仅拷贝 `Arc` 指针）
#[derive(Debug, Clone)]
pub struct RuntimeSnapshotTable {
    pub by_profile: HashMap<String, RuntimeSnapshot>,
    /// 当前处于 `Running | Background | Starting` 状态的全部受管环境 UUID
    pub active_profile_ids: Vec<String>,
    /// 当前处于 `Unknown` 状态的受管环境 UUID
    pub unknown_profile_ids: Vec<String>,
    /// 本周期进程枚举中是否出现无法读取命令行的未知权限 Brave 进程（用于兜底尚未入表的新环境及防短路误判）
    pub any_access_denied: bool,
    /// 若本周期进程枚举或 DB 读取失败则记录明确错误信息（严禁将失败结果视作全部停止）
    pub enumeration_failed: Option<String>,
    pub revision: u64,
    pub captured_at: Instant,
    pub initialized: bool,
    /// 当前 RuntimeMonitor 实例唯一标识（含存储根身份与实例 UUID，避免重建同目录核心时 revision 归零冲突）
    pub runtime_identity: String,
}

impl RuntimeSnapshotTable {
    fn empty(runtime_identity: String) -> Self {
        Self {
            by_profile: HashMap::new(),
            active_profile_ids: Vec::new(),
            unknown_profile_ids: Vec::new(),
            any_access_denied: false,
            enumeration_failed: None,
            revision: 0,
            captured_at: Instant::now(),
            initialized: false,
            runtime_identity,
        }
    }

    /// 按 UUID 查询快照：
    /// - DB 明确处于 Error 时返回 Error；
    /// - 若 DB 已恢复为非 Error 但快照表尚残留旧 Error 脏帧，不复用该脏帧；
    /// - 若上次进程枚举失败或存在不可读权限进程，则保守返回 `Unknown`，绝不误判为 `Stopped`。
    pub fn get_or_default(&self, profile_id: &str, lifecycle: ProfileLifecycle, user_data_dir: String) -> RuntimeSnapshot {
        if lifecycle == ProfileLifecycle::Error {
            return RuntimeSnapshot {
                profile_id: profile_id.to_string(),
                status: ProfileStatus::Error,
                pid: None,
                process_created_at: None,
                executable_path: None,
                user_data_dir,
                windows_session_id: None,
                generation_id: None,
                window_visible: false,
                cdp_port: None,
                cdp_url: None,
                ws_endpoint: None,
                cdp_ready: false,
                verified_at: chrono::Utc::now().to_rfc3339(),
                revision: self.revision,
                last_error: None,
            };
        }
        if let Some(snap) = self.by_profile.get(profile_id) {
            if snap.status != ProfileStatus::Error {
                return snap.clone();
            }
        }
        if let Some(ref err_msg) = self.enumeration_failed {
            return RuntimeSnapshot {
                profile_id: profile_id.to_string(),
                status: ProfileStatus::Unknown,
                pid: None,
                process_created_at: None,
                executable_path: None,
                user_data_dir,
                windows_session_id: None,
                generation_id: None,
                window_visible: false,
                cdp_port: None,
                cdp_url: None,
                ws_endpoint: None,
                cdp_ready: false,
                verified_at: chrono::Utc::now().to_rfc3339(),
                revision: self.revision,
                last_error: Some(err_msg.clone()),
            };
        }
        if self.any_access_denied {
            return RuntimeSnapshot {
                profile_id: profile_id.to_string(),
                status: ProfileStatus::Unknown,
                pid: None,
                process_created_at: None,
                executable_path: None,
                user_data_dir,
                windows_session_id: None,
                generation_id: None,
                window_visible: false,
                cdp_port: None,
                cdp_url: None,
                ws_endpoint: None,
                cdp_ready: false,
                verified_at: chrono::Utc::now().to_rfc3339(),
                revision: self.revision,
                last_error: Some("存在无法读取命令行的未知权限 Brave 进程。".into()),
            };
        }
        RuntimeSnapshot::stopped(profile_id, user_data_dir, self.revision)
    }
}

/// CDP 缓存严格绑定的身份键（任一字段变化立即失效旧缓存，防端口/PID 复用跨账号串号）
#[derive(Debug, Clone, PartialEq, Eq)]
struct CdpIdentityKey {
    profile_id: String,
    pid: u32,
    process_created_at: Option<String>,
    generation_id: Option<String>,
    cdp_port: u16,
}

#[derive(Debug, Clone)]
struct CachedCdpEntry {
    key: CdpIdentityKey,
    cdp_url: Option<String>,
    ws_endpoint: Option<String>,
    cdp_ready: bool,
    verified_at: Instant,
}

/// 监控运行指标（供基准测试与回归断言使用）
#[derive(Debug, Clone, Default)]
pub struct RuntimeMonitorMetrics {
    pub total_enumerations: u64,
    pub coalesced_waits: u64,
    pub cdp_probes: u64,
    pub cdp_cache_hits: u64,
    pub events_emitted: u64,
}

struct MonitorControl {
    shutdown: bool,
    low_priority_tray: bool,
    transition_ops: usize,
    wake_requested: bool,
    offline_backoff_level: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RefreshMode {
    Background,
    FreshProcesses,
    FreshCdp,
}

struct SingleFlightGate {
    in_flight: bool,
    /// 当前正在执行或已启动的最高采集轮次号
    active_flight_id: u64,
    /// 已完全提交的最高采集轮次号
    completed_flight_id: u64,
    /// 是否有显式 `refresh_now()` 要求在当前航班结束后紧接着执行新一轮新鲜采集（保证因果一致性）
    next_refresh: Option<RefreshMode>,
}

struct MonitorShared {
    storage: VerifiedStorage,
    /// 每次 RuntimeMonitor 实例唯一的标识（`<storage_identity>#<uuid>`），防重建同目录核心时 revision 归零被前端误丢弃
    runtime_identity: String,
    db: Arc<Database>,
    snapshot: RwLock<Arc<RuntimeSnapshotTable>>,
    cdp_cache: Mutex<HashMap<String, CachedCdpEntry>>,
    control: Mutex<MonitorControl>,
    control_cv: Condvar,
    flight: Mutex<SingleFlightGate>,
    flight_cv: Condvar,
    revision_seq: AtomicU64,
    shutdown_fast: AtomicBool,
    event_sink: RwLock<Option<RuntimeEventSink>>,
    enumerator: ProcessEnumerator,
    window_probe: WindowProbe,
    cdp_probe: CdpProbe,
    /// 主进程身份判定策略（官方程序路径 + 当前 Windows 会话）
    identity: Arc<dyn Fn() -> ProcessIdentity + Send + Sync>,
    verify_live_handle: bool,
    // 指标计数器
    total_enumerations: AtomicU64,
    coalesced_waits: AtomicU64,
    cdp_probes: AtomicU64,
    cdp_cache_hits: AtomicU64,
    events_emitted: AtomicU64,
}

/// 统一浏览器运行状态监控服务（每个核心实例唯一）
pub struct RuntimeMonitor {
    shared: Arc<MonitorShared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

/// 监控器的外部依赖集合：进程枚举、窗口探测、CDP 探测与进程身份来源。
struct MonitorHooks {
    enumerator: ProcessEnumerator,
    window_probe: WindowProbe,
    cdp_probe: CdpProbe,
    identity: Arc<dyn Fn() -> ProcessIdentity + Send + Sync>,
}

impl RuntimeMonitor {
    /// 创建并启动唯一的后台自适应监控线程
    pub fn new(storage: VerifiedStorage, db: Arc<Database>, storage_identity: String) -> Self {
        let enumerator: ProcessEnumerator =
            Arc::new(enumerate_current_session_brave_processes);
        let window_probe: WindowProbe =
            Arc::new(|pid| !find_visible_top_level_windows(pid).is_empty());
        let cdp_probe: CdpProbe = Arc::new(|port, pid| {
            probe_verified_cdp_version(port, pid, Duration::from_millis(350))
                .and_then(|v| v.web_socket_debugger_url)
        });
        let identity_db = Arc::clone(&db);
        let identity = Arc::new(move || {
            let saved_path = identity_db.get_setting("brave_path").ok().flatten();
            ProcessIdentity::verified(detect_brave(saved_path.as_deref()).path.map(PathBuf::from))
                .unwrap_or(ProcessIdentity::Unverified)
        });
        Self::with_identity(
            storage,
            db,
            storage_identity,
            MonitorHooks {
                enumerator,
                window_probe,
                cdp_probe,
                identity,
            },
            true,
        )
    }

    /// 支持注入自定义进程/窗口/CDP 探针（便于单元测试模拟 PID 复用、端口复用与进程枚举故障）。
    ///
    /// 注入的进程身份不做官方程序路径校验，但 Windows 会话仍必须与本进程一致。
    pub fn with_providers(
        storage: VerifiedStorage,
        db: Arc<Database>,
        storage_identity: String,
        enumerator: ProcessEnumerator,
        window_probe: WindowProbe,
        cdp_probe: CdpProbe,
    ) -> Self {
        let identity = Arc::new(|| ProcessIdentity::Unverified);
        Self::with_identity(
            storage,
            db,
            storage_identity,
            MonitorHooks {
                enumerator,
                window_probe,
                cdp_probe,
                identity,
            },
            false,
        )
    }

    fn with_identity(
        storage: VerifiedStorage,
        db: Arc<Database>,
        storage_identity: String,
        hooks: MonitorHooks,
        verify_live_handle: bool,
    ) -> Self {
        let MonitorHooks {
            enumerator,
            window_probe,
            cdp_probe,
            identity,
        } = hooks;
        let runtime_identity = format!("{}#{}", storage_identity, uuid::Uuid::new_v4().simple());
        let shared = Arc::new(MonitorShared {
            storage,
            runtime_identity: runtime_identity.clone(),
            db,
            snapshot: RwLock::new(Arc::new(RuntimeSnapshotTable::empty(runtime_identity))),
            cdp_cache: Mutex::new(HashMap::new()),
            control: Mutex::new(MonitorControl {
                shutdown: false,
                low_priority_tray: false,
                transition_ops: 0,
                wake_requested: false,
                offline_backoff_level: 0,
            }),
            control_cv: Condvar::new(),
            flight: Mutex::new(SingleFlightGate {
                in_flight: false,
                active_flight_id: 0,
                completed_flight_id: 0,
                next_refresh: None,
            }),
            flight_cv: Condvar::new(),
            revision_seq: AtomicU64::new(0),
            shutdown_fast: AtomicBool::new(false),
            event_sink: RwLock::new(None),
            enumerator,
            window_probe,
            cdp_probe,
            identity,
            verify_live_handle,
            total_enumerations: AtomicU64::new(0),
            coalesced_waits: AtomicU64::new(0),
            cdp_probes: AtomicU64::new(0),
            cdp_cache_hits: AtomicU64::new(0),
            events_emitted: AtomicU64::new(0),
        });

        let s = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("browsernest-runtime-monitor".into())
            .spawn(move || monitor_loop(s))
            .ok();

        Self {
            shared,
            worker: Mutex::new(handle),
        }
    }

    /// 返回当前监控实例唯一身份标识
    pub fn runtime_identity(&self) -> &str {
        &self.shared.runtime_identity
    }

    /// 返回当前过渡态计数（供单元测试断言 RAII 守卫归零）
    #[cfg(test)]
    pub fn transition_ops_count(&self) -> usize {
        self.shared
            .control
            .lock()
            .map(|c| c.transition_ops)
            .unwrap_or(0)
    }

    /// 绑定前端 `profile-runtime-changed` 增量事件回调
    pub fn set_event_sink(&self, sink: RuntimeEventSink) {
        if let Ok(mut guard) = self.shared.event_sink.write() {
            *guard = Some(sink);
        }
    }

    /// 解除事件回调（停机或切换存储根前调用，防止旧核心事件串台）
    pub fn clear_event_sink(&self) {
        if let Ok(mut guard) = self.shared.event_sink.write() {
            *guard = None;
        }
    }

    /// 设置窗口隐藏到托盘的低频节能模式
    pub fn set_low_priority_mode(&self, low_priority: bool) {
        if let Ok(mut ctrl) = self.shared.control.lock() {
            ctrl.low_priority_tray = low_priority;
            if !low_priority {
                ctrl.wake_requested = true;
                self.shared.control_cv.notify_all();
            }
        }
    }

    /// 返回 RAII 过渡态守卫：进入过渡态并在离开作用域（含提前 `?` 或 panic）时自动退出，确保计数永不失衡
    pub fn enter_transition(&self) -> TransitionGuard<'_> {
        self.begin_transition();
        TransitionGuard(self)
    }

    /// 进入或离开启动/关闭/切号过渡态（过渡态下监控频率自动切换为 300ms）
    pub fn begin_transition(&self) {
        if let Ok(mut ctrl) = self.shared.control.lock() {
            ctrl.transition_ops = ctrl.transition_ops.saturating_add(1);
            ctrl.wake_requested = true;
            self.shared.control_cv.notify_all();
        }
    }

    pub fn end_transition(&self) {
        if let Ok(mut ctrl) = self.shared.control.lock() {
            ctrl.transition_ops = ctrl.transition_ops.saturating_sub(1);
            ctrl.wake_requested = true;
            self.shared.control_cv.notify_all();
        }
    }

    /// 主动唤醒后台监控线程尽快执行一次采集（非阻塞）
    pub fn trigger_async_refresh(&self) {
        if let Ok(mut ctrl) = self.shared.control.lock() {
            if !ctrl.shutdown {
                ctrl.wake_requested = true;
                self.shared.control_cv.notify_all();
            }
        }
    }

    /// 使指定环境的 CDP 缓存立即失效（用于关闭、切换、删除等状态变化后）
    pub fn invalidate_cdp_cache(&self, profile_id: &str) {
        if let Ok(mut cache) = self.shared.cdp_cache.lock() {
            cache.remove(profile_id);
        }
    }

    /// 清空全部 CDP 缓存（用于切号/存储异常等全局身份重置场景）
    pub fn clear_all_cdp_cache(&self) {
        if let Ok(mut cache) = self.shared.cdp_cache.lock() {
            cache.clear();
        }
    }

    /// 获取符合有效期的共享运行态快照：若缓存仍新鲜则 O(1) 返回（0 次进程枚举），否则触发 Single-Flight 合并采集
    pub fn snapshot(&self, max_age: Duration) -> Arc<RuntimeSnapshotTable> {
        let cur = current_snapshot(&self.shared);
        if cur.initialized && cur.captured_at.elapsed() < max_age {
            return cur;
        }
        collect_coalesced(&self.shared, RefreshMode::Background)
    }

    /// 立即执行一次因果一致的 Single-Flight 合并刷新：
    /// - 空闲时立即启动本轮采集；
    /// - 若已有旧航班正在进行，会安排在其结束后紧接着执行新一轮新鲜采集（并发到达的多次刷新共享同一轮续跑），
    ///   保证返回快照必反映本次调用之后的真实进程状态。
    pub fn refresh_now(&self) -> Arc<RuntimeSnapshotTable> {
        collect_coalesced(&self.shared, RefreshMode::FreshProcesses)
    }

    /// 显式刷新时，重新核验当前 Brave 监听者和 CDP 端点。
    pub(crate) fn refresh_now_with_cdp(&self) -> Arc<RuntimeSnapshotTable> {
        collect_coalesced(&self.shared, RefreshMode::FreshCdp)
    }

    /// 读取运行监控统计指标
    pub fn metrics(&self) -> RuntimeMonitorMetrics {
        RuntimeMonitorMetrics {
            total_enumerations: self.shared.total_enumerations.load(Ordering::Relaxed),
            coalesced_waits: self.shared.coalesced_waits.load(Ordering::Relaxed),
            cdp_probes: self.shared.cdp_probes.load(Ordering::Relaxed),
            cdp_cache_hits: self.shared.cdp_cache_hits.load(Ordering::Relaxed),
            events_emitted: self.shared.events_emitted.load(Ordering::Relaxed),
        }
    }

    /// 优雅停止后台监控线程（严格在 `control` 锁内置位并唤醒，并始终通过 `worker` 锁等待后台线程退出完毕）
    pub fn shutdown(&self) {
        self.clear_event_sink();
        self.shared.shutdown_fast.store(true, Ordering::SeqCst);
        {
            if let Ok(mut ctrl) = self.shared.control.lock() {
                ctrl.shutdown = true;
                ctrl.wake_requested = true;
                self.shared.control_cv.notify_all();
            }
        }
        if let Ok(mut guard) = self.worker.lock() {
            if let Some(handle) = guard.take() {
                if handle.thread().id() != thread::current().id() {
                    let _ = handle.join();
                }
            }
        }
    }
}

impl Drop for RuntimeMonitor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 过渡态 RAII 守卫，保证任意提前返回路径都不会导致 `transition_ops` 计数泄漏
pub struct TransitionGuard<'a>(&'a RuntimeMonitor);

impl Drop for TransitionGuard<'_> {
    fn drop(&mut self) {
        self.0.end_transition();
    }
}

/// Single-Flight 采集 RAII 守卫：确保即使采集过程中发生 panic，也能安全复位闸门并唤醒所有等待线程，杜绝死锁
struct FlightGuard<'a> {
    shared: &'a MonitorShared,
    active: bool,
}

impl<'a> FlightGuard<'a> {
    fn new(shared: &'a MonitorShared) -> Self {
        Self {
            shared,
            active: true,
        }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut gate = self
            .shared
            .flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        gate.in_flight = false;
        gate.next_refresh = None;
        gate.completed_flight_id = gate.active_flight_id;
        self.shared.flight_cv.notify_all();
    }
}

fn monitor_loop(shared: Arc<MonitorShared>) {
    if shared.shutdown_fast.load(Ordering::SeqCst) {
        return;
    }
    // 启动后先快速执行一次初始采集，保证首次列表查询即命中最新快照
    let _ = collect_coalesced(&shared, RefreshMode::Background);

    loop {
        let wait_dur = compute_next_interval(&shared);
        let Ok(mut ctrl) = shared.control.lock() else {
            return;
        };
        if ctrl.shutdown {
            return;
        }
        if !ctrl.wake_requested {
            let Ok((guard, _)) = shared.control_cv.wait_timeout(ctrl, wait_dur) else {
                return;
            };
            ctrl = guard;
        }
        if ctrl.shutdown {
            return;
        }
        ctrl.wake_requested = false;
        drop(ctrl);

        let _ = collect_coalesced(&shared, RefreshMode::Background);
    }
}

fn compute_next_interval(shared: &MonitorShared) -> Duration {
    let (in_transition, low_prio, backoff_lvl) = shared
        .control
        .lock()
        .map(|c| (c.transition_ops > 0, c.low_priority_tray, c.offline_backoff_level))
        .unwrap_or((false, false, 0));

    if in_transition {
        return INTERVAL_TRANSITION;
    }

    let has_active = shared
        .snapshot
        .read()
        .map(|s| !s.active_profile_ids.is_empty())
        .unwrap_or(false);

    if has_active {
        return INTERVAL_ACTIVE;
    }

    if backoff_lvl > 0 {
        let shift = backoff_lvl.saturating_sub(1).min(3);
        let secs = INTERVAL_OFFLINE_BASE.as_secs().saturating_mul(1u64 << shift);
        return Duration::from_secs(secs.min(INTERVAL_OFFLINE_MAX.as_secs()));
    }

    if low_prio {
        INTERVAL_IDLE_TRAY
    } else {
        INTERVAL_IDLE_VISIBLE
    }
}

/// Single-Flight 合并采集：
/// - `must_start_fresh = false`：若当前有航班正在采集，直接等待该航班完成并复用结果；
/// - `must_start_fresh = true`：若当前有旧航班正在采集，登记续跑标志并等待后续新一轮新鲜采集完成，保证调用方绝不拿到操作前的过时快照。
fn collect_coalesced(
    shared: &Arc<MonitorShared>,
    mut mode: RefreshMode,
) -> Arc<RuntimeSnapshotTable> {
    {
        let mut gate = shared.flight.lock().unwrap_or_else(|e| e.into_inner());
        if gate.in_flight {
            shared.coalesced_waits.fetch_add(1, Ordering::Relaxed);
            let target_flight = if mode != RefreshMode::Background {
                gate.next_refresh = gate.next_refresh.max(Some(mode));
                gate.active_flight_id.wrapping_add(1)
            } else {
                gate.active_flight_id
            };
            while gate.completed_flight_id < target_flight
                && gate.in_flight
            {
                gate = shared
                    .flight_cv
                    .wait(gate)
                    .unwrap_or_else(|e| e.into_inner());
            }
            return current_snapshot(shared);
        }
        gate.in_flight = true;
        gate.next_refresh = None;
        gate.active_flight_id = gate.active_flight_id.wrapping_add(1);
    }

    let mut flight_guard = FlightGuard::new(shared);

    loop {
        // 在完全不持有任何控制锁、DB 锁或快照写锁的情况下执行进程枚举、窗口检测与 CDP 探活
        let (new_table, diff_events) = execute_single_collection(shared, mode);

        let next_refresh = {
            let mut gate = shared.flight.lock().unwrap_or_else(|e| e.into_inner());
            gate.completed_flight_id = gate.active_flight_id;
            let next = gate.next_refresh.take().filter(|_| !shared.shutdown_fast.load(Ordering::SeqCst));
            if next.is_some() {
                gate.active_flight_id = gate.active_flight_id.wrapping_add(1);
            } else {
                gate.in_flight = false;
                flight_guard.disarm();
            }
            shared.flight_cv.notify_all();
            next
        };

        // 在锁外逐条推送实质状态变化的增量事件
        emit_diff_events(shared, diff_events);

        let Some(next) = next_refresh else {
            return new_table;
        };
        mode = next;
    }
}

fn emit_diff_events(shared: &MonitorShared, diff_events: Vec<ProfileRuntimeChangedEvent>) {
    if !shared.shutdown_fast.load(Ordering::SeqCst) && !diff_events.is_empty() {
        let sink_opt = shared.event_sink.read().ok().and_then(|g| g.clone());
        if let Some(sink) = sink_opt {
            for ev in diff_events {
                shared.events_emitted.fetch_add(1, Ordering::Relaxed);
                sink(ev);
            }
        }
    }
}

fn current_snapshot(shared: &MonitorShared) -> Arc<RuntimeSnapshotTable> {
    shared
        .snapshot
        .read()
        .map(|g| Arc::clone(&g))
        .unwrap_or_else(|_| {
            Arc::new(RuntimeSnapshotTable::empty(
                shared.runtime_identity.clone(),
            ))
        })
}

fn commit_snapshot_and_diff(
    shared: &MonitorShared,
    new_table: Arc<RuntimeSnapshotTable>,
) -> (Arc<RuntimeSnapshotTable>, Vec<ProfileRuntimeChangedEvent>) {
    let mut diff_events = Vec::new();
    let prev_table = if let Ok(mut guard) = shared.snapshot.write() {
        let prev = Arc::clone(&guard);
        *guard = Arc::clone(&new_table);
        Some(prev)
    } else {
        None
    };

    if let Some(prev) = prev_table {
        if prev.initialized {
            for (pid, next_snap) in &new_table.by_profile {
                let changed = match prev.by_profile.get(pid) {
                    None => next_snap.status != ProfileStatus::Stopped,
                    Some(old_snap) => old_snap.core_state_changed(next_snap),
                };
                if changed {
                    diff_events.push(next_snap.to_changed_event(&shared.runtime_identity));
                }
            }
        }
    }

    (new_table, diff_events)
}

/// 执行单周期完整状态采集（核心算法：一次枚举 + 一次规范化索引 + 一次批量会话读取 + 身份绑定 CDP 缓存）
fn execute_single_collection(
    shared: &MonitorShared,
    mode: RefreshMode,
) -> (Arc<RuntimeSnapshotTable>, Vec<ProfileRuntimeChangedEvent>) {
    // 1. 监控存储在线状态以自适应离线退避（不阻断采集，离线仍可识别本地运行中的 Brave 进程）
    let storage_online = shared.storage.verify_online().is_ok();
    if let Ok(mut ctrl) = shared.control.lock() {
        if storage_online {
            ctrl.offline_backoff_level = 0;
        } else {
            ctrl.offline_backoff_level = ctrl.offline_backoff_level.saturating_add(1).min(4);
        }
    }

    // 2. 短暂读取 DB 中的存活环境最小清单与会话表，拿到立即释放 DB 连接锁；
    //    若 DB 查询失败则绝不将快照静默清空为“全部停止”，而是保守进入 enumeration_failed / Unknown 且保留既有 CDP 缓存
    let db_data = shared.db.list_live_profile_identities().and_then(|profiles| {
        shared
            .db
            .list_all_sessions_map()
            .map(|sessions| (profiles, sessions))
    });
    let (live_profiles, sessions_map) = match db_data {
        Ok(pair) => pair,
        Err(e) => {
            let err_msg = format!("读取环境状态数据库失败：{}", e.message);
            let rev = shared.revision_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let verified_at = chrono::Utc::now().to_rfc3339();
            let prev = current_snapshot(shared);
            let mut by_profile = HashMap::with_capacity(prev.by_profile.len());
            let mut unknown_profile_ids = Vec::new();
            for (pid, old_snap) in &prev.by_profile {
                let status = if old_snap.status == ProfileStatus::Error {
                    ProfileStatus::Error
                } else {
                    unknown_profile_ids.push(pid.clone());
                    ProfileStatus::Unknown
                };
                by_profile.insert(
                    pid.clone(),
                    RuntimeSnapshot {
                        profile_id: pid.clone(),
                        status,
                        pid: None,
                        process_created_at: None,
                        executable_path: None,
                        user_data_dir: old_snap.user_data_dir.clone(),
                        windows_session_id: None,
                        generation_id: None,
                        window_visible: false,
                        cdp_port: None,
                        cdp_url: None,
                        ws_endpoint: None,
                        cdp_ready: false,
                        verified_at: verified_at.clone(),
                        revision: rev,
                        last_error: if status == ProfileStatus::Unknown {
                            Some(err_msg.clone())
                        } else {
                            None
                        },
                    },
                );
            }
            let new_table = Arc::new(RuntimeSnapshotTable {
                by_profile,
                active_profile_ids: Vec::new(),
                unknown_profile_ids,
                any_access_denied: prev.any_access_denied,
                enumeration_failed: Some(err_msg),
                revision: rev,
                captured_at: Instant::now(),
                initialized: true,
                runtime_identity: shared.runtime_identity.clone(),
            });
            return commit_snapshot_and_diff(shared, new_table);
        }
    };

    // 3. 统一执行 1 次 Windows Brave 进程枚举（不持任何 DB 或快照锁）
    shared.total_enumerations.fetch_add(1, Ordering::Relaxed);
    let enum_res = (shared.enumerator)();
    let rev = shared.revision_seq.fetch_add(1, Ordering::SeqCst) + 1;
    let verified_at = chrono::Utc::now().to_rfc3339();

    let mut by_profile = HashMap::with_capacity(live_profiles.len());
    let mut active_profile_ids = Vec::new();
    let mut unknown_profile_ids = Vec::new();
    let mut enumeration_failed: Option<String> = None;
    let mut any_access_denied = false;

    match enum_res {
        Err(e) => {
            // 进程枚举失败绝不使用空列表将全部环境误判为 Stopped，全部标记为 Unknown 并记录错误
            let err_msg = format!("进程枚举失败：{}", e.message);
            enumeration_failed = Some(err_msg.clone());
            for (profile_id, lifecycle) in live_profiles {
                let ud = shared
                    .storage
                    .profile_user_data_dir(&profile_id)
                    .to_string_lossy()
                    .to_string();
                let status = if lifecycle == ProfileLifecycle::Error {
                    ProfileStatus::Error
                } else {
                    unknown_profile_ids.push(profile_id.clone());
                    ProfileStatus::Unknown
                };
                by_profile.insert(
                    profile_id.clone(),
                    RuntimeSnapshot {
                        profile_id,
                        status,
                        pid: None,
                        process_created_at: None,
                        executable_path: None,
                        user_data_dir: ud,
                        windows_session_id: None,
                        generation_id: None,
                        window_visible: false,
                        cdp_port: None,
                        cdp_url: None,
                        ws_endpoint: None,
                        cdp_ready: false,
                        verified_at: verified_at.clone(),
                        revision: rev,
                        last_error: if status == ProfileStatus::Unknown {
                            Some(err_msg.clone())
                        } else {
                            None
                        },
                    },
                );
            }
        }
        Ok(all_brave) => {
            // 4. 一次构建 user_data_dir 规范路径 -> 主进程索引（O(P)）
            let identity = (shared.identity)();
            let verified_mains: Vec<BraveProcessInfo> = all_brave
                .iter()
                .filter(|proc| {
                    !proc.is_child_type
                        && proc.user_data_dir.is_some()
                        && is_verified_brave_main(proc, &identity)
                })
                .cloned()
                .collect();
            any_access_denied = has_unidentified_brave(&all_brave, &verified_mains);
            let mut occupants_by_dir: HashMap<String, Vec<&BraveProcessInfo>> = HashMap::new();
            for proc in &all_brave {
                if let Some(raw) = proc.user_data_dir.as_deref() {
                    let dir = canonical_path_for_compare(Path::new(raw));
                    occupants_by_dir.entry(dir).or_default().push(proc);
                }
            }

            let now_utc = chrono::Utc::now();
            // 5. O(1) 哈希匹配每个环境，绝不再对每个环境重复遍历进程列表
            for (profile_id, lifecycle) in live_profiles {
                let ud_path = shared.storage.profile_user_data_dir(&profile_id);
                let ud_str = ud_path.to_string_lossy().to_string();

                if lifecycle == ProfileLifecycle::Error {
                    by_profile.insert(
                        profile_id.clone(),
                        RuntimeSnapshot {
                            profile_id,
                            status: ProfileStatus::Error,
                            pid: None,
                            process_created_at: None,
                            executable_path: None,
                            user_data_dir: ud_str,
                            windows_session_id: None,
                            generation_id: None,
                            window_visible: false,
                            cdp_port: None,
                            cdp_url: None,
                            ws_endpoint: None,
                            cdp_ready: false,
                            verified_at: verified_at.clone(),
                            revision: rev,
                            last_error: None,
                        },
                    );
                    continue;
                }

                let norm_expected = canonical_path_for_compare(&ud_path);
                let occupants = occupants_by_dir.get(&norm_expected).map_or(&[][..], Vec::as_slice);
                let session = sessions_map.get(&profile_id);
                let starting = session.is_some_and(|row| row.last_known_state == ProfileStatus::Starting);
                let verified = unique_profile_main(occupants.iter().copied(), &ud_path, &identity);
                let handle = if shared.verify_live_handle {
                    verified.and_then(|proc| BraveExitHandle::open(proc).ok())
                } else {
                    None
                };
                let alive = || !shared.verify_live_handle
                    || handle.as_ref().is_some_and(|handle| handle.exited().ok() == Some(false));
                if let Some(proc) = verified.filter(|_| !starting && alive()) {
                        let window_visible = (shared.window_probe)(proc.pid);
                        let status = if window_visible {
                            ProfileStatus::Running
                        } else {
                            ProfileStatus::Background
                        };
                        let proc_created_str = proc.creation_filetime.map(|ft| ft.to_string());
                        let generation_id = Some(resolve_verified_generation(session, proc));
                        let (cdp_url, ws_endpoint, cdp_ready) = if let Some(port) = proc.cdp_port {
                            resolve_cached_or_probe_cdp(
                                shared,
                                CdpIdentityKey {
                                    profile_id: profile_id.clone(),
                                    pid: proc.pid,
                                    process_created_at: proc_created_str.clone(),
                                    generation_id: generation_id.clone(),
                                    cdp_port: port,
                                },
                                mode == RefreshMode::FreshCdp,
                            )
                        } else {
                            if let Ok(mut c) = shared.cdp_cache.lock() {
                                c.remove(&profile_id);
                            }
                            (None, None, false)
                        };
                        if alive() {
                        active_profile_ids.push(profile_id.clone());
                        by_profile.insert(
                            profile_id.clone(),
                            RuntimeSnapshot {
                                profile_id,
                                status,
                                pid: Some(proc.pid),
                                process_created_at: proc_created_str,
                                executable_path: proc.exe_path.clone(),
                                user_data_dir: ud_str,
                                windows_session_id: Some(proc.session_id),
                                generation_id,
                                window_visible,
                                cdp_port: proc.cdp_port,
                                cdp_url,
                                ws_endpoint,
                                cdp_ready,
                                verified_at: verified_at.clone(),
                                revision: rev,
                                last_error: None,
                            },
                        );
                        continue;
                    }
                }

                // 未匹配到运行主进程：清理可能残留的旧 CDP 缓存
                if let Ok(mut c) = shared.cdp_cache.lock() {
                    c.remove(&profile_id);
                }

                // Do not publish an endpoint or generation while launch is still uncommitted.
                let is_fresh_starting = session.is_some_and(|s| {
                    s.last_known_state == ProfileStatus::Starting
                        && chrono::DateTime::parse_from_rfc3339(&s.updated_at)
                            .map(|dt| (now_utc - dt.with_timezone(&chrono::Utc)).num_seconds().abs() <= 25)
                            .unwrap_or(false)
                });
                let waiting_for_commit = starting && verified.is_some() && alive();
                if (!occupants.is_empty() && !waiting_for_commit) || (any_access_denied && !waiting_for_commit) {
                    let reason = if occupants.iter().any(|proc| {
                        matches!(&identity, ProcessIdentity::Verified { windows_session_id, .. } if *windows_session_id != proc.session_id)
                    }) {
                        "环境目录被其他 Windows 会话中的 Brave 进程占用。"
                    } else if !occupants.is_empty() {
                        "环境目录仍有进程，但无法核验唯一的 Brave 主进程。"
                    } else {
                        "存在无法读取命令行的未知权限 Brave 进程。"
                    };
                    unknown_profile_ids.push(profile_id.clone());
                    by_profile.insert(
                        profile_id.clone(),
                        RuntimeSnapshot {
                            profile_id,
                            status: ProfileStatus::Unknown,
                            pid: None,
                            process_created_at: None,
                            executable_path: None,
                            user_data_dir: ud_str,
                            windows_session_id: None,
                            generation_id: None,
                            window_visible: false,
                            cdp_port: None,
                            cdp_url: None,
                            ws_endpoint: None,
                            cdp_ready: false,
                            verified_at: verified_at.clone(),
                            revision: rev,
                            last_error: Some(reason.into()),
                        },
                    );
                    continue;
                }

                if is_fresh_starting || waiting_for_commit {
                    active_profile_ids.push(profile_id.clone());
                    by_profile.insert(
                        profile_id.clone(),
                        RuntimeSnapshot {
                            profile_id,
                            status: ProfileStatus::Starting,
                            pid: None,
                            process_created_at: None,
                            executable_path: None,
                            user_data_dir: ud_str,
                            windows_session_id: None,
                            generation_id: None,
                            window_visible: false,
                            cdp_port: None,
                            cdp_url: None,
                            ws_endpoint: None,
                            cdp_ready: false,
                            verified_at: verified_at.clone(),
                            revision: rev,
                            last_error: None,
                        },
                    );
                } else {
                    by_profile.insert(
                        profile_id.clone(),
                        RuntimeSnapshot::stopped(&profile_id, ud_str, rev),
                    );
                }
            }

            // 清理已不存在于 live_profiles 的孤立 CDP 缓存，防内存缓慢增长
            if let Ok(mut c) = shared.cdp_cache.lock() {
                c.retain(|k, _| by_profile.contains_key(k));
            }
        }
    }

    let new_table = Arc::new(RuntimeSnapshotTable {
        by_profile,
        active_profile_ids,
        unknown_profile_ids,
        any_access_denied,
        enumeration_failed,
        revision: rev,
        captured_at: Instant::now(),
        initialized: true,
        runtime_identity: shared.runtime_identity.clone(),
    });

    // 6. 原子替换快照并计算差异事件（仅在状态/身份/窗口/CDP 实质变更时推送）
    commit_snapshot_and_diff(shared, new_table)
}

/// Only a committed session whose full identity matches the live process can supply its generation.
pub(super) fn resolve_verified_generation(session: Option<&SessionRow>, proc: &BraveProcessInfo) -> String {
    if let Some(session) = session {
        if session.pid == Some(proc.pid)
            && session.windows_session_id == Some(proc.session_id)
            && session.cdp_port == proc.cdp_port
            && proc.creation_filetime.is_some_and(|created| session.process_created_at.as_deref() == Some(&created.to_string()))
            && session.executable_path.as_deref().zip(proc.exe_path.as_deref()).is_some_and(|(saved, actual)| {
                crate::storage::paths_refer_same_target(Path::new(saved), Path::new(actual))
            })
        {
            return session.generation_id.clone();
        }
    }
    format!("external-pid-{}-{}", proc.pid, proc.creation_filetime.unwrap_or(0))
}

fn probe_cdp_direct(
    shared: &MonitorShared,
    port: u16,
    pid: u32,
) -> (Option<String>, Option<String>, bool) {
    shared.cdp_probes.fetch_add(1, Ordering::Relaxed);
    if let Some(ws_url) = (shared.cdp_probe)(port, pid) {
        (Some(build_cdp_url(port)), Some(ws_url), true)
    } else {
        (None, None, false)
    }
}

/// 身份绑定 CDP 缓存查询与按需受控探活：
/// - 仅缓存成功就绪的 CDP 结果（10s TTL）；
/// - 探活失败不写负缓存并清理旧条目，确保浏览器冷启动刚就绪即可立即拿到 `ws_endpoint`。
fn resolve_cached_or_probe_cdp(
    shared: &MonitorShared,
    key: CdpIdentityKey,
    force_probe: bool,
) -> (Option<String>, Option<String>, bool) {
    if !force_probe {
        let cache = shared.cdp_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.get(&key.profile_id).filter(|entry| {
            entry.cdp_ready && entry.key == key && entry.verified_at.elapsed() < CDP_CACHE_TTL
        }) {
            shared.cdp_cache_hits.fetch_add(1, Ordering::Relaxed);
            return (entry.cdp_url.clone(), entry.ws_endpoint.clone(), entry.cdp_ready);
        }
    }

    // 缓存过期、身份变化或显式刷新：执行单次受控 CDP 探活
    let (cdp_url, ws_endpoint, cdp_ready) = probe_cdp_direct(shared, key.cdp_port, key.pid);

    if let Ok(mut cache) = shared.cdp_cache.lock() {
        if cdp_ready {
            cache.insert(
                key.profile_id.clone(),
                CachedCdpEntry {
                    key,
                    cdp_url: cdp_url.clone(),
                    ws_endpoint: ws_endpoint.clone(),
                    cdp_ready,
                    verified_at: Instant::now(),
                },
            );
        } else {
            cache.remove(&key.profile_id);
        }
    }

    (cdp_url, ws_endpoint, cdp_ready)
}
