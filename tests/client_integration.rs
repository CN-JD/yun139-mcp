//! 客户端集成测试：用本地 mock HTTP 服务验证协议交互，无需真实云盘凭据。

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use httpmock::prelude::*;
use reqwest::Client;
use yun139_mcp::client::DriveClient;
use yun139_mcp::credentials::config_from_token;
use yun139_mcp::error::ErrorKind;

fn test_config(host: &str) -> yun139_mcp::types::ServiceConfig {
    let token = BASE64.encode("pc:13800138000:recAbc|1|RCS|4102444800000|sig");
    let mut config = config_from_token(&token).unwrap();
    config.host = Some(host.to_string());
    config
}

#[tokio::test]
async fn list_page_sends_signed_headers_and_parses_items() {
    let server = MockServer::start();
    let mock = server.mock(|when, then| {
        when.method(POST)
            .path("/file/list")
            .header_exists("authorization")
            .header_exists("mcloud-sign");
        then.status(200).json_body(serde_json::json!({
            "success": true,
            "data": {
                "items": [
                    {"fileId": "f1", "name": "a.txt", "size": 12, "type": "file"},
                    {"fileId": "d1", "name": "docs", "size": 0, "type": "folder"}
                ],
                "nextPageCursor": "",
                "total": 2
            }
        }));
    });
    let client = DriveClient::new(test_config(&server.base_url()), Client::new()).unwrap();
    let (items, cursor, total) = client.list_page("/", "", 100).await.unwrap();
    mock.assert();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].name, "a.txt");
    // 真实服务端返回驼峰字段名，必须正确映射到 ID/大小/类型
    assert_eq!(items[0].file_id, "f1");
    assert_eq!(items[0].size, 12);
    assert_eq!(items[0].kind, yun139_mcp::types::EntryKind::File);
    assert_eq!(items[1].file_id, "d1");
    assert_eq!(items[1].kind, yun139_mcp::types::EntryKind::Folder);
    assert_eq!(cursor, "");
    assert_eq!(total, 2);
}

#[tokio::test]
async fn list_all_follows_cursor_and_detects_loop() {
    let server = MockServer::start();
    let page1 = server.mock(|when, then| {
        when.method(POST).path("/file/list").body_includes("pageCursor\":\"\"");
        then.status(200).json_body(serde_json::json!({
            "success": true,
            "data": {"items": [{"fileId":"f1","name":"a","size":1,"type":"file"}], "nextPageCursor": "cur-1", "total": 2}
        }));
    });
    let page2 = server.mock(|when, then| {
        when.method(POST).path("/file/list").body_includes("cur-1");
        then.status(200).json_body(serde_json::json!({
            "success": true,
            "data": {"items": [{"fileId":"f2","name":"b","size":2,"type":"file"}], "nextPageCursor": "cur-1", "total": 2}
        }));
    });
    let client = DriveClient::new(test_config(&server.base_url()), Client::new()).unwrap();
    let err = client.list_all("/", 100).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Api);
    assert!(err.message.contains("游标重复"));
    page1.assert();
    page2.assert();
}

#[tokio::test]
async fn create_folder_and_resolve_path() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/file/list");
        then.status(200).json_body(serde_json::json!({
            "success": true,
            "data": {"items": [], "nextPageCursor": "", "total": 0}
        }));
    });
    server.mock(|when, then| {
        when.method(POST).path("/file/create");
        then.status(200).json_body(serde_json::json!({
            "success": true, "data": {"fileId": "d-new", "fileName": "photos"}
        }));
    });
    let client = DriveClient::new(test_config(&server.base_url()), Client::new()).unwrap();
    let (id, name) = client.create_folder("/", "photos").await.unwrap();
    assert_eq!(id, "d-new");
    assert_eq!(name, "photos");
    let resolved = client.resolve_path("/missing").await.unwrap_err();
    assert_eq!(resolved.kind, ErrorKind::NotFound);
}

#[tokio::test]
async fn resolve_path_walks_nested_ids() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/file/list").body_includes("\"parentFileId\":\"/\"");
        then.status(200).json_body(serde_json::json!({
            "success": true,
            "data": {"items": [{"fileId":"d1","name":"docs","type":"folder","size":null}], "nextPageCursor": null, "total": 1}
        }));
    });
    server.mock(|when, then| {
        when.method(POST).path("/file/list").body_includes("\"parentFileId\":\"d1\"");
        then.status(200).json_body(serde_json::json!({
            "success": true,
            "data": {"items": [{"fileId":"f2","name":"a.txt","type":"file","size":12}], "nextPageCursor": null, "total": 1}
        }));
    });
    let client = DriveClient::new(test_config(&server.base_url()), Client::new()).unwrap();
    assert_eq!(client.resolve_path("/").await.unwrap().id, "/");
    let resolved = client.resolve_path("/docs/a.txt").await.unwrap();
    assert_eq!(resolved.id, "f2");
    assert_eq!(resolved.entry.unwrap().size, 12);
    let dir = client.resolve_path("docs").await.unwrap();
    assert_eq!(dir.id, "d1");
}

#[tokio::test]
async fn batch_operations_detect_partial_failure() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/recyclebin/batchTrash");
        then.status(200).json_body(serde_json::json!({
            "success": true,
            "data": {"results": [{"fileId":"f1","success":true},{"fileId":"f2","success":false}]}
        }));
    });
    let client = DriveClient::new(test_config(&server.base_url()), Client::new()).unwrap();
    let err = client.trash(&["f1".into(), "f2".into()]).await.unwrap_err();
    assert_eq!(err.kind, ErrorKind::Api);
    assert!(err.message.contains("批量操作失败"));
}

