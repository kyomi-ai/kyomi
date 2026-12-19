// SPDX-License-Identifier: AGPL-3.0-or-later

//! Test stand-in for the desktop binary's `--mcp-stdio-bridge` entry: it
//! forwards to the same `kyomi_mcp_bridge::run_from_process` the desktop calls.

fn main() -> std::process::ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--mcp-stdio-bridge") {
        return kyomi_mcp_bridge::run_from_process();
    }
    std::process::ExitCode::FAILURE
}
