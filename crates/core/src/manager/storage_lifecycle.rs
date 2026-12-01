use super::*;
use crate::db::PendingOperationRow;
use crate::storage::directory_exists;
use serde::{Deserialize, Serialize};

/// Names are relative to the profile directory and the backup is unique to the intent.
#[derive(Deserialize, Serialize)]
pub(super) struct DataReplacement {
    pub input_name: String,
    pub backup_name: String,
    pub had_current: bool,
    pub request: String,
    pub restored_files: usize,
}

impl DataReplacement {
    fn paths(&self, profile: &Path, operation: &str) -> CoreResult<(PathBuf, PathBuf)> {
        let valid_input = self.input_name == format!(".restore-staging-{operation}")
            || self.input_name.strip_prefix(".user-data-rollback-")
                .is_some_and(|id| validate_uuid(id).is_ok_and(|canonical| canonical == id));
        if validate_uuid(operation)? != operation || !valid_input
            || self.backup_name != format!(".user-data-rollback-{operation}")
            || self.input_name == self.backup_name
        {
            return Err(CoreError::new(ErrorCode::UnsafePath, "未完成替换操作的目录标识无效。"));
        }
        Ok((profile.join(&self.input_name), profile.join(&self.backup_name)))
    }
}

fn ensure_replacement_preferences(directory: &Path) -> CoreResult<()> {
    let prefs = directory.join("Default").join("Preferences");
    check_no_reparse_points_in_ancestors(&prefs)?;
    let preferences: Value = serde_json::from_slice(&fs::read(to_extended_path(&prefs))?)?;
    if !preferences.is_object()
        || ["download", "savefile"].iter().any(|key| preferences.get(key).is_some_and(|v| !v.is_object()))
    {
        return Err(CoreError::new(ErrorCode::StorageError, "无法写入还原数据的 Brave 下载设置。"));
    }
    Ok(())
}

impl CoreManager {
    pub(super) fn begin_purge(&self, profile_id: &str, kind: &str, target: &str) -> CoreResult<PendingOperationRow> {
        let operation_id = Uuid::new_v4().to_string();
        self.db.begin_purge_operation(profile_id, &operation_id, kind, target)?;
        self.db.list_pending_operations_for_profile(profile_id)?.into_iter()
            .find(|op| op.operation_id == operation_id)
            .ok_or_else(|| CoreError::new(ErrorCode::StorageError, "找不到已写入的清理意图。"))
    }

    pub(super) fn purge_paths(&self, op: &PendingOperationRow) -> CoreResult<(PathBuf, PathBuf)> {
        if validate_uuid(&op.profile_id)? != op.profile_id || validate_uuid(&op.operation_id)? != op.operation_id {
            return Err(CoreError::new(ErrorCode::UnsafePath, "清理意图的身份无效。"));
        }
        let name = op.target_path.as_deref().unwrap_or_default();
        let parent = match op.kind.as_str() {
            "purge_trash" => {
                validate_trash_entry_name(name, &op.profile_id)?;
                self.storage.trash_dir()
            }
            "purge_snapshot" if name.strip_prefix(".user-data-rollback-")
                .is_some_and(|id| validate_uuid(id).is_ok_and(|canonical| canonical == id)) => {
                self.storage.profile_dir(&op.profile_id)
            }
            _ => return Err(CoreError::new(ErrorCode::UnsafePath, "清理目标无效。")),
        };
        Ok((parent.join(name), parent.join(format!(".purging-{}", op.operation_id))))
    }

    pub(super) fn resume_purge(&self, op: &PendingOperationRow) -> CoreResult<u64> {
        let result = self.finish_purge(op);
        if let Err(err) = &result {
            let _ = self.db.record_pending_operation_error(&op.operation_id, &err.message);
        }
        result
    }

    fn finish_purge(&self, op: &PendingOperationRow) -> CoreResult<u64> {
        let (source, staged) = self.purge_paths(op)?;
        self.ensure_storage_online()?;
        let mut freed_bytes = 0;
        if op.phase == "purge_intent_recorded" {
            let source_exists = directory_exists(&source)?;
            let staged_exists = directory_exists(&staged)?;
            match (source_exists, staged_exists) {
                (true, false) => fs::rename(to_extended_path(&source), to_extended_path(&staged))?,
                (false, true) => {},
                _ => return Err(CoreError::new(ErrorCode::StorageError, "清理源目录与暂存目录状态冲突。")),
            }
            self.db.update_operation_phase(&op.operation_id, "purge_staged", None)?;
        }
        if op.phase != "purge_removed" {
            if directory_exists(&staged)? {
                freed_bytes = compute_dir_size_bytes(&staged);
                fs::remove_dir_all(to_extended_path(&staged))?;
            }
            self.db.update_operation_phase(&op.operation_id, "purge_removed", None)?;
        }
        if op.kind == "purge_trash" {
            self.db.commit_purge_trash(&op.profile_id, &op.operation_id)?;
        } else {
            self.db.delete_pending_operation(&op.operation_id)?;
        }
        Ok(freed_bytes)
    }

