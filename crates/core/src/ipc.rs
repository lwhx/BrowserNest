//! Windows Named Pipe 服务端/客户端（带客户端会话核验、Overlapped 真实读写超时与单实例互斥锁）。

use crate::error::{CoreError, CoreResult};
use crate::process::{current_user_sid, current_windows_session_id, session_id_for_pid};
use crate::storage::{instance_path_fingerprint, paths_refer_same_target, to_wide_null};
use browsernest_protocol::{
    ErrorCode, IpcRequest, IpcResponse, MAX_FRAME_SIZE, PROTOCOL_VERSION,
};
use crate::validation::validate_ipc_request_id;
use std::os::windows::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{HRESULT, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_IO_PENDING,
    ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE,
    FILE_FLAG_OVERLAPPED, FILE_GENERIC_READ, FILE_SHARE_NONE, FILE_WRITE_DATA, OPEN_EXISTING,
    PIPE_ACCESS_DUPLEX, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerProcessId,
    GetNamedPipeServerSessionId,
    WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_WAIT,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, OpenProcess, QueryFullProcessImageNameW, ResetEvent,
    WaitForSingleObject, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
};

/// 默认 CLI 等待单次 IPC 响应的上限，覆盖显式切换的关闭与启动等待。
pub const CLI_IPC_TIMEOUT: Duration = Duration::from_secs(45);

/// CLI 拉起 `--background` 后等待管道就绪的独立超时
pub const CLI_SPAWN_READY_TIMEOUT: Duration = Duration::from_secs(8);

/// 计算当前安装实例（`<exe目录>\data`）的唯一隔离指纹，避免同机多套便携目录互相误连核心（Bug 02）
fn current_install_instance_hash() -> CoreResult<String> {
    let exe = std::env::current_exe().map_err(|e| {
        CoreError::new(ErrorCode::InternalError, format!("无法解析当前程序路径：{e}"))
    })?;
    let exe_dir = exe.parent().ok_or_else(|| {
        CoreError::new(ErrorCode::InternalError, "无法解析程序所在目录。")
    })?;
    Ok(instance_path_fingerprint(&exe_dir.join("data")))
}

/// 生成当前用户 + 当前交互会话 + 当前安装实例专属 Named Pipe 名称（Bug 02）
pub fn pipe_name_for_current_session() -> CoreResult<String> {
    let sid = current_user_sid()?;
    let session = current_windows_session_id()?;
    let inst_hash = current_install_instance_hash()?;
    Ok(format!(r"\\.\pipe\BrowserNest.v2.{sid}.{session}.{inst_hash}"))
}

/// 生成当前用户 + 当前安装实例专属单实例互斥锁名称（不同便携安装目录彼此隔离）
pub fn mutex_name_for_current_session() -> CoreResult<String> {
    let sid = current_user_sid()?;
    let inst_hash = current_install_instance_hash()?;
    Ok(format!(r"Global\BrowserNest.SingleInstance.v3.{sid}.{inst_hash}"))
}

/// 持有当前会话单实例互斥锁的守卫，Drop 时自动关闭句柄
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

unsafe impl Send for SingleInstanceGuard {}
unsafe impl Sync for SingleInstanceGuard {}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// 尝试获取同用户同会话的单实例互斥锁
pub fn try_acquire_single_instance() -> CoreResult<Option<SingleInstanceGuard>> {
    let name = mutex_name_for_current_session()?;
    let name_w = to_wide_null(&name);
    let handle = unsafe { CreateMutexW(None, true, PCWSTR(name_w.as_ptr())) }.map_err(|e| {
        CoreError::new(
            ErrorCode::InternalError,
            format!("创建单实例互斥锁失败：{e}"),
        )
    })?;

    let err = unsafe { GetLastError() };
    if err == ERROR_ALREADY_EXISTS {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Ok(None);
    }

    Ok(Some(SingleInstanceGuard { handle }))
}

/// Named Pipe 服务端处理器回调类型
pub type IpcHandler = Arc<dyn Fn(IpcRequest) -> IpcResponse + Send + Sync>;

