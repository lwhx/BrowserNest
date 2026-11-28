-- BrowserNest V2.0 初始化数据库结构
-- 运行时连接必须开启外键、WAL 模式与内存临时存储

PRAGMA foreign_keys = ON;
PRAGMA journal_mode = WAL;
PRAGMA busy_timeout = 5000;
PRAGMA temp_store = MEMORY;

CREATE TABLE IF NOT EXISTS profiles (
    id TEXT PRIMARY KEY NOT NULL,
    name TEXT NOT NULL,
    name_key TEXT NOT NULL,
    default_url TEXT,
    theme_color TEXT,
    locked INTEGER NOT NULL DEFAULT 0 CHECK (locked IN (0, 1)),
    lifecycle TEXT NOT NULL DEFAULT 'creating'
        CHECK (lifecycle IN ('creating','active','deleting','deleted','purged','error')),
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    last_opened_at TEXT,
    deleted_at TEXT
);

CREATE UNIQUE INDEX IF NOT EXISTS uq_profiles_live_name
    ON profiles(name_key) WHERE lifecycle NOT IN ('deleted','purged');

CREATE TABLE IF NOT EXISTS sessions (
    profile_id TEXT PRIMARY KEY REFERENCES profiles(id),
    generation_id TEXT NOT NULL,
    pid INTEGER,
    process_created_at TEXT,
    executable_path TEXT,
    windows_session_id INTEGER,
    cdp_port INTEGER,
    last_known_state TEXT NOT NULL CHECK (last_known_state IN
        ('stopped','starting','running','background','unknown','error')),
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS pending_operations (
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

CREATE TABLE IF NOT EXISTS settings (
    key TEXT PRIMARY KEY NOT NULL,
    value TEXT NOT NULL
);

PRAGMA user_version = 1;
