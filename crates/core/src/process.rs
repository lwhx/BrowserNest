//! Windows 进程枚举、PEB 命令行读取、主进程归属核验、窗口定位与优雅关闭。

use crate::error::{CoreError, CoreResult};
use crate::storage::wide_buf_to_string;
use browsernest_protocol::ErrorCode;
use std::ffi::c_void;
use std::path::Path;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, LocalFree, BOOL, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES,
    FILETIME, HANDLE, HLOCAL, HWND, LPARAM, RECT, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CreateProcessW, GetCurrentProcess, GetCurrentProcessId, GetProcessTimes, OpenProcess,
    OpenProcessToken, QueryFullProcessImageNameW, CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS,
    PROCESS_INFORMATION, PROCESS_NAME_WIN32, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SYNCHRONIZE, PROCESS_VM_READ, STARTUPINFOW, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindow, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    PostMessageW, SetForegroundWindow, ShowWindow, GW_OWNER, SW_RESTORE, WM_CLOSE,
};

/// NTDLL ProcessBasicInformation 结构体（x64 布局）
#[repr(C)]
struct ProcessBasicInformation {
    exit_status: i32,
    peb_base_address: usize,
    affinity_mask: usize,
    base_priority: i32,
    unique_process_id: usize,
    inherited_from_unique_process_id: usize,
}

/// Windows UNICODE_STRING（x64 布局）
#[repr(C)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: usize,
}

#[link(name = "ntdll")]
extern "system" {
    fn NtQueryInformationProcess(
        process_handle: HANDLE,
        process_information_class: u32,
        process_information: *mut c_void,
        process_information_length: u32,
        return_length: *mut u32,
    ) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn ProcessIdToSessionId(dwprocessid: u32, psessionid: *mut u32) -> i32;
}

/// 单个被探测到的 Brave 进程快照
#[derive(Debug, Clone)]
pub struct BraveProcessInfo {
    pub pid: u32,
    /// 父进程 PID：用于把无法读取命令行的子进程归属到其主进程
    pub parent_pid: u32,
    pub creation_filetime: Option<u64>,
    pub exe_path: Option<String>,
    pub session_id: u32,
    pub command_line: Option<String>,
    pub user_data_dir: Option<String>,
    pub cdp_port: Option<u16>,
    pub is_child_type: bool,
    pub access_denied: bool,
}

/// 命令行解析提取出的关键字段
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedBraveArgs {
    pub user_data_dir: Option<String>,
    pub cdp_port: Option<u16>,
    pub is_child_type: bool,
}

/// 持有已核验的主进程句柄，等待退出时不受 PID 重用影响。
pub(crate) struct BraveExitHandle(HANDLE);

impl BraveExitHandle {
    pub(crate) fn open(proc: &BraveProcessInfo) -> CoreResult<Self> {
        let changed = || CoreError::new(ErrorCode::StateUnknown, "无法核验待关闭的 Brave 主进程身份。");
        let created = proc.creation_filetime.ok_or_else(changed)?;
        let handle = unsafe {
            OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, proc.pid)
        }.map_err(|_| changed())?;
        let handle = Self(handle);
        if query_process_creation_time(handle.0) != Some(created)
            || session_id_for_pid(proc.pid) != Some(proc.session_id)
            || !query_process_exe_path(handle.0)
                .as_deref()
                .zip(proc.exe_path.as_deref())
                .is_some_and(|(actual, expected)| {
                    crate::storage::paths_refer_same_target(Path::new(actual), Path::new(expected))
                })
        {
            return Err(changed());
        }
        Ok(handle)
    }

    pub(crate) fn exited(&self) -> CoreResult<bool> {
        self.wait_for_exit(std::time::Duration::ZERO)
    }

    pub(crate) fn wait_for_exit(&self, timeout: std::time::Duration) -> CoreResult<bool> {
        let millis = timeout.as_millis().min((u32::MAX - 1) as u128) as u32;
        match unsafe { WaitForSingleObject(self.0, millis) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(CoreError::new(ErrorCode::StateUnknown, "无法核验 Brave 主进程是否已退出。")),
        }
    }
}

impl Drop for BraveExitHandle {
    fn drop(&mut self) {
        unsafe { let _ = CloseHandle(self.0); }
    }
}

/// 根据 PID 查询对应进程的 Windows 会话 ID
pub fn session_id_for_pid(pid: u32) -> Option<u32> {
    let mut sid: u32 = 0;
    let ok = unsafe { ProcessIdToSessionId(pid, &mut sid) };
    if ok != 0 {
        Some(sid)
    } else {
        None
    }
}

