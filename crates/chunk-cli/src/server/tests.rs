use std::os::unix::fs::PermissionsExt as _;

use super::*;

#[test]
fn generated_settings_are_private_and_survive_edits() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join(".env");
    let mut settings = Settings::generate(&path).unwrap();
    settings.set("CHUNK_VERSION", "1.0.0");
    settings.set("COMPOSE_PROFILES", "gateway-a,https");
    settings.save().unwrap();
    assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    fs::write(&path, fs::read_to_string(&path).unwrap() + "# mine\nMY_SETTING=\"kept\"\n").unwrap();

    let mut settings = Settings::load(&path).unwrap();
    let token = settings.get("CHUNK_OPERATOR_TOKEN").unwrap().to_owned();
    assert!(token.len() > 64);
    assert_ne!(Some(token.as_str()), settings.get("CHUNK_GATEWAY_TOKEN"));
    assert_eq!(settings.gateways().unwrap(), ("gateway-a", "gateway-b"));
    settings.serve_with("gateway-b");
    settings.set("CHUNK_VERSION", "1.1.0");
    settings.save().unwrap();

    let settings = Settings::load(&path).unwrap();
    assert_eq!(settings.gateways().unwrap(), ("gateway-b", "gateway-a"));
    assert!(settings.profiles().any(|profile| profile == "https"));
    assert_eq!(settings.version().unwrap(), "1.1.0");
    assert_eq!(settings.get("CHUNK_OPERATOR_TOKEN"), Some(token.as_str()));
    assert_eq!(settings.get("MY_SETTING"), Some("kept"));
    assert!(fs::read_to_string(&path).unwrap().contains("# mine\n"));
}

#[test]
fn only_newer_or_equal_versions_replace_an_install() {
    let nightly = "0.1.0-nightly.20261228062300.gaaaaaaaaaaaa";
    assert!(refuse_downgrade(nightly, "0.1.0-nightly.20261229062300.g000000000000").is_ok());
    assert!(refuse_downgrade(nightly, "0.1.0").is_ok());
    assert!(refuse_downgrade(nightly, nightly).is_ok());
    assert!(refuse_downgrade("0.1.0", nightly).is_err());
}

#[test]
fn domains_are_checked_before_they_reach_the_settings() {
    assert_eq!(domain("Chunk.Example.com").as_deref(), Ok("chunk.example.com"));
    for invalid in ["localhost", "https://chunk.example.com", "chunk.example.com:443", "-a.example.com", "a..b"] {
        assert!(domain(invalid).is_err(), "{invalid}");
    }
}
