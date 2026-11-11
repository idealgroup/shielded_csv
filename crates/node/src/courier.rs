//! Persistent, opaque proof mailboxes.
//!
//! Routes:
//! - `GET /health` — liveness.
//! - `POST /{address}` — store bytes, deduplicated by content hash.
//! - `GET /{address}` — list entries oldest first.
//! - `GET /{address}/{id}` — fetch the stored bytes.
//! - `PUT /backup/{key}` — replace the account backup `key` names, signed
//!   by that key (see [`glass_core::backup`]).
//! - `GET /backup/{key}` — fetch it.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Path as RoutePath, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use glass_core::backup::verify_backup;
use glass_core::claim::sigil::Signature;
use glass_core::hash::{Digest, ZERO_DIGEST, hash_bytes};
use glass_core::resource::id::{Address, PublicKey};
use serde::Serialize;

use crate::rpc::{OCTET_STREAM, parse_address};

/// Largest body a mailbox accepts: room for a PCD-sized proof.
pub const MAX_PROOF_BYTES: usize = 512 * 1024;
/// Seconds between sweeps of expired entries.
pub const SWEEP_SECS: u64 = 3600;
/// Least an entry is charged against the store cap, so tiny bodies cannot
/// fill the disk with files and mailbox directories.
pub const ENTRY_FLOOR: u64 = 4096;
/// Largest account backup a courier keeps.
pub const MAX_BACKUP_BYTES: usize = 1024 * 1024;
/// What a backup upload carries before the backup: the hash of the backup
/// it replaces and the signature.
const BACKUP_HEADER: usize = 32 + 64;
/// What a backup is kept behind on disk: the time of its last upload, in
/// Unix seconds, big-endian.
const STORED_AT: usize = 8;
/// The directory backups are kept in, beside the mailboxes: not hex, so no
/// address names it.
const BACKUPS: &str = "backup";

/// How much the courier holds, and for how long.
#[derive(Debug, Clone, Copy)]
pub struct CourierLimits {
    /// Entries per mailbox; a full mailbox refuses new ones.
    pub mailbox_cap: usize,
    /// Bytes across every mailbox, since anyone can open one; each entry
    /// counts at least [`ENTRY_FLOOR`].
    pub store_cap_bytes: u64,
    /// Seconds an entry is kept after it was posted.
    pub ttl_secs: u64,
    /// Bytes across every backup, apart from the mailboxes', since anyone
    /// can make one; each counts at least [`ENTRY_FLOOR`].
    pub backup_cap_bytes: u64,
    /// Seconds a backup is kept after its last upload.
    pub backup_ttl_secs: u64,
}

impl Default for CourierLimits {
    fn default() -> Self {
        Self {
            mailbox_cap: 64,
            store_cap_bytes: 1024 * 1024 * 1024,
            ttl_secs: 7 * 24 * 3600,
            backup_cap_bytes: 256 * 1024 * 1024,
            backup_ttl_secs: 365 * 24 * 3600,
        }
    }
}

/// One stored body: its content hash, size and posting time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub id: Digest,
    pub size: u64,
    pub posted_at: u64,
}

/// A post's entry id, and whether the body was new to the mailbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Posted {
    pub id: Digest,
    pub new: bool,
}

/// Why a post was refused.
#[derive(Debug)]
pub enum PostError {
    Empty,
    MailboxFull,
    StoreFull,
    Io(io::Error),
}

impl From<io::Error> for PostError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Why a backup was not stored.
#[derive(Debug)]
pub enum BackupError {
    TooLarge,
    /// Not signed by the backup's key over what it replaces and holds.
    BadSignature,
    /// It replaces a backup other than the one held.
    NotLatest,
    StoreFull,
    Io(io::Error),
}

impl From<io::Error> for BackupError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

struct Store {
    dir: PathBuf,
    /// What the mailboxes' entries count against the store cap.
    bytes: u64,
    /// What the backups count against the backup cap.
    backup_bytes: u64,
}

/// Mailboxes on disk: `<dir>/<address>/<posted_at>-<id>.proof`, and
/// backups as `<dir>/backup/<key>`, behind the time they were stored, one
/// lock around every operation so dedup, caps and expiry stay consistent.
pub struct CourierStore {
    store: Mutex<Store>,
    limits: CourierLimits,
}

