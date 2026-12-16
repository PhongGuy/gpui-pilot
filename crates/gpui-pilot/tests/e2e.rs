//! The whole headless vocabulary against pilot-demo, through rmcp's client over stdio.

mod common;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;

use common::{Pilot, alive, kill, pilot_demo, png, server_command};
use gpui_pilot_protocol::PROTOCOL_VERSION;
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};

fn config() -> String {
    format!("[headless]\nbinary = \"{}\"\n", pilot_demo().display())
}

fn launch_args() -> Value {
    json!({"mode": "headless", "width": 640, "height": 400, "build": false})
}

fn id(name: &str) -> Value {
    json!({"id": [name]})
}

fn ends_with(path: &Value, name: &str) -> bool {
    path.as_array().and_then(|p| p.last()) == Some(&json!(name))
}

#[tokio::test(flavor = "multi_thread")]
async fn drives_the_demo_through_the_whole_vocabulary() {
    let pilot = Pilot::start(Some(&config())).await;
    let launched = pilot.ok("launch", launch_args()).await;
    assert_eq!(launched["mode"], json!("headless"));
    assert_eq!(launched["network"], json!("host"));
    assert_eq!(
        launched["window"],
        json!({"w": 640.0, "h": 400.0, "scale": 1.0})
    );
    let data_dir = PathBuf::from(launched["data_dir"].as_str().unwrap());
    assert!(
        data_dir.is_dir() && data_dir.starts_with(pilot.temp.path()),
        "{}",
        data_dir.display()
    );

    let before = png(&pilot.result("screenshot", json!({})).await);
    assert!(before.starts_with(b"\x89PNG"));
    let unsaved = data_dir.parent().unwrap().join("shot-1.png");
    let mode = std::fs::metadata(&unsaved).unwrap().permissions().mode();
    assert_eq!(
        mode & 0o777,
        0o600,
        "screenshots in the launch directory are private"
    );
    let clicked = pilot.ok("click", json!({"target": id("count")})).await;
    assert!(ends_with(&clicked["clicked"]["path"], "count"), "{clicked}");
    assert_eq!(clicked["settled"], json!(true));
    let shot = pilot
        .result("screenshot", json!({"save_to": "after.png"}))
        .await;
    let after = png(&shot);
    assert_ne!(before, after, "the click changed the counter text");
    let saved = pilot.root().join("after.png");
    assert_eq!(shot.structured_content.unwrap()["saved_to"], json!(saved));
    assert_eq!(std::fs::read(&saved).unwrap(), after);
    // Hover and press styling alone change the first shot; a second click under the same
    // hover state changes only the `clicks: N` label.
    pilot.ok("click", json!({"target": id("count")})).await;
    let again = png(&pilot.result("screenshot", json!({})).await);
    assert_ne!(after, again, "the second click changed the counter text");
    let crop = pilot.ok("screenshot", json!({"target": id("count")})).await;
    assert!(crop["w"].as_u64().unwrap() < 640, "{crop}");

    let tree = pilot.ok("tree", json!({"wait_for": id("paste")})).await;
    let quiet = pilot.result("tree", json!({"settle_ms": 2000})).await;
    let value = quiet
        .structured_content
        .clone()
        .expect("structured content");
    assert_eq!(value["settled"], json!(true), "{value}");
    assert!(
        value["settle_elapsed_ms"].as_u64().unwrap() <= 2000,
        "{value}"
    );
    let line = common::text(&quiet);
    assert!(
        line.lines().next().unwrap().contains("; settled in "),
        "{line}"
    );
    for name in ["count", "name", "open", "save", "paste"] {
        assert!(
            tree["nodes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| ends_with(&n["path"], name)),
            "{name}"
        );
    }
    let typed = pilot
        .ok("type", json!({"text": "abc", "target": id("name")}))
        .await;
    assert_eq!(typed, json!({"settled": true}));
    assert_eq!(
        pilot.ok("key", json!({"keys": "backspace"})).await,
        json!({"settled": true})
    );
    let scrolled = pilot
        .ok("scroll", json!({"target": id("name"), "dy": 40}))
        .await;
    assert_eq!(scrolled, json!({"settled": true}));

    // A cancel with no dialog open is queued and taken by the next one; a pending one is
    // answered at once.
    let queued = pilot.ok("pick_file", json!({"cancel": true})).await;
    assert_eq!(queued["answered"], json!("queued"));
    pilot.ok("click", json!({"target": id("open")})).await;
    pilot.ok("click", json!({"target": id("save")})).await;
    let answered = pilot.ok("pick_file", json!({"paths": ["out.txt"]})).await;
    assert_eq!(answered["answered"], json!("save"));
    assert_eq!(answered["prompt"]["kind"], json!("save"));
    assert_eq!(answered["prompt"]["suggested_name"], json!("demo.txt"));

    assert_eq!(
        pilot.ok("clipboard", json!({"set": "pasted"})).await["text"],
        json!("pasted")
    );
    assert_eq!(
        pilot.ok("clipboard", json!({})).await["text"],
        json!("pasted")
    );

    let closed = pilot.ok("close", json!({})).await;
    assert_eq!(closed["exit_code"], json!(0));
    assert!(closed["log_tail"].is_string());
    assert!(!data_dir.exists(), "close removes the launch directory");
    pilot.assert_bus_untouched();
}

#[tokio::test(flavor = "multi_thread")]
async fn host_errors_replacement_and_a_crash_map_to_codes() {
    let pilot = Pilot::start(Some(&config())).await;
    let first = pilot.ok("launch", launch_args()).await["pid"]
        .as_u64()
        .unwrap();
    assert_eq!(
        pilot.err("launch", launch_args()).await["code"],
        json!("AlreadyRunning")
    );
    let missing = pilot
        .err(
            "click",
            json!({"target": id("cont"), "timeout_ms": 100, "settle_ms": 100}),
        )
        .await;
    assert_eq!(missing["code"], json!("ElementNotFound"));
    assert!(
        missing["nearest"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| ends_with(p, "count")),
        "{missing}"
    );
    assert_eq!(
        pilot.err("key", json!({"keys": "ctrl-a-b"})).await["code"],
        json!("InvalidKeystroke")
    );
    let waited = pilot
        .err("tree", json!({"wait_for": id("nope"), "timeout_ms": 100}))
        .await;
    assert_eq!(waited["code"], json!("Timeout"));

    let mut replace = launch_args();
    replace["replace"] = json!(true);
    let second = pilot.ok("launch", replace).await["pid"].as_u64().unwrap();
    assert_ne!(first, second);
    assert!(!alive(first), "replace stops the first host");

    kill(second);
    let crashed = pilot.err("click", json!({"target": id("count")})).await;
    assert_eq!(crashed["code"], json!("AppCrashed"));
    assert!(crashed["log_tail"].is_string());
    assert_eq!(
        pilot.err("click", json!({"target": id("count")})).await["code"],
        json!("NotRunning")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_headless_launch_reports_its_pid_as_the_host_pid() {
    let pilot = Pilot::start(Some(&config())).await;
    let launched = pilot.ok("launch", launch_args()).await;
    let pid = launched["pid"].as_u64().unwrap();
    assert_eq!(launched["host_pid"], json!(pid), "{launched}");
    assert!(alive(pid));
    pilot.ok("close", json!({})).await;
}

#[tokio::test]
async fn build_and_start_failures_carry_the_log_tail() {
    let config = "[headless]\nbuild = [\"sh\", \"-c\", \"echo compiling; echo 'error[E0425]' >&2; exit 101\"]\nbinary = \"/usr/bin/true\"\n";
    let pilot = Pilot::start(Some(config)).await;
    let build = pilot.err("launch", json!({"mode": "headless"})).await;
    assert_eq!(build["code"], json!("BuildFailed"));
    assert_eq!(build["log_tail"], json!("compiling\nerror[E0425]"));
    let start = pilot
        .err("launch", json!({"mode": "headless", "build": false}))
        .await;
    assert_eq!(start["code"], json!("LaunchFailed"));
    assert!(
        start["message"]
            .as_str()
            .unwrap()
            .contains("exited before connecting"),
        "{start}"
    );
    let release = Pilot::start(Some("[headless]\nbinary = \"target/release/app\"\n")).await;
    assert_eq!(
        release.err("launch", json!({"mode": "headless"})).await["code"],
        json!("InvalidConfig")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_server_takes_the_host_with_it() {
    let pilot = Pilot::start(Some(&config())).await;
    let host = pilot.ok("launch", launch_args()).await["pid"]
        .as_u64()
        .unwrap();
    assert!(alive(host), "the host runs before the server is killed");
    kill(u64::from(pilot.server_pid));
    let deadline = Instant::now() + Duration::from_secs(10);
    while alive(host) {
        assert!(Instant::now() < deadline, "the host outlived the server");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_the_server_stdin_ends_the_server_and_the_host() {
    let root = tempfile::TempDir::new().unwrap();
    let temp = tempfile::TempDir::new().unwrap();
    std::fs::write(root.path().join("gpui-pilot.toml"), config()).unwrap();
    let mut server = server_command(root.path(), temp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let io = (server.stdout.take().unwrap(), server.stdin.take().unwrap());
    let client = ().serve(io).await.unwrap();
    let Value::Object(args) = launch_args() else {
        unreachable!("launch arguments are an object")
    };
    let launched = client
        .call_tool(CallToolRequestParams::new("launch").with_arguments(args))
        .await
        .unwrap();
    let host = launched.structured_content.unwrap()["pid"]
        .as_u64()
        .unwrap();
    assert!(alive(host));
    // Cancelling drops the client's transport, which closes the server's stdin.
    client.cancel().await.unwrap();
    let status = tokio::time::timeout(Duration::from_secs(10), server.wait())
        .await
        .expect("the server exits once its stdin closes")
        .unwrap();
    assert!(status.success(), "{status}");
    assert!(!alive(host), "the host went with the server");
}

#[tokio::test(flavor = "multi_thread")]
async fn waits_hovers_and_reports_hits_end_to_end() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    launch["args"] = json!(["--boot"]);
    launch["env"] = json!({"PILOT_DEMO_GREETING": "hi"});
    let launched = pilot.ok("launch", launch).await;
    assert_eq!(launched["settled"], json!(true));
    let tree = pilot.ok("tree", json!({"settle_ms": 0})).await;
    assert_eq!(
        (tree["settled"].clone(), tree["settle_elapsed_ms"].clone()),
        (json!(false), json!(0)),
        "{tree}"
    );
    let nodes = tree["nodes"].as_array().unwrap();
    assert!(
        nodes.iter().any(|n| ends_with(&n["path"], "booted")),
        "launch waited for the boot timer"
    );
    assert!(
        nodes.iter().any(|n| n["name"] == json!("hi")),
        "the launch env reached the app"
    );

    let covered = pilot
        .err("click", json!({"target": id("covered"), "timeout_ms": 200}))
        .await;
    assert_eq!(covered["code"], json!("Occluded"));
    assert!(ends_with(&covered["hit"]["path"], "cover"), "{covered}");

    pilot.ok("click", json!({"target": id("slow")})).await;
    let waited = pilot.ok("wait", json!({"target": id("slow-done")})).await;
    assert!(ends_with(&waited["node"]["path"], "slow-done"), "{waited}");
    let clicked = pilot.ok("click", json!({"target": id("slow-done")})).await;
    assert!(ends_with(&clicked["hit"]["path"], "slow-done"), "{clicked}");

    let hovered = pilot.ok("hover", json!({"target": id("count")})).await;
    assert!(ends_with(&hovered["hovered"]["path"], "count"), "{hovered}");
    let slept = pilot.ok("wait", json!({"ms": 50})).await;
    assert!(slept["waited_ms"].as_u64().unwrap() >= 50, "{slept}");
    assert_eq!(
        pilot.err("wait", json!({"ms": 60_000})).await["code"],
        json!("InvalidArgument")
    );
    let gone = pilot
        .err(
            "wait",
            json!({"target": id("count"), "gone": true, "timeout_ms": 100}),
        )
        .await;
    assert_eq!(gone["code"], json!("Timeout"));
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    pilot.assert_bus_untouched();
}

/// The node whose path ends with `name` in a `tree` result.
fn node_named(tree: &Value, name: &str) -> Value {
    tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| ends_with(&n["path"], name))
        .unwrap_or_else(|| panic!("no `{name}` in the tree"))
        .clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_multi_megabyte_value_comes_back_bounded_and_sliceable() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    launch["args"] = json!(["--big-value", "3000000"]);
    pilot.ok("launch", launch).await;
    // The demo's big value is the digit `i % 10` at char `i`, so a slice reads its position.
    let tree = pilot.ok("tree", json!({})).await;
    let big = node_named(&tree, "big");
    assert_eq!(big["value_chars"], json!(3_000_000), "{big}");
    assert_eq!(big["value_cut"], json!(true));
    let shown = big["value"].as_str().unwrap();
    assert_eq!(shown.chars().count(), 801);
    assert!(shown.starts_with("0123456789") && shown.ends_with("0123456789"));

    let clicked = pilot.ok("click", json!({"target": id("big")})).await;
    assert_eq!(clicked["clicked"]["value_cut"], json!(true), "{clicked}");
    assert!(clicked["clicked"]["value"].as_str().unwrap().len() < 1000);

    let slice = json!({"within": id("big"), "value_slice": {"offset": 1_000_003, "length": 12}});
    let sliced = node_named(&pilot.ok("tree", slice).await, "big");
    assert_eq!(sliced["value"], json!("345678901234"), "{sliced}");
    assert_eq!(sliced["value_offset"], json!(1_000_003));
    let alone = json!({"value_slice": {"offset": 0, "length": 1}});
    assert_eq!(
        pilot.err("tree", alone).await["code"],
        json!("InvalidArgument")
    );

    pilot
        .ok("type", json!({"text": "short", "target": id("name")}))
        .await;
    let name = node_named(&pilot.ok("tree", json!({})).await, "name");
    assert_eq!(name["value"], json!("short"));
    assert!(name.get("value_chars").is_none() && name.get("value_cut").is_none());
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}

/// A textarea one byte over gpui-base's 1 MiB accessibility limit has no value: typing into it
/// reads as masked, and `value_slice` has nothing to cut, so the node comes back unchanged.
#[tokio::test(flavor = "multi_thread")]
async fn a_textarea_over_the_kit_limit_types_masked_and_has_no_value_to_slice() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    launch["args"] = json!(["--notes-bytes", (1024 * 1024 + 1).to_string()]);
    pilot.ok("launch", launch).await;
    let typed = pilot
        .ok("type", json!({"text": "z", "target": id("notes")}))
        .await;
    assert_eq!(typed["masked"], json!(true), "{typed}");

    // The text node is the kit's editor inside the `notes` frame, the one carrying a role.
    let in_notes = |tree: &Value| {
        tree["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| {
                n["path"].as_array().unwrap().contains(&json!("notes")) && n.get("role").is_some()
            })
            .unwrap_or_else(|| panic!("no text node under `notes`: {tree}"))
            .clone()
    };
    let text = in_notes(&pilot.ok("tree", json!({})).await);
    assert!(text.get("value").is_none(), "{text}");
    let slice = json!({"within": {"id": text["path"]}, "value_slice": {"offset": 0, "length": 12}});
    let sliced = in_notes(&pilot.ok("tree", slice).await);
    assert_eq!(sliced, text);
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}

/// A line break in headless text is an Enter press: a single-line input counts it, and the
/// focus it moves takes the text after it.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_break_in_headless_text_presses_enter() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    launch["args"] = json!(["--enter-form"]);
    pilot.ok("launch", launch).await;
    pilot
        .ok("type", json!({"text": "abc\n", "target": id("line")}))
        .await;
    let tree = pilot.ok("tree", json!({})).await;
    assert_eq!(node_named(&tree, "enter-probe")["name"], json!("enters=1"));
    assert_eq!(node_named(&tree, "line")["value"], json!("abc"));
    pilot
        .ok("type", json!({"text": "d\ne", "target": id("line")}))
        .await;
    let tree = pilot.ok("tree", json!({})).await;
    assert_eq!(node_named(&tree, "enter-probe")["name"], json!("enters=2"));
    assert_eq!(node_named(&tree, "line")["value"], json!("abcd"));
    assert_eq!(node_named(&tree, "next")["value"], json!("e"), "{tree}");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}

/// Enter carries no text, as a Linux keyboard sends it: a textarea that submits on Enter
/// submits without a newline.
#[tokio::test(flavor = "multi_thread")]
async fn enter_submits_a_textarea_without_a_newline() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    launch["args"] = json!(["--enter-form"]);
    pilot.ok("launch", launch).await;
    pilot
        .ok("type", json!({"text": "ab", "target": id("chat")}))
        .await;
    pilot.ok("key", json!({"keys": "enter"})).await;
    let tree = pilot.ok("tree", json!({})).await;
    assert_eq!(
        node_named(&tree, "submit-probe")["name"],
        json!("submits=1")
    );
    assert_eq!(chat_value(&tree), json!("ab"), "{tree}");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}

/// Tab carries no text either, so Tab over a selection in a single-line input keeps it.
#[tokio::test(flavor = "multi_thread")]
async fn tab_keeps_a_selection_in_a_single_line_input() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    launch["args"] = json!(["--enter-form"]);
    pilot.ok("launch", launch).await;
    pilot
        .ok("type", json!({"text": "cd", "target": id("line")}))
        .await;
    pilot.ok("key", json!({"keys": "ctrl-a tab"})).await;
    let tree = pilot.ok("tree", json!({})).await;
    assert_eq!(node_named(&tree, "line")["value"], json!("cd"), "{tree}");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}

/// The value of the `chat` textarea's text node in the `--enter-form` layout.
fn chat_value(tree: &Value) -> Value {
    tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| n["path"].as_array().unwrap().contains(&json!("chat")) && n.get("role").is_some())
        .unwrap_or_else(|| panic!("no text node under `chat`: {tree}"))["value"]
        .clone()
}

