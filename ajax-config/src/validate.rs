//! Checks ecus.json.

use crate::types::ConfigFile;
use anyhow::{Context, Result, ensure};
use std::collections::HashSet;

/// Parses ecus.json and checks its platforms, ECU names, and CAN IDs.
pub fn validate_config(text: &str) -> Result<ConfigFile> {
    let config: ConfigFile = serde_json::from_str(text)?;
    for (name, platform) in &config.platforms {
        for (region, value) in [("flash", platform.flash), ("ram", platform.ram)] {
            ensure!(
                value.size > 0 && value.address.checked_add(value.size).is_some(),
                "invalid {region} region for platform {name}"
            );
        }
    }
    ensure!(!config.ecus.is_empty(), "configuration has no ECUs");
    ensure!(
        (1..=8).contains(&config.application_boot_request_data.len()),
        "application boot request must contain 1..8 bytes"
    );
    let mut ids = HashSet::new();
    for (name, ecu) in &config.ecus {
        ensure!(
            !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || b == b'-'
                    || b == b'_'),
            "invalid ECU name {name}; use lowercase letters, digits, hyphens, or underscores"
        );
        ensure!(
            config.platforms.contains_key(&ecu.platform),
            "unknown platform {} for {name}",
            ecu.platform
        );
        for id in [
            ecu.can.request_id,
            ecu.can.response_id,
            ecu.can.write_data_id,
            ecu.can.boot_request_id,
        ] {
            let value = id
                .to_frame_id()
                .with_context(|| format!("invalid CAN ID for {name}"))?;
            ensure!(
                ids.insert(value),
                "duplicate CAN ID {:#x} (is_ext={}) for {name}",
                id.id,
                id.is_ext
            );
        }
    }
    Ok(config)
}
