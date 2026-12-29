// SPDX-License-Identifier: AGPL-3.0-or-later

use crate::Config;

/// Watch alerts and the watch editor's note both ask this: Cloud always sends,
/// a self-hosted or personal server only with its own SMTP server.
#[test]
fn email_can_be_sent_from_cloud_or_with_smtp_configured() {
    let mut config = Config::test_config();
    assert!(config.can_send_email());
    config.self_hosted = true;
    assert!(!config.can_send_email());
    config.smtp_configured = true;
    assert!(config.can_send_email());
}