/// 启动当前用户限定的 Windows Named Pipe 服务端（在后台线程循环受理请求）
pub fn start_pipe_server(handler: IpcHandler) -> CoreResult<String> {
    let pipe_name = pipe_name_for_current_session()?;
    let user_sid = current_user_sid()?;
    let server_session = current_windows_session_id()?;
    let install_dir = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_default();

    // 首个管道实例在当前线程同步创建并带 FILE_FLAG_FIRST_PIPE_INSTANCE，防止管道抢注
    let first_pipe = create_pipe_instance(&pipe_name, &user_sid, true)?;
    let first_pipe_raw = first_pipe.0 as usize;
    let pipe_name_ret = pipe_name.clone();

    let server_install_dir = install_dir.clone();
    thread::Builder::new()
        .name("browsernest-ipc-server".into())
        .spawn(move || {
            let mut next_pipe: Option<HANDLE> =
                Some(HANDLE(first_pipe_raw as *mut std::ffi::c_void));
            loop {
                let pipe = match next_pipe.take() {
                    Some(h) => h,
                    None => match create_pipe_instance(&pipe_name, &user_sid, false) {
                        Ok(h) => h,
                        Err(e) => {
                            tracing::error!("创建 Named Pipe 实例失败: {}", e);
                            thread::sleep(Duration::from_millis(200));
                            continue;
                        }
                    },
                };

                let connected = connect_pipe_bounded(pipe);
                if !connected {
                    unsafe {
                        let _ = CloseHandle(pipe);
                    }
                    continue;
                }

                let handler_clone = Arc::clone(&handler);
                let install_dir = server_install_dir.clone();
                let raw_handle = pipe.0 as usize;
                let install_dir = install_dir.clone();
                thread::spawn(move || {
                    let h = HANDLE(raw_handle as *mut std::ffi::c_void);
                    handle_client_connection(h, server_session, install_dir, handler_clone);
                    unsafe {
                        // Closing the server handle lets the client consume buffered output.
                        // FlushFileBuffers would wait indefinitely for a stalled reader.
                        let _ = CloseHandle(h);
                    }
                });
            }
        })
        .map_err(|e| {
            unsafe {
                let _ = CloseHandle(first_pipe);
            }
            CoreError::new(
                ErrorCode::InternalError,
                format!("启动 Named Pipe 监听线程失败：{e}"),
            )
        })?;

    Ok(pipe_name_ret)
}

fn connect_pipe_bounded(pipe: HANDLE) -> bool {
    let Ok(event) = (unsafe { CreateEventW(None, true, false, PCWSTR::null()) }) else { return false; };
    let mut ov = OVERLAPPED { hEvent: event, ..Default::default() };
    let connected = match unsafe { ConnectNamedPipe(pipe, Some(&mut ov)) } {
        Ok(()) => true,
        Err(e) if e.code() == windows::core::HRESULT::from_win32(ERROR_PIPE_CONNECTED.0) => true,
        Err(e) if e.code() == windows::core::HRESULT::from_win32(ERROR_IO_PENDING.0) => {
            let mut transferred = 0;
            // Keep the first pipe instance alive while idle; only per-client IO is bounded.
            unsafe { GetOverlappedResult(pipe, &ov, &mut transferred, true).is_ok() }
        }
        Err(_) => false,
    };
    unsafe { let _ = CloseHandle(event); }
    connected
}

/// 创建单个 Named Pipe 实例并附加限当前用户 + SYSTEM 的安全描述符
fn create_pipe_instance(pipe_name: &str, user_sid: &str, is_first: bool) -> CoreResult<HANDLE> {
    let sddl = format!("D:(A;;GA;;;SY)(A;;GA;;;{user_sid})");
    let sddl_w = to_wide_null(&sddl);
    let mut sd = PSECURITY_DESCRIPTOR::default();

    let sd_ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_w.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    };
    if sd_ok.is_err() {
        return Err(CoreError::new(
            ErrorCode::InternalError,
            "构建 Named Pipe 安全描述符失败。",
        ));
    }

    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };

    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if is_first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }

    let pipe_w = to_wide_null(pipe_name);
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(pipe_w.as_ptr()),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            16,
            65536,
            65536,
            5000,
            Some(&sa),
        )
    };

    unsafe {
        let _ = LocalFree(HLOCAL(sd.0));
    }

    if handle == INVALID_HANDLE_VALUE {
        return Err(CoreError::new(
            ErrorCode::CoreUnavailable,
            format!("CreateNamedPipeW 失败，系统错误码：{:?}", unsafe {
                GetLastError()
            }),
        ));
    }

    Ok(handle)
}

