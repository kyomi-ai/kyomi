// SPDX-License-Identifier: AGPL-3.0-or-later

//! Failed-login records and security alerts, on SQLite and on Postgres, with a
//! real Slack receiver and a real STARTTLS mail receiver.

mod account_limit;
mod alerts;
mod recording;
mod support;
