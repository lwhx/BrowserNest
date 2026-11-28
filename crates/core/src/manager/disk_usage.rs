//! 独立环境磁盘体积后台统计服务（DiskUsageService）
//!
//! 锁序铁律（绝不违反，彻底杜绝死锁）：
//! `scheduler` -> `cache` -> `removed_revisions`（单向获取，绝不在持有任意锁期间执行磁盘 I/O 或外部回调）。
//!
//! 核心保障：
//! - 列表查询零同步扫盘，O(1) 返回内存缓存快照；
//! - 限制 2 个后台工作线程，高/普通双优先级有界队列，同 UUID 以 `revision` 绑定严格去重；
//! - `shutdown` 置位与 `condvar.notify_all()` 严格在 `scheduler` 锁内同步，消除 Lost Wakeup 死锁；
//! - 支持破坏性目录操作前有界等待在途扫描退出释放 Windows 目录句柄；
//! - 全程严格防重解析点/Junction/路径穿越与中途拔盘误覆写。

use crate::storage::{
    canonical_path_for_compare, check_no_reparse_points_in_ancestors, to_extended_path,
    VerifiedStorage,
};
use browsernest_protocol::{DiskSizeStatus, ProfileSizeUpdatedEvent};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// 默认体积缓存有效期（15 分钟）
pub const DEFAULT_DISK_USAGE_TTL: Duration = Duration::from_secs(15 * 60);

/// 扫描异常后的自动重试冷却时间（60 秒）
const ERROR_RETRY_COOLDOWN: Duration = Duration::from_secs(60);

/// 后台扫描最大并发工作线程数（严格限制 1～2 个，不盲目增加线程）
const WORKER_COUNT: usize = 2;

/// 后台待扫描有界队列容量上限
const MAX_QUEUE_LEN: usize = 4096;

/// 递归目录扫描深度保护上限
const MAX_DIR_DEPTH: usize = 64;

/// 持久化缓存文件名（位于 `<exe目录>\data\` 下）
const PERSISTED_CACHE_FILE: &str = "disk-usage-cache.json";

/// 体积增量更新事件回调类型
pub type SizeEventSink = Arc<dyn Fn(ProfileSizeUpdatedEvent) + Send + Sync>;

/// 对外暴露的环境体积快照（零磁盘 I/O）
#[derive(Debug, Clone)]
pub struct DiskUsageSnapshot {
    pub profile_id: String,
    pub size_bytes: u64,
    pub calculated_at: Option<String>,
    pub scan_status: DiskSizeStatus,
    pub storage_identity: String,
    pub revision: u64,
    pub last_error: Option<String>,
}

/// 内部缓存条目
#[derive(Debug, Clone)]
struct DiskUsageEntry {
    profile_id: String,
    size_bytes: u64,
    calculated_at: Option<String>,
    calculated_instant: Option<Instant>,
    scan_status: DiskSizeStatus,
    storage_identity: String,
    revision: u64,
    last_error: Option<String>,
}

