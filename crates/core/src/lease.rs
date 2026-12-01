//! AI 任务独占租约管理器。
//!
//! 每个环境 UUID 至多有一个活动租约。租约持久化至 SQLite，核心重启后仍按绝对 UTC
//! 时间判定有效期。公开查询与冲突详情仅返回脱敏信息，凭证用于续期、释放及授权。

use crate::db::Database;
use crate::error::{CoreError, CoreResult};
use crate::validation::validate_uuid;
use browsernest_protocol::{ErrorCode, LeaseInfo, LeasePublicInfo};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::{Mutex, MutexGuard};
use uuid::Uuid;

const LEGACY_LEASE_SETTING_KEY: &str = "active_task_lease_v1";
const LEASES_SETTING_KEY: &str = "active_task_leases_v2";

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

    fn holder_matches(&self, provided_lease_id: Option<&str>) -> bool {
        provided_lease_id.map(str::trim) == Some(self.lease_id.as_str())
    }

    fn conflict(&self, message: String) -> CoreError {
        CoreError::new(ErrorCode::ProfileBusy, message)
            .with_id(&self.profile_id)
            .with_details(serde_json::to_value(self.to_public_info()).unwrap_or_default())
    }
}

type ProfileLeases = BTreeMap<String, PersistedLease>;

/// 线程安全、支持 SQLite 持久化的 AI 任务租约管理器
pub struct TaskLeaseManager {
    inner: Mutex<ProfileLeases>,
}

/// Serializes authorization, generation checks and browser effects against lease changes.
/// The caller acquires the manager operation lock before taking this guard.
pub(crate) struct RuntimeLeaseGuard<'a> {
    manager: &'a TaskLeaseManager,
    db: &'a Database,
    leases: MutexGuard<'a, ProfileLeases>,
}

impl RuntimeLeaseGuard<'_> {
    pub(crate) fn authorize(&self, profile_id: &str, credential: Option<&str>) -> CoreResult<()> {
        TaskLeaseManager::check_profile_access(&self.leases, profile_id, credential)
    }

    pub(crate) fn verify_generation(
        &self, profile_id: &str, credential: Option<&str>, generation: Option<&str>,
    ) -> CoreResult<()> {
        self.authorize(profile_id, credential)?;
        check_generation(self.leases.get(profile_id), credential, profile_id, generation)
    }

    /// Rejects the action when the credential expired before the side effect.
    pub(crate) fn ensure_valid(&self, profile_id: &str, credential: Option<&str>) -> CoreResult<()> {
        let Some(lease) = self.leases.get(profile_id) else {
            return Ok(());
        };
        if lease.holder_matches(credential) && lease.is_expired() {
            return Err(CoreError::new(
                ErrorCode::ProfileBusy,
                "独占租约已在操作生效前到期，已拒绝继续执行，请重新申请租约。",
            )
            .with_id(profile_id));
        }
        Ok(())
    }

    pub(crate) fn bind_generation(&mut self, profile_id: &str, generation: &str) -> CoreResult<()> {
        self.manager.bind_locked(self.db, &mut self.leases, profile_id, generation)
    }
}

fn check_generation(
    lease: Option<&PersistedLease>, credential: Option<&str>, profile_id: &str, actual: Option<&str>,
) -> CoreResult<()> {
    let bound = lease.filter(|lease| lease.holder_matches(credential))
        .and_then(|lease| lease.generation_id.as_deref());
    if bound.is_some_and(|expected| Some(expected) != actual) {
        return Err(CoreError::new(ErrorCode::StateUnknown,
            "当前浏览器运行代次无法核验或已改变，与租约绑定的会话代次不一致。",
        ).with_id(profile_id));
    }
    Ok(())
}

impl TaskLeaseManager {
    pub(crate) fn guard_runtime<'a>(&'a self, db: &'a Database) -> CoreResult<RuntimeLeaseGuard<'a>> {
        Ok(RuntimeLeaseGuard { manager: self, db, leases: self.live_leases(db)? })
    }