fn entries(dir: &Path) -> io::Result<Vec<Entry>> {
    let files = match fs::read_dir(dir) {
        Ok(files) => files,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut entries = Vec::new();
    for file in files {
        let file = file?;
        let name = file.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some((posted_at, id)) = name.strip_suffix(".proof").and_then(|s| s.split_once('-'))
        else {
            continue;
        };
        let (Ok(posted_at), Some(id)) = (
            posted_at.parse(),
            hex::decode(id).ok().and_then(|b| b.try_into().ok()),
        ) else {
            continue;
        };
        entries.push(Entry {
            id,
            posted_at,
            size: file.metadata()?.len(),
        });
    }
    entries.sort_by_key(|e| (e.posted_at, e.id));
    Ok(entries)
}

/// Create `dir` and its missing parents for this user alone: a mailbox's name
/// is the read capability for it, and coin proofs are stored in plaintext.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut dirs = fs::DirBuilder::new();
    dirs.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dirs.mode(0o700);
    }
    dirs.create(dir)
}

/// Create (or truncate) a file readable by this user alone.
fn create_private_file(path: &Path) -> io::Result<File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn read_if_present(path: &Path) -> io::Result<Option<Vec<u8>>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// What `entry` counts against the store cap.
fn charge(entry: &Entry) -> u64 {
    entry.size.max(ENTRY_FLOOR)
}

fn entry_path(dir: &Path, entry: &Entry) -> PathBuf {
    dir.join(format!(
        "{:020}-{}.proof",
        entry.posted_at,
        hex::encode(entry.id)
    ))
}

fn expire(store: &mut Store, dir: &Path, ttl: u64, now: u64) -> io::Result<(Vec<Entry>, usize)> {
    let mut kept = Vec::new();
    let mut removed = 0;
    for entry in entries(dir)? {
        if now >= entry.posted_at.saturating_add(ttl) {
            fs::remove_file(entry_path(dir, &entry))?;
            store.bytes -= charge(&entry);
            removed += 1;
        } else {
            kept.push(entry);
        }
    }
    Ok((kept, removed))
}

/// The backup kept at `path`, behind the time it was stored, unless it was
/// stored `ttl` or longer before `now`: then it is removed.
fn held_backup(store: &mut Store, path: &Path, ttl: u64, now: u64) -> io::Result<Option<Vec<u8>>> {
    let Some(held) = read_if_present(path)? else {
        return Ok(None);
    };
    match held.split_first_chunk() {
        Some((stored_at, _)) if now < u64::from_be_bytes(*stored_at).saturating_add(ttl) => {
            Ok(Some(held))
        }
        _ => {
            fs::remove_file(path)?;
            store.backup_bytes -= (held.len() as u64).max(ENTRY_FLOOR);
            Ok(None)
        }
    }
}

impl CourierStore {
    /// Open the store under `dir`, dropping interrupted writes.
    pub fn open(dir: PathBuf, limits: CourierLimits) -> io::Result<Self> {
        create_private_dir(&dir)?;
        // A directory a deployment made before this was 0755, and holds
        // mailboxes made then: closing it closes them.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        let (mut bytes, mut backup_bytes) = (0, 0);
        for mailbox in fs::read_dir(&dir)? {
            let mailbox = mailbox?;
            if !mailbox.file_type()?.is_dir() {
                continue;
            }
            for file in fs::read_dir(mailbox.path())? {
                let file = file?;
                if file.file_name().to_string_lossy().starts_with(".tmp-") {
                    fs::remove_file(file.path())?;
                }
            }
            if mailbox.file_name() == BACKUPS {
                for backup in fs::read_dir(mailbox.path())? {
                    backup_bytes += backup?.metadata()?.len().max(ENTRY_FLOOR);
                }
            } else {
                bytes += entries(&mailbox.path())?.iter().map(charge).sum::<u64>();
            }
        }
        Ok(Self {
            store: Mutex::new(Store {
                dir,
                bytes,
                backup_bytes,
            }),
            limits,
        })
    }

    /// Store `body` in `address`'s mailbox, durably, unless it is already there.
    pub fn post(&self, address: &Address, body: &[u8], now: u64) -> Result<Posted, PostError> {
        let mut store = self.store.lock().unwrap();
        if body.is_empty() {
            return Err(PostError::Empty);
        }
        let dir = store.dir.join(hex::encode(address.0));
        let (entries, _) = expire(&mut store, &dir, self.limits.ttl_secs, now)?;
        let id = hash_bytes(body);
        if entries.iter().any(|e| e.id == id) {
            File::open(&dir)?.sync_all()?;
            return Ok(Posted { id, new: false });
        }
        if entries.len() >= self.limits.mailbox_cap {
            return Err(PostError::MailboxFull);
        }
        let entry = Entry {
            id,
            size: body.len() as u64,
            posted_at: now,
        };
        if charge(&entry) > self.limits.store_cap_bytes.saturating_sub(store.bytes) {
            return Err(PostError::StoreFull);
        }
        create_private_dir(&dir)?;
        File::open(&store.dir)?.sync_all()?;
        let tmp = dir.join(format!(".tmp-{}", hex::encode(id)));
        let mut file = create_private_file(&tmp)?;
        file.write_all(body)?;
        file.sync_all()?;
        fs::rename(&tmp, entry_path(&dir, &entry))?;
        store.bytes += charge(&entry);
        File::open(&dir)?.sync_all()?;
        Ok(Posted { id, new: true })
    }