/// 与核心同目录的可执行文件名白名单（核心自身与独立 CLI）
const ALLOWED_CLIENT_EXE_NAMES: [&str; 3] = ["browsernest.exe", "browsernest-cli.exe", "browsernest-tauri.exe"];

/// 判断调用方可执行文件是否属于当前安装目录的兄弟程序（比较规范化后的完整路径）
pub fn is_sibling_client_exe(client_exe: &Path, install_dir: &Path) -> bool {
    let Some(client_dir) = client_exe.parent() else {
        return false;
    };
    if !paths_refer_same_target(client_dir, install_dir) {
        return false;
    }
    let Some(name) = client_exe.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    ALLOWED_CLIENT_EXE_NAMES
        .iter()
        .any(|allowed| name.eq_ignore_ascii_case(allowed))
}

/// 核验管道调用方 PID 所在 Windows 会话与核心会话一致
fn verify_client_session(pipe: HANDLE, expected_session: u32) -> CoreResult<()> {
    let mut client_pid = 0u32;
    let ok = unsafe { GetNamedPipeClientProcessId(pipe, &mut client_pid) };
    if ok.is_err() || client_pid == 0 {
        return Err(CoreError::new(
            ErrorCode::SessionMismatch,
            "无法核验 Named Pipe 调用方进程身份，已拒绝访问。",
        ));
    }
    let Some(client_session) = session_id_for_pid(client_pid) else {
        return Err(CoreError::new(
            ErrorCode::SessionMismatch,
            "无法核验 Named Pipe 调用方 Windows 会话，已拒绝访问。",
        ));
    };
    if client_session != expected_session {
        return Err(CoreError::new(
            ErrorCode::SessionMismatch,
            format!(
                "拒绝跨 Windows 会话调用（调用方会话 {client_session} ≠ 核心会话 {expected_session}）。"
            ),
        ));
    }
    Ok(())
}

/// 核验调用方可执行文件身份：必须是当前安装目录的兄弟程序，且进程仍在运行
fn verify_client_identity(pipe: HANDLE, install_dir: &Path) -> CoreResult<()> {
    let mismatch = || {
        CoreError::new(
            ErrorCode::SessionMismatch,
            "调用方不是当前安装目录的 BrowserNest 组件，已拒绝访问。",
        )
    };
    let mut client_pid = 0u32;
    unsafe { GetNamedPipeClientProcessId(pipe, &mut client_pid).map_err(|_| mismatch())? };
    if client_pid == 0 {
        return Err(mismatch());
    }
    let process = OwnedHandle(unsafe {
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, client_pid)
    }.map_err(|_| mismatch())?);
    let mut image = vec![0u16; 32_768];
    let mut length = image.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, PWSTR(image.as_mut_ptr()), &mut length)
            .map_err(|_| mismatch())?;
    }
    if length == 0 {
        return Err(mismatch());
    }
    let image = PathBuf::from(std::ffi::OsString::from_wide(&image[..length as usize]));
    if !is_sibling_client_exe(&image, install_dir) {
        return Err(mismatch());
    }
    if unsafe { WaitForSingleObject(process.0, 0) } != WAIT_TIMEOUT {
        return Err(mismatch());
    }
    Ok(())
}