/// Shift-Enter in a submit-on-Enter textarea is the kit's line break: one newline, no submit.
#[tokio::test(flavor = "multi_thread")]
async fn shift_enter_breaks_a_line_in_a_submit_on_enter_textarea() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    launch["args"] = json!(["--enter-form"]);
    pilot.ok("launch", launch).await;
    pilot
        .ok("type", json!({"text": "ab", "target": id("chat")}))
        .await;
    pilot.ok("key", json!({"keys": "shift-enter c"})).await;
    let tree = pilot.ok("tree", json!({})).await;
    assert_eq!(
        node_named(&tree, "submit-probe")["name"],
        json!("submits=0")
    );
    assert_eq!(chat_value(&tree), json!("ab\nc"), "{tree}");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}

/// Ctrl-Enter is the kit's submit gesture: it submits once and types nothing.
#[tokio::test(flavor = "multi_thread")]
async fn ctrl_enter_submits_a_textarea_once_without_text() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    launch["args"] = json!(["--enter-form"]);
    pilot.ok("launch", launch).await;
    pilot
        .ok("type", json!({"text": "ab", "target": id("chat")}))
        .await;
    pilot.ok("key", json!({"keys": "ctrl-enter"})).await;
    let tree = pilot.ok("tree", json!({})).await;
    assert_eq!(
        node_named(&tree, "submit-probe")["name"],
        json!("submits=1")
    );
    assert_eq!(chat_value(&tree), json!("ab"), "{tree}");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}