    /// The unexpired entries of `address`'s mailbox, oldest first.
    pub fn list(&self, address: &Address, now: u64) -> io::Result<Vec<Entry>> {
        let mut store = self.store.lock().unwrap();
        let dir = store.dir.join(hex::encode(address.0));
        Ok(expire(&mut store, &dir, self.limits.ttl_secs, now)?.0)
    }

    /// The body of entry `id`, if present and unexpired.
    pub fn fetch(&self, address: &Address, id: &Digest, now: u64) -> io::Result<Option<Vec<u8>>> {
        let mut store = self.store.lock().unwrap();
        let dir = store.dir.join(hex::encode(address.0));
        let (entries, _) = expire(&mut store, &dir, self.limits.ttl_secs, now)?;
        entries
            .iter()
            .find(|e| &e.id == id)
            .map(|e| fs::read(entry_path(&dir, e)))
            .transpose()
    }

    /// Replace the backup `key` names with `backup`, durably, if `signature`
    /// is `key`'s over it replacing `previous` and `previous` is the hash of
    /// the backup held ([`ZERO_DIGEST`] when there is none). A backup
    /// expires a TTL after its last upload, so its owner keeps it by
    /// uploading it again, and backups count against a cap of their own.
    pub fn put_backup(
        &self,
        key: &PublicKey,
        previous: &Digest,
        signature: &Signature,
        backup: &[u8],
        now: u64,
    ) -> Result<(), BackupError> {
        if backup.len() > MAX_BACKUP_BYTES {
            return Err(BackupError::TooLarge);
        }
        if !verify_backup(key, previous, backup, signature) {
            return Err(BackupError::BadSignature);
        }
        let mut store = self.store.lock().unwrap();
        let dir = store.dir.join(BACKUPS);
        let name = hex::encode(key.to_bytes());
        let held = held_backup(
            &mut store,
            &dir.join(&name),
            self.limits.backup_ttl_secs,
            now,
        )?;
        if held
            .as_deref()
            .map_or(ZERO_DIGEST, |held| hash_bytes(&held[STORED_AT..]))
            != *previous
        {
            return Err(BackupError::NotLatest);
        }
        let freed = held.map_or(0, |held| (held.len() as u64).max(ENTRY_FLOOR));
        let stored = [&now.to_be_bytes()[..], backup].concat();
        let charged = (stored.len() as u64).max(ENTRY_FLOOR);
        if charged
            > self
                .limits
                .backup_cap_bytes
                .saturating_sub(store.backup_bytes - freed)
        {
            return Err(BackupError::StoreFull);
        }
        create_private_dir(&dir)?;
        File::open(&store.dir)?.sync_all()?;
        let tmp = dir.join(format!(".tmp-{name}"));
        let mut file = create_private_file(&tmp)?;
        file.write_all(&stored)?;
        file.sync_all()?;
        fs::rename(&tmp, dir.join(&name))?;
        File::open(&dir)?.sync_all()?;
        store.backup_bytes = store.backup_bytes - freed + charged;
        Ok(())
    }

    /// The backup `key` names, if one is held and unexpired.
    pub fn backup(&self, key: &PublicKey, now: u64) -> io::Result<Option<Vec<u8>>> {
        let mut store = self.store.lock().unwrap();
        let path = store.dir.join(BACKUPS).join(hex::encode(key.to_bytes()));
        Ok(
            held_backup(&mut store, &path, self.limits.backup_ttl_secs, now)?
                .map(|held| held[STORED_AT..].to_vec()),
        )
    }

