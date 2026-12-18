//! `glass faucet network`, run as a child process. It has a test file of its
//! own because a process being started briefly holds a copy of every file
//! its parent has open: beside the faucet tests it kept their `faucet.lock`
//! held after the faucet had closed it.

/// `glass faucet network` prints the identity of the network the main
/// demo's config names, opening no wallet: the same on every run, and
/// another under another nonce or marker, as the deploy that compares it
/// with the host's record needs (deploy/install-node.sh). The config's
/// validator key is a placeholder until one is made; a test key stands in
/// for it, which the L1-sequenced identity does not cover.
#[test]
fn faucet_network_prints_the_configs_network_identity() {
    let dir = std::env::temp_dir().join(format!("glass-faucet-network-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let template = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/glass_coins.toml"),
    )
    .unwrap();
    // The faucet loads the network's prover, so the config's MORPS
    // directory must be the one its `morps_key` names.
    let keys = dir.join("morps-keys.bin");
    let keygen = std::process::Command::new(env!("CARGO_BIN_EXE_glass"))
        .args(["morps", "keygen"])
        .arg(&keys)
        .output()
        .unwrap();
    assert!(keygen.status.success());
    let family = String::from_utf8(keygen.stdout).unwrap();
    assert!(template.contains(&format!("morps_key = \"{}\"", family.trim_end())));
    let config = template
        .replace("/etc/glasscoins/morps-keys.bin", keys.to_str().unwrap())
        .replace("/var/lib/glasscoins/", &format!("{}/", dir.display()))
        .replace(
            "\"VALIDATOR_SERVICE_KEY\"",
            &format!(
                "\"{}\"",
                hex::encode(
                    glass_core::testing::test_service_key(5)
                        .public_key()
                        .to_bytes()
                )
            ),
        );
    let identity = |config: &str| {
        let path = dir.join("glass_coins.toml");
        std::fs::write(&path, config).unwrap();
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_glass"))
            .args(["faucet", "--config"])
            .arg(&path)
            .arg("network")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let printed = String::from_utf8(out.stdout).unwrap();
        let printed = printed.trim_end().to_string();
        assert!(printed.len() == 64 && printed.bytes().all(|b| b.is_ascii_hexdigit()));
        printed
    };
    let main = identity(&config);
    assert_eq!(identity(&config), main);
    let nonce = config
        .lines()
        .find(|line| line.starts_with("nonce = "))
        .unwrap();
    let other_nonce = config.replace(nonce, &format!("nonce = \"{}\"", "11".repeat(32)));
    assert_ne!(identity(&other_nonce), main);
    let other_marker = config.replace("marker = \"5c07\"", "marker = \"5c08\"");
    assert_ne!(identity(&other_marker), main);
    // Nothing was made: no wallet, no faucet directory.
    assert!(!dir.join("faucet").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}
