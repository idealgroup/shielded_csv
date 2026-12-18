//! The validator's durable files: each duty's [`LeafStore`], an append-only
//! file of the leaves its signer reserved under the rules of [`LeafStore`]
//! (#318, "Signing state"), opened by [`duty_stores`]; the secret key
//! file ([`write_key_file`], [`read_key_file`]); and the bottom-subtree
//! cache ([`write_subtree`], [`keep_subtrees`]).
//!
//! ```text
//! header  = "GLXLEAF2" ‖ service_id[32] ‖ start_le64 ‖ end_le64   // 56 bytes
//! record  = leaf_le32 ‖ slot[32] ‖ digest[32]                    // 68 bytes
//! ```
//!
//! ```text
//! checkpoints = "GLXCKPT1" ‖ service_id[32]                 // 40 bytes
//! record      = network[32] ‖ n_le64 ‖ root_digest[32]     // 72 bytes
//! ```
//!
//! `roots.checkpoints` ([`FileCheckpoints`]) holds the root duty's
//! checkpoint for each network, the last record of a network current; a
//! record is synced before the root it allows is signed, so a torn final
//! record allowed nothing and is cut on opening.
//!
//! Records name consecutive leaves from `start`, each with the slot its
//! statement fills and the digest signed. A record is written and synced
//! before its signature is made; the zero digest marks a burnt leaf.
//! A torn final record, whose leaf's use is uncertain, is burnt on opening:
//! cut to whole records, then a burn record for its leaf. The file is locked
//! while open, so a second store over it, in this process or another, is
//! refused.
//!
//! ```text
//! key file = "GLXSKEY1" ‖ ServiceSecretKey::to_bytes   // mode 0600
//! subtree  = "GLXSUBT1" ‖ ServiceSecretKey::subtree     // subtree-<index>
//! ```
//!
//! The key's first opening of stores writes `<key file>.used` beside the key
//! file ([`key_file_stores`]): from then on a missing store means its
//! leaves were lost, and the node refuses to start rather than create one
//! that would sign them again (docs/consensus.md, "The validator key"). A
//! marker of `GLXUSED2` requires `roots.checkpoints` too; one of
//! `GLXUSED1`, written before checkpoints, has it created once and is then
//! rewritten as `GLXUSED2`.
//!
//! A subtree file holds a bottom subtree's one-time public key hashes, public
//! values, so it needs no secrecy. It is written whole or not at all (a
//! synced temporary file renamed), and the key checks it against its own
//! root before holding it: a torn, corrupt or foreign file is rebuilt over
//! (docs/consensus.md, "The validator key").

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};
use std::time::Duration;

use glass_core::hash::Digest;
use glass_core::parameters::NetworkId;
use glass_core::validator::{Checkpoint, Checkpoints, Duties, DutyStores, ValidatorKey};
use glass_core::xmss::{self, LeafStore};

const MAGIC: &[u8; 8] = b"GLXLEAF2";
const HEADER: usize = 8 + 32 + 8 + 8;
const RECORD: usize = 4 + 32 + 32;
const BURNT: Digest = [0; 32];
const KEY_MAGIC: &[u8; 8] = b"GLXSKEY1";
const SUBTREE_MAGIC: &[u8; 8] = b"GLXSUBT1";
/// The used marker of a key whose root duty keeps [`FileCheckpoints`].
const USED_MAGIC: &[u8; 8] = b"GLXUSED2";
/// The used marker written before checkpoints: its key's checkpoint file
/// is created once, then the marker is rewritten as [`USED_MAGIC`].
const USED_BEFORE_CHECKPOINTS: &[u8; 8] = b"GLXUSED1";
const CHECKPOINT_MAGIC: &[u8; 8] = b"GLXCKPT1";
const CHECKPOINT_RECORD: usize = 32 + 8 + 32;
/// The root duty's checkpoints in `[validator] data_dir`.
const CHECKPOINT_FILE: &str = "roots.checkpoints";
/// The duties' store files in `[validator] data_dir`: roots, blocks, receipts.
const LEAF_FILES: [&str; 3] = ["roots.leaves", "blocks.leaves", "receipts.leaves"];
/// How often [`keep_subtrees`] looks for a subtree the duties will reach.
const SUBTREE_PASS: Duration = Duration::from_secs(10);

