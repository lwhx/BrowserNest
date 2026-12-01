//! Durable deduplication for IPC operations with side effects.

use crate::db::Database;
use crate::error::{CoreError, CoreResult};
use crate::system::sha256_hex;
use crate::validation::validate_ipc_request_id;
use browsernest_protocol::{ErrorCode, IpcRequest, IpcResponse, MAX_FRAME_SIZE};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Mutex;
use uuid::Uuid;

const OPEN_CACHE_CAPACITY: usize = 256;
const MAX_HISTORY_RESPONSE: usize = MAX_FRAME_SIZE - 4096;

pub(crate) enum BeginDecision {
    Proceed,
    Replay(IpcResponse),
}

pub struct IpcRequestRegistry {
    epoch: Uuid,
    open_responses: Mutex<VecDeque<IpcResponse>>,
}

struct JournalEntry {
    fingerprint: String,
    method: String,
    epoch: String,
    state: String,
    response: Option<String>,
    target_profile_id: Option<String>,
}

impl IpcRequestRegistry {
    pub fn load_from_db(db: &Database) -> CoreResult<Self> {
        db.connect()?.execute_batch(
            "CREATE TABLE IF NOT EXISTS ipc_request_journal (
                request_key TEXT PRIMARY KEY NOT NULL,
                fingerprint TEXT NOT NULL,
                method TEXT NOT NULL,
                epoch TEXT NOT NULL,
                state TEXT NOT NULL CHECK (state IN ('pending', 'completed', 'failed')),
                response_json TEXT,
                target_profile_id TEXT
            );",
        )?;
        Ok(Self {
            epoch: Uuid::new_v4(),
            open_responses: Mutex::new(VecDeque::new()),
        })
    }

    pub(crate) fn begin(&self, db: &Database, req: &IpcRequest) -> CoreResult<BeginDecision> {
        if req.request_id.is_empty() {
            return Err(CoreError::new(ErrorCode::InvalidArgument, "此操作必须提供 request_id。"));
        }
        validate_ipc_request_id(&req.request_id)?;
        // Value objects serialize in key order with the workspace's serde_json configuration.
        let fingerprint = sha256_hex(&serde_json::to_vec(&(&req.method, &req.params))?);
        let key = request_key(&req.request_id);
        let conn = db.connect()?;
        let inserted = conn.execute(
            "INSERT INTO ipc_request_journal (request_key, fingerprint, method, epoch, state)
             VALUES (?1, ?2, ?3, ?4, 'pending') ON CONFLICT(request_key) DO NOTHING",
            params![key, fingerprint, req.method, self.epoch.to_string()],
        )?;
        if inserted == 1 {
            return Ok(BeginDecision::Proceed);
        }
        let entry = read_entry(&conn, &key)?.ok_or_else(journal_error)?;
        drop(conn);
        if entry.fingerprint != fingerprint {
            return Err(CoreError::new(ErrorCode::InvalidArgument, "request_id 已用于其他方法或参数。"));
        }
        match self.state(&entry) {
            "in_progress" => Err(CoreError::new(ErrorCode::ProfileBusy, "此请求正在执行，请通过 request-status 查询。")),
            "interrupted" => Err(CoreError::new(ErrorCode::StateUnknown, "原请求执行中断，实际效果未知。请通过 request-status 核验。")
                .with_details(json!({"interrupted": true, "effect_unknown": true}))),
            "completed" if entry.method == "lease.acquire" => {
                Err(CoreError::new(ErrorCode::StateUnknown,
                    "原租约申请已完成，凭证无法通过请求历史恢复。请使用已有凭证或等待租约到期。")
                    .with_details(json!({"original_request_completed": true, "credential_available": false})))
            }
            _ => {
                let response = self.cached_open(&req.request_id).or(entry.response(&req.request_id)?)
                    .ok_or_else(journal_error)?;
                Ok(BeginDecision::Replay(response))
            }
        }
    }

    pub(crate) fn finish(&self, db: &Database, req: &IpcRequest, response: &IpcResponse) -> CoreResult<()> {
        let state = if response.error.is_some() { "failed" } else { "completed" };
        let mut saved = response.clone();
        saved.request_id.clear();
        if let Some(error) = saved.error.as_mut() {
            // Diagnostics can contain arbitrary input. Persist the code and a fixed message.
            error.message = "原请求失败。".into();
            error.id = None;
            error.details = None;
        }
        if let Some(result) = saved.result.as_mut() {
            redact_result(result, req.params.get("lease_id").and_then(Value::as_str));
        }
        let mut raw = serde_json::to_string(&saved)?;
        if raw.len() > MAX_HISTORY_RESPONSE {
            raw = serde_json::to_string(&IpcResponse::err(String::new(), CoreError::new(
                ErrorCode::ResponseTooLarge, "原请求响应超过历史记录上限。",
            ).to_payload()))?;
        }
        let updated = db.connect()?.execute(
            "UPDATE ipc_request_journal SET state = ?2, response_json = ?3
             WHERE request_key = ?1 AND epoch = ?4 AND state = 'pending'",
            params![request_key(&req.request_id), state, raw, self.epoch.to_string()],
        )?;
        if updated != 1 {
            return Err(journal_error());
        }
        if req.method == "profile.open" && response.error.is_none() {
            if let Ok(mut cache) = self.open_responses.lock() {
                if cache.len() >= OPEN_CACHE_CAPACITY {
                    cache.pop_front();
                }
                cache.push_back(response.clone());
            }
        }
        Ok(())
    }

    pub(crate) fn query_status(&self, db: &Database, request_id: &str) -> CoreResult<Value> {
        validate_ipc_request_id(request_id)?;
        let entry = {
            let conn = db.connect()?;
            read_entry(&conn, &request_key(request_id))?
        };
        let Some(entry) = entry else {
            return Ok(json!({"ok": true, "found": false, "state": "not_found"}));
        };
        let state = self.state(&entry);
        let mut status = json!({"ok": true, "found": true, "state": state, "method": entry.method});
        if let Some(target) = &entry.target_profile_id {
            status["target_profile_id"] = json!(target);
        }
        if let Some(response) = entry.response(request_id)? {
            status["cached_response"] = serde_json::to_value(response)?;
        }
        if state == "interrupted" {
            status["effect_unknown"] = json!(true);
        }
        Ok(status)
    }

    fn state<'a>(&self, entry: &'a JournalEntry) -> &'a str {
        if entry.state != "pending" {
            &entry.state
        } else if entry.epoch == self.epoch.to_string() {
            "in_progress"
        } else {
            "interrupted"
        }
    }

    /// Fix the resolved target of `close --current` before acting; replays and status reuse it and never re-resolve.
    pub(crate) fn pin_target(&self, db: &Database, request_id: &str, profile_id: &str) -> CoreResult<()> {
        let updated = db.connect()?.execute(
            "UPDATE ipc_request_journal SET target_profile_id = ?2
             WHERE request_key = ?1 AND epoch = ?3 AND state = 'pending'",
            params![request_key(request_id), profile_id, self.epoch.to_string()],
        )?;
        if updated != 1 {
            return Err(journal_error());
        }
        Ok(())
    }

    pub(crate) fn cached_open(&self, request_id: &str) -> Option<IpcResponse> {
        self.open_responses.lock().ok()?.iter().find(|response| response.request_id == request_id).cloned()
    }
}

