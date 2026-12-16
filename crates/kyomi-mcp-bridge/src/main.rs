// SPDX-License-Identifier: AGPL-3.0-or-later

//! Standalone entry point for the bridge. The desktop app runs the same code as
//! `kyomi-desktop --mcp-stdio-bridge`.

fn main() -> std::process::ExitCode {
    kyomi_mcp_bridge::run_from_process()
}
