//! HTTP 请求层：构造签名头、发送 POST、解析通用响应。

use reqwest::{Client, Response};
use serde_json::Value;

use crate::error::{ErrorKind, Result, ServiceError};
use crate::signer::build_sign_header;

/// 上传权益不足错误码。
pub const UPLOAD_ENTITLEMENT_CODE: &str = "04010319";

/// 只供可安全重放的调用使用。创建条目、重命名、移动和回收均不重放。
pub(crate) async fn retry_transient<T, F, Fut>(retries: u32, mut request: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let mut attempt = 0;
    loop {
        match request().await {
            Err(e) if attempt < retries && is_transient(&e) => {
                tokio::time::sleep(std::time::Duration::from_secs(2 << attempt)).await;
                attempt += 1;
            }
            result => return result,
        }
    }
}

pub(crate) fn is_transient(error: &ServiceError) -> bool {
    error.kind == ErrorKind::Network
        || (error.kind == ErrorKind::Api && error.code.as_deref() == Some("04000015"))
}

/// 构造带认证的请求头（每次重新计算签名）。content_type 按接口区分。
pub fn signed_headers(
    body: &str,
    authorization: &str,
    content_type: &str,
) -> Vec<(&'static str, String)> {
    vec![
        ("accept", "application/json, text/plain, */*".into()),
        ("authorization", format!("Basic {authorization}")),
        ("caller", "web".into()),
        ("cms-device", "default".into()),
        ("content-type", content_type.into()),
        ("inner-hcy-router-https", "1".into()),
        ("mcloud-channel", "1000101".into()),
        ("mcloud-client", "10701".into()),
        ("mcloud-route", "001".into()),
        ("mcloud-sign", build_sign_header(body)),
        ("mcloud-version", "7.14.0".into()),
        ("origin", "https://yun.139.com".into()),
        ("referer", "https://yun.139.com/w/".into()),
        (
            "x-deviceinfo",
            "||9|7.14.0|chrome|120.0.0.0|||windows 10||zh-CN|||".into(),
        ),
        ("x-huawei-channelsrc", "10000034".into()),
        ("x-inner-ntwk", "2".into()),
        ("x-m4c-caller", "PC".into()),
        ("x-m4c-src", "10002".into()),
        ("x-svctype", "1".into()),
        ("x-yun-api-version", "v1".into()),
        ("x-yun-app-channel", "10000034".into()),
        ("x-yun-channel-source", "10000034".into()),
        (
            "x-yun-client-info",
            "||13|7.14.0|chrome|120.0.0.0|||windows 10||zh-CN|||dW5kZWZpbmVk||".into(),
        ),
        ("x-yun-module-type", "100".into()),
        ("x-yun-svc-type", "1".into()),
    ]
}

/// 递归检查 JSON 中是否有 success=false。
pub fn has_nested_failure(value: &Value) -> bool {
    match value {
        Value::Array(items) => items.iter().any(has_nested_failure),
        Value::Object(map) => {
            if map.get("success") == Some(&Value::Bool(false)) {
                return true;
            }
            map.values().any(has_nested_failure)
        }
        _ => false,
    }
}

/// 解析响应文本为 JSON 并校验 success。
pub fn parse_base_response(text: &str, endpoint: &str, batch: bool) -> Result<Value> {
    let parsed: Value = serde_json::from_str(text).map_err(|e| {
        ServiceError::new(
            ErrorKind::Api,
            format!("{endpoint}: 响应不是合法 JSON: {e}"),
        )
    })?;
    let success = parsed
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let nested = batch && success && has_nested_failure(&parsed);
    if !success || nested {
        let message = parsed
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(if nested {
                "批量操作失败（可能部分完成）"
            } else {
                "服务端返回失败"
            });
        let code = parsed
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let err = ServiceError::new(ErrorKind::Api, format!("{endpoint}: {message}"));
        return Err(if code.is_empty() {
            err
        } else {
            err.with_code(code)
        });
    }
    Ok(parsed)
}

/// 发送签名 POST，返回 data 字段（缺失时为空对象）。
pub async fn signed_post(
    client: &Client,
    url: &str,
    body: &Value,
    authorization: &str,
    batch: bool,
    timeout: std::time::Duration,
) -> Result<Value> {
    let body_text = serde_json::to_string(body)
        .map_err(|e| ServiceError::new(ErrorKind::Internal, format!("序列化请求体失败: {e}")))?;
    let mut request = client.post(url).timeout(timeout);
    for (name, value) in signed_headers(&body_text, authorization, "application/json") {
        request = request.header(name, value);
    }
    let response: Response = request
        .body(body_text)
        .send()
        .await
        .map_err(|e| ServiceError::new(ErrorKind::Network, format!("请求失败 {url}: {e}")))?;
    if !response.status().is_success() {
        let kind = match response.status().as_u16() {
            408 | 502 | 503 | 504 => ErrorKind::Network,
            _ => ErrorKind::Api,
        };
        return Err(ServiceError::new(
            kind,
            format!("请求失败 {url}: HTTP {}", response.status()),
        ));
    }
    let text = response
        .text()
        .await
        .map_err(|e| ServiceError::new(ErrorKind::Network, format!("读取响应失败: {e}")))?;
    let mut parsed = parse_base_response(&text, url, batch)?;
    Ok(parsed
        .get_mut("data")
        .map(Value::take)
        .unwrap_or_else(|| serde_json::json!({})))
}

/// 发送路由解析请求。该接口与业务接口一样需要签名与认证。
pub async fn route_post(
    client: &Client,
    url: &str,
    body: &Value,
    authorization: &str,
) -> Result<Value> {
    let body_text = serde_json::to_string(body)
        .map_err(|e| ServiceError::new(ErrorKind::Internal, format!("序列化请求体失败: {e}")))?;
    let mut request = client.post(url).timeout(std::time::Duration::from_secs(15));
    for (name, value) in signed_headers(&body_text, authorization, "application/json;charset=UTF-8")
    {
        request = request.header(name, value);
    }
    let response = request
        .body(body_text)
        .send()
        .await
        .map_err(|e| ServiceError::new(ErrorKind::Network, format!("路由解析请求失败: {e}")))?;
    if !response.status().is_success() {
        return Err(ServiceError::new(
            ErrorKind::Api,
            format!("路由解析失败: HTTP {}", response.status()),
        ));
    }
    let parsed: Value = response
        .json()
        .await
        .map_err(|e| ServiceError::new(ErrorKind::Api, format!("路由解析响应无效: {e}")))?;
    if parsed.get("success").and_then(Value::as_bool) != Some(true) {
        let message = parsed
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("未知错误");
        return Err(ServiceError::new(
            ErrorKind::Api,
            format!("路由解析失败: {message}"),
        ));
    }
    Ok(parsed
        .get("data")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn retry_budget_is_bounded_and_permanent_errors_stop_immediately() {
        for (code, expected, seconds) in [("04000015", 5, 30), ("04010319", 1, 0)] {
            let start = tokio::time::Instant::now();
            let mut calls = 0;
            let result: Result<()> = retry_transient(4, || {
                calls += 1;
                async { Err(ServiceError::new(ErrorKind::Api, "模拟失败").with_code(code)) }
            })
            .await;
            assert_eq!(result.unwrap_err().code.as_deref(), Some(code));
            assert_eq!(calls, expected);
            assert_eq!(start.elapsed(), Duration::from_secs(seconds));
        }
    }
}
