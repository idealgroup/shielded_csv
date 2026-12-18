//! `ledger_start_permit`: a node starts a new ledger only under a permit
//! naming its network's nonce, and consumes the permit once the new
//! ledger's first checkpoint is durable.

use super::*;
use shielded_csv_core::testing::{test_publisher, validator_key};

const NONCE: [u8; 32] = [0xab; 32];

/// A node over a vRPC ledger in `<root>/ledger`, its permit at
/// `<root>/permit`, under the nonce [`NONCE`].
struct Fixture {
    root: PathBuf,
    dir: PathBuf,
    permit: PathBuf,
    settings: Settings,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!(
            "shielded-csv-ledger-start-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let (dir, permit) = (root.join("ledger"), root.join("permit"));
        let settings = settings(Some(dir.clone()), Some(permit.clone()));
        Self {
            root,
            dir,
            permit,
            settings,
        }
    }

    fn write_permit(&self, content: impl AsRef<[u8]>) {
        std::fs::write(&self.permit, content).unwrap();
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn settings(data_dir: Option<PathBuf>, permit: Option<PathBuf>) -> Settings {
    Settings {
        da: "memory".into(),
        consensus: Consensus::new(8, 8).with_nonce(NONCE),
        publisher_key: Some(test_publisher().public()),
        validator_pubkey: None,
        secret: None,
        unbound_for_testing: true,
        marker: "",
        carrier: Carrier::Annex,
        scan_start_height: None,
        genesis_deposit: None,
        ledger_start_permit: permit,
        publisher: None,
        vrpc: Some(VrpcSettings {
            addr: String::new(),
            retention: 16,
            data_dir,
        }),
        archive: None,
        courier: None,
        validator: Some(ValidatorSettings {
            addr: String::new(),
            key: std::sync::Arc::new(validator_key(5)),
        }),
        validator_relay: None,
        explorer: None,
        bridge: None,
        bitcoind: crate::da::network::RpcConfig::new("http://127.0.0.1:18443"),
    }
}

/// What `run` does up to serving: check the start, open the services, and
/// start the scan, consuming a permit.
async fn start(settings: &Settings, da: &MemoryDa) -> anyhow::Result<Services<MemoryDa>> {
    let ledger_start = check_ledger_start(settings)?;
    let services = build_services(settings, da.clone(), &ledger_start)?;
    start_ledger(&services, da, &ledger_start).await?;
    Ok(services)
}

fn checkpointed(dir: &std::path::Path) -> bool {
    dir.join("state.bin").exists()
}

/// A refusal that exits with the no-ledger status, naming the directory
/// and the permit.
fn assert_refused(error: &anyhow::Error, fixture: &Fixture, problem: &str) {
    assert_eq!(startup_exit_status(error), Some(EXIT_NO_LEDGER), "{error}");
    let message = error.to_string();
    assert!(message.contains("has no checkpoint"), "{message}");
    assert!(message.contains(&fixture.dir.display().to_string()));
    assert!(message.contains(&fixture.permit.display().to_string()));
    assert!(message.contains(problem), "{message}");
    assert!(message.contains("new nonce"), "{message}");
}

#[tokio::test]
async fn without_the_key_a_fresh_directory_starts_as_before() {
    let mut fixture = Fixture::new("unset");
    fixture.settings.ledger_start_permit = None;
    assert_eq!(
        check_ledger_start(&fixture.settings).unwrap(),
        LedgerStart::Unguarded
    );
    let da = MemoryDa::default();
    let services = start(&fixture.settings, &da).await.unwrap();
    assert!(checkpointed(&fixture.dir));
    drop(services);
    // Unguarded, a lost ledger starts over too.
    std::fs::remove_dir_all(&fixture.dir).unwrap();
    start(&fixture.settings, &da).await.unwrap();
    assert!(checkpointed(&fixture.dir));
}

#[test]
fn a_fresh_directory_without_a_permit_is_refused_before_anything_is_written() {
    let fixture = Fixture::new("no-permit");
    let error = check_ledger_start(&fixture.settings).unwrap_err();
    assert_refused(&error, &fixture, "is missing");
    assert!(!fixture.dir.exists());
}

#[test]
fn a_permit_naming_no_nonce_or_another_is_refused_and_left_alone() {
    let fixture = Fixture::new("wrong-permit");
    for (content, problem) in [
        (hex::encode([8; 32]), "names another nonce"),
        // Only lower-case hex names the nonce.
        (hex::encode(NONCE).to_uppercase(), "does not hold a nonce"),
        (hex::encode(&NONCE[..31]), "does not hold a nonce"),
        ("start".to_string(), "does not hold a nonce"),
        (String::new(), "does not hold a nonce"),
    ] {
        fixture.write_permit(&content);
        let error = check_ledger_start(&fixture.settings).unwrap_err();
        assert_refused(&error, &fixture, problem);
        assert_eq!(std::fs::read_to_string(&fixture.permit).unwrap(), content);
        assert!(!fixture.dir.exists());
    }
    fixture.write_permit([0xff, 0xfe]);
    let error = check_ledger_start(&fixture.settings).unwrap_err();
    assert_refused(&error, &fixture, "does not hold a nonce");
    assert!(fixture.permit.exists());
}

#[tokio::test]
async fn a_permit_starts_one_ledger_and_is_consumed_by_its_checkpoint() {
    let fixture = Fixture::new("permitted");
    let da = MemoryDa::default();
    fixture.write_permit(format!("{}\n", hex::encode(NONCE)));
    assert_eq!(
        check_ledger_start(&fixture.settings).unwrap(),
        LedgerStart::Permitted(fixture.permit.clone())
    );
    let services = start(&fixture.settings, &da).await.unwrap();
    assert!(checkpointed(&fixture.dir));
    assert!(!fixture.permit.exists());
    drop(services);

    // The checkpoint resumes without a permit.
    assert_eq!(
        check_ledger_start(&fixture.settings).unwrap(),
        LedgerStart::Resumes
    );
    let services = start(&fixture.settings, &da).await.unwrap();
    drop(services);

    // The ledger is lost: the network is not started over.
    std::fs::remove_dir_all(&fixture.dir).unwrap();
    let error = start(&fixture.settings, &da).await.err().unwrap();
    assert_refused(&error, &fixture, "is missing");
    assert!(!fixture.dir.exists());
}

#[tokio::test]
async fn a_stale_permit_beside_a_checkpoint_is_removed_whatever_it_names() {
    let fixture = Fixture::new("stale");
    let da = MemoryDa::default();
    fixture.write_permit(hex::encode(NONCE));
    drop(start(&fixture.settings, &da).await.unwrap());
    // A crash between the checkpoint and the removal leaves the permit.
    for content in [hex::encode(NONCE), hex::encode([8; 32]), "junk".into()] {
        fixture.write_permit(content);
        assert_eq!(
            check_ledger_start(&fixture.settings).unwrap(),
            LedgerStart::Resumes
        );
        assert!(!fixture.permit.exists());
    }
    start(&fixture.settings, &da).await.unwrap();
}

#[tokio::test]
async fn a_standalone_archive_ledger_is_held_to_the_same_rule() {
    let mut fixture = Fixture::new("archive");
    fixture.settings.vrpc = None;
    fixture.settings.archive = Some(ArchiveSettings {
        addr: String::new(),
        data_dir: Some(fixture.dir.clone()),
        persist_snapshots: false,
    });
    let da = MemoryDa::default();
    let error = start(&fixture.settings, &da).await.err().unwrap();
    assert_refused(&error, &fixture, "is missing");
    assert!(!fixture.dir.exists());
    fixture.write_permit(hex::encode(NONCE));
    drop(start(&fixture.settings, &da).await.unwrap());
    assert!(checkpointed(&fixture.dir));
    assert!(!fixture.permit.exists());
    std::fs::remove_dir_all(&fixture.dir).unwrap();
    let error = start(&fixture.settings, &da).await.err().unwrap();
    assert_refused(&error, &fixture, "is missing");
}

#[test]
fn a_permit_without_a_ledger_on_disk_is_a_configuration_error() {
    let fixture = Fixture::new("no-dir");
    fixture.write_permit(hex::encode(NONCE));
    let error = check_ledger_start(&settings(None, Some(fixture.permit.clone()))).unwrap_err();
    assert_eq!(startup_exit_status(&error), None);
    assert!(
        error.to_string().contains("keeps no ledger on disk"),
        "{error}"
    );
    assert!(fixture.permit.exists());
}

/// A ledger lost after `check_ledger_start` decided to resume it: the open
/// that was to resume it requires the checkpoint itself, so it fails with
/// the no-ledger status and writes no checkpoint, rather than start a new
/// ledger under the same nonce.
async fn assert_lost_during_start_up_is_refused(fixture: &Fixture) {
    let da = MemoryDa::default();
    fixture.write_permit(hex::encode(NONCE));
    drop(start(&fixture.settings, &da).await.unwrap());
    assert!(checkpointed(&fixture.dir));

    let entries = |dir: &std::path::Path| {
        let mut names = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    let assert_lost = |error: anyhow::Error| {
        assert_eq!(startup_exit_status(&error), Some(EXIT_NO_LEDGER), "{error}");
        let message = error.to_string();
        assert!(message.contains("has no checkpoint"), "{message}");
        assert!(
            message.contains(&fixture.dir.display().to_string()),
            "{message}"
        );
        assert!(message.contains("lost during start-up"), "{message}");
        assert!(message.contains("new nonce"), "{message}");
    };

    // The whole directory goes between the decision and the open.
    let decision = check_ledger_start(&fixture.settings).unwrap();
    assert_eq!(decision, LedgerStart::Resumes);
    std::fs::remove_dir_all(&fixture.dir).unwrap();
    assert_lost(
        build_services(&fixture.settings, da.clone(), &decision)
            .err()
            .unwrap(),
    );
    assert!(!fixture.dir.exists());
    let error = check_ledger_start(&fixture.settings).unwrap_err();
    assert_refused(&error, fixture, "is missing");

    // Only the sidecar goes: the other files are left as they were.
    fixture.write_permit(hex::encode(NONCE));
    drop(start(&fixture.settings, &da).await.unwrap());
    let decision = check_ledger_start(&fixture.settings).unwrap();
    assert_eq!(decision, LedgerStart::Resumes);
    std::fs::remove_file(fixture.dir.join("state.bin")).unwrap();
    let files = entries(&fixture.dir);
    assert_lost(
        build_services(&fixture.settings, da.clone(), &decision)
            .err()
            .unwrap(),
    );
    assert_eq!(entries(&fixture.dir), files);
    assert!(!checkpointed(&fixture.dir));
    let error = check_ledger_start(&fixture.settings).unwrap_err();
    assert_refused(&error, fixture, "is missing");
}

#[tokio::test]
async fn a_ledger_lost_after_the_decision_to_resume_is_not_started_over() {
    assert_lost_during_start_up_is_refused(&Fixture::new("lost")).await;
}

#[tokio::test]
async fn a_standalone_archive_lost_after_the_decision_to_resume_is_not_started_over() {
    let mut fixture = Fixture::new("archive-lost");
    fixture.settings.vrpc = None;
    fixture.settings.archive = Some(ArchiveSettings {
        addr: String::new(),
        data_dir: Some(fixture.dir.clone()),
        persist_snapshots: false,
    });
    assert_lost_during_start_up_is_refused(&fixture).await;
}
