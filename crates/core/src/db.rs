//! SQLite 数据库连接、版本化迁移、环境记录与未决操作持久化管理。

use crate::error::{CoreError, CoreResult};
use crate::validation::{
    account_platform_glob_filters, escape_sql_like, normalize_search_text,
    validate_optional_search_query, validate_uuid, AccountPlatform,
};
use browsernest_protocol::{
    ActivityLogEntry, ErrorCode, ProfileLifecycle, ProfileOpenSummary, ProfileStatus, DEFAULT_CDP_PORT,
};
use rusqlite::{params, params_from_iter, types::Value as SqlValue, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// 初始化迁移脚本（编译期嵌入）
const INIT_SQL: &str = include_str!("../../../migrations/0001_init.sql");
// Keep one summary per environment in the existing metadata key/value table so v9 portable rollback can still open the database.
const RECENT_OPEN_PREFIX: &str = "profile_last_open:";

/// 存活环境统一查询语句常量（对齐 `idx_profiles_live_sort` 部分索引并共享 `prepare_cached` 槽位）
const SELECT_LIVE_PROFILES_SQL: &str = "SELECT id, name, name_key, notes, default_url, theme_color, locked, pinned, lifecycle,
        created_at, updated_at, last_opened_at, deleted_at, trash_dir_name
 FROM profiles
 WHERE lifecycle NOT IN ('deleted','purged')
 ORDER BY pinned DESC, COALESCE(last_opened_at, created_at) DESC, created_at DESC, id ASC";

/// 数据库中的环境记录行
#[derive(Debug, Clone)]
pub struct ProfileRow {
    pub id: String,
    pub name: String,
    pub name_key: String,
    pub notes: Option<String>,
    pub default_url: Option<String>,
    pub theme_color: Option<String>,
    pub locked: bool,
    pub pinned: bool,
    pub lifecycle: ProfileLifecycle,
    pub created_at: String,
    pub updated_at: String,
    pub last_opened_at: Option<String>,
    pub deleted_at: Option<String>,
    /// 删除移入回收站时的精确目录名（位于 `<data_root>\trash\` 下），避免恢复/清理时按文件名模糊推断
    pub trash_dir_name: Option<String>,
}

/// 数据库中的会话快照行
#[derive(Debug, Clone)]
pub struct SessionRow {
    pub profile_id: String,
    pub generation_id: String,
    pub pid: Option<u32>,
    pub process_created_at: Option<String>,
    pub executable_path: Option<String>,
    pub windows_session_id: Option<u32>,
    pub cdp_port: Option<u16>,
    pub last_known_state: ProfileStatus,
    pub updated_at: String,
}

/// 未决文件操作记录行
#[derive(Debug, Clone)]
pub struct PendingOperationRow {
    pub operation_id: String,
    pub profile_id: String,
    pub kind: String,
    pub phase: String,
    pub target_path: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub last_error: Option<String>,
}

/// 环境列表排序模式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileSortOrder {
    /// CLI 分页稳定排序：不可变 UUID 升序（避免翻页期间打开环境变更 last_opened_at 导致跨页重复/遗漏）
    UuidAsc,
    /// GUI 列表排序：置顶优先 -> 最近打开/创建时间倒序 -> UUID 升序兜底
    PinnedRecentDesc,
}

/// 统一 SQL 分页与多维筛选查询条件（所有外部输入均参数化绑定，严禁字符串拼接）
#[derive(Debug, Clone)]
pub struct ProfilePageQuery {
    pub page: Option<usize>,
    pub limit: Option<usize>,
    /// 可选游标（上一页最后一条环境 UUID，配合 `UuidAsc` 实现 O(log N) 无深度 OFFSET 翻页）
    pub cursor: Option<String>,
    pub search: Option<String>,
    /// 指定精确生命周期；`None` 表示全部未删除且未永久清除的环境（`lifecycle NOT IN ('deleted','purged')`）
    pub lifecycle: Option<ProfileLifecycle>,
    pub pinned: Option<bool>,
    pub locked: Option<bool>,
    /// 可选 UUID 白名单过滤（如 GUI 筛选「运行中」时直接传入 RuntimeMonitor 中的活跃 UUID 集合）
    pub ids_filter: Option<Vec<String>>,
    pub sort: ProfileSortOrder,
    /// 是否额外计算命中总数 `total`（不需要分页元数据时关闭以减少一次计数扫描）
    pub include_total: bool,
}

/// 统一 SQL 分页查询结果（在同一只读事务快照内同时携带当前页环境的批量账号标签映射）
#[derive(Debug, Clone)]
pub struct ProfilePageResult {
    pub items: Vec<ProfileRow>,
    pub accounts_by_profile: HashMap<String, Vec<String>>,
    pub total: Option<usize>,
    pub has_more: bool,
    pub next_cursor: Option<String>,
}

/// 当前核心支持的最高 SQLite Schema 版本（拒绝降级打开更高版本的数据库以防损坏，Bug 13）
pub const CURRENT_DB_SCHEMA_VERSION: i64 = 9;

/// SQLite 仓储封装（复用单一已初始化 PRAGMA 与语句缓存的持久化长连接，避免高频开关文件句柄与重复解析 schema）
pub struct Database {
    conn: Mutex<Connection>,
}

impl Database {
    /// 打开并初始化数据库（支持无损顺序升级，拒绝打开高于当前支持版本的数据库）
    pub fn open(db_path: &Path) -> CoreResult<Self> {
        Self::initialize(Connection::open(db_path)?)
    }

    pub(crate) fn open_existing(db_path: &Path) -> CoreResult<Self> {
        crate::storage::require_metadata_db(db_path)?;
        Self::initialize(Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?)
    }