/// Shift-Tab over a selection moves focus back one field and leaves the selected text alone.
#[tokio::test(flavor = "multi_thread")]
async fn shift_tab_moves_focus_back_and_keeps_a_selection() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    launch["args"] = json!(["--enter-form"]);
    pilot.ok("launch", launch).await;
    pilot
        .ok("type", json!({"text": "cd", "target": id("line")}))
        .await;
    pilot
        .ok("type", json!({"text": "ef", "target": id("next")}))
        .await;
    pilot.ok("key", json!({"keys": "ctrl-a shift-tab x"})).await;
    let tree = pilot.ok("tree", json!({})).await;
    assert_eq!(node_named(&tree, "next")["value"], json!("ef"), "{tree}");
    assert_eq!(node_named(&tree, "line")["value"], json!("cdx"), "{tree}");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}

/// LF and CRLF both reach a textarea as one line break.
#[tokio::test(flavor = "multi_thread")]
async fn headless_line_breaks_reach_a_textarea_as_newlines() {
    let notes = |tree: &Value| {
        tree["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|n| {
                n["path"].as_array().unwrap().contains(&json!("notes")) && n.get("role").is_some()
            })
            .unwrap_or_else(|| panic!("no text node under `notes`: {tree}"))["value"]
            .clone()
    };
    for text in ["a\nb", "a\r\nb"] {
        let pilot = Pilot::start(Some(&config())).await;
        let mut launch = launch_args();
        launch["args"] = json!(["--notes-bytes", "0"]);
        pilot.ok("launch", launch).await;
        pilot
            .ok("type", json!({"text": text, "target": id("notes")}))
            .await;
        let tree = pilot.ok("tree", json!({})).await;
        assert_eq!(notes(&tree), json!("a\nb"), "{text:?}");
        assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn select_rows_are_clicked_by_an_id_suffix() {
    let pilot = Pilot::start(Some(&config())).await;
    pilot.ok("launch", launch_args()).await;
    pilot.ok("click", json!({"target": id("env")})).await;
    let missed = pilot
        .err("click", json!({"target": id("prod"), "timeout_ms": 0}))
        .await;
    assert_eq!(missed["code"], json!("ElementNotFound"));
    assert!(
        missed["message"].as_str().unwrap().contains("id_suffix"),
        "{missed}"
    );
    let clicked = pilot
        .ok("click", json!({"target": {"id_suffix": "-prod"}}))
        .await;
    assert!(
        ends_with(&clicked["clicked"]["path"], "env-option-prod"),
        "{clicked}"
    );
    let tree = pilot.ok("tree", json!({})).await;
    let env = tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| ends_with(&n["path"], "env"))
        .expect("the env select is in the tree")
        .clone();
    assert_eq!(env["value"], json!("prod"));
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_plain_selects_rows_are_clicked_by_their_synthetic_id() {
    let pilot = Pilot::start(Some(&config())).await;
    // `plain` is the demo's bottom-most child: the default 400 px window clips it.
    let mut launch = launch_args();
    launch["height"] = json!(700);
    pilot.ok("launch", launch).await;
    pilot.ok("click", json!({"target": id("plain")})).await;
    let tree = pilot.ok("tree", json!({})).await;
    let rows: Vec<&Value> = tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| {
            n["path"]
                .as_array()
                .unwrap()
                .last()
                .and_then(|s| s.as_str())
                .is_some_and(|s| s.starts_with("a11y-listitem-"))
        })
        .collect();
    assert!(rows.len() >= 3, "{tree}");
    let row = rows
        .iter()
        .find(|n| ends_with(&n["path"], "a11y-listitem-3"))
        .expect("a third synthetic row");
    let path = row["path"].clone();
    let clicked = pilot.ok("click", json!({"target": {"id": path}})).await;
    assert!(
        ends_with(&clicked["clicked"]["path"], "a11y-listitem-3"),
        "{clicked}"
    );
    let tree = pilot.ok("tree", json!({})).await;
    let plain = tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| ends_with(&n["path"], "plain"))
        .expect("the plain select is in the tree")
        .clone();
    assert_eq!(plain["value"], json!("blue"));
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn keep_data_relaunches_on_the_same_data_until_the_server_exits() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut args = launch_args();
    args["args"] = json!(["--persist"]);
    let first = pilot.ok("launch", args.clone()).await;
    assert_eq!(first["reused"], json!(false));
    let data_dir = PathBuf::from(first["data_dir"].as_str().unwrap());
    let clicks = data_dir.join("clicks");
    pilot.ok("click", json!({"target": id("count")})).await;
    pilot.ok("click", json!({"target": id("count")})).await;
    assert_eq!(std::fs::read_to_string(&clicks).unwrap(), "2");
    let home = data_dir.parent().unwrap().join("home");
    std::fs::write(home.join("marker"), "kept").unwrap();

    let closed = pilot.ok("close", json!({"keep_data": true})).await;
    assert_eq!(closed["data_dir"], json!(data_dir));
    let mut again = args.clone();
    again["keep_data"] = json!(true);
    let second = pilot.ok("launch", again.clone()).await;
    assert_eq!(second["reused"], json!(true));
    assert_eq!(second["data_dir"], json!(data_dir));
    pilot.ok("click", json!({"target": id("count")})).await;
    assert_eq!(
        std::fs::read_to_string(&clicks).unwrap(),
        "3",
        "the app restored its count"
    );
    assert_eq!(
        std::fs::read_to_string(home.join("marker")).unwrap(),
        "kept"
    );

    // One call relaunches a running app on its own data.
    again["replace"] = json!(true);
    let third = pilot.ok("launch", again).await;
    assert_eq!(third["reused"], json!(true));
    assert_eq!(third["data_dir"], json!(data_dir));
    assert_ne!(third["pid"], second["pid"]);
    pilot.ok("click", json!({"target": id("count")})).await;
    assert_eq!(std::fs::read_to_string(&clicks).unwrap(), "4");

    pilot.ok("close", json!({"keep_data": true})).await;
    assert!(data_dir.is_dir());
    // The server's TMPDIR stays alive, so only the server's exit can remove the kept dir.
    let Pilot { client, temp, .. } = pilot;
    client.cancel().await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while data_dir.parent().unwrap().exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !data_dir.parent().unwrap().exists(),
        "server exit removed the kept dir"
    );
    drop(temp);
}

