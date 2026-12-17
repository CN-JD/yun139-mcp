//! 只在临时目录和本地模拟服务中验证同步边界。

use std::fs;

use httpmock::prelude::*;
use serde_json::json;
use tempfile::tempdir;
use yun139_mcp::client::DriveClient;
use yun139_mcp::error::ErrorKind;
use yun139_mcp::ops::sync::{plan_sync, sync_paths};
use yun139_mcp::tools::SyncArgs;
use yun139_mcp::types::ServiceConfig;

#[tokio::test]
async fn cleanup_preserves_recovery_files_and_only_removes_unexcluded_extras() {
    let dir = tempdir().unwrap();
    for name in [
        "extra",
        "keep.txt",
        ".cloud139-backup-file",
        ".cloud139-upload-file",
    ] {
        fs::write(dir.path().join(name), "x").unwrap();
    }
    let server = MockServer::start();
    server.mock(|when, then| {
        when.method(POST).path("/file/list");
        then.json_body(json!({"success":true,"data":{"items":[]}}));
    });
    let outcome = sync_paths(
        &client(&server),
        "cloud:/",
        dir.path().to_str().unwrap(),
        false,
        false,
        true,
        &["*.txt".into()],
    )
    .await
    .unwrap();
    assert_eq!(outcome.executed, 1);
    assert!(outcome.failed.is_empty());
    assert!(!dir.path().join("extra").exists());
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
}

#[tokio::test]
async fn changed_remote_id_stops_cleanup() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempdir().unwrap();
    let server = MockServer::start();
    let calls = AtomicUsize::new(0);
    server.mock(|when, then| {
        when.method(POST).path("/file/list");
        then.respond_with(move |_| {
            let id = if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                "old"
            } else {
                "new"
            };
            httpmock::HttpMockResponse::builder()
                .status(200)
                .body(
                    json!({"success":true,"data":{"items":[
                        {"type":"file","name":"extra","size":1,"fileId":id}
                    ]}})
                    .to_string(),
                )
                .build()
        });
    });
    let trash = server.mock(|when, then| {
        when.method(POST).path("/recyclebin/batchTrash");
        then.json_body(json!({"success":true}));
    });
    let outcome = sync_paths(
        &client(&server),
        dir.path().to_str().unwrap(),
        "cloud:/",
        false,
        false,
        true,
        &[],
    )
    .await
    .unwrap();
    assert_eq!(outcome.failed.len(), 1);
    assert_eq!(outcome.executed, 0);
    trash.assert_calls(0);
}

fn client(server: &MockServer) -> DriveClient {
    DriveClient::new(
        ServiceConfig {
            authorization: "mock".into(),
            account: "test".into(),
            host: Some(server.base_url()),
            token_expire_time: Some(i64::MAX),
            ..Default::default()
        },
        reqwest::Client::new(),
    )
    .unwrap()
}

