//! 受控本地 CDP 端口检查与 `/json/version` 直连探活（不经过系统代理）。

use browsernest_protocol::CDP_LOOPBACK_HOST;
use serde::Deserialize;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::Duration;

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
    for offset in 0..=max_offsets {
        let Some(candidate) = preferred.checked_add(offset) else {
            break;
        };
        if candidate < 1024 {
            continue;
        }
        if !is_local_port_in_use(candidate) {
            return Some(candidate);
        }
    }
    None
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
    let addr: SocketAddr = format!("{CDP_LOOPBACK_HOST}:{port}").parse().ok()?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let req = format!(
        "GET /json/version HTTP/1.1\r\nHost: {CDP_LOOPBACK_HOST}:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).ok()?;

    let mut resp = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];
    let mut expected_total: Option<usize> = None;

    loop {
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
