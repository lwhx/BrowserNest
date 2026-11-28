//! AI 任务独占租约管理器（持久化至 SQLite，保护单开运行资源与账号稳定映射）。
//!
//! 设计要点：
//! 1. 单开模式下全局同一时刻至多存在一个有效租约，既保护目标环境也保护唯一单开运行席位；
//! 2. `lease_id` 仅在 `acquire` 时返回给持有者；`status` 与错误详情统一返回脱敏 `LeasePublicInfo`；
//! 3. 租约持久化到数据库 `settings`（带绝对 UTC 过期时间），核心重启后在有效期内依然生效、超期自动清理；
//! 4. 支持绑定当前运行代次 `generation_id`，确保租约与实际浏览器会话一致。

use crate::db::Database;
use crate::error::{CoreError, CoreResult};
use browsernest_protocol::{ErrorCode, LeaseInfo, LeasePublicInfo};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Mutex;
use uuid::Uuid;

/// 租约持久化在 `settings` 表中的键名
const LEASE_SETTING_KEY: &str = "active_task_lease_v1";

/// AI 任务租约默认与最大时长（秒）
pub const DEFAULT_LEASE_TTL_SECS: u64 = 120;
pub const MAX_LEASE_TTL_SECS: u64 = 600;

/// 持久化的活动任务租约实体
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PersistedLease {
    pub lease_id: String,
    pub profile_id: String,
    pub profile_name: String,
    pub owner: String,
    pub generation_id: Option<String>,
    /// UTC Unix 毫秒时间戳（避免核心重启后单调时钟失效）
    pub expires_at_ms: i64,
    pub expires_at_rfc3339: String,
}

impl PersistedLease {
    fn now_ms() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    pub fn is_expired(&self) -> bool {
        Self::now_ms() >= self.expires_at_ms
    }

    pub fn remaining_secs(&self) -> u64 {
        let diff_ms = self.expires_at_ms.saturating_sub(Self::now_ms());
        if diff_ms <= 0 {
            0
        } else {
            (diff_ms as u64).div_ceil(1000)
        }
    }

    /// 返回给租约申请持有者的完整凭证（含 `lease_id`）
    pub fn to_holder_info(&self) -> LeaseInfo {
        LeaseInfo {
            ok: true,
            lease_id: self.lease_id.clone(),
            profile_id: self.profile_id.clone(),
            profile_name: self.profile_name.clone(),
            owner: self.owner.clone(),
            generation_id: self.generation_id.clone(),
            expires_at: self.expires_at_rfc3339.clone(),
            remaining_secs: self.remaining_secs(),
        }
    }

    /// 对外脱敏视图（不含 `lease_id`，防止其他本地任务窃取凭证释放或抢占）
    pub fn to_public_info(&self) -> LeasePublicInfo {
        LeasePublicInfo {
            profile_id: self.profile_id.clone(),
            profile_name: self.profile_name.clone(),
            owner: self.owner.clone(),
            generation_id: self.generation_id.clone(),
            expires_at: self.expires_at_rfc3339.clone(),
            remaining_secs: self.remaining_secs(),
        }
    }
}

/// 线程安全、支持 SQLite 持久化的 AI 任务租约管理器
pub struct TaskLeaseManager {
    inner: Mutex<Option<PersistedLease>>,
}

impl TaskLeaseManager {
    /// 启动时从数据库加载未过期的活动租约（已过期则自动清理）
    pub fn load_from_db(db: &Database) -> CoreResult<Self> {
        let loaded = match db.get_setting(LEASE_SETTING_KEY)? {
            Some(raw) if !raw.trim().is_empty() => {
                match serde_json::from_str::<PersistedLease>(&raw) {
                    Ok(lease) if !lease.is_expired() => Some(lease),
                    _ => {
                        let _ = db.set_setting(LEASE_SETTING_KEY, "");
                        None
                    }
                }
            }
            _ => None,
        };
        Ok(Self {
            inner: Mutex::new(loaded),
        })
    }

    fn persist(db: &Database, lease: Option<&PersistedLease>) -> CoreResult<()> {
        match lease {
            Some(l) => {
                let raw = serde_json::to_string(l)?;
                db.set_setting(LEASE_SETTING_KEY, &raw)
            }
            None => db.set_setting(LEASE_SETTING_KEY, ""),
        }
    }

