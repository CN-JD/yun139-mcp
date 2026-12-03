//! 单元测试：凭据解析、签名算法、路径工具、响应解析、续期 XML。

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use yun139_mcp::credentials::{
    build_refresh_body, config_from_token, is_refresh_due, parse_login_token,
    parse_refresh_response, REFRESH_THRESHOLD_MS,
};
use yun139_mcp::error::ErrorKind;
use yun139_mcp::http::{has_nested_failure, parse_base_response};
use yun139_mcp::paths::{
    is_descendant, join_remote_path, normalize_remote_path, parse_cloud_uri, split_path,
    validate_name,
};
use yun139_mcp::signer::{calculate_sign, encode_uri_component, generate_nonce};

fn make_token(account: &str, token_info: &str) -> String {
    BASE64.encode(format!("pc:{account}:{token_info}"))
}

#[test]
fn parse_token_ok() {
    let token_info = "recAbc|1|RCS|1798796830923|sig-value";
    let token = make_token("13800138000", token_info);
    let parsed = parse_login_token(&format!("Basic {token}")).unwrap();
    assert_eq!(parsed.account, "13800138000");
    assert_eq!(parsed.token_info, token_info);
    assert_eq!(parsed.expire_time, 1798796830923);
}

#[test]
fn parse_token_with_basic_prefix_in_config() {
    let token = make_token("13800138000", "abc|1|RCS|1798796830923|sig");
    let config = config_from_token(&format!("Basic {token}")).unwrap();
    assert_eq!(config.authorization, token);
    assert_eq!(config.account, "13800138000");
    assert_eq!(
        config.refresh_token.as_deref(),
        Some("abc|1|RCS|1798796830923|sig")
    );
}

#[test]
fn parse_token_invalid() {
    let bad = BASE64.encode("not-a-valid-token");
    let err = parse_login_token(&bad).unwrap_err();
    assert_eq!(err.kind, ErrorKind::Auth);
}

#[test]
fn refresh_due_logic() {
    let mut config = config_from_token(&make_token("a", "x|1|RCS|1000|s")).unwrap();
    config.token_expire_time = Some(1000);
    assert!(is_refresh_due(&config, 1000));
    config.token_expire_time = Some(REFRESH_THRESHOLD_MS + 5000);
    assert!(!is_refresh_due(&config, 1000));
    config.token_expire_time = None;
    assert!(is_refresh_due(&config, 1000));
}

#[test]
fn refresh_body_and_response() {
    let body = build_refresh_body("tok<en&", "13800138000");
    assert!(body.contains("<token>tok&lt;en&amp;</token>"));
    assert!(body.contains("<clienttype>656</clienttype>"));

    let xml = "<root><return>0</return><desc>ok</desc><token>new-token</token><expiretime>2592000</expiretime></root>";
    let (token, expire) = parse_refresh_response(xml).unwrap();
    assert_eq!(token, "new-token");
    assert_eq!(expire, 2592000);

    let bad = "<root><return>1</return><desc>failed</desc></root>";
    assert!(parse_refresh_response(bad).is_err());
}

#[test]
fn sign_encode_and_determinism() {
    assert_eq!(encode_uri_component("a b/c"), "a%20b%2Fc");
    assert_eq!(encode_uri_component("a-b_.~!'()*"), "a-b_.~!'()*");
    let sign1 = calculate_sign("{\"a\":1}", "2026-12-03 10:00:00", "abcdefghijklmnop");
    let sign2 = calculate_sign("{\"a\":1}", "2026-12-03 10:00:00", "abcdefghijklmnop");
    assert_eq!(sign1, sign2);
    assert_eq!(sign1.len(), 32);
    assert!(sign1
        .chars()
        .all(|c| c.is_ascii_hexdigit() || c.is_ascii_uppercase()));
    assert_ne!(generate_nonce(16), generate_nonce(16));
}

#[test]
fn path_helpers() {
    assert_eq!(normalize_remote_path("/a/./b/../c").unwrap(), "/a/c");
    assert_eq!(normalize_remote_path("a/b").unwrap(), "/a/b");
    assert!(normalize_remote_path("/a/../../x").unwrap() == "/x");
    assert!(validate_name("bad/name").is_err());
    assert!(validate_name("CON").is_err());
    assert_eq!(join_remote_path("/a/b", "c").unwrap(), "/a/b/c");
    assert_eq!(split_path("/a/b/c").unwrap(), ("/a/b".into(), "c".into()));
    assert!(is_descendant("/a/b/c", "/a/b"));
    assert!(is_descendant("/a/b", "/a"));
    assert!(!is_descendant("/a", "/a/b"));
    assert_eq!(parse_cloud_uri("cloud:/backup"), Some("/backup".into()));
    assert_eq!(parse_cloud_uri("./local"), None);
}

#[test]
fn response_parsing() {
    assert!(has_nested_failure(
        &serde_json::json!({"success": true, "data": {"success": false}})
    ));
    assert!(!has_nested_failure(
        &serde_json::json!({"success": true, "data": {"ok": true}})
    ));
    let ok = parse_base_response(
        r#"{"success":true,"data":{"fileId":"1"}}"#,
        "/file/create",
        false,
    )
    .unwrap();
    assert_eq!(ok["data"]["fileId"], "1");
    let err = parse_base_response(
        r#"{"success":false,"message":"boom","code":"123"}"#,
        "/file/list",
        false,
    )
    .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Api);
    assert_eq!(err.code.as_deref(), Some("123"));
}