/// 持久化磁盘体积缓存文件格式（仅保存最近成功统计的有效条目）
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedDiskUsageFile {
    schema_version: u32,
    storage_identity: String,
    entries: HashMap<String, PersistedDiskUsageEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedDiskUsageEntry {
    size_bytes: u64,
    calculated_at: String,
}

/// 运行指标计数器（用于基准测试与验证回归）
#[derive(Debug, Clone, Default)]
pub struct DiskUsageMetrics {
    pub total_scans_executed: u64,
    pub cache_hits: u64,
    pub cancelled_scans: u64,
}

#[derive(Debug, Clone)]
struct ScanTask {
    profile_id: String,
    revision: u64,
}

#[derive(Default)]
struct SchedulerState {
    shutdown: bool,
    high_queue: VecDeque<ScanTask>,
    normal_queue: VecDeque<ScanTask>,
    /// 正在队列中等待的任务（profile_id -> revision）
    queued: HashMap<String, u64>,
    /// 正在被工作线程执行扫描的任务（profile_id -> revision）
    active: HashMap<String, u64>,
    /// 扫描进行中若收到强制重扫请求，登记待复扫（profile_id -> high_priority）
    pending_rescan: HashMap<String, bool>,
}

struct DiskUsageShared {
    storage: VerifiedStorage,
    /// 持久化存储根身份（用于校验 disk-usage-cache.json 是否属于同一目录）
    storage_identity: String,
    /// 当前服务实例唯一身份（`<storage_identity>#<uuid>`，用于前端增量事件隔离，防同目录重建核心后 revision 归零冲突）
    instance_identity: String,
    profiles_root_norm: String,
    ttl: RwLock<Duration>,
    scheduler: Mutex<SchedulerState>,
    cache: Mutex<HashMap<String, DiskUsageEntry>>,
    /// 已删除或被主动静默取消的环境及其取消代次（拦截在途旧任务回写）
    removed_revisions: Mutex<HashMap<String, u64>>,
    work_cv: Condvar,
    /// 工作线程离开某 UUID 扫描时通知等待句柄释放的调用方
    idle_cv: Condvar,
    shutdown_fast: AtomicBool,
    low_priority_mode: AtomicBool,
    revision_seq: AtomicU64,
    event_sink: RwLock<Option<SizeEventSink>>,
    last_persist: Mutex<Instant>,
    scans_executed: AtomicU64,
    cache_hits: AtomicU64,
    cancelled_scans: AtomicU64,
}

/// 独立磁盘体积统计与调度服务
pub struct DiskUsageService {
    shared: Arc<DiskUsageShared>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl DiskUsageService {
    /// 创建并启动后台体积统计服务（自动加载同一 `storage_identity` 的持久化体积缓存）
    pub fn new(storage: VerifiedStorage, ttl: Option<Duration>) -> Self {
        let storage_identity = build_storage_identity(&storage);
        let instance_identity = format!(
            "{}#{}",
            storage_identity,
            uuid::Uuid::new_v4().simple()
        );
        let profiles_root_norm = canonical_path_for_compare(&storage.profiles_dir());
        let ttl_val = ttl.unwrap_or(DEFAULT_DISK_USAGE_TTL);
        let initial_cache = load_persisted_cache(&storage.app_data_dir, &storage_identity, ttl_val);

        let shared = Arc::new(DiskUsageShared {
            storage,
            storage_identity,
            instance_identity,
            profiles_root_norm,
            ttl: RwLock::new(ttl_val),
            scheduler: Mutex::new(SchedulerState::default()),
            cache: Mutex::new(initial_cache),
            removed_revisions: Mutex::new(HashMap::new()),
            work_cv: Condvar::new(),
            idle_cv: Condvar::new(),
            shutdown_fast: AtomicBool::new(false),
            low_priority_mode: AtomicBool::new(false),
            revision_seq: AtomicU64::new(1),
            event_sink: RwLock::new(None),
            last_persist: Mutex::new(Instant::now()),
            scans_executed: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            cancelled_scans: AtomicU64::new(0),
        });

        let mut workers = Vec::with_capacity(WORKER_COUNT);
        for idx in 0..WORKER_COUNT {
            let s = Arc::clone(&shared);
            if let Ok(handle) = thread::Builder::new()
                .name(format!("browsernest-disk-usage-{idx}"))
                .spawn(move || worker_loop(s))
            {
                workers.push(handle);
            }
        }

        Self {
            shared,
            workers: Mutex::new(workers),
        }
    }

    /// 注入前端事件推送回调（发送 `profile-size-updated` 增量事件）
    pub fn set_event_sink(&self, sink: SizeEventSink) {
        if let Ok(mut guard) = self.shared.event_sink.write() {
            *guard = Some(sink);
        }
    }

    /// 解除前端事件回调（切换存储根目录或退出停机前调用，彻底防旧核心事件串台）
    pub fn clear_event_sink(&self) {
        if let Ok(mut guard) = self.shared.event_sink.write() {
            *guard = None;
        }
    }

    /// 调整缓存有效期
    pub fn set_ttl(&self, ttl: Duration) {
        if let Ok(mut guard) = self.shared.ttl.write() {
            *guard = ttl;
        }
    }

    /// 软件隐藏到系统托盘时降低后台扫描优先级，恢复窗口时解除节流
    pub fn set_low_priority_mode(&self, low_priority: bool) {
        self.shared
            .low_priority_mode
            .store(low_priority, Ordering::SeqCst);
    }

    /// 返回当前存储身份签名
    pub fn storage_identity(&self) -> &str {
        &self.shared.storage_identity
    }

    /// O(1) 读取单个环境的磁盘体积缓存快照（绝对不执行磁盘扫描）
    pub fn get_snapshot(&self, profile_id: &str) -> DiskUsageSnapshot {
        let ttl = self
            .shared
            .ttl
            .read()
            .map(|g| *g)
            .unwrap_or(DEFAULT_DISK_USAGE_TTL);

        if let Ok(mut cache) = self.shared.cache.lock() {
            if let Some(entry) = cache.get_mut(profile_id) {
                if entry.storage_identity == self.shared.storage_identity {
                    // Ready 条目超期时转为 Stale，仍保留上一次有效 size_bytes 供立即展示
                    if entry.scan_status == DiskSizeStatus::Ready {
                        let expired = entry
                            .calculated_instant
                            .is_none_or(|ts| ts.elapsed() >= ttl);
                        if expired {
                            entry.scan_status = DiskSizeStatus::Stale;
                        } else {
                            self.shared.cache_hits.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    return DiskUsageSnapshot {
                        profile_id: entry.profile_id.clone(),
                        size_bytes: entry.size_bytes,
                        calculated_at: entry.calculated_at.clone(),
                        scan_status: entry.scan_status,
                        storage_identity: self.shared.instance_identity.clone(),
                        revision: entry.revision,
                        last_error: entry.last_error.clone(),
                    };
                }
            }
        }

        DiskUsageSnapshot {
            profile_id: profile_id.to_string(),
            size_bytes: 0,
            calculated_at: None,
            scan_status: DiskSizeStatus::Pending,
            storage_identity: self.shared.instance_identity.clone(),
            revision: 0,
            last_error: None,
        }
    }

    /// 批量 O(N) 单次加锁读取多个环境的磁盘体积缓存快照（循环外统一采样 `Instant::now()`，消除逐条加锁与高频时钟查询）
    pub fn get_snapshots_batch(&self, profile_ids: &[String]) -> HashMap<String, DiskUsageSnapshot> {
        let mut out = HashMap::with_capacity(profile_ids.len());
        if profile_ids.is_empty() {
            return out;
        }
        let ttl = self
            .shared
            .ttl
            .read()
            .map(|g| *g)
            .unwrap_or(DEFAULT_DISK_USAGE_TTL);
        let now = Instant::now();
        let mut hits = 0u64;

        if let Ok(mut cache) = self.shared.cache.lock() {
            for pid in profile_ids {
                if let Some(entry) = cache.get_mut(pid) {
                    if entry.storage_identity == self.shared.storage_identity {
                        if entry.scan_status == DiskSizeStatus::Ready {
                            let expired = entry
                                .calculated_instant
                                .is_none_or(|ts| now.saturating_duration_since(ts) >= ttl);
                            if expired {
                                entry.scan_status = DiskSizeStatus::Stale;
                            } else {
                                hits += 1;
                            }
                        }
                        out.insert(
                            pid.clone(),
                            DiskUsageSnapshot {
                                profile_id: entry.profile_id.clone(),
                                size_bytes: entry.size_bytes,
                                calculated_at: entry.calculated_at.clone(),
                                scan_status: entry.scan_status,
                                storage_identity: self.shared.instance_identity.clone(),
                                revision: entry.revision,
                                last_error: entry.last_error.clone(),
                            },
                        );
                        continue;
                    }
                }
                out.insert(
                    pid.clone(),
                    DiskUsageSnapshot {
                        profile_id: pid.clone(),
                        size_bytes: 0,
                        calculated_at: None,
                        scan_status: DiskSizeStatus::Pending,
                        storage_identity: self.shared.instance_identity.clone(),
                        revision: 0,
                        last_error: None,
                    },
                );
            }
        }
        if hits > 0 {
            self.shared.cache_hits.fetch_add(hits, Ordering::Relaxed);
        }
        out
    }

    /// 批量安排所有 `Pending` / `Stale` / 冷却期满的 `Error` 环境的后台体积扫描（有效期内 Ready 环境不重复扫描；单次过滤已排队/在途任务避免重复抢锁）
    pub fn schedule_missing_or_stale(
        &self,
        high_priority_ids: &[String],
        normal_priority_ids: &[String],
    ) -> usize {
        if self.shared.shutdown_fast.load(Ordering::SeqCst) {
            return 0;
        }
        // 单次获取 scheduler 锁快速剔除已排队或在途任务，高负载列表刷新时零冗余逐条抢锁
        let (pending_high, pending_normal): (Vec<&String>, Vec<&String>) = {
            let Ok(sched) = self.shared.scheduler.lock() else {
                return 0;
            };
            if sched.shutdown {
                return 0;
            }
            let h = high_priority_ids
                .iter()
                .filter(|id| !sched.queued.contains_key(*id) && !sched.active.contains_key(*id))
                .collect();
            let n = normal_priority_ids
                .iter()
                .filter(|id| !sched.queued.contains_key(*id) && !sched.active.contains_key(*id))
                .collect();
            (h, n)
        };
        if pending_high.is_empty() && pending_normal.is_empty() {
            return 0;
        }
        let mut scheduled = 0usize;
        for id in pending_high {
            if self.enqueue_if_needed(id, true, false) {
                scheduled += 1;
            }
        }
        for id in pending_normal {
            if self.enqueue_if_needed(id, false, false) {
                scheduled += 1;
            }
        }
        if scheduled > 0 {
            self.shared.work_cv.notify_all();
        }
        scheduled
    }

    /// 显式重新统计指定环境列表的磁盘体积（如点击“重新统计体积”按钮）
    pub fn request_rescan(&self, profile_ids: &[String], high_priority: bool) -> usize {
        if self.shared.shutdown_fast.load(Ordering::SeqCst) {
            return 0;
        }
        let mut scheduled = 0usize;
        for id in profile_ids {
            if self.enqueue_if_needed(id, high_priority, true) {
                scheduled += 1;
            }
        }
        if scheduled > 0 {
            self.shared.work_cv.notify_all();
        }
        scheduled
    }

    /// 针对单个受影响环境使缓存失效并安排后台重算（新建、恢复、清缓存、恢复备份、切换/删快照、关闭浏览器）
    pub fn invalidate_and_rescan(&self, profile_id: &str, high_priority: bool) {
        if self.shared.shutdown_fast.load(Ordering::SeqCst) || !is_safe_profile_id(profile_id) {
            return;
        }
        // 统一锁序：scheduler -> cache -> removed_revisions（允许恢复或重建后的环境重新入队）
        if let Ok(mut removed) = self.shared.removed_revisions.lock() {
            removed.remove(profile_id);
        }
        if self.enqueue_if_needed(profile_id, high_priority, true) {
            self.shared.work_cv.notify_one();
        }
    }

    /// 在对环境目录执行替换/清缓存等变更前，取消该环境排队任务并有界等待在途扫描释放 Windows 目录句柄
    pub fn quiesce_for_mutation(&self, profile_id: &str, wait_timeout: Duration) {
        let cancel_rev = self.shared.revision_seq.fetch_add(1, Ordering::SeqCst) + 1;
        let Ok(mut sched) = self.shared.scheduler.lock() else {
            return;
        };
        if let Ok(mut cache) = self.shared.cache.lock() {
            if let Some(entry) = cache.get_mut(profile_id) {
                entry.revision = cancel_rev;
                if entry.calculated_at.is_some() {
                    entry.scan_status = DiskSizeStatus::Stale;
                }
            }
        }
        sched.high_queue.retain(|t| t.profile_id != profile_id);
        sched.normal_queue.retain(|t| t.profile_id != profile_id);
        sched.queued.remove(profile_id);
        sched.pending_rescan.remove(profile_id);

        // 等待正在扫描该目录的 worker 检测到 revision 变化并退出（释放目录 read_dir 句柄）
        let deadline = Instant::now() + wait_timeout;
        while sched.active.contains_key(profile_id) {
            let Some(remain) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            let Ok((guard, wait_res)) = self.shared.idle_cv.wait_timeout(sched, remain) else {
                return;
            };
            sched = guard;
            if wait_res.timed_out() {
                break;
            }
        }
    }

    /// 环境删除前/后：取消所有排队与在途扫描任务、有界等待句柄释放，并永久移除缓存防止旧结果回写
    pub fn cancel_and_remove(&self, profile_id: &str, wait_timeout: Duration) {
        let cancel_rev = self.shared.revision_seq.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let Ok(mut sched) = self.shared.scheduler.lock() else {
                return;
            };
            if let Ok(mut cache) = self.shared.cache.lock() {
                cache.remove(profile_id);
            }
            if let Ok(mut removed) = self.shared.removed_revisions.lock() {
                removed.insert(profile_id.to_string(), cancel_rev);
            }
            sched.high_queue.retain(|t| t.profile_id != profile_id);
            sched.normal_queue.retain(|t| t.profile_id != profile_id);
            sched.queued.remove(profile_id);
            sched.pending_rescan.remove(profile_id);

            // 不擦除 sched.active（由实际退出扫描的 worker 校验 task_rev 后清理），仅等待其安全离开该目录
            let deadline = Instant::now() + wait_timeout;
            while sched.active.contains_key(profile_id) {
                let Some(remain) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let Ok((guard, wait_res)) = self.shared.idle_cv.wait_timeout(sched, remain) else {
                    return;
                };
                sched = guard;
                if wait_res.timed_out() {
                    break;
                }
            }
        }
        persist_cache_now(&self.shared);
    }

    /// 获取统计指标（供基准与自动化测试验证）
    pub fn metrics(&self) -> DiskUsageMetrics {
        DiskUsageMetrics {
            total_scans_executed: self.shared.scans_executed.load(Ordering::Relaxed),
            cache_hits: self.shared.cache_hits.load(Ordering::Relaxed),
            cancelled_scans: self.shared.cancelled_scans.load(Ordering::Relaxed),
        }
    }

    /// 优雅停止全部后台扫描线程并刷盘持久化缓存：
    /// - 严格在 `scheduler` 锁内同步 shutdown 标志，杜绝 Condvar Lost Wakeup；
    /// - 始终通过 `workers` 锁等待全部工作线程退出完毕（并发调用 `shutdown()` 亦保证返回时线程已完全结束），仅首次刷盘落盘。
    pub fn shutdown(&self) {
        self.clear_event_sink();
        let was_shutdown = self.shared.shutdown_fast.swap(true, Ordering::SeqCst);
        {
            if let Ok(mut sched) = self.shared.scheduler.lock() {
                sched.shutdown = true;
                sched.high_queue.clear();
                sched.normal_queue.clear();
                sched.queued.clear();
                sched.pending_rescan.clear();
                self.shared.work_cv.notify_all();
                self.shared.idle_cv.notify_all();
            }
        }
        if let Ok(mut guard) = self.workers.lock() {
            let cur_id = thread::current().id();
            for handle in guard.drain(..) {
                if handle.thread().id() != cur_id {
                    let _ = handle.join();
                }
            }
        }
        if !was_shutdown {
            persist_cache_now(&self.shared);
        }
    }

    /// 严格按统一锁序 `scheduler -> cache` 协调入队与版本更新，彻底消除锁分离导致吞任务的竞态
    fn enqueue_if_needed(&self, profile_id: &str, high_priority: bool, force: bool) -> bool {
        if !is_safe_profile_id(profile_id) {
            return false;
        }
        let ttl = self
            .shared
            .ttl
            .read()
            .map(|g| *g)
            .unwrap_or(DEFAULT_DISK_USAGE_TTL);

        let Ok(mut sched) = self.shared.scheduler.lock() else {
            return false;
        };
        if sched.shutdown {
            return false;
        }

        // 若已在排队中：
        // - 非强制调度直接返回（绝不覆写 cache.revision 导致误杀队内任务！）
        // - 强制调度则原地同步升级队内任务 revision（必要时提权至高优队列）
        if sched.queued.contains_key(profile_id) {
            if !force {
                return false;
            }
            let new_rev = self.shared.revision_seq.fetch_add(1, Ordering::SeqCst) + 1;
            if let Ok(mut cache) = self.shared.cache.lock() {
                if let Some(entry) = cache.get_mut(profile_id) {
                    entry.revision = new_rev;
                    entry.scan_status = if entry.calculated_at.is_some() {
                        DiskSizeStatus::Stale
                    } else {
                        DiskSizeStatus::Pending
                    };
                    entry.last_error = None;
                }
            }
            sched.queued.insert(profile_id.to_string(), new_rev);
            if high_priority {
                sched.normal_queue.retain(|t| t.profile_id != profile_id);
                if let Some(t) = sched
                    .high_queue
                    .iter_mut()
                    .find(|t| t.profile_id == profile_id)
                {
                    t.revision = new_rev;
                } else {
                    sched.high_queue.push_back(ScanTask {
                        profile_id: profile_id.to_string(),
                        revision: new_rev,
                    });
                }
            } else {
                let s = &mut *sched;
                if let Some(t) = s
                    .high_queue
                    .iter_mut()
                    .find(|t| t.profile_id == profile_id)
                    .or_else(|| {
                        s.normal_queue
                            .iter_mut()
                            .find(|t| t.profile_id == profile_id)
                    })
                {
                    t.revision = new_rev;
                }
            }
            return false;
        }

        // 若正在被工作线程扫描中：
        // - 非强制调度直接返回
        // - 强制调度递增 revision（促使旧扫描提前中止）并登记 pending_rescan 由退出后的 worker 接力重扫
        if sched.active.contains_key(profile_id) {
            if force {
                let new_rev = self.shared.revision_seq.fetch_add(1, Ordering::SeqCst) + 1;
                if let Ok(mut cache) = self.shared.cache.lock() {
                    let entry = cache
                        .entry(profile_id.to_string())
                        .or_insert_with(|| DiskUsageEntry {
                            profile_id: profile_id.to_string(),
                            size_bytes: 0,
                            calculated_at: None,
                            calculated_instant: None,
                            scan_status: DiskSizeStatus::Pending,
                            storage_identity: self.shared.storage_identity.clone(),
                            revision: new_rev,
                            last_error: None,
                        });
                    entry.revision = new_rev;
                    entry.scan_status = if entry.calculated_at.is_some() {
                        DiskSizeStatus::Stale
                    } else {
                        DiskSizeStatus::Pending
                    };
                    entry.last_error = None;
                }
                let prev = sched
                    .pending_rescan
                    .get(profile_id)
                    .copied()
                    .unwrap_or(false);
                sched
                    .pending_rescan
                    .insert(profile_id.to_string(), prev || high_priority);
            }
            return false;
        }

        // 未排队且未运行：先做队列容量满载前置拦截，避免无法入队时提前污染缓存 revision/status
        let total_queued = sched.high_queue.len() + sched.normal_queue.len();
        if total_queued >= MAX_QUEUE_LEN && (!high_priority || sched.normal_queue.is_empty()) {
            return false;
        }

        // 检查缓存状态决定是否入队
        let new_rev = {
            let Ok(mut cache) = self.shared.cache.lock() else {
                return false;
            };
            let needs_scan = match cache.get(profile_id) {
                None => true,
                Some(entry) => {
                    if force {
                        true
                    } else {
                        match entry.scan_status {
                            DiskSizeStatus::Pending | DiskSizeStatus::Stale => true,
                            DiskSizeStatus::Ready => entry
                                .calculated_instant
                                .is_none_or(|ts| ts.elapsed() >= ttl),
                            DiskSizeStatus::Scanning => false,
                            DiskSizeStatus::Error => entry
                                .calculated_instant
                                .is_none_or(|ts| ts.elapsed() >= ERROR_RETRY_COOLDOWN),
                        }
                    }
                }
            };
            if !needs_scan {
                return false;
            }
            let rev = self.shared.revision_seq.fetch_add(1, Ordering::SeqCst) + 1;
            let entry = cache
                .entry(profile_id.to_string())
                .or_insert_with(|| DiskUsageEntry {
                    profile_id: profile_id.to_string(),
                    size_bytes: 0,
                    calculated_at: None,
                    calculated_instant: None,
                    scan_status: DiskSizeStatus::Pending,
                    storage_identity: self.shared.storage_identity.clone(),
                    revision: rev,
                    last_error: None,
                });
            entry.revision = rev;
            entry.scan_status = if entry.calculated_at.is_some() {
                DiskSizeStatus::Stale
            } else {
                DiskSizeStatus::Pending
            };
            entry.last_error = None;
            rev
        };

        if total_queued >= MAX_QUEUE_LEN && high_priority {
            if let Some(dropped) = sched.normal_queue.pop_back() {
                sched.queued.remove(&dropped.profile_id);
            }
        }
        sched.queued.insert(profile_id.to_string(), new_rev);
        let task = ScanTask {
            profile_id: profile_id.to_string(),
            revision: new_rev,
        };
        if high_priority {
            sched.high_queue.push_back(task);
        } else {
            sched.normal_queue.push_back(task);
        }
        true
    }
}

impl Drop for DiskUsageService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn worker_loop(shared: Arc<DiskUsageShared>) {
    loop {
        let task = {
            let Ok(mut sched) = shared.scheduler.lock() else {
                return;
            };
            loop {
                if sched.shutdown {
                    return;
                }
                if let Some(t) = sched.high_queue.pop_front() {
                    sched.queued.remove(&t.profile_id);
                    sched.active.insert(t.profile_id.clone(), t.revision);
                    break t;
                }
                if let Some(t) = sched.normal_queue.pop_front() {
                    sched.queued.remove(&t.profile_id);
                    sched.active.insert(t.profile_id.clone(), t.revision);
                    break t;
                }
                let Ok(guard) = shared.work_cv.wait(sched) else {
                    return;
                };
                sched = guard;
            }
        };

        // 若任务尚未开始已被取消或被更新版本替代，直接跳过
        if is_task_obsolete(&shared, &task.profile_id, task.revision) {
            shared.cancelled_scans.fetch_add(1, Ordering::Relaxed);
            finish_active_task(&shared, &task.profile_id, task.revision);
            continue;
        }

        // 标记为 Scanning 并通知前端
        let scanning_event = mark_entry_scanning(&shared, &task.profile_id, task.revision);
        if let Some(ev) = scanning_event {
            emit_size_event(&shared, ev);
        }

        // 隐藏到托盘低优先级模式下，每次扫描前轻微让出 I/O 带宽
        if shared.low_priority_mode.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(120));
            if is_task_obsolete(&shared, &task.profile_id, task.revision) {
                shared.cancelled_scans.fetch_add(1, Ordering::Relaxed);
                finish_active_task(&shared, &task.profile_id, task.revision);
                continue;
            }
        }

        // 执行受保护的目录体积统计（不持有任何缓存锁或调度锁）
        let scan_outcome = execute_safe_profile_scan(&shared, &task.profile_id, task.revision);
        shared.scans_executed.fetch_add(1, Ordering::Relaxed);

        // 回写前再次严格校验：未关闭、未被删除、storage_identity 与 revision 完全一致
        let mut need_persist = false;
        let final_event = match scan_outcome {
            ScanOutcome::Cancelled => {
                shared.cancelled_scans.fetch_add(1, Ordering::Relaxed);
                None
            }
            ScanOutcome::Ready(bytes) => {
                let now_str = chrono::Utc::now().to_rfc3339();
                let ev = commit_scan_ready(&shared, &task.profile_id, task.revision, bytes, now_str);
                if ev.is_some() {
                    need_persist = true;
                }
                ev
            }
            ScanOutcome::Error(err_msg) => {
                commit_scan_error(&shared, &task.profile_id, task.revision, err_msg)
            }
        };

        if let Some(ev) = final_event {
            emit_size_event(&shared, ev);
        }

        // 节流持久化（每 5 秒最多落盘一次，或队列即将为空时落盘）
        if need_persist {
            let should_flush = {
                let queue_empty = shared
                    .scheduler
                    .lock()
                    .map(|s| s.high_queue.is_empty() && s.normal_queue.is_empty())
                    .unwrap_or(true);
                if queue_empty {
                    true
                } else if let Ok(mut last) = shared.last_persist.lock() {
                    if last.elapsed() >= Duration::from_secs(5) {
                        *last = Instant::now();
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            };
            if should_flush {
                persist_cache_now(&shared);
            }
        }

        finish_active_task(&shared, &task.profile_id, task.revision);
    }
}

enum ScanOutcome {
    Ready(u64),
    Error(String),
    Cancelled,
}

/// 严格按 `task_rev` 归还 active 槽位并唤醒等待句柄释放的线程，若存在 `pending_rescan` 则重新入队
fn finish_active_task(shared: &DiskUsageShared, profile_id: &str, task_rev: u64) {
    let Ok(mut sched) = shared.scheduler.lock() else {
        return;
    };
    if sched.active.get(profile_id).copied() == Some(task_rev) {
        sched.active.remove(profile_id);
        shared.idle_cv.notify_all();
    }
    if sched.shutdown
        || sched.queued.contains_key(profile_id)
        || sched.active.contains_key(profile_id)
    {
        return;
    }
    if let Some(high_priority) = sched.pending_rescan.remove(profile_id) {
        // 统一锁序：scheduler -> cache -> removed_revisions
        let latest_rev = shared
            .cache
            .lock()
            .ok()
            .and_then(|c| c.get(profile_id).map(|e| e.revision));
        if let Some(rev) = latest_rev {
            let not_removed = shared
                .removed_revisions
                .lock()
                .ok()
                .and_then(|r| r.get(profile_id).copied())
                .is_none_or(|rem_rev| rem_rev < rev);
            if not_removed {
                sched.queued.insert(profile_id.to_string(), rev);
                let task = ScanTask {
                    profile_id: profile_id.to_string(),
                    revision: rev,
                };
                if high_priority {
                    sched.high_queue.push_back(task);
                } else {
                    sched.normal_queue.push_back(task);
                }
                shared.work_cv.notify_one();
            }
        }
    }
}

/// 仅按 `cache -> removed_revisions` 锁序核验任务是否过时
fn is_task_obsolete(shared: &DiskUsageShared, profile_id: &str, task_rev: u64) -> bool {
    if shared.shutdown_fast.load(Ordering::SeqCst) {
        return true;
    }
    if let Ok(cache) = shared.cache.lock() {
        if let Some(entry) = cache.get(profile_id) {
            if entry.revision > task_rev || entry.storage_identity != shared.storage_identity {
                return true;
            }
        }
    }
    if let Ok(removed) = shared.removed_revisions.lock() {
        if let Some(&removed_rev) = removed.get(profile_id) {
            if removed_rev >= task_rev {
                return true;
            }
        }
    }
    false
}

fn mark_entry_scanning(
    shared: &DiskUsageShared,
    profile_id: &str,
    task_rev: u64,
) -> Option<ProfileSizeUpdatedEvent> {
    let mut cache = shared.cache.lock().ok()?;
    let entry = cache.get_mut(profile_id)?;
    if entry.revision != task_rev || entry.storage_identity != shared.storage_identity {
        return None;
    }
    entry.scan_status = DiskSizeStatus::Scanning;
    Some(ProfileSizeUpdatedEvent {
        profile_id: entry.profile_id.clone(),
        size_bytes: entry.size_bytes,
        scan_status: DiskSizeStatus::Scanning,
        revision: entry.revision,
        storage_identity: shared.instance_identity.clone(),
        calculated_at: entry.calculated_at.clone(),
        last_error: None,
    })
}

fn commit_scan_ready(
    shared: &DiskUsageShared,
    profile_id: &str,
    task_rev: u64,
    bytes: u64,
    now_str: String,
) -> Option<ProfileSizeUpdatedEvent> {
    if shared.shutdown_fast.load(Ordering::SeqCst) {
        return None;
    }
    // 统一锁序：cache -> removed_revisions 原子校验并写入
    let mut cache = shared.cache.lock().ok()?;
    if let Ok(removed) = shared.removed_revisions.lock() {
        if removed
            .get(profile_id)
            .is_some_and(|&rem_rev| rem_rev >= task_rev)
        {
            return None;
        }
    }
    let entry = cache.get_mut(profile_id)?;
    if entry.revision != task_rev || entry.storage_identity != shared.storage_identity {
        return None;
    }
    entry.size_bytes = bytes;
    entry.calculated_at = Some(now_str.clone());
    entry.calculated_instant = Some(Instant::now());
    entry.scan_status = DiskSizeStatus::Ready;
    entry.last_error = None;
    Some(ProfileSizeUpdatedEvent {
        profile_id: entry.profile_id.clone(),
        size_bytes: bytes,
        scan_status: DiskSizeStatus::Ready,
        revision: entry.revision,
        storage_identity: shared.instance_identity.clone(),
        calculated_at: Some(now_str),
        last_error: None,
    })
}

fn commit_scan_error(
    shared: &DiskUsageShared,
    profile_id: &str,
    task_rev: u64,
    err_msg: String,
) -> Option<ProfileSizeUpdatedEvent> {
    if shared.shutdown_fast.load(Ordering::SeqCst) {
        return None;
    }
    let mut cache = shared.cache.lock().ok()?;
    if let Ok(removed) = shared.removed_revisions.lock() {
        if removed
            .get(profile_id)
            .is_some_and(|&rem_rev| rem_rev >= task_rev)
        {
            return None;
        }
    }
    let entry = cache.get_mut(profile_id)?;
    if entry.revision != task_rev || entry.storage_identity != shared.storage_identity {
        return None;
    }
    // 磁盘离线或扫描异常时保留上一次有效的 size_bytes 与 calculated_at，仅标记异常状态
    entry.scan_status = DiskSizeStatus::Error;
    entry.calculated_instant = Some(Instant::now());
    entry.last_error = Some(err_msg.clone());
    Some(ProfileSizeUpdatedEvent {
        profile_id: entry.profile_id.clone(),
        size_bytes: entry.size_bytes,
        scan_status: DiskSizeStatus::Error,
        revision: entry.revision,
        storage_identity: shared.instance_identity.clone(),
        calculated_at: entry.calculated_at.clone(),
        last_error: Some(err_msg),
    })
}

fn emit_size_event(shared: &DiskUsageShared, event: ProfileSizeUpdatedEvent) {
    if shared.shutdown_fast.load(Ordering::SeqCst) {
        return;
    }
    let sink_opt = shared.event_sink.read().ok().and_then(|g| g.clone());
    if let Some(sink) = sink_opt {
        sink(event);
    }
}

/// 严格校验 `profile_id` 仅为单个安全路径段（拒绝 `..`、`.`、路径分隔符与盘符冒号）
fn is_safe_profile_id(profile_id: &str) -> bool {
    if profile_id.is_empty()
        || profile_id.contains(['\\', '/', ':', '\0'])
        || profile_id == "."
        || profile_id == ".."
    {
        return false;
    }
    let mut comps = Path::new(profile_id).components();
    matches!(comps.next(), Some(Component::Normal(_))) && comps.next().is_none()
}

/// 安全扫描单个受管环境目录体积：
/// 1. 严格校验 `profile_id` 不可包含路径穿越；
/// 2. 扫描前、遇错时及扫描完成前均核验存储根在线，杜绝拔盘中途误将历史缓存覆盖为 0 或残缺值；
/// 3. 递归出栈前后均校验 `symlink_metadata` 跳过 Windows 重解析点/Junction/符号链接；
/// 4. 扫描过程中周期性检查取消/退出标志，随时可中断，绝不修改或删除任何文件。
fn execute_safe_profile_scan(
    shared: &DiskUsageShared,
    profile_id: &str,
    task_rev: u64,
) -> ScanOutcome {
    if is_task_obsolete(shared, profile_id, task_rev) {
        return ScanOutcome::Cancelled;
    }
    if !is_safe_profile_id(profile_id) {
        return ScanOutcome::Error("环境标识包含非法路径字符，已拒绝扫描。".to_string());
    }
    if let Err(e) = shared.storage.verify_online() {
        return ScanOutcome::Error(format!("存储根目录离线或卷身份异常：{}", e.message));
    }

    let profile_dir = shared.storage.profile_dir(profile_id);
    if profile_dir
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return ScanOutcome::Error("目标路径包含相对跳转组件，已拒绝扫描。".to_string());
    }
    if let Err(e) = check_no_reparse_points_in_ancestors(&profile_dir) {
        return ScanOutcome::Error(e.message);
    }

    // 校验目标目录确实在受管 `profiles\` 根目录下，杜绝跨盘或越界扫描
    let target_norm = canonical_path_for_compare(&profile_dir);
    let expected_prefix = format!("{}\\", shared.profiles_root_norm);
    if !target_norm.starts_with(&expected_prefix) {
        return ScanOutcome::Error("目录路径超出受管环境根目录，已拒绝扫描。".to_string());
    }

    let ext_root = to_extended_path(&profile_dir);
    let meta = match fs::symlink_metadata(&ext_root) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // 二次核验卷是否仍在线，防止拔盘掉线被误判为目录不存在而覆写为 Ready(0)
            if let Err(off) = shared.storage.verify_online() {
                return ScanOutcome::Error(format!("存储根目录离线或卷身份异常：{}", off.message));
            }
            return ScanOutcome::Ready(0);
        }
        Err(e) => {
            return ScanOutcome::Error(format!("无法读取环境目录元数据：{e}"));
        }
    };
    if (meta.file_attributes() & 0x400) != 0 || meta.file_type().is_symlink() || !meta.is_dir() {
        return ScanOutcome::Error("目标环境路径包含非法重解析点或不是有效目录。".to_string());
    }

    let mut total = 0u64;
    let mut visited_entries = 0u64;
    let mut stack: Vec<(PathBuf, usize)> = vec![(profile_dir, 0)];

    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DIR_DEPTH {
            continue;
        }
        if is_task_obsolete(shared, profile_id, task_rev) {
            return ScanOutcome::Cancelled;
        }
        let ext_dir = to_extended_path(&dir);
        // 出栈二次校验非重解析点，消除入栈到读取之间的 Junction 替换 TOCTOU 窗口
        let cur_meta = match fs::symlink_metadata(&ext_dir) {
            Ok(m) => m,
            Err(e) => {
                if let Err(off) = shared.storage.verify_online() {
                    return ScanOutcome::Error(format!(
                        "扫描中途存储目录离线：{}",
                        off.message
                    ));
                }
                if depth == 0 {
                    return ScanOutcome::Error(format!("读取环境根目录属性失败：{e}"));
                }
                continue;
            }
        };
        if (cur_meta.file_attributes() & 0x400) != 0
            || cur_meta.file_type().is_symlink()
            || !cur_meta.is_dir()
        {
            continue;
        }

        let entries = match fs::read_dir(&ext_dir) {
            Ok(rd) => rd,
            Err(e) => {
                if let Err(off) = shared.storage.verify_online() {
                    return ScanOutcome::Error(format!(
                        "扫描中途存储目录离线：{}",
                        off.message
                    ));
                }
                if depth == 0 {
                    return ScanOutcome::Error(format!("遍历环境根目录失败：{e}"));
                }
                continue;
            }
        };

        for entry_res in entries {
            visited_entries += 1;
            if visited_entries.is_multiple_of(64)
                && is_task_obsolete(shared, profile_id, task_rev)
            {
                return ScanOutcome::Cancelled;
            }
            let entry = match entry_res {
                Ok(e) => e,
                Err(_) => {
                    if let Err(off) = shared.storage.verify_online() {
                        return ScanOutcome::Error(format!(
                            "扫描中途存储目录离线：{}",
                            off.message
                        ));
                    }
                    continue;
                }
            };
            let p = entry.path();
            match fs::symlink_metadata(&p) {
                Ok(m) => {
                    // 严格跳过 Windows 符号链接与 Directory Junction（FILE_ATTRIBUTE_REPARSE_POINT = 0x400）
                    if (m.file_attributes() & 0x400) != 0 || m.file_type().is_symlink() {
                        continue;
                    }
                    if m.is_file() {
                        total = total.saturating_add(m.len());
                    } else if m.is_dir() {
                        stack.push((p, depth + 1));
                    }
                }
                Err(_) => {
                    if let Err(off) = shared.storage.verify_online() {
                        return ScanOutcome::Error(format!(
                            "扫描中途存储目录离线：{}",
                            off.message
                        ));
                    }
                }
            }
        }
    }

    if is_task_obsolete(shared, profile_id, task_rev) {
        return ScanOutcome::Cancelled;
    }
    // 扫描结束回写前最终复核卷仍在线，避免中途掉线残留残缺统计结果覆写有效缓存
    if let Err(off) = shared.storage.verify_online() {
        return ScanOutcome::Error(format!("扫描完成校验时存储目录已离线：{}", off.message));
    }
    ScanOutcome::Ready(total)
}

