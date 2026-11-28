//! BrowserNest 独立控制台 CLI（`browsernest-cli.exe`）
//!
//! 仅供本地 AI 或脚本调用：
//! - stdout 仅输出稳定纯净的 UTF-8 JSON，子进程全部重定向至 null 杜绝杂讯污染；
//! - 严格通过当前用户 Named Pipe 与单实例核心通信，不直接写数据库或自行启动 Brave；
//! - 核心未运行时，在核验存储已配置后通过同安装目录 `browsernest.exe --background` 自动拉起核心。

use browsernest_core::ipc::{send_pipe_request, CLI_IPC_TIMEOUT, CLI_SPAWN_READY_TIMEOUT};
use browsernest_core::process::spawn_detached_no_inherit;
use browsernest_core::storage::load_and_verify_storage;
use browsernest_protocol::{ErrorCode, ErrorPayload, IpcRequest, PROTOCOL_VERSION};
use clap::{Parser, Subcommand};
use serde_json::{json, Value};
use std::process::ExitCode;
use std::thread;
use std::time::{Duration, Instant};
use uuid::Uuid;

#[derive(Parser, Debug)]
#[command(
    name = "browsernest-cli",
    version,
    about = "BrowserNest 本地 AI 控制接口（纯净 JSON 输出，精准打开指定账号 Brave 浏览器）"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// 列出全部活动环境及其真实运行状态（支持 --page / --limit / --cursor / --search 分页过滤，防超 1 MiB 协议上限）
    List {
        /// 可选页码（从 1 开始，配合 --limit 使用；不可与 --cursor 同时使用）
        #[arg(long, conflicts_with = "cursor")]
        page: Option<usize>,
        /// 可选每页条数上限（1..=500）
        #[arg(long)]
        limit: Option<usize>,
        /// 可选游标（上一页末尾环境 UUID，实现无 OFFSET 稳定高速翻页；不可与 --page 同时使用）
        #[arg(long, conflicts_with = "page")]
        cursor: Option<String>,
        /// 可选按环境名称、账号标签、备注或 UUID 子串过滤
        #[arg(long)]
        search: Option<String>,
        /// 可选：返回包含 items / total / has_more / next_cursor 的分页元数据对象（默认返回数组以兼容旧脚本）
        #[arg(long, default_value_t = false)]
        with_meta: bool,
        /// 显式输出 JSON（默认即为 JSON）
        #[arg(long, default_value_t = true)]
        json: bool,
    },
    /// 按完整规范化名称精确查询唯一环境（禁止模糊匹配）
    Resolve {
        /// 完整环境名称
        #[arg(long)]
        name: String,
        #[arg(long, default_value_t = true)]
        json: bool,
    },
    /// 查询指定 UUID 环境的当前状态与 CDP 信息
    Status {
        /// 完整 UUID v4
        #[arg(long)]
        id: String,
        #[arg(long, default_value_t = true)]
        json: bool,
    },
    /// 单开启动或复用指定浏览器（支持 --id 或 --name 精确指定，支持 --switch 自动切号与租约校验）
    Open {
        /// 完整 UUID v4（与 --name 二选一）
        #[arg(long, conflicts_with = "name")]
        id: Option<String>,
        /// 环境主名称或绑定的账号标签，如 "抖音-01"（与 --id 二选一，严格精确匹配）
        #[arg(long, conflicts_with = "id")]
        name: Option<String>,
        /// 若有其他受管浏览器正在运行，自动优雅关闭旧浏览器再打开目标浏览器
        #[arg(long, default_value_t = false)]
        switch: bool,
        /// 可选：切号时校验预期要关闭的运行中环境 UUID，避免误关新切换的环境
        #[arg(long)]
        expected_running_id: Option<String>,
        /// 可选：切号时校验预期要关闭的运行代次 generation_id
        #[arg(long)]
        expected_running_generation_id: Option<String>,
        /// 可选：持有当前独占租约的 lease_id（供任务切号/操作使用）
        #[arg(long)]
        lease_id: Option<String>,
        /// 可选：调用方自定义幂等 request_id（相同 ID 重试时直接返回上次执行结果）
        #[arg(long)]
        request_id: Option<String>,
        #[arg(long, default_value_t = true)]
        json: bool,
    },
    /// 优雅关闭受管浏览器（支持 --id、--name 或 --current 关闭当前运行中的唯一环境）
    Close {
        /// 完整 UUID v4
        #[arg(long, conflicts_with_all = ["name", "current"])]
        id: Option<String>,
        /// 环境主名称或绑定的账号标签（如 "抖音-01"）
        #[arg(long, conflicts_with_all = ["id", "current"])]
        name: Option<String>,
        /// 直接优雅关闭当前正在运行的唯一受管浏览器（单开模式收尾专用）
        #[arg(long, default_value_t = false, conflicts_with_all = ["id", "name"])]
        current: bool,
        /// 可选：持有独占租约的 lease_id
        #[arg(long)]
        lease_id: Option<String>,
        /// 可选：调用方自定义幂等 request_id
        #[arg(long)]
        request_id: Option<String>,
        #[arg(long, default_value_t = true)]
        json: bool,
    },
    /// AI 任务独占租约管理（租约有效期间禁止其他任务切号或关闭当前账号浏览器）
    Lease {
        #[command(subcommand)]
        action: LeaseCommands,
    },
    /// 按 request_id 查询核心缓存的最近执行结果（用于通信中断后核实是否已执行）
    RequestStatus {
        #[arg(long)]
        request_id: String,
        #[arg(long, default_value_t = true)]
        json: bool,
    },
    /// 一键查询单开模式下当前正在运行的唯一受管环境及 CDP 地址
    Active {
        #[arg(long, default_value_t = true)]
        json: bool,
    },
    /// 一键健康诊断：输出存储在线状态、Brave 路径、活动环境、租约与可用 CDP 端口
    Doctor {
        #[arg(long, default_value_t = true)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
enum LeaseCommands {
    /// 为指定环境申请独占租约
    Acquire {
        #[arg(long, conflicts_with = "name")]
        id: Option<String>,
        #[arg(long, conflicts_with = "id")]
        name: Option<String>,
        /// 任务/Agent 标识名，例如 "hermes-xhs-publish"
        #[arg(long)]
        owner: String,
        /// 租约有效期（秒，默认 120，范围 5..600）
        #[arg(long)]
        ttl_secs: Option<u64>,
        /// 可选：调用方自定义幂等 request_id（相同 ID 重试直接重放结果）
        #[arg(long)]
        request_id: Option<String>,
        #[arg(long, default_value_t = true)]
        json: bool,
    },
    /// 续期已有租约
    Heartbeat {
        #[arg(long)]
        lease_id: String,
        #[arg(long)]
        ttl_secs: Option<u64>,
        /// 可选：调用方自定义幂等 request_id
        #[arg(long)]
        request_id: Option<String>,
        #[arg(long, default_value_t = true)]
        json: bool,
    },
    /// 释放已有租约
    Release {
        #[arg(long)]
        lease_id: String,
        /// 可选：调用方自定义幂等 request_id
        #[arg(long)]
        request_id: Option<String>,
        #[arg(long, default_value_t = true)]
        json: bool,
    },
    /// 查询当前活动租约状态
    Status {
        #[arg(long, default_value_t = true)]
        json: bool,
    },
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            if e.use_stderr() {
                let payload = ErrorPayload::new(
                    ErrorCode::InvalidArgument,
                    format!("命令参数无效：{}", e.to_string().trim()),
                );
                print_json(&payload);
                return ExitCode::from(ErrorCode::InvalidArgument.exit_code() as u8);
            } else {
                let _ = e.print();
                return ExitCode::SUCCESS;
            }
        }
    };

    let (method, params, custom_req_id) = match cli.command {
        Commands::List {
            page,
            limit,
            cursor,
            search,
            with_meta,
            ..
        } => {
            let mut p = json!({});
            if let Some(pg) = page {
                p["page"] = json!(pg);
            }
            if let Some(lim) = limit {
                p["limit"] = json!(lim);
            }
            if let Some(cur) = cursor.filter(|s| !s.trim().is_empty()) {
                p["cursor"] = json!(cur);
            }
            if let Some(q) = search.filter(|s| !s.trim().is_empty()) {
                p["search"] = json!(q);
            }
            if with_meta {
                p["with_meta"] = json!(true);
            }
            ("profile.list", p, None)
        }
        Commands::Resolve { name, .. } => ("profile.resolve", json!({ "name": name }), None),
        Commands::Status { id, .. } => ("profile.status", json!({ "id": id }), None),
        Commands::Open {
            id,
            name,
            switch,
            expected_running_id,
            expected_running_generation_id,
            lease_id,
            request_id,
            ..
        } => {
            let mut p = json!({ "switch": switch });
            if let Some(exp) = expected_running_id {
                p["expected_running_id"] = json!(exp);
            }
            if let Some(exp_gen) = expected_running_generation_id {
                p["expected_running_generation_id"] = json!(exp_gen);
            }
            if let Some(lid) = lease_id {
                p["lease_id"] = json!(lid);
            }
            if let Some(id_val) = id {
                p["id"] = json!(id_val);
                ("profile.open", p, request_id)
            } else if let Some(name_val) = name {
                p["name"] = json!(name_val);
                ("profile.open", p, request_id)
            } else {
                let payload = ErrorPayload::new(
                    ErrorCode::InvalidArgument,
                    "open 命令必须提供 --id <UUID> 或 --name <环境名/账号标签>。",
                );
                print_json(&payload);
                return ExitCode::from(ErrorCode::InvalidArgument.exit_code() as u8);
            }
        }
        Commands::Close {
            id,
            name,
            current,
            lease_id,
            request_id,
            ..
        } => {
            let mut p = json!({});
            if let Some(lid) = lease_id {
                p["lease_id"] = json!(lid);
            }
            if current {
                p["current"] = json!(true);
                ("profile.close", p, request_id)
            } else if let Some(id_val) = id {
                p["id"] = json!(id_val);
                ("profile.close", p, request_id)
            } else if let Some(name_val) = name {
                p["name"] = json!(name_val);
                ("profile.close", p, request_id)
            } else {
                let payload = ErrorPayload::new(
                    ErrorCode::InvalidArgument,
                    "close 命令必须提供 --id <UUID>、--name <名称/标签> 或 --current。",
                );
                print_json(&payload);
                return ExitCode::from(ErrorCode::InvalidArgument.exit_code() as u8);
            }
        }
        Commands::Lease { action } => match action {
            LeaseCommands::Acquire {
                id,
                name,
                owner,
                ttl_secs,
                request_id,
                ..
            } => {
                let mut p = json!({ "owner": owner });
                if let Some(ttl) = ttl_secs {
                    p["ttl_secs"] = json!(ttl);
                }
                if let Some(id_val) = id {
                    p["id"] = json!(id_val);
                    ("lease.acquire", p, request_id)
                } else if let Some(name_val) = name {
                    p["name"] = json!(name_val);
                    ("lease.acquire", p, request_id)
                } else {
                    let payload = ErrorPayload::new(
                        ErrorCode::InvalidArgument,
                        "lease acquire 必须提供 --id 或 --name。",
                    );
                    print_json(&payload);
                    return ExitCode::from(ErrorCode::InvalidArgument.exit_code() as u8);
                }
            }
            LeaseCommands::Heartbeat {
                lease_id,
                ttl_secs,
                request_id,
                ..
            } => {
                let mut p = json!({ "lease_id": lease_id });
                if let Some(ttl) = ttl_secs {
                    p["ttl_secs"] = json!(ttl);
                }
                ("lease.heartbeat", p, request_id)
            }
            LeaseCommands::Release {
                lease_id,
                request_id,
                ..
            } => ("lease.release", json!({ "lease_id": lease_id }), request_id),
            LeaseCommands::Status { .. } => ("lease.status", json!({}), None),
        },
        Commands::RequestStatus { request_id, .. } => {
            ("request.status", json!({ "request_id": request_id }), None)
        }
        Commands::Active { .. } => ("profile.active", json!({}), None),
        Commands::Doctor { .. } => ("system.doctor", json!({}), None),
    };

    let request_id = match resolve_request_id(custom_req_id) {
        Ok(id) => id,
        Err(payload) => {
            print_json(&payload);
            return ExitCode::from(payload.code.exit_code() as u8);
        }
    };

    let req = IpcRequest {
        version: PROTOCOL_VERSION,
        request_id,
        method: method.to_string(),
        params,
    };

    match call_core_with_auto_start(&req) {
        Ok(val) => {
            print_json(&val);
            ExitCode::SUCCESS
        }
        Err(err_payload) => {
            let code = err_payload.code.exit_code() as u8;
            print_json(&err_payload);
            ExitCode::from(code)
        }
    }
}

