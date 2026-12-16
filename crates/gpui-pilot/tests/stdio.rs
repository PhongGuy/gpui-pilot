//! The server over stdio without an app: the tool list and every failure that needs no host.

mod common;

use common::{Pilot, text};
use serde_json::json;

#[tokio::test]
async fn lists_the_eighteen_tools_with_read_only_hints() {
    let pilot = Pilot::start(None).await;
    assert_eq!(
        pilot.tools().await,
        [
            "click",
            "clipboard",
            "close",
            "compose",
            "dialog",
            "drag",
            "drop",
            "frames",
            "hover",
            "key",
            "launch",
            "pick_file",
            "resize",
            "screenshot",
            "scroll",
            "tree",
            "type",
            "wait"
        ]
    );
    let tools = pilot.client.list_all_tools().await.unwrap();
    for tool in tools
        .iter()
        .filter(|t| t.name == "screenshot" || t.name == "tree" || t.name == "wait")
    {
        let hint = tool.annotations.as_ref().and_then(|a| a.read_only_hint);
        assert_eq!(hint, Some(true), "{}", tool.name);
    }
    // Settle waits out an app's background work, so agents timing an action during it are
    // pointed at `settle_ms: 0` and `wait` (#21).
    let wait = tools.iter().find(|t| t.name == "wait").unwrap();
    let wait_text = wait.description.as_deref().unwrap_or_default();
    assert!(wait_text.contains("`settle_ms: 0`"), "{wait_text}");
    let click = tools.iter().find(|t| t.name == "click").unwrap();
    let settle = &click.input_schema["properties"]["settle_ms"]["description"];
    assert!(
        settle
            .as_str()
            .unwrap_or_default()
            .contains("background work"),
        "{settle}"
    );
}

#[tokio::test]
async fn failures_are_tool_results_with_a_code_and_a_one_line_summary() {
    let pilot = Pilot::start(None).await;
    let result = pilot
        .try_call("click", json!({"target": {"id": ["count"]}}))
        .await
        .unwrap();
    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        result.structured_content.as_ref().unwrap()["code"],
        json!("NotRunning")
    );
    assert!(text(&result).starts_with("NotRunning: ") && !text(&result).contains('\n'));
    assert_eq!(
        pilot.err("launch", json!({"mode": "headless"})).await["code"],
        json!("InvalidConfig")
    );
    let unsupported = pilot
        .err("launch", json!({"mode": "headless", "network": "pasta"}))
        .await;
    assert_eq!(
        (
            &unsupported["code"],
            &unsupported["mode"],
            &unsupported["tool"]
        ),
        (&json!("Unsupported"), &json!("headless"), &json!("launch"))
    );
    assert_eq!(
        pilot.err("close", json!({})).await["code"],
        json!("NotRunning")
    );
    assert_eq!(
        pilot.err("frames", json!({"action": "stop"})).await["code"],
        json!("NotRunning")
    );
}

#[tokio::test]
async fn malformed_parameters_are_unstructured_error_results() {
    let pilot = Pilot::start(None).await;
    for (tool, args) in [
        ("click", json!({})),
        ("click", json!({"target": {"id": ["a"], "x": 1, "y": 2}})),
        ("launch", json!({"mode": "remote"})),
    ] {
        let result = pilot.try_call(tool, args.clone()).await.unwrap();
        assert_eq!(result.is_error, Some(true), "{tool} {args}");
        assert_eq!(result.structured_content, None, "{tool} {args}");
        assert!(!text(&result).is_empty());
    }
    let shaped = pilot
        .try_call("click", json!({"target": {"point": [1, 2]}}))
        .await
        .unwrap();
    assert_eq!(shaped.is_error, Some(true));
    let message = text(&shaped);
    assert!(
        message.contains(r#"{"x": number, "y": number}"#)
            && message.contains("id_suffix")
            && !message.contains("untagged"),
        "{message}"
    );
    assert!(pilot.try_call("no_such_tool", json!({})).await.is_err());
}

#[tokio::test]
async fn pick_file_refuses_its_own_argument_rules_as_structured_invalid_argument() {
    // With no app running, a request that reached the driver would answer NotRunning.
    let pilot = Pilot::start(None).await;
    for args in [
        json!({}),
        json!({"paths": []}),
        json!({"paths": ["a"], "cancel": true}),
        json!({"fail": "x", "paths": ["a"]}),
    ] {
        let error = pilot.err("pick_file", args.clone()).await;
        assert_eq!(error["code"], json!("InvalidArgument"), "{args}");
        assert_eq!(error.get("field"), None, "{args}");
        assert!(
            error["message"].as_str().unwrap().contains("exactly one"),
            "{args}: {error}"
        );
    }
    let empty = pilot.err("pick_file", json!({"fail": ""})).await;
    assert_eq!(empty["code"], json!("InvalidArgument"));
    assert_eq!(empty["field"], json!("fail"));
    let result = pilot.try_call("pick_file", json!({})).await.unwrap();
    assert!(text(&result).contains("exactly one"), "{}", text(&result));
}

#[tokio::test]
async fn launch_refuses_bad_settle_and_env_before_reading_the_config() {
    let pilot = Pilot::start(None).await;
    let slow = pilot
        .err("launch", json!({"mode": "headless", "settle_ms": 60_000}))
        .await;
    assert_eq!(slow["code"], json!("InvalidArgument"));
    let home = pilot
        .err("launch", json!({"mode": "headless", "env": {"HOME": "/x"}}))
        .await;
    assert_eq!(home["code"], json!("InvalidArgument"));
}

#[tokio::test]
async fn click_refuses_a_count_outside_one_to_three_before_the_backend() {
    // With no app running, a request that reached the driver would answer NotRunning.
    let pilot = Pilot::start(None).await;
    for count in [0_u64, 4, 4_294_967_295] {
        let error = pilot
            .err("click", json!({"target": {"x": 1, "y": 2}, "count": count}))
            .await;
        assert_eq!(error["code"], json!("InvalidArgument"), "{count}");
        assert_eq!(error["field"], json!("count"), "{count}");
    }
    for args in [
        json!({"target": {"x": 1, "y": 2}}),
        json!({"target": {"x": 1, "y": 2}, "count": 1}),
        json!({"target": {"x": 1, "y": 2}, "count": 3}),
    ] {
        assert_eq!(
            pilot.err("click", args.clone()).await["code"],
            json!("NotRunning"),
            "{args}"
        );
    }
}

#[test]
fn an_unknown_command_exits_with_usage() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_gpui-pilot"))
        .arg("bogus")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("usage"));
}

#[test]
fn version_prints_the_package_version() {
    for flag in ["--version", "-V"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_gpui-pilot"))
            .arg(flag)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0), "{flag}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            format!("gpui-pilot {}\n", env!("CARGO_PKG_VERSION")),
            "{flag}"
        );
    }
}