    /// 申请全局唯一任务租约（单开模式下同时锁定目标环境与单开席位）
    pub fn acquire(
        &self,
        db: &Database,
        profile_id: &str,
        profile_name: &str,
        owner: &str,
        generation_id: Option<String>,
        ttl_secs: Option<u64>,
    ) -> CoreResult<LeaseInfo> {
        let owner_clean = owner.trim();
        if owner_clean.is_empty() || owner_clean.len() > 80 {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "owner 不能为空且长度不能超过 80 字符。",
            ));
        }
        let ttl = ttl_secs
            .unwrap_or(DEFAULT_LEASE_TTL_SECS)
            .clamp(5, MAX_LEASE_TTL_SECS);

        let mut guard = self.inner.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "租约状态锁异常。")
        })?;
        if let Some(ref existing) = *guard {
            if !existing.is_expired() {
                let pub_info = existing.to_public_info();
                return Err(CoreError::new(
                    ErrorCode::ProfileBusy,
                    format!(
                        "当前已有任务「{}」持有环境「{}」的独占租约（剩余 {} 秒），请等待其释放或到期。",
                        pub_info.owner, pub_info.profile_name, pub_info.remaining_secs
                    ),
                )
                .with_id(&pub_info.profile_id)
                .with_details(serde_json::to_value(pub_info).unwrap_or_default()));
            }
        }

        let now = chrono::Utc::now();
        let expires_dt = now + chrono::Duration::seconds(ttl as i64);
        let lease = PersistedLease {
            lease_id: Uuid::new_v4().hyphenated().to_string(),
            profile_id: profile_id.to_string(),
            profile_name: profile_name.to_string(),
            owner: owner_clean.to_string(),
            generation_id,
            expires_at_ms: expires_dt.timestamp_millis(),
            expires_at_rfc3339: expires_dt.to_rfc3339(),
        };
        Self::persist(db, Some(&lease))?;
        let holder = lease.to_holder_info();
        *guard = Some(lease);
        Ok(holder)
    }

    /// 续期已有租约（须提供匹配的 `lease_id`）
    pub fn heartbeat(
        &self,
        db: &Database,
        lease_id: &str,
        ttl_secs: Option<u64>,
    ) -> CoreResult<LeaseInfo> {
        let ttl = ttl_secs
            .unwrap_or(DEFAULT_LEASE_TTL_SECS)
            .clamp(5, MAX_LEASE_TTL_SECS);
        let mut guard = self.inner.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "租约状态锁异常。")
        })?;
        let Some(ref mut lease) = *guard else {
            return Err(CoreError::new(ErrorCode::ProfileNotFound, "当前没有活动租约。"));
        };
        if lease.is_expired() {
            *guard = None;
            let _ = Self::persist(db, None);
            return Err(CoreError::new(ErrorCode::ProfileNotFound, "租约已过期。"));
        }
        if lease.lease_id != lease_id.trim() {
            return Err(CoreError::new(
                ErrorCode::ProfileBusy,
                "lease_id 与当前活动租约不匹配。",
            ));
        }
        let expires_dt = chrono::Utc::now() + chrono::Duration::seconds(ttl as i64);
        let mut updated = lease.clone();
        updated.expires_at_ms = expires_dt.timestamp_millis();
        updated.expires_at_rfc3339 = expires_dt.to_rfc3339();
        Self::persist(db, Some(&updated))?;
        *lease = updated.clone();
        Ok(updated.to_holder_info())
    }

    /// 主动释放租约（须提供匹配的 `lease_id`；先持久化成功后更新内存，防内存与磁盘分裂）
    pub fn release(&self, db: &Database, lease_id: &str) -> CoreResult<Value> {
        let mut guard = self.inner.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "租约状态锁异常。")
        })?;
        let Some(ref lease) = *guard else {
            return Ok(json!({ "ok": true, "released": false }));
        };
        if lease.is_expired() {
            *guard = None;
            let _ = Self::persist(db, None);
            return Ok(json!({ "ok": true, "released": false }));
        }
        if lease.lease_id != lease_id.trim() {
            return Err(CoreError::new(
                ErrorCode::ProfileBusy,
                "lease_id 与当前活动租约不匹配，拒绝释放。",
            ));
        }
        Self::persist(db, None)?;
        *guard = None;
        Ok(json!({ "ok": true, "released": true }))
    }

    /// 返回脱敏的当前活动租约信息（不含 `lease_id`）
    pub fn public_status(&self, db: &Database) -> CoreResult<Option<LeasePublicInfo>> {
        let mut guard = self.inner.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "租约状态锁异常。")
        })?;
        if let Some(ref lease) = *guard {
            if lease.is_expired() {
                *guard = None;
                let _ = Self::persist(db, None);
                return Ok(None);
            }
            return Ok(Some(lease.to_public_info()));
        }
        Ok(None)
    }

    /// 保护单开全局运行席位（Bug 01）：
    /// 只要存在未过期租约，任何未持有匹配 `lease_id` 的任务均不得启动其他环境或抢占单开席位；
    /// 即使持有匹配 `lease_id`，也不允许用环境 A 的租约去操作环境 B。
    pub fn ensure_single_slot_access(
        &self,
        db: &Database,
        target_profile_id: &str,
        provided_lease_id: Option<&str>,
    ) -> CoreResult<()> {
        let mut guard = self.inner.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "租约状态锁异常。")
        })?;
        if let Some(ref lease) = *guard {
            if lease.is_expired() {
                *guard = None;
                let _ = Self::persist(db, None);
                return Ok(());
            }
            let holder_matches = provided_lease_id
                .map(str::trim)
                .is_some_and(|id| !id.is_empty() && id == lease.lease_id);
            if !holder_matches || lease.profile_id != target_profile_id {
                let pub_info = lease.to_public_info();
                return Err(CoreError::new(
                    ErrorCode::ProfileBusy,
                    format!(
                        "当前单开资源正被任务「{}」对环境「{}」的独占租约锁定（剩余 {} 秒），禁止其他任务启动、切换或关闭浏览器。",
                        pub_info.owner, pub_info.profile_name, pub_info.remaining_secs
                    ),
                )
                .with_id(&pub_info.profile_id)
                .with_details(serde_json::to_value(pub_info).unwrap_or_default()));
            }
        }
        Ok(())
    }

    /// 保护指定环境的元信息与磁盘操作（改名/改标签/删除/恢复备份/清理快照/解锁等，Bug 10 & 13）
    pub fn ensure_profile_mutable(
        &self,
        db: &Database,
        profile_id: &str,
        provided_lease_id: Option<&str>,
    ) -> CoreResult<()> {
        let mut guard = self.inner.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "租约状态锁异常。")
        })?;
        if let Some(ref lease) = *guard {
            if lease.is_expired() {
                *guard = None;
                let _ = Self::persist(db, None);
                return Ok(());
            }
            if lease.profile_id == profile_id {
                let holder_matches = provided_lease_id
                    .map(str::trim)
                    .is_some_and(|id| !id.is_empty() && id == lease.lease_id);
                if !holder_matches {
                    let pub_info = lease.to_public_info();
                    return Err(CoreError::new(
                        ErrorCode::ProfileBusy,
                        format!(
                            "环境「{}」正处于任务「{}」的独占租约保护中（剩余 {} 秒），禁止修改标签、配置或执行破坏性操作。",
                            pub_info.profile_name, pub_info.owner, pub_info.remaining_secs
                        ),
                    )
                    .with_id(profile_id)
                    .with_details(serde_json::to_value(pub_info).unwrap_or_default()));
                }
            }
        }
        Ok(())
    }

    /// 当被租用的环境启动或复用浏览器时，同步绑定当前运行代次 `generation_id`（Bug 06）
    pub fn bind_generation(
        &self,
        db: &Database,
        profile_id: &str,
        generation_id: &str,
    ) -> CoreResult<()> {
        let mut guard = self.inner.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "租约状态锁异常。")
        })?;
        if let Some(ref mut lease) = *guard {
            if lease.is_expired() {
                *guard = None;
                let _ = Self::persist(db, None);
                return Ok(());
            }
            if lease.profile_id == profile_id {
                // 仅在尚未绑定代次或与原代次一致时绑定，绝不静默覆盖已绑定的不同运行代次；先持久化再改内存
                if lease.generation_id.is_none()
                    || lease.generation_id.as_deref() == Some(generation_id)
                {
                    let mut updated = lease.clone();
                    updated.generation_id = Some(generation_id.to_string());
                    Self::persist(db, Some(&updated))?;
                    *lease = updated;
                }
            }
        }
        Ok(())
    }

    /// 核验已绑定运行代次的租约是否与当前运行中会话代次一致（若浏览器中途被外部关闭重启成新代次则拒绝误操作）
    pub fn verify_generation_if_bound(
        &self,
        profile_id: &str,
        provided_lease_id: Option<&str>,
        actual_generation_id: Option<&str>,
    ) -> CoreResult<()> {
        let guard = self.inner.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "租约状态锁异常。")
        })?;
        if let Some(ref lease) = *guard {
            if !lease.is_expired()
                && lease.profile_id == profile_id
                && provided_lease_id.map(str::trim) == Some(lease.lease_id.as_str())
            {
                if let (Some(bound_gen), Some(actual_gen)) =
                    (lease.generation_id.as_deref(), actual_generation_id)
                {
                    if bound_gen != actual_gen {
                        return Err(CoreError::new(
                            ErrorCode::StateUnknown,
                            "当前浏览器运行代次已发生变化（可能被外部重启），与租约绑定的会话代次不一致，已拒绝操作。",
                        )
                        .with_id(profile_id));
                    }
                }
            }
        }
        Ok(())
    }
}
