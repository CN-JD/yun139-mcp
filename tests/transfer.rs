//! 本地 HTTP 验证分片内容、请求次数以及下载失败后的目标文件。

use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};

use httpmock::prelude::*;
use httpmock::HttpMockResponse;
use serde_json::json;
use tempfile::tempdir;
use yun139_mcp::client::DriveClient;
use yun139_mcp::error::ErrorKind;
use yun139_mcp::ops::transfer::{download_path, upload_path, upload_single};
use yun139_mcp::types::ServiceConfig;

fn client(server: &MockServer) -> DriveClient {
    DriveClient::new(
        ServiceConfig {
            authorization: "mock".into(),
            account: "test".into(),
            host: Some(server.base_url()),
            token_expire_time: Some(i64::MAX),
            part_size: 3,
            ..Default::default()
        },
        reqwest::Client::new(),
    )
    .unwrap()
}

#[tokio::test]
async fn zero_length_file_supports_direct_creation_and_pending_part() {
    let server = MockServer::start();
    let source = tempfile::NamedTempFile::new().unwrap();
    for pending in [false, true] {
        server.mock(|when, then| {
            when.method(POST).path("/file/list");
            then.json_body(serde_json::json!({"success":true,"data":{"items":[]}}));
        });

        let parts = if pending {
            vec![json!({"partNumber":1,"uploadUrl":server.url("/part")})]
        } else {
            vec![]
        };
        let mut create = server.mock(|when,then| {
            when.method(POST).path("/file/create")
                .json_body_includes(r#"{"fileRenameMode":"auto_rename","size":0,"partInfos":[{"partNumber":1,"partSize":0,"parallelHashCtx":{"partOffset":0}}]}"#);
            then.json_body(json!({"success":true,"data":{"fileId":"id","uploadId":"u","partInfos":parts}}));
        });
        let put = server.mock(|when, then| {
            when.method(PUT).path("/part").header("content-length", "0");
            then.status(200);
        });
        let complete = server.mock(|when, then| {
            when.method(POST)
                .path("/file/complete")
                .json_body_includes(r#"{"fileId":"id","uploadId":"u"}"#);
            then.json_body(json!({"success":true}));
        });
        assert_eq!(
            upload_single(&client(&server), source.path(), "/", "empty", false)
                .await
                .unwrap(),
            "empty"
        );
        create.assert();
        put.assert_calls(usize::from(pending));
        complete.assert_calls(usize::from(pending));
        create.delete();
        server.reset();
    }
}

#[tokio::test]
async fn split_upload_sends_each_range_once_and_checks_uncertain_completion() {
    let server = MockServer::start();
    let dir = tempdir().unwrap();
    let source = dir.path().join("a");
    fs::write(&source, b"abcde").unwrap();
    let create = server.mock(|when, then| {
        when.method(POST).path("/file/create");
        then.json_body(
            json!({"success":true,"data":{"fileId":"id","uploadId":"u","partInfos":[
            {"partNumber":2,"uploadUrl":server.url("/tail")},
            {"partNumber":1,"uploadUrl":server.url("/head")}]}}),
        );
    });
    let head = server.mock(|when, then| {
        when.method(PUT)
            .path("/head")
            .header("content-length", "3")
            .body("abc");
        then.status(200);
    });
    let tail = server.mock(|when, then| {
        when.method(PUT)
            .path("/tail")
            .header("content-length", "2")
            .body("de");
        then.status(200);
    });
    let complete = server.mock(|when, then| {
        when.method(POST).path("/file/complete");
        let count = AtomicUsize::new(0);
        then.respond_with(move |_| {
            let code = if count.fetch_add(1, Ordering::Relaxed) == 0 {
                "04000015"
            } else {
                "session_missing"
            };
            HttpMockResponse::builder()
                .status(200)
                .body(json!({"success":false,"code":code}).to_string())
                .build()
        });
    });
    let listed = server.mock(|when, then| {
        when.method(POST)
            .path("/file/list")
            .json_body_includes(r#"{"parentFileId":"dir"}"#);
        then.json_body(json!({"success":true,"data":{"items":[{
            "fileId":"id","type":"file","size":5,"contentHashAlgorithm":"SHA256",
            "contentHash":"36bbe50ed96841d10443bcb670d6554f0a34b761be67ec9c4a8ad2c0c44ca42c"
        }]}}));
    });
    upload_single(&client(&server), &source, "dir", "a", false)
        .await
        .unwrap();
    create.assert();
    head.assert();
    tail.assert();
    complete.assert_calls(2);
    listed.assert_calls(2);
}

#[tokio::test]
async fn invalid_layout_and_uncertain_creation_never_replay_create() {
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/file/list");
        then.json_body(serde_json::json!({"success":true,"data":{"items":[]}}));
    });
    let client = client(&server);
    let create = server.mock(|when, then| {
        when.method(POST).path("/file/create");
        then.json_body(json!({"success":false,"code":"04000015"}));
    });
    for (size, part) in [(1, 0), (u64::MAX, 1)] {
        let e = client
            .init_upload("/", "a", size, "sha", part, "text/plain", false)
            .await
            .unwrap_err();
        assert_eq!(e.kind, ErrorKind::Validation);
    }
    let e = client
        .init_upload("/", "a", 1, "sha", 1, "text/plain", false)
        .await
        .unwrap_err();
    assert_eq!(e.code.as_deref(), Some("04000015"));
    create.assert();
}

#[tokio::test]
async fn nested_upload_reuses_parent_and_rejects_non_recursive_before_writing() {
    let server = MockServer::start();
    let client = client(&server);
    let dir = tempdir().unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    for file in ["a", "b"] {
        fs::write(dir.path().join("sub").join(file), "abc").unwrap();
    }
    let listing=server.mock(|when,then|{
        when.method(POST).path("/file/list");
        then.json_body(json!({"success":true,"data":{"items":[{"name":"sub","fileId":"sub-id","type":"folder"}]}}));
    });
    let upload = server.mock(|when, then| {
        when.method(POST)
            .path("/file/create")
            .json_body_includes(r#"{"parentFileId":"sub-id","type":"file"}"#);
        then.json_body(json!({"success":true,"data":{"fileId":"f","rapidUpload":true}}));
    });
    let path = dir.path().to_str().unwrap();
    assert!(upload_path(&client, path, "/new", false, false, true)
        .await
        .is_err());
    listing.assert_calls(0);
    let outcome = upload_path(&client, path, "/", true, false, true)
        .await
        .unwrap();
    assert!(outcome.failed.is_empty());
    assert_eq!(outcome.uploaded.len(), 2);
    listing.assert_calls(2);
    upload.assert_calls(2);
}

#[tokio::test]
async fn download_replaces_only_after_validation_and_preserves_neighbor() {
    let server = MockServer::start();
    let client = client(&server);
    let dir = tempdir().unwrap();
    let target = dir.path().join("a.txt");
    let neighbor = dir.path().join("a.part");
    fs::write(&target, "old").unwrap();
    fs::write(&neighbor, "keep").unwrap();
    server.mock(|when,then|{
        when.method(POST).path("/file/list");
        then.json_body(json!({"success":true,"data":{"items":[{"name":"a.txt","fileId":"a","size":3,"type":"file"}]}}));
    });
    server.mock(|when, then| {
        when.method(POST).path("/file/getDownloadUrl");
        then.json_body(json!({"success":true,"data":{"url":server.url("/data")}}));
    });
    for (status, body, expected) in [(200, "xx", "old"), (206, "new", "old"), (200, "new", "new")] {
        let mut response = server.mock(|when, then| {
            when.method(GET)
                .path("/data")
                .header("accept-encoding", "identity");
            then.status(status).body(body);
        });
        let result = download_path(&client, "/a.txt", target.to_str().unwrap(), false).await;
        assert_eq!(result.is_ok(), expected == "new");
        assert_eq!(fs::read_to_string(&target).unwrap(), expected);
        assert_eq!(fs::read_to_string(&neighbor).unwrap(), "keep");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        response.delete();
    }
}

#[tokio::test]
async fn upload_checks_conflicts_before_using_server_auto_rename() {
    let server = MockServer::start();
    let client = client(&server);
    let source = tempfile::NamedTempFile::new().unwrap();
    server.mock(|when, then| {
        when.method(POST).path("/file/list");
        then.json_body(json!({"success":true,"data":{"items":[
            {"fileId":"f","type":"file","name":"a","size":3},
            {"fileId":"d","type":"folder","name":"dir"}
        ]}}));
    });
    let create = server.mock(|when, then| {
        when.method(POST)
            .path("/file/create")
            .json_body_includes(r#"{"fileRenameMode":"auto_rename","name":"a"}"#);
        then.json_body(json!({"success":true,"data":{"fileId":"new","fileName":"a(1)"}}));
    });
    for (name, force) in [("a", false), ("dir", true), ("dir", false)] {
        let error = upload_single(&client, source.path(), "/", name, force)
            .await
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Conflict);
    }
    create.assert_calls(0);
    assert_eq!(
        upload_single(&client, source.path(), "/", "a", true)
            .await
            .unwrap(),
        "a(1)"
    );
    create.assert();
}