/// 发送 IPC 请求；若核心未运行且存储已合法配置，则从同安装目录静默拉起 `browsernest.exe --background` 后重试
fn call_core_with_auto_start(req: &IpcRequest) -> Result<Value, ErrorPayload> {
    match send_pipe_request(req, CLI_IPC_TIMEOUT) {
        Ok(resp) => extract_response(resp),
        Err(first_err) if first_err.code == ErrorCode::CoreUnavailable => {
            if let Err(storage_err) = load_and_verify_storage() {
                return Err(storage_err.to_payload());
            }

            spawn_background_core()?;

            let deadline = Instant::now() + CLI_SPAWN_READY_TIMEOUT;
            loop {
                match send_pipe_request(req, CLI_IPC_TIMEOUT) {
                    Ok(resp) => return extract_response(resp),
                    Err(e) if e.code == ErrorCode::CoreUnavailable => {
                        if Instant::now() >= deadline {
                            return Err(ErrorPayload::new(
                                ErrorCode::CoreUnavailable,
                                "已尝试启动后台核心，但等待管道就绪超时（8 秒）。",
                            ));
                        }
                        thread::sleep(Duration::from_millis(200));
                    }
                    Err(e) => return Err(e.to_payload()),
                }
            }
        }
        Err(e) => Err(e.to_payload()),
    }
}

