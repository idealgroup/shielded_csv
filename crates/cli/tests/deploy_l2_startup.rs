//! Check deploy recovery against files emitted by the real node startup path.
//! Handwritten deployment fixtures cannot detect a newly added startup file,
//! publisher-index schema change, or ledger checkpoint format bump.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use glass_core::claim::sigil::PublisherKey;
use glass_core::validator::ValidatorKey;
use secp256k1::SecretKey;

const TIMEOUT: Duration = Duration::from_secs(20);

fn wait_bounded(child: &mut Child) -> Option<ExitStatus> {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = child.try_wait().expect("poll child process") {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Startup {
    root: PathBuf,
    config_dir: PathBuf,
    node_dir: PathBuf,
    child: Child,
}

impl Startup {
    fn run(origin: u32) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "glass-deploy-startup-{}-{origin}-{nonce}",
            std::process::id()
        ));
        let config_dir = root.join("config");
        let node_dir = root.join("node");
        fs::create_dir_all(config_dir.join("l2-config-pending")).unwrap();
        fs::create_dir_all(&node_dir).unwrap();
        let publisher_secret = SecretKey::from_slice(&[9; 32]).unwrap();
        let validator_secret = SecretKey::from_slice(&[5; 32]).unwrap();
        let mut config = include_str!("../../../deploy/glass_coins_l2.toml")
            .replace("da = \"mutinynet\"", "da = \"memory\"")
            .replace(
                "scan_start_height = 0",
                &format!("scan_start_height = {origin}"),
            )
            .replace(
                "L2_PUBLISHER_PUBKEY",
                &hex::encode(PublisherKey::new(publisher_secret).public().to_bytes()),
            )
            .replace(
                "L2_VALIDATOR_PUBKEY",
                &ValidatorKey::new(validator_secret).public().to_string(),
            )
            .replace("[courier]\nenable = true", "[courier]\nenable = false")
            .replace("[explorer]\nenable = true", "[explorer]\nenable = false");
        for role in ["publisher", "vrpc", "archive", "courier"] {
            config = config.replace(
                &format!("data_dir = \"/var/lib/glasscoins/node-l2/{role}\""),
                &format!(
                    "data_dir = {}",
                    serde_json::to_string(&node_dir.join(role)).unwrap()
                ),
            );
        }
        // After a valid origin, fail at service binding only after the actual
        // shared archival ledger and publisher have opened and checkpointed.
        // This is deterministic and needs neither a free port nor a live DA.
        config = config
            .lines()
            .map(|line| {
                if line.starts_with("addr = ") {
                    "addr = \"127.0.0.1:65536\""
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let path = config_dir.join("glass_coins_l2.toml");
        fs::write(&path, config).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_glass"))
            .args(["node", "--config"])
            .arg(&path)
            .env(
                "GLASS_PUBLISHER_SECRET",
                hex::encode(publisher_secret.secret_bytes()),
            )
            .env(
                "GLASS_VALIDATOR_SECRET",
                hex::encode(validator_secret.secret_bytes()),
            )
            .env_remove("GLASS_DA_SECRET")
            .stdin(Stdio::null())
            .stdout(File::create(root.join("stdout")).unwrap())
            .stderr(File::create(root.join("stderr")).unwrap())
            .spawn()
            .expect("run the real glass node binary");
        let mut startup = Self {
            root,
            config_dir,
            node_dir,
            child,
        };
        let status = wait_bounded(&mut startup.child);
        assert!(
            status.is_some(),
            "node startup timed out\n{}",
            startup.diagnostics()
        );
        assert!(
            !status.unwrap().success(),
            "expected bounded startup failure\n{}",
            startup.diagnostics()
        );
        startup
    }

    fn diagnostics(&self) -> String {
        fn files(root: &Path, directory: &Path, entries: &mut Vec<String>) {
            let Ok(paths) = fs::read_dir(directory) else {
                return;
            };
            for path in paths {
                let path = path.unwrap().path();
                let metadata = fs::metadata(&path).unwrap();
                if metadata.is_dir() {
                    entries.push(format!("{}/", path.strip_prefix(root).unwrap().display()));
                    files(root, &path, entries);
                } else {
                    entries.push(format!(
                        "{}: {} bytes",
                        path.strip_prefix(root).unwrap().display(),
                        metadata.len()
                    ));
                }
            }
        }
        let mut entries = Vec::new();
        files(&self.node_dir, &self.node_dir, &mut entries);
        entries.sort();
        format!(
            "node stdout:\n{}\nnode stderr:\n{}\ngenerated files:\n{}",
            fs::read_to_string(self.root.join("stdout")).unwrap(),
            fs::read_to_string(self.root.join("stderr")).unwrap(),
            entries.join("\n")
        )
    }

    fn file_bytes(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn collect(root: &Path, directory: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    collect(root, &path, files);
                } else {
                    files.insert(
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        fs::read(path).unwrap(),
                    );
                }
            }
        }
        let mut files = BTreeMap::new();
        collect(&self.node_dir, &self.node_dir, &mut files);
        files
    }

    fn check_recovery(&self, expected: i32) {
        let before = self.file_bytes();
        let checker =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/check-l2-uncommitted.py");
        for stdin_script in [false, true] {
            let mut command = Command::new("python3");
            if stdin_script {
                command.arg("-");
            } else {
                command.arg(&checker);
            }
            let mut child = command
                .arg(&self.config_dir)
                .arg(&self.node_dir)
                .stdin(if stdin_script {
                    Stdio::piped()
                } else {
                    Stdio::null()
                })
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("python3 is required by deployment and this regression test");
            if stdin_script {
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(&fs::read(&checker).unwrap())
                    .unwrap();
            }
            if wait_bounded(&mut child).is_none() {
                let _ = child.kill();
                let _ = child.wait();
                panic!("checker timed out\n{}", self.diagnostics());
            }
            let output = child.wait_with_output().unwrap();
            assert!(
                self.file_bytes() == before,
                "checker changed real node files (stdin={stdin_script})\n{}",
                self.diagnostics()
            );
            assert_eq!(
                output.status.code(),
                Some(expected),
                "checker stdin={stdin_script}\nstdout: {}\nstderr: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
                self.diagnostics()
            );
        }
    }
}