/// 获取当前进程所在的 Windows 交互会话 ID
pub fn current_windows_session_id() -> CoreResult<u32> {
    let pid = unsafe { GetCurrentProcessId() };
    session_id_for_pid(pid).ok_or_else(|| {
        CoreError::new(
            ErrorCode::InternalError,
            "无法获取当前 Windows 会话 ID。",
        )
    })
}

/// 获取当前 Windows 用户的 SID 字符串（如 S-1-5-21-...）
pub fn current_user_sid() -> CoreResult<String> {
    let mut token = HANDLE::default();
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok.is_err() {
        return Err(CoreError::new(
            ErrorCode::InternalError,
            "无法打开当前进程令牌以获取用户 SID。",
        ));
    }

    let mut needed = 0u32;
    let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    if needed == 0 {
        unsafe {
            let _ = CloseHandle(token);
        }
        return Err(CoreError::new(
            ErrorCode::InternalError,
            "读取当前用户令牌长度失败。",
        ));
    }

    let mut buf = vec![0u8; needed as usize];
    let info_ok = unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    };
    unsafe {
        let _ = CloseHandle(token);
    }
    if info_ok.is_err() {
        return Err(CoreError::new(
            ErrorCode::InternalError,
            "读取当前用户 SID 失败。",
        ));
    }

    let token_user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
    let mut sid_pwstr = PWSTR::null();
    let conv = unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_pwstr) };
    if conv.is_err() || sid_pwstr.is_null() {
        return Err(CoreError::new(
            ErrorCode::InternalError,
            "转换用户 SID 字符串失败。",
        ));
    }
    let sid_str = unsafe { sid_pwstr.to_string().unwrap_or_default() };
    unsafe {
        let _ = LocalFree(HLOCAL(sid_pwstr.0.cast()));
    }
    if sid_str.is_empty() {
        return Err(CoreError::new(
            ErrorCode::InternalError,
            "解析出的用户 SID 为空。",
        ));
    }
    Ok(sid_str)
}

/// 将 Win32 `FILETIME` 合并为精确 64 位整数
fn filetime_to_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

/// 读取进程精确创建时间（Win32 FILETIME）
fn query_process_creation_time(handle: HANDLE) -> Option<u64> {
    let mut create = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let ok = unsafe { GetProcessTimes(handle, &mut create, &mut exit, &mut kernel, &mut user) };
    if ok.is_ok() {
        Some(filetime_to_u64(create))
    } else {
        None
    }
}

/// 读取进程真实可执行文件完整路径
fn query_process_exe_path(handle: HANDLE) -> Option<String> {
    let mut buf = vec![0u16; 1024];
    let mut size = buf.len() as u32;
    let ok = unsafe {
        QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size)
    };
    if ok.is_ok() && size > 0 {
        Some(String::from_utf16_lossy(&buf[..size as usize]))
    } else {
        None
    }
}

/// 通过 `NtQueryInformationProcess` + `ReadProcessMemory` 读取同用户 64 位目标进程 PEB 命令行
fn read_process_command_line(handle: HANDLE) -> Option<String> {
    if std::mem::size_of::<usize>() != 8 {
        return None;
    }

    let mut pbi = std::mem::MaybeUninit::<ProcessBasicInformation>::zeroed();
    let mut ret_len = 0u32;
    let status = unsafe {
        NtQueryInformationProcess(
            handle,
            0, // ProcessBasicInformation
            pbi.as_mut_ptr().cast(),
            std::mem::size_of::<ProcessBasicInformation>() as u32,
            &mut ret_len,
        )
    };
    if status != 0 {
        return None;
    }
    let pbi = unsafe { pbi.assume_init() };
    if pbi.peb_base_address == 0 {
        return None;
    }

    // x64 PEB 中 ProcessParameters 字段位于偏移 0x20
    let mut proc_params_ptr: usize = 0;
    let mut bytes_read: usize = 0;
    let ok1 = unsafe {
        ReadProcessMemory(
            handle,
            (pbi.peb_base_address + 0x20) as *const c_void,
            (&mut proc_params_ptr as *mut usize).cast(),
            std::mem::size_of::<usize>(),
            Some(&mut bytes_read),
        )
    };
    if ok1.is_err() || proc_params_ptr == 0 {
        return None;
    }

    // x64 RTL_USER_PROCESS_PARAMETERS 中 CommandLine (UNICODE_STRING) 位于偏移 0x70
    let mut cmd_us = UnicodeString {
        length: 0,
        maximum_length: 0,
        buffer: 0,
    };
    let ok2 = unsafe {
        ReadProcessMemory(
            handle,
            (proc_params_ptr + 0x70) as *const c_void,
            (&mut cmd_us as *mut UnicodeString).cast(),
            std::mem::size_of::<UnicodeString>(),
            Some(&mut bytes_read),
        )
    };
    if ok2.is_err() || cmd_us.length == 0 || cmd_us.buffer == 0 {
        return None;
    }

    // 防御性限制读取长度（最多 64 KiB）
    let byte_len = (cmd_us.length as usize).min(65536);
    let u16_len = byte_len / 2;
    let mut cmd_buf = vec![0u16; u16_len];
    let ok3 = unsafe {
        ReadProcessMemory(
            handle,
            cmd_us.buffer as *const c_void,
            cmd_buf.as_mut_ptr().cast(),
            u16_len * 2,
            Some(&mut bytes_read),
        )
    };
    if ok3.is_err() {
        return None;
    }
    Some(wide_buf_to_string(&cmd_buf))
}

