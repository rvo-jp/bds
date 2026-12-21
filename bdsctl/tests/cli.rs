use bdsctl::config::Config;
#[test]
fn config_defaults_are_generated_without_a_config_file_and_examples_only_override_discord() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_bdsctl"))
        .arg("--default-config")
        .current_dir(std::env::temp_dir())
        .output()
        .unwrap();
    assert!(output.status.success());
    let text = std::str::from_utf8(&output.stdout).unwrap();
    let settings: toml::Value = toml::from_str(text).unwrap();
    assert!(settings.get("paths").is_none());
    assert!(settings["server"].get("user").is_none());
    assert!(settings["server"].get("unit").is_none());
    let defaults: Config = toml::from_str(text).unwrap();
    defaults.validate().unwrap();
    let expected = serde_json::to_value(Config::default()).unwrap();
    assert_eq!(serde_json::to_value(defaults).unwrap(), expected);
    let example: Config = toml::from_str(include_str!("../assets/bds.toml.example")).unwrap();
    example.validate().unwrap();
    let example = serde_json::to_value(example).unwrap();
    for section in ["paths", "server", "maintenance"] {
        assert_eq!(example[section], expected[section]);
    }
    assert_eq!(example["discord"]["enabled"], true);
}

#[test]
fn production_settings_accept_legacy_defaults_but_reject_nonstandard_layout() {
    let directory =
        std::env::temp_dir().join(format!("bds-settings-{}", bdsctl::util::nonce().unwrap()));
    std::fs::create_dir(&directory).unwrap();
    let _cleanup = bdsctl::util::CleanupDir(directory.clone());
    let path = directory.join("config.toml");
    let mut c = Config::default();
    std::fs::write(&path, toml::to_string_pretty(&c).unwrap()).unwrap();
    Config::load(&path).unwrap();
    c.paths.store = directory.join("store");
    std::fs::write(&path, toml::to_string_pretty(&c).unwrap()).unwrap();
    assert!(Config::load(&path).is_err());
    Config::load_isolated(&path).unwrap();
}
