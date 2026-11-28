//! 受控本地 CDP 端口检查与 `/json/version` 直连探活（不经过系统代理）。

use browsernest_protocol::CDP_LOOPBACK_HOST;
use serde::Deserialize;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

/// Brave CDP `/json/version` 返回的关键信息
#[derive(Debug, Clone, Deserialize)]
pub struct CdpVersionInfo {
    #[serde(rename = "Browser")]
    pub browser: Option<String>,
    #[serde(rename = "webSocketDebuggerUrl")]
    pub web_socket_debugger_url: Option<String>,
}

/// 检查本机 `127.0.0.1:<port>` 是否已被占用
pub fn is_local_port_in_use(port: u16) -> bool {
    TcpListener::bind((CDP_LOOPBACK_HOST, port)).is_err()
}

/// 从首选端口开始，依次探测最多 `max_offsets + 1` 个相邻回环端口，返回首个空闲端口
pub fn find_available_cdp_port(preferred: u16, max_offsets: u16) -> Option<u16> {
    find_available_cdp_port_avoiding(preferred, max_offsets, None)
}

/// 寻找空闲 CDP 端口，并优先避开 `avoid_port`（切号后避免新账号立即复用旧账号端口导致 AI 自动重连串号，Bug 03）
pub fn find_available_cdp_port_avoiding(
    preferred: u16,
    max_offsets: u16,
    avoid_port: Option<u16>,
) -> Option<u16> {
    let mut fallback: Option<u16> = None;
    for offset in 0..=max_offsets {
        let Some(candidate) = preferred.checked_add(offset) else {
            break;
        };
        if candidate < 1024 {
            continue;
        }
        if !is_local_port_in_use(candidate) {
            if avoid_port == Some(candidate) {
                fallback = Some(candidate);
                continue;
            }
            return Some(candidate);
        }
    }
    fallback
}

// Windows TCP owner table: IPv4 listener rows are six DWORDs (state, local
// address/port, remote address/port, owning PID). Use a bounded aligned buffer.
#[link(name = "iphlpapi")]
extern "system" {
    fn GetExtendedTcpTable(
        table: *mut std::ffi::c_void,
        size: *mut u32,
        order: i32,
        family: u32,
        class: i32,
        reserved: u32,
    ) -> u32;
}

pub fn listener_owned_by(port: u16, pid: u32) -> bool {
    const AF_INET: u32 = 2;
    const OWNER_PID_LISTENER: i32 = 3;
    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;
    let mut bytes = 0u32;
    let status = unsafe {
        GetExtendedTcpTable(std::ptr::null_mut(), &mut bytes, 0, AF_INET, OWNER_PID_LISTENER, 0)
    };
    if status != ERROR_INSUFFICIENT_BUFFER {
        return false;
    }
    for _ in 0..3 {
        if !(4..=16 * 1024 * 1024).contains(&bytes) {
            return false;
        }
        let mut table = vec![0u32; (bytes as usize).div_ceil(4)];
        let status = unsafe {
            GetExtendedTcpTable(table.as_mut_ptr().cast(), &mut bytes, 0, AF_INET, OWNER_PID_LISTENER, 0)
        };
        if status == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if status != 0 || bytes as usize > table.len() * 4 {
            return false;
        }
        let count = table[0] as usize;
        if count > (bytes as usize - 4) / 24 {
            return false;
        }
        let mut found = false;
        for row in table[1..1 + count * 6].as_chunks::<6>().0 {
            let raw = row[2].to_ne_bytes();
            if u16::from_be_bytes([raw[0], raw[1]]) != port {
                continue;
            }
            // Do not accept a wildcard listener or a different PID.
            if row[1].to_ne_bytes() != [127, 0, 0, 1] || row[5] != pid {
                return false;
            }
            found = true;
        }
        return found;
    }
    false
}