/// 按 Windows 命令行引号规则切分参数并提取 `--user-data-dir`、`--remote-debugging-port` 与 `--type=`
pub fn parse_brave_command_line(cmdline: &str) -> ParsedBraveArgs {
    let args = split_windows_command_line(cmdline);
    let mut parsed = ParsedBraveArgs::default();

    let mut i = 1usize; // 跳过 argv[0]（可执行文件名）
    while i < args.len() {
        let arg = &args[i];
        let lower = arg.to_ascii_lowercase();

        if lower.starts_with("--type=") {
            parsed.is_child_type = true;
        } else if let Some(val) = strip_prefix_ignore_ascii_case(arg, "--user-data-dir=") {
            parsed.user_data_dir = Some(val.to_string());
        } else if lower == "--user-data-dir" {
            if let Some(next) = args.get(i + 1) {
                parsed.user_data_dir = Some(next.clone());
                i += 1;
            }
        } else if let Some(val) = strip_prefix_ignore_ascii_case(arg, "--remote-debugging-port=") {
            if let Ok(port) = val.parse::<u16>() {
                parsed.cdp_port = Some(port);
            }
        } else if lower == "--remote-debugging-port" {
            if let Some(next) = args.get(i + 1) {
                if let Ok(port) = next.parse::<u16>() {
                    parsed.cdp_port = Some(port);
                }
                i += 1;
            }
        }
        i += 1;
    }

    parsed
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        s.get(prefix.len()..)
    } else {
        None
    }
}

/// 符合 Windows 规则的命令行分词器（支持空格、中文路径、双引号与转义引号）
pub fn split_windows_command_line(cmdline: &str) -> Vec<String> {
    let mut result = Vec::new();
    let chars: Vec<char> = cmdline.chars().collect();
    let mut i = 0usize;
    let n = chars.len();

    while i < n {
        while i < n && (chars[i] == ' ' || chars[i] == '\t') {
            i += 1;
        }
        if i >= n {
            break;
        }

        let mut arg = String::new();
        let mut in_quotes = false;
        while i < n {
            let c = chars[i];
            if c == '\\' {
                let mut slashes = 0usize;
                while i < n && chars[i] == '\\' {
                    slashes += 1;
                    i += 1;
                }
                if i < n && chars[i] == '"' {
                    for _ in 0..(slashes / 2) {
                        arg.push('\\');
                    }
                    if slashes % 2 == 1 {
                        arg.push('"');
                        i += 1;
                    } else {
                        in_quotes = !in_quotes;
                        i += 1;
                    }
                } else {
                    for _ in 0..slashes {
                        arg.push('\\');
                    }
                }
            } else if c == '"' {
                if in_quotes && i + 1 < n && chars[i + 1] == '"' {
                    arg.push('"');
                    i += 2;
                } else {
                    in_quotes = !in_quotes;
                    i += 1;
                }
            } else if !in_quotes && (c == ' ' || c == '\t') {
                break;
            } else {
                arg.push(c);
                i += 1;
            }
        }
        result.push(arg);
    }

    result
}