    fn initialize(mut conn: Connection) -> CoreResult<Self> {
        conn.set_prepared_statement_cache_capacity(64);
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA busy_timeout = 5000;
             PRAGMA temp_store = MEMORY;",
        )?;
        let user_version: i64 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if user_version > CURRENT_DB_SCHEMA_VERSION {
            return Err(CoreError::new(
                ErrorCode::IncompatibleProtocol,
                format!(
                    "数据库结构版本过高（v{user_version} > 当前程序最高支持 v{CURRENT_DB_SCHEMA_VERSION}），请升级 BrowserNest 后再打开，已拒绝访问以防损坏数据。"
                ),
            ));
        }
        if user_version == 0 {
            conn.execute_batch(INIT_SQL)?;
        }
        let ver_after_init: i64 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if ver_after_init < 2 {
            // 无损升级：为已有 v1 数据库补充 notes 备注列
            let has_notes: bool = conn
                .prepare("PRAGMA table_info(profiles)")?
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .any(|col| col == "notes");
            if !has_notes {
                conn.execute("ALTER TABLE profiles ADD COLUMN notes TEXT", [])?;
            }
            conn.pragma_update(None, "user_version", 2)?;
        }
        let ver_after_v2: i64 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if ver_after_v2 < 3 {
            // 无损升级 v3：新增 profile_accounts 表，支持单浏览器绑定多个平台账号标签（如 抖音-01 / 小红书-01）
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS profile_accounts (
                    profile_id TEXT NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
                    label TEXT NOT NULL,
                    label_key TEXT NOT NULL,
                    created_at TEXT NOT NULL,
                    PRIMARY KEY (profile_id, label_key)
                );
                CREATE INDEX IF NOT EXISTS idx_profile_accounts_label_key
                    ON profile_accounts(label_key);",
            )?;
            conn.pragma_update(None, "user_version", 3)?;
        }
        let ver_after_v3: i64 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if ver_after_v3 < 4 {
            // 无损升级 v4：新增 pinned 置顶列与 activity_logs 调用记录表
            let has_pinned: bool = conn
                .prepare("PRAGMA table_info(profiles)")?
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .any(|col| col == "pinned");
            if !has_pinned {
                conn.execute(
                    "ALTER TABLE profiles ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0",
                    [],
                )?;
            }
            conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS activity_logs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    source TEXT NOT NULL,
                    action TEXT NOT NULL,
                    profile_id TEXT,
                    profile_name TEXT,
                    success INTEGER NOT NULL,
                    detail TEXT NOT NULL,
                    created_at TEXT NOT NULL
                );",
            )?;
            conn.pragma_update(None, "user_version", 4)?;
        }
        let ver_after_v4: i64 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if ver_after_v4 < 5 {
            // 无损升级 v5：profiles 表新增精确回收站目录名 trash_dir_name，杜绝恢复/清理时模糊匹配错版本
            let has_trash_col: bool = conn
                .prepare("PRAGMA table_info(profiles)")?
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .any(|col| col == "trash_dir_name");
            if !has_trash_col {
                conn.execute("ALTER TABLE profiles ADD COLUMN trash_dir_name TEXT", [])?;
            }
            conn.pragma_update(None, "user_version", 5)?;
        }
        let ver_after_v5: i64 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if ver_after_v5 < 6 {
            // 无损升级 v6：重建 pending_operations 放宽 CHECK 约束以支持回收站恢复持久化事务（restore_trash）
            conn.execute_batch(
                "BEGIN IMMEDIATE;
                 CREATE TABLE pending_operations_v6 (
                     operation_id TEXT PRIMARY KEY NOT NULL,
                     profile_id TEXT NOT NULL REFERENCES profiles(id),
                     kind TEXT NOT NULL CHECK (kind IN ('create','delete','restore_trash')),
                     phase TEXT NOT NULL CHECK (phase IN (
                         'db_reserved','dirs_created','prefs_seeded',
                         'verified_stopped','moving_to_trash','moved',
                         'moving_from_trash','moved_to_profiles','committed'
                     )),
                     target_path TEXT,
                     created_at TEXT NOT NULL,
                     updated_at TEXT NOT NULL,
                     last_error TEXT
                 );
                 INSERT INTO pending_operations_v6 (
                     operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error
                 )
                 SELECT operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error
                 FROM pending_operations;
                 DROP TABLE pending_operations;
                 ALTER TABLE pending_operations_v6 RENAME TO pending_operations;
                 PRAGMA user_version = 6;
                 COMMIT;",
            )?;
        }
        let ver_after_v6: i64 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if ver_after_v6 < 7 {
            // 无损升级 v7：
            // 1. profiles.lifecycle 新增 'purged' 终态，永久清理后不再落回回收站旧目录扫描；
            // 2. pending_operations 新增 'swap_snapshot' 事务支持历史快照切换崩溃自愈。
            conn.execute_batch(
                "PRAGMA foreign_keys = OFF;
                 BEGIN IMMEDIATE;
                 CREATE TABLE profiles_v7 (
                     id TEXT PRIMARY KEY NOT NULL,
                     name TEXT NOT NULL,
                     name_key TEXT NOT NULL,
                     notes TEXT,
                     default_url TEXT,
                     theme_color TEXT,
                     locked INTEGER NOT NULL DEFAULT 0 CHECK (locked IN (0, 1)),
                     pinned INTEGER NOT NULL DEFAULT 0,
                     lifecycle TEXT NOT NULL DEFAULT 'creating'
                         CHECK (lifecycle IN ('creating','active','deleting','deleted','purged','error')),
                     created_at TEXT NOT NULL,
                     updated_at TEXT NOT NULL,
                     last_opened_at TEXT,
                     deleted_at TEXT,
                     trash_dir_name TEXT
                 );
                 INSERT INTO profiles_v7 (
                     id, name, name_key, notes, default_url, theme_color, locked, pinned,
                     lifecycle, created_at, updated_at, last_opened_at, deleted_at, trash_dir_name
                 )
                 SELECT id, name, name_key, notes, default_url, theme_color, locked, pinned,
                        lifecycle, created_at, updated_at, last_opened_at, deleted_at, trash_dir_name
                 FROM profiles;
                 DROP TABLE profiles;
                 ALTER TABLE profiles_v7 RENAME TO profiles;
                 CREATE UNIQUE INDEX IF NOT EXISTS uq_profiles_live_name
                     ON profiles(name_key) WHERE lifecycle NOT IN ('deleted','purged');

                 CREATE TABLE pending_operations_v7 (
                     operation_id TEXT PRIMARY KEY NOT NULL,
                     profile_id TEXT NOT NULL REFERENCES profiles(id),
                     kind TEXT NOT NULL CHECK (kind IN ('create','delete','restore_trash','swap_snapshot')),
                     phase TEXT NOT NULL CHECK (phase IN (
                         'db_reserved','dirs_created','prefs_seeded',
                         'verified_stopped','moving_to_trash','moved',
                         'moving_from_trash','moved_to_profiles',
                         'swapping_snapshot','snapshot_moved_old','snapshot_swapped',
                         'committed'
                     )),
                     target_path TEXT,
                     created_at TEXT NOT NULL,
                     updated_at TEXT NOT NULL,
                     last_error TEXT
                 );
                 INSERT INTO pending_operations_v7 (
                     operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error
                 )
                 SELECT operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error
                 FROM pending_operations;
                 DROP TABLE pending_operations;
                 ALTER TABLE pending_operations_v7 RENAME TO pending_operations;

                 PRAGMA user_version = 7;
                 COMMIT;
                 PRAGMA foreign_keys = ON;",
            )?;
        }
        let ver_after_v7: i64 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if ver_after_v7 < 8 {
            // 无损升级 v8（单 IMMEDIATE 事务原子提交 + 锁内版本二次核验，异常自动回滚）：
            // 1. 新增归一化备注搜索列 search_notes_key（NFKC + 小写折叠），保证 SQL LIKE 100% 兼容中文/全角/Unicode 大小写；
            // 2. 全量回填已有历史记录的 search_notes_key，不丢失任何已有备注；
            // 3. 按真实查询路径建立 3 个经 EXPLAIN QUERY PLAN 实测命中的精准索引，不建无收益僵尸索引。
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let locked_ver: i64 =
                tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
            if locked_ver < 8 {
                let has_search_notes: bool = tx
                    .prepare("PRAGMA table_info(profiles)")?
                    .query_map([], |r| r.get::<_, String>(1))?
                    .filter_map(Result::ok)
                    .any(|col| col == "search_notes_key");
                if !has_search_notes {
                    tx.execute(
                        "ALTER TABLE profiles ADD COLUMN search_notes_key TEXT NOT NULL DEFAULT ''",
                        [],
                    )?;
                }
                let existing_notes: Vec<(String, String)> = {
                    let mut stmt = tx.prepare(
                        "SELECT id, notes FROM profiles WHERE notes IS NOT NULL AND notes <> ''",
                    )?;
                    let rows = stmt.query_map([], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })?;
                    rows.collect::<Result<Vec<_>, _>>()?
                };
                {
                    let mut upd =
                        tx.prepare("UPDATE profiles SET search_notes_key = ?1 WHERE id = ?2")?;
                    for (pid, notes) in existing_notes {
                        let norm = normalize_search_text(&notes);
                        upd.execute(params![norm, pid])?;
                    }
                }
                tx.execute_batch(
                    "CREATE INDEX IF NOT EXISTS idx_profiles_lifecycle_id
                         ON profiles(lifecycle, id);
                     CREATE INDEX IF NOT EXISTS idx_profiles_live_sort
                         ON profiles(pinned DESC, COALESCE(last_opened_at, created_at) DESC, created_at DESC, id ASC)
                         WHERE lifecycle NOT IN ('deleted','purged');
                     CREATE INDEX IF NOT EXISTS idx_pending_operations_profile_updated
                         ON pending_operations(profile_id, updated_at DESC);
                     PRAGMA user_version = 8;",
                )?;
                tx.commit()?;
            } else {
                tx.finish()?;
            }
        }
        let ver_after_v8: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if ver_after_v8 < 9 {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let locked_ver: i64 = tx.pragma_query_value(None, "user_version", |row| row.get(0))?;
            if locked_ver < 9 {
                tx.execute_batch(
                    "CREATE TABLE pending_operations_v9 (
                     operation_id TEXT PRIMARY KEY NOT NULL,
                     profile_id TEXT NOT NULL REFERENCES profiles(id),
                     kind TEXT NOT NULL CHECK (kind IN ('create','delete','restore_trash','swap_snapshot','purge_trash','purge_snapshot','restore_backup')),
                     phase TEXT NOT NULL CHECK (phase IN (
                         'db_reserved','dirs_created','prefs_seeded',
                         'verified_stopped','moving_to_trash','moved',
                         'moving_from_trash','moved_to_profiles',
                         'swapping_snapshot','snapshot_moved_old','snapshot_swapped',
                         'purge_intent_recorded','purge_staged','purge_removed',
                         'replacement_ready',
                         'committed'
                     )),
                     target_path TEXT,
                     created_at TEXT NOT NULL,
                     updated_at TEXT NOT NULL,
                     last_error TEXT
                 );
                 INSERT INTO pending_operations_v9 (
                     operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error
                 )
                 SELECT operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error
                 FROM pending_operations;
                 DROP TABLE pending_operations;
                 ALTER TABLE pending_operations_v9 RENAME TO pending_operations;
                 CREATE INDEX IF NOT EXISTS idx_pending_operations_profile_updated
                     ON pending_operations(profile_id, updated_at DESC);
                 PRAGMA user_version = 9;",
                )?;
            }
            tx.commit()?;
        }
        // Backfill summaries from pre-upgrade logs, including any newer entries made after a portable rollback.
        conn.execute(
            "INSERT INTO settings(key, value)
             SELECT ?1 || a.profile_id,
                    json_object('source', a.source, 'detail', a.detail,
                                'created_at', a.created_at, 'profile_name', a.profile_name)
             FROM activity_logs a JOIN profiles p ON p.id = a.profile_id
             WHERE p.lifecycle <> 'purged' AND a.id IN (
                 SELECT MAX(id) FROM activity_logs
                 WHERE action = 'open' AND success = 1 GROUP BY profile_id
             )
             ON CONFLICT(key) DO UPDATE SET value = excluded.value
             WHERE json_extract(excluded.value, '$.created_at') >
                   COALESCE(CASE WHEN json_valid(settings.value)
                                 THEN json_extract(settings.value, '$.created_at') END, '')",
            [RECENT_OPEN_PREFIX],
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub(crate) fn open_read_only(path: &Path) -> CoreResult<Connection> {
        crate::storage::require_metadata_db(path)?;
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        Ok(conn)
    }

    pub(crate) fn validate_metadata_schema(conn: &Connection) -> CoreResult<()> {
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if !(1..=CURRENT_DB_SCHEMA_VERSION).contains(&version) {
            return Err(CoreError::new(ErrorCode::IncompatibleProtocol, format!("不支持元数据库结构版本 v{version}。")));
        }
        conn.prepare("SELECT id, name, name_key, default_url, theme_color, locked, lifecycle, created_at, updated_at, last_opened_at, deleted_at FROM profiles")?;
        conn.prepare("SELECT profile_id, generation_id, pid, process_created_at, executable_path, windows_session_id, cdp_port, last_known_state, updated_at FROM sessions")?;
        conn.prepare("SELECT operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error FROM pending_operations")?;
        conn.prepare("SELECT key, value FROM settings")?;
        if version >= 3 {
            conn.prepare("SELECT profile_id, label, label_key, created_at FROM profile_accounts")?;
        }
        if version >= 4 {
            conn.prepare("SELECT id, source, action, profile_id, profile_name, success, detail, created_at FROM activity_logs")?;
            conn.prepare("SELECT pinned FROM profiles")?;
        }
        if version >= 2 { conn.prepare("SELECT notes FROM profiles")?; }
        if version >= 5 { conn.prepare("SELECT trash_dir_name FROM profiles")?; }
        if version >= 8 { conn.prepare("SELECT search_notes_key FROM profiles")?; }
        Ok(())
    }

    pub(crate) fn read_setting(conn: &Connection, key: &str) -> CoreResult<Option<String>> {
        Ok(conn.query_row("SELECT value FROM settings WHERE key = ?1", [key], |row| row.get(0)).optional()?)
    }

    /// 纯只读模式打开已有数据库查看活动/未删除环境（不建表、不执行 schema 升级、绝不写盘，Bug 14）
    #[allow(clippy::type_complexity)]
    pub fn read_offline_live_profiles(
        db_path: &Path,
    ) -> CoreResult<(Vec<ProfileRow>, std::collections::HashMap<String, Vec<String>>)> {
        if !db_path.is_file() {
            return Ok((Vec::new(), std::collections::HashMap::new()));
        }
        let conn = Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let _ = conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 3000;");
        let user_version: i64 =
            conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if user_version > CURRENT_DB_SCHEMA_VERSION {
            return Err(CoreError::new(
                ErrorCode::IncompatibleProtocol,
                format!(
                    "数据库结构版本过高（v{user_version} > 当前最高支持 v{CURRENT_DB_SCHEMA_VERSION}），请升级 BrowserNest。"
                ),
            ));
        }

        // 检查 profiles 表是否存在以及有哪些列，兼容历史旧库纯只读查询
        let cols: std::collections::HashSet<String> = conn
            .prepare("PRAGMA table_info(profiles)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(Result::ok)
            .collect();
        if cols.is_empty() {
            return Ok((Vec::new(), std::collections::HashMap::new()));
        }
        let notes_expr = if cols.contains("notes") { "notes" } else { "NULL" };
        let pinned_expr = if cols.contains("pinned") { "pinned" } else { "0" };
        let trash_expr = if cols.contains("trash_dir_name") {
            "trash_dir_name"
        } else {
            "NULL"
        };
        let sql = format!(
            "SELECT id, name, name_key, {notes_expr}, default_url, theme_color, locked, {pinned_expr}, lifecycle,
                    created_at, updated_at, last_opened_at, deleted_at, {trash_expr}
             FROM profiles
             WHERE lifecycle NOT IN ('deleted','purged')
             ORDER BY {pinned_expr} DESC, COALESCE(last_opened_at, created_at) DESC, created_at DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map([], map_profile_row)?
            .collect::<Result<Vec<_>, _>>()?;

        let mut accounts_map: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        let has_accounts_tbl: bool = conn
            .query_row(
                "SELECT COUNT(1) FROM sqlite_master WHERE type='table' AND name='profile_accounts'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;
        if has_accounts_tbl {
            let mut astmt = conn.prepare(
                "SELECT profile_id, label FROM profile_accounts ORDER BY rowid ASC",
            )?;
            let iter = astmt.query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for item in iter {
                let (pid, lbl) = item?;
                accounts_map.entry(pid).or_default().push(lbl);
            }
        }
        Ok((rows, accounts_map))
    }

    /// 纯只读模式查询脱机数据库中的最新错误详情（不写盘，Bug 14）
    pub fn read_offline_latest_error_for_profile(
        db_path: &Path,
        profile_id: &str,
    ) -> CoreResult<Option<String>> {
        if !db_path.is_file() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let _ = conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 3000;");
        let msg = conn
            .query_row(
                "SELECT last_error FROM pending_operations
                 WHERE profile_id = ?1 AND last_error IS NOT NULL
                 ORDER BY updated_at DESC LIMIT 1",
                params![profile_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(msg)
    }

    /// 纯只读模式读取脱机数据库中的活动记录（不写盘，Bug 14）
    pub fn read_offline_activity_logs(
        db_path: &Path,
        limit: usize,
    ) -> CoreResult<Vec<ActivityLogEntry>> {
        if !db_path.is_file() {
            return Ok(Vec::new());
        }
        let conn = Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let _ = conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 3000;");
        let has_tbl: bool = conn
            .query_row(
                "SELECT COUNT(1) FROM sqlite_master WHERE type='table' AND name='activity_logs'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            > 0;
        if !has_tbl {
            return Ok(Vec::new());
        }
        let cap = limit.clamp(1, 200) as i64;
        let mut stmt = conn.prepare(
            "SELECT id, source, action, profile_id, profile_name, success, detail, created_at
             FROM activity_logs
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![cap], |r| {
                let ok_i: i64 = r.get(5)?;
                Ok(ActivityLogEntry {
                    id: r.get(0)?,
                    source: r.get(1)?,
                    action: r.get(2)?,
                    profile_id: r.get(3)?,
                    profile_name: r.get(4)?,
                    success: ok_i != 0,
                    detail: r.get(6)?,
                    created_at: r.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 仅记录 pending_operations 的错误信息，不改变 profiles.lifecycle（防止 deleted→error 撞唯一索引，Bug 02）
    pub fn record_pending_operation_error(
        &self,
        operation_id: &str,
        err_msg: &str,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.connect()?;
        conn.execute(
            "UPDATE pending_operations SET last_error = ?1, updated_at = ?2 WHERE operation_id = ?3",
            params![err_msg, now, operation_id],
        )?;
        Ok(())
    }

    /// 获取已配置外键、WAL 与内存临时存储的持久化长连接锁守卫
    pub fn connect(&self) -> CoreResult<MutexGuard<'_, Connection>> {
        self.conn.lock().map_err(|_| {
            CoreError::new(ErrorCode::InternalError, "SQLite 数据库连接锁状态异常。")
        })
    }

    /// 列出所有未删除且未永久清除的环境（置顶优先，其次按最近打开与创建时间排序；对齐 `idx_profiles_live_sort` 部分索引）
    pub fn list_live_profiles(&self) -> CoreResult<Vec<ProfileRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(SELECT_LIVE_PROFILES_SQL)?;
        let rows = stmt
            .query_map([], map_profile_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 在单次只读事务快照内同时获取全部未删除环境与仅属于存活环境的账号标签（物理 rowid 顺序扫描，零 JOIN 零临时排序）
    #[allow(clippy::type_complexity)]
    pub fn list_live_profiles_with_accounts(
        &self,
    ) -> CoreResult<(Vec<ProfileRow>, HashMap<String, Vec<String>>)> {
        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let rows = {
            let mut stmt = tx.prepare_cached(SELECT_LIVE_PROFILES_SQL)?;
            let collected = stmt
                .query_map([], map_profile_row)?
                .collect::<Result<Vec<_>, _>>()?;
            collected
        };
        let live_ids: std::collections::HashSet<&str> =
            rows.iter().map(|r| r.id.as_str()).collect();
        let mut accounts_map: HashMap<String, Vec<String>> = HashMap::with_capacity(rows.len());
        if !live_ids.is_empty() {
            let mut stmt = tx.prepare_cached(
                "SELECT profile_id, label FROM profile_accounts ORDER BY rowid ASC",
            )?;
            let iter =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for item in iter {
                let (pid, label) = item?;
                if live_ids.contains(pid.as_str()) {
                    accounts_map.entry(pid).or_default().push(label);
                }
            }
        }
        tx.finish()?;
        Ok((rows, accounts_map))
    }

    /// 统计当前 `active` 活动环境总数（直接走 `idx_profiles_lifecycle_id` 覆盖索引）
    pub fn count_active_profiles(&self) -> CoreResult<usize> {
        let conn = self.connect()?;
        let mut stmt =
            conn.prepare_cached("SELECT COUNT(1) FROM profiles WHERE lifecycle = 'active'")?;
        let cnt: i64 = stmt.query_row([], |r| r.get(0))?;
        Ok(cnt.max(0) as usize)
    }

    /// 一次性统计全部未删除环境的 `(total_all, error_count, locked_count)`（供 GUI 分页工具栏计数徽章展示）
    pub fn count_live_profile_stats(&self) -> CoreResult<(usize, usize, usize)> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT COUNT(1),
                    COALESCE(SUM(CASE WHEN lifecycle = 'error' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN locked = 1 THEN 1 ELSE 0 END), 0)
             FROM profiles
             WHERE lifecycle NOT IN ('deleted','purged')",
        )?;
        let (all, err, locked): (i64, i64, i64) =
            stmt.query_row([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        Ok((
            all.max(0) as usize,
            err.max(0) as usize,
            locked.max(0) as usize,
        ))
    }

    /// 统一 SQL 参数化分页、搜索、游标与当前页批量账号标签查询：
    /// - 严格拦截 `page == Some(0)`、`limit == Some(0)`、超界 `limit`、`cursor` 排序/页码冲突与超长搜索词；
    /// - 严格防护 `usize -> i64` 符号位溢出，超大 `page` 跳过查询直接返回空页（绝不回绕负 `OFFSET` 返回首页）；
    /// - 仅在 `UuidAsc` 排序模式下返回 `next_cursor`，杜绝 `PinnedRecentDesc` 游标死循环；
    /// - 在同一只读快照事务内完成主表筛选分页与当前页 250 分块批量标签加载，彻底消除全表拉取与 N+1。
    pub fn query_profiles_page(&self, query: &ProfilePageQuery) -> CoreResult<ProfilePageResult> {
        self.query_profiles_page_by_platform(query, None)
    }

    pub(crate) fn query_profiles_page_by_platform(
        &self,
        query: &ProfilePageQuery,
        platform: Option<AccountPlatform>,
    ) -> CoreResult<ProfilePageResult> {
        if query.page == Some(0) {
            return Err(CoreError::new(
                ErrorCode::InvalidArgument,
                "页码 page 必须从 1 开始。",
            ));
        }
        if let Some(lim) = query.limit {
            if lim == 0 || lim > 10_000 {
                return Err(CoreError::new(
                    ErrorCode::InvalidArgument,
                    "每页条数 limit 必须在 1..=10000 范围内。",
                ));
            }
        }
        let normalized_cursor = match query
            .cursor
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw_cur) => Some(validate_uuid(raw_cur)?),
            None => None,
        };
        if normalized_cursor.is_some() {
            if !matches!(query.sort, ProfileSortOrder::UuidAsc) {
                return Err(CoreError::new(
                    ErrorCode::InvalidArgument,
                    "游标分页 cursor 仅支持 UuidAsc 稳定排序模式。",
                ));
            }
            if query.page.is_some() {
                return Err(CoreError::new(
                    ErrorCode::InvalidArgument,
                    "不能同时指定 cursor 与 page 分页参数。",
                ));
            }
        }
        let validated_search = validate_optional_search_query(query.search.as_deref())?;

        let mut conn = self.connect()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;

        let mut filter_clauses: Vec<String> = Vec::with_capacity(6);
        let mut filter_params: Vec<SqlValue> = Vec::with_capacity(8);

        match (query.lifecycle, query.sort) {
            // `PinnedRecentDesc` 下使用部分索引谓词 + 一元 `+lifecycle`（SQLite 官方无副作用索引提示），避免误选 `idx_profiles_lifecycle_id` 导致 `TEMP B-TREE` 排序
            (Some(ProfileLifecycle::Active), ProfileSortOrder::PinnedRecentDesc) => {
                filter_clauses.push("lifecycle NOT IN ('deleted','purged')".to_string());
                filter_clauses.push("+lifecycle = 'active'".to_string());
            }
            // `UuidAsc` 下字面 `lifecycle = 'active'` 直接命中 `idx_profiles_lifecycle_id(lifecycle, id)`
            (Some(ProfileLifecycle::Active), ProfileSortOrder::UuidAsc) => {
                filter_clauses.push("lifecycle = 'active'".to_string());
            }
            (Some(other), _) => {
                filter_clauses.push("lifecycle = ?".to_string());
                filter_params.push(SqlValue::Text(other.as_str().to_string()));
            }
            (None, _) => {
                filter_clauses.push("lifecycle NOT IN ('deleted','purged')".to_string());
            }
        }

        if let Some(pinned) = query.pinned {
            filter_clauses.push("pinned = ?".to_string());
            filter_params.push(SqlValue::Integer(if pinned { 1 } else { 0 }));
        }
        if let Some(locked) = query.locked {
            filter_clauses.push("locked = ?".to_string());
            filter_params.push(SqlValue::Integer(if locked { 1 } else { 0 }));
        }
        if let Some(ref ids) = query.ids_filter {
            if ids.is_empty() {
                tx.finish()?;
                return Ok(ProfilePageResult {
                    items: Vec::new(),
                    accounts_by_profile: HashMap::new(),
                    total: if query.include_total { Some(0) } else { None },
                    has_more: false,
                    next_cursor: None,
                });
            }
            let norm_ids = ids.iter().map(|id| validate_uuid(id)).collect::<CoreResult<Vec<_>>>()?;
            // 运行环境集合通过单个 JSON 参数绑定，避免 SQLite 占位符数量约束。
            filter_clauses.push("id IN (SELECT value FROM json_each(?))".to_string());
            filter_params.push(SqlValue::Text(serde_json::to_string(&norm_ids)?));
        }

        if let Some(ref raw_search) = validated_search {
            let norm = normalize_search_text(raw_search);
            if !norm.is_empty() {
                let pat = format!("%{}%", escape_sql_like(&norm));
                filter_clauses.push(
                    "(name_key LIKE ? ESCAPE '\\' OR id LIKE ? ESCAPE '\\' OR search_notes_key LIKE ? ESCAPE '\\' OR EXISTS (SELECT 1 FROM profile_accounts pa WHERE pa.profile_id = profiles.id AND pa.label_key LIKE ? ESCAPE '\\'))".to_string(),
                );
                filter_params.push(SqlValue::Text(pat.clone()));
                filter_params.push(SqlValue::Text(pat.clone()));
                filter_params.push(SqlValue::Text(pat.clone()));
                filter_params.push(SqlValue::Text(pat));
            }
        }

        if let Some(platform) = platform {
            let (patterns, earlier_patterns) = account_platform_glob_filters(platform);
            filter_clauses.push(
                "EXISTS (SELECT 1 FROM profile_accounts pa, json_each(?) pattern
                         WHERE pa.profile_id = profiles.id AND pa.label_key GLOB pattern.value
                           AND NOT EXISTS (SELECT 1 FROM json_each(?) earlier
                                           WHERE pa.label_key GLOB earlier.value))"
                    .to_string(),
            );
            filter_params.push(SqlValue::Text(serde_json::to_string(&patterns)?));
            filter_params.push(SqlValue::Text(serde_json::to_string(&earlier_patterns)?));
        }

        let base_where = filter_clauses.join(" AND ");

        // 若调用方要求返回命中总数，在应用 cursor 之前先统计整体命中集大小
        let total = if query.include_total {
            let count_sql = format!("SELECT COUNT(1) FROM profiles WHERE {base_where}");
            let mut cstmt = tx.prepare(&count_sql)?;
            let cnt: i64 = cstmt.query_row(params_from_iter(filter_params.iter()), |r| r.get(0))?;
            Some(cnt.max(0) as usize)
        } else {
            None
        };

        let mut page_clauses = filter_clauses;
        let mut page_params = filter_params;

        let use_cursor = normalized_cursor.is_some();
        if let Some(cur) = normalized_cursor {
            page_clauses.push("id > ?".to_string());
            page_params.push(SqlValue::Text(cur));
        }

        let order_sql = match query.sort {
            ProfileSortOrder::UuidAsc => "ORDER BY id ASC",
            ProfileSortOrder::PinnedRecentDesc => {
                "ORDER BY pinned DESC, COALESCE(last_opened_at, created_at) DESC, created_at DESC, id ASC"
            }
        };

        let page_where = page_clauses.join(" AND ");
        let mut select_sql = format!(
            "SELECT id, name, name_key, notes, default_url, theme_color, locked, pinned, lifecycle,
                    created_at, updated_at, last_opened_at, deleted_at, trash_dir_name
             FROM profiles
             WHERE {page_where}
             {order_sql}"
        );

        if let Some(lim) = query.limit {
            let fetch_lim = lim
                .checked_add(1)
                .and_then(|v| i64::try_from(v).ok())
                .ok_or_else(|| {
                    CoreError::new(ErrorCode::InvalidArgument, "分页 limit 参数溢出。")
                })?;
            if !use_cursor && query.page.is_some() {
                let page_num = query.page.unwrap_or(1);
                // 严格 checked 运算防 usize -> i64 负值回绕；超界页码直接短路返回空页
                let Some(offset) = page_num
                    .saturating_sub(1)
                    .checked_mul(lim)
                    .and_then(|v| i64::try_from(v).ok())
                else {
                    tx.finish()?;
                    return Ok(ProfilePageResult {
                        items: Vec::new(),
                        accounts_by_profile: HashMap::new(),
                        total,
                        has_more: false,
                        next_cursor: None,
                    });
                };
                select_sql.push_str(" LIMIT ? OFFSET ?");
                page_params.push(SqlValue::Integer(fetch_lim));
                page_params.push(SqlValue::Integer(offset));
            } else {
                select_sql.push_str(" LIMIT ?");
                page_params.push(SqlValue::Integer(fetch_lim));
            }
        }

        let mut rows: Vec<ProfileRow> = {
            let mut stmt = tx.prepare(&select_sql)?;
            let collected = stmt
                .query_map(params_from_iter(page_params.iter()), map_profile_row)?
                .collect::<Result<Vec<_>, _>>()?;
            collected
        };

        let (has_more, next_cursor) = if let Some(lim) = query.limit {
            if rows.len() > lim {
                rows.truncate(lim);
                let cursor_out = if matches!(query.sort, ProfileSortOrder::UuidAsc) {
                    rows.last().map(|r| r.id.clone())
                } else {
                    None
                };
                (true, cursor_out)
            } else {
                (false, None)
            }
        } else {
            (false, None)
        };

        // 仅按当前页返回的 UUID 集合批量查询账号标签，彻底避免全表加载数万条历史标签
        let page_ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
        let accounts_by_profile = load_accounts_for_profile_ids_on_conn(&tx, &page_ids)?;
        tx.finish()?;

        Ok(ProfilePageResult {
            items: rows,
            accounts_by_profile,
            total,
            has_more,
            next_cursor,
        })
    }

    /// 仅列出处于 `active` 生命周期的活动环境（显式匹配 `idx_profiles_live_sort` 部分索引消除临时排序）
    pub fn list_active_profiles(&self) -> CoreResult<Vec<ProfileRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, name, name_key, notes, default_url, theme_color, locked, pinned, lifecycle,
                    created_at, updated_at, last_opened_at, deleted_at, trash_dir_name
             FROM profiles
             WHERE lifecycle NOT IN ('deleted','purged') AND +lifecycle = 'active'
             ORDER BY pinned DESC, COALESCE(last_opened_at, created_at) DESC, created_at DESC, id ASC",
        )?;
        let rows = stmt
            .query_map([], map_profile_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 列出全部已移入回收站的 `deleted` 环境记录
    pub fn list_deleted_profiles(&self) -> CoreResult<Vec<ProfileRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, name, name_key, notes, default_url, theme_color, locked, pinned, lifecycle,
                    created_at, updated_at, last_opened_at, deleted_at, trash_dir_name
             FROM profiles
             WHERE lifecycle = 'deleted'
             ORDER BY COALESCE(deleted_at, updated_at) DESC",
        )?;
        let rows = stmt
            .query_map([], map_profile_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 按 UUID 查询单条环境记录
    pub fn get_profile(&self, id: &str) -> CoreResult<Option<ProfileRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, name, name_key, notes, default_url, theme_color, locked, pinned, lifecycle,
                    created_at, updated_at, last_opened_at, deleted_at, trash_dir_name
             FROM profiles
             WHERE id = ?1",
        )?;
        let row = stmt.query_row(params![id], map_profile_row).optional()?;
        Ok(row)
    }

    /// 按规范化 `name_key` 精确查询活动环境（通过主名称）
    pub fn find_active_by_name_key(&self, name_key: &str) -> CoreResult<Vec<ProfileRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, name, name_key, notes, default_url, theme_color, locked, pinned, lifecycle,
                    created_at, updated_at, last_opened_at, deleted_at, trash_dir_name
             FROM profiles
             WHERE name_key = ?1 AND lifecycle = 'active'",
        )?;
        let rows = stmt
            .query_map(params![name_key], map_profile_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 按账号标签规范化 `label_key` 精确反查所属活动浏览器环境
    pub fn find_active_by_account_key(&self, label_key: &str) -> CoreResult<Vec<ProfileRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT p.id, p.name, p.name_key, p.notes, p.default_url, p.theme_color, p.locked, p.pinned, p.lifecycle,
                    p.created_at, p.updated_at, p.last_opened_at, p.deleted_at, p.trash_dir_name
             FROM profiles p
             INNER JOIN profile_accounts a ON a.profile_id = p.id
             WHERE a.label_key = ?1 AND p.lifecycle = 'active'",
        )?;
        let rows = stmt
            .query_map(params![label_key], map_profile_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 读取指定环境绑定的全部账号标签（按添加顺序）
    pub fn list_accounts_for_profile(&self, profile_id: &str) -> CoreResult<Vec<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT label FROM profile_accounts WHERE profile_id = ?1 ORDER BY rowid ASC",
        )?;
        let rows = stmt
            .query_map(params![profile_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 按指定环境 UUID 集合批量加载账号标签（250 条分块命中 `(profile_id, label_key)` 主键索引，彻底消除 N+1 与全表扫描）
    pub fn list_accounts_for_profiles(
        &self,
        profile_ids: &[String],
    ) -> CoreResult<HashMap<String, Vec<String>>> {
        if profile_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.connect()?;
        load_accounts_for_profile_ids_on_conn(&conn, profile_ids)
    }

    /// 一次性读取全部环境的账号标签映射（供旧调用方兼容使用）
    pub fn list_all_accounts_map(&self) -> CoreResult<HashMap<String, Vec<String>>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT profile_id, label FROM profile_accounts ORDER BY rowid ASC",
        )?;
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        let iter = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for item in iter {
            let (pid, label) = item?;
            map.entry(pid).or_default().push(label);
        }
        Ok(map)
    }

    /// 检查给定标识键是否已被其他非删除环境的「环境主名」或「账号标签」占用（返回占用方环境名）
    pub fn find_identifier_conflict(
        &self,
        key: &str,
        exclude_profile_id: Option<&str>,
    ) -> CoreResult<Option<String>> {
        let conn = self.connect()?;
        let conflict_name: Option<String> = match exclude_profile_id {
            Some(ex) => conn
                .prepare_cached(
                    "SELECT name FROM profiles WHERE name_key = ?1 AND lifecycle NOT IN ('deleted','purged') AND id <> ?2 LIMIT 1",
                )?
                .query_row(params![key, ex], |r| r.get(0))
                .optional()?,
            None => conn
                .prepare_cached(
                    "SELECT name FROM profiles WHERE name_key = ?1 AND lifecycle NOT IN ('deleted','purged') LIMIT 1",
                )?
                .query_row(params![key], |r| r.get(0))
                .optional()?,
        };
        if conflict_name.is_some() {
            return Ok(conflict_name);
        }

        let conflict_account: Option<String> = match exclude_profile_id {
            Some(ex) => conn
                .prepare_cached(
                    "SELECT p.name
                     FROM profile_accounts a
                     INNER JOIN profiles p ON p.id = a.profile_id
                     WHERE a.label_key = ?1 AND p.lifecycle NOT IN ('deleted','purged') AND p.id <> ?2
                     LIMIT 1",
                )?
                .query_row(params![key, ex], |r| r.get(0))
                .optional()?,
            None => conn
                .prepare_cached(
                    "SELECT p.name
                     FROM profile_accounts a
                     INNER JOIN profiles p ON p.id = a.profile_id
                     WHERE a.label_key = ?1 AND p.lifecycle NOT IN ('deleted','purged')
                     LIMIT 1",
                )?
                .query_row(params![key], |r| r.get(0))
                .optional()?,
        };
        Ok(conflict_account)
    }

    /// 原子替换某环境绑定的全部账号标签
    pub fn replace_profile_accounts(
        &self,
        profile_id: &str,
        accounts: &[(String, String)],
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM profile_accounts WHERE profile_id = ?1",
            params![profile_id],
        )?;
        for (label, label_key) in accounts {
            tx.execute(
                "INSERT INTO profile_accounts (profile_id, label, label_key, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![profile_id, label, label_key, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 检查 `name_key` 是否已被其他非删除环境占用
    pub fn name_key_exists(&self, name_key: &str, exclude_id: Option<&str>) -> CoreResult<bool> {
        let conn = self.connect()?;
        let count: i64 = match exclude_id {
            Some(ex) => conn
                .prepare_cached(
                    "SELECT COUNT(1) FROM profiles WHERE name_key = ?1 AND lifecycle NOT IN ('deleted','purged') AND id <> ?2",
                )?
                .query_row(params![name_key, ex], |r| r.get(0))?,
            None => conn
                .prepare_cached(
                    "SELECT COUNT(1) FROM profiles WHERE name_key = ?1 AND lifecycle NOT IN ('deleted','purged')",
                )?
                .query_row(params![name_key], |r| r.get(0))?,
        };
        Ok(count > 0)
    }

    /// 阶段 1（新建）：事务写入 creating 状态与 create intent（同步维护归一化搜索备注列 `search_notes_key`）
    pub fn begin_create_profile(&self, row: &ProfileRow, operation_id: &str) -> CoreResult<()> {
        let search_notes_key = normalize_search_text(row.notes.as_deref().unwrap_or(""));
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO profiles (
                id, name, name_key, notes, search_notes_key, default_url, theme_color, locked, lifecycle,
                created_at, updated_at, last_opened_at, deleted_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'creating', ?9, ?10, NULL, NULL)",
            params![
                row.id,
                row.name,
                row.name_key,
                row.notes,
                search_notes_key,
                row.default_url,
                row.theme_color,
                if row.locked { 1 } else { 0 },
                row.created_at,
                row.updated_at,
            ],
        )
        .map_err(|e| {
            if e.to_string().contains("UNIQUE") {
                CoreError::new(
                    ErrorCode::InvalidName,
                    format!("已存在同名环境：{}", row.name),
                )
            } else {
                CoreError::from(e)
            }
        })?;

        tx.execute(
            "INSERT INTO pending_operations (
                operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error
             ) VALUES (?1, ?2, 'create', 'db_reserved', NULL, ?3, ?3, NULL)",
            params![operation_id, row.id, row.created_at],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 更新未决操作阶段
    pub fn update_operation_phase(
        &self,
        operation_id: &str,
        phase: &str,
        last_error: Option<&str>,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.connect()?;
        conn.execute(
            "UPDATE pending_operations SET phase = ?1, updated_at = ?2, last_error = ?3 WHERE operation_id = ?4",
            params![phase, now, last_error, operation_id],
        )?;
        Ok(())
    }

    /// 完成新建事务：将环境标记为 active 并移除 create intent
    pub fn commit_create_profile(&self, profile_id: &str, operation_id: &str) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE profiles SET lifecycle = 'active', updated_at = ?1 WHERE id = ?2",
            params![now, profile_id],
        )?;
        tx.execute(
            "DELETE FROM pending_operations WHERE operation_id = ?1",
            params![operation_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 将环境标记为 error 状态，并记录最近一次错误信息
    pub fn mark_profile_error(
        &self,
        profile_id: &str,
        operation_id: Option<&str>,
        err_msg: &str,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE profiles SET lifecycle = 'error', updated_at = ?1 WHERE id = ?2",
            params![now, profile_id],
        )?;
        if let Some(op_id) = operation_id {
            tx.execute(
                "UPDATE pending_operations SET last_error = ?1, updated_at = ?2 WHERE operation_id = ?3",
                params![err_msg, now, op_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 回滚新建失败的空记录
    pub fn rollback_create_profile(&self, profile_id: &str, operation_id: &str) -> CoreResult<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM pending_operations WHERE operation_id = ?1",
            params![operation_id],
        )?;
        tx.execute("DELETE FROM sessions WHERE profile_id = ?1", params![profile_id])?;
        tx.execute("DELETE FROM profiles WHERE id = ?1", params![profile_id])?;
        tx.commit()?;
        Ok(())
    }

    /// 阶段 1（删除）：事务写入 deleting 状态与 delete intent
    pub fn begin_delete_profile(
        &self,
        profile_id: &str,
        operation_id: &str,
        trash_target: &str,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE profiles SET lifecycle = 'deleting', updated_at = ?1 WHERE id = ?2",
            params![now, profile_id],
        )?;
        tx.execute(
            "INSERT INTO pending_operations (
                operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error
             ) VALUES (?1, ?2, 'delete', 'verified_stopped', ?3, ?4, ?4, NULL)",
            params![operation_id, profile_id, trash_target, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 完成删除事务：将环境标记为 deleted、持久化精确回收站目录名并清理会话与未决意图
    pub fn commit_delete_profile(
        &self,
        profile_id: &str,
        operation_id: &str,
        trash_dir_name: Option<&str>,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE profiles SET lifecycle = 'deleted', deleted_at = ?1, updated_at = ?1, trash_dir_name = ?2 WHERE id = ?3",
            params![now, trash_dir_name, profile_id],
        )?;
        tx.execute(
            "DELETE FROM sessions WHERE profile_id = ?1",
            params![profile_id],
        )?;
        tx.execute(
            "DELETE FROM pending_operations WHERE operation_id = ?1",
            params![operation_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 阶段 1（回收站恢复）：持久化 restore_trash 意图，防止目录移回后崩溃导致环境消失
    pub fn begin_restore_trash_profile(
        &self,
        profile_id: &str,
        operation_id: &str,
        trash_dir_name: &str,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO pending_operations (
                operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error
             ) VALUES (?1, ?2, 'restore_trash', 'moving_from_trash', ?3, ?4, ?4, NULL)",
            params![operation_id, profile_id, trash_dir_name, now],
        )?;
        Ok(())
    }

    /// 清理单条未决操作记录（如恢复失败已安全回滚目录后）
    pub fn delete_pending_operation(&self, operation_id: &str) -> CoreResult<()> {
        let conn = self.connect()?;
        conn.execute(
            "DELETE FROM pending_operations WHERE operation_id = ?1",
            params![operation_id],
        )?;
        Ok(())
    }

    /// 查询指定环境的未决操作记录（用于精确判断故障来源；利用 `idx_pending_operations_profile_updated` 的 `profile_id` 前缀定位）
    pub fn list_pending_operations_for_profile(
        &self,
        profile_id: &str,
    ) -> CoreResult<Vec<PendingOperationRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error
             FROM pending_operations
             WHERE profile_id = ?1
             ORDER BY created_at DESC",
        )?;
        let rows = stmt
            .query_map(params![profile_id], |row| {
                Ok(PendingOperationRow {
                    operation_id: row.get(0)?,
                    profile_id: row.get(1)?,
                    kind: row.get(2)?,
                    phase: row.get(3)?,
                    target_path: row.get(4)?,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                    last_error: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 从回收站恢复已删除环境记录为 `active`（必要时附带新名称避免重名冲突）
    pub fn restore_deleted_profile(
        &self,
        profile_id: &str,
        new_name: &str,
        new_name_key: &str,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.connect()?;
        conn.execute(
            "UPDATE profiles
             SET name = ?1, name_key = ?2, lifecycle = 'active', deleted_at = NULL, trash_dir_name = NULL, updated_at = ?3
             WHERE id = ?4 AND lifecycle = 'deleted'",
            params![new_name, new_name_key, now, profile_id],
        )?;
        Ok(())
    }

    /// 在单个事务中原子更新环境元信息、归一化备注搜索列及绑定账号标签列表
    #[allow(clippy::too_many_arguments)]
    pub fn update_profile_and_accounts(&self, id: &str, name: &str, name_key: &str, notes: Option<&str>, theme_color: Option<&str>, locked: bool, accounts: &[(String, String)]) -> CoreResult<()> {
        let search_notes_key = normalize_search_text(notes.unwrap_or(""));
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        let now = chrono::Utc::now().to_rfc3339();
        let changed = tx.execute(
            "UPDATE profiles SET name=?1, name_key=?2, notes=?3, search_notes_key=?4, theme_color=?5, locked=?6, updated_at=?7 WHERE id=?8 AND lifecycle NOT IN ('deleted','purged')",
            params![name, name_key, notes, search_notes_key, theme_color, if locked {1} else {0}, now, id],
        )?;
        if changed != 1 {
            return Err(CoreError::new(ErrorCode::ProfileNotFound, "环境不存在或已删除。"));
        }
        Self::replace_accounts_in_transaction(&tx, id, accounts, &now)?;
        tx.commit()?;
        Ok(())
    }

    /// 完成回收站恢复事务：恢复为 active、清空 trash_dir_name、同步保留账号标签并删除 pending_operations
    pub fn restore_deleted_profile_with_accounts(
        &self,
        id: &str,
        operation_id: Option<&str>,
        name: &str,
        name_key: &str,
        accounts: &[(String, String)],
    ) -> CoreResult<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        let now = chrono::Utc::now().to_rfc3339();
        let changed = tx.execute(
            "UPDATE profiles SET name=?1, name_key=?2, lifecycle='active', deleted_at=NULL, trash_dir_name=NULL, updated_at=?3 WHERE id=?4 AND lifecycle='deleted'",
            params![name, name_key, now, id],
        )?;
        if changed != 1 {
            return Err(CoreError::new(ErrorCode::ProfileNotFound, "回收站记录不存在。"));
        }
        Self::replace_accounts_in_transaction(&tx, id, accounts, &now)?;
        if let Some(op_id) = operation_id {
            tx.execute("DELETE FROM pending_operations WHERE operation_id = ?1", params![op_id])?;
        }
        tx.commit()?;
        Ok(())
    }

    fn replace_accounts_in_transaction(tx: &rusqlite::Transaction<'_>, id: &str, accounts: &[(String, String)], now: &str) -> CoreResult<()> {
        tx.execute("DELETE FROM profile_accounts WHERE profile_id=?1", params![id])?;
        for (label, key) in accounts {
            tx.execute("INSERT INTO profile_accounts(profile_id,label,label_key,created_at) VALUES (?1,?2,?3,?4)", params![id, label, key, now])?;
        }
        Ok(())
    }

    /// 更新环境元数据（名称、备注、归一化备注搜索列、主题色、锁定状态）
    pub fn update_profile_meta(
        &self,
        id: &str,
        name: &str,
        name_key: &str,
        notes: Option<&str>,
        theme_color: Option<&str>,
        locked: bool,
    ) -> CoreResult<()> {
        let search_notes_key = normalize_search_text(notes.unwrap_or(""));
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.connect()?;
        let changed = conn
            .execute(
                "UPDATE profiles
             SET name = ?1, name_key = ?2, notes = ?3, search_notes_key = ?4, theme_color = ?5, locked = ?6, updated_at = ?7
             WHERE id = ?8 AND lifecycle NOT IN ('deleted','purged')",
                params![
                    name,
                    name_key,
                    notes,
                    search_notes_key,
                    theme_color,
                    if locked { 1 } else { 0 },
                    now,
                    id
                ],
            )
            .map_err(|e| {
                if e.to_string().contains("UNIQUE") {
                    CoreError::new(ErrorCode::InvalidName, format!("已存在同名环境：{name}"))
                } else {
                    CoreError::from(e)
                }
            })?;
        if changed != 1 {
            return Err(CoreError::new(
                ErrorCode::ProfileNotFound,
                "环境不存在或已删除。",
            ));
        }
        Ok(())
    }

    /// 将故障环境标记为已删除，并记录精确回收站目录名（如有）
    pub fn mark_error_profile_deleted(
        &self,
        profile_id: &str,
        trash_dir_name: Option<&str>,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE profiles SET lifecycle = 'deleted', deleted_at = ?1, updated_at = ?1, trash_dir_name = ?2 WHERE id = ?3",
            params![now, trash_dir_name, profile_id],
        )?;
        tx.execute(
            "DELETE FROM sessions WHERE profile_id = ?1",
            params![profile_id],
        )?;
        tx.execute(
            "DELETE FROM pending_operations WHERE profile_id = ?1",
            params![profile_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 阶段 1（历史快照切换）：持久化 swap_snapshot 意图（target_path 存 JSON：snapshot_name + backup_name）
    pub fn begin_swap_snapshot(
        &self,
        profile_id: &str,
        operation_id: &str,
        journal_payload: &str,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO pending_operations (
                operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error
             ) VALUES (?1, ?2, 'swap_snapshot', 'swapping_snapshot', ?3, ?4, ?4, NULL)",
            params![operation_id, profile_id, journal_payload, now],
        )?;
        Ok(())
    }

    /// 阶段 1（彻底清理）：先持久化清理意图（target_path 为回收站内相对目录名），目录分离暂存与删除均以此为依据
    pub(crate) fn begin_purge_operation(&self, profile_id: &str, operation_id: &str, kind: &str, target_name: &str) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO pending_operations (
                operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error
             ) VALUES (?1, ?2, ?3, 'purge_intent_recorded', ?4, ?5, ?5, NULL)",
            params![operation_id, profile_id, kind, target_name, now],
        )?;
        Ok(())
    }

    pub(crate) fn begin_data_replacement(
        &self, profile_id: &str, operation_id: &str, kind: &str, journal: &str,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        self.connect()?.execute(
            "INSERT INTO pending_operations (
                operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error
             ) VALUES (?1, ?2, ?3, 'replacement_ready', ?4, ?5, ?5, NULL)",
            params![operation_id, profile_id, kind, journal, now],
        )?;
        Ok(())
    }

    /// 完成彻底清理事务：转为不可逆终态 `purged`、清空 `trash_dir_name` 并原子移除意图与孤立账号标签
    pub fn commit_purge_trash(&self, profile_id: &str, operation_id: &str) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE profiles SET lifecycle = 'purged', trash_dir_name = NULL, updated_at = ?1 WHERE id = ?2 AND lifecycle = 'deleted'",
            params![now, profile_id],
        )?;
        tx.execute("DELETE FROM pending_operations WHERE operation_id = ?1", params![operation_id])?;
        tx.execute("DELETE FROM profile_accounts WHERE profile_id = ?1", params![profile_id])?;
        tx.execute("DELETE FROM settings WHERE key = ?1", [format!("{RECENT_OPEN_PREFIX}{profile_id}")])?;
        tx.commit()?;
        Ok(())
    }

    /// 完成冷备份恢复事务：故障环境恢复 active 并移除意图（目录切换已生效后的终态提交）
    pub(crate) fn commit_data_replacement(&self, profile_id: &str, operation_id: &str) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE profiles SET lifecycle = 'active', updated_at = ?1 WHERE id = ?2 AND lifecycle = 'error'",
            params![now, profile_id],
        )?;
        tx.execute("DELETE FROM pending_operations WHERE operation_id = ?1", params![operation_id])?;
        tx.commit()?;
        Ok(())
    }

    /// 彻底清理回收站目录后，将生命周期转为不可逆终态 `purged`、清空 `trash_dir_name` 并同步清理残留未决操作与孤立账号标签
    pub fn mark_profile_purged(&self, profile_id: &str) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        let changed = tx.execute(
            "UPDATE profiles
             SET lifecycle = 'purged', trash_dir_name = NULL, updated_at = ?1
             WHERE id = ?2 AND lifecycle = 'deleted'",
            params![now, profile_id],
        )?;
        if changed > 0 {
            tx.execute(
                "DELETE FROM pending_operations WHERE profile_id = ?1",
                params![profile_id],
            )?;
            tx.execute(
                "DELETE FROM profile_accounts WHERE profile_id = ?1",
                params![profile_id],
            )?;
            tx.execute("DELETE FROM settings WHERE key = ?1", [format!("{RECENT_OPEN_PREFIX}{profile_id}")])?;
        }
        tx.commit()?;
        Ok(())
    }

    /// 独立原子切换防误删保护锁状态（不覆盖名称、备注或账号标签，Bug 23）
    pub fn set_profile_locked(&self, profile_id: &str, locked: bool) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "UPDATE profiles SET locked = ?1, updated_at = ?2 WHERE id = ?3 AND lifecycle NOT IN ('deleted','purged')",
        )?;
        let changed = stmt.execute(params![if locked { 1 } else { 0 }, now, profile_id])?;
        if changed != 1 {
            return Err(CoreError::new(
                ErrorCode::ProfileNotFound,
                "环境不存在或已删除。",
            ));
        }
        Ok(())
    }

    /// 将故障环境恢复为 active 并清除挂起操作
    pub fn restore_profile_active(&self, profile_id: &str) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE profiles SET lifecycle = 'active', updated_at = ?1 WHERE id = ?2",
            params![now, profile_id],
        )?;
        tx.execute(
            "DELETE FROM pending_operations WHERE profile_id = ?1",
            params![profile_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 更新最近打开时间
    pub fn touch_last_opened(&self, profile_id: &str) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "UPDATE profiles SET last_opened_at = ?1, updated_at = ?1 WHERE id = ?2",
        )?;
        stmt.execute(params![now, profile_id])?;
        Ok(())
    }

    /// 读取指定环境的会话快照
    pub fn get_session(&self, profile_id: &str) -> CoreResult<Option<SessionRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT profile_id, generation_id, pid, process_created_at, executable_path,
                    windows_session_id, cdp_port, last_known_state, updated_at
             FROM sessions
             WHERE profile_id = ?1",
        )?;
        let row = stmt
            .query_row(params![profile_id], map_session_row)
            .optional()?;
        Ok(row)
    }

    /// 一次性批量读取全部环境的会话快照（供 RuntimeMonitor 单次采集使用，彻底消除 N+1 查询）
    pub fn list_all_sessions_map(&self) -> CoreResult<HashMap<String, SessionRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT profile_id, generation_id, pid, process_created_at, executable_path,
                    windows_session_id, cdp_port, last_known_state, updated_at
             FROM sessions",
        )?;
        let rows = stmt.query_map([], map_session_row)?;
        let mut map = HashMap::new();
        for item in rows {
            let s = item?;
            map.insert(s.profile_id.clone(), s);
        }
        Ok(map)
    }

    /// 仅读取存活环境的最小字段集合（id、lifecycle），供 RuntimeMonitor 轻量关联进程索引
    pub fn list_live_profile_identities(&self) -> CoreResult<Vec<(String, ProfileLifecycle)>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT id, lifecycle FROM profiles WHERE lifecycle NOT IN ('deleted','purged')",
        )?;
        let rows = stmt
            .query_map([], |r| {
                let id: String = r.get(0)?;
                let lc: String = r.get(1)?;
                Ok((id, ProfileLifecycle::parse(&lc)))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 写入或更新会话快照
    pub fn upsert_session(&self, session: &SessionRow) -> CoreResult<()> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "INSERT INTO sessions (
                profile_id, generation_id, pid, process_created_at, executable_path,
                windows_session_id, cdp_port, last_known_state, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(profile_id) DO UPDATE SET
                generation_id = excluded.generation_id,
                pid = excluded.pid,
                process_created_at = excluded.process_created_at,
                executable_path = excluded.executable_path,
                windows_session_id = excluded.windows_session_id,
                cdp_port = excluded.cdp_port,
                last_known_state = excluded.last_known_state,
                updated_at = excluded.updated_at",
        )?;
        stmt.execute(params![
            session.profile_id,
            session.generation_id,
            session.pid.map(|v| v as i64),
            session.process_created_at,
            session.executable_path,
            session.windows_session_id.map(|v| v as i64),
            session.cdp_port.map(|v| v as i64),
            session.last_known_state.as_str(),
            session.updated_at,
        ])?;
        Ok(())
    }

    /// 列出全部未完成的文件操作
    pub fn list_pending_operations(&self) -> CoreResult<Vec<PendingOperationRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT operation_id, profile_id, kind, phase, target_path, created_at, updated_at, last_error
             FROM pending_operations
             ORDER BY created_at ASC",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(PendingOperationRow {
                    operation_id: row.get(0)?,
                    profile_id: row.get(1)?,
                    kind: row.get(2)?,
                    phase: row.get(3)?,
                    target_path: row.get(4)?,
                    created_at: row.get(5)?,
                    updated_at: row.get(6)?,
                    last_error: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 查询某环境最近一次挂起操作的非空错误信息（命中 `idx_pending_operations_profile_updated`）
    pub fn get_latest_error_for_profile(&self, profile_id: &str) -> CoreResult<Option<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "SELECT last_error FROM pending_operations WHERE profile_id = ?1 AND last_error IS NOT NULL ORDER BY updated_at DESC LIMIT 1",
        )?;
        let err = stmt
            .query_row(params![profile_id], |row| row.get::<_, Option<String>>(0))
            .optional()?
            .flatten();
        Ok(err)
    }

    /// 批量查询多个故障环境各自最近一次非空错误信息（单连接锁内 250 分块完成，消除多故障环境 N+1 查询）
    pub fn list_latest_errors_for_profiles(
        &self,
        profile_ids: &[String],
    ) -> CoreResult<HashMap<String, String>> {
        let mut map = HashMap::new();
        if profile_ids.is_empty() {
            return Ok(map);
        }
        let conn = self.connect()?;
        for chunk in profile_ids.chunks(250) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT profile_id, last_error FROM pending_operations
                 WHERE profile_id IN ({placeholders}) AND last_error IS NOT NULL
                 ORDER BY updated_at DESC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let iter = stmt.query_map(
                params_from_iter(chunk.iter().map(|s| s.as_str())),
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )?;
            for item in iter {
                let (pid, msg) = item?;
                map.entry(pid).or_insert(msg);
            }
        }
        Ok(map)
    }

    /// 读取设置项
    pub fn get_setting(&self, key: &str) -> CoreResult<Option<String>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached("SELECT value FROM settings WHERE key = ?1")?;
        let val = stmt
            .query_row(params![key], |row| row.get::<_, String>(0))
            .optional()?;
        Ok(val)
    }

    /// 写入设置项
    pub fn set_setting(&self, key: &str, value: &str) -> CoreResult<()> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        )?;
        stmt.execute(params![key, value])?;
        Ok(())
    }

    /// 获取已配置的本地 CDP 端口（默认 19222）
    pub fn get_cdp_port(&self) -> CoreResult<u16> {
        if let Some(raw) = self.get_setting("cdp_port")? {
            if let Ok(port) = raw.parse::<u16>() {
                if port >= 1024 {
                    return Ok(port);
                }
            }
        }
        Ok(DEFAULT_CDP_PORT)
    }

    /// 设置受控本地 CDP 端口
    pub fn set_cdp_port(&self, port: u16) -> CoreResult<()> {
        self.set_setting("cdp_port", &port.to_string())
    }

    /// 获取“关闭主窗口时最小化到托盘”配置（默认开启 true，便于 CLI 零延迟调用）
    pub fn get_minimize_to_tray(&self) -> CoreResult<bool> {
        match self.get_setting("minimize_to_tray")? {
            Some(v) => Ok(v != "false" && v != "0"),
            None => Ok(true),
        }
    }

    /// 设置环境置顶状态（排除已删除和已彻底清除的终态环境）
    pub fn set_profile_pinned(&self, id: &str, pinned: bool) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.connect()?;
        let mut stmt = conn.prepare_cached(
            "UPDATE profiles SET pinned = ?1, updated_at = ?2 WHERE id = ?3 AND lifecycle NOT IN ('deleted','purged')",
        )?;
        let changed = stmt.execute(params![if pinned { 1 } else { 0 }, now, id])?;
        if changed != 1 {
            return Err(CoreError::new(
                ErrorCode::ProfileNotFound,
                "环境不存在或已删除。",
            ));
        }
        Ok(())
    }

    /// 追加一条活动记录（仅保留最近 200 条，防止数据库膨胀）
    pub fn record_activity(
        &self,
        source: &str,
        action: &str,
        profile_id: Option<&str>,
        profile_name: Option<&str>,
        success: bool,
        detail: &str,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO activity_logs (source, action, profile_id, profile_name, success, detail, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                source,
                action,
                profile_id,
                profile_name,
                if success { 1 } else { 0 },
                detail,
                now
            ],
        )?;
        if let Some(id) = profile_id.filter(|_| action == "open" && success) {
            tx.execute(
                "INSERT INTO settings(key, value)
                 SELECT ?1 || id, json_object('source', ?3, 'detail', ?4,
                                               'created_at', ?5, 'profile_name', ?6)
                 FROM profiles WHERE id = ?2 AND lifecycle <> 'purged'
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![RECENT_OPEN_PREFIX, id, source, detail, now, profile_name],
            )?;
        }
        tx.execute(
            "DELETE FROM activity_logs WHERE id NOT IN (SELECT id FROM activity_logs ORDER BY id DESC LIMIT 200)",
            [],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn list_profile_open_summaries(
        &self,
        profile_ids: &[&str],
    ) -> CoreResult<HashMap<String, ProfileOpenSummary>> {
        let conn = self.connect()?;
        Self::read_profile_open_summaries(&conn, profile_ids)
    }

    pub(crate) fn read_profile_open_summaries(
        conn: &Connection,
        profile_ids: &[&str],
    ) -> CoreResult<HashMap<String, ProfileOpenSummary>> {
        let mut summaries = HashMap::new();
        if profile_ids.is_empty() {
            return Ok(summaries);
        }
        let placeholders = vec!["?"; profile_ids.len()].join(", ");
        let mut stmt = conn.prepare_cached(&format!(
            "SELECT key, value FROM settings WHERE key IN ({placeholders})"
        ))?;
        let rows = stmt.query_map(
            params_from_iter(profile_ids.iter().map(|id| format!("{RECENT_OPEN_PREFIX}{id}"))),
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )?;
        for row in rows {
            let (key, value) = row?;
            if let (Some(id), Ok(summary)) = (
                key.strip_prefix(RECENT_OPEN_PREFIX),
                serde_json::from_str::<ProfileOpenSummary>(&value),
            ) {
                summaries.insert(id.to_owned(), summary);
            }
        }
        Ok(summaries)
    }

    /// 读取最近活动记录（按时间倒序）
    pub fn list_activity_logs(&self, limit: usize) -> CoreResult<Vec<ActivityLogEntry>> {
        let conn = self.connect()?;
        let cap = limit.clamp(1, 200) as i64;
        let mut stmt = conn.prepare_cached(
            "SELECT id, source, action, profile_id, profile_name, success, detail, created_at
             FROM activity_logs
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![cap], |r| {
                let ok_i: i64 = r.get(5)?;
                Ok(ActivityLogEntry {
                    id: r.get(0)?,
                    source: r.get(1)?,
                    action: r.get(2)?,
                    profile_id: r.get(3)?,
                    profile_name: r.get(4)?,
                    success: ok_i != 0,
                    detail: r.get(6)?,
                    created_at: r.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 清空活动记录
    pub fn clear_activity_logs(&self) -> CoreResult<()> {
        let conn = self.connect()?;
        conn.execute("DELETE FROM activity_logs", [])?;
        Ok(())
    }

    /// 设置“关闭主窗口时最小化到托盘”开关
    pub fn set_minimize_to_tray(&self, enabled: bool) -> CoreResult<()> {
        self.set_setting("minimize_to_tray", if enabled { "true" } else { "false" })
    }
}

/// 在指定连接/事务上按当前页 UUID 集合分块（每批 250 条）批量加载账号标签，命中 `(profile_id, label_key)` 主键索引
fn load_accounts_for_profile_ids_on_conn(
    conn: &Connection,
    profile_ids: &[String],
) -> CoreResult<HashMap<String, Vec<String>>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::with_capacity(profile_ids.len());
    if profile_ids.is_empty() {
        return Ok(map);
    }
    for chunk in profile_ids.chunks(250) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT profile_id, label FROM profile_accounts WHERE profile_id IN ({placeholders}) ORDER BY rowid ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let iter = stmt.query_map(params_from_iter(chunk.iter().map(|s| s.as_str())), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for item in iter {
            let (pid, label) = item?;
            map.entry(pid).or_default().push(label);
        }
    }
    Ok(map)
}

fn map_profile_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProfileRow> {
    let locked_i: i64 = row.get(6)?;
    let pinned_i: i64 = row.get(7)?;
    let lifecycle_s: String = row.get(8)?;
    Ok(ProfileRow {
        id: row.get(0)?,
        name: row.get(1)?,
        name_key: row.get(2)?,
        notes: row.get(3)?,
        default_url: row.get(4)?,
        theme_color: row.get(5)?,
        locked: locked_i != 0,
        pinned: pinned_i != 0,
        lifecycle: ProfileLifecycle::parse(&lifecycle_s),
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
        last_opened_at: row.get(11)?,
        deleted_at: row.get(12)?,
        trash_dir_name: row.get(13)?,
    })
}

fn map_session_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    let pid: Option<i64> = row.get(2)?;
    let win_sid: Option<i64> = row.get(5)?;
    let cdp_port: Option<i64> = row.get(6)?;
    let state_s: String = row.get(7)?;
    Ok(SessionRow {
        profile_id: row.get(0)?,
        generation_id: row.get(1)?,
        pid: pid.map(|v| v as u32),
        process_created_at: row.get(3)?,
        executable_path: row.get(4)?,
        windows_session_id: win_sid.map(|v| v as u32),
        cdp_port: cdp_port.map(|v| v as u16),
        last_known_state: ProfileStatus::parse(&state_s),
        updated_at: row.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn test_db_lifecycle_notes_and_restore() {
        let tmp = std::env::temp_dir().join(format!("bn_test_{}.sqlite3", Uuid::new_v4()));
        let db = Database::open(&tmp).unwrap();

        let now = chrono::Utc::now().to_rfc3339();
        let p1 = ProfileRow {
            id: Uuid::new_v4().hyphenated().to_string(),
            name: "小红书主号".into(),
            name_key: "小红书主号".into(),
            notes: Some("绑定尾号 8821".into()),
            default_url: None,
            theme_color: Some("#E11D48".into()),
            locked: false,
            pinned: false,
            lifecycle: ProfileLifecycle::Creating,
            created_at: now.clone(),
            updated_at: now.clone(),
            last_opened_at: None,
            deleted_at: None,
            trash_dir_name: None,
        };
        let op1 = Uuid::new_v4().hyphenated().to_string();
        db.begin_create_profile(&p1, &op1).unwrap();
        db.commit_create_profile(&p1.id, &op1).unwrap();

        assert_eq!(
            db.get_profile(&p1.id).unwrap().unwrap().notes.as_deref(),
            Some("绑定尾号 8821")
        );

        let op_del = Uuid::new_v4().hyphenated().to_string();
        db.begin_delete_profile(&p1.id, &op_del, "trash/x").unwrap();
        db.commit_delete_profile(&p1.id, &op_del, Some("x")).unwrap();
        assert_eq!(db.list_deleted_profiles().unwrap().len(), 1);
        assert_eq!(
            db.get_profile(&p1.id).unwrap().unwrap().trash_dir_name.as_deref(),
            Some("x")
        );

        db.restore_deleted_profile(&p1.id, "小红书主号", "小红书主号")
            .unwrap();
        assert_eq!(db.list_active_profiles().unwrap().len(), 1);

        assert!(db.get_minimize_to_tray().unwrap());
        db.set_minimize_to_tray(false).unwrap();
        assert!(!db.get_minimize_to_tray().unwrap());

        // 测试账号标签绑定、按标签精确反查与全局唯一冲突检测
        db.replace_profile_accounts(
            &p1.id,
            &[
                ("抖音-01".into(), "抖音-01".into()),
                ("视频号-01".into(), "视频号-01".into()),
            ],
        )
        .unwrap();
        let found = db.find_active_by_account_key("抖音-01").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, p1.id);
        assert!(db
            .find_identifier_conflict("抖音-01", Some("other-id"))
            .unwrap()
            .is_some());
        assert!(db
            .find_identifier_conflict("抖音-01", Some(&p1.id))
            .unwrap()
            .is_none());

        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(tmp.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(tmp.with_extension("sqlite3-shm"));
    }

    #[test]
    fn test_task3_v7_to_v8_migration_indexes_explain_and_unicode_search() {
        let tmp = std::env::temp_dir().join(format!("bn_v7_to_v8_{}.sqlite3", Uuid::new_v4()));
        // 1. 手工构造真实 v7 数据库（无 search_notes_key 列、无 v8 索引）
        {
            let conn = Connection::open(&tmp).unwrap();
            conn.execute_batch(
                "PRAGMA foreign_keys = ON;
                 CREATE TABLE profiles (
                     id TEXT PRIMARY KEY NOT NULL,
                     name TEXT NOT NULL,
                     name_key TEXT NOT NULL,
                     notes TEXT,
                     default_url TEXT,
                     theme_color TEXT,
                     locked INTEGER NOT NULL DEFAULT 0 CHECK (locked IN (0, 1)),
                     pinned INTEGER NOT NULL DEFAULT 0,
                     lifecycle TEXT NOT NULL DEFAULT 'creating'
                         CHECK (lifecycle IN ('creating','active','deleting','deleted','purged','error')),
                     created_at TEXT NOT NULL,
                     updated_at TEXT NOT NULL,
                     last_opened_at TEXT,
                     deleted_at TEXT,
                     trash_dir_name TEXT
                 );
                 CREATE UNIQUE INDEX uq_profiles_live_name
                     ON profiles(name_key) WHERE lifecycle NOT IN ('deleted','purged');
                 CREATE TABLE profile_accounts (
                     profile_id TEXT NOT NULL REFERENCES profiles(id) ON DELETE CASCADE,
                     label TEXT NOT NULL,
                     label_key TEXT NOT NULL,
                     created_at TEXT NOT NULL,
                     PRIMARY KEY (profile_id, label_key)
                 );
                 CREATE INDEX idx_profile_accounts_label_key ON profile_accounts(label_key);
                 CREATE TABLE sessions (
                     profile_id TEXT PRIMARY KEY REFERENCES profiles(id),
                     generation_id TEXT NOT NULL,
                     pid INTEGER,
                     process_created_at TEXT,
                     executable_path TEXT,
                     windows_session_id INTEGER,
                     cdp_port INTEGER,
                     last_known_state TEXT NOT NULL,
                     updated_at TEXT NOT NULL
                 );
                 CREATE TABLE pending_operations (
                     operation_id TEXT PRIMARY KEY NOT NULL,
                     profile_id TEXT NOT NULL REFERENCES profiles(id),
                     kind TEXT NOT NULL,
                     phase TEXT NOT NULL,
                     target_path TEXT,
                     created_at TEXT NOT NULL,
                     updated_at TEXT NOT NULL,
                     last_error TEXT
                 );
                 CREATE TABLE settings (key TEXT PRIMARY KEY NOT NULL, value TEXT NOT NULL);
                 CREATE TABLE activity_logs (
                     id INTEGER PRIMARY KEY AUTOINCREMENT,
                     source TEXT NOT NULL,
                     action TEXT NOT NULL,
                     profile_id TEXT,
                     profile_name TEXT,
                     success INTEGER NOT NULL,
                     detail TEXT NOT NULL,
                     created_at TEXT NOT NULL
                 );
                 PRAGMA user_version = 7;",
            )
            .unwrap();

            let now = chrono::Utc::now().to_rfc3339();
            let id1 = "00000000-0000-4000-8000-000000000001";
            let id2 = "00000000-0000-4000-8000-000000000002";
            let id3 = "00000000-0000-4000-8000-000000000003";
            conn.execute(
                "INSERT INTO profiles (id, name, name_key, notes, locked, pinned, lifecycle, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 0, 1, 'active', ?5, ?5)",
                params![id1, "小红书－０２", "小红书-02", "VIPＡＢＣ_100%\\主备注", now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO profiles (id, name, name_key, notes, locked, pinned, lifecycle, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 1, 0, 'active', ?5, ?5)",
                params![id2, "视频号-03", "视频号-03", "普通1000折扣X1", now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO profiles (id, name, name_key, notes, locked, pinned, lifecycle, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 0, 0, 'deleted', ?5, ?5)",
                params![id3, "已删小红书-02", "已删小红书-02", "100%历史已删", now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO profile_accounts (profile_id, label, label_key, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![id1, "抖音ＡＢＣ-01", "抖音abc-01", now],
            )
            .unwrap();
        }

        // 2. 用最新版 Database::open 无损升级至 v8，校验版本号、回填及历史数据零丢失
        let db = Database::open(&tmp).unwrap();
        {
            let conn = db.connect().unwrap();
            let ver: i64 = conn
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap();
            assert_eq!(ver, CURRENT_DB_SCHEMA_VERSION);
            let notes_key: String = conn
                .query_row(
                    "SELECT search_notes_key FROM profiles WHERE id = '00000000-0000-4000-8000-000000000001'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(notes_key, "vipabc_100%\\主备注");
        }
        assert_eq!(db.count_active_profiles().unwrap(), 2);

        // 3. 验证全角/大小写 Unicode 搜索与 LIKE 特殊字符（% / _ / \）字面匹配不误命中干扰项
        let base_q = |kw: &str| ProfilePageQuery {
            page: Some(1),
            limit: Some(50),
            cursor: None,
            search: Some(kw.to_string()),
            lifecycle: Some(ProfileLifecycle::Active),
            pinned: None,
            locked: None,
            ids_filter: None,
            sort: ProfileSortOrder::UuidAsc,
            include_total: true,
        };
        let r_fullwidth = db.query_profiles_page(&base_q("小红书-02")).unwrap();
        assert_eq!(r_fullwidth.items.len(), 1);
        assert_eq!(r_fullwidth.items[0].id, "00000000-0000-4000-8000-000000000001");

        let r_notes_nfkc = db.query_profiles_page(&base_q("vipabc")).unwrap();
        assert_eq!(r_notes_nfkc.items.len(), 1);
        assert_eq!(r_notes_nfkc.items[0].id, "00000000-0000-4000-8000-000000000001");

        let r_acc_nfkc = db.query_profiles_page(&base_q("抖音ABC")).unwrap();
        assert_eq!(r_acc_nfkc.items.len(), 1);
        assert_eq!(r_acc_nfkc.accounts_by_profile["00000000-0000-4000-8000-000000000001"], vec!["抖音ＡＢＣ-01"]);

        // 搜字面 100% 必须只命中含字面 100% 的 id1，绝不误命中含 1000 的 id2
        let r_pct = db.query_profiles_page(&base_q("100%")).unwrap();
        assert_eq!(r_pct.items.len(), 1);
        assert_eq!(r_pct.items[0].id, "00000000-0000-4000-8000-000000000001");

        // 搜字面 _100 必须只命中含下划线的 id1，绝不误命中普通字符
        let r_underscore = db.query_profiles_page(&base_q("_100")).unwrap();
        assert_eq!(r_underscore.items.len(), 1);
        assert_eq!(r_underscore.items[0].id, "00000000-0000-4000-8000-000000000001");

        // 搜字面反斜杠 \ 必须准确转义命中
        let r_backslash = db.query_profiles_page(&base_q("\\主备注")).unwrap();
        assert_eq!(r_backslash.items.len(), 1);
        assert_eq!(r_backslash.items[0].id, "00000000-0000-4000-8000-000000000001");

        // 4. EXPLAIN QUERY PLAN 断言关键查询命中精准索引且无 TEMP B-TREE 排序
        let explain = |sql: &str| -> String {
            let conn = db.connect().unwrap();
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            let lines: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(3))
                .unwrap()
                .filter_map(Result::ok)
                .collect();
            lines.join(" | ")
        };

        let plan_cli_page = explain(
            "SELECT id, name FROM profiles WHERE lifecycle = 'active' ORDER BY id ASC LIMIT 50 OFFSET 0",
        );
        assert!(
            plan_cli_page.contains("idx_profiles_lifecycle_id") && !plan_cli_page.contains("TEMP B-TREE"),
            "CLI 分页查询应命中 idx_profiles_lifecycle_id 且无 TEMP B-TREE，实际计划：{plan_cli_page}"
        );

        let plan_cli_cursor = explain(
            "SELECT id, name FROM profiles WHERE lifecycle = 'active' AND id > '00000000-0000-4000-8000-000000000001' ORDER BY id ASC LIMIT 50",
        );
        assert!(
            plan_cli_cursor.contains("idx_profiles_lifecycle_id") && !plan_cli_cursor.contains("TEMP B-TREE"),
            "CLI 游标翻页应命中 idx_profiles_lifecycle_id 且无 TEMP B-TREE，实际计划：{plan_cli_cursor}"
        );

        let plan_gui_sort = explain(
            "SELECT id, name FROM profiles WHERE lifecycle NOT IN ('deleted','purged') ORDER BY pinned DESC, COALESCE(last_opened_at, created_at) DESC, created_at DESC, id ASC",
        );
        assert!(
            plan_gui_sort.contains("idx_profiles_live_sort") && !plan_gui_sort.contains("TEMP B-TREE"),
            "GUI 存活列表排序应命中 idx_profiles_live_sort 且无 TEMP B-TREE，实际计划：{plan_gui_sort}"
        );

        let plan_active_recent = explain(
            "SELECT id, name FROM profiles WHERE lifecycle NOT IN ('deleted','purged') AND +lifecycle = 'active' ORDER BY pinned DESC, COALESCE(last_opened_at, created_at) DESC, created_at DESC, id ASC",
        );
        assert!(
            plan_active_recent.contains("idx_profiles_live_sort") && !plan_active_recent.contains("TEMP B-TREE"),
            "Active+PinnedRecentDesc 查询应命中 idx_profiles_live_sort 且无 TEMP B-TREE，实际计划：{plan_active_recent}"
        );

        let plan_pending = explain(
            "SELECT last_error FROM pending_operations WHERE profile_id = '00000000-0000-4000-8000-000000000001' AND last_error IS NOT NULL ORDER BY updated_at DESC LIMIT 1",
        );
        assert!(
            plan_pending.contains("idx_pending_operations_profile_updated"),
            "故障日志查询应命中 idx_pending_operations_profile_updated，实际计划：{plan_pending}"
        );

        // 与真实 load_accounts_for_profile_ids_on_conn 逐字一致的 SQL（包含 ORDER BY rowid ASC）
        let plan_batch_acc = explain(
            "SELECT profile_id, label FROM profile_accounts WHERE profile_id IN ('00000000-0000-4000-8000-000000000001', '00000000-0000-4000-8000-000000000002') ORDER BY rowid ASC",
        );
        assert!(
            plan_batch_acc.contains("SEARCH profile_accounts USING") && !plan_batch_acc.contains("SCAN profile_accounts"),
            "批量标签加载（含 ORDER BY rowid ASC）必须走主键索引 SEARCH 绝不退化为全表 SCAN，实际计划：{plan_batch_acc}"
        );

        // 验证不会创建永远无法命中的僵尸索引 idx_profiles_locked_id
        {
            let conn = db.connect().unwrap();
            let zombie_cnt: i64 = conn
                .query_row(
                    "SELECT COUNT(1) FROM sqlite_master WHERE type='index' AND name='idx_profiles_locked_id'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(zombie_cnt, 0, "不得存在无法命中的僵尸索引 idx_profiles_locked_id");
        }

        // 5. 纯只读脱机接口对 v8 数据库仍 100% 兼容
        let (offline_rows, offline_acc) = Database::read_offline_live_profiles(&tmp).unwrap();
        assert_eq!(offline_rows.len(), 2);
        assert_eq!(offline_acc["00000000-0000-4000-8000-000000000001"], vec!["抖音ＡＢＣ-01"]);

        drop(db);
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(tmp.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(tmp.with_extension("sqlite3-shm"));
    }

    #[test]
    fn test_task3_v1_with_data_to_v8_migration_and_edge_guards() {
        let tmp = std::env::temp_dir().join(format!("bn_v1_to_v8_{}.sqlite3", Uuid::new_v4()));
        let now = chrono::Utc::now().to_rfc3339();
        let id1 = "00000000-0000-4000-8000-000000000101";
        let id2 = "00000000-0000-4000-8000-000000000102";

        // 1. 使用真实 INIT_SQL 构造含历史数据的 v1 数据库（缺 notes / pinned / trash_dir_name / search_notes_key / profile_accounts）
        {
            let conn = Connection::open(&tmp).unwrap();
            conn.execute_batch(INIT_SQL).unwrap();
            conn.execute(
                "INSERT INTO profiles (id, name, name_key, locked, lifecycle, created_at, updated_at)
                 VALUES (?1, '历史环境-01', '历史环境-01', 0, 'active', ?2, ?2)",
                params![id1, now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO profiles (id, name, name_key, locked, lifecycle, created_at, updated_at)
                 VALUES (?1, '历史环境-02', '历史环境-02', 1, 'active', ?2, ?2)",
                params![id2, now],
            )
            .unwrap();
        }

        // 2. 全链 v1 -> v8 无损升级并校验历史数据零丢失、notes IS NULL 搜索正常
        let db = Database::open(&tmp).unwrap();
        assert_eq!(db.count_active_profiles().unwrap(), 2);
        let res_null_notes = db
            .query_profiles_page(&ProfilePageQuery {
                page: Some(1),
                limit: Some(10),
                cursor: None,
                search: Some("历史环境".into()),
                lifecycle: Some(ProfileLifecycle::Active),
                pinned: None,
                locked: None,
            ids_filter: None,
                sort: ProfileSortOrder::UuidAsc,
                include_total: true,
            })
            .unwrap();
        assert_eq!(res_null_notes.items.len(), 2);
        assert_eq!(res_null_notes.total, Some(2));

        // 3. Critical 边界防护：超大 page 绝不溢出回绕负 OFFSET 返回首页，而应安全返回空页并保留 total
        let huge_page = db
            .query_profiles_page(&ProfilePageQuery {
                page: Some(usize::MAX),
                limit: Some(100),
                cursor: None,
                search: None,
                lifecycle: Some(ProfileLifecycle::Active),
                pinned: None,
                locked: None,
            ids_filter: None,
                sort: ProfileSortOrder::UuidAsc,
                include_total: true,
            })
            .unwrap();
        assert!(huge_page.items.is_empty(), "超大 page 不得回绕负 OFFSET 返回首页");
        assert!(!huge_page.has_more);
        assert_eq!(huge_page.total, Some(2));

        // 4. limit = Some(usize::MAX)、limit = Some(0)、page = Some(0) 均明确报 InvalidArgument
        assert_eq!(
            db.query_profiles_page(&ProfilePageQuery {
                page: Some(1),
                limit: Some(usize::MAX),
                cursor: None,
                search: None,
                lifecycle: Some(ProfileLifecycle::Active),
                pinned: None,
                locked: None,
            ids_filter: None,
                sort: ProfileSortOrder::UuidAsc,
                include_total: false,
            })
            .unwrap_err()
            .code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            db.query_profiles_page(&ProfilePageQuery {
                page: Some(1),
                limit: Some(0),
                cursor: None,
                search: None,
                lifecycle: Some(ProfileLifecycle::Active),
                pinned: None,
                locked: None,
            ids_filter: None,
                sort: ProfileSortOrder::UuidAsc,
                include_total: false,
            })
            .unwrap_err()
            .code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            db.query_profiles_page(&ProfilePageQuery {
                page: Some(0),
                limit: Some(10),
                cursor: None,
                search: None,
                lifecycle: Some(ProfileLifecycle::Active),
                pinned: None,
                locked: None,
            ids_filter: None,
                sort: ProfileSortOrder::UuidAsc,
                include_total: false,
            })
            .unwrap_err()
            .code,
            ErrorCode::InvalidArgument
        );

        // 5. PinnedRecentDesc 不返回 next_cursor 且拒绝传入 cursor（杜绝翻页死循环）
        let pinned_page = db
            .query_profiles_page(&ProfilePageQuery {
                page: None,
                limit: Some(1),
                cursor: None,
                search: None,
                lifecycle: None,
                pinned: None,
                locked: None,
            ids_filter: None,
                sort: ProfileSortOrder::PinnedRecentDesc,
                include_total: true,
            })
            .unwrap();
        assert_eq!(pinned_page.items.len(), 1);
        assert!(pinned_page.has_more);
        assert!(
            pinned_page.next_cursor.is_none(),
            "PinnedRecentDesc 模式下不得返回无意义的 next_cursor"
        );
        assert_eq!(
            db.query_profiles_page(&ProfilePageQuery {
                page: None,
                limit: Some(1),
                cursor: Some(id1.into()),
                search: None,
                lifecycle: None,
                pinned: None,
                locked: None,
            ids_filter: None,
                sort: ProfileSortOrder::PinnedRecentDesc,
                include_total: false,
            })
            .unwrap_err()
            .code,
            ErrorCode::InvalidArgument
        );

        // 6. 超长 search（30,000 个 %）在 SQL 之前被拦截为 InvalidArgument，绝不报 StorageError
        let huge_search = "%".repeat(30_000);
        assert_eq!(
            db.query_profiles_page(&ProfilePageQuery {
                page: Some(1),
                limit: Some(10),
                cursor: None,
                search: Some(huge_search),
                lifecycle: Some(ProfileLifecycle::Active),
                pinned: None,
                locked: None,
            ids_filter: None,
                sort: ProfileSortOrder::UuidAsc,
                include_total: false,
            })
            .unwrap_err()
            .code,
            ErrorCode::InvalidArgument
        );

        drop(db);
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(tmp.with_extension("sqlite3-wal"));
        let _ = std::fs::remove_file(tmp.with_extension("sqlite3-shm"));
    }
}