/// The three duties' stores of `key` under `dir`: `roots.leaves`,
/// `blocks.leaves` and `receipts.leaves`, each at its range of `duties`.
/// One file a duty keeps the ranges apart: a file names its range, and a
/// signer refuses a store's leaf outside its own.
pub fn duty_stores(dir: &Path, key: &xmss::PublicKey, duties: &Duties) -> io::Result<DutyStores> {
    let open = |name: &str, range: &Range<u64>| {
        FileLeafStore::open(&dir.join(name), key, range.clone())
            .map(|store| Box::new(store) as glass_core::validator::DutyStore)
    };
    let [roots, blocks, receipts] = LEAF_FILES;
    Ok(DutyStores {
        roots: open(roots, &duties.roots)?,
        blocks: open(blocks, &duties.blocks)?,
        receipts: open(receipts, &duties.receipts)?,
        checkpoints: Box::new(FileCheckpoints::open(&dir.join(CHECKPOINT_FILE), key)?),
    })
}

/// The marker that the key in the secret key file `key_file` has opened
/// leaf stores: `<key_file>.used`, beside it and sharing its fate.
pub fn used_marker(key_file: &Path) -> PathBuf {
    let mut name = key_file.as_os_str().to_owned();
    name.push(".used");
    PathBuf::from(name)
}

/// [`duty_stores`] under `dir` for the key in the secret key file
/// `key_file`. Its first call writes [`used_marker`] (synced with its
/// directory) before any store is opened; once the marker exists, a missing
/// store file is refused ([`io::ErrorKind::NotFound`]) and never created,
/// since a fresh store would sign its used leaves again, and so is a missing
/// checkpoint file unless the marker predates checkpoints. A marker that
/// cannot be written or read is refused too. A store rolled back to an
/// older copy is not caught.
pub fn key_file_stores(
    key_file: &Path,
    dir: &Path,
    key: &xmss::PublicKey,
    duties: &Duties,
) -> io::Result<DutyStores> {
    let marker = used_marker(key_file);
    let mut upgrade = false;
    if marker.symlink_metadata().is_ok() {
        let held = std::fs::read(&marker)?;
        upgrade = held == USED_BEFORE_CHECKPOINTS;
        if !upgrade && held != USED_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is not a used marker", marker.display()),
            ));
        }
        let required = LEAF_FILES
            .iter()
            .chain((!upgrade).then_some(&CHECKPOINT_FILE));
        let missing: Vec<_> = required
            .filter(|name| dir.join(name).symlink_metadata().is_err())
            .copied()
            .collect();
        if !missing.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "{} is missing {} although {} records that this key has signed: a fresh \
                     store would sign its used leaves again, so restore the stores",
                    dir.display(),
                    missing.join(", "),
                    marker.display()
                ),
            ));
        }
    } else {
        write_marker(&marker, OpenOptions::new().write(true).create_new(true))?;
    }
    std::fs::create_dir_all(dir)?;
    let stores = duty_stores(dir, key, duties)?;
    if upgrade {
        // The checkpoint file is created and synced; from now on it is required.
        let temporary = marker.with_extension("used.tmp");
        write_marker(
            &temporary,
            OpenOptions::new().write(true).create(true).truncate(true),
        )?;
        std::fs::rename(&temporary, &marker)?;
        sync_parent(&marker)?;
    }
    Ok(stores)
}

/// Write [`USED_MAGIC`] to `path` opened with `options`, synced with its
/// directory.
fn write_marker(path: &Path, options: &OpenOptions) -> io::Result<()> {
    let written = (|| {
        let mut file = options.open(path)?;
        file.write_all(USED_MAGIC)?;
        file.sync_all()?;
        sync_parent(path)
    })();
    written.map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("cannot write {}: {error}", path.display()),
        )
    })
}

fn sync_parent(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => File::open(parent)?.sync_all(),
        _ => Ok(()),
    }
}

/// Write `key` to a new secret key file at `path`, readable by its owner
/// alone, synced with its directory. Refused if `path` exists.
pub fn write_key_file(path: &Path, key: &xmss::SecretKey) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(KEY_MAGIC)?;
    file.write_all(&key.to_bytes())?;
    file.sync_all()?;
    match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => File::open(dir)?.sync_all(),
        _ => Ok(()),
    }
}

/// The key a secret key file at `path` holds ([`write_key_file`]).
/// [`io::ErrorKind::InvalidData`] for any other bytes, a sparse test key
/// among them in a build without `glass-core/testing`.
pub fn read_key_file(path: &Path) -> io::Result<xmss::SecretKey> {
    let bytes = std::fs::read(path)?;
    bytes
        .strip_prefix(KEY_MAGIC)
        .and_then(|key| xmss::SecretKey::from_bytes(key).ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} is not a service key file", path.display()),
            )
        })
}

fn subtree_path(dir: &Path, index: u64) -> PathBuf {
    dir.join(format!("subtree-{index}"))
}