impl JournalEntry {
    fn response(&self, request_id: &str) -> CoreResult<Option<IpcResponse>> {
        self.response.as_ref().map(|raw| {
            let mut response: IpcResponse = serde_json::from_str(raw)?;
            response.request_id = request_id.to_owned();
            Ok(response)
        }).transpose()
    }
}

fn request_key(id: &str) -> String {
    sha256_hex(id.as_bytes())
}

fn read_entry(conn: &Connection, key: &str) -> CoreResult<Option<JournalEntry>> {
    Ok(conn.query_row(
        "SELECT fingerprint, method, epoch, state, response_json, target_profile_id
         FROM ipc_request_journal WHERE request_key = ?1",
        [key],
        |row| Ok(JournalEntry {
            fingerprint: row.get(0)?, method: row.get(1)?, epoch: row.get(2)?,
            state: row.get(3)?, response: row.get(4)?, target_profile_id: row.get(5)?,
        }),
    ).optional()?)
}

fn journal_error() -> CoreError {
    CoreError::new(ErrorCode::StateUnknown, "无法核验原请求的日志，请通过 request-status 查询结果。")
}

fn redact_result(value: &mut Value, credential: Option<&str>) {
    match value {
        Value::Object(fields) => {
            for key in ["lease_id", "cdp_host", "cdp_port", "cdp_url", "ws_endpoint"] {
                fields.remove(key);
            }
            for child in fields.values_mut() {
                redact_result(child, credential);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| redact_result(item, credential)),
        Value::String(text) => {
            if let Some(secret) = credential.map(str::trim).filter(|secret| !secret.is_empty()) {
                *text = text.replace(secret, "[redacted]");
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use browsernest_protocol::PROTOCOL_VERSION;
    use std::path::Path;

    fn request(id: &str, method: &str, params: Value) -> IpcRequest {
        IpcRequest { version: PROTOCOL_VERSION, request_id: id.into(), method: method.into(), params }
    }

    #[test]
    fn completed_and_pending_ids_survive_database_reopen() {
        let path = std::env::temp_dir().join(format!("bn-ipc-{}.sqlite", Uuid::new_v4()));
        let done = request("done", "profile.close", json!({"current": true}));
        let pending = request("pending", "profile.close", json!({"current": true}));
        let db = Database::open(&path).unwrap();
        let journal = IpcRequestRegistry::load_from_db(&db).unwrap();
        for req in [&done, &pending] {
            assert!(matches!(journal.begin(&db, req).unwrap(), BeginDecision::Proceed));
            assert_eq!(journal.begin(&db, req).err().unwrap().code, ErrorCode::ProfileBusy);
        }
        let response = IpcResponse::ok(done.request_id.clone(), json!({"id": "original-profile"}));
        journal.finish(&db, &done, &response).unwrap();
        drop(db);

        let db = Database::open(&path).unwrap();
        let journal = IpcRequestRegistry::load_from_db(&db).unwrap();
        let BeginDecision::Replay(replay) = journal.begin(&db, &done).unwrap() else { panic!("expected replay") };
        assert_eq!(replay.result, response.result);
        assert_eq!(journal.query_status(&db, "pending").unwrap()["state"], "interrupted");
        assert_eq!(journal.begin(&db, &pending).err().unwrap().code, ErrorCode::StateUnknown);
        let changed = request("done", "profile.close", json!({"id": "different-profile"}));
        assert_eq!(journal.begin(&db, &changed).err().unwrap().code, ErrorCode::InvalidArgument);
        drop(db);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn status_and_journal_omit_lease_credentials() {
        let db = Database::open(Path::new(":memory:")).unwrap();
        let journal = IpcRequestRegistry::load_from_db(&db).unwrap();
        let req = request("renew", "lease.heartbeat", json!({"lease_id": "synthetic-credential", "ttl_secs": 30}));
        assert!(matches!(journal.begin(&db, &req).unwrap(), BeginDecision::Proceed));
        let reordered = request("renew", "lease.heartbeat", json!({"ttl_secs": 30, "lease_id": "synthetic-credential"}));
        assert_eq!(journal.begin(&db, &reordered).err().unwrap().code, ErrorCode::ProfileBusy);
        journal.finish(&db, &req, &IpcResponse::ok(req.request_id.clone(), json!({
            "lease_id": "synthetic-credential", "profile_id": "profile-a",
        }))).unwrap();
        let status = journal.query_status(&db, &req.request_id).unwrap();
        assert_eq!(status["state"], "completed");
        assert!(!status.to_string().contains("lease_id"));
        let conn = db.connect().unwrap();
        let entry = read_entry(&conn, &request_key(&req.request_id)).unwrap().unwrap();
        assert!(!entry.fingerprint.contains("synthetic-credential"));
        assert!(!entry.response.unwrap().contains("synthetic-credential"));
        drop(conn);
        let BeginDecision::Replay(response) = journal.begin(&db, &reordered).unwrap() else { panic!("expected replay") };
        assert!(response.result.unwrap().get("lease_id").is_none());
    }

    #[test]
    fn open_response_eviction_keeps_the_durable_record() {
        let db = Database::open(Path::new(":memory:")).unwrap();
        let journal = IpcRequestRegistry::load_from_db(&db).unwrap();
        for index in 0..=OPEN_CACHE_CAPACITY {
            let id = format!("open-{index}");
            let req = request(&id, "profile.open", json!({"name": "A"}));
            assert!(matches!(journal.begin(&db, &req).unwrap(), BeginDecision::Proceed));
            journal.finish(&db, &req, &IpcResponse::ok(id, json!({"id": "profile-a", "ws_endpoint": "transient"}))).unwrap();
        }
        assert!(journal.cached_open("open-0").is_none());
        let req = request("open-0", "profile.open", json!({"name": "A"}));
        let BeginDecision::Replay(response) = journal.begin(&db, &req).unwrap() else { panic!("expected replay") };
        let result = response.result.unwrap();
        assert_eq!(result["id"], "profile-a");
        assert!(result.get("ws_endpoint").is_none());
    }
}
