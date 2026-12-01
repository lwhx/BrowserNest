//! 元数据库备份 / 缺库恢复回归测试（独立文件，避免扩大 storage.rs 内联测试块）
use super::*;
use crate::db::Database;
use rusqlite::params;

const TEST_INSTALLATION_ID: &str = "11111111-1111-4111-8111-111111111111";

fn make_storage(base: &Path) -> VerifiedStorage {
    let app_data = base.join("app_data");
    let data_root = base.join("data_root");
    fs::create_dir_all(&app_data).unwrap();
    let marker = RootMarker {
        schema_version: LOCATOR_SCHEMA_VERSION,
        installation_id: TEST_INSTALLATION_ID.to_string(),
        created_at: chrono::Utc::now().to_rfc3339(),
    };
    fs::create_dir_all(&data_root).unwrap();
    fs::write(data_root.join(ROOT_MARKER_FILE), serde_json::to_string_pretty(&marker).unwrap()).unwrap();
    let vol = inspect_volume_for_path(&data_root).unwrap();
    let storage = VerifiedStorage {
        app_data_dir: app_data,
        locator: StorageLocator {
            schema_version: LOCATOR_SCHEMA_VERSION,
            installation_id: TEST_INSTALLATION_ID.to_string(),
            data_root: data_root.to_string_lossy().to_string(),
            volume_guid: vol.volume_guid,
            volume_serial: vol.volume_serial,
        },
        data_root,
    };
    commit_storage_locator(&storage).unwrap();
    storage
}

fn seed_profile(db: &Database, name: &str) -> String {
    let now = chrono::Utc::now().to_rfc3339();
    let id = Uuid::new_v4().hyphenated().to_string();
    let row = crate::db::ProfileRow {
        id: id.clone(),
        name: name.into(),
        name_key: name.into(),
        notes: Some("backup-regression".into()),
        default_url: None,
        theme_color: None,
        locked: false,
        pinned: false,
        lifecycle: browsernest_protocol::ProfileLifecycle::Creating,
        created_at: now.clone(),
        updated_at: now,
        last_opened_at: None,
        deleted_at: None,
        trash_dir_name: None,
    };
    let op = Uuid::new_v4().to_string();
    db.begin_create_profile(&row, &op).unwrap();
    db.commit_create_profile(&id, &op).unwrap();
    id
}

fn write_valid_backup(storage: &VerifiedStorage, profile_id: &str) -> PathBuf {
    let db = Database::open_existing(&storage.db_path()).unwrap();
    db.set_profile_pinned(profile_id, true).unwrap();
    let conn = db.connect().unwrap();
    backup_metadata_db(storage, &conn).unwrap()
}

