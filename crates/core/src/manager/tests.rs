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