    /// Remove every expired entry and backup and every empty mailbox;
    /// returns the entries and backups removed.
    pub fn sweep(&self, now: u64) -> io::Result<usize> {
        let mut store = self.store.lock().unwrap();
        let mut removed = 0;
        for mailbox in fs::read_dir(&store.dir)? {
            let mailbox = mailbox?;
            if !mailbox.file_type()?.is_dir() {
                continue;
            }
            if mailbox.file_name() == BACKUPS {
                for backup in fs::read_dir(mailbox.path())? {
                    let path = backup?.path();
                    if held_backup(&mut store, &path, self.limits.backup_ttl_secs, now)?.is_none() {
                        removed += 1;
                    }
                }
                continue;
            }
            removed += expire(&mut store, &mailbox.path(), self.limits.ttl_secs, now)?.1;
            if fs::read_dir(mailbox.path())?.next().is_none() {
                fs::remove_dir(mailbox.path())?;
            }
        }
        Ok(removed)
    }
}

#[derive(Serialize)]
struct PostedResponse {
    id: String,
    new: bool,
}
#[derive(Serialize)]
struct EntryResponse {
    id: String,
    size: u64,
    posted_at: u64,
}
#[derive(Serialize)]
struct ListResponse {
    entries: Vec<EntryResponse>,
}

/// The courier's HTTP API.
pub fn router(store: Arc<CourierStore>) -> Router {
    Router::new()
        .route("/health", get(|| async { "OK" }))
        .route("/{address}", get(list).post(post))
        .route("/{address}/{id}", get(fetch))
        .route(
            "/backup/{key}",
            get(backup)
                .put(put_backup)
                .layer(DefaultBodyLimit::max(BACKUP_HEADER + MAX_BACKUP_BYTES)),
        )
        .with_state(store)
        .layer(DefaultBodyLimit::max(MAX_PROOF_BYTES))
        .layer(crate::rpc::timeout())
        .layer(crate::rpc::cors())
}

/// Serve the courier on `addr`.
pub async fn serve(store: Arc<CourierStore>, addr: &str) -> io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    crate::rpc::serve(listener, router(store)).await
}

/// Sweep expired entries now, and again every [`SWEEP_SECS`]: a node
/// restarted more often than that (each deploy restarts it) would otherwise
/// never sweep, and mailboxes nobody reads again would keep their entries
/// against the store cap for good.
pub fn spawn_sweeper(store: Arc<CourierStore>) {
    tokio::spawn(async move {
        loop {
            if let Err(e) = blocking(store.clone(), |s| s.sweep(now())).await {
                eprintln!("courier sweep failed: {e}");
            }
            tokio::time::sleep(Duration::from_secs(SWEEP_SECS)).await;
        }
    });
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Run a store operation on tokio's blocking pool: it does file I/O, fsyncs
/// included, under the store's lock.
async fn blocking<T: Send + 'static>(
    store: Arc<CourierStore>,
    f: impl FnOnce(&CourierStore) -> T + Send + 'static,
) -> T {
    tokio::task::spawn_blocking(move || f(&store))
        .await
        .expect("courier store task panicked")
}

fn io_error(e: io::Error) -> Response {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response()
}

async fn post(
    State(store): State<Arc<CourierStore>>,
    RoutePath(address): RoutePath<String>,
    body: Bytes,
) -> Response {
    let address = match parse_address(&address) {
        Ok(a) => Address(a),
        Err(r) => return r,
    };
    match blocking(store, move |s| s.post(&address, &body, now())).await {
        Ok(p) => (
            if p.new {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            },
            Json(PostedResponse {
                id: hex::encode(p.id),
                new: p.new,
            }),
        )
            .into_response(),
        Err(PostError::Empty) => (StatusCode::BAD_REQUEST, "empty body").into_response(),
        Err(PostError::MailboxFull) => {
            (StatusCode::INSUFFICIENT_STORAGE, "mailbox full").into_response()
        }
        Err(PostError::StoreFull) => {
            (StatusCode::INSUFFICIENT_STORAGE, "store full").into_response()
        }
        Err(PostError::Io(e)) => io_error(e),
    }
}

async fn list(
    State(store): State<Arc<CourierStore>>,
    RoutePath(address): RoutePath<String>,
) -> Response {
    let address = match parse_address(&address) {
        Ok(a) => Address(a),
        Err(r) => return r,
    };
    match blocking(store, move |s| s.list(&address, now())).await {
        Ok(entries) => Json(ListResponse {
            entries: entries
                .into_iter()
                .map(|e| EntryResponse {
                    id: hex::encode(e.id),
                    size: e.size,
                    posted_at: e.posted_at,
                })
                .collect(),
        })
        .into_response(),
        Err(e) => io_error(e),
    }
}