/// The `files` drop target's label, read through `tree`.
async fn files_label(pilot: &Pilot) -> Value {
    let tree = pilot.ok("tree", json!({})).await;
    tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| ends_with(&n["path"], "files"))
        .expect("the files target is in the tree")["name"]
        .clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn drops_external_paths_on_pilot_demo_end_to_end() {
    let pilot = Pilot::start(Some(&config())).await;
    pilot.ok("launch", launch_args()).await;
    let relative = pilot
        .err("drop", json!({"target": id("files"), "paths": ["a.json"]}))
        .await;
    assert_eq!(relative["code"], json!("InvalidArgument"));
    let paths = json!(["/tmp/import.json", "/tmp/a collection"]);
    let left = pilot
        .result(
            "drop",
            json!({"target": id("files"), "paths": paths, "cancel": true}),
        )
        .await;
    assert_eq!(
        left.structured_content.clone().unwrap()["dropped"],
        json!(false)
    );
    assert_eq!(files_label(&pilot).await, json!("Drop files"));
    let dropped = pilot
        .result("drop", json!({"target": id("files"), "paths": paths}))
        .await;
    let value = dropped.structured_content.clone().unwrap();
    assert!(ends_with(&value["over"]["path"], "files"), "{value}");
    assert!(
        common::text(&dropped).starts_with("drop: dropped files on"),
        "{}",
        common::text(&dropped)
    );
    assert_eq!(files_label(&pilot).await, json!("Files: 2"));
    pilot.ok("close", json!({})).await;
}

/// The `viewport` readout's label, read through `tree`.
async fn viewport_label(pilot: &Pilot) -> Value {
    let tree = pilot.ok("tree", json!({})).await;
    tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| ends_with(&n["path"], "viewport"))
        .expect("the viewport readout is in the tree")["name"]
        .clone()
}

