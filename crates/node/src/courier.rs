//! Persistent, opaque proof mailboxes.
//!
//! Routes (see [`glass_core::courier`] for the signatures; every request
//! but a post and the health check carries an `Authorization: Mailbox` header):
//! - `GET /health` — liveness.
//! - `POST /{address}` — store an envelope behind the address's opening,
//!   deduplicated by content hash; the reply never says whether it was held.
//! - `GET /{address}` — list entries oldest first, sealed to the address's key.
//! - `GET /{address}/{id}` — fetch the stored envelope.
//! - `DELETE /{address}/{id}` — delete it; idempotent.
//! - `POST /list` — list many mailboxes at once.
//! - `PUT /backup/{key}` — replace the account backup `key` names, signed
//!   by that key (see [`glass_core::backup`]).
//! - `GET /backup/{key}` — fetch it, signed by that key.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, OriginalUri, Path as RoutePath, State},
    http::{HeaderMap, Method, StatusCode, Uri, header::AUTHORIZATION},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use glass_core::backup::{backup_digest, verify_backup};
use glass_core::claim::sigil::Signature;
use glass_core::courier::{
    Purpose, envelope_info, fresh, mailbox_message, parse_authorization, seal, verify,
};
use glass_core::hash::{Digest, ZERO_DIGEST, hash_bytes};
use glass_core::resource::id::{Address, AddressOpening, PublicKey};
use serde::Serialize;

use crate::rpc::{OCTET_STREAM, parse_address};