/// Write bottom subtree `index`'s `bytes` ([`xmss::ServiceSecretKey::subtree`])
/// to its cache file in `dir`, whole or not at all: a temporary file, synced,
/// renamed over the old one, the directory synced.
pub fn write_subtree(dir: &Path, index: u64, bytes: &[u8]) -> io::Result<()> {
    let path = subtree_path(dir, index);
    let temporary = path.with_extension("tmp");
    let mut file = File::create(&temporary)?;
    file.write_all(SUBTREE_MAGIC)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&temporary, &path)?;
    File::open(dir)?.sync_all()
}

/// Whether `dir` holds bottom subtree `index` of `key`, now loaded into it:
/// false for no file, an unreadable one, or one the key refuses.
fn load_subtree<const H: usize>(dir: &Path, key: &xmss::ServiceSecretKey<H>, index: u64) -> bool {
    std::fs::read(subtree_path(dir, index)).is_ok_and(|bytes| {
        bytes
            .strip_prefix(SUBTREE_MAGIC)
            .is_some_and(|bytes| key.load_subtree(bytes) == Ok(index))
    })
}

/// Load the cached bottom subtrees `validator`'s duties sign in next from
/// `dir` into `key` (a handle on its service key), then keep them built and
/// cached from a thread: each [`SUBTREE_PASS`] it builds and writes the
/// subtrees the duties reach next ([`ValidatorKey::subtrees`]) that `dir`
/// does not hold. The thread holds the validator weakly and ends with it.
pub fn keep_subtrees(validator: &Arc<ValidatorKey>, key: xmss::SecretKey, dir: PathBuf) {
    let mut cached: Vec<u64> = validator
        .subtrees()
        .into_iter()
        .filter(|&index| load_subtree(&dir, &key, index))
        .collect();
    let validator: Weak<ValidatorKey> = Arc::downgrade(validator);
    std::thread::spawn(move || {
        while let Some(subtrees) = validator.upgrade().map(|validator| validator.subtrees()) {
            for index in subtrees {
                if cached.contains(&index) {
                    continue;
                }
                // Built here unless a duty built it; a sparse test key has none.
                let Ok(bytes) = key.subtree(index) else {
                    continue;
                };
                match write_subtree(&dir, index, &bytes) {
                    Ok(()) => cached.push(index),
                    Err(e) => eprintln!("warning: caching bottom subtree {index}: {e}"),
                }
            }
            std::thread::sleep(SUBTREE_PASS);
        }
    });
}

/// The leaves one signer of one key reserved, in a locked file.
#[derive(Debug)]
pub struct FileLeafStore {
    file: File,
    next: u64,
    by_leaf: HashMap<u32, Digest>,
    by_slot: HashMap<Digest, u32>,
    /// A write failed part way: the file's tail is uncertain until it is
    /// opened again, so nothing more is reserved.
    broken: bool,
}

impl FileLeafStore {
    /// Open, or create, the store at `path` for `key`'s signer over `range`.
    /// Refused when another store holds the file, when the file is another
    /// key's or range's, or when its records are not consecutive leaves of
    /// the range.
    pub fn open(path: &Path, key: &xmss::PublicKey, range: Range<u64>) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(path)?;
        file.try_lock().map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("{} is held by another signer", path.display()),
            )
        })?;
        let mut header = Vec::with_capacity(HEADER);
        header.extend_from_slice(MAGIC);
        header.extend_from_slice(&key.service_id());
        header.extend_from_slice(&range.start.to_le_bytes());
        header.extend_from_slice(&range.end.to_le_bytes());
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        if bytes.len() < HEADER {
            // New, or its creation was cut short before any record: no leaf
            // was reserved.
            file.set_len(0)?;
            file.write_all(&header)?;
            file.sync_all()?;
            if let Some(dir) = path.parent() {
                File::open(dir)?.sync_all()?;
            }
            bytes = header.clone();
        }
        let invalid = |what: &str| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: {what}", path.display()),
            )
        };
        if bytes[..HEADER] != header[..] {
            return Err(invalid("not this key's and range's leaf store"));
        }
        let mut store = Self {
            file,
            next: range.start,
            by_leaf: HashMap::new(),
            by_slot: HashMap::new(),
            broken: false,
        };
        let (records, torn) = bytes[HEADER..].as_chunks::<RECORD>();
        for record in records {
            let (leaf, rest) = record.split_first_chunk::<4>().expect("a record");
            let (slot, digest) = rest.split_first_chunk::<32>().expect("a record");
            let leaf = u32::from_le_bytes(*leaf);
            if u64::from(leaf) != store.next || !range.contains(&store.next) {
                return Err(invalid(
                    "its records are not consecutive leaves of its range",
                ));
            }
            store.note(leaf, slot, &digest.try_into().expect("32 bytes"));
        }
        if !torn.is_empty() {
            store
                .file
                .set_len((HEADER + records.len() * RECORD) as u64)?;
            match u32::try_from(store.next) {
                Ok(leaf) if range.contains(&store.next) => store.reserve(leaf, &BURNT, &BURNT)?,
                // Past the range: nothing to burn, the range is used up.
                _ => store.file.sync_all()?,
            }
        }
        Ok(store)
    }

    fn note(&mut self, leaf: u32, slot: &Digest, digest: &Digest) {
        self.next = u64::from(leaf) + 1;
        if *digest != BURNT {
            self.by_leaf.insert(leaf, *digest);
            self.by_slot.insert(*slot, leaf);
        }
    }
}

