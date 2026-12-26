// SPDX-License-Identifier: AGPL-3.0-or-later

//! `AcpLocalAgentHost` integration and lifecycle tests (KYO-1010 done-when 1–3).

#![cfg(unix)]

mod host_support;
#[path = "host/lifecycle.rs"]
mod host_lifecycle;
#[path = "host/turns.rs"]
mod host_turns;
#[path = "host/options.rs"]
mod host_options;
#[path = "host/leaving.rs"]
mod host_leaving;
#[path = "host/permissions.rs"]
mod host_permissions;
#[path = "host/check.rs"]
mod host_check;
#[path = "host/thinking.rs"]
mod host_thinking;
