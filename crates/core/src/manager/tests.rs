    use super::*;

    #[test]
    fn test_offline_read_existing_data_db_without_storage_config() {
        let app_data = std::env::temp_dir().join(format!("bn-offline-read-{}", Uuid::new_v4()));
        fs::create_dir_all(&app_data).unwrap();

        // 1. 尚无数据库文件时：脱机读取返回空，且绝不自动新建空库文件
        let empty = CoreManager::read_offline_profiles_from_app_data(&app_data).unwrap();
        assert!(empty.is_empty());
        assert!(!app_data.join("browsernest.sqlite3").exists());

        // 2. 模拟备份恢复的 data\browsernest.sqlite3（无 storage-config.json）：
        //    程序可直接读出全部已有账号与绑定标签，绝不覆盖数据
        let db = Database::open(&app_data.join("browsernest.sqlite3")).unwrap();
        let now = chrono::Utc::now().to_rfc3339();
        let p = ProfileRow {
            id: Uuid::new_v4().hyphenated().to_string(),
            name: "矩阵-01".into(),
            name_key: "矩阵-01".into(),
            notes: Some("备份测试".into()),
            default_url: None,
            theme_color: Some("#E11D48".into()),
            locked: false,
            pinned: true,
            lifecycle: ProfileLifecycle::Creating,
            created_at: now.clone(),
            updated_at: now,
            last_opened_at: None,
            deleted_at: None,
            trash_dir_name: None,
        };
        let op = Uuid::new_v4().hyphenated().to_string();
        db.begin_create_profile(&p, &op).unwrap();
        db.commit_create_profile(&p.id, &op).unwrap();
        db.set_profile_pinned(&p.id, true).unwrap();
        db.replace_profile_accounts(&p.id, &[("抖音-01".into(), "抖音-01".into())])
            .unwrap();
        drop(db);

        let profiles = CoreManager::read_offline_profiles_from_app_data(&app_data).unwrap();
        assert_eq!(profiles.len(), 1);
        assert_eq!(profiles[0].name, "矩阵-01");
        assert_eq!(profiles[0].accounts, vec!["抖音-01".to_string()]);
        assert_eq!(profiles[0].notes.as_deref(), Some("备份测试"));
        assert!(profiles[0].pinned);

        let _ = fs::remove_dir_all(&app_data);
    }

    /// 测试辅助：基于当前临时目录的真实 NTFS 卷信息构建合法 VerifiedStorage（含 .browsernest-root.json），
    /// 使所有单元测试都在真实 `verify_online()` 开启的情况下运行。
    fn make_real_test_storage(
        app_data: &Path,
        data_root: &Path,
        installation_id: &str,
    ) -> VerifiedStorage {
        use crate::storage::{
            inspect_volume_for_path, RootMarker, StorageLocator, ROOT_MARKER_FILE,
        };
        fs::create_dir_all(app_data).unwrap();
        fs::create_dir_all(data_root.join("profiles")).unwrap();
        fs::create_dir_all(data_root.join("trash")).unwrap();
        fs::create_dir_all(data_root.join("backups")).unwrap();
        let marker = RootMarker {
            schema_version: 3,
            installation_id: installation_id.to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
        };
        fs::write(
            data_root.join(ROOT_MARKER_FILE),
            serde_json::to_string_pretty(&marker).unwrap(),
        )
        .unwrap();
        let vol = inspect_volume_for_path(data_root).unwrap();
        VerifiedStorage {
            app_data_dir: app_data.to_path_buf(),
            data_root: data_root.to_path_buf(),
            locator: StorageLocator {
                schema_version: 3,
                installation_id: installation_id.to_string(),
                data_root: data_root.to_string_lossy().to_string(),
                volume_guid: vol.volume_guid,
                volume_serial: vol.volume_serial,
            },
        }
    }

    #[test]
    fn test_error_recovery_lock_trash_precision_lease_and_ipc_dedup() {
        let base = std::env::temp_dir().join(format!("bn-mgr-sec-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let data_root = base.join("data_root");
        let storage = make_real_test_storage(&app_data, &data_root, "inst-sec-1");

        let mgr = CoreManager::new(storage.clone()).unwrap();
        let created = mgr
            .create_profile("主号-01", &["抖音-01".into()], None, Some("#E11D48"), true)
            .unwrap();
        let id = created.id.clone();

        // Bug 03：故障移除必须校验保护锁
        mgr.db.mark_profile_error(&id, None, "模拟故障").unwrap();
        let err_remove = mgr
            .resolve_error_profile(&id, ErrorProfileAction::Remove, true)
            .unwrap_err();
        assert_eq!(err_remove.code, ErrorCode::ProfileLocked);

        // Bug 02：目录移至回收站后，故障重试不得盲建空白目录
        let orig_dir = storage.profile_dir(&id);
        let trash_old = storage.trash_dir().join(&id);
        fs::rename(&orig_dir, &trash_old).unwrap();
        let err_retry = mgr
            .resolve_error_profile(&id, ErrorProfileAction::Retry, true)
            .unwrap_err();
        assert_eq!(err_retry.code, ErrorCode::StorageUnavailable);
        assert!(!orig_dir.exists());
        fs::rename(&trash_old, &orig_dir).unwrap();
        mgr.db.restore_profile_active(&id).unwrap();

        // Bug 08 & 09：AI 任务租约保护 + IPC request_id 幂等去重与查询
        let lease_req_id = Uuid::new_v4().hyphenated().to_string();
        let req1 = IpcRequest {
            version: PROTOCOL_VERSION,
            request_id: lease_req_id.clone(),
            method: "lease.acquire".into(),
            params: json!({ "name": "抖音-01", "owner": "agent-a", "ttl_secs": 120 }),
        };
        let resp1 = mgr.dispatch_ipc_request(req1.clone(), || false);
        assert!(resp1.error.is_none());
        let lease_id = resp1.result.as_ref().unwrap()["lease_id"]
            .as_str()
            .unwrap()
            .to_string();

        // 同一 request_id 重放直接命中缓存，不会报 ProfileBusy
        let resp1_dup = mgr.dispatch_ipc_request(req1, || false);
        assert!(resp1_dup.error.is_none());
        assert_eq!(
            resp1_dup.result.as_ref().unwrap()["lease_id"].as_str().unwrap(),
            lease_id
        );

        // request.status 可查回已缓存响应
        let status_resp = mgr.dispatch_ipc_request(
            IpcRequest {
                version: PROTOCOL_VERSION,
                request_id: Uuid::new_v4().hyphenated().to_string(),
                method: "request.status".into(),
                params: json!({ "request_id": lease_req_id }),
            },
            || false,
        );
        assert_eq!(status_resp.result.unwrap()["found"], json!(true));

        // 租约有效期内，另一个任务无法抢占租约或未带 lease_id 删除
        let err_lease2 = mgr
            .acquire_lease(("抖音-01", true), "agent-b", Some(60))
            .unwrap_err();
        assert_eq!(err_lease2.code, ErrorCode::ProfileBusy);
        mgr.release_lease(&lease_id).unwrap();

        // Bug 04：回收站存在旧副本 `<uuid>` 时，删除写入带时间戳的新目录名，恢复必须精准恢复新版而非旧版
        mgr.update_profile(&id, "主号-01", &["抖音-01".into()], None, None, false)
            .unwrap();
        fs::create_dir_all(storage.trash_dir().join(&id)).unwrap();
        fs::write(storage.trash_dir().join(&id).join("marker.txt"), b"OLD_STALE").unwrap();
        fs::write(storage.profile_dir(&id).join("marker.txt"), b"NEW_LATEST").unwrap();

        let del = mgr.delete_profile(&id, true).unwrap();
        assert_ne!(
            PathBuf::from(&del.trash_path)
                .file_name()
                .unwrap()
                .to_string_lossy(),
            id
        );
        let restored = mgr.restore_trashed_profile(&id).unwrap();
        assert!(restored.ok);
        assert_eq!(
            fs::read(storage.profile_dir(&id).join("marker.txt")).unwrap(),
            b"NEW_LATEST"
        );

        // Bug 05：模拟回收站恢复在 rename 后崩溃（磁盘在 profiles，DB 仍是 deleted + pending restore_trash），重启自动协调完成恢复
        let del2 = mgr.delete_profile(&id, true).unwrap();
        let trash_name2 = PathBuf::from(&del2.trash_path)
            .file_name()
            .unwrap()
            .to_string_lossy()
            .to_string();
        let crash_op = Uuid::new_v4().hyphenated().to_string();
        mgr.db
            .begin_restore_trash_profile(&id, &crash_op, &trash_name2)
            .unwrap();
        fs::rename(storage.trash_dir().join(&trash_name2), storage.profile_dir(&id)).unwrap();
        drop(mgr);

        let mgr_restarted = CoreManager::new(storage).unwrap();
        let recovered = mgr_restarted.db.get_profile(&id).unwrap().unwrap();
        assert_eq!(recovered.lifecycle, ProfileLifecycle::Active);
        assert!(mgr_restarted
            .db
            .list_pending_operations_for_profile(&id)
            .unwrap()
            .is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_round3_lease_slot_guard_persistence_purged_snapshot_crash_and_missing_dir_restore() {
        let base = std::env::temp_dir().join(format!("bn-r3-test-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let data_root = base.join("data_root");
        let storage = make_real_test_storage(&app_data, &data_root, "inst-r3-1");

        let mgr = CoreManager::new(storage.clone()).unwrap();
        let p_a = mgr
            .create_profile("账号A", &["抖音-A".into()], Some("备注A"), None, false)
            .unwrap();
        let p_b = mgr
            .create_profile("账号B", &["抖音-B".into()], Some("备注B"), None, false)
            .unwrap();

        // Bug 01 & 07 & 10：申请 A 租约（不启动浏览器），任务 B 企图打开 B 必须被拦；status 绝不泄露 lease_id；改标签被拦
        let lease = mgr
            .acquire_lease((&p_a.id, false), "agent-alpha", Some(120))
            .unwrap();
        let pub_status = mgr.dispatch_ipc_request(
            IpcRequest {
                version: PROTOCOL_VERSION,
                request_id: Uuid::new_v4().hyphenated().to_string(),
                method: "lease.status".into(),
                params: json!({}),
            },
            || false,
        );
        let pub_str = serde_json::to_string(&pub_status).unwrap();
        assert!(!pub_str.contains(&lease.lease_id));

        let err_open_b = mgr.open_profile(&p_b.id).unwrap_err();
        assert_eq!(err_open_b.code, ErrorCode::ProfileBusy);
        assert!(
            !serde_json::to_string(&err_open_b.details)
                .unwrap()
                .contains(&lease.lease_id)
        );

        let err_edit_a = mgr
            .update_profile(&p_a.id, "账号A改", &["抖音-A2".into()], None, None, false)
            .unwrap_err();
        assert_eq!(err_edit_a.code, ErrorCode::ProfileBusy);

        // Bug 08：模拟核心重启，持久化租约依然有效
        drop(mgr);
        let mgr = CoreManager::new(storage.clone()).unwrap();
        assert!(mgr.get_lease_status().unwrap().is_some());
        assert_eq!(mgr.open_profile(&p_b.id).unwrap_err().code, ErrorCode::ProfileBusy);
        mgr.release_lease(&lease.lease_id).unwrap();

        // Bug 09：同 request_id 发不同方法必须被拒绝
        let rid = Uuid::new_v4().hyphenated().to_string();
        let _ = mgr.dispatch_ipc_request(
            IpcRequest {
                version: PROTOCOL_VERSION,
                request_id: rid.clone(),
                method: "lease.acquire".into(),
                params: json!({ "id": p_a.id, "owner": "agent-c", "ttl_secs": 60 }),
            },
            || false,
        );
        let mismatch = mgr.dispatch_ipc_request(
            IpcRequest {
                version: PROTOCOL_VERSION,
                request_id: rid.clone(),
                method: "profile.close".into(),
                params: json!({ "id": p_a.id }),
            },
            || false,
        );
        assert_eq!(mismatch.error.unwrap().code, ErrorCode::InvalidArgument);
        let st = mgr.dispatch_ipc_request(
            IpcRequest {
                version: PROTOCOL_VERSION,
                request_id: Uuid::new_v4().hyphenated().to_string(),
                method: "request.status".into(),
                params: json!({ "request_id": rid }),
            },
            || false,
        );
        assert_eq!(st.result.unwrap()["state"], json!("completed"));
        // 清理 agent-c 租约
        let cur_lease_raw = mgr.db.get_setting("active_task_lease_v1").unwrap().unwrap();
        let cur_lease_id = serde_json::from_str::<Value>(&cur_lease_raw).unwrap()["lease_id"]
            .as_str()
            .unwrap()
            .to_string();
        mgr.release_lease(&cur_lease_id).unwrap();

        // Bug 12 & 13 & 23：备份 → 删除原 user-data → 从备份重建恢复 → 原子上锁 → 禁止清快照
        let backup = mgr.backup_profile(&p_a.id).unwrap();
        let ud_a = storage.profile_user_data_dir(&p_a.id);
        fs::remove_dir_all(&ud_a).unwrap();
        assert!(!ud_a.exists());
        let restored_bk = mgr
            .restore_profile_from_backup(&p_a.id, Path::new(&backup.backup_path))
            .unwrap();
        assert!(restored_bk.restored_files >= 1);
        assert!(ud_a.join("Default").join("Preferences").is_file());

        // 再恢复一次制造保底快照，再原子上锁，验证 Bug 13 & 23
        let _ = mgr
            .restore_profile_from_backup(&p_a.id, Path::new(&backup.backup_path))
            .unwrap();
        let snaps = mgr.list_profile_rollback_snapshots(&p_a.id).unwrap();
        assert!(!snaps.is_empty());
        mgr.set_profile_locked(&p_a.id, true).unwrap();
        let row_after_lock = mgr.db.get_profile(&p_a.id).unwrap().unwrap();
        assert!(row_after_lock.locked);
        assert_eq!(row_after_lock.notes.as_deref(), Some("备注A"));
        assert_eq!(
            mgr.purge_profile_rollback_snapshot(&p_a.id, &snaps[0].snapshot_name, true)
                .unwrap_err()
                .code,
            ErrorCode::ProfileLocked
        );

        // Bug 03：模拟快照切换在移动原 user-data 后崩溃，重启核心自动把备份移回 user-data
        let crash_backup = format!(".user-data-rollback-{}", Uuid::new_v4());
        let crash_op = Uuid::new_v4().hyphenated().to_string();
        mgr.db
            .begin_swap_snapshot(
                &p_a.id,
                &crash_op,
                &json!({ "snapshot_name": snaps[0].snapshot_name, "backup_name": crash_backup }).to_string(),
            )
            .unwrap();
        fs::rename(&ud_a, storage.profile_dir(&p_a.id).join(&crash_backup)).unwrap();
        assert!(!ud_a.exists());
        drop(mgr);

        let mgr = CoreManager::new(storage.clone()).unwrap();
        assert!(ud_a.join("Default").join("Preferences").is_file());
        assert!(mgr.db.list_pending_operations_for_profile(&p_a.id).unwrap().is_empty());

        // Bug 04：永久清理回收站后转为 purged，即使磁盘存在旧同 UUID 副本也绝不再复活
        fs::create_dir_all(storage.trash_dir().join(&p_b.id)).unwrap();
        let _ = mgr.delete_profile(&p_b.id, true).unwrap();
        let _ = mgr.purge_trashed_profile(&p_b.id, true).unwrap();
        let row_b = mgr.db.get_profile(&p_b.id).unwrap().unwrap();
        assert_eq!(row_b.lifecycle, ProfileLifecycle::Purged);
        let trash_list = mgr.list_trash_profiles().unwrap();
        assert!(!trash_list.iter().any(|t| t.id == p_b.id));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_round4_storage_offline_guard_pagination_future_schema_and_instance_isolation() {
        use crate::storage::{instance_path_fingerprint, ROOT_MARKER_FILE};

        let base = std::env::temp_dir().join(format!("bn-r4-test-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let data_root = base.join("data_root");
        let storage = make_real_test_storage(&app_data, &data_root, "inst-r4-1");
        let mgr = CoreManager::new(storage.clone()).unwrap();

        // Bug 02：不同便携安装目录必须生成不同的实例指纹
        assert_ne!(
            instance_path_fingerprint(&base.join("install_prod").join("data")),
            instance_path_fingerprint(&base.join("install_test").join("data"))
        );

        // Bug 09：分页与关键词过滤
        for idx in 1..=5 {
            let label = if idx <= 3 {
                format!("小红书-0{idx}")
            } else {
                format!("抖音-0{idx}")
            };
            mgr.create_profile(&format!("矩阵-0{idx}"), &[label], None, None, false)
                .unwrap();
        }
        let page1 = mgr
            .list_cli_profiles_filtered(Some(1), Some(2), None)
            .unwrap();
        assert_eq!(page1.len(), 2);
        let xhs_only = mgr
            .list_cli_profiles_filtered(None, None, Some("小红书"))
            .unwrap();
        assert_eq!(xhs_only.len(), 3);

        // Bug 01 & 12：模拟运行期间存储根标识消失（磁盘掉线/盘符被替换），立即反映离线并阻断写操作
        assert!(mgr.get_storage_info().unwrap().storage_online);
        let marker_file = data_root.join(ROOT_MARKER_FILE);
        let saved_marker = fs::read(&marker_file).unwrap();
        fs::remove_file(&marker_file).unwrap();
        assert!(!mgr.get_storage_info().unwrap().storage_online);
        assert_eq!(
            mgr.create_profile("离线新建", &[], None, None, false)
                .unwrap_err()
                .code,
            ErrorCode::StorageIdMismatch
        );
        fs::write(&marker_file, saved_marker).unwrap();
        assert!(mgr.get_storage_info().unwrap().storage_online);

        // Bug 13：拒绝打开高于当前支持版本的未来数据库 schema
        let future_db = base.join("future.sqlite3");
        {
            let conn = rusqlite::Connection::open(&future_db).unwrap();
            conn.pragma_update(None, "user_version", 99).unwrap();
        }
        assert_eq!(
            Database::open(&future_db).err().unwrap().code,
            ErrorCode::IncompatibleProtocol
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_round6_recovery_isolation_error_backup_rescue_pagination_and_readonly_offline() {
        let base = std::env::temp_dir().join(format!("bn-r6-test-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let data_root = base.join("data_root");
        let storage = make_real_test_storage(&app_data, &data_root, "inst-r6-1");
        let mgr = CoreManager::new(storage.clone()).unwrap();

        // 1. Bug 02：删除「小红书-01」(A) → 新建同名活动环境(B) → 注入 A 的 restore_trash 源/目标同时存在冲突 → 重启核心必须成功不崩
        let p_a = mgr
            .create_profile("小红书-01", &["矩阵-A".into()], None, None, false)
            .unwrap();
        mgr.delete_profile(&p_a.id, true).unwrap();
        let p_b = mgr
            .create_profile("小红书-01", &["矩阵-B".into()], None, None, false)
            .unwrap();

        let trash_name_a = mgr
            .db
            .get_profile(&p_a.id)
            .unwrap()
            .unwrap()
            .trash_dir_name
            .unwrap();
        let conflict_op = Uuid::new_v4().hyphenated().to_string();
        mgr.db
            .begin_restore_trash_profile(&p_a.id, &conflict_op, &trash_name_a)
            .unwrap();
        // 制造源（trash）与目标（profiles）同时存在
        fs::create_dir_all(storage.profile_dir(&p_a.id)).unwrap();
        drop(mgr);

        // 重建核心不能因 UNIQUE constraint failed 崩溃
        let mgr = CoreManager::new(storage.clone()).unwrap();
        let live_after_restart = mgr.list_profiles().unwrap();
        assert!(live_after_restart.iter().any(|p| p.id == p_b.id));
        let row_a_after = mgr.db.get_profile(&p_a.id).unwrap().unwrap();
        assert_eq!(row_a_after.lifecycle, ProfileLifecycle::Deleted);
        let ops_a = mgr.db.list_pending_operations_for_profile(&p_a.id).unwrap();
        assert!(ops_a.iter().any(|op| op.last_error.is_some()));

        // 2. Bug 04：回收站单条异常隔离（A 异常 + C 正常，list_trash_profiles 返回 2 条且 C 正常可用）
        let p_c = mgr
            .create_profile("正常回收环境", &[], None, None, false)
            .unwrap();
        mgr.delete_profile(&p_c.id, true).unwrap();
        let trash_items = mgr.list_trash_profiles().unwrap();
        let item_a = trash_items.iter().find(|t| t.id == p_a.id).unwrap();
        let item_c = trash_items.iter().find(|t| t.id == p_c.id).unwrap();
        assert!(!item_a.healthy);
        assert!(item_a.error_message.is_some());
        assert!(item_c.healthy);
        assert!(item_c.error_message.is_none());

        // 3. Bug 01：故障环境允许同 UUID 有效冷备份自救并自动恢复为 Active
        let backup_b = mgr.backup_profile(&p_b.id).unwrap();
        mgr.db
            .mark_profile_error(&p_b.id, None, "模拟 Preferences 损坏故障")
            .unwrap();
        let ud_b = storage.profile_user_data_dir(&p_b.id);
        fs::remove_dir_all(&ud_b).unwrap();
        let rescued = mgr
            .restore_profile_from_backup(&p_b.id, Path::new(&backup_b.backup_path))
            .unwrap();
        assert!(rescued.restored_files >= 1);
        assert_eq!(
            mgr.db.get_profile(&p_b.id).unwrap().unwrap().lifecycle,
            ProfileLifecycle::Active
        );
        assert!(ud_b.join("Default").join("Preferences").is_file());

        // 4. Bug 13：租约保护期内清理缓存被拦截为 ProfileBusy
        let lease = mgr.acquire_lease((&p_b.id, false), "agent-r6", Some(60)).unwrap();
        assert_eq!(
            mgr.clear_profile_cache(&p_b.id).unwrap_err().code,
            ErrorCode::ProfileBusy
        );
        mgr.release_lease(&lease.lease_id).unwrap();

        // 5. Bug 05 & 06：稳定 UUID 分页不受翻页期间 touch_last_opened 影响，且含 generation_id 字段
        let p_d = mgr.create_profile("分页-D", &[], None, None, false).unwrap();
        let p_e = mgr.create_profile("分页-E", &[], None, None, false).unwrap();
        let page1 = mgr.list_cli_profiles_filtered(Some(1), Some(2), None).unwrap();
        // 翻页期间变更某条记录的 last_opened_at
        mgr.db.touch_last_opened(&p_e.id).unwrap();
        let page2 = mgr.list_cli_profiles_filtered(Some(2), Some(2), None).unwrap();
        let mut ids: Vec<String> = page1.iter().chain(page2.iter()).map(|x| x.id.clone()).collect();
        let total = ids.len();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), total, "分页结果不应因 last_opened_at 变化出现重复");
        assert!(ids.contains(&p_b.id) && ids.contains(&p_d.id) && ids.contains(&p_e.id));
        assert!(page1.iter().all(|x| x.generation_id.is_none()));

        // 6. Bug 14：脱机纯只读查询绝不改写数据库文件（只读文件属性下仍可读取）
        drop(mgr);
        let db_file = app_data.join("browsernest.sqlite3");
        let mut perms = fs::metadata(&db_file).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&db_file, perms).unwrap();
        let offline_profiles = CoreManager::read_offline_profiles_from_app_data(&app_data).unwrap();
        assert!(offline_profiles.len() >= 3);
        let _offline_logs =
            CoreManager::read_offline_activity_logs_from_app_data(&app_data, 10).unwrap();
        // 恢复写权限便于清理临时目录
        let mut perms = fs::metadata(&db_file).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        fs::set_permissions(&db_file, perms).unwrap();

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_round7_security_online_guard_purged_lifecycle_and_snapshot_isolation() {
        use crate::storage::{to_extended_path, ROOT_MARKER_FILE};
        use std::io::Write;

        // 1. to_extended_path 兼容 UNC 与相对路径
        assert_eq!(
            to_extended_path(Path::new(r"\\server\share\backup.zip")),
            PathBuf::from(r"\\?\UNC\server\share\backup.zip")
        );
        let rel_ext = to_extended_path(Path::new(r".\foo\bar.zip"));
        assert!(rel_ext.to_string_lossy().starts_with(r"\\?\"));
        assert!(!rel_ext.to_string_lossy().contains(r"\.\"));

        let base = std::env::temp_dir().join(format!("bn-r7-test-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let data_root = base.join("data_root");
        let storage = make_real_test_storage(&app_data, &data_root, "inst-r7-1");
        let mgr = CoreManager::new(storage.clone()).unwrap();

        let p1 = mgr
            .create_profile("环境-R7-1", &[], None, None, false)
            .unwrap();
        let p2 = mgr
            .create_profile("环境-R7-2", &[], None, None, false)
            .unwrap();

        // 2. 大小写清单 .BROWSERNEST-BACKUP.JSON 即使开启 allow_legacy_without_manifest 也不可绕过 profile_id 校验
        let spoof_zip = base.join("spoof-upper-manifest.zip");
        {
            let file = fs::File::create(&spoof_zip).unwrap();
            let mut zip = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file(".BROWSERNEST-BACKUP.JSON", opts).unwrap();
            zip.write_all(
                json!({
                    "version": 2,
                    "profile_id": p2.id,
                    "created_at": "2026-01-01T00:00:00Z",
                    "file_count": 1,
                    "key_sha256": {}
                })
                .to_string()
                .as_bytes(),
            )
            .unwrap();
            zip.start_file("Default/Preferences", opts).unwrap();
            zip.write_all(br#"{"profile":{"name":"spoof"}}"#).unwrap();
            zip.finish().unwrap();
        }
        assert_eq!(
            mgr.restore_profile_from_backup_with_options(&p1.id, &spoof_zip, true)
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );

        // 3. Error 环境禁止走普通 delete_profile 与 clear_profile_cache
        mgr.db
            .mark_profile_error(&p1.id, None, "模拟故障态")
            .unwrap();
        assert_eq!(
            mgr.delete_profile(&p1.id, true).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            mgr.clear_profile_cache(&p1.id).unwrap_err().code,
            ErrorCode::InvalidArgument
        );

        // 4. 存储根离线时 resolve_error_profile / backup_profile / update_profile 全部拒绝写操作
        let marker = data_root.join(ROOT_MARKER_FILE);
        let saved_marker = fs::read(&marker).unwrap();
        fs::remove_file(&marker).unwrap();
        assert_eq!(
            mgr.resolve_error_profile(&p1.id, ErrorProfileAction::Remove, true)
                .unwrap_err()
                .code,
            ErrorCode::StorageIdMismatch
        );
        assert_eq!(
            mgr.backup_profile(&p2.id).unwrap_err().code,
            ErrorCode::StorageIdMismatch
        );
        assert_eq!(
            mgr.update_profile(&p2.id, "离线改名", &[], None, None, false)
                .unwrap_err()
                .code,
            ErrorCode::StorageIdMismatch
        );
        fs::write(&marker, saved_marker).unwrap();

        // 5. purged 终态禁止 set_profile_pinned，且 mark_profile_purged 清理 pending_operations
        mgr.delete_profile(&p2.id, true).unwrap();
        mgr.purge_trashed_profile(&p2.id, true).unwrap();
        assert_eq!(
            mgr.set_profile_pinned(&p2.id, true).unwrap_err().code,
            ErrorCode::ProfileNotFound
        );
        assert!(mgr
            .db
            .list_pending_operations_for_profile(&p2.id)
            .unwrap()
            .is_empty());

        // 6. CoreManager::new 遇到某环境存在多个中断恢复候选目录时隔离为 Error，绝不阻断核心启动
        let p3 = mgr
            .create_profile("环境-R7-3", &[], None, None, false)
            .unwrap();
        let p3_ud = storage.profile_user_data_dir(&p3.id);
        let p3_dir = storage.profile_dir(&p3.id);
        fs::remove_dir_all(&p3_ud).unwrap();
        for _ in 0..2 {
            let txid = Uuid::new_v4().hyphenated().to_string();
            let rb = p3_dir.join(format!(".user-data-rollback-{txid}"));
            let stg = p3_dir.join(format!(".restore-staging-{txid}"));
            fs::create_dir_all(rb.join("Default")).unwrap();
            fs::write(rb.join("Default").join("Preferences"), "{}").unwrap();
            fs::create_dir_all(&stg).unwrap();
        }
        drop(mgr);

        let mgr = CoreManager::new(storage.clone()).unwrap();
        assert_eq!(
            mgr.db.get_profile(&p3.id).unwrap().unwrap().lifecycle,
            ProfileLifecycle::Error
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_task1_disk_usage_decoupled_cache_invalidation_cancellation_and_storage_isolation() {
        use crate::storage::ROOT_MARKER_FILE;
        use std::sync::Mutex as StdMutex;

        let base = std::env::temp_dir().join(format!("bn-task1-test-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let data_root_1 = base.join("data_root_1");
        let storage_1 = make_real_test_storage(&app_data, &data_root_1, "inst-t1-a");
        let mgr = CoreManager::new(storage_1.clone()).unwrap();

        let events = Arc::new(StdMutex::new(Vec::<browsernest_protocol::ProfileSizeUpdatedEvent>::new()));
        let ev_clone = Arc::clone(&events);
        mgr.set_size_event_sink(Arc::new(move |ev| {
            ev_clone.lock().unwrap().push(ev);
        }));

        // 1. 新建环境并写入 16 KiB 测试数据
        let p1 = mgr
            .create_profile("体积测试-01", &["小红书-T1".into()], None, None, false)
            .unwrap();
        let data_file = storage_1
            .profile_user_data_dir(&p1.id)
            .join("Default")
            .join("payload.bin");
        fs::write(&data_file, vec![b'A'; 16 * 1024]).unwrap();

        // 触发显式重扫并等待后台工作线程完成
        let scheduled = mgr.rescan_profile_sizes(Some(vec![p1.id.clone()])).unwrap();
        assert!(scheduled <= 1);
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let list = mgr.list_profiles_with_options(false).unwrap();
            let cur = list.iter().find(|x| x.id == p1.id).unwrap();
            if cur.size_status == DiskSizeStatus::Ready && cur.size_bytes >= 16 * 1024 {
                assert!(cur.size_calculated_at.is_some());
                assert!(cur.size_revision > 0);
                break;
            }
            assert!(Instant::now() < deadline, "等待后台磁盘体积扫描超时");
            thread::sleep(Duration::from_millis(30));
        }

        // 2. 缓存有效期内普通刷新不重复扫描（total_scans_executed 不增加，cache_hits 递增）
        let before_metrics = mgr.disk_usage_metrics();
        for _ in 0..5 {
            let list = mgr.list_profiles_with_options(false).unwrap();
            assert_eq!(list[0].size_status, DiskSizeStatus::Ready);
        }
        let after_metrics = mgr.disk_usage_metrics();
        assert_eq!(
            after_metrics.total_scans_executed,
            before_metrics.total_scans_executed,
            "缓存有效期内普通列表刷新不应重复扫描磁盘"
        );
        assert!(after_metrics.cache_hits >= before_metrics.cache_hits + 5);
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.profile_id == p1.id && e.scan_status == DiskSizeStatus::Ready),
            "应推送 profile-size-updated 增量完成事件"
        );

        // 3. 存储离线时触发重扫：保留上一次有效 size_bytes，标记 Error 状态，且列表仍可正常加载
        let marker = data_root_1.join(ROOT_MARKER_FILE);
        let saved_marker = fs::read(&marker).unwrap();
        fs::remove_file(&marker).unwrap();
        let _ = mgr.rescan_profile_sizes(Some(vec![p1.id.clone()])).unwrap();
        let err_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let list = mgr.list_profiles_with_options(false).unwrap();
            let cur = list.iter().find(|x| x.id == p1.id).unwrap();
            if cur.size_status == DiskSizeStatus::Error {
                assert!(
                    cur.size_bytes >= 16 * 1024,
                    "磁盘离线时必须保留上一次有效体积缓存"
                );
                assert!(cur.size_error.is_some());
                break;
            }
            assert!(Instant::now() < err_deadline, "等待离线扫描异常状态超时");
            thread::sleep(Duration::from_millis(30));
        }
        fs::write(&marker, saved_marker).unwrap();

        // 恢复在线重扫使其落盘持久化
        let _ = mgr.rescan_profile_sizes(Some(vec![p1.id.clone()])).unwrap();
        let ok_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let list = mgr.list_profiles_with_options(false).unwrap();
            if list[0].size_status == DiskSizeStatus::Ready {
                break;
            }
            assert!(Instant::now() < ok_deadline);
            thread::sleep(Duration::from_millis(30));
        }

        // 4. 重启后同 storage_identity 自动复用持久化体积缓存，无需重新扫盘即可直接返回有效体积
        mgr.shutdown_background_services();
        drop(mgr);
        let mgr_restarted = CoreManager::new(storage_1.clone()).unwrap();
        let snap_restarted = mgr_restarted.list_profiles_with_options(false).unwrap();
        let item_restarted = snap_restarted.iter().find(|x| x.id == p1.id).unwrap();
        assert_eq!(item_restarted.size_status, DiskSizeStatus::Ready);
        assert!(item_restarted.size_bytes >= 16 * 1024);

        // 5. 删除环境后立即取消扫描并移除缓存，且旧结果绝不重新写入
        mgr_restarted.delete_profile(&p1.id, true).unwrap();
        thread::sleep(Duration::from_millis(80));
        let post_del_snap = mgr_restarted.disk_usage.get_snapshot(&p1.id);
        assert_eq!(post_del_snap.scan_status, DiskSizeStatus::Pending);
        assert_eq!(post_del_snap.size_bytes, 0);
        mgr_restarted.shutdown_background_services();
        drop(mgr_restarted);

        // 6. 切换到新 storage_identity 后，旧目录持久化缓存绝不会污染新目录
        let data_root_2 = base.join("data_root_2");
        let storage_2 = make_real_test_storage(&app_data, &data_root_2, "inst-t1-b");
        let svc_2 = DiskUsageService::new(storage_2.clone(), None);
        let isolated = svc_2.get_snapshot(&p1.id);
        assert_eq!(isolated.scan_status, DiskSizeStatus::Pending);
        assert_eq!(isolated.size_bytes, 0);
        svc_2.shutdown();

        // 7. 任务一独立复审回归：非法路径注入 `ids` 被拒绝、连续多次普通刷新不会覆写 revision 吞掉排队任务、高频启停无 Condvar 死锁
        let mgr_sec = CoreManager::new(storage_1.clone()).unwrap();
        assert_eq!(
            mgr_sec
                .rescan_profile_sizes(Some(vec!["..\\..\\outside".to_string()]))
                .unwrap_err()
                .code,
            ErrorCode::InvalidUuid
        );
        let p2 = mgr_sec
            .create_profile("体积测试-02", &[], None, None, false)
            .unwrap();
        fs::write(
            storage_1
                .profile_user_data_dir(&p2.id)
                .join("Default")
                .join("blob.bin"),
            vec![b'B'; 8 * 1024],
        )
        .unwrap();
        // 写入测试文件后主动使缓存失效进入待统计，避免 create_profile 触发的首扫早于写入完成导致缓存已 Ready
        mgr_sec.invalidate_size_cache(&p2.id);
        // 连续多次调用普通 list_profiles_with_options(false) 绝不能因 revision 覆写吞掉排队中的扫描任务
        for _ in 0..8 {
            let _ = mgr_sec.list_profiles_with_options(false).unwrap();
        }
        let d2 = Instant::now() + Duration::from_secs(5);
        loop {
            let list = mgr_sec.list_profiles_with_options(false).unwrap();
            let cur = list.iter().find(|x| x.id == p2.id).unwrap();
            if cur.size_status == DiskSizeStatus::Ready && cur.size_bytes >= 8 * 1024 {
                break;
            }
            assert!(Instant::now() < d2, "连续普通刷新不应吞掉排队中的体积扫描任务");
            thread::sleep(Duration::from_millis(25));
        }
        mgr_sec.shutdown_background_services();
        drop(mgr_sec);

        // 连续 10 次极速创建+立即 shutdown，验证无 Condvar Lost Wakeup 死锁
        for _ in 0..10 {
            let s = DiskUsageService::new(storage_2.clone(), None);
            s.shutdown();
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_task2_runtime_monitor_coalescing_cdp_identity_pid_reuse_enum_failure_and_shutdown() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex as StdMutex;

        let base = std::env::temp_dir().join(format!("bn-task2-test-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let data_root = base.join("data_root");
        let storage = make_real_test_storage(&app_data, &data_root, "inst-t2-1");
        let mgr = CoreManager::new(storage.clone()).unwrap();
        let p_a = mgr.create_profile("监控-A", &["抖音-T2A".into()], None, None, false).unwrap();
        let p_b = mgr.create_profile("监控-B", &["抖音-T2B".into()], None, None, false).unwrap();
        let ud_a = storage.profile_user_data_dir(&p_a.id).to_string_lossy().to_string();
        let ud_b = storage.profile_user_data_dir(&p_b.id).to_string_lossy().to_string();
        let db_arc = Arc::clone(&mgr.db);

        // 模拟可切换的进程枚举器（支持并发延迟、PID 复用、端口复用、枚举失败、多开异常）
        #[derive(Clone)]
        enum MockMode {
            SingleA { pid: u32, ctime: u64, port: u16 },
            SingleBReusedPort { pid: u32, ctime: u64, port: u16 },
            BothActive,
            AccessDenied,
            EnumError,
        }

        let mode = Arc::new(StdMutex::new(MockMode::SingleA {
            pid: 1001,
            ctime: 100,
            port: 19222,
        }));
        let enum_delay_ms = Arc::new(AtomicUsize::new(0));
        let cdp_counter = Arc::new(AtomicUsize::new(0));

        let mode_e = Arc::clone(&mode);
        let delay_e = Arc::clone(&enum_delay_ms);
        let ud_a_e = ud_a.clone();
        let ud_b_e = ud_b.clone();
        let enumerator: crate::manager::runtime_monitor::ProcessEnumerator = Arc::new(move || {
            let d = delay_e.load(Ordering::Relaxed);
            if d > 0 {
                thread::sleep(Duration::from_millis(d as u64));
            }
            let cur = mode_e.lock().unwrap().clone();
            match cur {
                MockMode::SingleA { pid, ctime, port } => Ok(vec![BraveProcessInfo {
                    pid,
                    creation_filetime: Some(ctime),
                    exe_path: Some("C:\\brave.exe".into()),
                    session_id: 1,
                    command_line: Some(format!("brave.exe --user-data-dir={ud_a_e} --remote-debugging-port={port}")),
                    user_data_dir: Some(ud_a_e.clone()),
                    cdp_port: Some(port),
                    is_child_type: false,
                    access_denied: false,
                }]),
                MockMode::SingleBReusedPort { pid, ctime, port } => Ok(vec![BraveProcessInfo {
                    pid,
                    creation_filetime: Some(ctime),
                    exe_path: Some("C:\\brave.exe".into()),
                    session_id: 1,
                    command_line: Some(format!("brave.exe --user-data-dir={ud_b_e} --remote-debugging-port={port}")),
                    user_data_dir: Some(ud_b_e.clone()),
                    cdp_port: Some(port),
                    is_child_type: false,
                    access_denied: false,
                }]),
                MockMode::BothActive => Ok(vec![
                    BraveProcessInfo {
                        pid: 2001,
                        creation_filetime: Some(300),
                        exe_path: Some("C:\\brave.exe".into()),
                        session_id: 1,
                        command_line: None,
                        user_data_dir: Some(ud_a_e.clone()),
                        cdp_port: Some(19222),
                        is_child_type: false,
                        access_denied: false,
                    },
                    BraveProcessInfo {
                        pid: 2002,
                        creation_filetime: Some(301),
                        exe_path: Some("C:\\brave.exe".into()),
                        session_id: 1,
                        command_line: None,
                        user_data_dir: Some(ud_b_e.clone()),
                        cdp_port: Some(19223),
                        is_child_type: false,
                        access_denied: false,
                    },
                ]),
                MockMode::AccessDenied => Ok(vec![BraveProcessInfo {
                    pid: 9999,
                    creation_filetime: None,
                    exe_path: None,
                    session_id: 1,
                    command_line: None,
                    user_data_dir: None,
                    cdp_port: None,
                    is_child_type: false,
                    access_denied: true,
                }]),
                MockMode::EnumError => Err(CoreError::new(
                    ErrorCode::InternalError,
                    "模拟 Toolhelp32 快照失败",
                )),
            }
        });

        let window_probe: crate::manager::runtime_monitor::WindowProbe = Arc::new(|_| true);
        let cdp_c = Arc::clone(&cdp_counter);
        let cdp_probe: crate::manager::runtime_monitor::CdpProbe = Arc::new(move |port, pid| {
            let n = cdp_c.fetch_add(1, Ordering::SeqCst) + 1;
            Some(format!("ws://127.0.0.1:{port}/devtools/browser/pid-{pid}-seq-{n}"))
        });

        let mon = Arc::new(RuntimeMonitor::with_providers(
            storage.clone(),
            db_arc,
            "inst-t2-1".to_string(),
            enumerator,
            window_probe,
            cdp_probe,
        ));

        let events = Arc::new(StdMutex::new(Vec::<browsernest_protocol::ProfileRuntimeChangedEvent>::new()));
        let ev_c = Arc::clone(&events);
        mon.set_event_sink(Arc::new(move |ev| {
            ev_c.lock().unwrap().push(ev);
        }));

        // 1. 首次采集：A 为 Running 且 CDP 探活并写入缓存
        let t1 = mon.refresh_now();
        let sa1 = t1.by_profile.get(&p_a.id).unwrap();
        assert_eq!(sa1.status, ProfileStatus::Running);
        assert!(sa1.cdp_ready);
        let ws_a1 = sa1.ws_endpoint.clone().unwrap();
        assert!(ws_a1.contains("pid-1001"));
        let probes_after_first = mon.metrics().cdp_probes;

        // 2. 相同进程身份再次刷新：必须命中 CDP 缓存，不重新执行网络探活
        let t2 = mon.refresh_now();
        assert_eq!(t2.by_profile.get(&p_a.id).unwrap().ws_endpoint.as_deref(), Some(ws_a1.as_str()));
        assert_eq!(mon.metrics().cdp_probes, probes_after_first);
        assert!(mon.metrics().cdp_cache_hits >= 1);

        // 3. 模拟 PID 复用（相同 PID=1001 但 creation_filetime 改变 100 -> 200）：必须失效旧 CDP 缓存并生成新代次
        *mode.lock().unwrap() = MockMode::SingleA {
            pid: 1001,
            ctime: 200,
            port: 19222,
        };
        let t3 = mon.refresh_now();
        let sa3 = t3.by_profile.get(&p_a.id).unwrap();
        assert_ne!(sa3.generation_id, sa1.generation_id, "PID 复用必须识别为新运行代次");
        assert_ne!(sa3.ws_endpoint.as_deref(), Some(ws_a1.as_str()), "PID 复用必须失效旧 CDP 缓存");
        assert!(mon.metrics().cdp_probes > probes_after_first);

        // 4. 模拟环境 A 停止、环境 B 复用同一 CDP 端口 19222：B 绝不会拿到 A 的旧 ws_endpoint，且触发增量变更事件
        *mode.lock().unwrap() = MockMode::SingleBReusedPort {
            pid: 1002,
            ctime: 250,
            port: 19222,
        };
        let t4 = mon.refresh_now();
        assert_eq!(t4.by_profile.get(&p_a.id).unwrap().status, ProfileStatus::Stopped);
        let sb4 = t4.by_profile.get(&p_b.id).unwrap();
        assert_eq!(sb4.status, ProfileStatus::Running);
        assert!(sb4.ws_endpoint.as_deref().unwrap().contains("pid-1002"));
        assert!(events.lock().unwrap().iter().any(|e| e.profile_id == p_b.id && e.status == ProfileStatus::Running));

        // 5. 并发刷新请求 Single-Flight 合并：6 线程同时 refresh_now，必须合并枚举
        enum_delay_ms.store(45, Ordering::Relaxed);
        let enum_before = mon.metrics().total_enumerations;
        let mut handles = Vec::new();
        for _ in 0..6 {
            let m = Arc::clone(&mon);
            handles.push(thread::spawn(move || m.refresh_now()));
        }
        for h in handles {
            let _ = h.join().unwrap();
        }
        enum_delay_ms.store(0, Ordering::Relaxed);
        let enum_delta = mon.metrics().total_enumerations - enum_before;
        assert!(enum_delta <= 2, "6 个并发刷新应被合并为 <=2 次枚举，实际={enum_delta}");
        assert!(mon.metrics().coalesced_waits >= 1);

        // 6. 进程枚举失败与无法核验权限：绝不误判为 Stopped，全部为 Unknown
        *mode.lock().unwrap() = MockMode::EnumError;
        let t_err = mon.refresh_now();
        assert!(t_err.enumeration_failed.is_some());
        assert_eq!(t_err.by_profile.get(&p_a.id).unwrap().status, ProfileStatus::Unknown);
        assert_eq!(t_err.by_profile.get(&p_b.id).unwrap().status, ProfileStatus::Unknown);

        *mode.lock().unwrap() = MockMode::AccessDenied;
        let t_denied = mon.refresh_now();
        assert_eq!(t_denied.by_profile.get(&p_a.id).unwrap().status, ProfileStatus::Unknown);

        // 7. 检测到多个受管环境同时运行：active_profile_ids 反映全部 2 个，绝不隐藏异常
        *mode.lock().unwrap() = MockMode::BothActive;
        let t_both = mon.refresh_now();
        assert_eq!(t_both.active_profile_ids.len(), 2);

        // 8. 连续极速创建 + 立即 shutdown，验证监控线程优雅退出无死锁
        mon.shutdown();
        for _ in 0..10 {
            let m = RuntimeMonitor::new(storage.clone(), Arc::clone(&mgr.db), "inst-t2-1".into());
            m.shutdown();
        }

        mgr.shutdown_background_services();
        drop(mgr);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_task2_review_regressions_transition_panic_unknown_causality_and_cdp() {
        use crate::manager::runtime_monitor::RuntimeMonitor;
        use crate::process::BraveProcessInfo;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::thread;
        use std::time::Duration;

        let base = std::env::temp_dir().join(format!("browsernest-t2-reg-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let browser_root = base.join("browser_root");
        let storage = make_real_test_storage(&app_data, &browser_root, "inst-t2-reg");
        let mut mgr = CoreManager::new(storage.clone()).expect("init core");

        let p_a = mgr
            .create_profile("复审环境-A", &["小红书-reg-A".into()], None, None, false)
            .expect("create A");
        let p_b = mgr
            .create_profile("复审环境-B", &["小红书-reg-B".into()], None, None, false)
            .expect("create B");

        // 回归 1：调用不存在名称的 open/close 提前返回错误后，RAII TransitionGuard 必须将 transition_ops 归零
        let open_err = mgr
            .open_profile_by_name("绝不存在的账号名称-XYZ", false, "cli")
            .unwrap_err();
        assert_eq!(open_err.code, ErrorCode::NameNotFound);
        assert_eq!(
            mgr.runtime_monitor.transition_ops_count(),
            0,
            "open 提前返回后 transition_ops 必须归零"
        );
        let close_err = mgr
            .close_profile_by_name("绝不存在的账号名称-XYZ", "cli")
            .unwrap_err();
        assert_eq!(close_err.code, ErrorCode::NameNotFound);
        assert_eq!(
            mgr.runtime_monitor.transition_ops_count(),
            0,
            "close 提前返回后 transition_ops 必须归零"
        );

        // 回归 2：采集器发生 panic 后，FlightGuard 必须释放闸门，后续 refresh_now 与 shutdown 绝不死锁
        let should_panic = Arc::new(AtomicBool::new(true));
        let panic_flag = Arc::clone(&should_panic);
        let mon_panic = RuntimeMonitor::with_providers(
            storage.clone(),
            Arc::clone(&mgr.db),
            "inst-panic".into(),
            Arc::new(move || {
                if panic_flag.swap(false, Ordering::SeqCst) {
                    panic!("模拟进程枚举意外 panic");
                }
                Ok(Vec::new())
            }),
            Arc::new(|_| true),
            Arc::new(|_, _| None),
        );
        // 触发一次可能落到前台调用方的 panic（或后台首次采集的 panic），无论在哪边发生都必须能恢复
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = mon_panic.refresh_now();
        }));
        should_panic.store(false, Ordering::SeqCst);
        let recovered = mon_panic.refresh_now();
        assert!(recovered.initialized, "panic 恢复后 refresh_now 应正常采集不死锁");
        mon_panic.shutdown();

        // 回归 3：1 Running(A) + 1 AccessDenied 时，get_active_profile() 必须报 StateUnknown（不得短路返回 A）
        let ud_a = storage
            .profile_user_data_dir(&p_a.id)
            .to_string_lossy()
            .to_string();
        let ud_a_clone = ud_a.clone();
        let mon_mixed = Arc::new(RuntimeMonitor::with_providers(
            storage.clone(),
            Arc::clone(&mgr.db),
            "inst-mixed".into(),
            Arc::new(move || {
                Ok(vec![
                    BraveProcessInfo {
                        pid: 3101,
                        creation_filetime: Some(500),
                        exe_path: Some("C:\\brave.exe".into()),
                        session_id: 1,
                        command_line: None,
                        user_data_dir: Some(ud_a_clone.clone()),
                        cdp_port: Some(19222),
                        is_child_type: false,
                        access_denied: false,
                    },
                    BraveProcessInfo {
                        pid: 3199,
                        creation_filetime: None,
                        exe_path: None,
                        session_id: 1,
                        command_line: None,
                        user_data_dir: None,
                        cdp_port: None,
                        is_child_type: false,
                        access_denied: true,
                    },
                ])
            }),
            Arc::new(|_| true),
            Arc::new(|port, pid| Some(format!("ws://127.0.0.1:{port}/devtools/browser/p-{pid}"))),
        ));
        let mixed_table = mon_mixed.refresh_now();
        assert!(mixed_table.any_access_denied);
        assert!(
            !mixed_table.unknown_profile_ids.is_empty(),
            "B 应因 AccessDenied 标记为 Unknown"
        );
        // 新建未入表环境在 any_access_denied 下也必须保守返回 Unknown，绝不误判为 Stopped
        let fallback_snap =
            mixed_table.get_or_default("00000000-0000-4000-8000-000000000099", ProfileLifecycle::Active, "D:\\x".into());
        assert_eq!(fallback_snap.status, ProfileStatus::Unknown);

        mgr.replace_runtime_monitor_for_test(Arc::clone(&mon_mixed));
        let active_err = mgr
            .get_active_profile()
            .expect_err("1 Running + 1 AccessDenied 时 get_active_profile 必须报 StateUnknown");
        assert_eq!(active_err.code, ErrorCode::StateUnknown);

        // 回归 4：Single-Flight 因果一致性续跑：旧航班进行中途环境关闭，显式 refresh_now 必须返回关闭后的 Stopped
        let is_running = Arc::new(AtomicBool::new(true));
        let entered_first = Arc::new(AtomicBool::new(false));
        let call_idx = Arc::new(AtomicUsize::new(0));
        let running_e = Arc::clone(&is_running);
        let entered_e = Arc::clone(&entered_first);
        let idx_e = Arc::clone(&call_idx);
        let ud_a_c = ud_a.clone();
        let mon_causal = Arc::new(RuntimeMonitor::with_providers(
            storage.clone(),
            Arc::clone(&mgr.db),
            "inst-causal".into(),
            Arc::new(move || {
                let n = idx_e.fetch_add(1, Ordering::SeqCst);
                let snap_running = running_e.load(Ordering::SeqCst);
                if n == 1 {
                    // 标记慢航班已读取完“关闭前”的状态，正在耗时执行
                    entered_e.store(true, Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(80));
                }
                if snap_running {
                    Ok(vec![BraveProcessInfo {
                        pid: 4101,
                        creation_filetime: Some(600),
                        exe_path: Some("C:\\brave.exe".into()),
                        session_id: 1,
                        command_line: None,
                        user_data_dir: Some(ud_a_c.clone()),
                        cdp_port: None,
                        is_child_type: false,
                        access_denied: false,
                    }])
                } else {
                    Ok(Vec::new())
                }
            }),
            Arc::new(|_| true),
            Arc::new(|_, _| None),
        ));
        // 先跑完第 0 轮初始采集
        let _ = mon_causal.refresh_now();
        // 线程 1 启动第 1 轮慢采集（此时 is_running == true）
        let m1 = Arc::clone(&mon_causal);
        let t1 = thread::spawn(move || m1.snapshot(Duration::ZERO));
        // 等待第 1 轮慢采集已进入并读到旧状态
        for _ in 0..100 {
            if entered_first.load(Ordering::SeqCst) {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        assert!(entered_first.load(Ordering::SeqCst));
        // 模拟此时 close_profile 完成，进程已停止，随后立即调用 refresh_now()
        is_running.store(false, Ordering::SeqCst);
        let after_close = mon_causal.refresh_now();
        let _ = t1.join().unwrap();
        assert_eq!(
            after_close.by_profile.get(&p_a.id).unwrap().status,
            ProfileStatus::Stopped,
            "显式 refresh_now 必须触发因果续跑并看到关闭后的 Stopped，绝不搭旧航班返回 Running"
        );
        mon_causal.shutdown();

        // 回归 5：CDP 探活失败不写 10s 长负缓存，冷启动就绪后再次刷新立即拿到 ws_endpoint；
        // 且故障恢复（Error -> Active）后 get_or_default 不复用脏 Error 快照
        let cdp_ready_flag = Arc::new(AtomicBool::new(false));
        let cdp_flag_c = Arc::clone(&cdp_ready_flag);
        let ud_a_cdp = ud_a.clone();
        let mon_cdp = Arc::new(RuntimeMonitor::with_providers(
            storage.clone(),
            Arc::clone(&mgr.db),
            "inst-cdp".into(),
            Arc::new(move || {
                Ok(vec![BraveProcessInfo {
                    pid: 5101,
                    creation_filetime: Some(700),
                    exe_path: Some("C:\\brave.exe".into()),
                    session_id: 1,
                    command_line: None,
                    user_data_dir: Some(ud_a_cdp.clone()),
                    cdp_port: Some(19222),
                    is_child_type: false,
                    access_denied: false,
                }])
            }),
            Arc::new(|_| true),
            Arc::new(move |port, pid| {
                if cdp_flag_c.load(Ordering::SeqCst) {
                    Some(format!("ws://127.0.0.1:{port}/devtools/browser/ready-{pid}"))
                } else {
                    None
                }
            }),
        ));
        let s_before = mon_cdp.refresh_now();
        assert!(!s_before.by_profile.get(&p_a.id).unwrap().cdp_ready);
        // 冷启动 CDP 端口就绪后立刻再次刷新，不能被负缓存锁死
        cdp_ready_flag.store(true, Ordering::SeqCst);
        let s_after = mon_cdp.refresh_now();
        let snap_a = s_after.by_profile.get(&p_a.id).unwrap();
        assert!(snap_a.cdp_ready, "CDP 失败不得写入负缓存，端口就绪后再次刷新应立即生效");
        assert!(snap_a
            .ws_endpoint
            .as_deref()
            .is_some_and(|w| w.contains("ready-5101")));

        // 故障恢复不复用旧快照表中的脏 Error
        mgr.db.mark_profile_error(&p_b.id, None, "模拟故障").expect("mark error");
        let err_table = mon_cdp.refresh_now();
        assert_eq!(err_table.by_profile.get(&p_b.id).unwrap().status, ProfileStatus::Error);
        mgr.db.restore_profile_active(&p_b.id).expect("restore active");
        let clean_snap = err_table.get_or_default(
            &p_b.id,
            ProfileLifecycle::Active,
            storage.profile_user_data_dir(&p_b.id).to_string_lossy().to_string(),
        );
        assert_eq!(
            clean_snap.status,
            ProfileStatus::Stopped,
            "DB 恢复为 Active 后，即使旧快照表尚未刷新也不应返回脏 Error 状态"
        );
        // 验证进程启动时间缺失时：严禁冒认原会话 generation_id，且不读写 CDP 缓存
        mgr.db
            .upsert_session(&crate::db::SessionRow {
                profile_id: p_a.id.clone(),
                generation_id: "gen-strict-1".into(),
                pid: Some(6101),
                process_created_at: Some("99999".into()),
                executable_path: Some("C:\\brave.exe".into()),
                windows_session_id: Some(1),
                cdp_port: Some(19222),
                last_known_state: ProfileStatus::Running,
                updated_at: chrono::Utc::now().to_rfc3339(),
            })
            .expect("upsert session");
        let ud_a_no_ctime = ud_a;
        let mon_no_ctime = RuntimeMonitor::with_providers(
            storage.clone(),
            Arc::clone(&mgr.db),
            "inst-no-ctime".into(),
            Arc::new(move || {
                Ok(vec![BraveProcessInfo {
                    pid: 6101,
                    creation_filetime: None,
                    exe_path: Some("C:\\brave.exe".into()),
                    session_id: 1,
                    command_line: None,
                    user_data_dir: Some(ud_a_no_ctime.clone()),
                    cdp_port: Some(19222),
                    is_child_type: false,
                    access_denied: false,
                }])
            }),
            Arc::new(|_| true),
            Arc::new(|port, pid| Some(format!("ws://127.0.0.1:{port}/devtools/browser/noct-{pid}"))),
        );
        let t_no_ct_1 = mon_no_ctime.refresh_now();
        let snap_no_ct = t_no_ct_1.by_profile.get(&p_a.id).unwrap();
        assert_ne!(
            snap_no_ct.generation_id.as_deref(),
            Some("gen-strict-1"),
            "缺少进程创建时间时不得冒认原会话 generation_id"
        );
        let hits_before = mon_no_ctime.metrics().cdp_cache_hits;
        let _ = mon_no_ctime.refresh_now();
        assert_eq!(
            mon_no_ctime.metrics().cdp_cache_hits,
            hits_before,
            "缺少进程创建时间时不得命中或写入 CDP 缓存"
        );
        mon_no_ctime.shutdown();
        mon_cdp.shutdown();

        mgr.shutdown_background_services();
        drop(mgr);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_task3_sql_pagination_2000_profiles_50_accounts_cursor_and_1mib_guard() {
        use std::collections::HashSet;

        let base = std::env::temp_dir().join(format!("browsernest-t3-sql-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let browser_root = base.join("browser_root");
        let storage = make_real_test_storage(&app_data, &browser_root, "inst-t3-sql");
        let mgr = CoreManager::new(storage.clone()).expect("init core");

        // 1. 事务批量写入 2000 个活动环境（其中环境 0 绑定满 50 个账号标签，部分环境带长备注用于 1 MiB 压力边界）
        let now = chrono::Utc::now().to_rfc3339();
        let mut special_50_id = String::new();
        {
            let mut conn = mgr.db.connect().expect("db conn");
            let tx = conn.transaction().expect("tx");
            let mut ins_p = tx
                .prepare(
                    "INSERT INTO profiles (
                        id, name, name_key, notes, search_notes_key, default_url, theme_color,
                        locked, pinned, lifecycle, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, '#E11D48', ?6, ?7, 'active', ?8, ?8)",
                )
                .unwrap();
            let mut ins_a = tx
                .prepare(
                    "INSERT INTO profile_accounts (profile_id, label, label_key, created_at)
                     VALUES (?1, ?2, ?3, ?4)",
                )
                .unwrap();

            for i in 0..2000usize {
                let id = format!("00000000-0000-4000-8000-{i:012}");
                let name = if i % 10 == 0 {
                    format!("小红书矩阵-{i:04}")
                } else {
                    format!("通用环境-{i:04}")
                };
                let name_key = crate::validation::normalize_search_text(&name);
                let notes = if i < 420 {
                    // 为前 420 条配置长备注 + 35 个长标签（合计序列化后 > 1.2 MiB）以实测 1 MiB 单帧拦截边界
                    format!("大载荷环境-{i:04}-{}", "超长备注内容测压".repeat(32))
                } else {
                    format!("常规备注-{i:04}")
                };
                let search_notes_key = crate::validation::normalize_search_text(&notes);
                let locked = if i % 5 == 0 { 1 } else { 0 };
                let pinned = if i < 3 { 1 } else { 0 };
                ins_p
                    .execute(rusqlite::params![
                        id,
                        name,
                        name_key,
                        notes,
                        search_notes_key,
                        locked,
                        pinned,
                        now
                    ])
                    .unwrap();

                if i == 0 {
                    special_50_id = id.clone();
                    for k in 0..50usize {
                        let lbl = format!("满载标签-A-{k:02}");
                        let key = crate::validation::normalize_search_text(&lbl);
                        ins_a
                            .execute(rusqlite::params![id, lbl, key, now])
                            .unwrap();
                    }
                } else if i < 420 {
                    for k in 0..35usize {
                        let lbl = format!("小红书长账号标签-{i:04}-子号编号-{k:02}-专属识别码");
                        let key = crate::validation::normalize_search_text(&lbl);
                        ins_a
                            .execute(rusqlite::params![id, lbl, key, now])
                            .unwrap();
                    }
                } else {
                    let lbl = format!("抖音账号-{i:04}");
                    let key = crate::validation::normalize_search_text(&lbl);
                    ins_a
                        .execute(rusqlite::params![id, lbl, key, now])
                        .unwrap();
                }
            }
            drop(ins_a);
            drop(ins_p);
            tx.commit().unwrap();
        }
        assert_eq!(mgr.db.count_active_profiles().unwrap(), 2000);

        // 2. 验证 2000 环境分页完整遍历（page=1..=10, limit=200）：零重复、零遗漏，且中途修改 last_opened_at 不漂移
        let mut seen_pages: HashSet<String> = HashSet::with_capacity(2000);
        let mut ordered_by_page: Vec<String> = Vec::with_capacity(2000);
        for pg in 1..=10usize {
            let items = mgr
                .list_cli_profiles_filtered(Some(pg), Some(200), None)
                .expect("page query");
            assert_eq!(items.len(), 200);
            if pg == 3 {
                // 翻页途中修改某条记录的 last_opened_at，UUID 字典序分页必须保持严格稳定
                mgr.db.touch_last_opened(&items[0].id).unwrap();
            }
            for item in items {
                assert!(seen_pages.insert(item.id.clone()), "分页不得重复返回 {}", item.id);
                ordered_by_page.push(item.id);
            }
        }
        assert_eq!(seen_pages.len(), 2000);
        // 超出总页数返回空
        assert!(mgr
            .list_cli_profiles_filtered(Some(11), Some(200), None)
            .unwrap()
            .is_empty());

        // 3. 验证游标 cursor 翻页与 page/limit 翻页顺序和全集 100% 一致，且 with_meta 元数据准确
        let mut cursor: Option<String> = None;
        let mut ordered_by_cursor: Vec<String> = Vec::with_capacity(2000);
        let mut cursor_rounds = 0usize;
        loop {
            let page = mgr
                .list_cli_profiles_page(None, Some(250), cursor.as_deref(), None, true)
                .expect("cursor page");
            assert_eq!(page.total, Some(2000));
            for item in &page.items {
                ordered_by_cursor.push(item.id.clone());
            }
            cursor_rounds += 1;
            if !page.has_more {
                assert!(page.next_cursor.is_none());
                break;
            }
            assert!(page.next_cursor.is_some());
            cursor = page.next_cursor;
        }
        assert_eq!(cursor_rounds, 8);
        assert_eq!(ordered_by_cursor, ordered_by_page);

        // 4. 参数边界与冲突校验：cursor 与任意 page（含 page=1）互斥、page=0/limit=0/非法 cursor/超长 search 均报 InvalidArgument；超大 page 返空页
        for bad_page in [1usize, 2usize] {
            let conflict_err = mgr
                .list_cli_profiles_page(
                    Some(bad_page),
                    Some(50),
                    Some("00000000-0000-4000-8000-000000000010"),
                    None,
                    false,
                )
                .unwrap_err();
            assert_eq!(conflict_err.code, ErrorCode::InvalidArgument);
        }
        assert_eq!(
            mgr.list_cli_profiles_page(Some(0), Some(50), None, None, false)
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            mgr.list_cli_profiles_page(Some(1), Some(0), None, None, false)
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            mgr.list_cli_profiles_page(None, Some(50), Some("not-a-uuid"), None, false)
                .unwrap_err()
                .code,
            ErrorCode::InvalidUuid
        );
        assert_eq!(
            mgr.list_cli_profiles_page(Some(1), Some(20), None, Some(&"%".repeat(30_000)), false)
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );
        // 超大 page（usize::MAX）必须安全返回空页而非溢出回绕返首页
        let huge_pg = mgr
            .list_cli_profiles_page(Some(usize::MAX), Some(100), None, None, true)
            .expect("huge page returns empty");
        assert!(huge_pg.items.is_empty());
        assert!(!huge_pg.has_more);
        assert_eq!(huge_pg.total, Some(2000));
        // 游标指向末条或不存在的大 UUID 时返回空页且 has_more == false
        let end_cur = mgr
            .list_cli_profiles_page(
                None,
                Some(50),
                Some("00000000-0000-4000-8000-000000001999"),
                None,
                false,
            )
            .unwrap();
        assert!(end_cur.items.is_empty());
        assert!(!end_cur.has_more);

        // 5. 验证单环境 50 个账号标签完整按页加载，且精确 resolve_profile 命中第 50 个标签绝不串号
        let first_page = mgr
            .list_cli_profiles_filtered(Some(1), Some(10), None)
            .unwrap();
        assert_eq!(first_page[0].id, special_50_id);
        assert_eq!(first_page[0].accounts.len(), 50);
        let resolved = mgr.resolve_profile("满载标签-A-49").expect("resolve 50th label");
        assert_eq!(resolved.id, special_50_id);
        assert_eq!(resolved.matched_by.as_deref(), Some("account"));

        // 6. 验证 IPC profile.list 向后兼容、严格参数类型校验与超长 request_id 1 MiB 防护
        let ipc_arr = mgr.dispatch_ipc_request(
            IpcRequest {
                version: PROTOCOL_VERSION,
                request_id: "t3-ipc-arr".into(),
                method: "profile.list".into(),
                params: json!({ "page": 1, "limit": 5, "search": "小红书矩阵" }),
            },
            || false,
        );
        assert!(ipc_arr.error.is_none());
        let arr_val = ipc_arr.result.unwrap();
        assert!(arr_val.is_array(), "默认 profile.list 必须保持纯 JSON 数组格式以兼容旧 CLI/AI");
        assert_eq!(arr_val.as_array().unwrap().len(), 5);

        let ipc_meta = mgr.dispatch_ipc_request(
            IpcRequest {
                version: PROTOCOL_VERSION,
                request_id: "t3-ipc-meta".into(),
                method: "profile.list".into(),
                params: json!({ "limit": 5, "search": "小红书矩阵", "with_meta": true }),
            },
            || false,
        );
        assert!(ipc_meta.error.is_none());
        let meta_val = ipc_meta.result.unwrap();
        assert_eq!(meta_val["total"].as_u64(), Some(200));
        assert_eq!(meta_val["has_more"].as_bool(), Some(true));
        assert!(meta_val["next_cursor"].as_str().is_some());

        // 非法参数类型绝不静默降级为默认值
        for bad_params in [
            json!({ "limit": -1 }),
            json!({ "page": "2" }),
            json!({ "with_meta": "true" }),
            json!({ "cursor": 123 }),
            json!({ "search": ["bad"] }),
        ] {
            let bad_resp = mgr.dispatch_ipc_request(
                IpcRequest {
                    version: PROTOCOL_VERSION,
                    request_id: "t3-bad-type".into(),
                    method: "profile.list".into(),
                    params: bad_params,
                },
                || false,
            );
            assert_eq!(
                bad_resp.error.as_ref().map(|e| e.code),
                Some(ErrorCode::InvalidArgument)
            );
        }

        // 超长 40 KiB request_id 必须被服务端直接拒绝且返回错误帧严格 < MAX_FRAME_SIZE（不回显超长 ID）
        let huge_req_resp = mgr.dispatch_ipc_request(
            IpcRequest {
                version: PROTOCOL_VERSION,
                request_id: "r".repeat(40 * 1024),
                method: "profile.list".into(),
                params: json!({ "limit": 1 }),
            },
            || false,
        );
        assert_eq!(
            huge_req_resp.error.as_ref().map(|e| e.code),
            Some(ErrorCode::InvalidArgument)
        );
        assert!(huge_req_resp.request_id.is_empty());
        assert!(
            serde_json::to_vec(&huge_req_resp).unwrap().len() < browsernest_protocol::MAX_FRAME_SIZE
        );

        // 7. 验证 1 MiB 真实序列化字节上限保护：全量与分页大页（limit=500，含 420 条大载荷）均报 ResponseTooLarge，调小 limit=50 完整 IpcResponse < 1 MiB
        assert_eq!(
            mgr.list_cli_profiles().unwrap_err().code,
            ErrorCode::ResponseTooLarge
        );
        assert_eq!(
            mgr.list_cli_profiles_filtered(Some(1), Some(500), None)
                .unwrap_err()
                .code,
            ErrorCode::ResponseTooLarge
        );
        let safe_page_resp = mgr.dispatch_ipc_request(
            IpcRequest {
                version: PROTOCOL_VERSION,
                request_id: "t3-safe-50".into(),
                method: "profile.list".into(),
                params: json!({ "page": 1, "limit": 50 }),
            },
            || false,
        );
        assert!(safe_page_resp.error.is_none());
        let safe_frame_bytes = serde_json::to_vec(&safe_page_resp).unwrap().len();
        assert!(
            safe_frame_bytes < browsernest_protocol::MAX_FRAME_SIZE,
            "调小 limit=50 后整包 IpcResponse（{safe_frame_bytes} B）必须小于 1 MiB"
        );

        // 8. 验证 CoreManager::list_profiles_page 与 create_profile/update_profile 备注变更同步 search_notes_key
        let (gui_items, gui_total, gui_has_more, gui_cursor) = mgr
            .list_profiles_page(
                &crate::db::ProfilePageQuery {
                    page: Some(1),
                    limit: Some(10),
                    cursor: None,
                    search: None,
                    lifecycle: None,
                    pinned: None,
                    locked: None,
                    ids_filter: None,
                    sort: crate::db::ProfileSortOrder::PinnedRecentDesc,
                    include_total: true,
                },
                false,
                false,
            )
            .expect("list_profiles_page");
        assert_eq!(gui_items.len(), 10);
        assert_eq!(gui_total, Some(2000));
        assert!(gui_has_more);
        assert!(gui_cursor.is_none());

        let created = mgr
            .create_profile(
                "备注同步环境",
                &[],
                Some("初始备注-ALPHA"),
                None,
                false,
            )
            .expect("create profile");
        assert_eq!(
            mgr.list_cli_profiles_filtered(Some(1), Some(20), Some("初始备注-alpha"))
                .unwrap()
                .len(),
            1
        );
        mgr.update_profile(
            &created.id,
            "备注同步环境",
            &[],
            Some("新全角备注－ＢＥＴＡ"),
            None,
            false,
        )
        .expect("update notes");
        assert!(mgr
            .list_cli_profiles_filtered(Some(1), Some(20), Some("初始备注-alpha"))
            .unwrap()
            .is_empty());
        assert_eq!(
            mgr.list_cli_profiles_filtered(Some(1), Some(20), Some("新全角备注-beta"))
                .unwrap()
                .len(),
            1
        );
        mgr.update_profile(&created.id, "备注同步环境", &[], None, None, false)
            .expect("clear notes");
        assert!(mgr
            .list_cli_profiles_filtered(Some(1), Some(20), Some("新全角备注-beta"))
            .unwrap()
            .is_empty());

        // 9. 验证 2001 环境下 get_active_profile 与 run_doctor 正常返回，且无分页全量查询直接命中 count_active_profiles > 2000 快速拒载
        let active_val = mgr.get_active_profile().expect("active on 2001 profiles");
        assert_eq!(active_val["ok"].as_bool(), Some(true));
        let doctor_val = mgr.run_doctor().expect("doctor on 2001 profiles");
        assert_eq!(doctor_val["ok"].as_bool(), Some(true));
        let over_2000_err = mgr.list_cli_profiles().unwrap_err();
        assert_eq!(over_2000_err.code, ErrorCode::ResponseTooLarge);

        mgr.shutdown_background_services();
        drop(mgr);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn test_gui_sql_pagination_and_disk_usage_hardening() {
        use crate::manager::disk_usage::DiskUsageService;
        use crate::manager::runtime_monitor::RuntimeMonitor;
        use crate::process::BraveProcessInfo;
        use std::thread;
        use std::time::Duration;

        let base = std::env::temp_dir().join(format!("browsernest-gui-page-{}", Uuid::new_v4()));
        let app_data = base.join("app_data");
        let browser_root = base.join("browser_root");
        let storage = make_real_test_storage(&app_data, &browser_root, "inst-gui-p");
        let mut mgr = CoreManager::new(storage.clone()).expect("init core");

        // 1. 创建 5 个覆盖全部筛选维度的环境（普通、锁定、故障、全角备注、模拟运行中）
        let p1 = mgr
            .create_profile("主号-01", &["小红书-G1".into()], Some("全角ＡＢＣ备注"), None, false)
            .unwrap();
        let p2 = mgr
            .create_profile("锁定号-02", &["抖音-G2".into()], Some("VIP账号"), None, true)
            .unwrap();
        let p3 = mgr
            .create_profile("故障号-03", &["视频号-G3".into()], None, None, false)
            .unwrap();
        let p4 = mgr
            .create_profile("普通号-04", &["快手-G4".into()], None, None, false)
            .unwrap();
        let p5 = mgr
            .create_profile("运行号-05", &["小红书-G5".into()], None, None, false)
            .unwrap();
        mgr.db
            .mark_profile_error(&p3.id, None, "模拟磁盘缺失故障")
            .unwrap();

        // 注入运行态监控使 p5 处于 Running，验证翻页时全局 active_running 始终保留且 running 筛选命中 p5
        let ud_p5 = storage
            .profile_user_data_dir(&p5.id)
            .to_string_lossy()
            .to_string();
        let ud_p5_c = ud_p5.clone();
        let mon = Arc::new(RuntimeMonitor::with_providers(
            storage.clone(),
            Arc::clone(&mgr.db),
            "inst-gui-p".into(),
            Arc::new(move || {
                Ok(vec![BraveProcessInfo {
                    pid: 7105,
                    creation_filetime: Some(888),
                    exe_path: Some("C:\\brave.exe".into()),
                    session_id: 1,
                    command_line: None,
                    user_data_dir: Some(ud_p5_c.clone()),
                    cdp_port: Some(19222),
                    is_child_type: false,
                    access_denied: false,
                }])
            }),
            Arc::new(|_| true),
            Arc::new(|port, pid| Some(format!("ws://127.0.0.1:{port}/devtools/browser/p-{pid}"))),
        ));
        let _ = mon.refresh_now();
        mgr.replace_runtime_monitor_for_test(mon);

        // 2. 分页遍历（page_size = 2）与末页越界自动校正
        let pg1 = mgr
            .list_profiles_gui_page(1, 2, None, Some("all"), false, false)
            .unwrap();
        assert_eq!(pg1.items.len(), 2);
        assert_eq!(pg1.total, 5);
        assert_eq!(pg1.total_all, 5);
        assert_eq!(pg1.error_count, 1);
        assert_eq!(pg1.locked_count, 1);
        assert_eq!(pg1.running_count, 1);
        assert!(pg1.has_more);
        assert_eq!(
            pg1.active_running.as_ref().map(|p| p.id.as_str()),
            Some(p5.id.as_str())
        );

        let pg_overflow = mgr
            .list_profiles_gui_page(99, 2, None, Some("all"), false, false)
            .unwrap();
        assert_eq!(pg_overflow.page, 3, "超出末页应自动校正回第 3 页");
        assert_eq!(pg_overflow.items.len(), 1);
        assert_eq!(
            pg_overflow.active_running.as_ref().map(|p| p.id.as_str()),
            Some(p5.id.as_str()),
            "跨页后全局 active_running 必须保持可见"
        );

        // 3. 四种筛选模式 + NFKC 搜索组合
        let only_locked = mgr
            .list_profiles_gui_page(1, 24, None, Some("locked"), false, false)
            .unwrap();
        assert_eq!(only_locked.total, 1);
        assert_eq!(only_locked.items[0].id, p2.id);

        let only_err = mgr
            .list_profiles_gui_page(1, 24, None, Some("error"), false, false)
            .unwrap();
        assert_eq!(only_err.total, 1);
        assert_eq!(only_err.items[0].id, p3.id);

        let only_run = mgr
            .list_profiles_gui_page(1, 24, None, Some("running"), false, false)
            .unwrap();
        assert_eq!(only_run.total, 1);
        assert_eq!(only_run.items[0].id, p5.id);

        let search_nfkc = mgr
            .list_profiles_gui_page(1, 24, Some("abc备注"), Some("all"), false, false)
            .unwrap();
        assert_eq!(search_nfkc.total, 1);
        assert_eq!(search_nfkc.items[0].id, p1.id);

        // total == 0 且传入 page > 1 必须归回第 1 页，杜绝渲染“共 0 个（第 2 页）”
        let empty_pg2 = mgr
            .list_profiles_gui_page(3, 24, Some("绝对不存在的词XYZ"), Some("all"), false, false)
            .unwrap();
        assert_eq!(empty_pg2.total, 0);
        assert_eq!(empty_pg2.page, 1);
        assert!(empty_pg2.items.is_empty());

        assert_eq!(
            mgr.list_profiles_gui_page(1, 24, None, Some("invalid_filter"), false, false)
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );

        // 4. 纯只读脱机分页接口验证（含 total == 0 页码校正与未知 filter 拒绝）
        let offline_pg = CoreManager::read_offline_profiles_page_from_app_data(
            &app_data,
            1,
            2,
            Some("小红书"),
            Some("all"),
        )
        .unwrap();
        assert_eq!(offline_pg.total_all, 5);
        assert_eq!(offline_pg.total, 2);
        assert_eq!(offline_pg.items.len(), 2);

        let offline_empty_pg2 = CoreManager::read_offline_profiles_page_from_app_data(
            &app_data,
            4,
            2,
            Some("不存在关键字"),
            Some("all"),
        )
        .unwrap();
        assert_eq!(offline_empty_pg2.total, 0);
        assert_eq!(offline_empty_pg2.page, 1);

        assert_eq!(
            CoreManager::read_offline_profiles_page_from_app_data(
                &app_data,
                1,
                2,
                None,
                Some("bad_filter")
            )
            .unwrap_err()
            .code,
            ErrorCode::InvalidArgument
        );

        // 验证陈旧运行快照下，若 p5 在 DB 转为 Error，active_running 与 running_count 必须自动剔除它
        mgr.db
            .mark_profile_error(&p5.id, None, "模拟运行中环境进入故障")
            .unwrap();
        let after_p5_err = mgr
            .list_profiles_gui_page(1, 2, None, Some("all"), false, false)
            .unwrap();
        assert!(
            after_p5_err.active_running.is_none(),
            "已进入故障态的环境不得继续作为全局 active_running 展示在顶部横幅"
        );
        assert_eq!(after_p5_err.running_count, 0);

        // 5. DiskUsageService 加固专项验证：批量快照 TTL 超期转 Stale、同目录重建实例 ID 隔离、并发双线程 shutdown
        let svc_a = Arc::new(DiskUsageService::new(
            storage.clone(),
            Some(Duration::from_millis(60)),
        ));
        let svc_b = DiskUsageService::new(storage.clone(), Some(Duration::from_secs(60)));
        assert_ne!(
            svc_a.get_snapshot(&p1.id).storage_identity,
            svc_b.get_snapshot(&p1.id).storage_identity,
            "同目录新建的不同 DiskUsageService 实例必须拥有独立事件实例标识"
        );
        svc_b.shutdown();

        let _ = svc_a.schedule_missing_or_stale(&[p1.id.clone(), p4.id.clone()], &[]);
        // 再次调用应由预过滤直接返回 0（不重复入队）
        let dup_sched = svc_a.schedule_missing_or_stale(std::slice::from_ref(&p1.id), &[]);
        assert_eq!(dup_sched, 0);

        // 等待扫描完成进入 Ready
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let batch = svc_a.get_snapshots_batch(&[p1.id.clone(), p4.id.clone()]);
            if batch[&p1.id].scan_status == DiskSizeStatus::Ready
                && batch[&p4.id].scan_status == DiskSizeStatus::Ready
            {
                break;
            }
            assert!(Instant::now() < deadline, "等待批量快照进入 Ready 超时");
            thread::sleep(Duration::from_millis(20));
        }
        // 等待 60ms TTL 超期后批量查询必须将 Ready 转为 Stale 同时保留有效 size_bytes
        thread::sleep(Duration::from_millis(80));
        let stale_batch = svc_a.get_snapshots_batch(&[p1.id.clone(), p4.id.clone()]);
        assert_eq!(stale_batch[&p1.id].scan_status, DiskSizeStatus::Stale);
        assert!(stale_batch[&p1.id].size_bytes > 0);

        // 并发双线程同时调用 shutdown() 均需安全等待工作线程退出且无死锁
        let s1 = Arc::clone(&svc_a);
        let s2 = Arc::clone(&svc_a);
        let h1 = thread::spawn(move || s1.shutdown());
        let h2 = thread::spawn(move || s2.shutdown());
        h1.join().unwrap();
        h2.join().unwrap();

        mgr.shutdown_background_services();
        drop(mgr);
        let _ = fs::remove_dir_all(&base);
    }
