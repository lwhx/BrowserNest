//! SQLite 数据库连接、版本化迁移、环境记录与未决操作持久化管理。

use crate::error::{CoreError, CoreResult};
use browsernest_protocol::{
    ActivityLogEntry, ErrorCode, ProfileLifecycle, ProfileStatus, DEFAULT_CDP_PORT,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// 初始化迁移脚本（编译期嵌入）
const INIT_SQL: &str = include_str!("../../../migrations/0001_init.sql");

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

/// 当前核心支持的最高 SQLite Schema 版本（拒绝降级打开更高版本的数据库以防损坏，Bug 13）
pub const CURRENT_DB_SCHEMA_VERSION: i64 = 7;

/// SQLite 仓储封装（复用单一已初始化 PRAGMA 的持久化长连接，避免高频开关文件句柄与重复解析 schema）
pub struct Database {
    conn: Mutex<Connection>,
}

impl Database {
    /// 打开并初始化数据库（支持无损顺序升级，拒绝打开高于当前支持版本的数据库）
    pub fn open(db_path: &Path) -> CoreResult<Self> {
        let conn = Connection::open(db_path)?;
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
        Ok(Self {
            conn: Mutex::new(conn),
        })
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

    /// 列出所有未删除且未永久清除的环境（置顶优先，其次按最近打开与创建时间排序）
    pub fn list_live_profiles(&self) -> CoreResult<Vec<ProfileRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, name, name_key, notes, default_url, theme_color, locked, pinned, lifecycle,
                    created_at, updated_at, last_opened_at, deleted_at, trash_dir_name
             FROM profiles
             WHERE lifecycle NOT IN ('deleted','purged')
             ORDER BY pinned DESC, COALESCE(last_opened_at, created_at) DESC, created_at DESC",
        )?;
        let rows = stmt
            .query_map([], map_profile_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 仅列出处于 `active` 生命周期的活动环境
    pub fn list_active_profiles(&self) -> CoreResult<Vec<ProfileRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT id, name, name_key, notes, default_url, theme_color, locked, pinned, lifecycle,
                    created_at, updated_at, last_opened_at, deleted_at, trash_dir_name
             FROM profiles
             WHERE lifecycle = 'active'
             ORDER BY pinned DESC, COALESCE(last_opened_at, created_at) DESC, created_at DESC",
        )?;
        let rows = stmt
            .query_map([], map_profile_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 列出全部已移入回收站的 `deleted` 环境记录
    pub fn list_deleted_profiles(&self) -> CoreResult<Vec<ProfileRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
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
        let row = conn
            .query_row(
                "SELECT id, name, name_key, notes, default_url, theme_color, locked, pinned, lifecycle,
                        created_at, updated_at, last_opened_at, deleted_at, trash_dir_name
                 FROM profiles
                 WHERE id = ?1",
                params![id],
                map_profile_row,
            )
            .optional()?;
        Ok(row)
    }

    /// 按规范化 `name_key` 精确查询活动环境（通过主名称）
    pub fn find_active_by_name_key(&self, name_key: &str) -> CoreResult<Vec<ProfileRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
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
        let mut stmt = conn.prepare(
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
        let mut stmt = conn.prepare(
            "SELECT label FROM profile_accounts WHERE profile_id = ?1 ORDER BY rowid ASC",
        )?;
        let rows = stmt
            .query_map(params![profile_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// 一次性读取全部活动/未删除环境的账号标签映射
    pub fn list_all_accounts_map(&self) -> CoreResult<std::collections::HashMap<String, Vec<String>>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT profile_id, label FROM profile_accounts ORDER BY rowid ASC",
        )?;
        let mut map: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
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
                .query_row(
                    "SELECT name FROM profiles WHERE name_key = ?1 AND lifecycle NOT IN ('deleted','purged') AND id <> ?2 LIMIT 1",
                    params![key, ex],
                    |r| r.get(0),
                )
                .optional()?,
            None => conn
                .query_row(
                    "SELECT name FROM profiles WHERE name_key = ?1 AND lifecycle NOT IN ('deleted','purged') LIMIT 1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()?,
        };
        if conflict_name.is_some() {
            return Ok(conflict_name);
        }

        let conflict_account: Option<String> = match exclude_profile_id {
            Some(ex) => conn
                .query_row(
                    "SELECT p.name
                     FROM profile_accounts a
                     INNER JOIN profiles p ON p.id = a.profile_id
                     WHERE a.label_key = ?1 AND p.lifecycle NOT IN ('deleted','purged') AND p.id <> ?2
                     LIMIT 1",
                    params![key, ex],
                    |r| r.get(0),
                )
                .optional()?,
            None => conn
                .query_row(
                    "SELECT p.name
                     FROM profile_accounts a
                     INNER JOIN profiles p ON p.id = a.profile_id
                     WHERE a.label_key = ?1 AND p.lifecycle NOT IN ('deleted','purged')
                     LIMIT 1",
                    params![key],
                    |r| r.get(0),
                )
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
            Some(ex) => conn.query_row(
                "SELECT COUNT(1) FROM profiles WHERE name_key = ?1 AND lifecycle NOT IN ('deleted','purged') AND id <> ?2",
                params![name_key, ex],
                |r| r.get(0),
            )?,
            None => conn.query_row(
                "SELECT COUNT(1) FROM profiles WHERE name_key = ?1 AND lifecycle NOT IN ('deleted','purged')",
                params![name_key],
                |r| r.get(0),
            )?,
        };
        Ok(count > 0)
    }

    /// 阶段 1（新建）：事务写入 creating 状态与 create intent
    pub fn begin_create_profile(&self, row: &ProfileRow, operation_id: &str) -> CoreResult<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO profiles (
                id, name, name_key, notes, default_url, theme_color, locked, lifecycle,
                created_at, updated_at, last_opened_at, deleted_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'creating', ?8, ?9, NULL, NULL)",
            params![
                row.id,
                row.name,
                row.name_key,
                row.notes,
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

    /// 查询指定环境的未决操作记录（用于精确判断故障来源）
    pub fn list_pending_operations_for_profile(
        &self,
        profile_id: &str,
    ) -> CoreResult<Vec<PendingOperationRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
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

    /// Update profile metadata and account labels in one transaction.
    #[allow(clippy::too_many_arguments)]
    pub fn update_profile_and_accounts(&self, id: &str, name: &str, name_key: &str, notes: Option<&str>, theme_color: Option<&str>, locked: bool, accounts: &[(String, String)]) -> CoreResult<()> {
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        let now = chrono::Utc::now().to_rfc3339();
        let changed = tx.execute("UPDATE profiles SET name=?1, name_key=?2, notes=?3, theme_color=?4, locked=?5, updated_at=?6 WHERE id=?7 AND lifecycle NOT IN ('deleted','purged')", params![name, name_key, notes, theme_color, if locked {1} else {0}, now, id])?;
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

    /// 更新环境元数据（名称、备注、主题色、锁定状态）
    pub fn update_profile_meta(
        &self,
        id: &str,
        name: &str,
        name_key: &str,
        notes: Option<&str>,
        theme_color: Option<&str>,
        locked: bool,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.connect()?;
        let changed = conn
            .execute(
                "UPDATE profiles
             SET name = ?1, name_key = ?2, notes = ?3, theme_color = ?4, locked = ?5, updated_at = ?6
             WHERE id = ?7 AND lifecycle NOT IN ('deleted','purged')",
                params![
                    name,
                    name_key,
                    notes,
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

    /// 彻底清理回收站目录后，将生命周期转为不可逆终态 `purged`、清空 `trash_dir_name` 并同步清理残留 `pending_operations`
    pub fn mark_profile_purged(&self, profile_id: &str) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let mut conn = self.connect()?;
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE profiles
             SET lifecycle = 'purged', trash_dir_name = NULL, updated_at = ?1
             WHERE id = ?2 AND lifecycle = 'deleted'",
            params![now, profile_id],
        )?;
        tx.execute(
            "DELETE FROM pending_operations WHERE profile_id = ?1",
            params![profile_id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// 独立原子切换防误删保护锁状态（不覆盖名称、备注或账号标签，Bug 23）
    pub fn set_profile_locked(&self, profile_id: &str, locked: bool) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let conn = self.connect()?;
        let changed = conn.execute(
            "UPDATE profiles SET locked = ?1, updated_at = ?2 WHERE id = ?3 AND lifecycle NOT IN ('deleted','purged')",
            params![if locked { 1 } else { 0 }, now, profile_id],
        )?;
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
        conn.execute(
            "UPDATE profiles SET last_opened_at = ?1, updated_at = ?1 WHERE id = ?2",
            params![now, profile_id],
        )?;
        Ok(())
    }

    /// 读取指定环境的会话快照
    pub fn get_session(&self, profile_id: &str) -> CoreResult<Option<SessionRow>> {
        let conn = self.connect()?;
        let row = conn
            .query_row(
                "SELECT profile_id, generation_id, pid, process_created_at, executable_path,
                        windows_session_id, cdp_port, last_known_state, updated_at
                 FROM sessions
                 WHERE profile_id = ?1",
                params![profile_id],
                map_session_row,
            )
            .optional()?;
        Ok(row)
    }

    /// 一次性批量读取全部环境的会话快照（供 RuntimeMonitor 单次采集使用，彻底消除 N+1 查询）
    pub fn list_all_sessions_map(&self) -> CoreResult<std::collections::HashMap<String, SessionRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
            "SELECT profile_id, generation_id, pid, process_created_at, executable_path,
                    windows_session_id, cdp_port, last_known_state, updated_at
             FROM sessions",
        )?;
        let rows = stmt.query_map([], map_session_row)?;
        let mut map = std::collections::HashMap::new();
        for item in rows {
            let s = item?;
            map.insert(s.profile_id.clone(), s);
        }
        Ok(map)
    }

    /// 仅读取存活环境的最小字段集合（id、lifecycle），供 RuntimeMonitor 轻量关联进程索引
    pub fn list_live_profile_identities(&self) -> CoreResult<Vec<(String, ProfileLifecycle)>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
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
        conn.execute(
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
            params![
                session.profile_id,
                session.generation_id,
                session.pid.map(|v| v as i64),
                session.process_created_at,
                session.executable_path,
                session.windows_session_id.map(|v| v as i64),
                session.cdp_port.map(|v| v as i64),
                session.last_known_state.as_str(),
                session.updated_at,
            ],
        )?;
        Ok(())
    }

    /// 列出全部未完成的文件操作
    pub fn list_pending_operations(&self) -> CoreResult<Vec<PendingOperationRow>> {
        let conn = self.connect()?;
        let mut stmt = conn.prepare(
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

    /// 查询某环境最近一次挂起操作的非空错误信息
    pub fn get_latest_error_for_profile(&self, profile_id: &str) -> CoreResult<Option<String>> {
        let conn = self.connect()?;
        let err = conn
            .query_row(
                "SELECT last_error FROM pending_operations WHERE profile_id = ?1 AND last_error IS NOT NULL ORDER BY updated_at DESC LIMIT 1",
                params![profile_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        Ok(err)
    }

    /// 读取设置项
    pub fn get_setting(&self, key: &str) -> CoreResult<Option<String>> {
        let conn = self.connect()?;
        let val = conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![key],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(val)
    }

    /// 写入设置项
    pub fn set_setting(&self, key: &str, value: &str) -> CoreResult<()> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// 获取已配置的本地 CDP 端口（默认 9222）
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
        let changed = conn.execute(
            "UPDATE profiles SET pinned = ?1, updated_at = ?2 WHERE id = ?3 AND lifecycle NOT IN ('deleted','purged')",
            params![if pinned { 1 } else { 0 }, now, id],
        )?;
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
        let conn = self.connect()?;
        conn.execute(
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
        let _ = conn.execute(
            "DELETE FROM activity_logs WHERE id NOT IN (SELECT id FROM activity_logs ORDER BY id DESC LIMIT 200)",
            [],
        );
        Ok(())
    }

    /// 读取最近活动记录（按时间倒序）
    pub fn list_activity_logs(&self, limit: usize) -> CoreResult<Vec<ActivityLogEntry>> {
        let conn = self.connect()?;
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
}
