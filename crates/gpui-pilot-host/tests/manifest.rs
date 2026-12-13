//! The host is a library apps depend on: an exact requirement there forces that version on every
//! app's graph, so only the kit, which the app must move with, may be pinned with `=`.

use std::path::Path;

/// Crates the host may pin exactly.
const EXACT_ALLOWED: &[&str] = &["gpui-kit"];

fn table(path: &Path) -> toml::Table {
    std::fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .parse()
        .unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

// A requirement's version string, following `workspace = true` to the root's entry.
fn requirement(spec: &toml::Value, name: &str, workspace: &toml::Table) -> Option<String> {
    match spec {
        toml::Value::String(version) => Some(version.clone()),
        toml::Value::Table(t)
            if t.get("workspace").and_then(toml::Value::as_bool) == Some(true) =>
        {
            requirement(&workspace[name], name, workspace)
        }
        toml::Value::Table(t) => t.get("version").and_then(|v| v.as_str()).map(str::to_owned),
        _ => None,
    }
}

#[test]
fn consumer_facing_dependencies_are_not_pinned_exactly() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let root = table(&crates.join("../Cargo.toml"));
    let workspace = root["workspace"]["dependencies"]
        .as_table()
        .expect("the root declares workspace dependencies");
    let mut exact = Vec::new();
    for package in ["gpui-pilot-host", "gpui-pilot-protocol"] {
        let manifest = table(&crates.join(package).join("Cargo.toml"));
        let Some(deps) = manifest.get("dependencies").and_then(toml::Value::as_table) else {
            continue;
        };
        for (name, spec) in deps {
            if let Some(version) = requirement(spec, name, workspace)
                && version.trim_start().starts_with('=')
                && !EXACT_ALLOWED.contains(&name.as_str())
            {
                exact.push(format!("{package}: {name} {version}"));
            }
        }
    }
    assert!(
        exact.is_empty(),
        "exact requirements reach consumers: {exact:?}"
    );
}