async fn fetch(
    State(store): State<Arc<CourierStore>>,
    RoutePath((address, id)): RoutePath<(String, String)>,
) -> Response {
    let address = match parse_address(&address) {
        Ok(a) => Address(a),
        Err(r) => return r,
    };
    let Some(id) = hex::decode(id).ok().and_then(|b| b.try_into().ok()) else {
        return (
            StatusCode::BAD_REQUEST,
            "id must be 64 hex chars (32 bytes)",
        )
            .into_response();
    };
    match blocking(store, move |s| s.fetch(&address, &id, now())).await {
        Ok(Some(body)) => ([OCTET_STREAM], body).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => io_error(e),
    }
}

#[allow(clippy::result_large_err)]
fn parse_key(s: &str) -> Result<PublicKey, Response> {
    hex::decode(s)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .and_then(|bytes| PublicKey::from_bytes(bytes).ok())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "key must be 64 hex chars: an x-only public key",
            )
                .into_response()
        })
}

/// The body is the hash of the backup replaced, the signature, then the
/// backup.
async fn put_backup(
    State(store): State<Arc<CourierStore>>,
    RoutePath(key): RoutePath<String>,
    body: Bytes,
) -> Response {
    let key = match parse_key(&key) {
        Ok(key) => key,
        Err(r) => return r,
    };
    let Some((previous, signature)) = body.get(..BACKUP_HEADER).and_then(|header| {
        let (previous, signature) = header.split_at(32);
        Some((
            previous.try_into().ok()?,
            secp256k1::schnorr::Signature::from_slice(signature).ok()?,
        ))
    }) else {
        return (
            StatusCode::BAD_REQUEST,
            "the body is a 32-byte hash and a 64-byte signature, then the backup",
        )
            .into_response();
    };
    let backup = body.slice(BACKUP_HEADER..);
    match blocking(store, move |s| {
        s.put_backup(&key, &previous, &Signature(signature), &backup, now())
    })
    .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(BackupError::TooLarge) => StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(BackupError::BadSignature) => {
            (StatusCode::FORBIDDEN, "not signed by the backup's key").into_response()
        }
        Err(BackupError::NotLatest) => (
            StatusCode::CONFLICT,
            "the backup held is not the one this replaces",
        )
            .into_response(),
        Err(BackupError::StoreFull) => {
            (StatusCode::INSUFFICIENT_STORAGE, "backups full").into_response()
        }
        Err(BackupError::Io(e)) => io_error(e),
    }
}