fn build_storage_identity(storage: &VerifiedStorage) -> String {
    format!(
        "{}|{}|{}|{}",
        storage.locator.installation_id,
        storage.locator.volume_guid,
        storage.locator.volume_serial,
        canonical_path_for_compare(&storage.data_root)
    )
}

fn load_persisted_cache(
    app_data_dir: &Path,
    expected_identity: &str,
    ttl: Duration,
) -> HashMap<String, DiskUsageEntry> {
    let mut out = HashMap::new();
    let path = app_data_dir.join(PERSISTED_CACHE_FILE);
    let Ok(raw) = fs::read_to_string(&path) else {
        return out;
    };
    let Ok(parsed) = serde_json::from_str::<PersistedDiskUsageFile>(&raw) else {
        return out;
    };
    // 严格核对 storage_identity，存储目录切换后旧目录缓存绝不污染新目录
    if parsed.storage_identity != expected_identity {
        return out;
    }
    let now_utc = chrono::Utc::now();
    let now_inst = Instant::now();
    for (profile_id, rec) in parsed.entries {
        if !is_safe_profile_id(&profile_id) {
            continue;
        }
        let (status, calc_inst) = match chrono::DateTime::parse_from_rfc3339(&rec.calculated_at) {
            Ok(dt) => {
                let age_secs = (now_utc - dt.with_timezone(&chrono::Utc)).num_seconds();
                if age_secs >= 0 && (age_secs as u64) < ttl.as_secs() {
                    let elapsed = Duration::from_secs(age_secs as u64);
                    (DiskSizeStatus::Ready, now_inst.checked_sub(elapsed))
                } else {
                    (DiskSizeStatus::Stale, None)
                }
            }
            Err(_) => (DiskSizeStatus::Stale, None),
        };
        out.insert(
            profile_id.clone(),
            DiskUsageEntry {
                profile_id,
                size_bytes: rec.size_bytes,
                calculated_at: Some(rec.calculated_at),
                calculated_instant: calc_inst,
                scan_status: status,
                storage_identity: expected_identity.to_string(),
                revision: 1,
                last_error: None,
            },
        );
    }
    out
}

