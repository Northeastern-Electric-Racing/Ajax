//! Loads the ECU configuration that build.rs checked and generated from ecus.json.

use ajax_config::types::{ConfigFile, EcuDefinition, PlatformDefinition};
use anyhow::{Context, Result};

// Defines `built_in()`, which returns the config from ecus.json.
include!(concat!(env!("OUT_DIR"), "/generated_config.rs"));

/// Returns the ECU and its platform; build.rs guarantees the platform exists.
pub fn select_ecu(config: &ConfigFile, name: &str) -> Result<(EcuDefinition, PlatformDefinition)> {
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
    let platform = config.platforms[&ecu.platform];
    Ok((ecu, platform))
}
