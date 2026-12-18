use std::path::PathBuf;
use std::sync::Arc;

use glass_core::ledger::StateRoot;
use glass_core::parameters::NetworkId;
use glass_core::testing::{TEST_SERVICE_LEAVES, validator_key, validator_key_with};
use glass_core::validator::{Checkpoint, Checkpoints, Duties, RootError, ValidatorKey};
use glass_core::xmss::SignError;

use super::*;

/// A fresh directory for one test.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("glass-leaf-store-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join("roots.leaves")
}

fn roots() -> Range<u64> {
    Duties::of(TEST_SERVICE_LEAVES).unwrap().roots
}

/// Test validator 5 over the duties' stores beside the roots store at
/// `path` ([`duty_stores`]).
fn key_at(path: &Path) -> io::Result<ValidatorKey> {
    let duties = Duties::of(TEST_SERVICE_LEAVES).unwrap();
    let stores = duty_stores(
        path.parent().unwrap(),
        &validator_key(5).service_key(),
        &duties,
    )?;
    Ok(validator_key_with(5, stores))
}

fn sign(key: &ValidatorKey, byte: u8) -> Result<u32, SignError<io::Error>> {
    let network = NetworkId::unbound();
    key.attest_for_testing(&network, StateRoot([byte; 32]))
        .map(|signed| signed.signature.leaf())
}

/// The store reloads on restart: a root signed before keeps its leaf and
/// bytes, and the next new root takes the next leaf, never an earlier one.
#[test]
fn a_restart_reloads_and_never_rewinds() {
    let path = scratch("restart");
    let key = key_at(&path).unwrap();
    assert_eq!((sign(&key, 1).unwrap(), sign(&key, 2).unwrap()), (0, 1));
    assert_eq!(sign(&key, 1).unwrap(), 0);
    let before = key
        .attest_for_testing(&NetworkId::unbound(), StateRoot([2; 32]))
        .unwrap();
    drop(key);
    let key = key_at(&path).unwrap();
    let after = key
        .attest_for_testing(&NetworkId::unbound(), StateRoot([2; 32]))
        .unwrap();
    assert_eq!(after, before);
    assert_eq!(sign(&key, 3).unwrap(), 2);
}

/// A torn final record burns its leaf: the next root skips it, and the
/// burn is itself recorded, so a second restart does not rewind to it.
#[test]
fn a_torn_record_burns_its_leaf() {
    let path = scratch("torn");
    let key = key_at(&path).unwrap();
    assert_eq!(sign(&key, 1).unwrap(), 0);
    drop(key);
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(&[1, 0, 0, 0, 9, 9]).unwrap();
    drop(file);
    let key = key_at(&path).unwrap();
    assert_eq!(sign(&key, 2).unwrap(), 2, "leaf 1 is burnt");
    drop(key);
    let key = key_at(&path).unwrap();
    assert_eq!(sign(&key, 3).unwrap(), 3);
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        (HEADER + 4 * RECORD) as u64
    );
}