    pub(super) fn pending_data_replacement(&self, profile_id: &str) -> CoreResult<Option<PendingOperationRow>> {
        Ok(self.db.list_pending_operations_for_profile(profile_id)?.into_iter()
            .find(|op| matches!(op.kind.as_str(), "restore_backup" | "swap_snapshot")))
    }

    pub(super) fn ensure_no_data_replacement(&self, profile_id: &str) -> CoreResult<()> {
        if self.pending_data_replacement(profile_id)?.is_some() {
            return Err(CoreError::new(ErrorCode::ProfileBusy, "环境有未完成的数据替换，请重试原操作或重启 BrowserNest。").with_id(profile_id));
        }
        Ok(())
    }

    pub(super) fn record_data_replacement(
        &self, profile_id: &str, operation: &str, kind: &str, replacement: &DataReplacement,
    ) -> CoreResult<()> {
        let (input, backup) = replacement.paths(&self.storage.profile_dir(profile_id), operation)?;
        if directory_exists(&backup)? {
            return Err(CoreError::new(ErrorCode::StorageError, "保底快照路径已存在。"));
        }
        let downloads = self.storage.profile_downloads_dir(profile_id);
        check_no_reparse_points_in_ancestors(&downloads)?;
        ensure_replacement_preferences(&input)?;
        fs::create_dir_all(to_extended_path(&downloads))?;
        // This can fail on malformed Preferences or a locked file. The live directory is still untouched.
        sync_profile_downloads_directory(&input, &downloads)?;
        self.db.begin_data_replacement(profile_id, operation, kind, &serde_json::to_string(replacement)?)
    }

    pub(super) fn retry_data_replacement(&self, op: &PendingOperationRow, kind: &str, request: &str) -> CoreResult<usize> {
        let replacement = Self::read_data_replacement(op)?;
        if op.kind != kind || replacement.request != request {
            return Err(CoreError::new(ErrorCode::ProfileBusy, "请先完成该环境上一次数据替换。"));
        }
        self.resume_data_replacement(&op.profile_id, &op.operation_id, &replacement)?;
        Ok(replacement.restored_files)
    }

    fn read_data_replacement(op: &PendingOperationRow) -> CoreResult<DataReplacement> {
        if op.phase != "replacement_ready" {
            return Err(CoreError::new(ErrorCode::ProfileBusy, "请重启 BrowserNest 完成旧版数据替换事务。"));
        }
        Ok(serde_json::from_str(op.target_path.as_deref().unwrap_or_default())?)
    }

    pub(super) fn finish_data_replacement(&self, op: &PendingOperationRow) -> CoreResult<()> {
        self.resume_data_replacement(&op.profile_id, &op.operation_id, &Self::read_data_replacement(op)?)
    }

    pub(super) fn resume_data_replacement(&self, profile_id: &str, operation: &str, replacement: &DataReplacement) -> CoreResult<()> {
        let result = self.publish_replacement(profile_id, operation, replacement);
        if let Err(err) = &result {
            let _ = self.db.record_pending_operation_error(operation, &err.message);
            self.invalidate_size_cache(profile_id);
        }
        result
    }

    fn publish_replacement(&self, profile_id: &str, operation: &str, replacement: &DataReplacement) -> CoreResult<()> {
        let profile = self.storage.profile_dir(profile_id);
        let current = self.storage.profile_user_data_dir(profile_id);
        let (input, backup) = replacement.paths(&profile, operation)?;
        let has_current = directory_exists(&current)?;
        let has_input = directory_exists(&input)?;
        let has_backup = directory_exists(&backup)?;
        match (has_current, has_input, has_backup, replacement.had_current) {
            (true, true, false, true) => {
                ensure_replacement_preferences(&input)?;
                fs::rename(to_extended_path(&current), to_extended_path(&backup))?;
                fs::rename(to_extended_path(&input), to_extended_path(&current))?;
            }
            (false, true, true, true) | (false, true, false, false) => {
                ensure_replacement_preferences(&input)?;
                fs::rename(to_extended_path(&input), to_extended_path(&current))?;
            }
            (true, false, true, true) | (true, false, false, false) => {
                // Both renames already happened. The remaining work is the SQLite commit.
            }
            _ => return Err(CoreError::new(ErrorCode::StorageError, "数据替换目录状态冲突，已保留全部目录等待核验。")),
        }
        self.db.commit_data_replacement(profile_id, operation).map_err(|error| {
            CoreError::new(error.code, format!("文件已恢复，元数据库提交尚未完成。请重试原操作或重启 BrowserNest。{}", error.message)).with_id(profile_id)
        })
    }
}