    /// 加载活动租约，并在同一个 SQLite 事务中完成旧格式迁移和过期清理。
    pub fn load_from_db(db: &Database) -> CoreResult<Self> {
        let mut conn = db.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let legacy = Self::read_setting(&tx, LEGACY_LEASE_SETTING_KEY)?;
        let current = Self::read_setting(&tx, LEASES_SETTING_KEY)?;
        let legacy_payload = legacy.as_deref().filter(|raw| !raw.trim().is_empty());
        let records: Vec<PersistedLease> = match (current.as_deref(), legacy_payload) {
            (Some(_), Some(_)) => {
                return Err(CoreError::new(
                    ErrorCode::StorageError,
                    "同时发现新旧格式的租约记录，无法安全判定租约状态。",
                ));
            }
            (Some(raw), None) => serde_json::from_str(raw),
            (None, Some(raw)) => serde_json::from_str(raw).map(|lease| vec![lease]),
            (None, None) => Ok(Vec::new()),
        }
        .map_err(|_| CoreError::new(ErrorCode::StorageError, "持久化租约格式无效。"))?;

        let mut leases = ProfileLeases::new();
        let mut lease_ids = HashSet::new();
        for mut lease in records {
            let profile_id = validate_uuid(&lease.profile_id).map_err(|_| {
                CoreError::new(ErrorCode::StorageError, "持久化租约的环境 UUID 无效。")
            })?;
            if lease.lease_id.is_empty()
                || lease.lease_id.trim() != lease.lease_id
                || !lease_ids.insert(lease.lease_id.clone())
                || leases.contains_key(&profile_id)
            {
                return Err(CoreError::new(
                    ErrorCode::StorageError,
                    "持久化租约包含无效凭证或重复记录。",
                ));
            }
            lease.profile_id = profile_id.clone();
            leases.insert(profile_id, lease);
        }

        let original_len = leases.len();
        let now = PersistedLease::now_ms();
        leases.retain(|_, lease| lease.expires_at_ms > now);
        if legacy.is_some() || original_len != leases.len() {
            Self::persist(&tx, &leases)?;
        }
        if legacy.is_some() {
            let removed = tx.execute(
                "DELETE FROM settings WHERE key = ?1",
                [LEGACY_LEASE_SETTING_KEY],
            )?;
            if removed != 1 {
                return Err(CoreError::new(
                    ErrorCode::StorageError,
                    "旧租约记录清理失败。",
                ));
            }
        }
        tx.commit()?;
        Ok(Self {
            inner: Mutex::new(leases),
        })
    }