/// Checkpoints survive a restart, the last of each network current; a torn
/// final record is cut, and the file is the key's alone and locked.
#[test]
fn checkpoints_survive_a_restart_and_a_torn_record() {
    let path = scratch("checkpoints").with_file_name(CHECKPOINT_FILE);
    let key = validator_key(5).service_key();
    let (a, b) = (NetworkId([1; 32]), NetworkId([2; 32]));
    let at = |n, byte| Checkpoint {
        n,
        message: [byte; 32],
    };
    let mut store = FileCheckpoints::open(&path, &key).unwrap();
    assert_eq!(store.get(&a), None);
    store.set(&a, at(3, 1)).unwrap();
    store.set(&b, at(4, 2)).unwrap();
    store.set(&a, at(9, 3)).unwrap();
    assert_eq!(
        FileCheckpoints::open(&path, &key).unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
    drop(store);

    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(&[2; 40]).unwrap();
    drop(file);
    let store = FileCheckpoints::open(&path, &key).unwrap();
    assert_eq!(
        (store.get(&a), store.get(&b)),
        (Some(at(9, 3)), Some(at(4, 2)))
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().len(),
        (40 + 3 * CHECKPOINT_RECORD) as u64
    );
    drop(store);
    let other = FileCheckpoints::open(&path, &validator_key(6).service_key());
    assert_eq!(other.unwrap_err().kind(), io::ErrorKind::InvalidData);
}

/// A second store over the same file is refused while the first is open,
/// in this process as in another; a store of another key or range is
/// refused too.
#[test]
fn a_second_signer_is_refused() {
    let path = scratch("lock");
    let key = Arc::new(key_at(&path).unwrap());
    let second = key_at(&path).err().unwrap();
    assert_eq!(second.kind(), io::ErrorKind::WouldBlock);
    assert_eq!(sign(&key, 1).unwrap(), 0);
    drop(key);
    let other = FileLeafStore::open(&path, &validator_key(6).service_key(), roots());
    assert_eq!(other.unwrap_err().kind(), io::ErrorKind::InvalidData);
    let range = FileLeafStore::open(&path, &validator_key(5).service_key(), 0..8);
    assert_eq!(range.unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert!(key_at(&path).is_ok());
}

/// The root range runs out with a typed refusal that survives a restart;
/// the store never holds a leaf of the blocks' or receipts' ranges.
#[test]
fn the_root_range_is_exhausted_alone() {
    let path = scratch("exhaust");
    let key = key_at(&path).unwrap();
    let roots = roots();
    for byte in 0..roots.end as u8 {
        assert_eq!(u64::from(sign(&key, byte).unwrap()), u64::from(byte));
    }
    assert!(matches!(sign(&key, 200), Err(SignError::Exhausted)));
    drop(key);
    let key = key_at(&path).unwrap();
    assert!(matches!(sign(&key, 200), Err(SignError::Exhausted)));
    let duties = Duties::of(TEST_SERVICE_LEAVES).unwrap();
    assert_eq!(duties.roots.end, duties.blocks.start);
    // A root the ledger never had is refused before any leaf is touched.
    let ledger = glass_core::ledger::Ledger::<glass_core::ledger::Pruned>::new_for_testing(
        glass_core::ledger::LedgerConfig::new(4),
    );
    assert!(matches!(
        key.attest(&ledger, &StateRoot([7; 32])),
        Err(RootError::Unknown)
    ));
}

/// A block re-served at its ordinal after a restart is the same leaf and
/// the same bytes; another block at that ordinal is refused, and the next
/// ordinal takes the next leaf (#318, "Signing state").
#[test]
fn a_block_is_signed_once_at_its_ordinal_across_a_restart() {
    let path = scratch("blocks");
    let network = NetworkId::unbound();
    let block = |key: &ValidatorKey, ordinal, byte| {
        key.sign_block_for_testing(&network, ordinal, &[], &StateRoot([byte; 32]))
    };
    let key = key_at(&path).unwrap();
    let first = block(&key, 1, 1).unwrap();
    drop(key);
    let key = key_at(&path).unwrap();
    let again = block(&key, 1, 1).unwrap();
    assert_eq!(again.to_bytes(), first.to_bytes());
    assert!(glass_core::validator::verify_block(
        &key.service_key(),
        &network,
        1,
        &[],
        &StateRoot([1; 32]),
        &again
    ));
    assert!(matches!(block(&key, 1, 2), Err(SignError::Taken)));
    let next = block(&key, 2, 2).unwrap();
    assert_eq!(next.leaf(), first.leaf() + 1);
    assert_eq!(
        u64::from(first.leaf()),
        Duties::of(TEST_SERVICE_LEAVES).unwrap().blocks.start
    );
}

/// A receipt's pair `(d, t)` is one leaf across a restart; a second pair
/// under the same nullifier's `d` takes another. Once the receipts range
/// is used up, receipts are refused while blocks and roots still sign.
#[test]
fn receipts_survive_a_restart_and_run_out_alone() {
    let path = scratch("receipts");
    let key = key_at(&path).unwrap();
    let first = key.receipt(&[1; 32], &[1; 16]).unwrap();
    drop(key);
    let key = key_at(&path).unwrap();
    assert_eq!(
        key.receipt(&[1; 32], &[1; 16]).unwrap().to_bytes(),
        first.to_bytes()
    );
    let receipts = Duties::of(TEST_SERVICE_LEAVES).unwrap().receipts;
    for i in 1..receipts.end - receipts.start {
        let mut t = [0xaa; 16];
        t[..8].copy_from_slice(&i.to_le_bytes());
        key.receipt(&[1; 32], &t).unwrap();
    }
    assert!(matches!(
        key.receipt(&[1; 32], &[0xff; 16]),
        Err(SignError::Exhausted)
    ));
    assert_eq!(sign(&key, 1).unwrap(), 0);
    key.sign_block_for_testing(&NetworkId::unbound(), 1, &[], &StateRoot([1; 32]))
        .unwrap();
}

/// The key file round-trips, readable by its owner alone; an existing file
/// is never overwritten; other bytes are refused.
#[test]
fn the_key_file_round_trips() {
    let dir = scratch("keyfile").with_file_name("");
    let path = dir.join("service.key");
    let key = glass_core::xmss::SecretKey::sparse_for_testing(5, 0..4).unwrap();
    write_key_file(&path, &key).unwrap();
    let read = read_key_file(&path).unwrap();
    assert_eq!(
        (read.public_key(), read.active()),
        (key.public_key(), key.active())
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    assert_eq!(
        write_key_file(&path, &key).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    std::fs::write(&path, b"GLXSKEY1garbage").unwrap();
    assert_eq!(
        read_key_file(&path).err().map(|e| e.kind()),
        Some(io::ErrorKind::InvalidData)
    );
}

/// A bottom subtree written to its cache file loads into the key read back
/// on restart, which then holds it without building; a torn file, a
/// leftover temporary file, another key's subtree or another subtree under
/// the index is not loaded.
#[test]
fn a_subtree_cache_file_round_trips_and_a_torn_or_foreign_one_is_not_loaded() {
    type Key = xmss::ServiceSecretKey<4>;
    let dir = scratch("subtree").parent().unwrap().to_path_buf();
    let key = Key::generate(&[7; 32], 0..16).unwrap();
    let restarted = || Key::from_bytes(&key.to_bytes()).unwrap();
    let bytes = key.subtree(1).unwrap();
    write_subtree(&dir, 1, &bytes).unwrap();
    let back = restarted();
    assert!(load_subtree(&dir, &back, 1));
    assert_eq!(back.subtree(1).unwrap(), bytes);
    assert_eq!(back.builds_for_testing(), 0);

    let path = subtree_path(&dir, 1);
    let file = std::fs::read(&path).unwrap();
    std::fs::write(&path, &file[..file.len() - 1]).unwrap();
    assert!(!load_subtree(&dir, &restarted(), 1));
    std::fs::rename(&path, path.with_extension("tmp")).unwrap();
    assert!(!load_subtree(&dir, &restarted(), 1));
    let foreign = Key::generate(&[8; 32], 0..16).unwrap();
    write_subtree(&dir, 1, &foreign.subtree(1).unwrap()).unwrap();
    assert!(!load_subtree(&dir, &restarted(), 1));
    write_subtree(&dir, 2, &bytes).unwrap();
    assert!(!load_subtree(&dir, &restarted(), 2));

    let rebuilt = restarted();
    assert!(!load_subtree(&dir, &rebuilt, 1));
    assert_eq!(rebuilt.subtree(1).unwrap(), bytes);
    assert_eq!(rebuilt.builds_for_testing(), 1);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Test validator 5 over [`key_file_stores`] in `dir/leaves`, for a key
/// file at `dir/service.key` (only its marker is touched).
fn key_with_marker(dir: &Path) -> io::Result<ValidatorKey> {
    let duties = Duties::of(TEST_SERVICE_LEAVES).unwrap();
    let stores = key_file_stores(
        &dir.join("service.key"),
        &dir.join("leaves"),
        &validator_key(5).service_key(),
        &duties,
    )?;
    Ok(validator_key_with(5, stores))
}

/// A key that keeps checkpoints refuses to start without its checkpoint
/// file; one whose marker predates checkpoints has the file created once,
/// and from then on requires it.
#[test]
fn a_lost_checkpoint_file_refuses_and_an_old_marker_upgrades_once() {
    let dir = scratch("checkpoint-marker").parent().unwrap().to_path_buf();
    let marker = used_marker(&dir.join("service.key"));
    let checkpoints = dir.join("leaves").join(CHECKPOINT_FILE);
    drop(key_with_marker(&dir).unwrap());
    assert!(checkpoints.is_file());

    std::fs::remove_file(&checkpoints).unwrap();
    let refused = key_with_marker(&dir).err().unwrap();
    assert_eq!(refused.kind(), io::ErrorKind::NotFound);
    assert!(refused.to_string().contains(CHECKPOINT_FILE), "{refused}");
    assert!(!checkpoints.exists());

    std::fs::write(&marker, USED_BEFORE_CHECKPOINTS).unwrap();
    drop(key_with_marker(&dir).unwrap());
    assert!(checkpoints.is_file());
    assert_eq!(std::fs::read(&marker).unwrap(), USED_MAGIC);
    std::fs::remove_file(&checkpoints).unwrap();
    assert_eq!(
        key_with_marker(&dir).err().unwrap().kind(),
        io::ErrorKind::NotFound
    );

    std::fs::write(&marker, b"GLXUSEDX").unwrap();
    assert_eq!(
        key_with_marker(&dir).err().unwrap().kind(),
        io::ErrorKind::InvalidData
    );
    std::fs::remove_dir_all(dir).unwrap();
}

/// The first start writes the used marker before the stores, and a restart
/// after signing reloads them and never rewinds. Once the marker exists, a
/// missing store, or a data directory replaced by an empty one, is refused
/// and not created; a marker that cannot be written refuses too.
#[test]
fn a_key_that_has_signed_refuses_missing_stores() {
    let dir = scratch("used").parent().unwrap().to_path_buf();
    let marker = used_marker(&dir.join("service.key"));
    assert_eq!(marker, dir.join("service.key.used"));
    let key = key_with_marker(&dir).unwrap();
    assert_eq!(std::fs::read(&marker).unwrap(), USED_MAGIC);
    for name in LEAF_FILES {
        assert!(dir.join("leaves").join(name).is_file(), "{name}");
    }
    assert_eq!((sign(&key, 1).unwrap(), sign(&key, 2).unwrap()), (0, 1));
    drop(key);
    let key = key_with_marker(&dir).unwrap();
    assert_eq!(sign(&key, 2).unwrap(), 1);
    assert_eq!(sign(&key, 3).unwrap(), 2);
    drop(key);

    let blocks = dir.join("leaves/blocks.leaves");
    std::fs::remove_file(&blocks).unwrap();
    let refused = key_with_marker(&dir).err().unwrap();
    assert_eq!(refused.kind(), io::ErrorKind::NotFound);
    assert!(refused.to_string().contains("blocks.leaves"), "{refused}");
    assert!(!blocks.exists());

    std::fs::remove_dir_all(dir.join("leaves")).unwrap();
    std::fs::create_dir(dir.join("leaves")).unwrap();
    let refused = key_with_marker(&dir).err().unwrap();
    assert_eq!(refused.kind(), io::ErrorKind::NotFound);
    assert_eq!(std::fs::read_dir(dir.join("leaves")).unwrap().count(), 0);

    let nowhere = dir.join("no-such-directory");
    assert!(
        key_with_marker(&nowhere)
            .err()
            .unwrap()
            .to_string()
            .contains("cannot write")
    );
    assert!(!nowhere.exists());
    std::fs::remove_dir_all(dir).unwrap();
}
