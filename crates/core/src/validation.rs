//! 输入参数、名称归一化、UUID、URL 与端口校验。

use crate::error::{CoreError, CoreResult};
pub use browsernest_protocol::AccountPlatform;
use browsernest_protocol::ErrorCode;
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

/// 常见零宽与不可见格式字符列表
fn is_forbidden_invisible(ch: char) -> bool {
    matches!(
        ch,
        '\u{200B}' // 零宽空格
        | '\u{200C}' // 零宽非连接符
        | '\u{200D}' // 零宽连接符
        | '\u{200E}' // LTR 标记
        | '\u{200F}' // RTL 标记
        | '\u{FEFF}' // BOM / 零宽不换行空格
        | '\u{2060}' // 词连接符
        | '\u{00AD}' // 软连字符
    )
}

/// 校验并规范化环境名称，返回 `(去除首尾空白后的显示名, 唯一索引 name_key)`。
///
/// 规则：去除首尾空白后长度 1..=80 个 Unicode 标量值；禁止控制字符和零宽字符；
/// `name_key` 统一执行 NFKC 归一化 + Unicode 小写化。
pub fn validate_and_normalize_name(raw: &str) -> CoreResult<(String, String)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::new(
            ErrorCode::InvalidName,
            "环境名称不能为空或纯空白。",
        ));
    }

    let char_count = trimmed.chars().count();
    if char_count > 80 {
        return Err(CoreError::new(
            ErrorCode::InvalidName,
            "环境名称长度不能超过 80 个字符。",
        ));
    }

    for ch in trimmed.chars() {
        if ch.is_control() || is_forbidden_invisible(ch) {
            return Err(CoreError::new(
                ErrorCode::InvalidName,
                "环境名称包含不允许的控制字符或零宽字符。",
            ));
        }
    }

    let name_key: String = trimmed
        .nfkc()
        .collect::<String>()
        .to_lowercase();

    if name_key.trim().is_empty() {
        return Err(CoreError::new(
            ErrorCode::InvalidName,
            "环境名称归一化后为空。",
        ));
    }

    Ok((trimmed.to_string(), name_key))
}

/// 统一搜索文本归一化（与 `name_key` / `label_key` 严格保持一致：去首尾空白 + Unicode NFKC + Unicode 小写折叠）
pub fn normalize_search_text(raw: &str) -> String {
    raw.trim().nfkc().collect::<String>().to_lowercase()
}

const ACCOUNT_PLATFORMS: [AccountPlatform; 5] = [
    AccountPlatform::Xiaohongshu,
    AccountPlatform::Douyin,
    AccountPlatform::WechatChannels,
    AccountPlatform::Kuaishou,
    AccountPlatform::Bilibili,
];
const PLATFORM_LABEL_SEPARATORS: &str = " _:/·–—.-";

fn platform_label_terms(platform: AccountPlatform) -> (&'static str, &'static [&'static str]) {
    match platform {
        AccountPlatform::Xiaohongshu => ("小红书", &["xhs"]),
        AccountPlatform::Douyin => ("抖音", &["douyin", "dy"]),
        AccountPlatform::WechatChannels => ("视频号", &["微信", "sph"]),
        AccountPlatform::Kuaishou => ("快手", &["kuaishou", "ks"]),
        AccountPlatform::Bilibili => ("b站", &["bilibili"]),
    }
}

pub(crate) fn classify_account_platform(label: &str) -> Option<AccountPlatform> {
    let key = normalize_search_text(label);
    ACCOUNT_PLATFORMS.into_iter().find(|&platform| {
        let (name, aliases) = platform_label_terms(platform);
        key.contains(name) || aliases.iter().any(|&alias| {
            key.strip_prefix(alias).is_some_and(|suffix| {
                suffix.chars().next().is_none_or(|ch| {
                    ch.is_ascii_digit() || PLATFORM_LABEL_SEPARATORS.contains(ch)
                })
            })
        })
    })
}

fn platform_label_globs(platform: AccountPlatform) -> Vec<String> {
    let (name, aliases) = platform_label_terms(platform);
    let mut patterns = vec![format!("*{name}*")];
    for alias in aliases {
        patterns.push((*alias).to_string());
        patterns.push(format!("{alias}[0-9{PLATFORM_LABEL_SEPARATORS}]*"));
    }
    patterns
}

/// SQL 使用与卡片识别色相同的标签规则和匹配顺序。
pub(crate) fn account_platform_glob_filters(platform: AccountPlatform) -> (Vec<String>, Vec<String>) {
    let earlier = ACCOUNT_PLATFORMS.into_iter().take_while(|&value| value != platform);
    (platform_label_globs(platform), earlier.flat_map(platform_label_globs).collect())
}

/// 校验可选搜索关键词（去首尾空白后最多 300 个字符，禁止控制字符，防止超长模式触发 SQLite LIKE 复杂度报错）
pub fn validate_optional_search_query(raw: Option<&str>) -> CoreResult<Option<String>> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > 300 {
        return Err(CoreError::new(
            ErrorCode::InvalidArgument,
            "搜索关键词长度不能超过 300 个字符。",
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(CoreError::new(
            ErrorCode::InvalidArgument,
            "搜索关键词包含不允许的控制字符。",
        ));
    }
    Ok(Some(trimmed.to_string()))
}

/// 校验 IPC `request_id`（允许为空串；非空时长度上限 128 字节，禁止首尾空白与控制字符，防超长 ID 击穿 1 MiB 协议帧）
pub fn validate_ipc_request_id(request_id: &str) -> CoreResult<()> {
    if request_id.is_empty() {
        return Ok(());
    }
    if request_id.len() > 128
        || request_id != request_id.trim()
        || request_id.chars().any(char::is_control)
    {
        return Err(CoreError::new(
            ErrorCode::InvalidArgument,
            "request_id 无效：长度不能超过 128 字节，且不能包含首尾空白或控制字符。",
        ));
    }
    Ok(())
}

/// 转义 SQLite `LIKE ... ESCAPE '\'` 特殊通配符（`\`、`%`、`_`），确保用户输入一律按字面子串匹配
pub fn escape_sql_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 4);
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// 校验并规范化 UUID v4（输出小写带连字符标准形式）。
pub fn validate_uuid(raw: &str) -> CoreResult<String> {
    let trimmed = raw.trim();
    let parsed = Uuid::parse_str(trimmed).map_err(|_| {
        CoreError::new(
            ErrorCode::InvalidUuid,
            format!("无效的 UUID 格式：{trimmed}"),
        )
    })?;
    Ok(parsed.hyphenated().to_string())
}

/// 校验可选初始 URL，仅允许合法的 `https://` 地址。
pub fn validate_optional_https_url(raw: Option<&str>) -> CoreResult<Option<String>> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.len() > 2048 {
        return Err(CoreError::new(
            ErrorCode::InvalidUrl,
            "入口 URL 长度不能超过 2048 字符。",
        ));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(CoreError::new(
            ErrorCode::InvalidUrl,
            "入口 URL 不能包含空白或控制字符。",
        ));
    }
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("https://") {
        return Err(CoreError::new(
            ErrorCode::InvalidUrl,
            "出于安全限制，仅允许 https:// 开头的网址。",
        ));
    }
    let host_part = &trimmed["https://".len()..];
    if host_part.is_empty() || host_part.starts_with('/') || host_part.starts_with('.') {
        return Err(CoreError::new(
            ErrorCode::InvalidUrl,
            "入口 URL 缺少有效主机名。",
        ));
    }
    Ok(Some(trimmed.to_string()))
}