/// 枚举全机所有 `brave.exe` 进程并读取其详细信息（跨会话安全核验 + 完整性校验）：
/// - 正确区分“能读出命令行、确实未指向受控目录的普通日常 Brave”与“无权打开/无法读取命令行的未知进程”（Bug 18）；
/// - 校验 `Process32FirstW`/`Process32NextW` 结束时 `GetLastError() == ERROR_NO_MORE_FILES`，防止返回截断的不完整进程列表（Bug 19）。
pub fn enumerate_current_session_brave_processes() -> CoreResult<Vec<BraveProcessInfo>> {
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.map_err(|e| {
        CoreError::new(
            ErrorCode::InternalError,
            format!("创建系统进程快照失败：{e}"),
        )
    })?;

    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };

    let mut list = Vec::new();
    let first_res = unsafe { Process32FirstW(snap, &mut entry) };
    if first_res.is_err() {
        let last_err = unsafe { GetLastError() };
        unsafe {
            let _ = CloseHandle(snap);
        }
        if last_err == ERROR_NO_MORE_FILES {
            return Ok(list);
        }
        return Err(CoreError::new(
            ErrorCode::InternalError,
            format!("枚举系统进程快照起始条目失败（Win32 错误码：{:?}）。", last_err),
        ));
    }

    loop {
        let exe_name = wide_buf_to_string(&entry.szExeFile);
        if exe_name.eq_ignore_ascii_case("brave.exe") {
            let pid = entry.th32ProcessID;
            let mut proc_sid = 0u32;
            let sid_ok = unsafe { ProcessIdToSessionId(pid, &mut proc_sid) } != 0;
            if sid_ok {
                // inspect_brave_process 在进程已瞬时退出（ERROR_INVALID_PARAMETER）时返回 None，
                // 仅在真实无权访问或无法读取命令行时置 access_denied = true，避免短命子进程误触发全量 STATE_UNKNOWN。
                if let Some(info) = inspect_brave_process(pid, proc_sid, entry.th32ParentProcessID) {
                    list.push(info);
                }
            } else {
                let err = unsafe { GetLastError() };
                if err != ERROR_INVALID_PARAMETER {
                    list.push(BraveProcessInfo {
                        pid,
                        parent_pid: entry.th32ParentProcessID,
                        creation_filetime: None,
                        exe_path: None,
                        session_id: u32::MAX,
                        command_line: None,
                        user_data_dir: None,
                        cdp_port: None,
                        is_child_type: false,
                        access_denied: true,
                    });
                }
            }
        }
        if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
            let last_err = unsafe { GetLastError() };
            unsafe {
                let _ = CloseHandle(snap);
            }
            if last_err != ERROR_NO_MORE_FILES {
                return Err(CoreError::new(
                    ErrorCode::InternalError,
                    format!("枚举系统进程快照异常中断（Win32 错误码：{:?}），拒绝使用不完整的进程列表。", last_err),
                ));
            }
            break;
        }
    }

    Ok(list)
}

/// 检查单个 PID 的 Brave 进程信息；若该进程在快照后已瞬时退出（`ERROR_INVALID_PARAMETER`）则返回 `None`
pub fn inspect_brave_process(pid: u32, session_id: u32, parent_pid: u32) -> Option<BraveProcessInfo> {
    match unsafe {
        OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ | PROCESS_SYNCHRONIZE, false, pid)
    } {
        Ok(handle) => {
            let creation_filetime = query_process_creation_time(handle);
            let exe_path = query_process_exe_path(handle);
            let command_line = read_process_command_line(handle);
            let exited = unsafe { WaitForSingleObject(handle, 0) } == WAIT_OBJECT_0;
            unsafe {
                let _ = CloseHandle(handle);
            }
            if exited {
                return None;
            }
            // A readable process handle does not guarantee a readable command line.
            // Treat an unreadable process as unknown rather than absent.
            let access_denied = command_line.as_ref().is_none_or(|s| s.trim().is_empty());
            let parsed = command_line
                .as_deref()
                .map(parse_brave_command_line)
                .unwrap_or_default();

            Some(BraveProcessInfo {
                pid,
                parent_pid,
                creation_filetime,
                exe_path,
                session_id,
                command_line,
                user_data_dir: parsed.user_data_dir,
                cdp_port: parsed.cdp_port,
                is_child_type: parsed.is_child_type,
                access_denied,
            })
        }
        Err(error) => {
            if error.code() == ERROR_INVALID_PARAMETER.to_hresult() {
                // 进程在快照后已退出，不再误判为权限拒绝
                return None;
            }
            let (creation_filetime, exe_path) = match unsafe {
                OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE, false, pid)
            } {
                Ok(limited) => {
                    let ct = query_process_creation_time(limited);
                    let ep = query_process_exe_path(limited);
                    let exited = unsafe { WaitForSingleObject(limited, 0) } == WAIT_OBJECT_0;
                    unsafe { let _ = CloseHandle(limited); }
                    if exited {
                        return None;
                    }
                    (ct, ep)
                }
                Err(error) if error.code() == ERROR_INVALID_PARAMETER.to_hresult() => return None,
                Err(_) => (None, None),
            };

            Some(BraveProcessInfo {
                pid,
                parent_pid,
                creation_filetime,
                exe_path,
                session_id,
                command_line: None,
                user_data_dir: None,
                cdp_port: None,
                is_child_type: false,
                access_denied: true,
            })
        }
    }
}

