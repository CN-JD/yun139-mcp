//! 凭据处理：解析登录 Token（Base64）、判断是否续期、调用续期 XML 接口。

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;

use crate::error::{ErrorKind, Result, ServiceError};
use crate::types::ServiceConfig;

/// 续期阈值：剩余不足 7 天即续期。
pub const REFRESH_THRESHOLD_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// 续期接口地址。
pub const REFRESH_ENDPOINT: &str = "https://aas.caiyun.feixin.10086.cn/tellin/authTokenRefresh.do";

#[derive(Debug, Clone)]
pub struct ParsedToken {
    pub account: String,
    pub token_info: String,
    pub expire_time: i64,
}

/// 去掉可选的 Basic 前缀。
pub fn strip_basic(token: &str) -> &str {
    let t = token.trim();
    t.strip_prefix("Basic ").unwrap_or(t).trim()
}

/// 解析登录 Token。解码后格式为 pc:<account>:<tokenInfo>。
pub fn parse_login_token(raw: &str) -> Result<ParsedToken> {
    let token = strip_basic(raw);
    let decoded = BASE64
        .decode(token)
        .map_err(|e| ServiceError::new(ErrorKind::Auth, format!("Token 不是合法 Base64: {e}")))?;
    let text = String::from_utf8(decoded)
        .map_err(|e| ServiceError::new(ErrorKind::Auth, format!("Token 解码不是 UTF-8: {e}")))?;
    let parts: Vec<&str> = text.split(':').collect();
    if parts.len() < 3 {
        return Err(ServiceError::new(
            ErrorKind::Auth,
            "Token 格式错误: 缺少账号或令牌信息",
        ));
    }
    let account = parts[1].to_string();
    let token_info = parts[2..].join(":");
    let segments: Vec<&str> = token_info.split('|').collect();
    if segments.len() < 4 {
        return Err(ServiceError::new(
            ErrorKind::Auth,
            "Token 格式错误: 令牌信息段不足",
        ));
    }
    let expire_time: i64 = segments[3]
        .parse()
        .map_err(|_| ServiceError::new(ErrorKind::Auth, "Token 格式错误: 过期时间不是数字"))?;
    Ok(ParsedToken {
        account,
        token_info,
        expire_time,
    })
}

/// 由 Token 构造配置。
pub fn config_from_token(raw: &str) -> Result<ServiceConfig> {
    let parsed = parse_login_token(raw)?;
    Ok(ServiceConfig {
        authorization: strip_basic(raw).to_string(),
        account: parsed.account,
        refresh_token: Some(parsed.token_info),
        token_expire_time: Some(parsed.expire_time),
        ..ServiceConfig::default()
    })
}

/// 是否需要续期：过期时间缺失或剩余不足阈值。
pub fn is_refresh_due(config: &ServiceConfig, now_ms: i64) -> bool {
    match config.token_expire_time {
        Some(expire) => expire.saturating_sub(now_ms) <= REFRESH_THRESHOLD_MS,
        None => true,
    }
}

/// XML 实体转义。
fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// 构造续期请求体。
pub fn build_refresh_body(refresh_token: &str, account: &str) -> String {
    format!(
        "<root><token>{}</token><account>{}</account><clienttype>656</clienttype></root>",
        escape_xml(refresh_token),
        escape_xml(account)
    )
}

/// 从 XML 中提取标签内容。
fn extract_tag(xml: &str, tag: &str) -> String {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    xml.find(&open)
        .and_then(|start| {
            let begin = start + open.len();
            xml[begin..]
                .find(&close)
                .map(|end| xml[begin..begin + end].trim().to_string())
        })
        .unwrap_or_default()
}

/// 解析续期响应。
pub fn parse_refresh_response(xml: &str) -> Result<(String, i64)> {
    let return_code = extract_tag(xml, "return");
    if return_code != "0" {
        let desc = extract_tag(xml, "desc");
        return Err(ServiceError::new(
            ErrorKind::Auth,
            format!(
                "Token 续期失败: {}",
                if desc.is_empty() {
                    "服务端返回失败"
                } else {
                    &desc
                }
            ),
        )
        .with_code(return_code));
    }
    let token = extract_tag(xml, "token");
    if token.is_empty() {
        return Err(ServiceError::new(
            ErrorKind::Auth,
            "Token 续期失败: 响应缺少 token",
        ));
    }
    let expire: i64 = extract_tag(xml, "expiretime")
        .parse()
        .map_err(|_| ServiceError::new(ErrorKind::Auth, "Token 续期失败: expiretime 无效"))?;
    if expire <= 0 {
        return Err(ServiceError::new(
            ErrorKind::Auth,
            "Token 续期失败: expiretime 无效",
        ));
    }
    Ok((token, expire))
}

/// 执行续期，返回更新后的配置。
pub async fn refresh_token(
    config: &ServiceConfig,
    client: &reqwest::Client,
) -> Result<ServiceConfig> {
    let refresh = config
        .refresh_token
        .as_ref()
        .ok_or_else(|| ServiceError::new(ErrorKind::Auth, "配置缺少 refreshToken，无法续期"))?;
    let body = build_refresh_body(refresh, &config.account);
    let response = client
        .post(REFRESH_ENDPOINT)
        .header("content-type", "application/xml;charset=UTF-8")
        .header("referer", "https://yun.139.com/")
        .header(
            "user-agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
        )
        .body(body)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| ServiceError::new(ErrorKind::Network, format!("Token 续期请求失败: {e}")))?;
    if !response.status().is_success() {
        return Err(ServiceError::new(
            ErrorKind::Auth,
            format!("Token 续期失败: HTTP {}", response.status()),
        ));
    }
    let text = response
        .text()
        .await
        .map_err(|e| ServiceError::new(ErrorKind::Network, format!("读取续期响应失败: {e}")))?;
    let (token, expire_seconds) = parse_refresh_response(&text)?;
    let mut updated = config.clone();
    updated.authorization = BASE64.encode(format!("pc:{}:{}", config.account, token));
    updated.refresh_token = Some(token);
    let expires = expire_seconds
        .checked_mul(1000)
        .and_then(|ms| chrono::Utc::now().timestamp_millis().checked_add(ms))
        .ok_or_else(|| ServiceError::new(ErrorKind::Auth, "Token 续期失败: 有效期越界"))?;
    updated.token_expire_time = Some(expires);
    Ok(updated)
}