async fn backup(
    State(store): State<Arc<CourierStore>>,
    RoutePath(key): RoutePath<String>,
) -> Response {
    let key = match parse_key(&key) {
        Ok(key) => key,
        Err(r) => return r,
    };
    match blocking(store, move |s| s.backup(&key, now())).await {
        Ok(Some(backup)) => ([OCTET_STREAM], backup).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => io_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicU64, Ordering};

    fn scratch() -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "glass-courier-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }
    fn limits() -> CourierLimits {
        CourierLimits {
            mailbox_cap: 2,
            store_cap_bytes: 2 * ENTRY_FLOOR,
            ttl_secs: 10,
            backup_cap_bytes: ENTRY_FLOOR,
            backup_ttl_secs: 10,
        }
    }

    #[test]
    fn courier_dedup_opaque_bodies_and_caps() {
        let dir = scratch();
        let store = CourierStore::open(dir.clone(), limits()).unwrap();
        let address = Address([1; 32]);
        assert!(matches!(
            store.post(&address, &[], 1),
            Err(PostError::Empty)
        ));
        let first = store.post(&address, b"not a proof", 1).unwrap();
        assert!(first.new);
        assert!(!store.post(&address, b"not a proof", 2).unwrap().new);
        assert_eq!(
            store.fetch(&address, &first.id, 2).unwrap().unwrap(),
            b"not a proof"
        );
        store.post(&address, b"second", 2).unwrap();
        assert!(matches!(
            store.post(&address, b"third", 3),
            Err(PostError::MailboxFull)
        ));
        assert!(matches!(
            store.post(&Address([2; 32]), &[0; 64], 3),
            Err(PostError::StoreFull)
        ));
        assert_eq!(store.list(&address, 3).unwrap()[0].posted_at, 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn courier_expiry_fetch_list_and_sweep() {
        let dir = scratch();
        let store = CourierStore::open(dir.clone(), limits()).unwrap();
        let address = Address([1; 32]);
        let first = store.post(&address, b"first", 1).unwrap();
        assert_eq!(store.fetch(&address, &first.id, 11).unwrap(), None);
        store.post(&address, b"second", 12).unwrap();
        assert!(store.list(&address, 22).unwrap().is_empty());
        store.post(&address, b"third", 23).unwrap();
        assert_eq!(store.sweep(33).unwrap(), 1);
        assert!(fs::read_dir(&dir).unwrap().next().is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn courier_reopen_cleans_temporary_files_and_restores_total() {
        let dir = scratch();
        let address = Address([1; 32]);
        let limits = CourierLimits {
            store_cap_bytes: ENTRY_FLOOR,
            ..limits()
        };
        let store = CourierStore::open(dir.clone(), limits).unwrap();
        store.post(&address, &[1; 64], 1).unwrap();
        let tmp = dir.join(hex::encode(address.0)).join(".tmp-leftover");
        fs::write(&tmp, b"partial").unwrap();
        drop(store);
        let store = CourierStore::open(dir.clone(), limits).unwrap();
        assert!(!tmp.exists());
        assert!(matches!(
            store.post(&Address([2; 32]), b"x", 2),
            Err(PostError::StoreFull)
        ));
        assert_eq!(store.sweep(11).unwrap(), 1);
        assert!(store.post(&address, &[2; 64], 11).unwrap().new);
        fs::remove_dir_all(dir).unwrap();
    }

    /// Mailboxes and what they hold are readable by their owner alone, even
    /// in a data directory an earlier version made world-readable.
    #[cfg(unix)]
    #[test]
    fn courier_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let dir = scratch();
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();

        let store = CourierStore::open(dir.clone(), limits()).unwrap();
        let address = Address([7; 32]);
        store.post(&address, b"proof", 100).unwrap();

        let mailbox = dir.join(hex::encode(address.0));
        let entry = fs::read_dir(&mailbox).unwrap().next().unwrap().unwrap();
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&mailbox), 0o700);
        assert_eq!(mode(&entry.path()), 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn courier_charges_tiny_entries_the_floor() {
        let dir = scratch();
        let store = CourierStore::open(dir.clone(), limits()).unwrap();
        for i in 0..2 {
            store.post(&Address([i; 32]), b"x", 1).unwrap();
        }
        assert!(matches!(
            store.post(&Address([2; 32]), b"x", 1),
            Err(PostError::StoreFull)
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    fn signed(seed: u8, previous: &Digest, backup: &[u8]) -> (PublicKey, Signature) {
        let key = glass_core::resource::id::IDSeed([seed; 32]).backup_key();
        (
            key.derive_pubkey(),
            glass_core::backup::sign_backup(&key, previous, backup),
        )
    }

    #[test]
    fn a_backup_replaces_only_the_one_it_names() {
        let dir = scratch();
        let store = CourierStore::open(dir.clone(), CourierLimits::default()).unwrap();
        let (key, first) = signed(1, &ZERO_DIGEST, b"first");
        assert_eq!(store.backup(&key, 1).unwrap(), None);
        store
            .put_backup(&key, &ZERO_DIGEST, &first, b"first", 1)
            .unwrap();
        assert_eq!(store.backup(&key, 1).unwrap().unwrap(), b"first");
        // Signed by another key, or over other contents.
        let (_, other) = signed(2, &hash_bytes(b"first"), b"second");
        assert!(matches!(
            store.put_backup(&key, &hash_bytes(b"first"), &other, b"second", 1),
            Err(BackupError::BadSignature)
        ));
        assert!(matches!(
            store.put_backup(&key, &ZERO_DIGEST, &first, b"forged", 1),
            Err(BackupError::BadSignature)
        ));
        // A previous hash other than the held backup's.
        let (_, wrong) = signed(1, &[9; 32], b"second");
        assert!(matches!(
            store.put_backup(&key, &[9; 32], &wrong, b"second", 1),
            Err(BackupError::NotLatest)
        ));
        let (_, second) = signed(1, &hash_bytes(b"first"), b"second");
        store
            .put_backup(&key, &hash_bytes(b"first"), &second, b"second", 1)
            .unwrap();
        assert_eq!(store.backup(&key, 1).unwrap().unwrap(), b"second");
        // Neither earlier upload can be replayed over it.
        assert!(matches!(
            store.put_backup(&key, &ZERO_DIGEST, &first, b"first", 1),
            Err(BackupError::NotLatest)
        ));
        assert!(matches!(
            store.put_backup(&key, &hash_bytes(b"first"), &second, b"second", 1),
            Err(BackupError::NotLatest)
        ));
        let backups: Vec<_> = fs::read_dir(dir.join(BACKUPS))
            .unwrap()
            .map(|f| f.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(
            backups,
            [hex::encode(key.to_bytes())],
            "no temporary file left"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_backup_expires_unless_uploaded_again() {
        let dir = scratch();
        let store = CourierStore::open(dir.clone(), limits()).unwrap();
        let (key, first) = signed(1, &ZERO_DIGEST, b"backup");
        store
            .put_backup(&key, &ZERO_DIGEST, &first, b"backup", 1)
            .unwrap();
        // Uploaded again over itself, it is kept a TTL from then.
        let (_, again) = signed(1, &hash_bytes(b"backup"), b"backup");
        store
            .put_backup(&key, &hash_bytes(b"backup"), &again, b"backup", 10)
            .unwrap();
        assert_eq!(store.backup(&key, 19).unwrap().unwrap(), b"backup");
        assert_eq!(store.backup(&key, 20).unwrap(), None);
        // Gone, it is replaced only as the first backup, which frees the cap
        // for it.
        assert!(matches!(
            store.put_backup(&key, &hash_bytes(b"backup"), &again, b"backup", 20),
            Err(BackupError::NotLatest)
        ));
        store
            .put_backup(&key, &ZERO_DIGEST, &first, b"backup", 20)
            .unwrap();
        // The sweep removes an expired backup and frees what it held.
        assert_eq!(store.sweep(30).unwrap(), 1);
        assert!(fs::read_dir(dir.join(BACKUPS)).unwrap().next().is_none());
        let (other, signature) = signed(2, &ZERO_DIGEST, b"other");
        store
            .put_backup(&other, &ZERO_DIGEST, &signature, b"other", 30)
            .unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn backups_are_capped_apart_from_the_mailboxes() {
        let dir = scratch();
        let store = CourierStore::open(dir.clone(), limits()).unwrap();
        let big = vec![0; MAX_BACKUP_BYTES + 1];
        let (key, signature) = signed(1, &ZERO_DIGEST, &big);
        assert!(matches!(
            store.put_backup(&key, &ZERO_DIGEST, &signature, &big, 1),
            Err(BackupError::TooLarge)
        ));
        let (key, signature) = signed(1, &ZERO_DIGEST, b"first");
        store
            .put_backup(&key, &ZERO_DIGEST, &signature, b"first", 1)
            .unwrap();
        // The backups are full, but a backup replaced frees what it held.
        let (other, signature) = signed(2, &ZERO_DIGEST, b"other");
        assert!(matches!(
            store.put_backup(&other, &ZERO_DIGEST, &signature, b"other", 1),
            Err(BackupError::StoreFull)
        ));
        let (_, signature) = signed(1, &hash_bytes(b"first"), b"second");
        store
            .put_backup(&key, &hash_bytes(b"first"), &signature, b"second", 1)
            .unwrap();
        // They leave the mailboxes their whole cap, and the reverse.
        for i in 0..2 {
            store.post(&Address([i; 32]), b"proof", 1).unwrap();
        }
        let (_, signature) = signed(1, &hash_bytes(b"second"), b"third");
        store
            .put_backup(&key, &hash_bytes(b"second"), &signature, b"third", 1)
            .unwrap();
        // Reopened, the store counts each again, and drops an interrupted
        // backup.
        drop(store);
        fs::write(dir.join(BACKUPS).join(".tmp-leftover"), b"partial").unwrap();
        let store = CourierStore::open(dir.clone(), limits()).unwrap();
        assert!(!dir.join(BACKUPS).join(".tmp-leftover").exists());
        assert!(matches!(
            store.post(&Address([2; 32]), b"x", 2),
            Err(PostError::StoreFull)
        ));
        let (_, signature) = signed(2, &ZERO_DIGEST, b"other");
        assert!(matches!(
            store.put_backup(&other, &ZERO_DIGEST, &signature, b"other", 2),
            Err(BackupError::StoreFull)
        ));
        fs::remove_dir_all(dir).unwrap();
    }

    /// A restart sweeps at once, so expired mailboxes nobody reads again do
    /// not hold the store cap until the node has run for [`SWEEP_SECS`].
    #[tokio::test]
    async fn the_sweeper_sweeps_when_it_starts() {
        let dir = scratch();
        let store = Arc::new(CourierStore::open(dir.clone(), limits()).unwrap());
        let address = Address([5; 32]);
        store.post(&address, b"posted at Unix time 1", 1).unwrap();
        let mailbox = dir.join(hex::encode(address.0));
        assert!(mailbox.exists());

        spawn_sweeper(store);
        for _ in 0..100 {
            if !mailbox.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!mailbox.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn courier_router_stores_and_serves_backups() {
        let dir = scratch();
        let store = Arc::new(CourierStore::open(dir.clone(), CourierLimits::default()).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server =
            tokio::spawn(async move { axum::serve(listener, router(store)).await.unwrap() });
        let (key, signature) = signed(1, &ZERO_DIGEST, b"backup");
        let key = hex::encode(key.to_bytes());
        let body = |previous: &Digest, signature: &Signature, backup: &[u8]| {
            [&previous[..], &signature.0.serialize(), backup].concat()
        };
        let upload = body(&ZERO_DIGEST, &signature, b"backup");
        tokio::task::spawn_blocking(move || {
            let request = |method: &str, path: &str, body: &[u8]| {
                let mut stream = std::net::TcpStream::connect(addr).unwrap();
                write!(
                    stream,
                    "{method} {path} HTTP/1.1\r\nHost: localhost\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                let _ = stream.write_all(body);
                let mut response = Vec::new();
                let _ = stream.read_to_end(&mut response);
                String::from_utf8_lossy(&response).into_owned()
            };
            let path = format!("/backup/{key}");
            let cases: [(&str, &str, Vec<u8>, &str); 7] = [
                ("GET", &path, vec![], "404"),
                ("PUT", "/backup/bad", upload.clone(), "400"),
                ("PUT", &path, vec![0; 95], "400"),
                ("PUT", &path, [&upload[..], b"!"].concat(), "403"),
                ("PUT", &path, upload.clone(), "204"),
                ("PUT", &path, upload.clone(), "409"),
                (
                    "PUT",
                    &path,
                    vec![0; BACKUP_HEADER + MAX_BACKUP_BYTES + 1],
                    "413",
                ),
            ];
            for (method, path, body, expected) in cases {
                let response = request(method, path, &body);
                assert!(
                    response.starts_with(&format!("HTTP/1.1 {expected}")),
                    "{method} {path}: {response}"
                );
            }
            let response = request("GET", &path, &[]);
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            assert!(response.ends_with("\r\n\r\nbackup"), "{response}");
        })
        .await
        .unwrap();
        server.abort();
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn courier_router_rejects_bad_address_and_oversized_body() {
        let dir = scratch();
        let store = Arc::new(CourierStore::open(dir.clone(), limits()).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server =
            tokio::spawn(async move { axum::serve(listener, router(store)).await.unwrap() });
        tokio::task::spawn_blocking(move || {
            let cases = [
                ("bad".to_string(), 1, "400"),
                (hex::encode([0; 32]), MAX_PROOF_BYTES + 1, "413"),
            ];
            for (path, length, expected) in cases {
                let mut stream = std::net::TcpStream::connect(addr).unwrap();
                write!(
                    stream,
                    "POST /{path} HTTP/1.1\r\nHost: localhost\r\n\
                     Content-Length: {length}\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
                let _ = stream.write_all(&vec![1; length]);
                let mut response = String::new();
                let _ = stream.read_to_string(&mut response);
                assert!(
                    response.starts_with(&format!("HTTP/1.1 {expected}")),
                    "{response}"
                );
            }
        })
        .await
        .unwrap();
        server.abort();
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn courier_router_rejects_bad_id_and_isolates_mailboxes() {
        let dir = scratch();
        let store = Arc::new(CourierStore::open(dir.clone(), limits()).unwrap());
        let id = hex::encode(store.post(&Address([1; 32]), b"proof", now()).unwrap().id);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server =
            tokio::spawn(async move { axum::serve(listener, router(store)).await.unwrap() });
        tokio::task::spawn_blocking(move || {
            let cases = [
                (hex::encode([1; 32]), id.clone(), "200"),
                (hex::encode([1; 32]), "bad".to_string(), "400"),
                (hex::encode([2; 32]), id, "404"),
            ];
            for (address, id, expected) in cases {
                let mut stream = std::net::TcpStream::connect(addr).unwrap();
                write!(
                    stream,
                    "GET /{address}/{id} HTTP/1.1\r\nHost: localhost\r\n\
                     Connection: close\r\n\r\n"
                )
                .unwrap();
                let mut response = String::new();
                stream.read_to_string(&mut response).unwrap();
                assert!(
                    response.starts_with(&format!("HTTP/1.1 {expected}")),
                    "{response}"
                );
            }
        })
        .await
        .unwrap();
        server.abort();
        fs::remove_dir_all(dir).unwrap();
    }
}
