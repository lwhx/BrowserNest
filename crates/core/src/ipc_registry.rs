//! IPC 请求幂等去重与执行状态注册表。
//!
//! 解决两类并发/重放缺陷：
//! 1. 两个相同 `request_id` 并发进入时，先原子登记 `in_progress` 占位，拦截并发重复执行；
//! 2. 绑定 `method + canonical(params)` 指纹，若同一 `request_id` 被误用于不同命令或不同参数，立即拒绝；
//! 3. `request.status` 明确区分 `in_progress` / `completed` / `failed` / `not_found`。

use browsernest_protocol::{ErrorCode, ErrorPayload, IpcResponse};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const IPC_DEDUP_TTL: Duration = Duration::from_secs(180);
const IPC_DEDUP_MAX_ENTRIES: usize = 256;

#[derive(Debug, Clone)]
enum RequestState {
    InProgress,
    Completed(IpcResponse),
    Failed(IpcResponse),
}

#[derive(Debug, Clone)]
struct RequestRecord {
    fingerprint: String,
    method: String,
    state: RequestState,
    updated_at: Instant,
}

/// 原子入口判定结果
pub enum BeginDecision {
    /// 首次进入，已原子占位 `in_progress`，调用方可执行业务逻辑并在结束后调用 `finish`
    Proceed,
    /// 命中已完成/已失败的同指纹历史响应，可直接重放
    Replay(IpcResponse),
    /// 拒绝（并发执行中，或同 `request_id` 被复用到不同方法/参数）
    Reject(ErrorPayload),
}

/// 线程安全有界 IPC 请求注册表
pub struct IpcRequestRegistry {
    inner: Mutex<(HashMap<String, RequestRecord>, VecDeque<String>)>,
}

impl Default for IpcRequestRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl IpcRequestRegistry {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new((HashMap::new(), VecDeque::new())),
        }
    }

    /// 计算 `method + 键排序后的规范 JSON 参数` 的确定性指纹
    pub fn compute_fingerprint(method: &str, params: &Value) -> String {
        let canonical = canonicalize_json(params);
        let serialized = serde_json::to_string(&canonical).unwrap_or_default();
        format!("{method}::{serialized}")
    }

    /// 清理已过期条目（保留仍在 `InProgress` 的活跃条目）
    fn evict_expired(
        map: &mut HashMap<String, RequestRecord>,
        order: &mut VecDeque<String>,
    ) {
        let now = Instant::now();
        while let Some(front_id) = order.front() {
            let should_evict = match map.get(front_id) {
                None => true,
                Some(rec) => {
                    !matches!(rec.state, RequestState::InProgress)
                        && now.saturating_duration_since(rec.updated_at) >= IPC_DEDUP_TTL
                }
            };
            if should_evict {
                if let Some(id) = order.pop_front() {
                    map.remove(&id);
                }
            } else {
                break;
            }
        }
    }

    /// 执行前原子占位或重放判定（严格拒绝含首尾空白的非法 request_id，防止客户端与服务端匹配不一致，Bug 07）
    pub fn begin_or_replay(
        &self,
        request_id: &str,
        method: &str,
        params: &Value,
    ) -> BeginDecision {
        if request_id.is_empty() {
            return BeginDecision::Proceed;
        }
        if request_id != request_id.trim() || request_id.chars().any(char::is_control) {
            return BeginDecision::Reject(ErrorPayload::new(
                ErrorCode::InvalidArgument,
                "request_id 不能包含首尾空白字符或控制字符。",
            ));
        }
        let id = request_id;
        let fp = Self::compute_fingerprint(method, params);
        let Ok(mut guard) = self.inner.lock() else {
            return BeginDecision::Proceed;
        };
        let (map, order) = &mut *guard;
        Self::evict_expired(map, order);

        if let Some(existing) = map.get(id) {
            if existing.fingerprint != fp {
                return BeginDecision::Reject(ErrorPayload::new(
                    ErrorCode::InvalidArgument,
                    format!(
                        "request_id `{id}` 已被其他请求（{}）占用，禁止在不同方法或不同参数间复用同一 request_id。",
                        existing.method
                    ),
                ));
            }
            return match &existing.state {
                RequestState::InProgress => BeginDecision::Reject(ErrorPayload::new(
                    ErrorCode::ProfileBusy,
                    format!(
                        "相同 request_id `{id}` 正在执行中，已拦截并发重复执行；请稍后通过 request-status 查询最终结果。"
                    ),
                )),
                RequestState::Completed(resp) | RequestState::Failed(resp) => {
                    BeginDecision::Replay(resp.clone())
                }
            };
        }

        order.push_back(id.to_string());
        map.insert(
            id.to_string(),
            RequestRecord {
                fingerprint: fp,
                method: method.to_string(),
                state: RequestState::InProgress,
                updated_at: Instant::now(),
            },
        );
        while order.len() > IPC_DEDUP_MAX_ENTRIES {
            // 优先淘汰最早的已完成记录，不淘汰仍在执行中的占位记录
            if let Some(pos) = order.iter().position(|k| {
                map.get(k)
                    .map(|r| !matches!(r.state, RequestState::InProgress))
                    .unwrap_or(true)
            }) {
                if let Some(evicted) = order.remove(pos) {
                    map.remove(&evicted);
                }
            } else {
                break;
            }
        }
        BeginDecision::Proceed
    }

    /// 将占位的 `request_id` 更新为已完成或已失败并缓存最终响应
    pub fn finish(&self, request_id: &str, resp: &IpcResponse) {
        let id = request_id.trim();
        if id.is_empty() {
            return;
        }
        let Ok(mut guard) = self.inner.lock() else {
            return;
        };
        let (map, _) = &mut *guard;
        if let Some(rec) = map.get_mut(id) {
            rec.state = if resp.error.is_none() {
                RequestState::Completed(resp.clone())
            } else {
                RequestState::Failed(resp.clone())
            };
            rec.updated_at = Instant::now();
        }
    }

    /// 按 `request_id` 查询当前状态（明确区分 `in_progress` / `completed` / `failed` / `not_found`）
    pub fn query_status(&self, request_id: &str) -> Value {
        let id = request_id.trim();
        let Ok(mut guard) = self.inner.lock() else {
            return json!({ "ok": true, "found": false, "state": "not_found" });
        };
        let (map, order) = &mut *guard;
        Self::evict_expired(map, order);

        match map.get(id) {
            None => json!({
                "ok": true,
                "found": false,
                "state": "not_found",
            }),
            Some(rec) => match &rec.state {
                RequestState::InProgress => json!({
                    "ok": true,
                    "found": true,
                    "state": "in_progress",
                    "method": rec.method,
                }),
                RequestState::Completed(resp) => json!({
                    "ok": true,
                    "found": true,
                    "state": "completed",
                    "method": rec.method,
                    "cached_response": resp,
                }),
                RequestState::Failed(resp) => json!({
                    "ok": true,
                    "found": true,
                    "state": "failed",
                    "method": rec.method,
                    "cached_response": resp,
                }),
            },
        }
    }
}