/// 从 CLI 所在同一安装目录静默启动 `browsernest.exe --background`（全标准流置 null）
fn spawn_background_core() -> Result<(), ErrorPayload> {
    let cli_exe = std::env::current_exe().map_err(|e| {
        ErrorPayload::new(
            ErrorCode::InternalError,
            format!("无法获取 CLI 自身路径：{e}"),
        )
    })?;
    let exe_dir = cli_exe.parent().ok_or_else(|| {
        ErrorPayload::new(ErrorCode::InternalError, "无法解析 CLI 所在目录。")
    })?;

    let core_exe = exe_dir.join("browsernest.exe");
    if !core_exe.exists() || !core_exe.is_file() {
        return Err(ErrorPayload::new(
            ErrorCode::CoreUnavailable,
            format!(
                "同目录下未找到核心程序 {}，请先运行 BrowserNest 或修复安装。",
                core_exe.display()
            ),
        ));
    }

    spawn_detached_no_inherit(&core_exe, &["--background".to_string()]).map_err(|e| {
        ErrorPayload::new(
            ErrorCode::CoreUnavailable,
            format!("启动后台核心失败：{}", e.message),
        )
    })?;
    Ok(())
}

fn extract_response(resp: browsernest_protocol::IpcResponse) -> Result<Value, ErrorPayload> {
    if let Some(err) = resp.error {
        return Err(err);
    }
    resp.result.ok_or_else(|| {
        ErrorPayload::new(ErrorCode::IncompatibleProtocol, "核心响应缺少 result 字段。")
    })
}

