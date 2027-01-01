#![cfg(windows)]

mod harness;

use harness::mcp::{McpServer, result_text};
use serde_json::{Value, json};
use std::path::Path;

fn assert_tool_error(response: &Value, expected_text: &str) {
    assert!(response.get("error").is_none(), "{response}");
    assert_eq!(response["result"]["isError"], json!(true), "{response}");
    let text = result_text(response);
    assert!(text.contains(expected_text), "{text}");
}

#[test]
fn sequence_reports_a_failed_readback_separately_from_delivery() {
    let mut server = McpServer::spawn("");
    server.initialize();
    let window = "pid:4294967295 KVS-Missing-Window";
    let response = server.call_tool(2, "Sequence", json!({"steps":[
        {"tool":"Pause","ms":0,"verify":{"window":window,"find":"Model","role":"treeitem","count":0,"timeout":0.3}},
        {"tool":"Pause","ms":0}
    ]}));
    assert_tool_error(&response, "steps 2-2 were not run");
    let data = &response["result"]["structuredContent"];
    assert_eq!(data["disposition"], "not_delivered");
    let check = &data["verifications"][0];
    assert_eq!(check["step"], 1);
    assert_eq!(check["passed"], false);
    assert_eq!(check["expected_count"], 0);
    assert!(check["last_complete_count"].is_null());
    assert_eq!(check["window"], window);
    assert!(
        check["detail"]
            .as_str()
            .unwrap()
            .contains("Window not found")
    );
}