#[test]
fn metadata_backup_is_consistent_and_missing_db_is_restorable_offline() {
    let base = std::env::temp_dir().join(format!("bn-db-backup-{}", Uuid::new_v4()));
    let storage = make_storage(&base);
    let db = Database::open(&storage.db_path()).unwrap();
    db.set_setting("storage_installation_id", TEST_INSTALLATION_ID).unwrap();
    let profile_id = seed_profile(&db, "备份环境");
    drop(db);

    // 1. 备份通过 SQLite 一致性操作生成，含 WAL 内已提交数据，并通过 quick_check 与身份校验
    let backup = write_valid_backup(&storage, &profile_id);
    assert!(backup.is_file());
    let snapshot = Database::open_read_only(&backup).unwrap();
    assert!(Database::read_setting(&snapshot, "storage_installation_id").unwrap().as_deref() == Some(TEST_INSTALLATION_ID));
    drop(snapshot);
    let pinned: i64 = rusqlite::Connection::open(&backup).unwrap()
        .query_row("SELECT pinned FROM profiles WHERE id = ?1", params![profile_id], |r| r.get(0)).unwrap();
    assert_eq!(pinned, 1);

    // 2. 元数据库丢失：定位记录仍在时必须返回可恢复错误，且绝不自动新建空库
    fs::remove_file(storage.db_path()).unwrap();
    let err = load_configured_storage(&storage.app_data_dir).unwrap_err();
    assert_eq!(err.code, ErrorCode::StorageUnavailable);
    assert!(!storage.db_path().exists());

    let prefs = storage.profile_user_data_dir(&profile_id).join("Default");
    fs::create_dir_all(&prefs).unwrap();
    fs::write(prefs.join("Preferences"), b"{}").unwrap();
    let restored = restore_missing_metadata_db(&storage.app_data_dir, &backup).unwrap();
    assert_eq!(restored.locator.installation_id, TEST_INSTALLATION_ID);
    let db = Database::open_existing(&storage.db_path()).unwrap();
    assert!(db.get_profile(&profile_id).unwrap().unwrap().pinned);
    assert_eq!(db.list_live_profiles().unwrap().len(), 1);
    drop(db);
    assert!(crate::CoreManager::new(storage.clone()).is_ok());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn metadata_restore_refuses_active_db_mismatched_identity_and_unverified_sources() {
    let base = std::env::temp_dir().join(format!("bn-db-restore-guard-{}", Uuid::new_v4()));
    let storage = make_storage(&base);
    let db = Database::open(&storage.db_path()).unwrap();
    db.set_setting("storage_installation_id", TEST_INSTALLATION_ID).unwrap();
    let profile_id = seed_profile(&db, "守卫环境");
    drop(db);
    let backup = write_valid_backup(&storage, &profile_id);

    // 1. 现有活动数据库在场时绝不覆盖
    let err = restore_missing_metadata_db(&storage.app_data_dir, &backup).unwrap_err();
    assert_eq!(err.code, ErrorCode::StorageError);
    let db = Database::open_existing(&storage.db_path()).unwrap();
    assert_eq!(db.list_live_profiles().unwrap().len(), 1);
    drop(db);

    // 2. 身份不一致的备份拒绝恢复
    fs::remove_file(storage.db_path()).unwrap();
    let foreign = storage.app_data_dir.join("foreign.sqlite3");
    fs::copy(&backup, &foreign).unwrap();
    let conn = rusqlite::Connection::open(&foreign).unwrap();
    conn.execute("UPDATE settings SET value = 'other-installation' WHERE key = 'storage_installation_id'", []).unwrap();
    drop(conn);
    let err = restore_missing_metadata_db(&storage.app_data_dir, &foreign).unwrap_err();
    assert_eq!(err.code, ErrorCode::StorageIdMismatch);
    assert!(!storage.db_path().exists());

    // 3. 未通过完整性校验的来源拒绝恢复
    let truncated = storage.app_data_dir.join("truncated.sqlite3");
    let bytes = fs::read(&backup).unwrap();
    fs::write(&truncated, &bytes[..bytes.len() / 2]).unwrap();
    let err = restore_missing_metadata_db(&storage.app_data_dir, &truncated).unwrap_err();
    assert!(matches!(err.code, ErrorCode::StorageError | ErrorCode::StorageIdMismatch));
    assert!(!storage.db_path().exists());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn fresh_setup_creates_bound_metadata_db_but_orphan_root_is_rejected() {
    let base = std::env::temp_dir().join(format!("bn-db-fresh-{}", Uuid::new_v4()));
    let app_data = base.join("app_data");
    fs::create_dir_all(&app_data).unwrap();
    let root = base.join("root");
    fs::create_dir_all(&root).unwrap();

    // 1. 合法首次配置：无定位记录、无根标识、无数据库 → 创建绑定新身份的元数据库
    let storage = prepare_validated_data_root(&root, test_volume(&root), &app_data, false).unwrap();
    assert!(storage.db_path().is_file());
    let db = Database::open_existing(&storage.db_path()).unwrap();
    assert_eq!(db.get_setting("storage_installation_id").unwrap().as_deref(), Some(storage.locator.installation_id.as_str()));
    assert_eq!(db.list_live_profiles().unwrap().len(), 0);
    drop(db);

    // 2. 元数据库丢失但数据根保留（模拟误删 data\browsernest.sqlite3）：重定位必须拒绝，不得新建空库
    fs::remove_file(storage.db_path()).unwrap();
    let err = prepare_validated_data_root(&root, test_volume(&root), &app_data, true).unwrap_err();
    assert_eq!(err.code, ErrorCode::StorageUnavailable);
    assert!(!storage.db_path().exists());

    // 3. 旧版根目录内数据库迁移：data 库缺失但根内有旧库 → 通过 SQLite 快照迁移并保留身份
    fs::remove_file(storage.db_path()).ok();
    let legacy_root = base.join("legacy_root");
    fs::create_dir_all(&legacy_root).unwrap();
    let marker = RootMarker { schema_version: 2, installation_id: "legacy-inst".to_string(), created_at: "x".into() };
    fs::write(legacy_root.join(ROOT_MARKER_FILE), serde_json::to_string_pretty(&marker).unwrap()).unwrap();
    let legacy = rusqlite::Connection::open(legacy_root.join("browsernest.sqlite3")).unwrap();
    legacy.execute_batch(include_str!("../../../migrations/0001_init.sql")).unwrap();
    legacy.execute_batch("CREATE TABLE sample(value TEXT); INSERT INTO sample VALUES ('LEGACY');").unwrap();
    drop(legacy);
    let storage = prepare_validated_data_root(&legacy_root, test_volume(&legacy_root), &app_data, true).unwrap();
    assert_eq!(storage.locator.installation_id, "legacy-inst");
    let value: String = rusqlite::Connection::open(storage.db_path()).unwrap().query_row("SELECT value FROM sample", [], |r| r.get(0)).unwrap();
    assert_eq!(value, "LEGACY");
    assert!(legacy_root.join("browsernest.sqlite3").exists());

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn rebind_converts_legacy_absolute_trash_targets_and_requires_complete_root() {
    let base = std::env::temp_dir().join(format!("bn-db-rebind-{}", Uuid::new_v4()));
    let app_data = base.join("app_data");
    fs::create_dir_all(&app_data).unwrap();
    let root = base.join("root");
    let storage = prepare_validated_data_root(&root, test_volume(&root), &app_data, false).unwrap();
    let db = Database::open_existing(&storage.db_path()).unwrap();
    let profile_id = seed_profile(&db, "重绑定环境");
    commit_storage_locator(&storage).unwrap();
    let user_data = storage.profile_user_data_dir(&profile_id);
    fs::create_dir_all(user_data.join("Default")).unwrap();
    fs::write(user_data.join("Default").join("Preferences"), b"{}").unwrap();
    // 旧版绝对路径回收目标（指向已经离线的旧磁盘）
    let op = Uuid::new_v4().to_string();
    let old_target = storage.profile_trash_dir(&profile_id);
    db.begin_delete_profile(&profile_id, &op, &old_target.to_string_lossy()).unwrap();
    drop(db);

    // 1. 候选根缺少环境目录：预检只读拒绝，不创建任何目录
    let incomplete = base.join("incomplete");
    fs::create_dir_all(&incomplete).unwrap();
    let err = preflight_rebind_validated_candidate(&incomplete, false, &app_data).err().unwrap();
    assert_eq!(err.code, ErrorCode::StorageIdMismatch);
    assert_eq!(fs::read_dir(&incomplete).unwrap().count(), 0, "预检不得写入候选目录");

    // 2. 完整副本：预检通过并把绝对目标换算为当前根下的相对身份
    let relocated = base.join("relocated");
    copy_dir_all(&root, &relocated).unwrap();
    fs::rename(relocated.join("profiles").join(&profile_id), relocated.join("trash").join(&profile_id)).unwrap();
    fs::rename(&root, base.join("unplugged")).unwrap();
    preflight_rebind_validated_candidate(&relocated, true, &app_data).unwrap();
    let storage = prepare_validated_data_root(&relocated, test_volume(&relocated), &app_data, true).unwrap();
    let db = Database::open_existing(&storage.db_path()).unwrap();
    let ops = db.list_pending_operations().unwrap();
    assert_eq!(ops[0].target_path.as_deref(), Some(profile_id.as_str()));

    let _ = fs::remove_dir_all(&base);
}

fn test_volume(root: &Path) -> VolumeIdentity {
    fs::create_dir_all(root).unwrap();
    inspect_volume_for_path(root).unwrap()
}

fn copy_dir_all(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() { copy_dir_all(&entry.path(), &target)?; } else { fs::copy(entry.path(), target)?; }
    }
    Ok(())
}
