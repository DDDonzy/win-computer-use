use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set"));
    let lock_path = manifest_dir.join("Cargo.lock");
    println!("cargo:rerun-if-changed={}", lock_path.display());

    let lock_contents = fs::read_to_string(&lock_path)
        .unwrap_or_else(|e| panic!("Failed to read {}: {e}", lock_path.display()));

    let rp_version = extract_package_version(&lock_contents, "rustpython-vm")
        .expect("Failed to locate package 'rustpython-vm' version in Cargo.lock");

    println!("cargo:rustc-env=RUSTPYTHON_VERSION={rp_version}");
}

fn extract_package_version(lock_toml: &str, target_name: &str) -> Option<String> {
    let mut in_package = false;
    let mut current_name: Option<String> = None;
    let mut current_version: Option<String> = None;

    for raw_line in lock_toml.lines() {
        let line = raw_line.trim();
        if line == "[[package]]" {
            if in_package
                && current_name.as_deref() == Some(target_name)
                && let Some(v) = current_version
            {
                return Some(v);
            }
            in_package = true;
            current_name = None;
            current_version = None;
            continue;
        }
        if !in_package {
            continue;
        }
        if let Some(rest) = line.strip_prefix("name = ") {
            current_name = parse_toml_string(rest);
        } else if let Some(rest) = line.strip_prefix("version = ") {
            current_version = parse_toml_string(rest);
        }
    }

    if in_package && current_name.as_deref() == Some(target_name) {
        return current_version;
    }
    None
}

fn parse_toml_string(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .map(str::to_string)
}