#[test]
fn mcp_contract_reports_failures_and_rejects_invalid_requests() {
    let mut server = McpServer::spawn("App,Click");

    let initialize = server.initialize();
    assert!(initialize.get("error").is_none(), "{initialize}");
    assert_eq!(
        initialize["result"]["serverInfo"]["name"], "desktop-operation",
        "{initialize}"
    );

    let tools = server.request(2, "tools/list", json!({}));
    let listed = tools["result"]["tools"].as_array().expect("tools array");
    assert!(
        listed.iter().any(|tool| tool["name"] == "Snapshot"),
        "{tools}"
    );

    // Input is something a call has to ask for.
    let headed: Vec<&str> = listed
        .iter()
        .filter(|tool| tool["inputSchema"]["properties"]["headed"].is_object())
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    for name in ["Click", "Type", "Scroll", "Move", "Shortcut", "Sequence"] {
        assert!(headed.contains(&name), "{name} not in {headed:?}");
    }
    assert!(!headed.contains(&"Snapshot"), "{headed:?}");
    let shortcut = server.call_tool(30, "Shortcut", json!({"shortcut": "f24"}));
    assert_tool_error(&shortcut, "headed=true");
    // A sequence stops at the step that needs input it was not given.
    let sequence = server.call_tool(
        31,
        "Sequence",
        json!({"steps": [{"tool": "Pause", "ms": 1}, {"tool": "Shortcut", "shortcut": "f24"}]}),
    );
    assert_tool_error(&sequence, "2. Shortcut failed");
    let paused = server.call_tool(
        32,
        "Sequence",
        json!({"steps": [{"tool": "Pause", "ms": 1}]}),
    );
    assert!(
        paused["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("1. Pause (") && text.contains("Paused 1 ms.")),
        "{paused}"
    );

    let click = server.call_tool(3, "Click", json!({"loc": [10, 20]}));
    assert_tool_error(&click, "disabled");

    let missing = Path::new(env!("CARGO_MANIFEST_DIR")).join("__woc_mcp_missing_file__.txt");
    let read = server.call_tool(
        4,
        "FileSystem",
        json!({"mode": "read", "path": missing.to_string_lossy()}),
    );
    assert_tool_error(&read, "Error: File not found");
    let readable = Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml");
    let read = server.call_tool(
        8,
        "FileSystem",
        json!({"mode": "read", "path": readable.to_string_lossy()}),
    );
    assert_eq!(read["result"]["isError"], json!(false), "{read}");

    let timeout = server.call_tool(5, "Snapshot", json!({"timeout_ms": 1}));
    assert_tool_error(&timeout, "timeout_ms");

    let dom_without_tree = server.call_tool(
        6,
        "Snapshot",
        json!({"use_dom": true, "use_ui_tree": false}),
    );
    assert_tool_error(&dom_without_tree, "requires use_ui_tree");

    let screenshot = server.call_tool(
        7,
        "Screenshot",
        json!({"window": "not opened", "display": [0]}),
    );
    assert_tool_error(&screenshot, "cannot be combined");

    let missing_mode = server.call_tool(8, "FileSystem", json!({"path": "unused"}));
    assert_tool_error(&missing_mode, "missing field `mode`");
}

#[test]
fn type_and_scroll_advertise_and_validate_named_targets() {
    let mut server = McpServer::spawn("");
    server.initialize();
    let tools = server.request(2, "tools/list", json!({}));
    let listed = tools["result"]["tools"].as_array().expect("tools array");

    let mut request_id = 3;
    for name in ["Type", "Scroll"] {
        let tool = listed.iter().find(|tool| tool["name"] == name).unwrap();
        for field in ["find", "role", "window", "loc", "label", "headed"] {
            assert!(
                tool["inputSchema"]["properties"][field].is_object(),
                "{tool}"
            );
        }

        for (mut arguments, expected_text) in [
            (json!({"window": "Editor"}), "pass find/role or loc with it"),
            (
                json!({"find": "Editor", "loc": [1, 2]}),
                "Pass loc/label or find/role",
            ),
            (
                json!({"role": "edit", "label": 1, "headed": true}),
                "Pass loc/label or find/role",
            ),
            (json!({"find": "  "}), "find is empty"),
            (json!({"role": "  "}), "role is empty"),
        ] {
            if name == "Type" {
                arguments["text"] = json!("text");
            }
            let response = server.call_tool(request_id, name, arguments);
            assert_tool_error(&response, expected_text);
            assert_eq!(
                response["result"]["structuredContent"]["disposition"],
                json!("not_delivered"),
                "{response}"
            );
            request_id += 1;
        }
    }
}

#[test]
fn an_app_call_that_did_nothing_is_an_error() {
    let mut server = McpServer::spawn("");
    server.initialize();
    let switch = server.call_tool(2, "App", json!({"mode": "switch", "name": "any"}));
    assert_tool_error(&switch, "headed=true");
    let unknown = "NoSuchWindowAnywhereOnThisDesktop";
    let resize = server.call_tool(
        3,
        "App",
        json!({"mode": "resize", "name": unknown, "window_size": [400, 300]}),
    );
    assert_tool_error(&resize, "not found");
}

#[test]
fn context_menu_and_caret_targets_reach_the_mcp_handlers() {
    let mut server = McpServer::spawn("");
    server.initialize();

    let context_menu = server.call_tool(2, "InvokeElement", json!({"action": "context_menu"}));
    assert_tool_error(&context_menu, "Provide element_id");

    let caret = server.call_tool(3, "CaretInfo", json!({"window": "Editor", "element_id": 1}));
    assert_tool_error(&caret, "Provide either window or element_id");
}

/// An action tool says whether what it sent reached the application, in its
/// text and as data, so that the caller knows whether repeating it is safe.
#[test]
fn an_action_says_whether_it_reached_the_application() {
    let mut server = McpServer::spawn("");
    server.initialize();
    let not_sent = |response: &Value| {
        let data = &response["result"]["structuredContent"];
        assert_eq!(data["disposition"], json!("not_delivered"), "{response}");
        assert_eq!(data["retry_safe"], json!(true), "{response}");
        let text = result_text(response);
        // The report is in the data too, for clients that show only the data.
        assert!(
            text.ends_with(data["message"].as_str().unwrap_or("<none>")),
            "{response}"
        );
        assert!(
            text.starts_with("disposition: not_delivered (retry: safe)\n"),
            "{text}"
        );
    };
    // Refused before anything went out.
    let shortcut = server.call_tool(2, "Shortcut", json!({"shortcut": "f24"}));
    assert_tool_error(&shortcut, "headed=true");
    not_sent(&shortcut);
    let resize = server.call_tool(
        3,
        "App",
        json!({"mode": "resize", "name": "NoSuchWindowAnywhereOnThisDesktop"}),
    );
    not_sent(&resize);
    let click = server.call_tool(4, "Click", json!({"loc": [10, 20], "clicks": 9}));
    not_sent(&click);
    let invoke = server.call_tool(5, "InvokeElement", json!({}));
    assert_tool_error(&invoke, "element_id");
    assert_eq!(
        invoke["result"]["structuredContent"]["disposition"],
        json!("not_delivered"),
        "{invoke}"
    );
}