/// Largest body a mailbox accepts: room for a PCD-sized proof.
pub const MAX_PROOF_BYTES: usize = 512 * 1024;
/// Seconds between sweeps of expired entries.
pub const SWEEP_SECS: u64 = 3600;
/// Least an entry is charged against the store cap, so tiny bodies cannot
/// fill the disk with files and mailbox directories.
pub const ENTRY_FLOOR: u64 = 4096;
/// Most mailboxes one `POST /list` may name.
const MAX_LIST_ENTRIES: usize = 256;
/// Largest account backup a courier keeps.
pub const MAX_BACKUP_BYTES: usize = 1024 * 1024;
/// What a backup upload carries before the backup: the digest of the backup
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

    /// Delete entry `id` from `address`'s mailbox; nothing happens if it is
    /// already gone.
    pub fn delete(&self, address: &Address, id: &Digest, now: u64) -> io::Result<()> {
        let mut store = self.store.lock().unwrap();
        let dir = store.dir.join(hex::encode(address.0));
        let (entries, _) = expire(&mut store, &dir, self.limits.ttl_secs, now)?;
        if let Some(entry) = entries.iter().find(|e| &e.id == id) {
            fs::remove_file(entry_path(&dir, entry))?;
            store.bytes -= charge(entry);
            File::open(&dir)?.sync_all()?;
        }
        Ok(())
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
    /// is `key`'s over it replacing `previous` at the courier at `origin` and
    /// `previous` is the digest of the backup held ([`ZERO_DIGEST`] when there is none). A backup
    /// expires a TTL after its last upload, so its owner keeps it by
    /// uploading it again, and backups count against a cap of their own.
    pub fn put_backup(
        &self,
        key: &PublicKey,
        origin: &str,
        previous: &Digest,
        signature: &Signature,
        backup: &[u8],
        now: u64,
    ) -> Result<(), BackupError> {
        if backup.len() > MAX_BACKUP_BYTES {
            return Err(BackupError::TooLarge);
        }
        if !verify_backup(key, origin, previous, backup, signature) {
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
            .map_or(ZERO_DIGEST, |held| backup_digest(&held[STORED_AT..]))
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
#[derive(Serialize)]
struct ListsResponse {
    lists: Vec<String>,
}

/// Where wallets reach the courier: the public base URL, split into what
/// signatures cover. Configured, never taken from a request's `Host`, which a
/// relaying courier could choose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicUrl {
    /// The origin in RFC 6454 ASCII form: `scheme://host[:port]`, lowercase,
    /// the port only if not the scheme's default.
    pub origin: String,
    /// The path a proxy serves the courier under, without a trailing slash;
    /// empty if none. A wallet signs the targets it sends, prefix included,
    /// while the courier receives them with the prefix stripped.
    pub prefix: String,
}

impl PublicUrl {
    /// Split `url`, which must be lowercase ASCII `http(s)://host[:port]` and
    /// an optional path, with no userinfo, query or fragment.
    pub fn parse(url: &str) -> Result<Self, String> {
        let invalid = || {
            format!(
                "[courier] url must be a lowercase `http(s)://host[:port][/path]` with no \
                 userinfo, query or fragment, and no default port: {url}"
            )
        };
        let (scheme, rest) = url
            .split_once("://")
            .filter(|(scheme, _)| matches!(*scheme, "http" | "https"))
            .ok_or_else(invalid)?;
        let (authority, path) = rest.find('/').map_or((rest, ""), |i| rest.split_at(i));
        let default_port = if scheme == "http" { ":80" } else { ":443" };
        if authority.is_empty()
            || authority.ends_with(default_port)
            || url != url.to_ascii_lowercase()
            || !url.is_ascii()
            || url.contains(['?', '#', '@', ' '])
        {
            return Err(invalid());
        }
        Ok(Self {
            origin: format!("{scheme}://{authority}"),
            prefix: path.trim_end_matches('/').to_string(),
        })
    }
}

/// What every handler needs: the store, and the public URL and network prefix
/// that signatures and list envelopes are bound to.
struct Courier {
    store: Arc<CourierStore>,
    url: PublicUrl,
    /// The network's request prefix, for list envelopes.
    hrp: &'static str,
}

impl Courier {
    /// Whether `signature` is `key`'s over this request: `method`, its
    /// target (the URL prefix, then the path and query as received) and `t`,
    /// at this courier's origin, with `t` within the window of `now`.
    fn signed(
        &self,
        key: &PublicKey,
        method: &str,
        uri: &Uri,
        t: u64,
        signature: &Signature,
        now: u64,
    ) -> bool {
        let target = format!("{}{}", self.url.prefix, target(uri));
        fresh(t, now)
            && verify(
                key,
                &mailbox_message(&self.url.origin, method, &target, t),
                signature,
            )
    }

    /// The opening of `address` if the request carries a valid mailbox
    /// authorization for it.
    #[allow(clippy::result_large_err)]
    fn mailbox(
        &self,
        address: &Address,
        method: &Method,
        uri: &Uri,
        headers: &HeaderMap,
        now: u64,
    ) -> Result<AddressOpening, Response> {
        let (subject, t, signature) = authorization_header(headers, 64).ok_or_else(unauthorized)?;
        let opening = AddressOpening::from_bytes(&subject.try_into().expect("64 bytes"))
            .map_err(|_| unauthorized())?;
        if opening.address() != *address
            || !self.signed(&opening.key, method.as_str(), uri, t, &signature, now)
        {
            return Err(unauthorized());
        }
        Ok(opening)
    }

    /// `entries` as the list `opening`'s owner alone can read.
    fn sealed_list(&self, opening: &AddressOpening, entries: Vec<Entry>) -> Vec<u8> {
        let json = serde_json::to_vec(&ListResponse {
            entries: entries
                .into_iter()
                .map(|e| EntryResponse {
                    id: hex::encode(e.id),
                    size: e.size,
                    posted_at: e.posted_at,
                })
                .collect(),
        })
        .expect("a list serializes");
        seal(
            &opening.key,
            None,
            &envelope_info(self.hrp, Purpose::List, &opening.address()),
            &json,
            &mut rand::rng(),
        )
    }
}

fn target(uri: &Uri) -> &str {
    uri.path_and_query().map_or(uri.path(), |p| p.as_str())
}

fn authorization_header(
    headers: &HeaderMap,
    subject_len: usize,
) -> Option<(Vec<u8>, u64, Signature)> {
    parse_authorization(headers.get(AUTHORIZATION)?.to_str().ok()?, subject_len)
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        "missing, stale or invalid authorization",
    )
        .into_response()
}

/// The courier's HTTP API, for the courier at `url` on the network whose
/// request prefix is `hrp`.
pub fn router(store: Arc<CourierStore>, url: PublicUrl, hrp: &'static str) -> Router {
    Router::new()
        .route("/health", get(|| async { "OK" }))
        .route("/list", post(list_many))
        .route("/{address}", get(list).post(post_message))
        .route("/{address}/{id}", get(fetch).delete(delete))
        .route(
            "/backup/{key}",
            get(backup)
                .put(put_backup)
                .layer(DefaultBodyLimit::max(BACKUP_HEADER + MAX_BACKUP_BYTES)),
        )
        .with_state(Arc::new(Courier { store, url, hrp }))
        .layer(DefaultBodyLimit::max(MAX_PROOF_BYTES))
        .layer(crate::rpc::timeout())
        .layer(crate::rpc::cors())
}

/// The request prefix of the network a node's `da` backend is: `rscsv` for
/// the in-memory ledger, `tscsv` for the test chains.
pub fn hrp_for_da(da: &str) -> &'static str {
    if da == "memory" { "rscsv" } else { "tscsv" }
}

/// Serve the courier on `addr`.
pub async fn serve(
    store: Arc<CourierStore>,
    addr: &str,
    url: PublicUrl,
    hrp: &'static str,
) -> io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    crate::rpc::serve(listener, router(store, url, hrp)).await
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

#[allow(clippy::result_large_err)]
fn parse_entry_id(id: &str) -> Result<Digest, Response> {
    hex::decode(id)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| {
            (
                StatusCode::BAD_REQUEST,
                "id must be 64 hex chars (32 bytes)",
            )
                .into_response()
        })
}