impl Drop for Startup {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn recovery_accepts_real_failed_startup_before_scan_checkpoint() {
    let startup = Startup::run(1);
    let stderr = fs::read_to_string(startup.root.join("stderr")).unwrap();
    assert!(
        stderr.contains("beyond the next DA block"),
        "{}",
        startup.diagnostics()
    );
    assert!(
        startup
            .node_dir
            .join("archive/publisher-index.sqlite")
            .exists(),
        "{}",
        startup.diagnostics()
    );
    assert!(
        !startup.node_dir.join("archive/state.bin").exists(),
        "{}",
        startup.diagnostics()
    );
    startup.check_recovery(0);
}

#[test]
fn recovery_accepts_real_genesis_checkpoint_and_refuses_an_unknown_file() {
    let startup = Startup::run(0);
    let stdout = fs::read_to_string(startup.root.join("stdout")).unwrap();
    assert!(
        stdout.contains("publisher listening"),
        "{}",
        startup.diagnostics()
    );
    assert!(
        startup
            .node_dir
            .join("archive/publisher-index.sqlite")
            .exists(),
        "{}",
        startup.diagnostics()
    );
    assert!(
        startup.node_dir.join("archive/state.bin").exists(),
        "{}",
        startup.diagnostics()
    );
    startup.check_recovery(0);
    fs::write(
        startup.node_dir.join("archive/unknown-startup-file"),
        b"unknown",
    )
    .unwrap();
    startup.check_recovery(1);
}