#[tokio::test]
async fn nonrecursive_plans_never_touch_descendants_in_either_direction() {
    let server = MockServer::start();
    let client = client(&server);
    let dir = tempdir().unwrap();
    let local = dir.path().to_str().unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    fs::write(dir.path().join("sub").join("keep"), "data").unwrap();
    fs::write(dir.path().join("same"), "a").unwrap();
    let root = server.mock(|when, then| {
        when.method(POST)
            .path("/file/list")
            .json_body_includes(r#"{"parentFileId":"/"}"#);
        then.json_body(json!({"success":true,"data":{"items":[
            {"type":"folder","name":"sub","fileId":"dir"},
            {"type":"file","name":"same","fileId":"f","size":1}
        ]}}));
    });
    for (src, dst) in [(local, "cloud:/"), ("cloud:/", local)] {
        let result = sync_paths(&client, src, dst, false, false, true, &[])
            .await
            .unwrap();
        assert!(result.actions.is_empty());
    }
    root.assert_calls(2);
    assert!(dir.path().join("sub").join("keep").exists());
}

#[tokio::test]
async fn documented_preview_alias_and_relative_exclusions_leave_files_alone() {
    let dir = tempdir().unwrap();
    let local = dir.path().to_str().unwrap();
    fs::write(dir.path().join("extra"), "keep").unwrap();
    let server = MockServer::start();
    let client = client(&server);
    server.mock(|when,then|{
        when.method(POST).path("/file/list").json_body_includes(r#"{"parentFileId":"/"}"#);
        then.json_body(json!({"success":true,"data":{"items":[{"name":"base","type":"folder","fileId":"base"}]}}));
    });
    server.mock(|when, then| {
        when.method(POST)
            .path("/file/list")
            .json_body_includes(r#"{"parentFileId":"base"}"#);
        then.json_body(json!({"success":true,"data":{"items":[
            {"name":"skip","type":"folder","fileId":"skip"},
            {"name":"ignore.txt","type":"file","size":2,"fileId":"ignore"}
        ]}}));
    });
    let args: SyncArgs = serde_json::from_value(json!({
        "source":"cloud:/base","target":local,"delete":true,"recursive":true,
        "dryRun":true,"exclude":["skip","ignore.txt"]
    }))
    .unwrap();
    let preview = sync_paths(
        &client,
        &args.source,
        &args.target,
        args.recursive,
        args.dry_run,
        args.delete,
        &args.exclude,
    )
    .await
    .unwrap();
    assert!(preview.dry_run);
    assert_eq!(preview.actions.len(), 1);
    assert_eq!(preview.actions[0].kind, "delete");
    assert_eq!(preview.executed, 0);
    assert!(dir.path().join("extra").exists());
    let up = plan_sync(&client, local, "cloud:/base", true, true, &args.exclude)
        .await
        .unwrap();
    assert_eq!(up.actions.len(), 1);
    assert_eq!(up.actions[0].kind, "upload");
    assert!(
        plan_sync(&client, local, "cloud:/base", true, true, &["[".into()])
            .await
            .is_err()
    );
}

#[tokio::test]
async fn failed_download_blocks_deletes_and_does_not_repeat_lookup() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("old"), "keep").unwrap();
    let server = MockServer::start();
    let root = server.mock(|when, then| {
        when.method(POST).path("/file/list");
        then.json_body(json!({"success":true,"data":{"items":[
            {"name":"new","type":"file","size":10,"fileId":"new-id"}
        ]}}));
    });
    server.mock(|when, then| {
        when.method(POST)
            .path("/file/getDownloadUrl")
            .json_body_includes(r#"{"fileId":"new-id"}"#);
        then.json_body(json!({"success":false,"message":"failed"}));
    });
    let result = sync_paths(
        &client(&server),
        "cloud:/",
        dir.path().to_str().unwrap(),
        false,
        false,
        true,
        &[],
    )
    .await
    .unwrap();
    assert_eq!(result.actions.len(), 2);
    assert_eq!(result.failed.len(), 1);
    assert_eq!(result.executed, 0);
    assert!(dir.path().join("old").exists());
    root.assert();
}

#[tokio::test]
async fn invalid_listing_or_cycle_must_not_be_interpreted_as_an_empty_source() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("old"), "keep").unwrap();
    let server = MockServer::start();
    for data in [
        json!({}),
        json!({"total":1,"items":[]}),
        json!({"items":[{"name":"loop","type":"folder","fileId":"/"}]}),
    ] {
        let mut root = server.mock(|when, then| {
            when.method(POST).path("/file/list");
            then.json_body(json!({"success":true,"data":data}));
        });
        let e = sync_paths(
            &client(&server),
            "cloud:/",
            dir.path().to_str().unwrap(),
            true,
            false,
            true,
            &[],
        )
        .await
        .unwrap_err();
        assert_eq!(e.kind, ErrorKind::Api);
        assert!(dir.path().join("old").exists());
        root.assert();
        root.delete();
    }
}
