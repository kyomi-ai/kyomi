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

#[test]
fn server_dependency_closure_has_no_local_agent_crates() {
    let output = Command::new(env!("CARGO"))
        .args(["metadata", "--locked", "--offline", "--format-version", "1"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cargo metadata should start");
    assert!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: Value = serde_json::from_slice(&output.stdout).expect("metadata is JSON");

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

    let server = names
        .iter()
        .find_map(|(id, name)| (*name == "kyomi-server").then_some(*id))
        .expect("kyomi-server is in the workspace");

    let mut seen = HashSet::new();
    let mut stack = vec![server];
    while let Some(id) = stack.pop() {
        if !seen.insert(id) {
            continue;
        }
        for dep in nodes[id]["deps"].as_array().expect("deps") {
            // Development dependencies are not compiled into the server binary.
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

    let found: Vec<&str> = seen
        .iter()
        .map(|id| names[id])
        .filter(|name| FORBIDDEN.contains(name))
        .collect();
    assert!(
        found.is_empty(),
        "kyomi-server must not depend on {found:?}: local agents are desktop-only"
    );
}