/// 查找归属指定 `user_data_dir` 的 Brave 主进程（排除含 `--type=` 的子进程）。
///
/// 返回 `(匹配到的主进程列表, 是否存在无法读取命令行的未知权限 Brave 进程)`。
pub fn find_main_processes_for_profile(
    all_brave: &[BraveProcessInfo],
    expected_user_data_dir: &Path,
) -> (Vec<BraveProcessInfo>, bool) {
    let mut matched = Vec::new();
    let mut any_access_denied = false;

    for proc in all_brave {
        if proc.access_denied {
            any_access_denied = true;
            continue;
        }
        if proc.is_child_type {
            continue;
        }
        if let Some(ref ud) = proc.user_data_dir {
            if crate::storage::paths_refer_same_target(Path::new(ud), expected_user_data_dir) {
                matched.push(proc.clone());
            }
        }
    }

    if !matched.is_empty() && crate::storage::check_no_reparse_points_in_ancestors(expected_user_data_dir).is_err() {
        return (Vec::new(), true);
    }
    (matched, any_access_denied)
}

/// 核验已匹配环境的 Brave 主进程是否与本次启动请求的 CDP 端口及可执行文件指向同一真实目标。
///
/// 必须使用 `paths_refer_same_target` 展开真实规范路径（`fs::canonicalize`），
/// 兼容 Windows 上通过 Directory Junction / 符号链接 / 软件迁移工具将 Brave 安装目录
/// 移至其他磁盘的场景（启动时传入 `C:\Program Files\...`，内核 `QueryFullProcessImageNameW`
/// 返回真实磁盘路径如 `D:\...\brave.exe`）。
pub fn is_launched_brave_process_match(
    proc: &BraveProcessInfo,
    expected_cdp_port: u16,
    expected_brave_exe: &Path,
) -> bool {
    if proc.cdp_port != Some(expected_cdp_port) {
        return false;
    }
    let Some(exe) = proc.exe_path.as_deref() else {
        return false;
    };
    crate::storage::paths_refer_same_target(Path::new(exe), expected_brave_exe)
}

/// 进程身份判定策略。
///
/// - `Unverified`：仅按目录归属判定（调用方明确无法确定官方程序路径）；
/// - `Verified`：必须运行在当前 Windows 会话，且可执行文件必须解析为官方 `brave.exe`。
#[derive(Debug, Clone)]
pub enum ProcessIdentity {
    Unverified,
    Verified {
        official_exe: Option<std::path::PathBuf>,
        windows_session_id: u32,
    },
}

impl ProcessIdentity {
    /// 依据官方程序路径与当前 Windows 会话构造严格判定策略
    pub fn verified(official_exe: Option<std::path::PathBuf>) -> CoreResult<Self> {
        Ok(Self::Verified {
            official_exe,
            windows_session_id: current_windows_session_id()?,
        })
    }
}

/// 只有身份完整的主进程才允许接收窗口命令与 CDP 请求。
pub(crate) fn is_verified_brave_main(proc: &BraveProcessInfo, identity: &ProcessIdentity) -> bool {
    if proc.access_denied || proc.is_child_type || proc.creation_filetime.is_none() {
        return false;
    }
    match identity {
        ProcessIdentity::Unverified => true,
        ProcessIdentity::Verified {
            official_exe,
            windows_session_id,
        } => {
            if proc.session_id != *windows_session_id {
                return false;
            }
            match official_exe {
                Some(expected) => proc.exe_path.as_deref().is_some_and(|actual| {
                    crate::storage::paths_refer_same_target(Path::new(actual), expected)
                }),
                None => false,
            }
        }
    }
}

pub(crate) fn process_uses_profile_dir(proc: &BraveProcessInfo, dir: &Path) -> bool {
    proc.user_data_dir.as_deref().is_some_and(|actual| {
        crate::storage::paths_refer_same_target(Path::new(actual), dir)
    })
}

/// 无法读取命令行的进程在能归属到某个已验证主进程后，不再是“身份不明”的全局未知进程。
///
/// 已验证主进程的子进程（Brave 的渲染器 / 崩溃处理器 / 工具进程）即使读不到命令行，
/// 也只属于该主进程所属的环境，绝不影响无关环境的启动与关闭。
pub(crate) fn has_unidentified_brave(
    processes: &[BraveProcessInfo],
    verified_mains: &[BraveProcessInfo],
) -> bool {
    let attributed = descendant_pids(processes, verified_mains);
    processes
        .iter()
        .any(|proc| proc.access_denied && proc.user_data_dir.is_none() && !attributed.contains(&proc.pid))
}

/// 收集归属于给定主进程的全部 PID（直接子进程以及经由中间子进程的后代）。
pub(crate) fn descendant_pids(
    processes: &[BraveProcessInfo],
    roots: &[BraveProcessInfo],
) -> std::collections::HashSet<u32> {
    let mut owned: std::collections::HashSet<u32> = roots.iter().map(|root| root.pid).collect();
    loop {
        let mut changed = false;
        for proc in processes {
            if owned.contains(&proc.pid) {
                continue;
            }
            if owned.contains(&proc.parent_pid) {
                owned.insert(proc.pid);
                changed = true;
            }
        }
        if !changed {
            return owned;
        }
    }
}