#[tokio::test(flavor = "multi_thread")]
async fn resizes_pilot_demo_end_to_end() {
    let pilot = Pilot::start(Some(&config())).await;
    pilot.ok("launch", launch_args()).await;
    assert_eq!(viewport_label(&pilot).await, json!("Viewport 640x400"));
    let small = pilot
        .err("resize", json!({"width": 32, "height": 400}))
        .await;
    assert_eq!(small["code"], json!("InvalidArgument"));
    let resized = pilot
        .result("resize", json!({"width": 800, "height": 500}))
        .await;
    let value = resized.structured_content.clone().unwrap();
    assert_eq!(
        value["window"],
        json!({"w": 800.0, "h": 500.0, "scale": 1.0})
    );
    assert_eq!(value["settled"], json!(true));
    assert_eq!(
        common::text(&resized),
        "resize: window is 800x500 at scale 1; settled"
    );
    let shot = pilot.ok("screenshot", json!({})).await;
    assert_eq!((&shot["w"], &shot["h"]), (&json!(800), &json!(500)));
    assert_eq!(viewport_label(&pilot).await, json!("Viewport 800x500"));
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn drags_and_answers_gpui_dialogs_end_to_end() {
    let pilot = Pilot::start(Some(&config())).await;
    pilot.ok("launch", launch_args()).await;
    let dragged = pilot
        .result("drag", json!({"from": id("chip"), "to": id("dropzone")}))
        .await;
    let value = dragged.structured_content.clone().unwrap();
    assert!(ends_with(&value["to"]["path"], "dropzone"), "{value}");
    assert!(common::text(&dragged).starts_with("drag: dragged"));
    let tree = pilot.ok("tree", json!({})).await;
    let zone = tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| ends_with(&n["path"], "dropzone"))
        .expect("the drop zone is in the tree")
        .clone();
    assert_eq!(zone["name"], json!("Dropped 1"));

    assert_eq!(pilot.ok("dialog", json!({})).await.get("dialog"), None);
    pilot.ok("click", json!({"target": id("ask")})).await;
    let waiting = pilot.result("tree", json!({})).await;
    assert!(
        common::text(&waiting).contains(r#"dialog warning "Delete the chip?""#),
        "{}",
        common::text(&waiting)
    );
    let blocked = pilot.err("click", json!({"target": id("count")})).await;
    assert_eq!(blocked["code"], json!("Occluded"));
    let answered = pilot.ok("dialog", json!({"button": "Delete"})).await;
    assert_eq!(answered["answered"], json!("Delete"));
    assert_eq!(pilot.ok("dialog", json!({})).await.get("dialog"), None);
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_scroll_zooms_and_a_window_close_honours_the_apps_prompt() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut args = launch_args();
    args["args"] = json!(["--guard-close"]);
    pilot.ok("launch", args).await;
    let scrolled = pilot
        .ok(
            "scroll",
            json!({"target": id("name"), "dy": 40, "modifiers": ["ctrl"]}),
        )
        .await;
    assert_eq!(scrolled, json!({"settled": true}));
    let tree = pilot.ok("tree", json!({})).await;
    let zoom = tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| ends_with(&n["path"], "zoom"))
        .expect("the zoom button is in the tree")
        .clone();
    assert_eq!(zoom["name"], json!("Zoom 1"));

    let kept = pilot.ok("close", json!({"mode": "window"})).await;
    assert_eq!(kept, json!({"closed": false, "settled": true}));
    let waiting = pilot.result("tree", json!({})).await;
    assert!(
        common::text(&waiting).contains(r#"dialog warning "Discard unsaved changes?""#),
        "{}",
        common::text(&waiting)
    );
    let answered = pilot.ok("dialog", json!({"button": "Discard"})).await;
    assert_eq!(answered["answered"], json!("Discard"));
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));

    pilot.ok("launch", launch_args()).await;
    let closed = pilot
        .ok("close", json!({"mode": "window", "keep_data": true}))
        .await;
    assert_eq!(
        (closed["closed"].clone(), closed["exit_code"].clone()),
        (json!(true), json!(0))
    );
    assert!(closed["data_dir"].is_string(), "{closed}");
    assert_eq!(
        pilot.err("tree", json!({})).await["code"],
        json!("NotRunning")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_demo_lists_and_writes_a_dir_and_fetches_from_a_local_server() {
    let shared = tempfile::tempdir().unwrap();
    std::fs::write(shared.path().join("hello.txt"), "hi").unwrap();
    let port = common::serve_once("hello");
    let pilot = Pilot::start(Some(&config())).await;
    let mut args = launch_args();
    args["args"] = json!([
        "--dir",
        shared.path(),
        "--fetch",
        format!("http://127.0.0.1:{port}/")
    ]);
    pilot.ok("launch", args).await;
    let button = |name: &str| json!({"role": "Button", "name": name});
    pilot
        .ok("tree", json!({"wait_for": button("listing: hello.txt")}))
        .await;
    pilot.ok("click", json!({"target": button("Touch")})).await;
    assert_eq!(
        std::fs::read_to_string(shared.path().join("touched")).unwrap(),
        "pilot-demo"
    );
    pilot.ok("click", json!({"target": button("Fetch")})).await;
    pilot
        .ok(
            "tree",
            json!({"wait_for": button("fetched: hello"), "timeout_ms": 5000}),
        )
        .await;
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_app_sees_whether_its_data_was_reused() {
    let pilot = Pilot::start(Some(&config())).await;
    let button = |name: &str| json!({"role": "Button", "name": name});
    let mut args = launch_args();
    args["args"] = json!(["--show-data"]);
    pilot.ok("launch", args.clone()).await;
    pilot
        .ok("tree", json!({"wait_for": button("data: fresh")}))
        .await;
    pilot.ok("close", json!({"keep_data": true})).await;
    let mut again = args.clone();
    again["keep_data"] = json!(true);
    assert_eq!(pilot.ok("launch", again).await["reused"], json!(true));
    pilot
        .ok("tree", json!({"wait_for": button("data: reused")}))
        .await;
    pilot.ok("close", json!({"keep_data": true})).await;
    // Without keep_data the kept dir is dropped and the app starts fresh.
    assert_eq!(pilot.ok("launch", args).await["reused"], json!(false));
    pilot
        .ok("tree", json!({"wait_for": button("data: fresh")}))
        .await;
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn launch_reports_the_rate_from_argument_config_or_default() {
    let pilot = Pilot::start(Some(&config())).await;
    assert_eq!(
        pilot.ok("launch", launch_args()).await["refresh_hz"],
        json!(144.0)
    );
    let mut sixty = launch_args();
    sixty["replace"] = json!(true);
    sixty["refresh_hz"] = json!(60);
    assert_eq!(pilot.ok("launch", sixty).await["refresh_hz"], json!(60.0));
    let mut odd = launch_args();
    odd["replace"] = json!(true);
    odd["refresh_hz"] = json!(75);
    assert_eq!(
        pilot.err("launch", odd).await["code"],
        json!("InvalidArgument")
    );
    pilot.ok("close", json!({})).await;

    let configured = Pilot::start(Some(&format!("{}refresh_hz = 120\n", config()))).await;
    assert_eq!(
        configured.ok("launch", launch_args()).await["refresh_hz"],
        json!(120.0)
    );
    configured.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn frames_record_a_notch_scroll_and_report_the_build() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut args = launch_args();
    args["refresh_hz"] = json!(60);
    args["args"] = json!(["--list"]);
    pilot.ok("launch", args.clone()).await;
    let stop = json!({"action": "stop"});
    let start = json!({"action": "start"});
    assert_eq!(
        pilot.err("frames", stop.clone()).await["code"],
        json!("InvalidArgument")
    );

    assert_eq!(
        pilot.ok("frames", start.clone()).await,
        json!({"refresh_mhz": 60_000})
    );
    assert_eq!(
        pilot.err("frames", start.clone()).await["code"],
        json!("InvalidArgument")
    );
    pilot.ok("wait", json!({"ms": 300})).await;
    let idle = pilot.ok("frames", stop.clone()).await;
    assert_eq!(idle["frames"], json!(0));
    assert!(idle.get("intervals").is_none(), "nulls are dropped: {idle}");
    assert_eq!(
        idle["build"],
        json!({"opt_level": "0", "debug_assertions": true})
    );
    assert_eq!(idle["warnings"], json!(["unoptimised_host"]));

    let middle = || json!({"x": 320, "y": 200});
    for bad in [
        json!({"target": middle(), "notches": 3, "dy": 40}),
        json!({"target": middle(), "notches": 201}),
        json!({"target": middle(), "notches": 3, "notch_ms": 0}),
    ] {
        assert_eq!(
            pilot.err("scroll", bad).await["code"],
            json!("InvalidArgument")
        );
    }

    pilot.ok("frames", start.clone()).await;
    let scrolled = pilot
        .ok(
            "scroll",
            json!({"target": middle(), "notches": 30, "notch_ms": 17, "settle_ms": 0}),
        )
        .await;
    assert!(scrolled.get("settled").is_some(), "{scrolled}");
    let result = pilot.result("frames", stop.clone()).await;
    let report = result
        .structured_content
        .clone()
        .expect("structured content");
    // Only the frame counts are a budget; the rest of this test checks the tool's contract.
    if !common::load::timing_skipped("frames_record_a_notch_scroll_and_report_the_build counts") {
        let load = common::load::report();
        assert!(report["frames"].as_u64().unwrap() >= 25, "{report}; {load}");
        assert!(
            report["latency"]["count"].as_u64().unwrap() >= 25,
            "{report}; {load}"
        );
    }
    assert!(report["intervals"]["median_ms"].is_number(), "{report}");
    assert_eq!(
        report["render"]["count"], report["frames"],
        "the server passes the render spread through: {report}"
    );
    for phase in ["request_layout", "prepaint", "paint"] {
        assert!(
            report["phases"][phase]["median_ms"].is_number(),
            "the server passes the phases through: {report}"
        );
    }
    match report.get("gpu") {
        Some(gpu) => assert_eq!(
            gpu["fragments"]["count"], report["render"]["count"],
            "the server passes gpu through, one entry per lazy frame: {report}"
        ),
        // The gate's bins are built without `gpu-stats`, which says so; an adapter without
        // statistics is allowed only where the relaxed gate is on.
        None => {
            let warned = |token: &str| {
                report["warnings"]
                    .as_array()
                    .is_some_and(|w| w.contains(&json!(token)))
            };
            let optional = common::load::gpu_stats_optional(
                "frames_record_a_notch_scroll_and_report_the_build",
            );
            assert!(
                warned("gpu_stats_off") || (optional && warned("gpu_stats_unsupported")),
                "no gpu and no reason for it: {report}"
            );
        }
    }
    assert!(
        common::text(&result).starts_with("frames: "),
        "{}",
        common::text(&result)
    );

    // A relaunch discards the recording; the new app has none to stop.
    pilot.ok("frames", start).await;
    args["replace"] = json!(true);
    pilot.ok("launch", args).await;
    assert_eq!(
        pilot.err("frames", stop.clone()).await["code"],
        json!("InvalidArgument")
    );
    pilot.ok("close", json!({})).await;
    assert_eq!(pilot.err("frames", stop).await["code"], json!("NotRunning"));
}

/// A host that speaks only protocol `version`, as one built from `kit-0.7.1-p11` (7) or `p14`
/// (8): it refuses any other `Hello` version with `ProtocolMismatch`, worded as real hosts word
/// it, and exits; it answers a matching `Hello`, `click` and `close`, and logs every request
/// line it receives to `requests` beside its socket.
fn old_host(dir: &std::path::Path, version: u32) -> PathBuf {
    use gpui_pilot_protocol::{ErrorCode, Node, Outcome, PilotError, Rect, Reply, WindowInfo};
    let mut node = Node::new(Vec::new(), Rect::new(0.0, 0.0, 1.0, 1.0), true, 0);
    node.id = Some("count".into());
    let canned = json!({
        "hello": serde_json::to_value(Outcome::Ok(Reply::Hello {
            version,
            pid: 1,
            window: WindowInfo::new(640.0, 400.0, 1.0),
            settled: true,
            refresh_mhz: 144_000,
        })).unwrap(),
        "mismatch": serde_json::to_value(Outcome::Err(PilotError::new(
            ErrorCode::ProtocolMismatch,
            format!("the server speaks version {PROTOCOL_VERSION}, this host speaks {version}"),
        ))).unwrap(),
        "click": serde_json::to_value(Outcome::Ok(Reply::Click {
            clicked: node.clone(),
            hit: node,
            settled: true,
        })).unwrap(),
        // A protocol-11-shaped tree without the settle fields, which no Reply literal can express.
        "tree": json!({"ok": {"op": "tree", "nodes": []}}),
        "close": serde_json::to_value(Outcome::Ok(Reply::Closed)).unwrap(),
        "version": version,
    });
    std::fs::write(dir.join("canned.json"), canned.to_string()).unwrap();
    let script = dir.join("host7.py");
    std::fs::write(
        &script,
        r#"#!/usr/bin/python3
import json, os, socket, sys
here = os.path.dirname(os.path.abspath(__file__))
canned = json.load(open(os.path.join(here, "canned.json")))
log = open(os.path.join(here, "requests"), "a")
s = socket.socket(socket.AF_UNIX)
s.connect(os.environ["GPUI_PILOT_SOCKET"])
f = s.makefile("rw")
for line in f:
    log.write(line)
    log.flush()
    frame = json.loads(line)
    req = frame["request"]
    if req["op"] == "hello":
        if req["version"] != canned["version"]:
            f.write(json.dumps({"id": frame["id"], "outcome": canned["mismatch"]}) + "\n")
            f.flush()
            sys.exit(3)
        out = canned["hello"]
    elif req["op"] in canned:
        out = canned[req["op"]]
    else:
        sys.exit(4)
    f.write(json.dumps({"id": frame["id"], "outcome": out}) + "\n")
    f.flush()
    if req["op"] == "close":
        break
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

#[tokio::test(flavor = "multi_thread")]
async fn a_protocol_seven_host_still_launches_and_clicks_and_modifiers_are_refused_for_it() {
    let scripts = tempfile::tempdir().unwrap();
    let host = old_host(scripts.path(), 7);
    let pilot = Pilot::start(Some(&format!(
        "[headless]\nbinary = \"{}\"\n",
        host.display()
    )))
    .await;
    // The first Hello (this server's version) is refused and the host exits; the retry speaks
    // the 7 the refusal named.
    pilot.ok("launch", launch_args()).await;
    let clicked = pilot.ok("click", json!({"target": id("count")})).await;
    assert_eq!(clicked["settled"], json!(true));
    for (tool, args) in [
        (
            "click",
            json!({"target": id("count"), "modifiers": ["ctrl"]}),
        ),
        (
            "drag",
            json!({"from": id("count"), "to": id("count"), "modifiers": ["shift"]}),
        ),
    ] {
        let refused = pilot.err(tool, args).await;
        assert_eq!(refused["code"], json!("Unsupported"));
        let text = refused["message"].as_str().unwrap();
        assert!(
            text.contains("kit-0.7.1-p12") && text.contains("protocol 7"),
            "{text}"
        );
    }
    // A right drag is refused the same way, and never reaches the host.
    let refused = pilot
        .err(
            "drag",
            json!({"from": id("count"), "to": id("count"), "button": "right"}),
        )
        .await;
    assert_eq!(refused["code"], json!("Unsupported"));
    let text = refused["message"].as_str().unwrap();
    assert!(
        text.contains("kit-0.7.1-p15") && text.contains("protocol 7"),
        "{text}"
    );
    pilot.ok("close", json!({})).await;
    let requests = std::fs::read_to_string(scripts.path().join("requests")).unwrap();
    assert!(!requests.contains("modifiers"), "{requests}");
    assert!(!requests.contains(r#""op":"drag""#), "{requests}");
    assert!(
        requests.contains(&format!(r#""version":{PROTOCOL_VERSION}"#)),
        "this server's hello came first"
    );
    assert!(!requests.contains(r#""version":8"#), "{requests}");
    assert_eq!(requests.matches(r#""op":"click""#).count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_newer_host_is_refused_once_naming_a_server_restart() {
    let scripts = tempfile::tempdir().unwrap();
    let newer = PROTOCOL_VERSION + 1;
    let host = old_host(scripts.path(), newer);
    let pilot = Pilot::start(Some(&format!(
        "[headless]\nbinary = \"{}\"\n",
        host.display()
    )))
    .await;
    let refused = pilot.err("launch", launch_args()).await;
    assert_eq!(refused["code"], json!("ProtocolMismatch"));
    let message = refused["message"].as_str().unwrap();
    assert!(
        message.contains(&format!("speaks protocol {newer}"))
            && message.contains("Restart (reconnect) the MCP server"),
        "{message}"
    );
    assert_eq!(refused["host_version"], json!(newer));
    assert_eq!(refused["server_version"], json!(PROTOCOL_VERSION));
    assert!(refused["log_tail"].is_string(), "{refused}");
    let requests = std::fs::read_to_string(scripts.path().join("requests")).unwrap();
    assert_eq!(
        requests.matches(r#""op":"hello""#).count(),
        1,
        "a newer host is not retried: {requests}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_protocol_eight_host_still_launches_and_clicks_and_a_right_drag_is_refused_for_it() {
    let scripts = tempfile::tempdir().unwrap();
    let host = old_host(scripts.path(), 8);
    let pilot = Pilot::start(Some(&format!(
        "[headless]\nbinary = \"{}\"\n",
        host.display()
    )))
    .await;
    // The first Hello is refused and the host exits; the retry speaks the 8 it named.
    pilot.ok("launch", launch_args()).await;
    let clicked = pilot
        .ok(
            "click",
            json!({"target": id("count"), "modifiers": ["ctrl"]}),
        )
        .await;
    assert_eq!(clicked["settled"], json!(true));
    let refused = pilot
        .err(
            "drag",
            json!({"from": id("count"), "to": id("count"), "button": "middle"}),
        )
        .await;
    assert_eq!(refused["code"], json!("Unsupported"));
    let text = refused["message"].as_str().unwrap();
    assert!(
        text.contains("kit-0.7.1-p15") && text.contains("protocol 8"),
        "{text}"
    );
    pilot.ok("close", json!({})).await;
    let requests = std::fs::read_to_string(scripts.path().join("requests")).unwrap();
    assert!(requests.contains(r#""version":8"#), "{requests}");
    assert!(!requests.contains(r#""version":7"#), "{requests}");
    assert!(!requests.contains(r#""op":"drag""#), "{requests}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_protocol_nine_host_still_launches_and_clicks_and_a_drop_is_refused_for_it() {
    let scripts = tempfile::tempdir().unwrap();
    let host = old_host(scripts.path(), 9);
    let pilot = Pilot::start(Some(&format!(
        "[headless]\nbinary = \"{}\"\n",
        host.display()
    )))
    .await;
    // The first Hello is refused and the host exits; the retry speaks the 9 it named.
    pilot.ok("launch", launch_args()).await;
    let clicked = pilot.ok("click", json!({"target": id("count")})).await;
    assert_eq!(clicked["settled"], json!(true));
    let refused = pilot
        .err("drop", json!({"target": id("count"), "paths": ["/tmp/a"]}))
        .await;
    assert_eq!(refused["code"], json!("Unsupported"));
    let text = refused["message"].as_str().unwrap();
    assert!(
        text.contains("kit-0.7.1-p17") && text.contains("protocol 9"),
        "{text}"
    );
    pilot.ok("close", json!({})).await;
    let requests = std::fs::read_to_string(scripts.path().join("requests")).unwrap();
    assert!(requests.contains(r#""version":9"#), "{requests}");
    assert!(!requests.contains(r#""op":"drop""#), "{requests}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_protocol_eight_host_accepts_modifiers_on_click_and_drag() {
    let pilot = Pilot::start(Some(&config())).await;
    pilot.ok("launch", launch_args()).await;
    let clicked = pilot
        .ok(
            "click",
            json!({"target": id("count"), "modifiers": ["ctrl", "shift"]}),
        )
        .await;
    assert_eq!(clicked["settled"], json!(true));
    let dragged = pilot
        .ok(
            "drag",
            json!({"from": id("chip"), "to": id("dropzone"), "modifiers": ["cmd"]}),
        )
        .await;
    assert_eq!(dragged["settled"], json!(true));
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_type_into_a_slow_app_completes_while_a_short_one_is_unchanged() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    // Each key costs a 100 ms frame, so 320 keys outlast the 30 s reply margin of a call
    // with no timeout or settle of its own.
    launch["args"] = json!(["--render-delay-ms", "100"]);
    pilot.ok("launch", launch).await;
    let short = pilot
        .ok("type", json!({"text": "abc", "target": id("name")}))
        .await;
    assert_eq!(short, json!({"settled": true}));
    let text = "x".repeat(320);
    let long = pilot
        .ok(
            "type",
            json!({"text": text, "timeout_ms": 0, "settle_ms": 0}),
        )
        .await;
    // A zero settle budget reports unsettled; the call itself must not time out.
    assert!(long.get("settled").is_some(), "{long}");
    let name = node_named(&pilot.ok("tree", json!({})).await, "name");
    assert_eq!(name["value"].as_str().map(str::len), Some(323));
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_protocol_ten_host_still_launches_and_clicks_and_a_resize_is_refused_for_it() {
    let scripts = tempfile::tempdir().unwrap();
    let host = old_host(scripts.path(), 10);
    let pilot = Pilot::start(Some(&format!(
        "[headless]\nbinary = \"{}\"\n",
        host.display()
    )))
    .await;
    // The first Hello is refused and the host exits; the retry speaks the 10 it named.
    pilot.ok("launch", launch_args()).await;
    let clicked = pilot.ok("click", json!({"target": id("count")})).await;
    assert_eq!(clicked["settled"], json!(true));
    let refused = pilot
        .err("resize", json!({"width": 800, "height": 500}))
        .await;
    assert_eq!(refused["code"], json!("Unsupported"));
    let text = refused["message"].as_str().unwrap();
    assert!(
        text.contains("kit-0.7.1-p18") && text.contains("protocol 10"),
        "{text}"
    );
    let old_tree = pilot.result("tree", json!({})).await;
    let value = old_tree
        .structured_content
        .clone()
        .expect("structured content");
    assert!(
        value.get("settled").is_none() && value.get("settle_elapsed_ms").is_none(),
        "{value}"
    );
    assert_eq!(common::text(&old_tree), "tree: 0 nodes");
    pilot.ok("close", json!({})).await;
    let requests = std::fs::read_to_string(scripts.path().join("requests")).unwrap();
    assert!(requests.contains(r#""version":10"#), "{requests}");
    assert!(!requests.contains(r#""op":"resize""#), "{requests}");
}

#[tokio::test(flavor = "multi_thread")]
async fn canvas_shapes_are_listed_selected_and_resized_by_id_end_to_end() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    launch["args"] = json!(["--board"]);
    pilot.ok("launch", launch).await;
    let tree = pilot.ok("tree", json!({})).await;
    let board = node_named(&tree, "board")["bounds"].clone();
    let card = node_named(&tree, "shape-2");
    assert_eq!(card["selected"], json!(false), "{card}");
    assert_eq!(
        card["path"].as_array().unwrap().iter().rev().nth(1),
        Some(&json!("board")),
        "{card}"
    );

    let clicked = pilot.ok("click", json!({"target": id("shape-2")})).await;
    assert!(
        ends_with(&clicked["clicked"]["path"], "shape-2"),
        "{clicked}"
    );
    let tree = pilot.ok("tree", json!({})).await;
    assert_eq!(node_named(&tree, "shape-2")["selected"], json!(true));

    let (bx, by) = (board["x"].as_f64().unwrap(), board["y"].as_f64().unwrap());
    let to = json!({"x": bx + 400., "y": by + 130.});
    pilot
        .ok("drag", json!({"from": id("handle-2-se"), "to": to}))
        .await;
    let tree = pilot.ok("tree", json!({})).await;
    let grown = node_named(&tree, "shape-2")["bounds"].clone();
    let (w, h) = (grown["w"].as_f64().unwrap(), grown["h"].as_f64().unwrap());
    assert!(
        (w - 140.).abs() < 0.01 && (h - 110.).abs() < 0.01,
        "{grown}"
    );

    let covered = pilot
        .err("click", json!({"target": id("shape-3"), "timeout_ms": 200}))
        .await;
    assert_eq!(covered["code"], json!("Occluded"));
    assert!(ends_with(&covered["hit"]["path"], "shape-4"), "{covered}");
    assert_eq!(pilot.ok("close", json!({})).await["exit_code"], json!(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn frames_with_a11y_report_it_and_a_protocol_eleven_host_refuses_it() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut args = launch_args();
    args["args"] = json!(["--board"]);
    pilot.ok("launch", args).await;
    pilot
        .ok("frames", json!({"action": "start", "a11y": true}))
        .await;
    pilot.ok("click", json!({"target": id("shape-2")})).await;
    let stopped = pilot.result("frames", json!({"action": "stop"})).await;
    let report = stopped
        .structured_content
        .clone()
        .expect("structured content");
    assert_eq!(report["a11y"], json!(true), "{report}");
    assert!(
        common::text(&stopped).contains("; a11y on"),
        "{}",
        common::text(&stopped)
    );
    pilot.ok("frames", json!({"action": "start"})).await;
    let plain = pilot.ok("frames", json!({"action": "stop"})).await;
    assert!(plain.get("a11y").is_none(), "{plain}");
    pilot.ok("close", json!({})).await;

    let scripts = tempfile::tempdir().unwrap();
    let host = old_host(scripts.path(), 11);
    let old = Pilot::start(Some(&format!(
        "[headless]\nbinary = \"{}\"\n",
        host.display()
    )))
    .await;
    old.ok("launch", launch_args()).await;
    let refused = old
        .err("frames", json!({"action": "start", "a11y": true}))
        .await;
    assert_eq!(refused["code"], json!("Unsupported"));
    let text = refused["message"].as_str().unwrap();
    assert!(
        text.contains("v0.9.0") && text.contains("protocol 11"),
        "{text}"
    );
    old.ok("close", json!({})).await;
    let requests = std::fs::read_to_string(scripts.path().join("requests")).unwrap();
    assert!(!requests.contains(r#""op":"frames_start""#), "{requests}");
}

/// The name of the element whose path ends in `id`, read through `tree`; `None` when absent.
async fn readout(pilot: &Pilot, id: &str) -> Option<Value> {
    let tree = pilot.ok("tree", json!({})).await;
    tree["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|n| ends_with(&n["path"], id))
        .map(|n| n["name"].clone())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_light_launch_and_a_failing_pick_reach_pilot_demo_and_a_protocol_twelve_host_refuses_both()
 {
    let pilot = Pilot::start(Some(&config())).await;
    let mut shown = launch_args();
    shown["args"] = json!(["--show-appearance"]);
    let mut light = shown.clone();
    light["appearance"] = json!("light");
    pilot.ok("launch", light).await;
    assert_eq!(
        readout(&pilot, "appearance").await,
        Some(json!("Appearance light"))
    );
    pilot.ok("close", json!({})).await;
    pilot.ok("launch", shown).await;
    assert_eq!(
        readout(&pilot, "appearance").await,
        Some(json!("Appearance dark"))
    );
    assert_eq!(readout(&pilot, "prompt-error").await, None);

    pilot.ok("click", json!({"target": id("open")})).await;
    let failed = pilot
        .result("pick_file", json!({"fail": "disk gone"}))
        .await;
    let value = failed.structured_content.clone().unwrap();
    assert_eq!(value["answered"], json!("failed"), "{value}");
    assert_eq!(value["prompt"]["kind"], json!("open"));
    assert_eq!(
        common::text(&failed),
        "pick_file: failed the open dialog; settled"
    );
    assert_eq!(
        readout(&pilot, "prompt-error").await,
        Some(json!("Prompt error: disk gone"))
    );
    let queued = pilot.ok("pick_file", json!({"fail": "read-only"})).await;
    assert_eq!(queued["answered"], json!("queued"));
    pilot.ok("click", json!({"target": id("save")})).await;
    assert_eq!(
        readout(&pilot, "prompt-error").await,
        Some(json!("Prompt error: read-only"))
    );
    pilot.ok("close", json!({})).await;

    let scripts = tempfile::tempdir().unwrap();
    let host = old_host(scripts.path(), 12);
    let old = Pilot::start(Some(&format!(
        "[headless]\nbinary = \"{}\"\n",
        host.display()
    )))
    .await;
    let mut light = launch_args();
    light["appearance"] = json!("light");
    let refused = old.err("launch", light).await;
    assert_eq!(refused["code"], json!("Unsupported"));
    let text = refused["message"].as_str().unwrap();
    assert!(
        text.contains("v0.10.0") && text.contains("protocol 12"),
        "{text}"
    );
    old.ok("launch", launch_args()).await;
    let refused = old.err("pick_file", json!({"fail": "x"})).await;
    assert_eq!(refused["code"], json!("Unsupported"));
    let text = refused["message"].as_str().unwrap();
    assert!(
        text.contains("v0.10.0") && text.contains("protocol 12"),
        "{text}"
    );
    old.ok("close", json!({})).await;
    let requests = std::fs::read_to_string(scripts.path().join("requests")).unwrap();
    assert_eq!(
        requests.matches(r#""op":"hello""#).count(),
        3,
        "the light launch was not retried: {requests}"
    );
    assert_eq!(
        requests.matches(r#""appearance""#).count(),
        1,
        "only the refused protocol 13 hello carried it: {requests}"
    );
    assert!(!requests.contains(r#""op":"pick_file""#), "{requests}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_drag_waits_for_escape_and_a_later_release() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    launch["args"] = json!(["--board"]);
    pilot.ok("launch", launch).await;
    let tree = pilot.ok("tree", json!({})).await;
    let board = node_named(&tree, "board")["bounds"].clone();
    let before = node_named(&tree, "shape-1")["bounds"].clone();
    let handle = node_named(&tree, "handle-1-se")["bounds"].clone();

    // Hold the corner a little inside the board, so the later release lands on it too.
    let (x, y) = (
        handle["x"].as_f64().unwrap() + 40.,
        handle["y"].as_f64().unwrap() + 20.,
    );
    let (bx, by) = (board["x"].as_f64().unwrap(), board["y"].as_f64().unwrap());
    assert!(
        x < bx + board["w"].as_f64().unwrap() && y < by + board["h"].as_f64().unwrap(),
        "{board}"
    );
    let held = pilot
        .ok(
            "drag",
            json!({"from": id("handle-1-se"), "to": {"x": x, "y": y}, "hold": true}),
        )
        .await;
    assert_eq!(held["held"], json!(true), "{held}");
    let refused = pilot
        .err("click", json!({"target": {"x": 10, "y": 10}}))
        .await;
    assert_eq!(refused["code"], json!("InvalidArgument"), "{refused}");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("a button is held"),
        "{refused}"
    );

    // Escape cancels the resize in flight, so the release commits nothing.
    pilot.ok("key", json!({"keys": "escape"})).await;
    let released = pilot.ok("drag", json!({})).await;
    assert!(
        released.get("held").is_none() || released["held"] == json!(false),
        "{released}"
    );
    let tree = pilot.ok("tree", json!({})).await;
    assert_eq!(node_named(&tree, "shape-1")["bounds"], before);
    let idle = pilot.err("drag", json!({})).await;
    assert_eq!(idle["code"], json!("InvalidArgument"), "{idle}");
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_the_app_during_a_held_drag_sends_no_release() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut args = launch_args();
    args["args"] = json!(["--persist"]);
    let launched = pilot.ok("launch", args).await;
    let clicks = PathBuf::from(launched["data_dir"].as_str().unwrap()).join("clicks");
    let count = || std::fs::read_to_string(&clicks).ok();

    // A release over Count clicks it, and the app writes the count through at once.
    let hold = json!({"from": id("count"), "to": id("count"), "hold": true});
    let held = pilot.ok("drag", hold.clone()).await;
    assert_eq!(held["held"], json!(true), "{held}");
    pilot.ok("drag", json!({})).await;
    assert_eq!(count().as_deref(), Some("1"));

    pilot.ok("drag", hold).await;
    pilot.ok("close", json!({"keep_data": true})).await;
    assert_eq!(
        count().as_deref(),
        Some("1"),
        "close released the held button"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_held_drag_is_refused_for_a_protocol_thirteen_host() {
    let scripts = tempfile::tempdir().unwrap();
    let host = old_host(scripts.path(), 13);
    let pilot = Pilot::start(Some(&format!(
        "[headless]\nbinary = \"{}\"\n",
        host.display()
    )))
    .await;
    pilot.ok("launch", launch_args()).await;
    for args in [
        json!({"from": id("a"), "to": id("b"), "hold": true}),
        json!({"to": id("b")}),
    ] {
        let refused = pilot.err("drag", args).await;
        assert_eq!(refused["code"], json!("Unsupported"), "{refused}");
    }
    pilot.ok("close", json!({})).await;
    let requests = std::fs::read_to_string(scripts.path().join("requests")).unwrap();
    assert!(!requests.contains(r#""op":"drag"#), "{requests}");
}

#[tokio::test(flavor = "multi_thread")]
async fn held_shift_rides_a_held_drag_through_the_server() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    launch["args"] = json!(["--board"]);
    pilot.ok("launch", launch).await;
    let held = pilot
        .ok("key", json!({"keys": "shift", "hold": true}))
        .await;
    assert_eq!(held["held"], json!(["shift"]), "{held}");
    let tree = pilot.ok("tree", json!({})).await;
    let handle = node_named(&tree, "handle-1-se")["bounds"].clone();
    let (x, y) = (handle["x"].as_f64().unwrap(), handle["y"].as_f64().unwrap());
    let first = pilot
        .ok(
            "drag",
            json!({"from": id("handle-1-se"), "to": {"x": x + 30., "y": y + 15.}, "hold": true}),
        )
        .await;
    assert!(first.get("start").is_none(), "{first}");
    pilot.ok("screenshot", json!({})).await;
    let refused = pilot.err("type", json!({"text": "x"})).await;
    assert_eq!(refused["code"], json!("InvalidArgument"), "{refused}");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("keys are held"),
        "{refused}"
    );
    let step = pilot
        .ok("drag", json!({"to": {"x": x + 40., "y": y + 20.}}))
        .await;
    assert_eq!(step["start"], first["to"], "{step}");
    let released = pilot
        .ok("key", json!({"keys": "shift", "release": true}))
        .await;
    assert!(released.get("held").is_none(), "{released}");
    let both = pilot
        .err(
            "key",
            json!({"keys": "shift", "hold": true, "release": true}),
        )
        .await;
    assert_eq!(both["code"], json!("InvalidArgument"), "{both}");
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn held_keys_are_refused_for_a_protocol_fourteen_host() {
    let scripts = tempfile::tempdir().unwrap();
    let host = old_host(scripts.path(), 14);
    let pilot = Pilot::start(Some(&format!(
        "[headless]\nbinary = \"{}\"\n",
        host.display()
    )))
    .await;
    pilot.ok("launch", launch_args()).await;
    for args in [
        json!({"keys": "shift", "hold": true}),
        json!({"keys": "shift", "release": true}),
    ] {
        let refused = pilot.err("key", args).await;
        assert_eq!(refused["code"], json!("Unsupported"), "{refused}");
        assert!(
            refused["message"].as_str().unwrap().contains("v0.13.0"),
            "{refused}"
        );
    }
    pilot.ok("close", json!({})).await;
    let requests = std::fs::read_to_string(scripts.path().join("requests")).unwrap();
    assert!(!requests.contains(r#""phase""#), "{requests}");
}

#[tokio::test(flavor = "multi_thread")]
async fn compose_is_refused_for_a_protocol_fifteen_host() {
    let scripts = tempfile::tempdir().unwrap();
    let host = old_host(scripts.path(), 15);
    let pilot = Pilot::start(Some(&format!(
        "[headless]\nbinary = \"{}\"\n",
        host.display()
    )))
    .await;
    pilot.ok("launch", launch_args()).await;
    let refused = pilot.err("compose", json!({"text": "ni"})).await;
    assert_eq!(refused["code"], json!("Unsupported"), "{refused}");
    assert!(
        refused["message"].as_str().unwrap().contains("v0.14.0"),
        "{refused}"
    );
    pilot.ok("close", json!({})).await;
    let requests = std::fs::read_to_string(scripts.path().join("requests")).unwrap();
    assert!(!requests.contains(r#""op":"compose""#), "{requests}");
}

#[tokio::test(flavor = "multi_thread")]
async fn composes_commits_redacts_and_deactivates_through_the_server() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    launch["args"] = json!(["--compose"]);
    pilot.ok("launch", launch).await;
    let open = pilot
        .ok("compose", json!({"text": "nihao", "target": id("compose")}))
        .await;
    assert_eq!(open["composing"], json!(true), "{open}");
    assert_eq!(open["marked"], json!("nihao"), "{open}");
    assert_eq!(open["active"], json!(true), "{open}");
    let refused = pilot.err("key", json!({"keys": "a"})).await;
    assert_eq!(refused["code"], json!("InvalidArgument"), "{refused}");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("a composition is open"),
        "{refused}"
    );
    let done = pilot
        .ok("compose", json!({"text": "你好", "end": "commit"}))
        .await;
    assert_eq!(done["composing"], json!(false), "{done}");
    assert!(done.get("marked").is_none(), "{done}");
    let secret = pilot
        .ok("compose", json!({"text": "hunter22", "redact": true}))
        .await;
    assert_eq!(secret["redacted"], json!("<redacted 8 chars>"), "{secret}");
    assert_eq!(secret["marked"], json!("<redacted 8 chars>"), "{secret}");
    let gone = pilot.ok("compose", json!({"end": "deactivate"})).await;
    assert_eq!(gone["active"], json!(false), "{gone}");
    assert_eq!(
        readout(&pilot, "compose-probe").await,
        Some(json!(
            r#"compose text="你好" marked=false keys=0 seen=inactive press=none"#
        ))
    );
    pilot.ok("close", json!({})).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn deactivates_with_nothing_composing_through_the_server() {
    let pilot = Pilot::start(Some(&config())).await;
    let mut launch = launch_args();
    launch["args"] = json!(["--compose"]);
    pilot.ok("launch", launch).await;
    pilot
        .ok("type", json!({"text": "ab", "target": id("compose")}))
        .await;
    let gone = pilot.ok("compose", json!({"end": "deactivate"})).await;
    assert_eq!(gone["composing"], json!(false), "{gone}");
    assert_eq!(gone["active"], json!(false), "{gone}");
    assert!(gone.get("marked").is_none(), "{gone}");
    assert_eq!(
        readout(&pilot, "compose-probe").await,
        Some(json!(
            r#"compose text="ab" marked=false keys=2 seen=inactive press=none"#
        ))
    );
    pilot.ok("close", json!({})).await;
}
