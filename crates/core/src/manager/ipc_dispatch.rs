//! Named Pipe IPC 白名单方法路由分发与请求幂等登记。

use super::*;

impl CoreManager {
    /// Named Pipe 白名单方法分发器（内置并发安全 `IpcRequestRegistry` 去重与持久化 `TaskLeaseManager` 租约保护）
    pub fn dispatch_ipc_request<F>(&self, req: IpcRequest, on_ui_activate: F) -> IpcResponse
    where
        F: Fn() -> bool,
    {
        if let Err(e) = validate_ipc_request_id(&req.request_id) {
            return IpcResponse::err(String::new(), e.to_payload());
        }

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

        // 查询历史/进行中 request_id 执行状态（区分 in_progress / completed / failed / interrupted / not_found）
        // 公开历史永远只返回脱敏副本：绝不暴露 lease_id 等租约凭证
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
            let mut status = match self.ipc_registry.query_status(&self.db, target_id) {
                Ok(status) => status,
                Err(e) => return IpcResponse::err(req.request_id, e.to_payload()),
            };
            // 仅当同进程内仍持有原始打开响应且端点实时核验通过时，才附带连接信息
            if status["method"] == "profile.open" && status["state"] == "completed" {
                let live = self.ipc_registry.cached_open(target_id);
                match live {
                    Some(cached) if cached.error.is_none()
                        && cached.result.as_ref().is_some_and(|v| self.cached_open_endpoint_is_current(v)) =>
                    {
                        status["cached_response"]["result"] = cached.result.unwrap_or(Value::Null);
                        status["connection_expired"] = json!(false);
                    }
                    _ => {
                        if let Some(fields) = status["cached_response"]["result"].as_object_mut() {
                            fields.remove("cdp_url");
                            fields.remove("ws_endpoint");
                            fields.remove("cdp_host");
                            fields.remove("cdp_port");
                        }
                        status["connection_expired"] = json!(true);
                    }
                }
            }
            return IpcResponse::ok(req.request_id, status);
        }

        // Bug 02 & 09：执行前原子占位并比对 method + canonical(params) 指纹（同时落盘，供重启后判定 interrupted）
        let should_track = matches!(
            req.method.as_str(),
            "profile.open" | "profile.close" | "lease.acquire" | "lease.heartbeat" | "lease.release"
        );
        if should_track {
            match self.ipc_registry.begin(&self.db, &req) {
                Ok(BeginDecision::Proceed) => {}
                Ok(BeginDecision::Replay(cached)) => {
                    if req.method == "profile.open" && cached.error.is_none()
                        && !cached.result.as_ref().is_some_and(|v| self.cached_open_endpoint_is_current(v))
                    {
                        return IpcResponse::err(req.request_id, CoreError::new(
                            ErrorCode::StateUnknown,
                            "原打开请求已完成，但原会话的 CDP 连接已经失效。请按 UUID 重新核验。",
                        ).with_details(json!({"original_request_completed": true})).to_payload());
                    }
                    return cached;
                }
                Err(e) => return IpcResponse::err(req.request_id, e.to_payload()),
            }
        }

