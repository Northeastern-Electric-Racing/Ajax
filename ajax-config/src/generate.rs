//! Generates the built-in config from the checked ecus.json.

use crate::types::{CanId, ConfigFile, Region};

/// Writes the checked config as a `built_in()` function that Ajax's config.rs includes.
pub fn generate_config(config: &ConfigFile) -> String {
    let region = |r: Region| {
        format!(
            "ajax_config::types::Region {{ address: {:#x}, size: {:#x} }}",
            r.address, r.size
        )
    };
    let id = |id: CanId| {
        format!(
            "ajax_config::types::CanId {{ id: {:#x}, is_ext: {} }}",
            id.id, id.is_ext
        )
    };
    let boot_request: Vec<String> = config
        .application_boot_request_data
        .iter()
        .map(|byte| format!("{byte:#04x}"))
        .collect();
    let platforms: String = config
        .platforms
        .iter()
        .map(|(name, platform)| {
            format!(
                "({name:?}.to_owned(), ajax_config::types::PlatformDefinition {{ flash: {}, ram: {} }}),\n",
                region(platform.flash),
                region(platform.ram)
            )
        })
        .collect();
    let ecus: String = config
        .ecus
        .iter()
        .map(|(name, ecu)| {
            format!(
                "({name:?}.to_owned(), ajax_config::types::EcuDefinition {{ platform: {:?}.to_owned(), can: ajax_config::types::CanConfig {{ request_id: {}, response_id: {}, write_data_id: {}, boot_request_id: {} }} }}),\n",
                ecu.platform,
                id(ecu.can.request_id),
                id(ecu.can.response_id),
                id(ecu.can.write_data_id),
                id(ecu.can.boot_request_id)
            )
        })
        .collect();
    format!(
        "pub fn built_in() -> ajax_config::types::ConfigFile {{
    ajax_config::types::ConfigFile {{
        application_boot_request_data: vec![{}],
        platforms: std::collections::BTreeMap::from([\n{platforms}]),
        ecus: std::collections::BTreeMap::from([\n{ecus}]),
    }}
}}
",
        boot_request.join(", ")
    )
}