/// 处理单条客户端连接（核验会话与调用方身份 → 读取一帧请求 → 返回一帧响应）
fn handle_client_connection(pipe: HANDLE, server_session: u32, install_dir: PathBuf, handler: IpcHandler) {
    let read_deadline = Instant::now() + Duration::from_secs(5);
    if let Err(e) = verify_client_session(pipe, server_session) {
        let err_resp = IpcResponse::err(String::new(), e.to_payload());
        if let Ok(bytes) = serde_json::to_vec(&err_resp) {
            let _ = write_framed_overlapped(pipe, &bytes, Instant::now() + Duration::from_secs(5));
        }
        return;
    }

    if let Err(e) = verify_client_identity(pipe, &install_dir) {
        let err_resp = IpcResponse::err(String::new(), e.to_payload());
        if let Ok(bytes) = serde_json::to_vec(&err_resp) {
            let _ = write_framed_overlapped(pipe, &bytes, Instant::now() + Duration::from_secs(5));
        }
        return;
    }

    let req_bytes = match read_framed_overlapped(pipe, read_deadline) {
        Ok(b) => b,
        Err(e) => {
            let err_resp = IpcResponse::err(String::new(), e.to_payload());
            if let Ok(bytes) = serde_json::to_vec(&err_resp) {
                let _ = write_framed_overlapped(pipe, &bytes, Instant::now() + Duration::from_secs(5));
            }
            return;
        }
    };

    let resp = match serde_json::from_slice::<IpcRequest>(&req_bytes) {
        Ok(req) => handler(req),
        Err(_) => IpcResponse::err(
            String::new(),
            CoreError::new(
                ErrorCode::InvalidArgument,
                "IPC 请求格式无效或包含非法字段。",
            )
            .to_payload(),
        ),
    };

    match serde_json::to_vec(&resp) {
        Ok(bytes) => {
            if bytes.len() > MAX_FRAME_SIZE {
                // 超长 request_id 可能导致错误响应自身超过 1 MiB，此处按 128 字节上限安全截断/清空
                let safe_req_id = if resp.request_id.len() <= 128 {
                    resp.request_id
                } else {
                    String::new()
                };
                let err_resp = IpcResponse::err(
                    safe_req_id,
                    CoreError::new(
                        ErrorCode::ResponseTooLarge,
                        "响应体积超过 1 MiB 协议上限。",
                    )
                    .to_payload(),
                );
                if let Ok(eb) = serde_json::to_vec(&err_resp) {
                    let _ = write_framed_overlapped(pipe, &eb, Instant::now() + Duration::from_secs(5));
                }
            } else {
                let _ = write_framed_overlapped(pipe, &bytes, Instant::now() + Duration::from_secs(5));
            }
        }
        Err(e) => {
            tracing::error!("序列化 IPC 响应失败: {}", e);
        }
    }
}

/// 解析与调用程序同目录的核心可执行文件。
pub fn sibling_core_exe() -> CoreResult<PathBuf> {
    Ok(std::env::current_exe()?.with_file_name("browsernest.exe"))
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        unsafe { let _ = CloseHandle(self.0); }
    }
}

fn verify_server_identity(pipe: HANDLE, expected_exe: &Path, session: u32) -> CoreResult<()> {
    let mismatch = || CoreError::new(ErrorCode::SessionMismatch, "无法核验核心管道的程序路径或 Windows 会话。");
    let mut pid = 0;
    let mut pipe_session = 0;
    unsafe {
        GetNamedPipeServerProcessId(pipe, &mut pid).map_err(|_| mismatch())?;
        GetNamedPipeServerSessionId(pipe, &mut pipe_session).map_err(|_| mismatch())?;
    }
    if pid == 0 || pipe_session != session {
        return Err(mismatch());
    }
    let process = OwnedHandle(unsafe {
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, pid)
    }.map_err(|_| mismatch())?);
    let mut image = vec![0u16; 32_768];
    let mut length = image.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(process.0, PROCESS_NAME_WIN32, PWSTR(image.as_mut_ptr()), &mut length)
            .map_err(|_| mismatch())?;
    }
    let image = PathBuf::from(std::ffi::OsString::from_wide(&image[..length as usize]));
    let actual = std::fs::canonicalize(image).map_err(|_| mismatch())?;
    let expected = std::fs::canonicalize(expected_exe).map_err(|_| mismatch())?;
    if length == 0 || actual.as_os_str() != expected.as_os_str()
        || unsafe { WaitForSingleObject(process.0, 0) } != WAIT_TIMEOUT
    {
        return Err(mismatch());
    }
    Ok(())
}

/// A verified, single-request connection. Connecting never sends a request frame.
pub struct PipeConnection(OwnedHandle);