fn valid_browser_ws(url: &str, port: u16) -> bool {
    let prefix = format!("ws://127.0.0.1:{port}/devtools/browser/");
    url.strip_prefix(&prefix).is_some_and(|id| {
        !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
}

/// Verify the listening PID before and after the probe. Never publish an
/// unverified endpoint to an AI client.
pub fn probe_verified_cdp_version(port: u16, pid: u32, timeout: Duration) -> Option<CdpVersionInfo> {
    if !listener_owned_by(port, pid) {
        return None;
    }
    let info = probe_cdp_version(port, timeout)?;
    if !valid_browser_ws(info.web_socket_debugger_url.as_deref()?, port)
        || !listener_owned_by(port, pid)
    {
        return None;
    }
    Some(info)
}

/// 构造本地受控 CDP HTTP 基地址
pub fn build_cdp_url(port: u16) -> String {
    format!("http://{CDP_LOOPBACK_HOST}:{port}")
}

/// 通过标准库直连 `127.0.0.1:<port>/json/version` 探测 Brave CDP 是否就绪。
///
/// 直接走回环 TCP Socket，完全不受用户系统代理或 VPN 配置干扰；
/// 按 `Content-Length` 精准读取响应体，避免 Chromium DevTools 保持 Keep-Alive 导致 `read_to_end` 超时丢数据。
pub fn probe_cdp_version(port: u16, timeout: Duration) -> Option<CdpVersionInfo> {
    let deadline = Instant::now() + timeout;
    let addr: SocketAddr = format!("{CDP_LOOPBACK_HOST}:{port}").parse().ok()?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let rem_write = deadline.saturating_duration_since(Instant::now());
    if rem_write.is_zero() {
        return None;
    }
    let _ = stream.set_write_timeout(Some(rem_write));

    let req = format!(
        "GET /json/version HTTP/1.1\r\nHost: {CDP_LOOPBACK_HOST}:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;

    let mut resp = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    let mut expected_total: Option<usize> = None;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let _ = stream.set_read_timeout(Some(remaining));
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                resp.extend_from_slice(&chunk[..n]);
                if expected_total.is_none() {
                    if let Some(header_end) = find_header_end(&resp) {
                        let header_str = String::from_utf8_lossy(&resp[..header_end]);
                        if let Some(cl) = parse_content_length(&header_str) {
                            expected_total = Some(header_end + 4 + cl);
                        }
                    }
                }
                if let Some(total) = expected_total {
                    if resp.len() >= total {
                        break;
                    }
                }
                if resp.len() > 65536 {
                    break;
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                // Keep-Alive 未主动关闭时，保留已收到的完整数据继续解析
                break;
            }
            Err(_) => return None,
        }
    }

    parse_cdp_http_response(&resp)
}

/// 经由已核验 PID 归属的本地受控 CDP WebSocket 发送 `Browser.close` 命令实现无窗口后台进程优雅退出（Bug 05）
pub fn send_cdp_browser_close(port: u16, pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let Some(info) = probe_verified_cdp_version(port, pid, timeout.min(Duration::from_secs(2)))
    else {
        return false;
    };
    let Some(ws_url) = info.web_socket_debugger_url else {
        return false;
    };
    let prefix = format!("ws://{CDP_LOOPBACK_HOST}:{port}");
    let Some(ws_path) = ws_url.strip_prefix(&prefix) else {
        return false;
    };
    if !ws_path.starts_with("/devtools/browser/") || !listener_owned_by(port, pid) {
        return false;
    }

    let Ok(addr) = format!("{CDP_LOOPBACK_HOST}:{port}").parse::<SocketAddr>() else {
        return false;
    };
    let remain = deadline.saturating_duration_since(Instant::now());
    if remain.is_zero() {
        return false;
    }
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, remain) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(remain.min(Duration::from_secs(2))));
    let _ = stream.set_write_timeout(Some(remain.min(Duration::from_secs(2))));

    // 1. 标准 RFC 6455 WebSocket 握手升级
    let handshake = format!(
        "GET {ws_path} HTTP/1.1\r\n\
         Host: {CDP_LOOPBACK_HOST}:{port}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n"
    );
    if stream.write_all(handshake.as_bytes()).is_err() {
        return false;
    }

    let mut hdr_buf = Vec::with_capacity(512);
    let mut tmp = [0u8; 256];
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return false;
        }
        let _ = stream.set_read_timeout(Some(rem.min(Duration::from_secs(1))));
        match stream.read(&mut tmp) {
            Ok(0) => return false,
            Ok(n) => {
                hdr_buf.extend_from_slice(&tmp[..n]);
                if find_header_end(&hdr_buf).is_some() {
                    break;
                }
                if hdr_buf.len() > 8192 {
                    return false;
                }
            }
            Err(_) => return false,
        }
    }
    let hdr_str = String::from_utf8_lossy(&hdr_buf);
    if !hdr_str.starts_with("HTTP/1.1 101") {
        return false;
    }

    // 2. 发送带客户端掩码的文本帧（FIN=1, opcode=0x1, MASK=1）执行 Browser.close
    let payload = br#"{"id":1,"method":"Browser.close"}"#;
    let mask = [0x37u8, 0xfa, 0x21, 0x3d];
    let mut frame = Vec::with_capacity(2 + 4 + payload.len());
    frame.push(0x81);
    frame.push(0x80 | (payload.len() as u8));
    frame.extend_from_slice(&mask);
    for (i, &b) in payload.iter().enumerate() {
        frame.push(b ^ mask[i % 4]);
    }
    if stream.write_all(&frame).is_err() {
        return false;
    }
    let _ = stream.flush();
    true
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_content_length(headers: &str) -> Option<usize> {
    for line in headers.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                return v.trim().parse::<usize>().ok();
            }
        }
    }
    None
}

fn parse_cdp_http_response(raw: &[u8]) -> Option<CdpVersionInfo> {
    let text = std::str::from_utf8(raw).ok()?;
    let (headers, body) = text.split_once("\r\n\r\n")?;
    let status_line = headers.lines().next()?;
    if !status_line.contains(" 200 ") {
        return None;
    }

    let json_body = body.trim();
    if let Ok(info) = serde_json::from_str::<CdpVersionInfo>(json_body) {
        return Some(info);
    }

    let start = json_body.find('{')?;
    let end = json_body.rfind('}')?;
    if end > start {
        serde_json::from_str::<CdpVersionInfo>(&json_body[start..=end]).ok()
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_websocket_endpoint_is_bound_to_expected_port() {
        assert!(valid_browser_ws("ws://127.0.0.1:9222/devtools/browser/abc-123", 9222));
        assert!(!valid_browser_ws("ws://127.0.0.1:9223/devtools/browser/abc", 9222));
        assert!(!valid_browser_ws("ws://example.com:9222/devtools/browser/abc", 9222));
        assert!(!valid_browser_ws("ws://127.0.0.1:9222/devtools/browser/", 9222));
    }

    #[test]
    fn test_parse_cdp_http_response() {
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 103\r\nContent-Type: application/json\r\n\r\n{\"Browser\":\"Chrome/158.0.8127.92\",\"webSocketDebuggerUrl\":\"ws://127.0.0.1:9222/devtools/browser/abc123\"}";
        let info = parse_cdp_http_response(raw).unwrap();
        assert_eq!(info.browser.as_deref(), Some("Chrome/158.0.8127.92"));
        assert_eq!(
            info.web_socket_debugger_url.as_deref(),
            Some("ws://127.0.0.1:9222/devtools/browser/abc123")
        );
    }
}