/// A child can occupy a directory without being a main process we can operate on.
pub(crate) fn unique_profile_main<'a>(
    occupants: impl IntoIterator<Item = &'a BraveProcessInfo>,
    dir: &Path,
    identity: &ProcessIdentity,
) -> Option<&'a BraveProcessInfo> {
    let mut mains = occupants.into_iter().filter(|proc| !proc.is_child_type);
    let main = mains.next()?;
    (mains.next().is_none()
        && is_verified_brave_main(main, identity)
        && crate::storage::check_no_reparse_points_in_ancestors(dir).is_ok())
        .then_some(main)
}

/// 判断窗口是否为真实可见的顶层主窗口（过滤无尺寸 0×0 辅助消息窗口）
unsafe fn is_real_top_level_window(hwnd: HWND) -> bool {
    if !IsWindowVisible(hwnd).as_bool() {
        return false;
    }
    let owner = GetWindow(hwnd, GW_OWNER).unwrap_or(HWND(std::ptr::null_mut()));
    if !owner.0.is_null() {
        return false;
    }
    if IsIconic(hwnd).as_bool() {
        return true;
    }
    let mut rect = RECT::default();
    if GetWindowRect(hwnd, &mut rect).is_err() {
        return false;
    }
    (rect.right - rect.left) > 0 && (rect.bottom - rect.top) > 0
}

/// 枚举指定 PID 拥有的所有真实可见顶层窗口
pub fn find_visible_top_level_windows(target_pid: u32) -> Vec<HWND> {
    struct EnumCtx {
        target_pid: u32,
        windows: Vec<HWND>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut EnumCtx);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == ctx.target_pid && is_real_top_level_window(hwnd) {
            ctx.windows.push(hwnd);
        }
        BOOL(1)
    }

    let mut ctx = EnumCtx {
        target_pid,
        windows: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM((&mut ctx as *mut EnumCtx) as isize));
    }
    ctx.windows
}

/// 尝试将指定窗口恢复并激活到前台，返回 Win32 真实前置结果（不伪造成功）
pub fn activate_window(hwnd: HWND) -> bool {
    unsafe {
        if IsIconic(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        SetForegroundWindow(hwnd).as_bool()
    }
}

/// 向指定 PID 的所有真实顶层窗口发送标准 `WM_CLOSE` 实现优雅关闭（不强杀）
pub fn send_graceful_close_to_pid(target_pid: u32) -> usize {
    struct CloseCtx {
        target_pid: u32,
        sent: usize,
    }

    unsafe extern "system" fn enum_close_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let ctx = &mut *(lparam.0 as *mut CloseCtx);
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == ctx.target_pid
            && is_real_top_level_window(hwnd)
            && PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok()
        {
            ctx.sent += 1;
        }
        BOOL(1)
    }

    let mut ctx = CloseCtx {
        target_pid,
        sent: 0,
    };
    unsafe {
        let _ = EnumWindows(
            Some(enum_close_proc),
            LPARAM((&mut ctx as *mut CloseCtx) as isize),
        );
    }
    ctx.sent
}

