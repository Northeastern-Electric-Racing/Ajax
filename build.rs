use ajax_config::{generate::generate_config, validate::validate_config};
use std::{env, fs, path::PathBuf, process};

fn main() {
    println!("cargo:rerun-if-changed=Odyssey-Definitions/can-bootloader/ecus.json");
    match validate_config(include_str!("Odyssey-Definitions/can-bootloader/ecus.json")) {
        Ok(config) => {
            let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR"));
            fs::write(out.join("generated_config.rs"), generate_config(&config))
                .expect("failed to write generated_config.rs");
        }
        Err(error) => {
            println!("\x1b[31;1mecus.json error:\x1b[0m {error:#}");
            process::exit(1);
        }
    }
}