impl PipeConnection {
    /// `wait_for_start` allows joining a core that has not yet created its pipe.
    pub fn connect(deadline: Instant, wait_for_start: bool) -> CoreResult<Self> {
        let name = to_wide_null(&pipe_name_for_current_session()?);
        let expected_exe = sibling_core_exe()?;
        let session = current_windows_session_id()?;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(CoreError::new(ErrorCode::IpcTimeout, "等待核心 Named Pipe 就绪超时。"));
            }
            let opened = unsafe {
                CreateFileW(
                    PCWSTR(name.as_ptr()),
                    (FILE_GENERIC_READ | FILE_WRITE_DATA).0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                    HANDLE::default(),
                )
            };
            match opened {
                Ok(handle) => {
                    let connection = Self(OwnedHandle(handle));
                    verify_server_identity(connection.0.0, &expected_exe, session)?;
                    if Instant::now() >= deadline {
                        return Err(CoreError::new(ErrorCode::IpcTimeout, "核验核心 Named Pipe 就绪超时。"));
                    }
                    return Ok(connection);
                }
                Err(e) if e.code() == HRESULT::from_win32(ERROR_PIPE_BUSY.0) => {
                    let wait_ms = remaining.as_millis().clamp(1, 100) as u32;
                    let _ = unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), wait_ms) };
                }
                Err(e) if e.code() == HRESULT::from_win32(ERROR_FILE_NOT_FOUND.0) => {
                    if !wait_for_start {
                        return Err(CoreError::new(ErrorCode::CoreUnavailable, "核心 Named Pipe 尚未启动。"));
                    }
                    thread::sleep(remaining.min(Duration::from_millis(50)));
                }
                Err(_) => return Err(CoreError::new(ErrorCode::SessionMismatch, "无法安全连接核心 Named Pipe。")),
            }
        }
    }

    pub fn send(self, request: &IpcRequest, timeout: Duration) -> CoreResult<IpcResponse> {
        self.send_before(request, Instant::now() + timeout)
    }

    /// Sends one request over this connection without taking ownership of it.
    pub fn request(&self, request: &IpcRequest, timeout: Duration) -> CoreResult<IpcResponse> {
        self.send_before(request, Instant::now() + timeout)
    }

    fn send_before(&self, request: &IpcRequest, deadline: Instant) -> CoreResult<IpcResponse> {
        validate_ipc_request_id(&request.request_id)?;
        let bytes = serde_json::to_vec(request)?;
        if bytes.len() > MAX_FRAME_SIZE {
            return Err(CoreError::new(ErrorCode::ResponseTooLarge, "IPC 消息超过 1 MiB 协议限制。"));
        }
        if Instant::now() >= deadline {
            return Err(CoreError::new(ErrorCode::IpcTimeout, "发送 IPC 请求前已超时。"));
        }
        let handle = self.0.0;
        let interrupted = |e: CoreError| CoreError::new(
            ErrorCode::IpcTimeout,
            format!("IPC 传输中断，结果未知。请通过 request-status 查询 request_id={}。{}", request.request_id, e.message),
        );
        write_framed_overlapped(handle, &bytes, deadline).map_err(interrupted)?;
        let bytes = read_framed_overlapped(handle, deadline).map_err(interrupted)?;
        let response: IpcResponse = serde_json::from_slice(&bytes).map_err(|_| {
            CoreError::new(ErrorCode::IncompatibleProtocol, "无法解析核心返回的 IPC 响应。")
        })?;
        validate_pipe_response(request, &response)?;
        Ok(response)
    }
}

fn validate_pipe_response(request: &IpcRequest, response: &IpcResponse) -> CoreResult<()> {
    if response.version != PROTOCOL_VERSION {
        return Err(CoreError::new(ErrorCode::IncompatibleProtocol, "核心返回了不兼容的协议版本，请同步升级 CLI 与主程序。"));
    }
    // Empty IDs are reserved for transport errors before the server can read a request.
    let uncorrelated_error = response.request_id.is_empty() && response.error.is_some() && response.result.is_none();
    if response.request_id != request.request_id && !uncorrelated_error {
        return Err(CoreError::new(ErrorCode::IncompatibleProtocol, "IPC 响应的 request_id 与请求不匹配。"));
    }
    if response.result.is_some() == response.error.is_some() {
        return Err(CoreError::new(ErrorCode::IncompatibleProtocol, "IPC 响应必须包含结果或错误之一。"));
    }
    Ok(())
}

/// 在已核验的连接上发送一条请求（不重新连接、不重复发送）。
pub fn send_on(connection: &PipeConnection, request: &IpcRequest, timeout: Duration) -> CoreResult<IpcResponse> {
    connection.request(request, timeout)
}

/// 连接已运行的核心并发送一条请求。连接与传输共用传入的超时。
pub fn send_pipe_request(request: &IpcRequest, timeout: Duration) -> CoreResult<IpcResponse> {
    validate_ipc_request_id(&request.request_id)?;
    let deadline = Instant::now() + timeout;
    PipeConnection::connect(deadline, false)?.send_before(request, deadline)
}