fn persist_cache_now(shared: &DiskUsageShared) {
    let entries: HashMap<String, PersistedDiskUsageEntry> = {
        let Ok(cache) = shared.cache.lock() else {
            return;
        };
        cache
            .iter()
            .filter_map(|(k, v)| {
                if v.storage_identity == shared.storage_identity && is_safe_profile_id(k) {
                    v.calculated_at.as_ref().map(|ts| {
                        (
                            k.clone(),
                            PersistedDiskUsageEntry {
                                size_bytes: v.size_bytes,
                                calculated_at: ts.clone(),
                            },
                        )
                    })
                } else {
                    None
                }
            })
            .collect()
    };

    let payload = PersistedDiskUsageFile {
        schema_version: 1,
        storage_identity: shared.storage_identity.clone(),
        entries,
    };
    let Ok(json_str) = serde_json::to_string(&payload) else {
        return;
    };
    let dest = shared.storage.app_data_dir.join(PERSISTED_CACHE_FILE);
    let tmp = shared
        .storage
        .app_data_dir
        .join(format!("{PERSISTED_CACHE_FILE}.{}.tmp", uuid::Uuid::new_v4()));
    if fs::write(&tmp, json_str).is_ok() {
        let _ = fs::rename(&tmp, &dest).or_else(|_| {
            let _ = fs::remove_file(&dest);
            fs::rename(&tmp, &dest)
        });
    }
    let _ = fs::remove_file(&tmp);
}
