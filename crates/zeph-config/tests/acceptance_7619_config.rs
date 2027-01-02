// SPDX-FileCopyrightText: 2026 Andrei G <bug-ops>
// SPDX-License-Identifier: MIT OR Apache-2.0

//! Acceptance tests for #7619: the `[acp] network_auto_approve` key and its level type.

use zeph_config::migrate::MIGRATIONS;
use zeph_config::{AcpAutoApproveLevel, AcpConfig};

const LEVELS: [(AcpAutoApproveLevel, &str); 3] = [
    (AcpAutoApproveLevel::Suggest, "suggest"),
    (AcpAutoApproveLevel::AutoEdit, "auto-edit"),
    (AcpAutoApproveLevel::FullAuto, "full-auto"),
];

#[test]
fn acp_auto_approve_level_names_round_trip_and_order() {
    for (level, name) in LEVELS {
        assert_eq!(level.as_str(), name);
        assert_eq!(name.parse::<AcpAutoApproveLevel>().ok(), Some(level));
    }
    assert!("always".parse::<AcpAutoApproveLevel>().is_err());
    assert!(LEVELS.windows(2).all(|pair| pair[0].0 < pair[1].0));

    let absent: AcpConfig = toml::from_str("enabled = true\n").expect("parse");
    assert_eq!(absent.network_auto_approve, AcpAutoApproveLevel::Suggest);
    for (level, name) in LEVELS {
        let config: AcpConfig =
            toml::from_str(&format!("network_auto_approve = \"{name}\"\n")).expect("parse");
        assert_eq!(config.network_auto_approve, level);
    }
    assert!(toml::from_str::<AcpConfig>("network_auto_approve = \"always\"\n").is_err());
}

#[test]
fn migrations_add_network_auto_approve_once() {
    let migrate = |mut toml: String| {
        for migration in MIGRATIONS.iter() {
            toml = migration.apply(&toml).expect("migrate").output;
        }
        toml
    };
    let once = migrate("[acp]\nenabled = true\n".to_owned());
    assert_eq!(once.matches("network_auto_approve").count(), 1, "{once}");
    assert_eq!(migrate(once.clone()), once);
}