/// 客户端带严格截止时间的 Overlapped 读帧
fn read_framed_overlapped(handle: HANDLE, deadline: Instant) -> CoreResult<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    read_exact_overlapped(handle, &mut len_buf, deadline)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_SIZE {
        return Err(CoreError::new(
            ErrorCode::InvalidArgument,
            format!("IPC 消息长度非法（{len} 字节，上限 {MAX_FRAME_SIZE}）。"),
        ));
    }
    let mut payload = vec![0u8; len];
    read_exact_overlapped(handle, &mut payload, deadline)?;
    Ok(payload)
}

/// 客户端带严格截止时间的 Overlapped 写帧
fn write_framed_overlapped(handle: HANDLE, payload: &[u8], deadline: Instant) -> CoreResult<()> {
    if payload.len() > MAX_FRAME_SIZE {
        return Err(CoreError::new(
            ErrorCode::ResponseTooLarge,
            "IPC 消息超过 1 MiB 协议限制。",
        ));
    }
    let len_bytes = (payload.len() as u32).to_le_bytes();
    write_all_overlapped(handle, &len_bytes, deadline)?;
    write_all_overlapped(handle, payload, deadline)?;
    Ok(())
}


fn read_exact_overlapped(handle: HANDLE, buf: &mut [u8], deadline: Instant) -> CoreResult<()> {
    let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|_| {
        CoreError::new(ErrorCode::InternalError, "创建 Overlapped 事件句柄失败。")
    })?;

    let mut offset = 0usize;
    let mut result = Ok(());
    while offset < buf.len() {
        unsafe {
            let _ = ResetEvent(event);
        }
        let mut ov = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let mut transferred = 0u32;
        let res = unsafe { ReadFile(handle, Some(&mut buf[offset..]), None, Some(&mut ov)) };
        if res.is_err() {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                result = Err(CoreError::new(
                    ErrorCode::CoreUnavailable,
                    "从 Named Pipe 读取响应失败或连接已断开。",
                ));
                break;
            }
        }
        if let Err(e) = wait_overlapped(handle, &mut ov, &mut transferred, deadline) {
            result = Err(e);
            break;
        }
        if transferred == 0 {
            result = Err(CoreError::new(
                ErrorCode::CoreUnavailable,
                "Named Pipe 连接已提前关闭。",
            ));
            break;
        }
        offset += transferred as usize;
    }

    unsafe {
        let _ = CloseHandle(event);
    }
    result
}

fn write_all_overlapped(handle: HANDLE, buf: &[u8], deadline: Instant) -> CoreResult<()> {
    let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.map_err(|_| {
        CoreError::new(ErrorCode::InternalError, "创建 Overlapped 事件句柄失败。")
    })?;

    let mut offset = 0usize;
    let mut result = Ok(());
    while offset < buf.len() {
        unsafe {
            let _ = ResetEvent(event);
        }
        let mut ov = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let mut transferred = 0u32;
        let res = unsafe { WriteFile(handle, Some(&buf[offset..]), None, Some(&mut ov)) };
        if res.is_err() {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                result = Err(CoreError::new(
                    ErrorCode::CoreUnavailable,
                    "向 Named Pipe 发送请求失败。",
                ));
                break;
            }
        }
        if let Err(e) = wait_overlapped(handle, &mut ov, &mut transferred, deadline) {
            result = Err(e);
            break;
        }
        if transferred == 0 {
            result = Err(CoreError::new(
                ErrorCode::CoreUnavailable,
                "Named Pipe 写入中断。",
            ));
            break;
        }
        offset += transferred as usize;
    }

    unsafe {
        let _ = CloseHandle(event);
    }
    result
}