/// 递归排序 JSON 对象键名，确保参数顺序不同但语义等价的请求产出一致指纹
fn canonicalize_json(v: &Value) -> Value {
    match v {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> = map
                .iter()
                .map(|(k, val)| (k.clone(), canonicalize_json(val)))
                .collect();
            let mut out = serde_json::Map::new();
            for (k, val) in sorted {
                out.insert(k, val);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_in_progress_blocks_concurrent_duplicate_and_checks_fingerprint() {
        let reg = IpcRequestRegistry::new();
        let p1 = json!({ "name": "抖音-01", "switch": true });
        let p1_reordered = json!({ "switch": true, "name": "抖音-01" });
        let p2 = json!({ "name": "小红书-01", "switch": true });

        // 1. 首次进入占位 InProgress
        assert!(matches!(
            reg.begin_or_replay("req-1", "profile.open", &p1),
            BeginDecision::Proceed
        ));
        assert_eq!(reg.query_status("req-1")["state"], json!("in_progress"));

        // 2. 并发相同请求（键顺序不同但语义一致）应被拦截为 ProfileBusy
        match reg.begin_or_replay("req-1", "profile.open", &p1_reordered) {
            BeginDecision::Reject(err) => assert_eq!(err.code, ErrorCode::ProfileBusy),
            _ => panic!("expected ProfileBusy reject"),
        }

        // 3. 同一 request_id 用于不同方法或不同参数，应被拒绝为 InvalidArgument
        match reg.begin_or_replay("req-1", "profile.close", &p1) {
            BeginDecision::Reject(err) => assert_eq!(err.code, ErrorCode::InvalidArgument),
            _ => panic!("expected InvalidArgument reject for method mismatch"),
        }
        match reg.begin_or_replay("req-1", "profile.open", &p2) {
            BeginDecision::Reject(err) => assert_eq!(err.code, ErrorCode::InvalidArgument),
            _ => panic!("expected InvalidArgument reject for params mismatch"),
        }

        // 4. 完成后可重放且 query_status 报告 completed
        let ok_resp = IpcResponse::ok("req-1".into(), json!({ "ok": true }));
        reg.finish("req-1", &ok_resp);
        assert_eq!(reg.query_status("req-1")["state"], json!("completed"));
        assert!(matches!(
            reg.begin_or_replay("req-1", "profile.open", &p1_reordered),
            BeginDecision::Replay(_)
        ));

        // 5. Bug 07：含首尾空白或控制字符的 request_id 必须拒绝（InvalidArgument），禁止 trim 后静默归一碰撞
        match reg.begin_or_replay(" req-1 ", "profile.open", &p1) {
            BeginDecision::Reject(err) => assert_eq!(err.code, ErrorCode::InvalidArgument),
            _ => panic!("expected InvalidArgument for padded request_id"),
        }
        match reg.begin_or_replay("req\tbad", "profile.open", &p1) {
            BeginDecision::Reject(err) => assert_eq!(err.code, ErrorCode::InvalidArgument),
            _ => panic!("expected InvalidArgument for control char request_id"),
        }
    }
}