/// 校验调用方传入的 `--request-id`：禁止空串、首尾空白或控制字符（Bug 07 & 08）
fn resolve_request_id(custom: Option<String>) -> Result<String, ErrorPayload> {
    match custom {
        None => Ok(Uuid::new_v4().hyphenated().to_string()),
        Some(raw) => {
            if raw.is_empty()
                || raw != raw.trim()
                || raw.chars().any(|c| c.is_control())
                || raw.len() > 128
            {
                return Err(ErrorPayload::new(
                    ErrorCode::InvalidArgument,
                    "request_id 无效：不能为空、不能包含首尾空白或控制字符，且长度不能超过 128。",
                ));
            }
            Ok(raw)
        }
    }
}

fn print_json<T: serde::Serialize>(val: &T) {
    match serde_json::to_string_pretty(val) {
        Ok(s) => println!("{s}"),
        Err(_) => println!(
            r#"{{"ok":false,"code":"INTERNAL_ERROR","message":"JSON 序列化失败"}}"#
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cli_parse_list_pagination_and_search() {
        let cli = Cli::try_parse_from([
            "browsernest-cli",
            "list",
            "--page",
            "2",
            "--limit",
            "50",
            "--search",
            "小红书",
        ])
        .unwrap();
        match cli.command {
            Commands::List {
                page,
                limit,
                cursor,
                search,
                with_meta,
                ..
            } => {
                assert_eq!(page, Some(2));
                assert_eq!(limit, Some(50));
                assert_eq!(cursor, None);
                assert_eq!(search.as_deref(), Some("小红书"));
                assert!(!with_meta);
            }
            _ => panic!("expected List command"),
        }

        let cli_cursor = Cli::try_parse_from([
            "browsernest-cli",
            "list",
            "--cursor",
            "00000000-0000-4000-8000-000000000001",
            "--limit",
            "20",
            "--with-meta",
        ])
        .unwrap();
        match cli_cursor.command {
            Commands::List {
                page,
                limit,
                cursor,
                with_meta,
                ..
            } => {
                assert_eq!(page, None);
                assert_eq!(limit, Some(20));
                assert_eq!(
                    cursor.as_deref(),
                    Some("00000000-0000-4000-8000-000000000001")
                );
                assert!(with_meta);
            }
            _ => panic!("expected List command with cursor"),
        }

        // 验证 --page 与 --cursor 互斥（无论 --page 1 还是 --page 2 均被 clap 拦截）
        let conflict = Cli::try_parse_from([
            "browsernest-cli",
            "list",
            "--page",
            "1",
            "--cursor",
            "00000000-0000-4000-8000-000000000001",
        ]);
        assert!(conflict.is_err());
    }

    #[test]
    fn test_cli_parse_lease_commands_with_request_id() {
        let acq = Cli::try_parse_from([
            "browsernest-cli",
            "lease",
            "acquire",
            "--name",
            "抖音-01",
            "--owner",
            "agent-x",
            "--ttl-secs",
            "90",
            "--request-id",
            "req-acq-001",
        ])
        .unwrap();
        match acq.command {
            Commands::Lease {
                action:
                    LeaseCommands::Acquire {
                        name,
                        owner,
                        ttl_secs,
                        request_id,
                        ..
                    },
            } => {
                assert_eq!(name.as_deref(), Some("抖音-01"));
                assert_eq!(owner, "agent-x");
                assert_eq!(ttl_secs, Some(90));
                assert_eq!(request_id.as_deref(), Some("req-acq-001"));
            }
            _ => panic!("expected Lease Acquire"),
        }

        let hb = Cli::try_parse_from([
            "browsernest-cli",
            "lease",
            "heartbeat",
            "--lease-id",
            "l-1",
            "--request-id",
            "req-hb-001",
        ])
        .unwrap();
        match hb.command {
            Commands::Lease {
                action:
                    LeaseCommands::Heartbeat {
                        lease_id,
                        request_id,
                        ..
                    },
            } => {
                assert_eq!(lease_id, "l-1");
                assert_eq!(request_id.as_deref(), Some("req-hb-001"));
            }
            _ => panic!("expected Lease Heartbeat"),
        }

        let rel = Cli::try_parse_from([
            "browsernest-cli",
            "lease",
            "release",
            "--lease-id",
            "l-1",
            "--request-id",
            "req-rel-001",
        ])
        .unwrap();
        match rel.command {
            Commands::Lease {
                action:
                    LeaseCommands::Release {
                        lease_id,
                        request_id,
                        ..
                    },
            } => {
                assert_eq!(lease_id, "l-1");
                assert_eq!(request_id.as_deref(), Some("req-rel-001"));
            }
            _ => panic!("expected Lease Release"),
        }
    }

    #[test]
    fn test_cli_open_id_and_name_conflict() {
        let res = Cli::try_parse_from([
            "browsernest-cli",
            "open",
            "--id",
            "00000000-0000-4000-8000-000000000000",
            "--name",
            "抖音-01",
        ]);
        assert!(res.is_err());
    }

    #[test]
    fn test_resolve_request_id_rejects_whitespace_and_control_chars() {
        assert_eq!(
            resolve_request_id(Some("req-ok-123".into())).unwrap(),
            "req-ok-123"
        );
        assert_eq!(
            resolve_request_id(Some(" req-padded ".into()))
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            resolve_request_id(Some("req\nbad".into()))
                .unwrap_err()
                .code,
            ErrorCode::InvalidArgument
        );
        assert_eq!(
            resolve_request_id(Some(String::new())).unwrap_err().code,
            ErrorCode::InvalidArgument
        );
        let generated = resolve_request_id(None).unwrap();
        assert!(Uuid::parse_str(&generated).is_ok());
    }

    #[test]
    fn test_cli_parse_active_and_doctor() {
        let act = Cli::try_parse_from(["browsernest-cli", "active"]).unwrap();
        assert!(matches!(act.command, Commands::Active { .. }));
        let doc = Cli::try_parse_from(["browsernest-cli", "doctor"]).unwrap();
        assert!(matches!(doc.command, Commands::Doctor { .. }));
    }
}
