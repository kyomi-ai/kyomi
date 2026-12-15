// SPDX-License-Identifier: AGPL-3.0-or-later

//! Guard for KYO-1005: the desktop-only local-agent support must never be linked
//! into the server (hosted, Docker or standalone builds).
//!
//! `kyomi-acp`, `agent-client-protocol` and `kyomi-mcp-bridge` (the stdio bridge an
//! agent runs) may be dependencies of `apps/desktop` only. This test walks `kyomi-server`'s resolved dependency graph (the crates
//! that are compiled into the server binary: normal and build dependencies) and
//! fails if either shows up anywhere in it.

use std::collections::{HashMap, HashSet};
use std::process::Command;

use serde_json::Value;

const FORBIDDEN: [&str; 3] = ["kyomi-acp", "agent-client-protocol", "kyomi-mcp-bridge"];

/// Names of every package reachable from `root` through normal and build
/// dependencies (development dependencies are not compiled into a binary).
fn linked_closure(metadata: &Value, root: &str) -> HashSet<String> {
    let names: HashMap<&str, &str> = metadata["packages"]
        .as_array()
        .expect("packages")
        .iter()
        .map(|package| {
            (
                package["id"].as_str().expect("package id"),
                package["name"].as_str().expect("package name"),
            )
        })
        .collect();
    let nodes: HashMap<&str, &Value> = metadata["resolve"]["nodes"]
        .as_array()
        .expect("resolve nodes")
        .iter()
        .map(|node| (node["id"].as_str().expect("node id"), node))
        .collect();

    let root = names
        .iter()
        .find_map(|(id, name)| (*name == root).then_some(*id))
        .unwrap_or_else(|| panic!("{root} is in the workspace"));

    let mut seen = HashSet::new();
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        for dep in nodes[id]["deps"].as_array().expect("deps") {
            let linked = dep["dep_kinds"]
                .as_array()
                .expect("dep_kinds")
                .iter()
                .any(|kind| kind["kind"] != "dev");
            if linked {
                stack.push(dep["pkg"].as_str().expect("dep pkg"));
            }
        }
    }
    seen.into_iter().map(|id| names[id].to_owned()).collect()
}

#[test]
fn server_dependency_closure_has_no_local_agent_crates() {
    // `--all-features` so a crate behind a non-default server feature is caught too.
    // `--offline` needs every locked package downloaded: CI runs `cargo fetch
    // --locked` before this test.
    let output = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--locked",
            "--offline",
            "--all-features",
            "--format-version",
            "1",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cargo metadata should start");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: Value = serde_json::from_slice(&output.stdout).expect("metadata is JSON");

    // The walk must be able to find these crates, or an empty walk would pass.
    let desktop = linked_closure(&metadata, "kyomi-desktop");
    assert!(
        desktop.contains("kyomi-mcp-bridge"),
        "the walk must find the bridge from the desktop app"
    );
    let server = linked_closure(&metadata, "kyomi-server");
    assert!(
        server.contains("kyomi-core"),
        "the walk must reach the server's own dependencies"
    );

    let found: Vec<&str> = FORBIDDEN
        .iter()
        .copied()
        .filter(|name| server.contains(*name))
        .collect();
    assert!(
        found.is_empty(),
        "kyomi-server must not depend on {found:?}: local agents are desktop-only"
    );
}