/// 按 Windows `CommandLineToArgvW` 规则安全转义单个命令行参数
fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.chars().any(|c| c == ' ' || c == '\t' || c == '"') {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

/// 以 `bInheritHandles = FALSE` + `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP` 启动独立后台进程。
///
/// 彻底避免子进程继承调用方（如 PowerShell / Python / AI Agent）的 stdout 匿名管道句柄，
/// 防止捕获 `browsernest-cli` 输出时挂起，同时杜绝 Brave 输出污染 CLI 控制台。
pub fn spawn_detached_no_inherit(exe_path: &Path, args: &[String]) -> CoreResult<u32> {
    let exe_str = exe_path.to_string_lossy();
    let mut cmd_parts = Vec::with_capacity(args.len() + 1);
    cmd_parts.push(quote_windows_arg(&exe_str));
    for a in args {
        cmd_parts.push(quote_windows_arg(a));
    }
    let cmdline = cmd_parts.join(" ");

    let app_w = crate::storage::to_wide_null(&exe_str);
    let mut cmd_w = crate::storage::to_wide_null(&cmdline);

    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();

    let res = unsafe {
        CreateProcessW(
            PCWSTR(app_w.as_ptr()),
            PWSTR(cmd_w.as_mut_ptr()),
            None,
            None,
            false, // 关键：绝不继承任何父进程句柄（包括 stdout 捕获管道）
            DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP,
            None,
            None,
            &si,
            &mut pi,
        )
    };
    if let Err(e) = res {
        return Err(CoreError::new(
            ErrorCode::LaunchFailed,
            format!("启动独立进程 {} 失败：{e}", exe_path.display()),
        ));
    }

    let pid = pi.dwProcessId;
    unsafe {
        let _ = CloseHandle(pi.hThread);
        let _ = CloseHandle(pi.hProcess);
    }
    Ok(pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn test_unicode_arguments_do_not_panic() {
        assert_eq!(strip_prefix_ignore_ascii_case("中文路径测试abcdef", "--user-data-dir="), None);
        assert_eq!(strip_prefix_ignore_ascii_case("😀😀😀😀😀", "--user-data-dir="), None);
        assert_eq!(
            strip_prefix_ignore_ascii_case("--USER-DATA-DIR=D:\\测试", "--user-data-dir="),
            Some("D:\\测试")
        );
        let parsed = parse_brave_command_line(r#"brave.exe "https://example.com/中文" "--user-data-dir=D:\测试目录" "#);
        assert_eq!(parsed.user_data_dir.as_deref(), Some(r"D:\测试目录"));
    }

    #[test]
    fn test_parse_brave_cmdline_main_and_child() {
        let main_cmd = r#""C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe" --user-data-dir="D:\BrowserNest Data\profiles\123\user-data" --remote-debugging-port=9222 --new-window"#;
        let parsed = parse_brave_command_line(main_cmd);
        assert!(!parsed.is_child_type);
        assert_eq!(
            parsed.user_data_dir.as_deref(),
            Some(r"D:\BrowserNest Data\profiles\123\user-data")
        );
        assert_eq!(parsed.cdp_port, Some(9222));

        let child_cmd = r#""C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe" --type=renderer --user-data-dir="D:\BrowserNest Data\profiles\123\user-data""#;
        let parsed_child = parse_brave_command_line(child_cmd);
        assert!(parsed_child.is_child_type);
    }

    #[test]
    fn test_launched_brave_process_matches_across_windows_junction() {
        let base = std::env::temp_dir().join(format!(
            "browsernest_junction_test_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let real_dir = base.join("real_brave");
        let junction_dir = base.join("junction_app");
        let other_dir = base.join("other_brave");
        std::fs::create_dir_all(&real_dir).expect("创建真实目录失败");
        std::fs::create_dir_all(&other_dir).expect("创建对比目录失败");

        let real_exe = real_dir.join("brave.exe");
        let other_exe = other_dir.join("brave.exe");
        std::fs::write(&real_exe, b"stub").expect("写入占位 brave.exe 失败");
        std::fs::write(&other_exe, b"stub").expect("写入对比 brave.exe 失败");

        // 创建真实 Windows Directory Junction（无需管理员权限，复现软件搬家工具场景）
        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                &junction_dir.to_string_lossy(),
                &real_dir.to_string_lossy(),
            ])
            .status()
            .expect("调用 mklink /J 失败");
        assert!(status.success(), "mklink /J 创建 Directory Junction 失败");

        let junction_exe = junction_dir.join("brave.exe");
        let proc = BraveProcessInfo {
            pid: 48084,
            parent_pid: 0,
            creation_filetime: Some(123456),
            exe_path: Some(real_exe.to_string_lossy().to_string()),
            session_id: 1,
            command_line: None,
            user_data_dir: None,
            cdp_port: Some(9229),
            is_child_type: false,
            access_denied: false,
        };

        // 1. Junction 逻辑路径 vs 内核解析后的真实目标路径：必须匹配成功
        assert!(
            is_launched_brave_process_match(&proc, 9229, &junction_exe),
            "通过 Directory Junction 启动的 Brave 进程必须匹配成功"
        );
        // 2. CDP 端口不一致：必须拒绝
        assert!(!is_launched_brave_process_match(&proc, 9228, &junction_exe));
        // 3. 指向不同 brave.exe：必须拒绝，安全边界不降级
        assert!(!is_launched_brave_process_match(&proc, 9229, &other_exe));
        // 4. exe_path 缺失：必须拒绝
        let mut proc_no_exe = proc.clone();
        proc_no_exe.exe_path = None;
        assert!(!is_launched_brave_process_match(&proc_no_exe, 9229, &junction_exe));

        let proc_with_profile = BraveProcessInfo {
            user_data_dir: Some(real_dir.to_string_lossy().to_string()),
            ..proc
        };
        let processes = [proc_with_profile];
        let (matches, unknown) = find_main_processes_for_profile(&processes, &real_dir);
        assert_eq!(matches.len(), 1);
        assert!(!unknown);
        let (matches, unknown) = find_main_processes_for_profile(&processes, &junction_dir);
        assert!(matches.is_empty());
        assert!(unknown, "环境目录的联接不得被当成另一环境的进程归属");

        // 清理 Junction 与临时目录
        let _ = std::fs::remove_dir(&junction_dir);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn test_verified_main_requires_current_session_executable_and_creation_time() {
        let dir = Path::new(r"D:\nest\profiles\aaa\user-data");
        let exe = r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe";
        let official = BraveProcessInfo {
            pid: 100,
            parent_pid: 0,
            creation_filetime: Some(1),
            exe_path: Some(exe.into()),
            session_id: 7,
            command_line: Some(format!("brave.exe --user-data-dir={}", dir.display())),
            user_data_dir: Some(dir.to_string_lossy().to_string()),
            cdp_port: Some(9222),
            is_child_type: false,
            access_denied: false,
        };
        let strict = ProcessIdentity::Verified {
            official_exe: Some(PathBuf::from(exe)),
            windows_session_id: 7,
        };
        assert!(is_verified_brave_main(&official, &strict));
        let other_session = ProcessIdentity::Verified {
            official_exe: Some(PathBuf::from(exe)),
            windows_session_id: 8,
        };
        assert!(!is_verified_brave_main(&official, &other_session), "其他 Windows 会话的进程不得被验证为本会话主进程");
        let other_exe = ProcessIdentity::Verified {
            official_exe: Some(PathBuf::from(r"C:\other\brave.exe")),
            windows_session_id: 7,
        };
        assert!(!is_verified_brave_main(&official, &other_exe), "非官方 brave.exe 不得被验证为受管主进程");
        let unknown_exe = ProcessIdentity::Verified {
            official_exe: None,
            windows_session_id: 7,
        };
        assert!(!is_verified_brave_main(&official, &unknown_exe), "无法确定官方路径时不得凭目录归属放行");
        let no_ctime = BraveProcessInfo { creation_filetime: None, ..official.clone() };
        assert!(!is_verified_brave_main(&no_ctime, &strict), "缺少启动时间的主进程无法防 PID 复用，必须拒绝");

        // 目录中唯一且已验证的主进程才可操作；子进程不参与计数
        let child = BraveProcessInfo { pid: 101, is_child_type: true, ..official.clone() };
        let list = [child.clone(), official.clone()];
        let picked = unique_profile_main(&list, dir, &strict).expect("唯一已验证主进程必须被选中");
        assert_eq!(picked.pid, 100);

        // 外部会话 / 非官方 exe 占用本环境目录：没有可操作主进程，且不得把该目录当成“已停止”
        let foreign = BraveProcessInfo { session_id: 8, ..official.clone() };
        assert!(unique_profile_main(std::slice::from_ref(&foreign), dir, &strict).is_none());
        let unofficial = BraveProcessInfo { exe_path: Some(r"C:\other\brave.exe".into()), ..official.clone() };
        assert!(unique_profile_main(std::slice::from_ref(&unofficial), dir, &strict).is_none());
        assert!(process_uses_profile_dir(&foreign, dir), "外部会话进程仍占用本环境目录，调用方必须据此拒绝报告 Stopped");

        // 两个已验证主进程指向同一目录：冲突，拒绝
        let twin = BraveProcessInfo { pid: 102, creation_filetime: Some(2), ..official.clone() };
        assert!(unique_profile_main(&[official.clone(), twin], dir, &strict).is_none());

        // 无法读取命令行且不知道目录的进程才是“身份不明的全局未知”；已知目录的无权限进程只影响该目录
        let ghost = BraveProcessInfo {
            pid: 103,
            parent_pid: 100,
            creation_filetime: Some(133),
            exe_path: None,
            session_id: 7,
            command_line: None,
            user_data_dir: None,
            cdp_port: None,
            is_child_type: false,
            access_denied: true,
        };
        assert!(has_unidentified_brave(std::slice::from_ref(&ghost), &[]), "无目录归属的无权限进程会让任何环境的归属无法排除");
        assert!(!has_unidentified_brave(std::slice::from_ref(&ghost), std::slice::from_ref(&official)), "已验证主进程的子进程不是身份不明的进程");
        let denied_known_dir = BraveProcessInfo { user_data_dir: Some(dir.to_string_lossy().to_string()), ..ghost.clone() };
        assert!(!has_unidentified_brave(std::slice::from_ref(&denied_known_dir), &[]), "已知目录的无权限进程不应毒化无关环境");
        assert!(unique_profile_main(&[denied_known_dir], dir, &strict).is_none(), "但该目录本身仍不可操作");
        assert!(!has_unidentified_brave(&[child, official.clone()], &[]), "正常受管进程不是未知进程");

        // 多层子进程也必须归属到主进程
        let grandchild = BraveProcessInfo { pid: 104, parent_pid: 103, ..ghost.clone() };
        assert!(!has_unidentified_brave(&[ghost, grandchild], std::slice::from_ref(&official)));
    }
}