fn wait_overlapped(
    handle: HANDLE,
    ov: &mut OVERLAPPED,
    transferred: &mut u32,
    deadline: Instant,
) -> CoreResult<()> {
    let remain = deadline.saturating_duration_since(Instant::now());
    if remain.is_zero() {
        unsafe {
            let _ = CancelIoEx(handle, Some(ov));
            let mut ignored = 0u32;
            let _ = GetOverlappedResult(handle, ov, &mut ignored, true);
        }
        return Err(CoreError::new(
            ErrorCode::IpcTimeout,
            "等待核心 Named Pipe 响应超时，请稍后使用 status 查询实际状态。",
        ));
    }

    let wait_ms = remain.as_millis().min(u32::MAX as u128) as u32;
    let wait_res = unsafe { WaitForSingleObject(ov.hEvent, wait_ms) };
    if wait_res == WAIT_TIMEOUT {
        unsafe {
            let _ = CancelIoEx(handle, Some(ov));
            let mut _ignored = 0u32;
            let _ = GetOverlappedResult(handle, ov, &mut _ignored, true);
        }
        return Err(CoreError::new(
            ErrorCode::IpcTimeout,
            "等待核心 Named Pipe 响应超时，请稍后使用 status 查询实际状态。",
        ));
    }
    if wait_res != WAIT_OBJECT_0 {
        unsafe {
            let _ = CancelIoEx(handle, Some(ov));
            let mut ignored = 0u32;
            let _ = GetOverlappedResult(handle, ov, &mut ignored, true);
        }
        return Err(CoreError::new(
            ErrorCode::CoreUnavailable,
            "等待 Named Pipe Overlapped I/O 事件异常。",
        ));
    }

    let ok = unsafe { GetOverlappedResult(handle, ov, transferred, false) };
    if ok.is_err() {
        return Err(CoreError::new(
            ErrorCode::CoreUnavailable,
            "Named Pipe 传输失败或对端已关闭。",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use browsernest_protocol::ErrorPayload;
    use serde_json::json;

    fn request(id: &str) -> IpcRequest {
        IpcRequest {
            version: PROTOCOL_VERSION,
            request_id: id.to_string(),
            method: "profile.list".to_string(),
            params: json!({}),
        }
    }

    #[test]
    fn only_sibling_executables_are_accepted_as_pipe_clients() {
        let install = Path::new(r"C:\Program Files\BrowserNest");
        assert!(is_sibling_client_exe(&install.join("browsernest-cli.exe"), install));
        assert!(is_sibling_client_exe(&install.join("BrowserNest.exe"), install));
        assert!(is_sibling_client_exe(&install.join("browsernest-tauri.exe"), install));
        // Another executable in the same directory is not a BrowserNest component.
        assert!(!is_sibling_client_exe(&install.join("notepad.exe"), install));
        // The right executable name in another directory is a different installation.
        assert!(!is_sibling_client_exe(Path::new(r"C:\Temp\browsernest-cli.exe"), install));
        assert!(!is_sibling_client_exe(Path::new(r"C:\Temp\browsernest.exe"), install));
    }

    #[test]
    fn responses_must_carry_the_exact_request_id() {
        let req = request("req-1");
        let matching = IpcResponse::ok("req-1".to_string(), json!({"ok": true}));
        assert!(validate_pipe_response(&req, &matching).is_ok());

        let other = IpcResponse::ok("req-2".to_string(), json!({"ok": true}));
        assert_eq!(validate_pipe_response(&req, &other).unwrap_err().code, ErrorCode::IncompatibleProtocol);

        let empty = IpcResponse::ok(String::new(), json!({"ok": true}));
        assert_eq!(validate_pipe_response(&req, &empty).unwrap_err().code, ErrorCode::IncompatibleProtocol);

        // A transport-level error may answer without a request id.
        let transport_error = IpcResponse::err(String::new(), ErrorPayload::new(ErrorCode::IpcTimeout, "timeout"));
        assert!(validate_pipe_response(&req, &transport_error).is_ok());

        // A response with both a result and an error is ambiguous and rejected.
        let mut ambiguous = matching.clone();
        ambiguous.error = Some(ErrorPayload::new(ErrorCode::InternalError, "boom"));
        assert_eq!(validate_pipe_response(&req, &ambiguous).unwrap_err().code, ErrorCode::IncompatibleProtocol);

        // A protocol version mismatch is rejected.
        let mut outdated = matching;
        outdated.version = PROTOCOL_VERSION + 1;
        assert_eq!(validate_pipe_response(&req, &outdated).unwrap_err().code, ErrorCode::IncompatibleProtocol);
    }

    #[test]
    fn request_ids_are_validated_before_transport() {
        assert!(validate_ipc_request_id("req-1").is_ok());
        assert!(validate_ipc_request_id("").is_ok());
        assert!(validate_ipc_request_id(" req-1 ").is_err());
        assert!(validate_ipc_request_id("req\n1").is_err());
        assert!(validate_ipc_request_id(&"x".repeat(129)).is_err());
    }
}