/// 校验可选主题色（标准 `#RRGGBB` 十六进制格式）。
pub fn validate_optional_theme_color(raw: Option<&str>) -> CoreResult<Option<String>> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() != 7
        || bytes[0] != b'#'
        || !bytes[1..].iter().all(|b| b.is_ascii_hexdigit())
    {
        return Err(CoreError::new(
            ErrorCode::InvalidArgument,
            "主题色格式无效，请使用 #RRGGBB（例如 #E11D48）。",
        ));
    }
    Ok(Some(trimmed.to_ascii_uppercase()))
}

/// 校验受控本地 CDP 端口（限定非特权端口 1024..=65535）。
pub fn validate_cdp_port(port: u16) -> CoreResult<u16> {
    if port < 1024 {
        return Err(CoreError::new(
            ErrorCode::InvalidArgument,
            "CDP 端口必须在 1024 到 65535 之间。",
        ));
    }
    Ok(port)
}

/// 校验可选账号备注（去首尾空白后最多 300 字符，禁止控制字符）
pub fn validate_optional_notes(raw: Option<&str>) -> CoreResult<Option<String>> {
    let Some(value) = raw else {
        return Ok(None);
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > 300 {
        return Err(CoreError::new(
            ErrorCode::InvalidArgument,
            "账号备注长度不能超过 300 个字符。",
        ));
    }
    if trimmed.chars().any(|c| c.is_control() && c != '\n') {
        return Err(CoreError::new(
            ErrorCode::InvalidArgument,
            "账号备注包含不允许的控制字符。",
        ));
    }
    Ok(Some(trimmed.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_name_normalization_supports_cn_en_digits_and_spaces() {
        let (display, key) = validate_and_normalize_name("  小红书账号 02 - 主号  ").unwrap();
        assert_eq!(display, "小红书账号 02 - 主号");
        assert_eq!(key, "小红书账号 02 - 主号");

        // 全角数字与大小写经 NFKC + 小写后应归为同一 name_key
        let (_, k1) = validate_and_normalize_name("XHS ０２").unwrap();
        let (_, k2) = validate_and_normalize_name("xhs 02").unwrap();
        assert_eq!(k1, k2);
    }

    #[test]
    fn test_name_rejects_control_and_zero_width() {
        assert!(validate_and_normalize_name("   ").is_err());
        assert!(validate_and_normalize_name("a\nb").is_err());
        assert!(validate_and_normalize_name("a\u{200B}b").is_err());
    }

    #[test]
    fn test_url_only_allows_https() {
        assert_eq!(
            validate_optional_https_url(Some("https://creator.xiaohongshu.com")).unwrap(),
            Some("https://creator.xiaohongshu.com".to_string())
        );
        assert!(validate_optional_https_url(Some("http://example.com")).is_err());
        assert!(validate_optional_https_url(Some("javascript:alert(1)")).is_err());
        assert!(validate_optional_https_url(Some("file:///C:/Windows")).is_err());
    }

    #[test]
    fn test_normalize_search_text_and_escape_sql_like() {
        assert_eq!(normalize_search_text("  ＸＨＳ－０２  "), "xhs-02");
        assert_eq!(
            escape_sql_like(r"100%_折扣\备份"),
            r"100\%\_折扣\\备份"
        );
    }
}