    fn read_setting(conn: &Connection, key: &str) -> CoreResult<Option<String>> {
        Ok(conn
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| {
                row.get(0)
            })
            .optional()?)
    }

    fn persist(conn: &Connection, leases: &ProfileLeases) -> CoreResult<()> {
        let raw = serde_json::to_string(&leases.values().collect::<Vec<_>>())?;
        let written = conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![LEASES_SETTING_KEY, raw],
        )?;
        if written != 1 {
            return Err(CoreError::new(ErrorCode::StorageError, "租约持久化失败。"));
        }
        Ok(())
    }

    fn lock(&self) -> CoreResult<MutexGuard<'_, ProfileLeases>> {
        self.inner
            .lock()
            .map_err(|_| CoreError::new(ErrorCode::InternalError, "租约状态锁异常。"))
    }

    fn live_leases(&self, db: &Database) -> CoreResult<MutexGuard<'_, ProfileLeases>> {
        let mut leases = self.lock()?;
        let now = PersistedLease::now_ms();
        if leases.values().any(|lease| lease.expires_at_ms <= now) {
            self.update(db, &mut leases, |updated| {
                updated.retain(|_, lease| lease.expires_at_ms > now)
            })?;
        }
        Ok(leases)
    }

    /// 先保存新状态，再更新内存。数据库写入失败时保留原有租约状态。
    fn update(
        &self,
        db: &Database,
        leases: &mut ProfileLeases,
        change: impl FnOnce(&mut ProfileLeases),
    ) -> CoreResult<()> {
        let mut updated = leases.clone();
        change(&mut updated);
        let conn = db.connect()?;
        Self::persist(&conn, &updated)?;
        *leases = updated;
        Ok(())
    }

    fn expiration(ttl_secs: Option<u64>) -> chrono::DateTime<chrono::Utc> {
        let ttl = ttl_secs
            .unwrap_or(DEFAULT_LEASE_TTL_SECS)
            .clamp(5, MAX_LEASE_TTL_SECS);
        chrono::Utc::now() + chrono::Duration::seconds(ttl as i64)
    }

    /// 为指定环境 UUID 申请独占租约。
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
        let profile_id = validate_uuid(profile_id)?;
        let mut leases = self.live_leases(db)?;
        if let Some(existing) = leases.get(&profile_id) {
            return Err(existing.conflict(format!(
                "当前已有任务「{}」持有环境「{}」的独占租约（剩余 {} 秒），请等待其释放或到期。",
                existing.owner,
                existing.profile_name,
                existing.remaining_secs()
            )));
        }

        let expires_at = Self::expiration(ttl_secs);
        let lease = PersistedLease {
            lease_id: Uuid::new_v4().hyphenated().to_string(),
            profile_id: profile_id.clone(),
            profile_name: profile_name.to_string(),
            owner: owner_clean.to_string(),
            generation_id,
            expires_at_ms: expires_at.timestamp_millis(),
            expires_at_rfc3339: expires_at.to_rfc3339(),
        };
        let holder = lease.to_holder_info();
        self.update(db, &mut leases, |updated| {
            updated.insert(profile_id, lease);
        })?;
        Ok(holder)
    }

    /// 按持有者凭证续期相应环境的租约。
    pub fn heartbeat(
        &self,
        db: &Database,
        lease_id: &str,
        ttl_secs: Option<u64>,
    ) -> CoreResult<LeaseInfo> {
        let mut leases = self.live_leases(db)?;
        let Some(lease) = leases
            .values()
            .find(|lease| lease.holder_matches(Some(lease_id)))
        else {
            return Err(if leases.is_empty() {
                CoreError::new(ErrorCode::ProfileNotFound, "当前没有活动租约。")
            } else {
                CoreError::new(ErrorCode::ProfileBusy, "lease_id 与当前活动租约不匹配。")
            });
        };
        let mut renewed = lease.clone();
        let expires_at = Self::expiration(ttl_secs);
        renewed.expires_at_ms = expires_at.timestamp_millis();
        renewed.expires_at_rfc3339 = expires_at.to_rfc3339();
        let holder = renewed.to_holder_info();
        self.update(db, &mut leases, |updated| {
            updated.insert(renewed.profile_id.clone(), renewed);
        })?;
        Ok(holder)
    }

    /// 按持有者凭证释放相应环境的租约。
    pub fn release(&self, db: &Database, lease_id: &str) -> CoreResult<Value> {
        let mut leases = self.live_leases(db)?;
        let Some(lease) = leases
            .values()
            .find(|lease| lease.holder_matches(Some(lease_id)))
        else {
            return if leases.is_empty() {
                Ok(json!({ "ok": true, "released": false }))
            } else {
                Err(CoreError::new(
                    ErrorCode::ProfileBusy,
                    "lease_id 与当前活动租约不匹配，拒绝释放。",
                ))
            };
        };
        let profile_id = lease.profile_id.clone();
        self.update(db, &mut leases, |updated| {
            updated.remove(&profile_id);
        })?;
        Ok(json!({ "ok": true, "released": true }))
    }

    /// 兼容旧单值查询。多个环境持有租约时，调用方须指定环境或改用集合查询。
    pub fn public_status(&self, db: &Database) -> CoreResult<Option<LeasePublicInfo>> {
        let leases = self.live_leases(db)?;
        if leases.len() > 1 {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "当前存在多个活动租约，请使用 lease status --all 查询。",
            ));
        }
        Ok(leases.values().next().map(PersistedLease::to_public_info))
    }

    /// 返回所有活动租约的脱敏视图，按环境 UUID 升序排列。
    pub fn public_statuses(&self, db: &Database) -> CoreResult<Vec<LeasePublicInfo>> {
        let leases = self.live_leases(db)?;
        Ok(leases
            .values()
            .map(PersistedLease::to_public_info)
            .collect())
    }

    /// 返回指定环境的脱敏活动租约状态。
    pub fn public_status_for_profile(
        &self,
        db: &Database,
        profile_id: &str,
    ) -> CoreResult<Option<LeasePublicInfo>> {
        let profile_id = validate_uuid(profile_id)?;
        Ok(self
            .live_leases(db)?
            .get(&profile_id)
            .map(PersistedLease::to_public_info))
    }

    /// 兼容仍需全局单开保护的操作。任一活动租约不属于目标环境的持有者时拒绝操作。
    pub fn ensure_single_slot_access(
        &self,
        db: &Database,
        target_profile_id: &str,
        provided_lease_id: Option<&str>,
    ) -> CoreResult<()> {
        let target_profile_id = validate_uuid(target_profile_id)?;
        let leases = self.live_leases(db)?;
        if let Some(lease) = leases.values().find(|lease| {
            lease.profile_id != target_profile_id || !lease.holder_matches(provided_lease_id)
        }) {
            return Err(lease.conflict(format!(
                "当前单开资源正被任务「{}」对环境「{}」的独占租约锁定（剩余 {} 秒），禁止其他任务启动、切换或关闭浏览器。",
                lease.owner, lease.profile_name, lease.remaining_secs()
            )));
        }
        Ok(())
    }

    /// 保护指定环境的运行操作。显式传入的凭证必须属于该环境的活动租约。
    pub fn ensure_profile_access(
        &self,
        db: &Database,
        profile_id: &str,
        provided_lease_id: Option<&str>,
    ) -> CoreResult<()> {
        let profile_id = validate_uuid(profile_id)?;
        let leases = self.live_leases(db)?;
        Self::check_profile_access(&leases, &profile_id, provided_lease_id)
    }

    fn check_profile_access(
        leases: &ProfileLeases, profile_id: &str, provided_lease_id: Option<&str>,
    ) -> CoreResult<()> {
        match leases.get(profile_id).filter(|lease| !lease.is_expired()) {
            Some(lease) if !lease.holder_matches(provided_lease_id) => {
                Err(lease.conflict(format!(
                    "环境「{}」正被任务「{}」独占（剩余 {} 秒），操作须提供匹配的租约凭证。",
                    lease.profile_name,
                    lease.owner,
                    lease.remaining_secs()
                )))
            }
            None if provided_lease_id.is_some_and(|id| !id.trim().is_empty()) => {
                Err(CoreError::new(
                    ErrorCode::ProfileBusy,
                    "lease_id 与目标环境的活动租约不匹配。",
                )
                .with_id(profile_id))
            }
            _ => Ok(()),
        }
    }

    /// 保护指定环境的元信息与磁盘操作（改名、删除、恢复备份等）。
    pub fn ensure_profile_mutable(
        &self,
        db: &Database,
        profile_id: &str,
        provided_lease_id: Option<&str>,
    ) -> CoreResult<()> {
        let profile_id = validate_uuid(profile_id)?;
        let leases = self.live_leases(db)?;
        if let Some(lease) = leases
            .get(&profile_id)
            .filter(|lease| !lease.holder_matches(provided_lease_id))
        {
            return Err(lease.conflict(format!(
                "环境「{}」正处于任务「{}」的独占租约保护中（剩余 {} 秒），禁止修改标签、配置或执行破坏性操作。",
                lease.profile_name, lease.owner, lease.remaining_secs()
            )));
        }
        Ok(())
    }

    /// 将指定环境尚未绑定代次的租约与当前运行会话关联。
    pub fn bind_generation(
        &self,
        db: &Database,
        profile_id: &str,
        generation_id: &str,
    ) -> CoreResult<()> {
        let profile_id = validate_uuid(profile_id)?;
        let mut leases = self.live_leases(db)?;
        self.bind_locked(db, &mut leases, &profile_id, generation_id)
    }

    fn bind_locked(
        &self, db: &Database, leases: &mut ProfileLeases, profile_id: &str, generation_id: &str,
    ) -> CoreResult<()> {
        if let Some(lease) = leases
            .get(profile_id)
            .filter(|lease| lease.generation_id.is_none())
        {
            let mut bound = lease.clone();
            bound.generation_id = Some(generation_id.to_string());
            self.update(db, leases, |updated| {
                updated.insert(profile_id.to_owned(), bound);
            })?;
        }
        Ok(())
    }

    /// 核验同一环境的活动租约与当前运行会话代次，阻止凭证误用于外部重启后的会话。
    pub fn verify_generation_if_bound(
        &self,
        profile_id: &str,
        provided_lease_id: Option<&str>,
        actual_generation_id: Option<&str>,
    ) -> CoreResult<()> {
        let profile_id = validate_uuid(profile_id)?;
        let leases = self.lock()?;
        check_generation(
            leases.get(&profile_id).filter(|lease| !lease.is_expired()),
            provided_lease_id, &profile_id, actual_generation_id,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const PROFILE_A: &str = "00000000-0000-4000-8000-000000000001";
    const PROFILE_B: &str = "00000000-0000-4000-8000-000000000002";

    #[test]
    fn lease_isolates_profiles_and_resolves_operations_by_credential() {
        let db = Database::open(Path::new(":memory:")).unwrap();
        let leases = TaskLeaseManager::load_from_db(&db).unwrap();
        let b = leases
            .acquire(&db, PROFILE_B, "B", "task-b", None, None)
            .unwrap();
        assert!(leases.ensure_profile_access(&db, PROFILE_A, None).is_ok());
        assert!(leases
            .ensure_profile_access(&db, PROFILE_A, Some(&b.lease_id))
            .is_err());
        assert!(leases.ensure_profile_mutable(&db, PROFILE_A, None).is_ok());
        let a = leases
            .acquire(&db, PROFILE_A, "A", "task-a", None, None)
            .unwrap();
        let simple_uuid = PROFILE_A.replace('-', "");
        let duplicate = leases
            .acquire(&db, &simple_uuid, "A", "duplicate", None, None)
            .unwrap_err();
        assert_eq!(duplicate.code, ErrorCode::ProfileBusy);
        assert!(duplicate.details.unwrap().get("lease_id").is_none());
        assert!(leases
            .ensure_profile_mutable(&db, PROFILE_B, Some(&a.lease_id))
            .is_err());
        assert!(leases
            .ensure_profile_access(&db, PROFILE_B, Some(&b.lease_id))
            .is_ok());
        assert!(leases
            .ensure_single_slot_access(&db, PROFILE_B, Some(&b.lease_id))
            .is_err());
        assert_eq!(
            leases.public_status(&db).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        let statuses = leases.public_statuses(&db).unwrap();
        assert_eq!(
            statuses
                .iter()
                .map(|lease| lease.profile_id.as_str())
                .collect::<Vec<_>>(),
            [PROFILE_A, PROFILE_B]
        );

        leases
            .bind_generation(&db, PROFILE_A, "generation-a")
            .unwrap();
        leases
            .bind_generation(&db, PROFILE_A, "generation-b")
            .unwrap();
        assert_eq!(
            leases
                .heartbeat(&db, &a.lease_id, Some(300))
                .unwrap()
                .generation_id
                .as_deref(),
            Some("generation-a")
        );
        assert_eq!(
            leases
                .heartbeat(&db, &b.lease_id, None)
                .unwrap()
                .generation_id,
            None
        );
        let err = leases
            .verify_generation_if_bound(PROFILE_A, Some(&a.lease_id), Some("generation-b"))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::StateUnknown);
        assert!(leases
            .verify_generation_if_bound(PROFILE_B, Some(&b.lease_id), Some("generation-b"))
            .is_ok());

        assert_eq!(leases.release(&db, &a.lease_id).unwrap()["released"], true);
        assert_eq!(
            leases.public_status(&db).unwrap().unwrap().profile_id,
            PROFILE_B
        );
        assert!(leases
            .public_status_for_profile(&db, PROFILE_A)
            .unwrap()
            .is_none());
        assert!(leases.ensure_profile_mutable(&db, PROFILE_A, None).is_ok());
        let reloaded = TaskLeaseManager::load_from_db(&db).unwrap();
        assert_eq!(
            reloaded
                .heartbeat(&db, &b.lease_id, None)
                .unwrap()
                .profile_id,
            PROFILE_B
        );
    }

    #[test]
    fn lease_migration_rolls_back_and_preserves_identity_on_retry_and_reopen() {
        let path =
            std::env::temp_dir().join(format!("browsernest-lease-{}.sqlite", Uuid::new_v4()));
        let db = Database::open(&path).unwrap();
        let expires = chrono::Utc::now() + chrono::Duration::minutes(5);
        let old = PersistedLease {
            lease_id: Uuid::new_v4().to_string(),
            profile_id: PROFILE_A.into(),
            profile_name: "A".into(),
            owner: "task-a".into(),
            generation_id: Some("generation-a".into()),
            expires_at_ms: expires.timestamp_millis(),
            expires_at_rfc3339: expires.to_rfc3339(),
        };
        let raw = serde_json::to_string(&old).unwrap();
        db.set_setting(LEGACY_LEASE_SETTING_KEY, &raw).unwrap();
        db.connect()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER block_lease_migration BEFORE DELETE ON settings
             WHEN OLD.key = 'active_task_lease_v1'
             BEGIN SELECT RAISE(ABORT, 'test'); END;",
            )
            .unwrap();

        assert!(TaskLeaseManager::load_from_db(&db).is_err());
        assert_eq!(
            db.get_setting(LEGACY_LEASE_SETTING_KEY).unwrap().as_deref(),
            Some(raw.as_str())
        );
        assert!(db.get_setting(LEASES_SETTING_KEY).unwrap().is_none());
        db.connect()
            .unwrap()
            .execute_batch("DROP TRIGGER block_lease_migration")
            .unwrap();
        TaskLeaseManager::load_from_db(&db).unwrap();
        assert!(db.get_setting(LEGACY_LEASE_SETTING_KEY).unwrap().is_none());
        drop(db);

        let db = Database::open(&path).unwrap();
        let leases = TaskLeaseManager::load_from_db(&db).unwrap();
        let status = leases.public_status(&db).unwrap().unwrap();
        assert_eq!(status.profile_id, PROFILE_A);
        assert_eq!(status.generation_id, old.generation_id);
        assert_eq!(status.expires_at, old.expires_at_rfc3339);
        assert_eq!(
            leases.release(&db, &old.lease_id).unwrap()["released"],
            true
        );
        assert!(TaskLeaseManager::load_from_db(&db)
            .unwrap()
            .public_status(&db)
            .unwrap()
            .is_none());
        drop(db);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn invalid_persisted_leases_fail_closed() {
        for key in [LEGACY_LEASE_SETTING_KEY, LEASES_SETTING_KEY] {
            let db = Database::open(Path::new(":memory:")).unwrap();
            db.set_setting(key, "not-json").unwrap();
            let err = TaskLeaseManager::load_from_db(&db).err().unwrap();
            assert_eq!(err.code, ErrorCode::StorageError);
            assert_eq!(db.get_setting(key).unwrap().as_deref(), Some("not-json"));
        }
    }
}
