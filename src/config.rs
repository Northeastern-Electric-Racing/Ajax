//! Loads the ECU configuration that build.rs checked and generated from ecus.json.

use ajax_config::types::{ConfigFile, EcuDefinition, McuDefinition};
use anyhow::{Context, Result};

// Defines `built_in()`, which returns the config from ecus.json.
include!(concat!(env!("OUT_DIR"), "/generated_config.rs"));

/// Returns the ECU and its MCU; build.rs guarantees the MCU exists.
pub fn select_ecu(config: &ConfigFile, name: &str) -> Result<(EcuDefinition, McuDefinition)> {
    let ecu = config
        .ecus
        .get(&name.to_ascii_lowercase())
        .cloned()
        .with_context(|| {
            format!(
                "ECU '{name}' not found; choose: {}",
                config.ecus.keys().cloned().collect::<Vec<_>>().join(", ")
            )
        })?;
    let mcu = config.mcus[&ecu.mcu];
    Ok((ecu, mcu))
}
