//! 通过独立 stdio 进程测试回收站开关，所有请求只发往本机模拟服务。
use httpmock::prelude::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdout, Command, Stdio};
use yun139_mcp::tools::TOOL_COUNT;

struct Server {
    child: Child,
    output: BufReader<ChildStdout>,
    _profile: tempfile::NamedTempFile,
    seq: u32,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.child.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    fn start(mock: &MockServer, enable: Option<&str>) -> Self {
        let mut profile = tempfile::NamedTempFile::new().unwrap();
        serde_json::to_writer(&mut profile,&json!({"host":mock.base_url(),"account":"mock","authorization":"test","token_expire_time":i64::MAX})).unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_yun139-mcp"));
        cmd.env_remove("YUN139_TOKEN")
            .env_remove("YUN139_MCP_ENABLE_PURGE")
            .env("YUN139_MCP_CONFIG", profile.path())
            .env("NO_PROXY", "*")
            .env("no_proxy", "*");
        if let Some(value) = enable {
            cmd.env("YUN139_MCP_ENABLE_PURGE", value);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut server = Self {
            child,
            output,
            _profile: profile,
            seq: 0,
        };
        let hello=server.rpc("initialize",json!({"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}));
        assert_eq!(hello["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        writeln!(
            server.child.stdin.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .unwrap();
        server
    }
    fn rpc(&mut self, method: &str, params: Value) -> Value {
        self.seq += 1;
        writeln!(
            self.child.stdin.as_mut().unwrap(),
            "{}",
            json!({"jsonrpc":"2.0","id":self.seq,"method":method,"params":params})
        )
        .unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        let reply: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(reply["id"], self.seq);
        assert!(reply.get("error").is_none(), "{reply}");
        reply["result"].clone()
    }
    fn tool(&mut self, op: &str, args: Value, error: bool) -> Value {
        let reply = self.rpc(
            "tools/call",
            json!({"name":format!("yun139_trash_{op}"),"arguments":args}),
        );
        assert_eq!(
            reply["isError"].as_bool().unwrap_or(false),
            error,
            "{reply}"
        );
        serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap()
    }
}
fn page(mock: &MockServer, cursor: Option<&str>, items: Value, next: Option<&str>) {
    mock.mock(|when, then| {
        when.method(POST)
            .path("/recyclebin/list")
            .json_body(json!({"pageInfo":{"pageCursor":cursor,"pageSize":100}}));
        then.json_body(json!({"success":true,"data":{"items":items,"nextPageCursor":next}}));
    });
}

#[test]
fn purge_requires_both_process_opt_in_and_explicit_confirmation() {
    let mock = MockServer::start();
    let requests = mock.mock(|when, then| {
        when.any_request();
        then.status(500);
    });
    for flag in [None, Some("false"), Some("1")] {
        let mut server = Server::start(&mock, flag);
        let data = server.tool(
            "purge",
            json!({"ids":["x"],"confirm":true,"enabled":true}),
            true,
        );
        assert_eq!(data["code"], "PURGE_DISABLED");
    }
    let mut server = Server::start(&mock, Some("true"));
    for args in [json!({"ids":["x"]}), json!({"ids":["x"],"confirm":false})] {
        assert_eq!(
            server.tool("purge", args, true)["code"],
            "PURGE_CONFIRM_REQUIRED"
        );
    }
    for ids in [
        json!([]),
        json!(["/"]),
        json!(["*"]),
        json!([" a"]),
        json!([""]),
        json!(["a", "a"]),
        json!((0..101).map(|n| n.to_string()).collect::<Vec<_>>()),
    ] {
        for op in ["purge", "restore"] {
            assert_eq!(
                server.tool(op, json!({"ids":ids,"confirm":true}), true)["kind"],
                "validation"
            );
        }
    }
    for args in [json!({"cursor":""}), json!({"page_size":0})] {
        assert_eq!(server.tool("list", args, true)["kind"], "validation");
    }
    requests.assert_calls(0);
}

#[test]
fn discover_list_and_restore_with_default_settings() {
    let mock = MockServer::start();
    page(
        &mock,
        None,
        json!([
            {"fileId":"a","type":"file","name":"同名","size":0,"remainingTime":0,"trashedAt":"2026-01-02T12:00:00+08:00"},
            {"fileId":"b","type":"folder","name":"同名","size":-1,"trashedAt":"invalid"}
        ]),
        Some("a+/b=="),
    );
    let next = mock.mock(|when, then| {
        when.path("/recyclebin/list")
            .json_body(json!({"pageInfo":{"pageCursor":"a+/b==","pageSize":7}}));
        then.json_body(json!({"success":true,"data":{"items":[],"nextPageCursor":""}}));
    });
    let restore = mock.mock(|when, then| {
        when.method(POST)
            .path("/recyclebin/batchRestore")
            .json_body(json!({"fileIds":["b","a"]}));
        then.json_body(json!({"success":true}));
    });
    let mut server = Server::start(&mock, None);
    let tools = server.rpc("tools/list", json!({}));
    let tools = tools["tools"].as_array().unwrap();
    assert_eq!(tools.len(), TOOL_COUNT);
    let purge = tools
        .iter()
        .find(|t| t["name"] == "yun139_trash_purge")
        .unwrap();
    assert_eq!(purge["annotations"]["destructiveHint"], true);
    assert_eq!(purge["inputSchema"]["required"], json!(["ids"]));
    for arg in ["ids", "confirm", "token", "config_path"] {
        assert!(
            purge["inputSchema"]["properties"].get(arg).is_some(),
            "{purge}"
        );
    }
    let first = server.tool("list", json!({}), false);
    next.assert_calls(0);
    assert_eq!(first["items"][0]["trashed_at"], "2026-01-02T04:00:00+00:00");
    assert_eq!(first["items"][0]["remaining_days"], 0);
    assert_eq!(first["items"][1]["id"], "b");
    assert!(first["items"][1]["size"].is_null());
    let last = server.tool(
        "list",
        json!({"cursor":first["next_cursor"],"page_size":7}),
        false,
    );
    assert!(last["next_cursor"].is_null());
    next.assert();
    let result = server.tool("restore", json!({"ids":["b","a"]}), false);
    assert_eq!(result, json!({"accepted":true,"ids":["b","a"]}));
    restore.assert();
}

#[test]
fn restore_submits_one_full_batch_and_reports_partial_failure() {
    let mock = MockServer::start();
    let ids: Vec<_> = (0..100).map(|i| format!("id-{i}")).collect();
    let restore = mock.mock(|when, then| {
        when.method(POST)
            .path("/recyclebin/batchRestore")
            .json_body(json!({"fileIds":ids}));
        then.json_body(
            json!({"success":true,"data":{"items":[{"success":true},{"success":false}]}}),
        );
    });
    let mut server = Server::start(&mock, None);
    assert_eq!(
        server.tool("restore", json!({"ids":ids}), true)["kind"],
        "api"
    );
    restore.assert();
}

#[test]
fn purge_verifies_entire_selection_and_detects_partial_failure() {
    let mock = MockServer::start();
    page(
        &mock,
        None,
        json!([{"fileId":"a","type":"file","name":"file"}]),
        Some("x"),
    );
    page(&mock, Some("x"), json!([]), Some("y"));
    page(
        &mock,
        Some("y"),
        json!([{"fileId":"b","type":"folder","name":"dir"}]),
        None,
    );
    let purge = mock.mock(|when, then| {
        when.method(POST)
            .path("/file/batchDelete")
            .json_body(json!({"fileIds":["b","a"]}));
        then.json_body(json!({"success":true}));
    });
    let partial = mock.mock(|when, then| {
        when.path("/file/batchDelete");
        then.json_body(json!({"success":true,"data":{"items":[{"success":false}]}}));
    });
    let mut server = Server::start(&mock, Some("true"));
    assert_eq!(
        server.tool("purge", json!({"ids":["a","gone"],"confirm":true}), true)["kind"],
        "not_found"
    );
    partial.assert_calls(0);
    purge.assert_calls(0);
    assert_eq!(
        server.tool("purge", json!({"ids":["b","a"],"confirm":true}), false)["accepted"],
        true
    );
    purge.assert();
    assert_eq!(
        server.tool("purge", json!({"ids":["a"],"confirm":true}), true)["kind"],
        "api"
    );
    partial.assert();
}

#[test]
fn cursor_cycles_or_malformed_pages_prevent_deletion() {
    let mock = MockServer::start();
    let mut server = Server::start(&mock, Some("true"));
    for malformed in [false, true] {
        mock.reset();
        page(&mock, None, json!([]), Some("x"));
        page(&mock, Some("x"), json!([]), Some("y"));
        page(
            &mock,
            Some("y"),
            if malformed { json!(null) } else { json!([]) },
            Some("x"),
        );
        let delete = mock.mock(|when, then| {
            when.path("/file/batchDelete");
            then.status(500);
        });
        assert_eq!(
            server.tool("purge", json!({"ids":["a"],"confirm":true}), true)["kind"],
            "api"
        );
        delete.assert_calls(0);
    }
}
