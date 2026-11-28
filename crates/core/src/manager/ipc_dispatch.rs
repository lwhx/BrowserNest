//! Named Pipe IPC 白名单方法路由分发与请求幂等登记。

use super::*;

impl CoreManager {
    /// Named Pipe 白名单方法分发器（内置并发安全 `IpcRequestRegistry` 去重与持久化 `TaskLeaseManager` 租约保护）
    pub fn dispatch_ipc_request<F>(&self, req: IpcRequest, on_ui_activate: F) -> IpcResponse
    where
        F: Fn() -> bool,
    {
        if req.version != PROTOCOL_VERSION {
            return IpcResponse::err(
                req.request_id,
                CoreError::new(
                    ErrorCode::IncompatibleProtocol,
                    format!(
                        "不支持的协议版本 {}（当前核心支持版本 {}）。",
                        req.version, PROTOCOL_VERSION
                    ),
                )
                .to_payload(),
            );
        }

        // 查询历史/进行中 request_id 执行状态（区分 in_progress / completed / failed / not_found）
        if req.method == "request.status" {
            let target_id = req
                .params
                .get("request_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if target_id.trim().is_empty() {
                return IpcResponse::err(
                    req.request_id,
                    CoreError::new(ErrorCode::InvalidArgument, "request.status 必须提供 request_id。")
                        .to_payload(),
                );
            }
            return IpcResponse::ok(req.request_id, self.ipc_registry.query_status(target_id));
        }

        // Bug 02 & 09：执行前原子占位 `in_progress` 并比对 method + canonical(params) 指纹
        let should_track = matches!(
            req.method.as_str(),
            "profile.open" | "profile.close" | "lease.acquire" | "lease.heartbeat" | "lease.release"
        );
        if should_track {
            match self
                .ipc_registry
                .begin_or_replay(&req.request_id, &req.method, &req.params)
            {
                BeginDecision::Proceed => {}
                BeginDecision::Replay(cached) => return cached,
                BeginDecision::Reject(err) => return IpcResponse::err(req.request_id, err),
            }
        }

        let res: CoreResult<Value> = match req.method.as_str() {
            "profile.list" => {
                let page = req
                    .params
                    .get("page")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize);
                let limit = req
                    .params
                    .get("limit")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as usize);
                let search = req.params.get("search").and_then(|v| v.as_str());
                self.list_cli_profiles_filtered(page, limit, search)
                    .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
            }

            "profile.resolve" => {
                let name = req
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                self.resolve_profile(name)
                    .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
            }

            "profile.status" => {
                let id = req.params.get("id").and_then(|v| v.as_str()).unwrap_or("");
                self.get_profile_status(id)
                    .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
            }

            "profile.active" => self.get_active_profile(),

            "system.doctor" => self.run_doctor(),

            "profile.open" => {
                let switch = req
                    .params
                    .get("switch")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let expected_running_id = req
                    .params
                    .get("expected_running_id")
                    .and_then(|v| v.as_str());
                let expected_running_generation_id = req
                    .params
                    .get("expected_running_generation_id")
                    .and_then(|v| v.as_str());
                let lease_id = req.params.get("lease_id").and_then(|v| v.as_str());
                if let Some(name) = req
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    self.open_profile_by_name_guarded(
                        name,
                        switch,
                        expected_running_id,
                        expected_running_generation_id,
                        lease_id,
                        "cli",
                    )
                    .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                } else {
                    let id = req.params.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    self.open_profile_guarded(
                        id,
                        switch,
                        expected_running_id,
                        expected_running_generation_id,
                        lease_id,
                        "cli",
                    )
                    .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                }
            }

            "profile.close" => {
                let current = req
                    .params
                    .get("current")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let lease_id = req.params.get("lease_id").and_then(|v| v.as_str());
                if current {
                    self.close_current_running_profile_guarded(lease_id, "cli")
                        .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                } else if let Some(name) = req
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    self.close_profile_by_name_guarded(name, lease_id, "cli")
                        .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                } else {
                    let id = req.params.get("id").and_then(|v| v.as_str()).unwrap_or("");
                    self.close_profile_guarded(id, lease_id, "cli")
                        .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
                }
            }

            "lease.acquire" => {
                let owner = req
                    .params
                    .get("owner")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let ttl_secs = req.params.get("ttl_secs").and_then(|v| v.as_u64());
                let target = if let Some(name) = req
                    .params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    (name, true)
                } else {
                    (
                        req.params.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                        false,
                    )
                };
                self.acquire_lease(target, owner, ttl_secs)
                    .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
            }

            "lease.heartbeat" => {
                let lease_id = req
                    .params
                    .get("lease_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let ttl_secs = req.params.get("ttl_secs").and_then(|v| v.as_u64());
                self.heartbeat_lease(lease_id, ttl_secs)
                    .and_then(|v| serde_json::to_value(v).map_err(CoreError::from))
            }

            "lease.release" => {
                let lease_id = req
                    .params
                    .get("lease_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                self.release_lease(lease_id)
            }

            "lease.status" => self.get_lease_status().map(|opt| {
                json!({
                    "ok": true,
                    "active": opt.is_some(),
                    "lease": opt,
                })
            }),

            "ui.activate" => {
                let activated = on_ui_activate();
                Ok(json!({ "ok": true, "activated": activated }))
            }

            other => Err(CoreError::new(
                ErrorCode::InvalidArgument,
                format!("拒绝未在白名单内的 IPC 方法：{other}"),
            )),
        };

        let response = match res {
            Ok(val) => IpcResponse::ok(req.request_id.clone(), val),
            Err(e) => IpcResponse::err(req.request_id.clone(), e.to_payload()),
        };
        if should_track {
            self.ipc_registry.finish(&req.request_id, &response);
        }
        response
    }

    pub(super) fn require_brave_exe(&self) -> CoreResult<String> {
        let inst = self.get_brave_installation()?;
        inst.path.ok_or_else(|| {
            CoreError::new(
                ErrorCode::BraveNotFound,
                "未检测到本机官方 Brave 稳定版，请先安装 Brave 或在设置中手动选择 brave.exe。",
            )
        })
    }

    pub(super) fn save_verified_session(
        &self,
        uuid: &str,
        proc: &BraveProcessInfo,
        cdp_port: u16,
        state: ProfileStatus,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        let created = proc.creation_filetime.map(|v| v.to_string());
        let gen_id = self.db.get_session(uuid)?
            .filter(|s| (s.pid.is_none() && s.last_known_state == ProfileStatus::Starting)
                || (s.pid == Some(proc.pid) && s.process_created_at == created))
            .map(|s| s.generation_id)
            .unwrap_or_else(|| Uuid::new_v4().hyphenated().to_string());
        self.db.upsert_session(&SessionRow {
            profile_id: uuid.to_string(),
            generation_id: gen_id,
            pid: Some(proc.pid),
            process_created_at: proc.creation_filetime.map(|v| v.to_string()),
            executable_path: proc.exe_path.clone(),
            windows_session_id: Some(proc.session_id),
            cdp_port: Some(cdp_port),
            last_known_state: state,
            updated_at: now,
        })
    }
}