impl LeafStore for FileLeafStore {
    type Error = io::Error;

    fn next(&self) -> u64 {
        self.next
    }

    fn reserve(&mut self, leaf: u32, slot: &Digest, message: &Digest) -> io::Result<()> {
        if self.broken {
            return Err(io::Error::other(
                "an earlier write failed: reopen the store to burn its tail",
            ));
        }
        let mut record = [0; RECORD];
        record[..4].copy_from_slice(&leaf.to_le_bytes());
        record[4..36].copy_from_slice(slot);
        record[36..].copy_from_slice(message);
        let written = self
            .file
            .write_all(&record)
            .and_then(|()| self.file.sync_data());
        self.broken = written.is_err();
        written?;
        self.note(leaf, slot, message);
        Ok(())
    }

    fn reserved(&self, leaf: u32) -> Option<Digest> {
        self.by_leaf.get(&leaf).copied()
    }

    fn leaf_in(&self, slot: &Digest) -> Option<u32> {
        self.by_slot.get(slot).copied()
    }
}

/// [`Checkpoints`] in an append-only file (the module's format), locked
/// while open. A write that fails part way leaves the file's tail uncertain,
/// so nothing more is set until it is opened again.
#[derive(Debug)]
pub struct FileCheckpoints {
    file: File,
    held: HashMap<NetworkId, Checkpoint>,
    broken: bool,
}

impl FileCheckpoints {
    /// Open, or create, `key`'s checkpoints at `path`. Refused when another
    /// store holds the file or when it is another key's.
    pub fn open(path: &Path, key: &xmss::PublicKey) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(path)?;
        file.try_lock().map_err(|_| {
            io::Error::new(
                io::ErrorKind::WouldBlock,
                format!("{} is held by another signer", path.display()),
            )
        })?;
        let mut header = CHECKPOINT_MAGIC.to_vec();
        header.extend_from_slice(&key.service_id());
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        if bytes.len() < header.len() {
            file.set_len(0)?;
            file.write_all(&header)?;
            file.sync_all()?;
            if let Some(dir) = path.parent() {
                File::open(dir)?.sync_all()?;
            }
            bytes = header.clone();
        }
        if bytes[..header.len()] != header[..] {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{}: not this key's checkpoints", path.display()),
            ));
        }
        let (records, torn) = bytes[header.len()..].as_chunks::<CHECKPOINT_RECORD>();
        let mut held = HashMap::new();
        for record in records {
            let (network, rest) = record.split_first_chunk::<32>().expect("a record");
            let (n, message) = rest.split_first_chunk::<8>().expect("a record");
            let checkpoint = Checkpoint {
                n: u64::from_le_bytes(*n),
                message: message.try_into().expect("32 bytes"),
            };
            held.insert(NetworkId(*network), checkpoint);
        }
        if !torn.is_empty() {
            file.set_len((header.len() + records.len() * CHECKPOINT_RECORD) as u64)?;
            file.sync_all()?;
        }
        Ok(Self {
            file,
            held,
            broken: false,
        })
    }
}

impl Checkpoints for FileCheckpoints {
    fn get(&self, network: &NetworkId) -> Option<Checkpoint> {
        self.held.get(network).copied()
    }

    fn set(&mut self, network: &NetworkId, checkpoint: Checkpoint) -> io::Result<()> {
        if self.broken {
            return Err(io::Error::other(
                "an earlier checkpoint write failed; reopen the store",
            ));
        }
        let mut record = Vec::with_capacity(CHECKPOINT_RECORD);
        record.extend_from_slice(&network.0);
        record.extend_from_slice(&checkpoint.n.to_le_bytes());
        record.extend_from_slice(&checkpoint.message);
        let written = self
            .file
            .write_all(&record)
            .and_then(|()| self.file.sync_all());
        if let Err(error) = &written {
            self.broken = true;
            eprintln!(
                "validator: writing a root checkpoint failed ({error}); no later root is \
                 signed until the node restarts (docs/consensus.md, \"The validator key\")"
            );
        }
        written?;
        self.held.insert(*network, checkpoint);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