        let res: CoreResult<Value> = match req.method.as_str() {
            "profile.list" => (|| -> CoreResult<Value> {
                let page = parse_optional_usize_param(&req.params, "page")?;
                let limit = parse_optional_usize_param(&req.params, "limit")?;
                let cursor = parse_optional_str_param(&req.params, "cursor")?;
                let search = parse_optional_str_param(&req.params, "search")?;
                let with_meta = parse_optional_bool_param(&req.params, "with_meta")?.unwrap_or(false);
                if with_meta {
                    let res = self.list_cli_profiles_page(page, limit, cursor, search, true)?;
                    serde_json::to_value(res).map_err(CoreError::from)
                } else {
                    let res = self.list_cli_profiles_page(page, limit, cursor, search, false)?;
                    serde_json::to_value(res.items).map_err(CoreError::from)
                }
            })(),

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

            "profile.active" => (|| -> CoreResult<Value> {
                let all = parse_optional_bool_param(&req.params, "all")?.unwrap_or(false);
                let page = parse_optional_usize_param(&req.params, "page")?;
                let limit = parse_optional_usize_param(&req.params, "limit")?;
                if all {
                    self.get_active_profiles(page, limit)
                } else if page.is_some() || limit.is_some() {
                    Err(CoreError::new(
                        ErrorCode::InvalidArgument,
                        "参数 `page` 和 `limit` 仅可在 `all` 为 true 时使用。",
                    ))
                } else {
                    self.get_active_profile()
                }
            })(),

            "system.doctor" => self.run_doctor(),

            "profile.open" => (|| -> CoreResult<Value> {
                let switch = req
                    .params
                    .get("switch")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let expected_running_id =
                    parse_optional_str_param(&req.params, "expected_running_id")?;
                let expected_running_generation_id =
                    parse_optional_str_param(&req.params, "expected_running_generation_id")?;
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
            })(),

            "profile.close" => {
                let current = req
                    .params
                    .get("current")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let lease_id = req.params.get("lease_id").and_then(|v| v.as_str());
                if current {
                    // `--current` 的目标在 op_lock 内解析后立即固定到请求日志：重放绝不重新选择目标
                    self.close_current_running_profile_pinned(lease_id, "cli", |target| {
                        self.ipc_registry.pin_target(&self.db, &req.request_id, target)
                    })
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

            "lease.status" => (|| -> CoreResult<Value> {
                let all = parse_optional_bool_param(&req.params, "all")?.unwrap_or(false);
                if all {
                    let items = self.get_lease_statuses()?;
                    let result = json!({ "ok": true, "total": items.len(), "items": items });
                    check_json_byte_limit(&result, MAX_FRAME_SIZE - 32 * 1024).map_err(|err| {
                        if err.code == ErrorCode::ResponseTooLarge {
                            CoreError::new(
                                ErrorCode::ResponseTooLarge,
                                "活动租约列表超过 1 MiB 协议帧安全上限。",
                            )
                        } else {
                            err
                        }
                    })?;
                    Ok(result)
                } else {
                    let lease = self.get_lease_status()?;
                    Ok(json!({ "ok": true, "active": lease.is_some(), "lease": lease }))
                }
            })(),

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
            if let Err(e) = self.ipc_registry.finish(&self.db, &req, &response) {
                tracing::error!("持久化 IPC 请求终态失败: {}", e.message);
                return IpcResponse::err(req.request_id, CoreError::new(
                    ErrorCode::StateUnknown, "请求结果无法写入日志，实际效果未知。请通过 request-status 查询。",
                ).to_payload());
            }
        }
        response
    }

    /// 历史打开请求仍保持幂等。仅在原代次和端点实时核验通过时重放连接信息。
    fn cached_open_endpoint_is_current(&self, value: &Value) -> bool {
        let verify = || -> Option<()> {
            let opened: OpenResult = serde_json::from_value(value.clone()).ok()?;
            let _guard = self.op_lock.lock().ok()?;
            self.ensure_storage_online().ok()?;
            let row = self.db.get_profile(&opened.id).ok()??;
            if row.lifecycle != ProfileLifecycle::Active {
                return None;
            }
            let directory = self.storage.profile_user_data_dir(&row.id);
            check_no_reparse_points_in_ancestors(&directory).ok()?;
            let all = enumerate_current_session_brave_processes().ok()?;
            let identity = self.process_identity();
            let occupants = all.iter().filter(|proc| process_uses_profile_dir(proc, &directory));
            let proc = unique_profile_main(occupants, &directory, &identity)?;
            let handle = BraveExitHandle::open(proc).ok()?;
            if handle.exited().ok()? || proc.cdp_port != Some(opened.cdp_port)
                || opened.generation_id.as_deref() != Some(&self.verified_running_generation(&row.id, proc).ok()?)
            {
                return None;
            }
            let endpoint = probe_verified_cdp_version(opened.cdp_port, proc.pid, Duration::from_millis(500))?
                .web_socket_debugger_url?;
            if handle.exited().ok()? {
                return None;
            }
            (endpoint == opened.ws_endpoint).then_some(())
        };
        verify().is_some()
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
        generation_id: &str,
    ) -> CoreResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        self.db.upsert_session(&SessionRow {
            profile_id: uuid.to_string(),
            generation_id: generation_id.to_string(),
            pid: Some(proc.pid),
            process_created_at: proc.creation_filetime.map(|v| v.to_string()),
            executable_path: proc.exe_path.clone(),
            windows_session_id: Some(proc.session_id),
            cdp_port: Some(cdp_port),
            last_known_state: state,
            updated_at: now,
        })?;
        self.cdp_ports.record_running(cdp_port, proc.pid, proc.creation_filetime);
        Ok(())
    }
}

/// 严格解析可选非负整数参数（拒绝负数、浮点数、字符串等非法类型，防静默降级或 32 位截断）
fn parse_optional_usize_param(params: &Value, key: &str) -> CoreResult<Option<usize>> {
    let Some(val) = params.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let raw = val.as_u64().ok_or_else(|| {
        CoreError::new(
            ErrorCode::InvalidArgument,
            format!("参数 `{key}` 必须为非负整数。"),
        )
    })?;
    let parsed = usize::try_from(raw).map_err(|_| {
        CoreError::new(
            ErrorCode::InvalidArgument,
            format!("参数 `{key}` 超出允许的整数范围。"),
        )
    })?;
    Ok(Some(parsed))
}

/// 严格解析可选字符串参数（拒绝数字、对象、数组等非法类型）
fn parse_optional_str_param<'a>(params: &'a Value, key: &str) -> CoreResult<Option<&'a str>> {
    let Some(val) = params.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let s = val.as_str().ok_or_else(|| {
        CoreError::new(
            ErrorCode::InvalidArgument,
            format!("参数 `{key}` 必须为字符串。"),
        )
    })?;
    Ok(Some(s))
}

/// 严格解析可选布尔参数（拒绝字符串 `"true"`、数字等非法类型）
fn parse_optional_bool_param(params: &Value, key: &str) -> CoreResult<Option<bool>> {
    let Some(val) = params.get(key) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let b = val.as_bool().ok_or_else(|| {
        CoreError::new(
            ErrorCode::InvalidArgument,
            format!("参数 `{key}` 必须为布尔值。"),
        )
    })?;
    Ok(Some(b))
}