#[tokio::test]
async fn upload_session_rapid_upload() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/file/list");
        then.json_body(serde_json::json!({"success":true,"data":{"items":[]}}));
    });
    server.mock(|when, then| {
        when.method(POST).path("/file/create");
        then.status(200).json_body(serde_json::json!({
            "success": true,
            "data": {"fileId":"f-new","fileName":"a.txt","uploadId":"","partInfos":[],"rapidUpload":true,"exist":false}
        }));
    });
    let client = DriveClient::new(test_config(&server.base_url()), Client::new()).unwrap();
    let session = client
        .init_upload("/", "a.txt", 5, "abc", 100, "text/plain", false)
        .await
        .unwrap();
    assert_eq!(session.file_id, "f-new");
    assert!(session.rapid_upload);
    assert!(session.parts.is_empty());
}

#[tokio::test]
async fn route_resolution_when_no_cached_host() {
    let server = MockServer::start();
    let route = server.mock(|when, then| {
        when.method(POST)
            .path("/user/route/qryRoutePolicy")
            .header_exists("authorization")
            .header_exists("mcloud-sign")
            .header("content-type", "application/json;charset=UTF-8");
        then.status(200).json_body(serde_json::json!({
            "success": true,
            "data": {"routePolicyList": [
                {"modName": "other", "httpsUrl": "https://other.example.com"},
                {"modName": "personal", "httpsUrl": "https://personal.example.com/hcy"}
            ]}
        }));
    });
    let token = BASE64.encode("pc:13800138000:recAbc|1|RCS|4102444800000|sig");
    let config = config_from_token(&token).unwrap();
    let route_url = format!("{}/user/route/qryRoutePolicy", server.base_url());
    let client = DriveClient::new(config, Client::new())
        .unwrap()
        .with_route_url(route_url);
    let (first, second) = tokio::join!(client.resolve_host(), client.resolve_host());
    let host = first.unwrap();
    assert_eq!(second.unwrap(), host);
    route.assert();
    assert_eq!(host, "https://personal.example.com/hcy");
    assert_eq!(
        client.config().host.as_deref(),
        Some("https://personal.example.com/hcy")
    );
}

#[tokio::test]
async fn numbered_page_and_lookup_stop_early_with_total() {
    let server = MockServer::start();
    let first = server.mock(|when, then| {
        when.method(POST)
            .path("/file/list")
            .json_body_includes(r#"{"pageInfo":{"pageCursor":""}}"#);
        then.json_body(serde_json::json!({"success":true,"data":{"items":[
            {"fileId":"a","name":"a","size":1,"type":"file"}
        ],"total":500,"nextPageCursor":"next"}}));
    });
    let client = DriveClient::new(test_config(&server.base_url()), Client::new()).unwrap();
    assert_eq!(
        client.find_child("/", "a").await.unwrap().unwrap().file_id,
        "a"
    );
    let (items, total) = client.list_numbered("/", 1, 1).await.unwrap();
    assert_eq!(total, 500);
    assert_eq!(items.len(), 1);
    assert!(client.list_numbered("/", 0, 1).await.is_err());
    assert!(client.list_numbered("/", 1, 0).await.is_err());
    first.assert_calls(2);
}

#[tokio::test]
async fn numbered_page_counts_all_items_if_total_is_missing() {
    let server = MockServer::start();
    for (key, name, next) in [("", "a", "2"), ("2", "b", "3"), ("3", "c", "")] {
        server.mock(|when, then| {
            when.method(POST)
                .path("/file/list")
                .json_body_includes(serde_json::json!({"pageInfo":{"pageCursor":key}}).to_string());
            then.json_body(serde_json::json!({"success":true,"data":{"items":[
                {"fileId":name,"name":name,"type":"file","size":1}
            ],"nextPageCursor":next}}));
        });
    }
    let client = DriveClient::new(test_config(&server.base_url()), Client::new()).unwrap();
    let (items, total) = client.list_numbered("/", 2, 2).await.unwrap();
    assert_eq!(total, 3);
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].name, "c");
}

#[tokio::test]
async fn move_to_parent_is_allowed_but_move_into_child_is_rejected() {
    use yun139_mcp::ops::changes::move_paths;
    let server = MockServer::start();
    for (parent, name) in [("/", "a"), ("a", "b")] {
        server.mock(|when, then| {
            when.method(POST)
                .path("/file/list")
                .json_body_includes(serde_json::json!({"parentFileId":parent}).to_string());
            then.json_body(serde_json::json!({"success":true,"data":{"items":[
                {"fileId":name,"name":name,"type":"folder"}
            ]}}));
        });
    }
    let moved = server.mock(|when, then| {
        when.method(POST)
            .path("/file/batchMove")
            .json_body_includes(r#"{"fileIds":["b"],"toParentFileId":"/"}"#);
        then.json_body(serde_json::json!({"success":true}));
    });
    let client = DriveClient::new(test_config(&server.base_url()), Client::new()).unwrap();
    let err = move_paths(&client, &["/a".into()], "/a/b", true)
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Validation);
    move_paths(&client, &["/a/b".into()], "/", false)
        .await
        .unwrap();
    moved.assert();
}