/// The body is the address's opening, then the envelope. Posting is open, so
/// the reply is the same whether or not the courier already held the
/// envelope.
async fn post_message(
    State(courier): State<Arc<Courier>>,
    RoutePath(address): RoutePath<String>,
    body: Bytes,
) -> Response {
    let address = match parse_address(&address) {
        Ok(a) => Address(a),
        Err(r) => return r,
    };
    let opening = body
        .first_chunk::<64>()
        .and_then(|opening| AddressOpening::from_bytes(opening).ok())
        .filter(|opening| opening.address() == address);
    if opening.is_none() {
        return (
            StatusCode::BAD_REQUEST,
            "the body is the address's 64-byte opening, then the envelope",
        )
            .into_response();
    }
    let envelope = body.slice(64..);
    match blocking(courier.store.clone(), move |s| {
        s.post(&address, &envelope, now())
    })
    .await
    {
        Ok(p) => (
            StatusCode::CREATED,
            Json(PostedResponse {
                id: hex::encode(p.id),
            }),
        )
            .into_response(),
        Err(PostError::Empty) => (StatusCode::BAD_REQUEST, "empty envelope").into_response(),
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
    State(courier): State<Arc<Courier>>,
    RoutePath(address): RoutePath<String>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let address = match parse_address(&address) {
        Ok(a) => Address(a),
        Err(r) => return r,
    };
    let now = now();
    let opening = match courier.mailbox(&address, &method, &uri, &headers, now) {
        Ok(opening) => opening,
        Err(r) => return r,
    };
    match blocking(courier.store.clone(), move |s| s.list(&address, now)).await {
        Ok(entries) => ([OCTET_STREAM], courier.sealed_list(&opening, entries)).into_response(),
        Err(e) => io_error(e),
    }
}

/// The body is `t`, then an opening and signature for each mailbox; each
/// signature is over the request's own method and target. One bad entry
/// fails the whole request.
async fn list_many(
    State(courier): State<Arc<Courier>>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    const ENTRY: usize = 64 + 64;
    let Some((t, entries)) = body.split_first_chunk::<8>() else {
        return (
            StatusCode::BAD_REQUEST,
            "the body starts with an 8-byte time",
        )
            .into_response();
    };
    let t = u64::from_be_bytes(*t);
    if entries.len() % ENTRY != 0 || entries.len() / ENTRY > MAX_LIST_ENTRIES {
        return (
            StatusCode::BAD_REQUEST,
            "the body is a time, then at most 256 openings with signatures",
        )
            .into_response();
    }
    let now = now();
    let mut openings = Vec::new();
    for entry in entries.as_chunks::<ENTRY>().0 {
        let (opening, signature) = entry.split_at(64);
        let opening = AddressOpening::from_bytes(opening.try_into().expect("64 bytes"));
        let signature = secp256k1::schnorr::Signature::from_slice(signature);
        let (Ok(opening), Ok(signature)) = (opening, signature) else {
            return unauthorized();
        };
        if !courier.signed(
            &opening.key,
            method.as_str(),
            &uri,
            t,
            &Signature(signature),
            now,
        ) {
            return unauthorized();
        }
        openings.push(opening);
    }
    let lists = blocking(courier.store.clone(), {
        let addresses: Vec<_> = openings.iter().map(AddressOpening::address).collect();
        move |s| {
            addresses
                .iter()
                .map(|address| s.list(address, now))
                .collect::<io::Result<Vec<_>>>()
        }
    })
    .await;
    match lists {
        Ok(lists) => Json(ListsResponse {
            lists: openings
                .iter()
                .zip(lists)
                .map(|(opening, entries)| hex::encode(courier.sealed_list(opening, entries)))
                .collect(),
        })
        .into_response(),
        Err(e) => io_error(e),
    }
}

async fn fetch(
    State(courier): State<Arc<Courier>>,
    RoutePath((address, id)): RoutePath<(String, String)>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let address = match parse_address(&address) {
        Ok(a) => Address(a),
        Err(r) => return r,
    };
    let id = match parse_entry_id(&id) {
        Ok(id) => id,
        Err(r) => return r,
    };
    let now = now();
    if let Err(r) = courier.mailbox(&address, &method, &uri, &headers, now) {
        return r;
    }
    match blocking(courier.store.clone(), move |s| s.fetch(&address, &id, now)).await {
        Ok(Some(body)) => ([OCTET_STREAM], body).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => io_error(e),
    }
}

/// Idempotent: an entry already gone is deleted all the same.
async fn delete(
    State(courier): State<Arc<Courier>>,
    RoutePath((address, id)): RoutePath<(String, String)>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let address = match parse_address(&address) {
        Ok(a) => Address(a),
        Err(r) => return r,
    };
    let id = match parse_entry_id(&id) {
        Ok(id) => id,
        Err(r) => return r,
    };
    let now = now();
    if let Err(r) = courier.mailbox(&address, &method, &uri, &headers, now) {
        return r;
    }
    match blocking(courier.store.clone(), move |s| s.delete(&address, &id, now)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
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

/// The body is the digest of the backup replaced, the signature, then the
/// backup.
async fn put_backup(
    State(courier): State<Arc<Courier>>,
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
            "the body is a 32-byte digest and a 64-byte signature, then the backup",
        )
            .into_response();
    };
    let backup = body.slice(BACKUP_HEADER..);
    let origin = courier.url.origin.clone();
    match blocking(courier.store.clone(), move |s| {
        s.put_backup(
            &key,
            &origin,
            &previous,
            &Signature(signature),
            &backup,
            now(),
        )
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

/// Reading a backup takes a signature by its key, so the ciphertext is not
/// there for anyone who learns the key's name.
async fn backup(
    State(courier): State<Arc<Courier>>,
    RoutePath(key): RoutePath<String>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
) -> Response {
    let key = match parse_key(&key) {
        Ok(key) => key,
        Err(r) => return r,
    };
    let now = now();
    let Some((subject, t, signature)) = authorization_header(&headers, 32) else {
        return unauthorized();
    };
    if subject != key.to_bytes() || !courier.signed(&key, method.as_str(), &uri, t, &signature, now)
    {
        return unauthorized();
    }
    match blocking(courier.store.clone(), move |s| s.backup(&key, now)).await {
        Ok(Some(backup)) => ([OCTET_STREAM], backup).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => io_error(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use glass_core::backup::sign_backup;
    use glass_core::courier::{authorization, open, sign};
    use glass_core::resource::id::{IDSeed, PrivateKey};
    use std::sync::atomic::{AtomicU64, Ordering};

    const ORIGIN: &str = "https://courier.test";
    const HRP: &str = "tscsv";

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
            sign_backup(&key, ORIGIN, previous, backup),
        )
    }

    #[test]
    fn a_backup_replaces_only_the_one_it_names() {
        let dir = scratch();
        let store = CourierStore::open(dir.clone(), CourierLimits::default()).unwrap();
        let (key, first) = signed(1, &ZERO_DIGEST, b"first");
        assert_eq!(store.backup(&key, 1).unwrap(), None);
        store
            .put_backup(&key, ORIGIN, &ZERO_DIGEST, &first, b"first", 1)
            .unwrap();
        assert_eq!(store.backup(&key, 1).unwrap().unwrap(), b"first");
        // Signed by another key, or over other contents.
        let (_, other) = signed(2, &backup_digest(b"first"), b"second");
        assert!(matches!(
            store.put_backup(&key, ORIGIN, &backup_digest(b"first"), &other, b"second", 1),
            Err(BackupError::BadSignature)
        ));
        assert!(matches!(
            store.put_backup(&key, ORIGIN, &ZERO_DIGEST, &first, b"forged", 1),
            Err(BackupError::BadSignature)
        ));
        // A previous hash other than the held backup's.
        let (_, wrong) = signed(1, &[9; 32], b"second");
        assert!(matches!(
            store.put_backup(&key, ORIGIN, &[9; 32], &wrong, b"second", 1),
            Err(BackupError::NotLatest)
        ));
        let (_, second) = signed(1, &backup_digest(b"first"), b"second");
        store
            .put_backup(
                &key,
                ORIGIN,
                &backup_digest(b"first"),
                &second,
                b"second",
                1,
            )
            .unwrap();
        assert_eq!(store.backup(&key, 1).unwrap().unwrap(), b"second");
        // Neither earlier upload can be replayed over it.
        assert!(matches!(
            store.put_backup(&key, ORIGIN, &ZERO_DIGEST, &first, b"first", 1),
            Err(BackupError::NotLatest)
        ));
        assert!(matches!(
            store.put_backup(
                &key,
                ORIGIN,
                &backup_digest(b"first"),
                &second,
                b"second",
                1
            ),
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
            .put_backup(&key, ORIGIN, &ZERO_DIGEST, &first, b"backup", 1)
            .unwrap();
        // Uploaded again over itself, it is kept a TTL from then.
        let (_, again) = signed(1, &backup_digest(b"backup"), b"backup");
        store
            .put_backup(
                &key,
                ORIGIN,
                &backup_digest(b"backup"),
                &again,
                b"backup",
                10,
            )
            .unwrap();
        assert_eq!(store.backup(&key, 19).unwrap().unwrap(), b"backup");
        assert_eq!(store.backup(&key, 20).unwrap(), None);
        // Gone, it is replaced only as the first backup, which frees the cap
        // for it.
        assert!(matches!(
            store.put_backup(
                &key,
                ORIGIN,
                &backup_digest(b"backup"),
                &again,
                b"backup",
                20
            ),
            Err(BackupError::NotLatest)
        ));
        store
            .put_backup(&key, ORIGIN, &ZERO_DIGEST, &first, b"backup", 20)
            .unwrap();
        // The sweep removes an expired backup and frees what it held.
        assert_eq!(store.sweep(30).unwrap(), 1);
        assert!(fs::read_dir(dir.join(BACKUPS)).unwrap().next().is_none());
        let (other, signature) = signed(2, &ZERO_DIGEST, b"other");
        store
            .put_backup(&other, ORIGIN, &ZERO_DIGEST, &signature, b"other", 30)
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
            store.put_backup(&key, ORIGIN, &ZERO_DIGEST, &signature, &big, 1),
            Err(BackupError::TooLarge)
        ));
        let (key, signature) = signed(1, &ZERO_DIGEST, b"first");
        store
            .put_backup(&key, ORIGIN, &ZERO_DIGEST, &signature, b"first", 1)
            .unwrap();
        // The backups are full, but a backup replaced frees what it held.
        let (other, signature) = signed(2, &ZERO_DIGEST, b"other");
        assert!(matches!(
            store.put_backup(&other, ORIGIN, &ZERO_DIGEST, &signature, b"other", 1),
            Err(BackupError::StoreFull)
        ));
        let (_, signature) = signed(1, &backup_digest(b"first"), b"second");
        store
            .put_backup(
                &key,
                ORIGIN,
                &backup_digest(b"first"),
                &signature,
                b"second",
                1,
            )
            .unwrap();
        // They leave the mailboxes their whole cap, and the reverse.
        for i in 0..2 {
            store.post(&Address([i; 32]), b"proof", 1).unwrap();
        }
        let (_, signature) = signed(1, &backup_digest(b"second"), b"third");
        store
            .put_backup(
                &key,
                ORIGIN,
                &backup_digest(b"second"),
                &signature,
                b"third",
                1,
            )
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
            store.put_backup(&other, ORIGIN, &ZERO_DIGEST, &signature, b"other", 2),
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

    /// A courier on a local port, and a client for it.
    struct Server {
        url: String,
        dir: PathBuf,
        http: reqwest::Client,
        task: tokio::task::JoinHandle<()>,
    }

    async fn serve(limits: CourierLimits) -> Server {
        serve_at(limits, ORIGIN).await
    }

    async fn serve_at(limits: CourierLimits, url: &str) -> Server {
        let url = PublicUrl::parse(url).unwrap();
        let dir = scratch();
        let store = Arc::new(CourierStore::open(dir.clone(), limits).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, router(store, url, HRP))
                .await
                .unwrap()
        });
        Server {
            url: base,
            dir,
            http: reqwest::Client::new(),
            task,
        }
    }

    impl Server {
        async fn send(
            &self,
            method: &str,
            target: &str,
            authorization: Option<String>,
            body: Vec<u8>,
        ) -> (u16, Vec<u8>) {
            let mut request = self
                .http
                .request(method.parse().unwrap(), format!("{}{target}", self.url))
                .body(body);
            if let Some(authorization) = authorization {
                request = request.header("authorization", authorization);
            }
            let response = request.send().await.unwrap();
            (
                response.status().as_u16(),
                response.bytes().await.unwrap().to_vec(),
            )
        }

        async fn status(
            &self,
            method: &str,
            target: &str,
            authorization: Option<String>,
            body: Vec<u8>,
        ) -> u16 {
            self.send(method, target, authorization, body).await.0
        }

        /// Post `envelope` to `owner`'s mailbox, returning the reply.
        async fn post(&self, owner: &Owner, envelope: &[u8]) -> (u16, Vec<u8>) {
            let body = [&owner.opening.to_bytes()[..], envelope].concat();
            self.send("POST", &format!("/{}", owner.address()), None, body)
                .await
        }

        /// The entries `owner`'s list response holds, opened with `key`.
        async fn list(&self, owner: &Owner, key: &PrivateKey) -> Option<Vec<serde_json::Value>> {
            let target = format!("/{}", owner.address());
            let (status, body) = self
                .send("GET", &target, owner.auth("GET", &target), vec![])
                .await;
            assert_eq!(status, 200);
            open_list(key, &owner.opening.address(), &body)
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.task.abort();
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn open_list(
        key: &PrivateKey,
        address: &Address,
        envelope: &[u8],
    ) -> Option<Vec<serde_json::Value>> {
        let info = envelope_info(HRP, Purpose::List, address);
        let json: serde_json::Value =
            serde_json::from_slice(&open(key, None, &info, envelope)?).ok()?;
        Some(json["entries"].as_array().unwrap().clone())
    }

    /// Someone who owns a mailbox: an address key and its opening.
    struct Owner {
        key: PrivateKey,
        opening: AddressOpening,
    }

    fn owner(n: u8) -> Owner {
        let key = IDSeed([n; 32]).address_key(0);
        Owner {
            opening: AddressOpening {
                key: key.derive_pubkey(),
                binding: [n; 32],
            },
            key,
        }
    }

    impl Owner {
        fn address(&self) -> String {
            hex::encode(self.opening.address().0)
        }

        /// The header for a request signed at `origin` at time `t`.
        fn auth_at(&self, origin: &str, method: &str, target: &str, t: u64) -> String {
            let signature = sign(&self.key, &mailbox_message(origin, method, target, t));
            authorization(&self.opening.to_bytes(), t, &signature)
        }

        fn auth(&self, method: &str, target: &str) -> Option<String> {
            Some(self.auth_at(ORIGIN, method, target, now()))
        }
    }

    #[tokio::test]
    async fn signed_access_lists_fetches_and_deletes() {
        let server = serve(CourierLimits::default()).await;
        let (alice, bob) = (owner(1), owner(2));

        let (status, first) = server.post(&alice, b"envelope").await;
        assert_eq!(status, 201);
        // The reply is the same whether or not the envelope was held.
        assert_eq!(server.post(&alice, b"envelope").await, (201, first.clone()));
        let id = hex::encode(hash_bytes(b"envelope"));
        assert_eq!(first, format!(r#"{{"id":"{id}"}}"#).into_bytes());

        let entries = server.list(&alice, &alice.key).await.unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["id"], id);
        assert_eq!(entries[0]["size"], 8);
        // Only the address key opens the list.
        let target = format!("/{}", alice.address());
        let (_, sealed) = server
            .send("GET", &target, alice.auth("GET", &target), vec![])
            .await;
        assert!(open_list(&bob.key, &alice.opening.address(), &sealed).is_none());
        assert!(open_list(&alice.key, &bob.opening.address(), &sealed).is_none());
        assert!(server.list(&bob, &bob.key).await.unwrap().is_empty());

        let entry = format!("/{}/{id}", alice.address());
        let (status, body) = server
            .send("GET", &entry, alice.auth("GET", &entry), vec![])
            .await;
        assert_eq!((status, body.as_slice()), (200, &b"envelope"[..]));

        for _ in 0..2 {
            let status = server
                .status("DELETE", &entry, alice.auth("DELETE", &entry), vec![])
                .await;
            assert_eq!(status, 204, "deletion is idempotent");
        }
        assert!(server.list(&alice, &alice.key).await.unwrap().is_empty());
        let status = server
            .status("GET", &entry, alice.auth("GET", &entry), vec![])
            .await;
        assert_eq!(status, 404);
    }

    #[tokio::test]
    async fn requests_without_a_valid_signature_are_refused() {
        let server = serve(CourierLimits::default()).await;
        let (alice, bob) = (owner(1), owner(2));
        server.post(&alice, b"envelope").await;
        let id = hex::encode(hash_bytes(b"envelope"));
        let t = now();
        for (method, target) in [
            ("GET", format!("/{}", alice.address())),
            ("GET", format!("/{}/{id}", alice.address())),
            ("DELETE", format!("/{}/{id}", alice.address())),
        ] {
            let signed = |owner: &Owner, origin: &str, method: &str, target: &str, t: u64| {
                Some(owner.auth_at(origin, method, target, t))
            };
            let other_target = format!("/{}/{id}x", alice.address());
            let cases = [
                ("no header", None),
                ("garbage", Some("Mailbox 00".to_string())),
                ("not Mailbox", Some("Bearer 00".to_string())),
                ("stale", signed(&alice, ORIGIN, method, &target, t - 400)),
                ("future", signed(&alice, ORIGIN, method, &target, t + 400)),
                (
                    "another origin",
                    signed(&alice, "https://other.test", method, &target, t),
                ),
                (
                    "another method",
                    signed(
                        &alice,
                        ORIGIN,
                        if method == "GET" { "DELETE" } else { "GET" },
                        &target,
                        t,
                    ),
                ),
                (
                    "another target",
                    signed(&alice, ORIGIN, method, &other_target, t),
                ),
                (
                    // Alice's opening, signed by Bob's key.
                    "wrong key",
                    Some(authorization(
                        &alice.opening.to_bytes(),
                        t,
                        &sign(&bob.key, &mailbox_message(ORIGIN, method, &target, t)),
                    )),
                ),
                // Bob's valid authorization for his own mailbox.
                ("another opening", signed(&bob, ORIGIN, method, &target, t)),
            ];
            for (what, header) in cases {
                let status = server.status(method, &target, header, vec![]).await;
                assert_eq!(status, 401, "{method} {target}: {what}");
            }
        }
        // Nothing was deleted by any of them.
        assert_eq!(server.list(&alice, &alice.key).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_post_needs_the_opening_of_its_address() {
        let server = serve(CourierLimits::default()).await;
        let (alice, bob) = (owner(1), owner(2));
        let target = format!("/{}", alice.address());
        let bobs = [&bob.opening.to_bytes()[..], b"envelope"].concat();
        let cases = [
            ("another address's opening", bobs),
            ("no opening", b"envelope".to_vec()),
            ("no envelope", alice.opening.to_bytes().to_vec()),
            (
                "a key that is not a point",
                [&[0xff; 32][..], &[1; 32], b"e"].concat(),
            ),
        ];
        for (what, body) in cases {
            assert_eq!(
                server.status("POST", &target, None, body).await,
                400,
                "{what}"
            );
        }
        assert!(server.list(&alice, &alice.key).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_batch_lists_each_mailbox_in_order_and_fails_whole_on_a_bad_entry() {
        let server = serve(CourierLimits::default()).await;
        let (alice, bob, carol) = (owner(1), owner(2), owner(3));
        server.post(&alice, b"a1").await;
        server.post(&alice, b"a2").await;
        server.post(&bob, b"b1").await;
        let t = now();
        let entry = |owner: &Owner, method: &str, t: u64| {
            let signature = sign(&owner.key, &mailbox_message(ORIGIN, method, "/list", t));
            [&owner.opening.to_bytes()[..], &signature.0.serialize()].concat()
        };
        let body = |entries: &[Vec<u8>]| [&t.to_be_bytes()[..], &entries.concat()].concat();

        let (status, response) = server
            .send(
                "POST",
                "/list",
                None,
                body(&[
                    entry(&bob, "POST", t),
                    entry(&carol, "POST", t),
                    entry(&alice, "POST", t),
                ]),
            )
            .await;
        assert_eq!(status, 200);
        let lists: serde_json::Value = serde_json::from_slice(&response).unwrap();
        let lists: Vec<_> = lists["lists"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| hex::decode(l.as_str().unwrap()).unwrap())
            .collect();
        assert_eq!(lists.len(), 3);
        let counts = [(&bob, 1), (&carol, 0), (&alice, 2)];
        for (list, (owner, count)) in lists.iter().zip(counts) {
            let entries = open_list(&owner.key, &owner.opening.address(), list).unwrap();
            assert_eq!(entries.len(), count);
        }
        let entries = open_list(&alice.key, &alice.opening.address(), &lists[2]).unwrap();
        // Posted in the same second, so ordered by id.
        let mut ids = [hash_bytes(b"a1"), hash_bytes(b"a2")];
        ids.sort();
        assert_eq!(entries[0]["id"], hex::encode(ids[0]));
        assert_eq!(entries[1]["id"], hex::encode(ids[1]));
        assert!(open_list(&bob.key, &bob.opening.address(), &lists[2]).is_none());

        // One bad entry fails the batch: another method, a stale time, or
        // a signature by another key.
        let forged = [
            &alice.opening.to_bytes()[..],
            &sign(&bob.key, &mailbox_message(ORIGIN, "POST", "/list", t))
                .0
                .serialize(),
        ]
        .concat();
        for bad in [entry(&carol, "GET", t), forged] {
            let status = server
                .status(
                    "POST",
                    "/list",
                    None,
                    body(&[entry(&alice, "POST", t), bad]),
                )
                .await;
            assert_eq!(status, 401);
        }
        let stale = [
            &(t - 400).to_be_bytes()[..],
            &entry(&alice, "POST", t - 400),
        ]
        .concat();
        assert_eq!(server.status("POST", "/list", None, stale).await, 401);

        // Malformed and oversized batches.
        assert_eq!(server.status("POST", "/list", None, vec![0; 7]).await, 400);
        let ragged = [body(&[entry(&alice, "POST", t)]), vec![0]].concat();
        assert_eq!(server.status("POST", "/list", None, ragged).await, 400);
        let many = vec![entry(&alice, "POST", t); 257];
        assert_eq!(server.status("POST", "/list", None, body(&many)).await, 400);
        let max = vec![entry(&alice, "POST", t); 256];
        assert_eq!(server.status("POST", "/list", None, body(&max)).await, 200);
    }

    #[tokio::test]
    async fn backups_are_signed_to_upload_and_to_read() {
        let server = serve(CourierLimits::default()).await;
        let key = IDSeed([1; 32]).backup_key();
        let public = key.derive_pubkey();
        let target = format!("/backup/{}", hex::encode(public.to_bytes()));
        let upload = |origin: &str, previous: &Digest, signed: &[u8], backup: &[u8]| {
            let signature = sign_backup(&key, origin, previous, signed);
            [&previous[..], &signature.0.serialize(), backup].concat()
        };
        let read = |key: &PrivateKey, subject: &PublicKey, method: &str, t: u64| {
            let signature = sign(key, &mailbox_message(ORIGIN, method, &target, t));
            Some(authorization(&subject.to_bytes(), t, &signature))
        };
        let t = now();
        let mine = read(&key, &public, "GET", t);

        assert_eq!(
            server.status("GET", &target, mine.clone(), vec![]).await,
            404
        );
        let cases = [
            // Signed for another courier, over other contents, or naming a
            // backup the courier does not hold.
            (
                upload("https://other.test", &ZERO_DIGEST, b"first", b"first"),
                403,
            ),
            (upload(ORIGIN, &ZERO_DIGEST, b"other", b"first"), 403),
            (upload(ORIGIN, &[9; 32], b"first", b"first"), 409),
            (upload(ORIGIN, &ZERO_DIGEST, b"first", b"first"), 204),
            (upload(ORIGIN, &ZERO_DIGEST, b"first", b"first"), 409),
            (vec![0; BACKUP_HEADER - 1], 400),
            (vec![0; BACKUP_HEADER + MAX_BACKUP_BYTES + 1], 413),
        ];
        for (body, expected) in cases {
            assert_eq!(server.status("PUT", &target, None, body).await, expected);
        }
        let bad_key = server
            .status(
                "PUT",
                "/backup/bad",
                None,
                upload(ORIGIN, &ZERO_DIGEST, b"x", b"x"),
            )
            .await;
        assert_eq!(bad_key, 400);
        let second = upload(ORIGIN, &backup_digest(b"first"), b"second", b"second");
        assert_eq!(server.status("PUT", &target, None, second).await, 204);

        let (status, body) = server.send("GET", &target, mine, vec![]).await;
        assert_eq!((status, body.as_slice()), (200, &b"second"[..]));

        // Reading takes a signature by the key, for this method, target and
        // time.
        let other = IDSeed([2; 32]).backup_key();
        let others = other.derive_pubkey();
        let unsigned_for_it = [
            ("no header", None),
            ("another key", read(&other, &others, "GET", t)),
            (
                "another key signing as this one",
                read(&other, &public, "GET", t),
            ),
            ("another method", read(&key, &public, "DELETE", t)),
            ("stale", read(&key, &public, "GET", t - 400)),
        ];
        for (what, header) in unsigned_for_it {
            assert_eq!(
                server.status("GET", &target, header, vec![]).await,
                401,
                "{what}"
            );
        }
    }

    #[tokio::test]
    async fn courier_router_rejects_bad_address_id_and_oversized_body() {
        let server = serve(limits()).await;
        let owner = owner(1);
        let address = owner.address();
        let oversized = vec![1; MAX_PROOF_BYTES + 1];
        assert_eq!(server.status("POST", "/bad", None, vec![1]).await, 400);
        assert_eq!(
            server
                .status("POST", &format!("/{address}"), None, oversized)
                .await,
            413
        );
        let target = format!("/{address}/bad");
        assert_eq!(
            server
                .status("GET", &target, owner.auth("GET", &target), vec![])
                .await,
            400
        );
    }

    #[test]
    fn the_public_url_splits_into_origin_and_prefix() {
        let parse = |url| PublicUrl::parse(url).unwrap();
        let url = parse("https://c.example/courier/");
        assert_eq!(
            (url.origin.as_str(), url.prefix.as_str()),
            ("https://c.example", "/courier")
        );
        let url = parse("http://127.0.0.1:8110");
        assert_eq!(
            (url.origin.as_str(), url.prefix.as_str()),
            ("http://127.0.0.1:8110", "")
        );
        assert_eq!(parse("https://c.example/a/b").prefix, "/a/b");
        for bad in [
            "ftp://c.example",
            "c.example",
            "https://",
            "https://C.example",
            "https://c.example/Courier",
            "https://c.example:443",
            "http://c.example:80/x",
            "https://u@c.example",
            "https://c.example/x?q=1",
            "https://c.example/x#f",
        ] {
            assert!(PublicUrl::parse(bad).is_err(), "{bad}");
        }
    }

    /// Behind a proxy that strips `/courier`, the courier receives bare
    /// paths but verifies what the wallet signed: the prefixed target.
    #[tokio::test]
    async fn signatures_cover_the_public_prefix() {
        let server = serve_at(CourierLimits::default(), "https://c.example/courier/").await;
        let alice = owner(1);
        let origin = "https://c.example";
        let t = now();
        let bare = format!("/{}", alice.address());
        let public = format!("/courier{bare}");
        let header = |target: &str| Some(alice.auth_at(origin, "GET", target, t));
        assert_eq!(
            server.status("GET", &bare, header(&public), vec![]).await,
            200
        );
        assert_eq!(
            server.status("GET", &bare, header(&bare), vec![]).await,
            401
        );

        let entry = |target: &str| {
            let signature = sign(&alice.key, &mailbox_message(origin, "POST", target, t));
            [&alice.opening.to_bytes()[..], &signature.0.serialize()].concat()
        };
        let body = |target: &str| [&t.to_be_bytes()[..], &entry(target)].concat();
        let status = |body| server.status("POST", "/list", None, body);
        assert_eq!(status(body("/courier/list")).await, 200);
        assert_eq!(status(body("/list")).await, 401);
    }
}
