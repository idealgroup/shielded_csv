//! The names service (`[names]`), served by `shielded_csv faucet` under `/names`:
//! a registrar binding X accounts to wallets' name keys, and an escrow for
//! tips to handles no wallet has registered.
//!
//! ```text
//! GET  /names/status                     { network, courier, escrow_days, max_bundles, login }
//! GET  /names/login/x                    X sign-in; binds nothing: back to the app with
//!                                        #names=signed_in&code=C&handle=H&id=I (C one-time,
//!                                        I the account's numeric X id); with ?cli=1, a
//!                                        result page showing `shielded_csv wallet name register
//!                                        --code C --id I --service S` ([`cli_page`])
//! POST /names/register signed "register" - C replace I  binds the account C names, I,
//!                                        to the signing key { outcome, account }; 409 bound,
//!                                        409 account when I is not C's account
//! POST /names/lookup  { handle, network } { handle, user_id, key, request, last_resort },
//!                                        one bundle taken; 404 not_registered
//! POST /names/key     { handle, network } { handle, user_id, key }, no bundle taken
//! POST /names/account  signed "account"  { handle, user_id, unused, last_resort, max_bundles,
//!                                        issued }
//! POST /names/issued   signed "issued" - { issued }: the signing key's own upload hint,
//!                                        whatever became of its handles; null for none
//! POST /names/bundles signed "bundles" pairwise.. last_resort L issued H previous P
//!                                        { bundles, last_resort, issued, previous };
//!                                        409 issued unless P is the key's hint
//! POST /names/escrow  { handle, secret, proof, network }  { address, expires_at, new }, once
//!                                        the account is credited the tip's coin
//! POST /names/tips     signed "tips" A   { tips: [{ escrow, amount, tipped_at, expires_at,
//!                                        state, payout? }], next? }: a page, the
//!                                        escrows after A (`-`: from the first);
//!                                        signed as handle `-`, the key's own
//!                                        payouts under every handle
//! POST /names/claim    signed "claim" escrow request hint   { amount, handoff }; the
//!                                        request names the service's courier
//! POST /names/received signed "received" escrow..  { dropped }: payouts credited,
//!                                        at most 1 000 escrows a call (handle
//!                                        `-`: under every handle)
//! GET  /names/profile/H                  { handle, name, picture }: the X account's
//!                                        preview ([`crate::profiles`]); 404 not_found
//! GET  /names/profile/H/picture          its picture, relayed
//! ```
//!
//! The service serves the faucet's network alone ([`NetworkId`]): its
//! bundles are that network's addresses and its escrow accounts that
//! network's coins. Every call above but the status, the sign-in and the
//! profiles names its caller's network (signed calls, `Signed::network`,
//! over a signature that holds for that network alone), and one naming
//! another is refused `409 network` before anything else of it is read
//! ([`Names::on_network`]). Each network's registry is kept in a directory
//! of its own under `data_dir`, named by the network's id
//! ([`registry_dir`]): a network started over starts a registry of its own,
//! and the earlier network's stays as it was beside it, for its escrowed
//! tips. The registry also records the network it was made for, and one of
//! another network found where this network's is kept is refused at
//! start-up (`read_book`).
//!
//! Nothing in a link chooses the key an account is bound to: the sign-in
//! only verifies the account and hands the browser a one-time code (in
//! memory, ten minutes), and the wallet binds it by sending the code in a
//! call signed by its name key. The registrar pins an account by its
//! numeric X id: a registration under a new handle moves the name to it,
//! and one by another key is refused unless it asks to replace the key,
//! which drops the bundles signed by the old one. A lookup hands each bundle
//! out once, ever ([`Used`]), so two senders never pay one pairwise address;
//! with none left it returns `503 exhausted`. Legacy last-resort addresses
//! stay reserved so they can never be handed out again as pairwise bundles.
//!
//! An escrowed tip's account is a gift account whose secret its sender
//! uploads with the tip's coin proof, one account per tip: no account is
//! ever paid twice. The service credits the proof to its own copy of the
//! account, kept in a keyfile under `data_dir`, and takes the account on
//! only once it is credited: it never holds an account it has not funded,
//! and never depends on a courier to fund one. On a claim by the handle's
//! name it sweeps the account's one coin to the claimer's request, once.
//! It is full custody until then: whoever runs the service can spend every
//! escrowed tip. An account never claimed is not swept `escrow_days` after
//! the service took it, and its sender's wallet takes it back. The sender
//! can take it back at any time before: the first sweep to land wins and
//! the other copy finds the account's key spent.
//!
//! A claim's payout is served from here, not only through the courier the
//! sweep is delivered to: the listing names it, with its handoff, to the
//! name key that claimed it, until that key says it is credited
//! (`received`); then the account's record and keyfile go. No coin can
//! come to a swept account from an honest sender, so nothing is kept for
//! one after. An account taken back by its sender, or past its expiry
//! never claimed, is listed for a week and then dropped ([`Names::poll`]):
//! the service's copy of it can move nothing.
//!
//! Escrow secrets are spending keys. They are stored with the registry under
//! `data_dir` (0600, like a keyfile) and never logged or echoed: a body that
//! does not parse is answered with an error code, not the parser's words.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use oauth2::url::Url;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

use shielded_csv_core::parameters::NetworkId;
use shielded_csv_core::relations::coin::SentCoin;
use shielded_csv_morps::network::NetworkProver;
use shielded_csv_node::config::NamesSection;
use shielded_csv_wallet::names::{
    self, Account, Bundles, Claimed, Escrowed, MAX_RECEIVED, NameKey, Received, Registered,
    Registration, Signed, Status, TIPS_PAGE, TIPS_PAGE_BYTES, TipState, Tips, WaitingTip,
};
use shielded_csv_wallet::request::{Chain, PaymentRequest};
use shielded_csv_wallet::service::{Error, Gift, Handoff, Origin};
use shielded_csv_wallet::storage::{FileStorage, Storage};
use shielded_csv_wallet::transport::SharedTransport;
use shielded_csv_wallet::{Direction, Network, WalletService};

/// Seconds in a day.
const DAY: u64 = 86_400;
/// How long an escrowed tip taken back by its sender, or past its expiry
/// never claimed, is still listed before its record and keyfile go.
pub const CLOSED_KEPT_SECS: u64 = 7 * DAY;
/// The format of `names.json`; a registry in any other is refused.
/// Format 2 holds bundles signed over the `shielded-csv-names/1` statement
/// ([`names::bundle_statement`]): handed out from an earlier registry, a
/// bundle would be refused by its sender as not signed by the name's key.
const BOOK_FORMAT: u32 = 2;
/// How many name keys' upload hints ([`Book::hints`]) are kept for one X
/// account: those of the keys whose last upload was made under it. A key's
/// hint goes once this many other keys have uploaded under that account
/// since, which only whoever signs in as the account can make happen.
pub const KEYS_KEPT: usize = 8;
/// The first bytes of `used.bin` ([`Used`]); a file that does not start
/// with them is refused.
const USED_MAGIC: &[u8; 9] = b"scsvused1";
/// How often the service finishes its claimed escrow accounts' sweeps and
/// drops what it no longer needs.
pub const POLL: Duration = Duration::from_secs(15);

/// A registered name.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Name {
    /// The X account's current handle, normalised; empty once another
    /// account signed in with it, until this one signs in again.
    handle: String,
    /// The name key, x-only hex.
    key: String,
    registered_at: u64,
    bundles: Vec<String>,
    last_resort: Option<String>,
    /// The account's X display name, as X's API gave it at the sign-in
    /// that last registered it: bound to the account's id, shown to
    /// senders as whom the handle's bundles pay. May be empty.
    name: String,
}

/// A name key's upload hint ([`Book::hints`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct KeyHint {
    /// The X account (its id) the key's last upload was made under: what
    /// [`KEYS_KEPT`] counts the hint against.
    account: String,
    /// When it was last uploaded, as a count of uploads ([`Book::uploads`]):
    /// of an account's hints, the one uploaded longest ago goes first.
    seq: u64,
    issued: names::Issued,
}

/// Where an escrowed tip stands at the service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Custody {
    /// Credited with its tip, claimable until its expiry.
    Held,
    /// Claimed at `at` by the name key `key` (x-only hex) to the address
    /// `to` (hex), the claim carrying `hint` (the address's index among the
    /// claimant's, masked): recorded before the sweep is signed, and kept,
    /// with the account's keyfile, until that key says the payout is
    /// credited.
    Claimed {
        at: u64,
        to: String,
        key: String,
        hint: String,
    },
    /// Spent by its sender's copy, seen at `at`.
    TakenBack { at: u64 },
}

/// An escrow account the service holds: one tip, credited.
#[derive(Clone, Serialize, Deserialize)]
struct EscrowRecord {
    handle: String,
    /// The gift secret: spends the account.
    secret: String,
    /// The tip's coin identifier, hex, as its proof names it.
    coin: String,
    amount: u64,
    /// When the service took it (Unix seconds).
    tipped_at: u64,
    /// The expiry the service quoted its sender when it took it
    /// (`escrow_days` after `tipped_at`, as configured then): kept, so a
    /// later change of `escrow_days` moves no deadline already given.
    expires_at: u64,
    held: Custody,
}

/// Redacted: the secret is never printed.
impl std::fmt::Debug for EscrowRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EscrowRecord")
            .field("handle", &self.handle)
            .field("held", &self.held)
            .finish_non_exhaustive()
    }
}

/// What the registry and the escrow ledger hold on disk.
#[derive(Clone, Serialize, Deserialize)]
struct Book {
    /// [`BOOK_FORMAT`].
    #[serde(default)]
    format: u32,
    /// The network the registry serves ([`NetworkId`]), hex, written when
    /// it is made: its names' bundles pay that network's addresses and its
    /// escrow accounts hold that network's coins. A registry of another
    /// network, or one naming none, is refused at start ([`read_book`]).
    #[serde(default)]
    network: String,
    /// By X user id.
    names: BTreeMap<String, Name>,
    /// By escrow address, hex.
    escrows: BTreeMap<String, EscrowRecord>,
    /// By name key (x-only hex), the highest address that key's uploads
    /// named, under any account, and that address's hint
    /// ([`names::Bundles::issued`]): what a wallet restored from an earlier
    /// keyfile takes up again ([`names::Account::issued`],
    /// [`Names::issued`]). Kept by key, not by account or handle, so it
    /// survives a rekey, the handle going to another account, and the key
    /// being bound under several accounts in turn, whose uploads all draw
    /// on the one wallet's addresses. Each upload builds on the key's hint
    /// as it read it ([`names::Bundles::previous`]), so a key's hint only
    /// ever moves to a higher address. At most [`KEYS_KEPT`] per account.
    hints: BTreeMap<String, KeyHint>,
    /// How many hints have been uploaded ([`KeyHint::seq`]).
    uploads: u64,
    /// The records `used.bin` held when this registry was written
    /// ([`UsedLog`]): every write of the registry names them, so a
    /// `used.bin` that holds fewer, or others, is told apart from the one
    /// this registry was written beside.
    used: UsedLog,
    /// Every address held now as some name's pairwise bundle or last
    /// resort, hex: derived from `names` when the registry is read, and
    /// kept in step with it, so an upload is checked against every name's
    /// without decoding them all.
    #[serde(skip)]
    held: std::collections::HashSet<String>,
}

impl Default for Book {
    fn default() -> Self {
        Self {
            format: BOOK_FORMAT,
            network: String::new(),
            names: BTreeMap::new(),
            escrows: BTreeMap::new(),
            hints: BTreeMap::new(),
            uploads: 0,
            used: UsedLog::default(),
            held: Default::default(),
        }
    }
}

/// What a registry commits to of `used.bin`: how many records it held when
/// the registry was written, and the SHA-256 of those records (their 32
/// bytes each, in order, after the file's [`USED_MAGIC`]), hex. The log is
/// appended and synced before the registry that names the longer log is
/// written, so a log on disk holds at least the records its registry names,
/// and starts with exactly them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct UsedLog {
    records: u64,
    digest: String,
}

impl Default for UsedLog {
    fn default() -> Self {
        Self {
            records: 0,
            digest: hex::encode(<sha2::Sha256 as sha2::Digest>::digest([])),
        }
    }
}

/// The address (hex) of the bundle `request`, if its request decodes.
fn bundle_address(request: &str) -> Option<String> {
    PaymentRequest::decode(names::bundle_request(request))
        .ok()
        .map(|r| hex::encode(r.opening.address().to_bytes()))
}

/// A registry read from `bytes`: one of [`BOOK_FORMAT`] written for
/// `network`, else refused, as is one holding a bundle that does not decode
/// as a request (an upload checks every bundle, so no such registry was
/// written by this service) or one address held twice.
///
/// A registry of another network (a network started over, under the same
/// data directory) is refused before anything beside it is opened: served
/// here, its bundles would have senders pay addresses of a network this one
/// is not, whose wallets cannot spend what this network's senders pay them.
fn read_book(bytes: &[u8], path: &std::path::Path, network: &NetworkId) -> anyhow::Result<Book> {
    #[derive(Deserialize)]
    struct Format {
        #[serde(default)]
        format: u32,
    }
    let format = serde_json::from_slice::<Format>(bytes)
        .context("reading the names registry")?
        .format;
    anyhow::ensure!(
        format == BOOK_FORMAT,
        "the names registry {} is format {format}; this one reads format {BOOK_FORMAT}. Move \
         it (and the escrow directory and used.bin beside it) aside to start afresh: its \
         escrowed tips' senders take them back with their own copies",
        path.display()
    );
    let mut book: Book = serde_json::from_slice(bytes).with_context(|| {
        format!(
            "reading the names registry {}: it does not read as one this service writes. Move \
             it (and the escrow directory and used.bin beside it) aside to start afresh: its \
             escrowed tips' senders take them back with their own copies",
            path.display()
        )
    })?;
    anyhow::ensure!(
        book.network == network.to_string(),
        "the names registry {} {}, but this names service serves network {network}: its \
         names' bundles pay that network's addresses, and its escrowed tips are that network's \
         coins. Move the whole directory (names.json, used.bin and escrow/) aside \
         to start afresh on this network: its escrowed tips' senders take them back with their \
         own copies. Nothing was changed",
        path.display(),
        if book.network.is_empty() {
            "names no network".to_owned()
        } else {
            format!("was written for network {}", book.network)
        }
    );
    let mut held = 0;
    for name in book.names.values() {
        for request in name.bundles.iter().chain(&name.last_resort) {
            let address = bundle_address(request).with_context(|| {
                format!(
                    "the names registry {} holds a record that does not decode",
                    path.display()
                )
            })?;
            book.held.insert(address);
            held += 1;
        }
    }
    anyhow::ensure!(
        book.held.len() == held,
        "the names registry {} holds an address twice",
        path.display()
    );
    Ok(book)
}

/// Every address the service has handed out as a pairwise bundle, or held
/// as a last resort and replaced: none is ever taken again, in either role,
/// for any name. Kept apart from the registry, which is written whole on
/// every change, in `used.bin` beside it: [`USED_MAGIC`], then 32 bytes per
/// address, appended (and synced) before the registry change that hands
/// the address out is written, so the file names every address any
/// answer has. It grows by one address per bundle handed out and per last
/// resort replaced, each one an address a bound name key uploaded in a
/// signed call: an unauthenticated lookup can only use up what a wallet
/// uploaded, never add to it.
struct Used {
    set: std::collections::HashSet<[u8; 32]>,
    file: std::fs::File,
    /// The file's length up to its last whole record: where the next
    /// record goes, whatever an append cut short left after it.
    len: u64,
    /// SHA-256 over every whole record, in order: [`Self::log`].
    hash: sha2::Sha256,
}

impl Used {
    /// What the registry written next commits to ([`Book::used`]): every
    /// record appended so far, each synced before this names it.
    fn log(&self) -> UsedLog {
        UsedLog {
            records: (self.len - USED_MAGIC.len() as u64) / 32,
            digest: hex::encode(sha2::Digest::finalize(self.hash.clone())),
        }
    }

    /// Open `path`, creating it when `create` (a new data directory's);
    /// otherwise it must be there, and start with the records `committed`
    /// names, those its registry was written after: a file holding fewer,
    /// or others, is refused before anything is changed. Records past them
    /// (appended before a registry write that never came) are kept. A torn
    /// last record (a crash mid-append, of an address no answer has named
    /// yet) is then cut off.
    fn open(path: &std::path::Path, create: bool, committed: &UsedLog) -> anyhow::Result<Self> {
        use std::io::{Read, Write};
        let mut options = std::fs::OpenOptions::new();
        options.read(true).append(true).create(create);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .with_context(|| format!("reading {}", path.display()))?;
        // A new file, or one whose first write a crash cut short.
        if create && bytes.len() < USED_MAGIC.len() && USED_MAGIC.starts_with(&bytes) {
            file.set_len(0)?;
            bytes.clear();
            file.write_all(USED_MAGIC)?;
            file.sync_all()?;
            bytes.extend_from_slice(USED_MAGIC);
        }
        anyhow::ensure!(
            bytes.starts_with(USED_MAGIC),
            "{} is not this revision's record of handed-out addresses",
            path.display()
        );
        let whole = USED_MAGIC.len() + (bytes.len() - USED_MAGIC.len()) / 32 * 32;
        let records = &bytes[USED_MAGIC.len()..whole];
        let named = usize::try_from(committed.records)
            .ok()
            .and_then(|n| n.checked_mul(32))
            .filter(|n| *n <= records.len());
        let matches = named.is_some_and(|n| {
            hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&records[..n])) == committed.digest
        });
        anyhow::ensure!(
            matches,
            "{} does not hold the {} handed-out addresses the names registry beside it was \
             written after (it holds {} addresses{}): it is older than the registry, or \
             another directory's, and an address it lacks could be handed out again. Restore \
             names.json, used.bin and escrow/ together from one backup of the directory, or \
             move the whole directory aside to start afresh (its escrowed tips' senders then \
             take them back with their own copies). Nothing was changed",
            path.display(),
            committed.records,
            records.len() / 32,
            if named.is_some() {
                ", not starting with those"
            } else {
                ""
            },
        );
        if whole < bytes.len() {
            file.set_len(whole as u64)?;
            file.sync_all()?;
        }
        let (addresses, _) = records.as_chunks::<32>();
        let set = addresses.iter().copied().collect();
        let mut hash = <sha2::Sha256 as sha2::Digest>::new();
        sha2::Digest::update(&mut hash, records);
        Ok(Self {
            set,
            file,
            len: whole as u64,
            hash,
        })
    }

    fn contains(&self, address: &str) -> bool {
        address_bytes(address).is_some_and(|a| self.set.contains(&a))
    }

    /// Record `addresses` (hex) used, durably, before anything hands them
    /// out. An append that fails may have written part of a record: the
    /// file is cut back to its last whole record then, and again before
    /// the next append if that failed too, so every record starts on a
    /// 32-byte boundary and none recorded whole is read back split.
    fn add(&mut self, addresses: &[String]) -> std::io::Result<()> {
        use std::io::Write;
        let fresh: Vec<[u8; 32]> = addresses
            .iter()
            .filter_map(|a| address_bytes(a))
            .filter(|a| !self.set.contains(a))
            .collect();
        if fresh.is_empty() {
            return Ok(());
        }
        if self.file.metadata()?.len() != self.len {
            self.file.set_len(self.len)?;
            self.file.sync_data()?;
        }
        let bytes = fresh.concat();
        if let Err(e) = self
            .file
            .write_all(&bytes)
            .and_then(|()| self.file.sync_data())
        {
            // Best effort: what is left is cut before the next append.
            let _ = self
                .file
                .set_len(self.len)
                .and_then(|()| self.file.sync_data());
            return Err(e);
        }
        self.len += bytes.len() as u64;
        sha2::Digest::update(&mut self.hash, &bytes);
        self.set.extend(fresh);
        Ok(())
    }
}

/// What an operator does about a path the names service could not inspect
/// at start-up, after its error.
const UNREADABLE: &str = ": the names service starts only once it can tell what its data \
                          directory holds. Give the user it runs as access to that directory \
                          and everything in it, then start it again. Nothing was changed";

/// What is at `path`: `None` only when nothing is (`NotFound`). Any other
/// failure to look is returned, never taken as absence: a directory that
/// cannot be read may hold what start-up must not overlook.
fn inspect(path: &std::path::Path) -> anyhow::Result<Option<std::fs::Metadata>> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("inspecting {}{UNREADABLE}", path.display())),
    }
}

/// Where `path` is on the filesystem: absolute, every symbolic link of
/// the part that exists resolved, and `.` and `..` taken as the
/// filesystem takes them, a component at a time, so that two paths to one
/// directory resolve alike, whether or not it exists yet. Only a part that
/// is not there (`NotFound`) is taken as named; a component that cannot be
/// looked at is refused.
fn resolve(path: &std::path::Path) -> anyhow::Result<PathBuf> {
    use std::path::Component;
    let absolute =
        std::path::absolute(path).with_context(|| format!("resolving {}", path.display()))?;
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => resolved.push(component),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                // A link resolved here, the rest is taken from where it
                // points; a part that does not exist yet is taken as named.
                match std::fs::canonicalize(&resolved) {
                    Ok(real) => resolved = real,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!(
                                "resolving {} (at {}): the names service is refused a data \
                                 directory it cannot place beside the other services'. Give \
                                 the user it runs as access to every directory on that path, \
                                 then start it again. Nothing was changed",
                                path.display(),
                                resolved.display()
                            )
                        });
                    }
                }
            }
        }
    }
    Ok(resolved)
}

/// An address's 32 bytes from its hex.
fn address_bytes(address: &str) -> Option<[u8; 32]> {
    hex::decode(address).ok()?.try_into().ok()
}

/// How a names sign-in ended: `#names=<outcome>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamesOutcome {
    /// X signed the account in: the redirect carries a one-time `code`
    /// for it, which binds nothing until a wallet registers with it.
    SignedIn,
    /// No such login under way: expired, used, or another browser's.
    Expired,
    /// X did not sign the user in.
    Denied,
    /// X failed.
    Failed,
}

impl NamesOutcome {
    pub fn code(self) -> &'static str {
        match self {
            NamesOutcome::SignedIn => "signed_in",
            NamesOutcome::Expired => "expired",
            NamesOutcome::Denied => "denied",
            NamesOutcome::Failed => "failed",
        }
    }
}

/// A names sign-in's return to the wallet ([`Names::signed_in`]): the
/// one-time code, the handle normalised, and the account's numeric X id,
/// which the wallet derives the account's name key from before it signs the
/// registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedIn {
    pub code: String,
    pub handle: String,
    pub id: String,
}

/// The normalised handle of a sign-in X answered for the account
/// `user_id`, now `handle`, or None (said on stderr) if either is not one:
/// an id is 1 to 32 ASCII digits, as a wallet reads an X id.
fn checked_sign_in(user_id: &str, handle: &str) -> Option<String> {
    if !(1..=32).contains(&user_id.len()) || !user_id.bytes().all(|b| b.is_ascii_digit()) {
        eprintln!("names: X answered an account id that is not one");
        return None;
    }
    let handle = names::normalise_handle(handle);
    if handle.is_none() {
        eprintln!("names: X answered a handle that is not one");
    }
    handle
}

/// A sign-in's return as the wallet app reads it, in a fragment:
/// `names=signed_in&code=C&handle=H&id=I`. The names service's own sign-in
/// ends at the wallet app with it, and a faucet sign-in a wallet launched
/// ends at the faucet's app with it, beside the faucet's outcome, for the
/// faucet page to offer to the wallet.
pub fn signed_in_fragment(signed_in: &SignedIn) -> String {
    oauth2::url::form_urlencoded::Serializer::new(String::new())
        .append_pair("names", NamesOutcome::SignedIn.code())
        .append_pair("code", &signed_in.code)
        .append_pair("handle", &signed_in.handle)
        .append_pair("id", &signed_in.id)
        .finish()
}

/// The `Content-Security-Policy` of a CLI sign-in's result page
/// ([`cli_page`]): it loads nothing, runs nothing, submits nowhere and is
/// framed by no other page.
pub const CLI_PAGE_POLICY: &str =
    "default-src 'none'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// The result page a sign-in the CLI started (`/names/login/x?cli=1`) ends
/// at, instead of the wallet app: a page of the names service's own, which
/// a person reads in the browser that signed in and acts on in a terminal.
/// Signed in, it shows the command that registers the code,
/// `shielded_csv wallet name register --code=C --id=I --service="S"` (each value
/// joined to its flag, so a code that starts with `-` is no option, and the
/// origin quoted for the shell), `S` the origin
/// of this service as the faucet serves it (`service`, its `[faucet] url`'s,
/// the label a campaign sign-in's return carries too), which `name
/// register` compares with the names service it is configured with before
/// it sends the code. The code is in the page's body and in no address. Any
/// other outcome, or no origin to name, says that nothing was bound. Every
/// value shown is escaped as HTML text; the page holds no script, style or
/// link, and is served under [`CLI_PAGE_POLICY`].
pub fn cli_page(
    outcome: NamesOutcome,
    signed_in: Option<&SignedIn>,
    service: Option<&str>,
) -> String {
    const AGAIN: &str = "Run <code>shielded_csv wallet name login-url</code> to sign in again.";
    let (title, body) = match (outcome, signed_in, service) {
        (NamesOutcome::SignedIn, Some(signed_in), Some(service)) => (
            format!("Signed in to X as @{}", html_text(&signed_in.handle)),
            format!(
                "<p>To bind this X account to your wallet, run this within {} minutes, with \
                 the wallet options (such as <code>--keyfile</code>) that you ran \
                 <code>shielded_csv wallet name login-url</code> with:</p>\n\
                 <pre><code>shielded_csv wallet name register --code={} --id={} --service={}</code></pre>\n\
                 <p>The code works once. Keep it to yourself: whoever registers it first \
                 binds this X account to their wallet. Nothing is bound until the command \
                 runs.</p>",
                CODE_TTL_SECS / 60,
                html_text(&signed_in.code),
                html_text(&signed_in.id),
                html_text(&shell_word(service)),
            ),
        ),
        (NamesOutcome::Expired, ..) => (
            "Sign-in not finished".to_owned(),
            format!(
                "<p>This sign-in is no longer under way: it expired, was used already, or \
                 was started in another browser. Nothing was bound. {AGAIN}</p>"
            ),
        ),
        (NamesOutcome::Denied, ..) => (
            "Sign-in not finished".to_owned(),
            format!("<p>X did not sign you in. Nothing was bound. {AGAIN}</p>"),
        ),
        _ => (
            "Sign-in not finished".to_owned(),
            format!("<p>The sign-in could not be finished. Nothing was bound. {AGAIN}</p>"),
        ),
    };
    format!(
        "<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <title>X sign-in</title>\n</head>\n<body>\n<h1>{title}</h1>\n{body}\n</body>\n</html>\n"
    )
}

/// `text` as one word of a command line, for the shells a user may paste
/// it into. In double quotes, which a POSIX shell and Windows' cmd.exe and
/// PowerShell all take off, where the brackets of an IPv6 origin are no
/// filename pattern to zsh: an origin holds nothing those shells read
/// inside double quotes. Text that does hold such a character is put in
/// single quotes instead, where a POSIX shell reads nothing.
fn shell_word(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "-._~:/[]@%+,=".contains(c);
    if text.chars().all(plain) {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// `text` as HTML text, in an element or a quoted attribute.
fn html_text(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            c => escaped.push(c),
        }
    }
    escaped
}

/// How long a sign-in's code can be registered with.
pub const CODE_TTL_SECS: u64 = 600;
/// The most sign-in codes held at once; a new one beyond it drops the
/// oldest.
const MAX_CODES: usize = 10_000;
/// The most bindings held suspended in memory alone ([`Names::unsaved`]);
/// a sign-in that would add one beyond it fails instead.
const MAX_UNSAVED: usize = if cfg!(test) { 2 } else { 1_000 };

/// An X account a sign-in verified, waiting for a wallet to register it:
/// what X said of it then.
struct SignIn {
    user_id: String,
    handle: String,
    /// Its display name, cleaned ([`names::display_name`]).
    name: String,
    expires_at: u64,
}

/// A refusal: its HTTP status and `{ error }` code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused(pub StatusCode, pub &'static str);

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        (self.0, Json(serde_json::json!({ "error": self.1 }))).into_response()
    }
}

type Answer<T> = Result<T, Refused>;

/// The clock, Unix seconds; replaceable for tests.
pub type Clock = Box<dyn Fn() -> u64 + Send + Sync>;

pub struct Names {
    /// The escrow accounts' network: the faucet's, pulling from `courier`.
    network: Network,
    transport: SharedTransport,
    /// The faucet's prover, which the escrow accounts prove with.
    prover: NetworkProver,
    chain: Chain,
    courier: String,
    app: Url,
    escrow_days: u32,
    max_bundles: u32,
    max_per_handle: u32,
    max_escrows: u32,
    escrow_dir: PathBuf,
    /// The registry and escrow ledger, written whole on every change.
    book: Mutex<Book>,
    file: FileStorage,
    /// Every address handed out ([`Used`]); taken while the book's lock is
    /// held, after it.
    used: std::sync::Mutex<Used>,
    /// How many copies of the registry calls have made ([`Self::copy`]).
    #[cfg(test)]
    copies: std::sync::atomic::AtomicUsize,
    /// Held while an escrow account is opened, so that two operations never
    /// run one account at once: an upload, a claim from its verification
    /// to its sweep, one account of the poll's at a time, and an
    /// acknowledgement. A listing never waits for it.
    accounts: Mutex<()>,
    /// Escrow keyfiles in no record that the poll keeps (they may hold a
    /// sweep) and has said so of once.
    kept_orphans: std::sync::Mutex<std::collections::HashSet<String>>,
    /// Verified sign-ins by their one-time code, in memory.
    codes: std::sync::Mutex<std::collections::HashMap<String, SignIn>>,
    /// Bindings, `(handle, account)`, a verified sign-in showed stale whose
    /// suspension could not be saved: refused (`503 storage`) wherever the
    /// handle resolves to them, and suspended again by every later
    /// [`Self::commit`], until one is saved without them. In memory only,
    /// at most [`MAX_UNSAVED`]; touched under the book's lock.
    unsaved: std::sync::Mutex<std::collections::BTreeSet<(String, String)>>,
    clock: std::sync::RwLock<Clock>,
    /// The most tips a page of a listing names: [`TIPS_PAGE`], less in tests.
    page: std::sync::atomic::AtomicUsize,
    /// X profile previews, when `profiles` is set.
    profiles: Option<crate::profiles::Profiles>,
}

fn system_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs()
}

/// The directory a names service with `data_dir` keeps the registry of
/// `network` in, with its handed-out addresses and escrow keyfiles:
/// `data_dir/<network id, hex>`.
pub fn registry_dir(data_dir: &std::path::Path, network: &NetworkId) -> PathBuf {
    data_dir.join(network.to_string())
}

/// A names service's configuration, checked ([`Names::prepare`]) before
/// anything is created, moved or opened, by it or by the component it is
/// served from: [`Names::open_prepared`] opens it.
pub struct Prepared {
    data_dir: PathBuf,
    app: Url,
    courier: String,
    escrow_days: u32,
    max_bundles: u32,
    max_per_handle: u32,
    max_escrows: u32,
    profiles: Option<crate::profiles::Profiles>,
}

impl Names {
    /// Check `section`, beside a faucet whose app is `faucet_app` and
    /// courier `faucet_courier`, touching nothing: what a component serving
    /// the names service does before it creates, moves or opens any state
    /// of its own, so that a configuration refused here has changed
    /// nothing. `reserved` names, with what each is, the directories other
    /// components may move aside or wipe (the faucet's own first): the data
    /// directory must lie neither inside one nor around one, compared where
    /// each resolves; a path that cannot be resolved (a directory on it
    /// that cannot be read) is refused, never taken as not there.
    pub fn prepare(
        section: &NamesSection,
        reserved: &[(&str, &std::path::Path)],
        faucet_app: &Url,
        faucet_courier: &str,
    ) -> anyhow::Result<Prepared> {
        let data_dir = section
            .data_dir
            .clone()
            .context("[names] data_dir is required: it holds the escrowed tips")?;
        let resolved = resolve(&data_dir)?;
        for (what, other) in reserved {
            let other = resolve(other)?;
            anyhow::ensure!(
                !resolved.starts_with(&other) && !other.starts_with(&resolved),
                "[names] data_dir {} is {} {what} ({}): that directory may be moved aside or \
                 wiped by its own service, and the escrowed tips must survive that. Set [names] \
                 data_dir to a directory of its own, outside every other service's. Nothing \
                 was changed",
                resolved.display(),
                if resolved.starts_with(&other) {
                    "inside"
                } else {
                    "around"
                },
                other.display()
            );
        }
        let app = match &section.app {
            Some(app) => Url::parse(app).context("parsing [names] app")?,
            None => faucet_app.clone(),
        };
        let courier = section
            .courier
            .clone()
            .unwrap_or_else(|| faucet_courier.to_owned());
        let escrow_days = section.escrow_days.unwrap_or(14);
        anyhow::ensure!(escrow_days >= 1, "[names] escrow_days must be at least 1");
        Ok(Prepared {
            data_dir,
            app,
            courier,
            escrow_days,
            max_bundles: section.max_bundles.unwrap_or(50),
            max_per_handle: section.max_escrows_per_handle.unwrap_or(100),
            max_escrows: section.max_escrows.unwrap_or(10_000),
            profiles: section
                .profiles
                .as_deref()
                .map(|base| crate::profiles::Profiles::new(base, Arc::new(system_now)))
                .transpose()?,
        })
    }

    /// [`Self::prepare`] and [`Self::open_prepared`].
    pub async fn open(
        network: Network,
        transport: SharedTransport,
        prover: NetworkProver,
        section: &NamesSection,
        reserved: &[(&str, &std::path::Path)],
        faucet_app: &Url,
        faucet_courier: &str,
    ) -> anyhow::Result<Self> {
        let prepared = Self::prepare(section, reserved, faucet_app, faucet_courier)?;
        Self::open_prepared(network, transport, prover, prepared).await
    }

    /// Open the names service a [`Prepared`] configuration names, in the
    /// directory its `data_dir` keeps for `network` ([`registry_dir`]): a
    /// network started over (another DA marker, consensus version or pinned
    /// key) starts a registry of its own there, and every earlier
    /// network's stays beside it as it was. The directory must be new
    /// (nothing kept in it; it is then written whole, the registry last) or
    /// whole and consistent
    /// (`names.json`, `used.bin` holding at least the addresses the
    /// registry was written after, `escrow/` and every held or claimed
    /// escrow's keyfile): anything else is refused, nothing changed, saying
    /// what to do. What cannot be inspected (a directory that cannot be
    /// read, say) is refused too, never taken as not there.
    pub async fn open_prepared(
        network: Network,
        transport: SharedTransport,
        prover: NetworkProver,
        prepared: Prepared,
    ) -> anyhow::Result<Self> {
        let Prepared {
            data_dir,
            app,
            courier,
            escrow_days,
            max_bundles,
            max_per_handle,
            max_escrows,
            profiles,
        } = prepared;
        let root = data_dir;
        let data_dir = registry_dir(&root, &network.id());
        // A registry at the top of the configured directory is no
        // network's that this service reads: it stays as it is, and this
        // network's is kept in the directory of its own.
        if inspect(&root.join("names.json"))?.is_some() {
            eprintln!(
                "names: {} is not read: each network's registry is kept in a directory of its \
                 own, this network's in {}. It is left as it is",
                root.join("names.json").display(),
                data_dir.display()
            );
        }
        let escrow_dir = data_dir.join("escrow");
        let path = data_dir.join("names.json");
        let used_path = data_dir.join("used.bin");
        // Locked before anything is read, so two starts never both find
        // the directory new.
        let file = FileStorage::open(&path)
            .with_context(|| format!("opening {}{UNREADABLE}", path.display()))?;
        let loaded = file
            .load()
            .await
            .map_err(|e| anyhow::anyhow!(e))
            .with_context(|| format!("reading {}{UNREADABLE}", path.display()))?;
        let (book, used) = match loaded {
            Some(bytes) => {
                let book = read_book(&bytes, &path, &network.id())?;
                let whole = |what: &str| {
                    format!(
                        "the names registry {} is there but {what}: the data directory is not \
                         whole. Restore names.json, used.bin and escrow/ together from one \
                         backup of it, or move the whole directory aside to start afresh (its \
                         escrowed tips' senders then take them back with their own copies). \
                         Nothing was changed",
                        path.display()
                    )
                };
                anyhow::ensure!(
                    inspect(&used_path)?.is_some_and(|m| m.is_file()),
                    whole("used.bin, its record of every address handed out, is missing")
                );
                anyhow::ensure!(
                    inspect(&escrow_dir)?.is_some_and(|m| m.is_dir()),
                    whole("escrow/, the escrow accounts' keyfiles, is missing")
                );
                for (address, record) in &book.escrows {
                    if matches!(record.held, Custody::TakenBack { .. }) {
                        continue;
                    }
                    let keyfile = escrow_dir.join(format!("{address}.bin"));
                    anyhow::ensure!(
                        inspect(&keyfile)?.is_some_and(|m| m.is_file()),
                        whole(&format!("escrow {address}'s keyfile is missing"))
                    );
                }
                let used = Used::open(&used_path, false, &book.used)?;
                (book, used)
            }
            None => {
                // New only if nothing was ever kept here: a first start
                // writes the escrow directory and used.bin, then the
                // registry, so one cut short leaves both empty. Only what
                // is not there is absent: anything that cannot be read is
                // refused.
                let recorded =
                    inspect(&used_path)?.is_some_and(|m| m.len() > USED_MAGIC.len() as u64);
                let escrowed = match std::fs::read_dir(&escrow_dir) {
                    Ok(mut entries) => entries
                        .next()
                        .transpose()
                        .with_context(|| format!("listing {}{UNREADABLE}", escrow_dir.display()))?
                        .is_some(),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!("listing {}{UNREADABLE}", escrow_dir.display())
                        });
                    }
                };
                anyhow::ensure!(
                    !recorded && !escrowed,
                    "the names data_dir {} holds {} but no names.json, the registry they belong \
                     to: it is not whole. Put back the names.json from the same backup as the \
                     rest, or move the whole directory aside to start afresh (its escrowed \
                     tips' senders then take them back with their own copies). Nothing was \
                     changed",
                    data_dir.display(),
                    match (recorded, escrowed) {
                        (true, true) => "escrow keyfiles and handed-out addresses (used.bin)",
                        (true, false) => "handed-out addresses (used.bin)",
                        _ => "escrow keyfiles",
                    }
                );
                std::fs::create_dir_all(&escrow_dir)
                    .with_context(|| format!("creating {}", escrow_dir.display()))?;
                let used = Used::open(&used_path, true, &UsedLog::default())?;
                let book = Book {
                    network: network.id().to_string(),
                    used: used.log(),
                    ..Book::default()
                };
                file.save(&serde_json::to_vec(&book).expect("the registry serialises"))
                    .await
                    .map_err(|e| anyhow::anyhow!(e))
                    .with_context(|| format!("writing {}", path.display()))?;
                (book, used)
            }
        };
        Ok(Self {
            chain: network.chain,
            network: Network {
                courier: Some(courier.clone()),
                backup: None,
                ..network
            },
            transport,
            prover,
            courier,
            app,
            escrow_days,
            max_bundles,
            max_per_handle,
            max_escrows,
            escrow_dir,
            book: Mutex::new(book),
            file,
            used: std::sync::Mutex::new(used),
            #[cfg(test)]
            copies: Default::default(),
            accounts: Mutex::new(()),
            kept_orphans: Default::default(),
            codes: Default::default(),
            unsaved: Default::default(),
            clock: std::sync::RwLock::new(Box::new(system_now)),
            page: std::sync::atomic::AtomicUsize::new(TIPS_PAGE),
            profiles,
        })
    }

    /// Replace the clock (Unix seconds), as a test does to age tips.
    pub fn set_clock(&self, clock: Clock) {
        *self.clock.write().unwrap() = clock;
    }

    pub(crate) fn now(&self) -> u64 {
        (self.clock.read().unwrap())()
    }

    /// A copy of `book` to change and [`Self::commit`]: made only once a
    /// call has found it must change the registry, since it copies every
    /// name and escrow under the registry's lock.
    fn copy(&self, book: &Book) -> Book {
        #[cfg(test)]
        self.copies
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        book.clone()
    }

    async fn save(&self, book: &Book) -> Answer<()> {
        let bytes = serde_json::to_vec(book).expect("the registry serialises");
        self.file.save(&bytes).await.map_err(|e| {
            eprintln!("names: could not save the registry: {e}");
            Refused(StatusCode::SERVICE_UNAVAILABLE, "storage")
        })
    }

    /// Make `next`, a changed copy of `book`, the registry once it is
    /// written: every change is made to a copy and served only once it is
    /// durable, so a change that cannot be saved (`503 storage`) is not
    /// seen by any later call, nor made permanent by a later save.
    ///
    /// A save can fail after its file has replaced the registry's (the
    /// directory then cannot be synced): the registry's file, not what a
    /// call was told, would then decide what a restart serves. So a failed
    /// save puts the registry as served (`book`) back in its place, and
    /// the file is then read back and is what is served from here on: the
    /// change is refused (`503 storage`) while the file holds `book`, and
    /// taken, the call answered as made, only if the file still holds
    /// `next` (writing `book` back failed before it replaced anything).
    /// The answer, the registry served and the file then agree, through a
    /// restart too. Only storage that can neither be written nor read back
    /// leaves that open: the change is then refused and not served, and a
    /// restart reads whatever the file kept.
    ///
    /// Each registry written names `used.bin` as it stands then
    /// ([`Book::used`]): every record in it was appended and synced before
    /// (under the book's lock, which every append is made under), so the
    /// registry on disk never names a record the log does not hold.
    ///
    /// Every suspension held unsaved ([`Self::unsaved`]) is made in `next`
    /// too, and dropped once `next` is the registry.
    async fn commit(&self, book: &mut Book, mut next: Book) -> Answer<()> {
        let log = self.used.lock().unwrap().log();
        next.used = log.clone();
        book.used = log;
        for (handle, id) in self.unsaved.lock().unwrap().iter() {
            if let Some(name) = next.names.get_mut(id)
                && name.handle == *handle
            {
                name.handle.clear();
            }
        }
        let Err(refused) = self.save(&next).await else {
            *book = next;
            self.unsaved.lock().unwrap().clear();
            return Ok(());
        };
        if self.save(book).await.is_err() {
            let held = self.file.load().await.ok().flatten();
            let next_bytes = serde_json::to_vec(&next).expect("the registry serialises");
            if held.as_deref() == Some(next_bytes.as_slice()) {
                eprintln!(
                    "names: the registry's file holds a change its directory could not be \
                     synced for, and could not be put back: serving it"
                );
                *book = next;
                self.unsaved.lock().unwrap().clear();
                return Ok(());
            }
        }
        Err(refused)
    }

    /// Refuse `handle` resolving to `user_id`'s binding while that binding
    /// is suspended unsaved ([`Self::unsaved`]): `503 storage`, so that a
    /// sender neither pays the account X no longer says holds the handle
    /// nor escrows against a registry that cannot save.
    fn refuse_unsaved(&self, handle: &str, user_id: &str) -> Answer<()> {
        let unsaved = self.unsaved.lock().unwrap();
        if unsaved.contains(&(handle.to_owned(), user_id.to_owned())) {
            return Err(Refused(StatusCode::SERVICE_UNAVAILABLE, "storage"));
        }
        Ok(())
    }

    pub fn status(&self) -> Status {
        Status {
            network: self.network.id().to_string(),
            courier: self.courier.clone(),
            escrow_days: self.escrow_days,
            max_bundles: self.max_bundles,
            login: "login/x".into(),
        }
    }

    /// The app, with a sign-in's outcome and, once signed in, its code,
    /// handle and account id, in the fragment (replacing any the app's
    /// address has, [`signed_in_fragment`]): a browser sends no fragment to
    /// the app's server, so the one-time code reaches neither it nor its
    /// logs, only the page.
    pub fn back(&self, outcome: NamesOutcome, signed_in: Option<&SignedIn>) -> String {
        let fragment = match signed_in {
            Some(signed_in) => signed_in_fragment(signed_in),
            None => oauth2::url::form_urlencoded::Serializer::new(String::new())
                .append_pair("names", outcome.code())
                .finish(),
        };
        let mut url = self.app.clone();
        url.set_fragment(Some(&fragment));
        url.to_string()
    }

    /// X's word, at a verified sign-in, that the account `user_id` (a
    /// checked id) holds `handle` (normalised) now: the step every verified
    /// X sign-in takes, under the registry's lock `book`, before anything
    /// is confirmed to it. It suspends the bindings it shows stale and
    /// drops the sign-in codes it supersedes, as [`Self::signed_in`]
    /// describes: whether the sign-in may go on, false when the suspension
    /// cannot be saved (the stale bindings are then refused from memory,
    /// [`Self::unsaved`], all the same).
    async fn witness_locked(&self, book: &mut Book, user_id: &str, handle: &str) -> bool {
        let is_stale = |id: &String, held: &Name| {
            !held.handle.is_empty()
                && ((*id != user_id && held.handle == handle)
                    || (*id == user_id && held.handle != handle))
        };
        let now = self.now();
        let supersede = |codes: &mut std::collections::HashMap<String, SignIn>| {
            codes.retain(|_, s| s.expires_at > now && s.user_id != user_id && s.handle != handle);
        };
        let stale: Vec<(String, String)> = book
            .names
            .iter()
            .filter(|(id, held)| is_stale(id, held))
            .map(|(id, held)| (held.handle.clone(), id.clone()))
            .collect();
        if !stale.is_empty() {
            let mut next = self.copy(book);
            for (_, id) in &stale {
                next.names.get_mut(id).expect("found above").handle.clear();
            }
            if self.commit(book, next).await.is_err() {
                // X has said these bindings are stale: they are refused
                // from here on all the same, held in memory until a save
                // holds them, unless that would pass the bound.
                let mut unsaved = self.unsaved.lock().unwrap();
                let new = stale.iter().filter(|s| !unsaved.contains(*s)).count();
                if unsaved.len() + new > MAX_UNSAVED {
                    eprintln!("names: too many suspensions wait to be saved: sign-in refused");
                } else {
                    unsaved.extend(stale);
                    supersede(&mut self.codes.lock().unwrap());
                }
                return false;
            }
        }
        supersede(&mut self.codes.lock().unwrap());
        true
    }

    /// A sign-in X verified for the account `user_id`, now `handle` and
    /// named `name`: a fresh one-time code (128 random bits) a wallet
    /// registers it with within [`CODE_TTL_SECS`], with the handle
    /// normalised and the id, as the sign-in's return carries them. Binds
    /// nothing.
    ///
    /// A sign-in is X's word on who holds a handle at that moment, and a
    /// newer one supersedes every older one it contradicts: codes still
    /// outstanding for the same account (whose handle may have changed
    /// since) or for the same handle (which may have changed hands since)
    /// are dropped, so a registration only ever applies the latest thing X
    /// said about an account or a handle, never undoing a newer one.
    ///
    /// It also suspends every binding it shows stale, before the code is
    /// handed out: another account registered under `handle` (X gave the
    /// handle away), and this account's own registration under another
    /// handle (it renamed). Their handle is cleared and written
    /// ([`Self::commit`]), so lookups and key queries answer those handles
    /// unregistered from then on, through a restart too: a tip goes to
    /// escrow, and a sender's kept bundle is reported changed, rather than
    /// pay an account X no longer says holds the handle. Nothing else of
    /// theirs goes (bundles, upload hints, claimed payouts, all kept by
    /// account or key), and the account is active again under whichever
    /// handle its next registration names. The new binding is made only
    /// when the code is registered; a code that expires unredeemed leaves
    /// the handle unregistered. None (the sign-in fails) if the
    /// suspension cannot be saved: the stale bindings are then refused all
    /// the same, `503 storage`, from memory ([`Self::unsaved`]) until a
    /// later save holds the suspension or a newer registration replaces
    /// it. Never written, that does not survive a restart, which serves
    /// what was last saved until the new owner signs in again. Past
    /// [`MAX_UNSAVED`] held, the sign-in fails and holds nothing more.
    pub async fn signed_in(&self, user_id: &str, handle: &str, name: &str) -> Option<SignedIn> {
        let handle = checked_sign_in(user_id, handle)?;
        let mut book = self.book.lock().await;
        if !self.witness_locked(&mut book, user_id, &handle).await {
            return None;
        }
        let now = self.now();
        let code = oauth2::CsrfToken::new_random().secret().clone();
        let mut codes = self.codes.lock().unwrap();
        if codes.len() >= MAX_CODES
            && let Some(oldest) = codes
                .iter()
                .min_by_key(|(_, s)| s.expires_at)
                .map(|(c, _)| c.clone())
        {
            codes.remove(&oldest);
        }
        codes.insert(
            code.clone(),
            SignIn {
                user_id: user_id.to_owned(),
                handle: handle.clone(),
                name: names::display_name(name),
                expires_at: now + CODE_TTL_SECS,
            },
        );
        Some(SignedIn {
            code,
            handle,
            id: user_id.to_owned(),
        })
    }

    /// Settle a code [`Self::signed_in`] issued and its caller held back:
    /// with `release`, the sign-in back, for the wallet, if its code is
    /// still outstanding and unexpired; else, or if it is not, None, and
    /// the code is withdrawn. A newer sign-in that contradicts this one
    /// (its account or its handle) drops the code when it is recorded
    /// ([`Self::witness_locked`]), before its own code can be registered,
    /// so a code found here still applies the latest thing X said about
    /// its account and its handle.
    pub(crate) fn release(&self, signed_in: SignedIn, release: bool) -> Option<SignedIn> {
        let now = self.now();
        let mut codes = self.codes.lock().unwrap();
        let current = codes.get(&signed_in.code).is_some_and(|s| {
            s.expires_at > now && s.user_id == signed_in.id && s.handle == signed_in.handle
        });
        if release && current {
            return Some(signed_in);
        }
        codes.remove(&signed_in.code);
        None
    }

    /// Whether a sign-in code for the account `user_id` is outstanding.
    #[cfg(test)]
    pub(crate) fn holds_code_for(&self, user_id: &str) -> bool {
        let now = self.now();
        self.codes
            .lock()
            .unwrap()
            .values()
            .any(|s| s.user_id == user_id && s.expires_at > now)
    }

    /// Bind the account a sign-in's `code` names to the key that signed
    /// `signed` (`register` as [`names::REGISTER_HANDLE`], arguments the
    /// code, `replace` and `user_id`). `user_id` is the account the wallet
    /// derived the key for, from the sign-in's return: an id that is not
    /// the code's account is refused (`409 account`), the code kept, so no
    /// account is bound to a key its wallet made for another. An account
    /// bound to another key is refused unless `replace`. The code is spent
    /// once the account is bound.
    pub async fn register(
        &self,
        signed: &Signed,
        code: &str,
        replace: bool,
        user_id: &str,
    ) -> Answer<Registration> {
        let replace_arg = if replace { "true" } else { "false" };
        if signed.handle != names::REGISTER_HANDLE {
            return Err(Refused(StatusCode::BAD_REQUEST, "handle"));
        }
        let key = self.verified(signed, "register", &[code, replace_arg, user_id])?;
        // Registrations run one at a time under the registry's lock, and the
        // code is read and spent within it: two registrations with one code
        // cannot both find it unspent.
        let mut book = self.book.lock().await;
        let now = self.now();
        let (user_id, handle, display) = {
            let codes = self.codes.lock().unwrap();
            let sign_in = codes
                .get(code)
                .filter(|s| s.expires_at > now)
                .ok_or(Refused(StatusCode::NOT_FOUND, "code"))?;
            if sign_in.user_id != user_id {
                return Err(Refused(StatusCode::CONFLICT, "account"));
            }
            (
                sign_in.user_id.clone(),
                sign_in.handle.clone(),
                sign_in.name.clone(),
            )
        };
        let outcome = match book.names.get(&user_id) {
            Some(name) if name.key == key => "registered",
            Some(_) if !replace => return Err(Refused(StatusCode::CONFLICT, "bound")),
            Some(_) => "rekeyed",
            None => "registered",
        };
        let mut next = self.copy(&book);
        // X gives a handle to one account at a time: another record still
        // holding it belongs to an account that has renamed since.
        for (id, name) in next.names.iter_mut() {
            if *id != user_id && name.handle == handle {
                name.handle.clear();
            }
        }
        let Book {
            names: registry,
            held,
            hints,
            ..
        } = &mut next;
        let name = registry.entry(user_id.clone()).or_insert_with(|| Name {
            handle: handle.clone(),
            key: key.clone(),
            registered_at: now,
            bundles: Vec::new(),
            last_resort: None,
            name: String::new(),
        });
        name.handle = handle;
        name.name = display;
        if name.key != key {
            name.key = key;
            name.registered_at = now;
            for request in name.bundles.drain(..) {
                if let Some(address) = bundle_address(&request) {
                    held.remove(&address);
                }
            }
            self.retire_last_resort(name, held)?;
            // The hints are kept by key ([`Book::hints`]): the key bound
            // before reads its own still ([`Self::issued`]), and a key
            // bound again uploads on the footing of its own.
        }
        let account = self.account_of(user_id.clone(), name, hints);
        // This sign-in is newer than any suspension held unsaved for its
        // handle or its account: the binding replaces them, or they come
        // back if it cannot be saved.
        let replaced: Vec<(String, String)> = {
            let mut unsaved = self.unsaved.lock().unwrap();
            let replaced = unsaved
                .iter()
                .filter(|(h, id)| *h == account.handle || *id == user_id)
                .cloned()
                .collect::<Vec<_>>();
            for entry in &replaced {
                unsaved.remove(entry);
            }
            replaced
        };
        if let Err(refused) = self.commit(&mut book, next).await {
            self.unsaved.lock().unwrap().extend(replaced);
            return Err(refused);
        }
        // Spent only once the binding is written, still under the lock: a
        // refusal leaves it for a retry with `replace`.
        self.codes.lock().unwrap().remove(code);
        drop(book);
        Ok(Registration {
            outcome: outcome.into(),
            account,
        })
    }

    fn by_handle<'a>(book: &'a Book, handle: &str) -> Option<(&'a String, &'a Name)> {
        book.names
            .iter()
            .find(|(_, name)| !name.handle.is_empty() && name.handle == handle)
    }

    /// Look `handle` up, taking one of its bundles. The registry is copied
    /// only when a bundle is taken: a lookup of a handle no wallet has
    /// registered, or one with no unused pairwise bundles, changes nothing.
    pub async fn lookup(&self, handle: &str) -> Answer<Registered> {
        let handle =
            names::normalise_handle(handle).ok_or(Refused(StatusCode::BAD_REQUEST, "handle"))?;
        let mut book = self.book.lock().await;
        let (user_id, name) = Self::by_handle(&book, &handle)
            .ok_or(Refused(StatusCode::NOT_FOUND, "not_registered"))?;
        self.refuse_unsaved(&handle, user_id)?;
        // A bundle `used.bin` names already is never handed out: the
        // registry may be behind the log (a stop after the record was
        // appended, or a registry restored alone), and the address may have
        // been answered. Those it passes over are dropped with the one taken.
        let skipped = {
            let used = self.used.lock().unwrap();
            name.bundles
                .iter()
                .take_while(|r| bundle_address(r).is_some_and(|a| used.contains(&a)))
                .count()
        };
        let request = name
            .bundles
            .get(skipped)
            .ok_or(Refused(StatusCode::SERVICE_UNAVAILABLE, "exhausted"))?;
        let answer = Registered {
            handle,
            user_id: user_id.clone(),
            key: name.key.clone(),
            request: request.clone(),
            last_resort: false,
            name: name.name.clone(),
        };
        // Recorded used, then written out, before it is answered: a bundle
        // is handed out once, ever.
        let address = bundle_address(request);
        if let Some(address) = &address {
            self.mark_used(std::slice::from_ref(address))?;
        }
        let mut next = self.copy(&book);
        let gone: Vec<String> = next
            .names
            .get_mut(&answer.user_id)
            .expect("found above")
            .bundles
            .drain(..=skipped)
            .collect();
        for address in gone.iter().filter_map(|r| bundle_address(r)) {
            next.held.remove(&address);
        }
        self.commit(&mut book, next).await?;
        Ok(answer)
    }

    /// Record `addresses` (hex) handed out, durably ([`Used`]).
    fn mark_used(&self, addresses: &[String]) -> Answer<()> {
        self.used.lock().unwrap().add(addresses).map_err(|e| {
            eprintln!("names: could not record addresses handed out: {e}");
            Refused(StatusCode::SERVICE_UNAVAILABLE, "storage")
        })
    }

    /// Who `handle` names — its account's X id and name key — taking no
    /// bundle: how a sender that kept a bundle for the handle checks it
    /// still names the same wallet.
    pub async fn key(&self, handle: &str) -> Answer<NameKey> {
        let handle =
            names::normalise_handle(handle).ok_or(Refused(StatusCode::BAD_REQUEST, "handle"))?;
        let book = self.book.lock().await;
        let (user_id, name) = Self::by_handle(&book, &handle)
            .ok_or(Refused(StatusCode::NOT_FOUND, "not_registered"))?;
        self.refuse_unsaved(&handle, user_id)?;
        Ok(NameKey {
            handle,
            user_id: user_id.clone(),
            key: name.key.clone(),
            name: name.name.clone(),
        })
    }

    /// Refuse a call that names another network than this service's (`409
    /// network`): its caller's wallet is of that network, and cannot use
    /// this one's addresses or escrow accounts, nor this one take its
    /// requests as addresses of its own.
    pub fn on_network(&self, network: &str) -> Answer<()> {
        if network == self.network.id().to_string() {
            Ok(())
        } else {
            Err(Refused(StatusCode::CONFLICT, "network"))
        }
    }

    /// The key that signed `signed`, a call `purpose` with `arguments`, for
    /// this service's network, within [`names::FRESHNESS_SECS`] of now. A
    /// call naming another network is refused as such (`409 network`)
    /// before anything else, and one that does not verify for this network,
    /// whichever it names, is `401 signature`.
    fn verified(&self, signed: &Signed, purpose: &str, arguments: &[&str]) -> Answer<String> {
        let network = self.network.id();
        if !signed.names_network(&network) {
            return Err(Refused(StatusCode::CONFLICT, "network"));
        }
        let key = signed
            .verify(&network, purpose, arguments, self.now())
            .ok_or(Refused(StatusCode::UNAUTHORIZED, "signature"))?;
        Ok(hex::encode(key.to_bytes()))
    }

    /// The name a signed call `purpose` with `arguments` is made as: the
    /// one whose handle it names and whose key signed it.
    fn authenticate<'a>(
        &self,
        book: &'a Book,
        signed: &Signed,
        purpose: &str,
        arguments: &[&str],
    ) -> Answer<(String, &'a Name)> {
        let key = self.verified(signed, purpose, arguments)?;
        let handle = names::normalise_handle(&signed.handle)
            .filter(|h| *h == signed.handle)
            .ok_or(Refused(StatusCode::BAD_REQUEST, "handle"))?;
        let (user_id, name) = Self::by_handle(book, &handle)
            .ok_or(Refused(StatusCode::NOT_FOUND, "not_registered"))?;
        self.refuse_unsaved(&handle, user_id)?;
        if name.key != key {
            return Err(Refused(StatusCode::FORBIDDEN, "key"));
        }
        Ok((user_id.clone(), name))
    }

    fn account_of(
        &self,
        user_id: String,
        name: &Name,
        hints: &BTreeMap<String, KeyHint>,
    ) -> Account {
        // What `used.bin` names is never handed out ([`Self::lookup`]), so
        // it is neither counted unused nor held as the last resort: the
        // wallet uploads in its place.
        let used = self.used.lock().unwrap();
        let unused = |r: &String| bundle_address(r).is_none_or(|a| !used.contains(&a));
        Account {
            handle: name.handle.clone(),
            user_id,
            unused: name.bundles.iter().filter(|r| unused(r)).count() as u32,
            last_resort: name.last_resort.as_ref().is_some_and(unused),
            max_bundles: self.max_bundles,
            issued: hints.get(&name.key).map(|h| h.issued.clone()),
        }
    }

    pub async fn account(&self, signed: &Signed) -> Answer<Account> {
        let book = self.book.lock().await;
        let (user_id, name) = self.authenticate(&book, signed, "account", &[])?;
        Ok(self.account_of(user_id, name, &book.hints))
    }

    /// The upload hint the service keeps for the key that signed an
    /// `issued` call ([`Book::hints`]), made as no handle
    /// ([`names::REGISTER_HANDLE`]): the key alone names it, whatever
    /// became of the handles and accounts it was bound to, so a wallet
    /// restored from a keyfile saved before its uploads takes up the
    /// addresses senders were given for it without knowing which handle
    /// it uploaded under. `null` for a key that keeps none.
    pub async fn issued(&self, signed: &Signed) -> Answer<names::IssuedHint> {
        if signed.handle != names::REGISTER_HANDLE {
            return Err(Refused(StatusCode::BAD_REQUEST, "handle"));
        }
        let key = self.verified(signed, "issued", &[])?;
        let book = self.book.lock().await;
        Ok(names::IssuedHint {
            issued: book.hints.get(&key).map(|h| h.issued.clone()),
        })
    }

    /// The request of `bundle`, if it is a bundle `key` may hand out:
    /// signed by it for this network ([`names::sign_bundle`]), its request
    /// one of this network's, signed by the key of its address, naming a
    /// courier and no amount.
    fn bundle(&self, bundle: &str, key: &str) -> Option<PaymentRequest> {
        let key = names::parse_key(key)?;
        let request = names::open_bundle(&key, &self.network.id(), bundle)?;
        let request = PaymentRequest::parse(request, self.chain, self.network.id()).ok()?;
        (request.courier.is_some() && request.amount.is_none()).then_some(request)
    }

    /// Drop `name`'s last-resort bundle, its address recorded used first
    /// ([`Used`]): a bundle handed to any number of senders is never one
    /// handed to one, nor a last resort again.
    fn retire_last_resort(
        &self,
        name: &mut Name,
        held: &mut std::collections::HashSet<String>,
    ) -> Answer<()> {
        if let Some(address) = name.last_resort.as_deref().and_then(bundle_address) {
            self.mark_used(std::slice::from_ref(&address))?;
            held.remove(&address);
        }
        name.last_resort = None;
        Ok(())
    }

    /// Take bundles for the name a signed `bundles` call is made as, each
    /// in the role the call names ([`names::bundles_arguments`]). An address
    /// serves in one role only, once: none handed out before, ever ([`Used`]),
    /// none held in either role by any name ([`Book::held`]), so that one
    /// key bound under two handles cannot have one address handed out
    /// under both.
    ///
    /// The call names the key's upload hint it read
    /// ([`names::Bundles::previous`]) and is refused `409 issued` unless that
    /// is still the hint the key keeps: a wallet issues past the hint it
    /// read, so an upload on that footing names a higher address than any
    /// before it, and an upload delayed behind another copy's never moves
    /// the hint back. Its sender reads the account again and uploads anew.
    /// An upload adding an address must name its hint (`400 hint`).
    pub async fn upload_bundles(&self, signed: &Signed, upload: &Bundles) -> Answer<Account> {
        let mut book = self.book.lock().await;
        let (user_id, name) =
            self.authenticate(&book, signed, "bundles", &names::bundles_arguments(upload))?;
        let user_id = user_id.clone();
        if upload
            .issued
            .as_ref()
            .is_some_and(|hint| hint.len() != 8 || !hint.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(Refused(StatusCode::BAD_REQUEST, "hint"));
        }
        let read = book.hints.get(&name.key).map(|h| h.issued.address.as_str());
        if upload.previous.as_deref() != read {
            return Err(Refused(StatusCode::CONFLICT, "issued"));
        }
        let used = |address: &String| self.used.lock().unwrap().contains(address);
        let held = |address: &String| book.held.contains(address);
        let last_held = name.last_resort.as_deref().and_then(bundle_address);
        let mut fresh = Vec::new();
        for request in &upload.bundles {
            let parsed = self
                .bundle(request, &name.key)
                .ok_or(Refused(StatusCode::BAD_REQUEST, "bundle"))?;
            let address = hex::encode(parsed.opening.address().to_bytes());
            if used(&address) || held(&address) {
                return Err(Refused(StatusCode::CONFLICT, "used"));
            }
            if fresh.iter().any(|(a, _): &(String, String)| *a == address) {
                return Err(Refused(StatusCode::BAD_REQUEST, "duplicate"));
            }
            fresh.push((address, request.clone()));
        }
        // Bundles `used.bin` names (a registry behind it) are dropped by
        // this upload, and not counted.
        let stale: Vec<String> = name
            .bundles
            .iter()
            .filter_map(|r| bundle_address(r))
            .filter(|a| used(a))
            .collect();
        if name.bundles.len() - stale.len() + fresh.len() > self.max_bundles as usize {
            return Err(Refused(StatusCode::BAD_REQUEST, "too_many"));
        }
        let last_resort = match &upload.last_resort {
            Some(request) => {
                let parsed = self
                    .bundle(request, &name.key)
                    .ok_or(Refused(StatusCode::BAD_REQUEST, "bundle"))?;
                let address = hex::encode(parsed.opening.address().to_bytes());
                // The one held already may be uploaded again as itself,
                // unless `used.bin` names it (replaced, by an upload whose
                // registry was not written); nothing else that was or is
                // a pairwise bundle.
                let again = last_held.as_ref() == Some(&address) && !used(&address);
                if !again
                    && (used(&address)
                        || held(&address)
                        || fresh.iter().any(|(a, _)| *a == address))
                {
                    return Err(Refused(StatusCode::CONFLICT, "used"));
                }
                (!again).then(|| (address, request.clone()))
            }
            None => None,
        };
        // The upload's last address is its highest: the last resort if it
        // has a new one, else its last pairwise bundle.
        let top = last_resort.as_ref().or(fresh.last()).map(|(a, _)| a);
        let hint = match (top, &upload.issued) {
            (None, _) => None,
            (Some(address), Some(hint)) => Some(names::Issued {
                address: address.clone(),
                hint: hint.to_ascii_lowercase(),
                couriers: Self::couriers(
                    fresh.iter().chain(&last_resort).map(|(_, r)| r),
                    book.hints.get(&name.key).map(|h| &h.issued),
                ),
            }),
            (Some(_), None) => return Err(Refused(StatusCode::BAD_REQUEST, "hint")),
        };
        let mut next = self.copy(&book);
        let Book {
            names: registry,
            hints,
            uploads,
            held,
            ..
        } = &mut next;
        let name = registry.get_mut(&user_id).expect("authenticated");
        if let Some(issued) = hint {
            *uploads += 1;
            hints.insert(
                name.key.clone(),
                KeyHint {
                    account: user_id.clone(),
                    seq: *uploads,
                    issued,
                },
            );
            // At most [`KEYS_KEPT`] hints per account: the one uploaded
            // there longest ago goes, never the one just uploaded.
            let mine = || hints.iter().filter(|(_, h)| h.account == user_id);
            if mine().count() > KEYS_KEPT
                && let Some(oldest) = mine().min_by_key(|(_, h)| h.seq).map(|(k, _)| k.clone())
            {
                hints.remove(&oldest);
            }
        }
        if !stale.is_empty() {
            name.bundles
                .retain(|r| bundle_address(r).is_none_or(|a| !stale.contains(&a)));
            for address in &stale {
                held.remove(address);
            }
        }
        for (address, request) in fresh {
            held.insert(address);
            name.bundles.push(request);
        }
        if let Some((address, request)) = last_resort {
            self.retire_last_resort(name, held)?;
            held.insert(address);
            name.last_resort = Some(request);
        }
        let account = self.account_of(user_id, name, hints);
        self.commit(&mut book, next).await?;
        Ok(account)
    }

    /// The couriers a key's hint names once `uploaded` (requests checked by
    /// [`Self::bundle`], in upload order) is taken on the hint it had,
    /// `before` ([`names::Issued::couriers`]): for each courier, the last
    /// request uploaded naming it, those of this upload first, then the
    /// hint's others, at most [`names::ISSUED_COURIERS`]. The service
    /// learns nothing new here: each bundle's courier is in every answer
    /// that hands it out.
    fn couriers<'a>(
        uploaded: impl DoubleEndedIterator<Item = &'a String>,
        before: Option<&'a names::Issued>,
    ) -> Vec<String> {
        let courier = |bundle: &String| {
            PaymentRequest::decode(names::bundle_request(bundle))
                .ok()?
                .courier
        };
        let mut couriers: Vec<(String, String)> = Vec::new();
        let earlier = before.map(|b| b.couriers.iter()).into_iter().flatten();
        for request in uploaded.rev().chain(earlier) {
            if couriers.len() == names::ISSUED_COURIERS {
                break;
            }
            if let Some(named) = courier(request)
                && !couriers.iter().any(|(c, _)| *c == named)
            {
                couriers.push((named, request.clone()));
            }
        }
        couriers.into_iter().map(|(_, request)| request).collect()
    }

    fn expires_at(&self, record: &EscrowRecord) -> u64 {
        record.expires_at
    }

    fn keyfile(&self, address: &str) -> PathBuf {
        self.escrow_dir.join(format!("{address}.bin"))
    }

    /// Remove escrow `address`'s keyfile and its lock.
    fn remove_keyfile(&self, address: &str) {
        let _ = std::fs::remove_file(self.keyfile(address));
        let _ = std::fs::remove_file(self.keyfile(address).with_extension("bin.lock"));
    }

    /// The escrow account `secret` spends, kept in its keyfile.
    async fn account_for(
        &self,
        address: &str,
        secret: &str,
    ) -> Result<WalletService<NetworkProver>, Error> {
        let gift = Gift::from_secret(&self.network, secret)?;
        let storage = FileStorage::open(self.keyfile(address)).map_err(Error::Io)?;
        WalletService::open_gift_with_prover(
            self.network.clone(),
            self.transport.clone(),
            Box::new(storage),
            &gift,
            self.prover.clone(),
        )
        .await
    }

    /// Whether the book has room for a new escrow for `handle`: fewer than
    /// `max_escrows_per_handle` held for it, and fewer than `max_escrows`
    /// kept in all (held, or claimed with a payout not yet acknowledged).
    fn admits(&self, book: &Book, handle: &str) -> bool {
        let kept = book
            .escrows
            .values()
            .filter(|r| !matches!(r.held, Custody::TakenBack { .. }))
            .count();
        let held = book
            .escrows
            .values()
            .filter(|r| r.held == Custody::Held && r.handle == handle)
            .count();
        kept < self.max_escrows as usize && held < self.max_per_handle as usize
    }

    /// Take the escrow account `secret` derives for `handle`, funded by the
    /// tip whose coin `proof` proves: the proof is credited to the service's
    /// copy of the account, verified as any coin proof the account receives,
    /// before the account is taken on, so the service never holds an
    /// account it has not funded and never waits on a courier. Answered:
    ///
    /// - `200 new` once credited and recorded; `200` not new for an account
    ///   held already with this coin (an upload made again, its answer
    ///   lost), whatever has become of it since but a take-back;
    /// - `503 retry` when the proof cannot be credited yet (the proof
    ///   services lag behind the tip, or are out of reach): nothing is
    ///   kept, and the sender keeps its proof and uploads again;
    /// - `400 proof` for a proof that does not verify, or is another
    ///   account's; `409 funded` for an account held with another coin;
    ///   `410 spent` for an account whose key is spent (taken back, or
    ///   swept and acknowledged already); `410 taken_back`; `409 handle`;
    ///   `429 full` past `max_escrows_per_handle` held for the handle or
    ///   `max_escrows` kept in all.
    pub async fn upload_escrow(&self, handle: &str, secret: &str, proof: &str) -> Answer<Escrowed> {
        let handle =
            names::normalise_handle(handle).ok_or(Refused(StatusCode::BAD_REQUEST, "handle"))?;
        let gift = Gift::from_secret(&self.network, secret)
            .map_err(|_| Refused(StatusCode::BAD_REQUEST, "secret"))?;
        let proof = proof
            .parse::<SentCoin<NetworkProver>>()
            .ok()
            .filter(|p| p.coin.recipient == gift.address)
            .ok_or(Refused(StatusCode::BAD_REQUEST, "proof"))?;
        let coin = hex::encode(proof.coin.id());
        let address = hex::encode(gift.address.to_bytes());
        let _accounts = self.accounts.lock().await;
        {
            let book = self.book.lock().await;
            if let Some(record) = book.escrows.get(&address) {
                if record.handle != handle {
                    return Err(Refused(StatusCode::CONFLICT, "handle"));
                }
                if matches!(record.held, Custody::TakenBack { .. }) {
                    return Err(Refused(StatusCode::GONE, "taken_back"));
                }
                if record.coin != coin {
                    return Err(Refused(StatusCode::CONFLICT, "funded"));
                }
                return Ok(Escrowed {
                    address,
                    expires_at: self.expires_at(record),
                    new: false,
                });
            }
            if !self.admits(&book, &handle) {
                return Err(Refused(StatusCode::TOO_MANY_REQUESTS, "full"));
            }
        }
        let mut account = self
            .account_for(&address, &gift.secret)
            .await
            .map_err(|e| {
                eprintln!("names: opening escrow {address}: {e}");
                Refused(StatusCode::SERVICE_UNAVAILABLE, "storage")
            })?;
        // A keyfile that swept already is one whose record went: its key
        // is spent, and it holds nothing to take on. It is kept: only its
        // claimant's acknowledgement lets a sweep's keyfile go.
        if account.wallet().ratchet_pending()
            || account
                .history()
                .iter()
                .any(|t| t.direction == Direction::Sent)
        {
            return Err(Refused(StatusCode::GONE, "spent"));
        }
        // A keyfile left credited by an upload whose record was not saved
        // holds the coin already.
        if !account.wallet().has_received(&proof.coin.id()) {
            let refused = match account.key_spent().await {
                Ok(false) => match account
                    .receive(Origin::Handoff(Handoff::Proof(Box::new(proof.clone()))))
                    .await
                {
                    Ok(_) => None,
                    Err(e) if proof_refused(&e) => Some(Refused(StatusCode::BAD_REQUEST, "proof")),
                    Err(e) => {
                        eprintln!("names: crediting escrow {address}: {e}");
                        Some(Refused(StatusCode::SERVICE_UNAVAILABLE, "retry"))
                    }
                },
                Ok(true) => Some(Refused(StatusCode::GONE, "spent")),
                Err(e) => {
                    eprintln!("names: checking escrow {address}: {e}");
                    Some(Refused(StatusCode::SERVICE_UNAVAILABLE, "retry"))
                }
            };
            if let Some(refused) = refused {
                drop(account);
                self.remove_keyfile(&address);
                return Err(refused);
            }
        }
        let now = self.now();
        let record = EscrowRecord {
            handle,
            secret: gift.secret.clone(),
            coin,
            amount: proof.coin.amount.0,
            tipped_at: now,
            expires_at: now + u64::from(self.escrow_days) * DAY,
            held: Custody::Held,
        };
        let expires_at = record.expires_at;
        let mut book = self.book.lock().await;
        let mut next = self.copy(&book);
        next.escrows.insert(address.clone(), record);
        // Unrecorded, the credited keyfile is taken up by the sender's next
        // upload, or dropped by the poll.
        self.commit(&mut book, next).await?;
        Ok(Escrowed {
            address,
            expires_at,
            new: true,
        })
    }

    /// Look at escrow `address` and record what became of it: a held one
    /// whose key its sender's copy spent is taken back; a claimed one's
    /// sweep is finished (published, ratcheted, its coin delivered to the
    /// request's courier) — or, when the claim stopped before signing, the
    /// account is held again, nothing having been swept. The caller holds
    /// `accounts`.
    async fn look_at(&self, address: &str) {
        let Some(record) = self.book.lock().await.escrows.get(address).cloned() else {
            return;
        };
        if matches!(record.held, Custody::TakenBack { .. }) {
            return;
        }
        let mut account = match self.account_for(address, &record.secret).await {
            Ok(account) => account,
            Err(e) => {
                eprintln!("names: escrow {address}: {e}");
                return;
            }
        };
        let signed = account.wallet().ratchet_pending()
            || account
                .history()
                .iter()
                .any(|t| t.direction == Direction::Sent);
        let now = self.now();
        let next = match &record.held {
            Custody::Held | Custody::Claimed { .. } if !signed => {
                // Never swept by this copy: spent means its sender took it
                // back; a claim recorded and cut short before it signed
                // swept nothing, so the account is held again.
                match account.key_spent().await {
                    Ok(true) => Some(Custody::TakenBack { at: now }),
                    Ok(false) if record.held != Custody::Held => Some(Custody::Held),
                    _ => None,
                }
            }
            Custody::Claimed { .. } if !account.sweep_settled() => {
                // The sweep under way pays the request it was made for.
                let to = account
                    .wallet()
                    .signed_request(self.chain, 0, None, None, None)
                    .expect("an account's first address is issued");
                match account
                    .sweep_credited(&to, Duration::ZERO, tokio::time::sleep)
                    .await
                {
                    Err(Error::AlreadySwept) => Some(Custody::TakenBack { at: now }),
                    Err(e) => {
                        eprintln!("names: finishing the sweep of escrow {address}: {e}");
                        None
                    }
                    Ok(_) => None,
                }
            }
            _ => None,
        };
        if let Some(held) = next {
            let mut book = self.book.lock().await;
            let mut next = self.copy(&book);
            if let Some(record) = next.escrows.get_mut(address) {
                record.held = held;
            }
            // Not saved, it is looked at again on the next poll.
            let _ = self.commit(&mut book, next).await;
        }
    }

    /// Finish every claimed account's sweep, and drop what no longer needs
    /// keeping ([`Self::droppable`]) and any keyfile no record names (one
    /// credited by an upload whose record was not saved). A held account
    /// is looked at when it is claimed, not here: one its sender took back
    /// unseen goes a week past its expiry all the same. The accounts' lock
    /// is taken for one account at a time, so a claim or an upload waits
    /// for at most one account's lookups, not for every claimed one's.
    pub async fn poll(&self) {
        let live: Vec<String> = self
            .book
            .lock()
            .await
            .escrows
            .iter()
            .filter(|(_, r)| matches!(r.held, Custody::Claimed { .. }))
            .map(|(address, _)| address.clone())
            .collect();
        for address in live {
            let _accounts = self.accounts.lock().await;
            self.look_at(&address).await;
        }
        // No upload is between opening a keyfile and recording it while
        // the keyfiles no record names are removed.
        let _accounts = self.accounts.lock().await;
        let now = self.now();
        let mut book = self.book.lock().await;
        // Copied only when something goes.
        if book.escrows.values().any(|r| self.droppable(r, now)) {
            let mut next = self.copy(&book);
            next.escrows
                .retain(|_, record| !self.droppable(record, now));
            if self.commit(&mut book, next).await.is_err() {
                return;
            }
        }
        let Ok(entries) = std::fs::read_dir(&self.escrow_dir) else {
            return;
        };
        let mut kept = self.kept_orphans.lock().unwrap();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let address = name.split('.').next().unwrap_or_default().to_owned();
            if book.escrows.contains_key(&address) {
                continue;
            }
            if name != format!("{address}.bin") {
                // A lock or a temporary file, gone with its keyfile: only
                // a keyfile shown not to be there, never one that cannot
                // be looked at.
                if matches!(inspect(&self.keyfile(&address)), Ok(None)) {
                    let _ = std::fs::remove_file(entry.path());
                }
            } else if unswept(&entry.path(), &self.prover) {
                self.remove_keyfile(&address);
            } else if kept.insert(address.clone()) {
                eprintln!(
                    "names: escrow keyfile {} is in no record and may hold a sweep: kept",
                    entry.path().display()
                );
            }
        }
    }

    /// Whether [`Self::poll`] drops escrow `record`: one taken back a week
    /// after it was seen so, and one held past its expiry a week after that
    /// expiry. Neither's keyfile can move anything any more — a taken-back
    /// account's key is spent, and an expired one is not swept (its
    /// sender's own copy refunds it). A claimed one goes only once its
    /// claimant says the payout is credited ([`Self::received`]): no honest
    /// sender pays an escrow account twice, so nothing else can come to it.
    fn droppable(&self, record: &EscrowRecord, now: u64) -> bool {
        match record.held {
            Custody::Held => now >= self.expires_at(record) + CLOSED_KEPT_SECS,
            Custody::Claimed { .. } => false,
            Custody::TakenBack { at } => now >= at + CLOSED_KEPT_SECS,
        }
    }

    /// The payout of claimed escrow `address`, as its keyfile holds it: the
    /// sweep's coin, its amount and the address it pays, with its handoff —
    /// the coin pending its sigil while the publisher's receipt is held,
    /// its proof once this copy has ratcheted on it. Before the sweep is
    /// signed, the claim's address with no coin or handoff.
    fn payout(&self, address: &str, record: &EscrowRecord) -> Option<names::Payout> {
        let Custody::Claimed { to, hint, .. } = &record.held else {
            return None;
        };
        let wallet = std::fs::read(self.keyfile(address)).ok().and_then(|bytes| {
            shielded_csv_wallet::Wallet::from_keyfile_with_prover(&bytes, self.prover.clone()).ok()
        });
        let sent = wallet.as_ref().and_then(|w| {
            w.history()
                .iter()
                .find(|t| t.direction == Direction::Sent)
                .map(|t| (w, t))
        });
        Some(match sent {
            Some((wallet, sweep)) => names::Payout {
                to: hex::encode(sweep.counterparty.to_bytes()),
                amount: sweep.amount.0,
                coin: hex::encode(sweep.coin_code().coin().id()),
                handoff: wallet
                    .handoff(&sweep.coin_code(), self.network.consensus.uniqueness_window)
                    .ok()
                    .map(|handoff| handoff.to_string()),
                hint: Some(hint.clone()),
            },
            None => names::Payout {
                to: to.clone(),
                amount: record.amount,
                coin: String::new(),
                handoff: None,
                hint: Some(hint.clone()),
            },
        })
    }

    /// How escrow `address` is listed to `key`: its state, and, claimed by
    /// that key, its payout.
    fn listed(&self, address: &str, record: &EscrowRecord, key: &str, now: u64) -> WaitingTip {
        let expires_at = self.expires_at(record);
        let (state, payout) = match &record.held {
            Custody::Held if now >= expires_at => (TipState::Expired, None),
            Custody::Held => (TipState::Waiting, None),
            Custody::TakenBack { .. } => (TipState::TakenBack, None),
            Custody::Claimed { key: by, .. } => (
                TipState::Claimed,
                (by == key).then(|| self.payout(address, record)).flatten(),
            ),
        };
        WaitingTip {
            escrow: address.to_owned(),
            amount: record.amount,
            tipped_at: record.tipped_at,
            expires_at,
            state,
            payout,
            handle: None,
        }
    }

    /// The handle and key a signed call as a name is made by, and whether
    /// it is the key the handle is bound to. A key that is not is admitted
    /// only if it claimed some of the handle's escrows whose payouts are
    /// kept — the handle's earlier binding, replaced since — and is then
    /// shown, and may acknowledge, its own payouts and nothing else.
    ///
    /// Decided on `book` as the caller holds it locked: a call that goes on
    /// to read or change the book does so under the same hold, so the
    /// binding it was admitted by is the one in the book it reads.
    ///
    /// Signed as no handle ([`names::REGISTER_HANDLE`]), the call is the
    /// key's own, across every handle: `None` for the handle, never bound,
    /// so it reaches the payouts that key claimed and nothing else.
    fn caller(
        &self,
        book: &Book,
        signed: &Signed,
        purpose: &str,
        arguments: &[&str],
    ) -> Answer<(Option<String>, String, bool)> {
        let key = self.verified(signed, purpose, arguments)?;
        if signed.handle == names::REGISTER_HANDLE {
            return Ok((None, key, false));
        }
        let handle = names::normalise_handle(&signed.handle)
            .filter(|h| *h == signed.handle)
            .ok_or(Refused(StatusCode::BAD_REQUEST, "handle"))?;
        // A binding suspended unsaved admits no one as the handle's; its
        // claims' payouts stay the claimant's.
        let binding = Self::by_handle(book, &handle);
        let suspended = binding.is_some_and(|(id, _)| self.refuse_unsaved(&handle, id).is_err());
        let bound = !suspended && binding.is_some_and(|(_, name)| name.key == key);
        let claimant = book.escrows.values().any(
            |r| matches!(&r.held, Custody::Claimed { key: by, .. } if r.handle == handle && *by == key),
        );
        if !bound && !claimant {
            return Err(match binding {
                Some(_) if suspended => Refused(StatusCode::SERVICE_UNAVAILABLE, "storage"),
                Some(_) => Refused(StatusCode::FORBIDDEN, "key"),
                None => Refused(StatusCode::NOT_FOUND, "not_registered"),
            });
        }
        Ok((Some(handle), key, bound))
    }

    /// A smaller page for listings than [`TIPS_PAGE`] (at least one): for
    /// tests, which cannot hold a page's worth of tips.
    pub fn set_page(&self, tips: usize) {
        self.page.store(
            tips.clamp(1, TIPS_PAGE),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// One page of the tips held for the name a signed `tips` call is made
    /// as, those whose escrow address comes after `after` (the call's
    /// signed argument, `-` from the first), as [`Self::listed`] shows them
    /// from the book and the escrows' keyfiles: to the key the handle is
    /// bound to, every one not claimed; to any key, the ones it claimed,
    /// with their payouts, until it acknowledges them. Another key's claims
    /// are not listed, so the listing grows only with the caller's own
    /// unacknowledged payouts. A page names at most [`TIPS_PAGE`] tips and
    /// ends before one that would take it past [`TIPS_PAGE_BYTES`], naming
    /// at least one: a tip that alone would is listed without its handoff.
    /// `next` names the last escrow on the page while more follow.
    ///
    /// Nothing is looked up for a listing, and it does not wait for the
    /// accounts' lock, which claims and the poll hold across their own
    /// lookups: a page is answered at once, however slow the proof services
    /// are, so a wallet always gets it and its `next` well inside its
    /// request deadline. What a listing would have looked at is found
    /// where it matters: a held account its sender took back unseen is
    /// listed waiting until a claim of it finds the key spent (answered
    /// `410 taken_back`, and recorded), and a claimed account's sweep is
    /// finished by the claim and the poll, whose progress the next listing
    /// reads from the keyfile. The book is read under its own lock, under
    /// which a claim is verified and recorded in one step: a claim verified
    /// before this listing shows here as claimed. The caller is admitted
    /// under that same hold of the lock, so a rekey cannot come between
    /// the binding a key is admitted by and the tips it is shown.
    ///
    /// Signed as no handle ([`names::REGISTER_HANDLE`]), the listing is the
    /// key's own across every handle: the tips it claimed whose payouts it
    /// has not acknowledged, each naming its handle, and nothing else.
    pub async fn tips(&self, signed: &Signed, after: Option<&str>) -> Answer<Tips> {
        let after = after.filter(|a| *a != "-");
        let book = self.book.lock().await;
        let (handle, key, bound) =
            self.caller(&book, signed, "tips", &names::tips_arguments(after))?;
        let shown = |r: &EscrowRecord| {
            handle.as_ref().is_none_or(|h| r.handle == *h)
                && match &r.held {
                    Custody::Claimed { key: by, .. } => *by == key,
                    Custody::Held | Custody::TakenBack { .. } => bound,
                }
        };
        let from = match after {
            Some(after) => std::ops::Bound::Excluded(after.to_owned()),
            None => std::ops::Bound::Unbounded,
        };
        let page = self.page.load(std::sync::atomic::Ordering::Relaxed);
        let now = self.now();
        // The page's escrows, and whether any shown one follows them.
        let mut shown_after = book
            .escrows
            .range((from, std::ops::Bound::Unbounded))
            .filter(|(_, r)| shown(r));
        let candidates: Vec<(&String, &EscrowRecord)> = shown_after.by_ref().take(page).collect();
        let more = shown_after.next().is_some();
        let mut tips = Vec::new();
        let mut bytes = 0;
        for (address, record) in &candidates {
            let mut tip = self.listed(address, record, &key, now);
            if handle.is_none() {
                tip.handle = Some(record.handle.clone());
            }
            let mut size = serde_json::to_vec(&tip).map_or(0, |b| b.len());
            if size > TIPS_PAGE_BYTES
                && let Some(payout) = &mut tip.payout
            {
                payout.handoff = None;
                size = serde_json::to_vec(&tip).map_or(0, |b| b.len());
            }
            if !tips.is_empty() && bytes + size > TIPS_PAGE_BYTES {
                break;
            }
            bytes += size;
            tips.push(tip);
        }
        let ended = tips.len() == candidates.len() && !more;
        let next = if ended {
            None
        } else {
            tips.last().map(|t| t.escrow.clone())
        };
        Ok(Tips { tips, next })
    }

    /// Sweep escrow `escrow` to `request` for the name a signed `claim`
    /// call is made as: a held account not past its expiry, swept once.
    /// The claim is recorded — its address and the key that signed it —
    /// before the sweep is signed, so that whatever becomes of the answer
    /// the listing shows the payout to that key until it is acknowledged
    /// ([`Self::received`]). The same claim made again (its answer lost) is
    /// answered again; any other claim of a claimed account is `409
    /// claimed`. The request must name the service's courier
    /// ([`crate::faucet::delivers_to`], as the faucet's payouts do): the
    /// sweep's coin is delivered there too, now and from the poll's
    /// retries, so a claimant cannot point the service at any other host.
    /// `hint` (8 hex digits, signed with the claim) is kept with it and
    /// listed with its payout; the service cannot read it.
    pub async fn claim(
        &self,
        signed: &Signed,
        escrow: &str,
        request: &str,
        hint: &str,
    ) -> Answer<Claimed> {
        // Held from before the call is verified until its claim is swept,
        // so no other operation runs the account meanwhile.
        let _accounts = self.accounts.lock().await;
        // Verified and recorded under one hold of the book: a listing,
        // which reads the book alone, shows a claim verified before it.
        let mut book = self.book.lock().await;
        let (handle, key) = {
            let (_, name) = self.authenticate(&book, signed, "claim", &[escrow, request, hint])?;
            (signed.handle.clone(), name.key.clone())
        };
        if hint.len() != 8 || !hint.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Refused(StatusCode::BAD_REQUEST, "hint"));
        }
        let to = PaymentRequest::parse(request, self.chain, self.network.id())
            .ok()
            .filter(|r| crate::faucet::delivers_to(r, &self.courier) && r.amount.is_none())
            .ok_or(Refused(StatusCode::BAD_REQUEST, "request"))?;
        let address = hex::encode(to.opening.address().to_bytes());
        let record = book
            .escrows
            .get(escrow)
            .filter(|r| r.handle == handle)
            .cloned()
            .ok_or(Refused(StatusCode::NOT_FOUND, "escrow"))?;
        match &record.held {
            Custody::TakenBack { .. } => return Err(Refused(StatusCode::GONE, "taken_back")),
            Custody::Claimed { to, key: by, .. } if *to == address && *by == key => {
                return Ok(Claimed {
                    amount: record.amount,
                    handoff: self.payout(escrow, &record).and_then(|p| p.handoff),
                });
            }
            Custody::Claimed { .. } => return Err(Refused(StatusCode::CONFLICT, "claimed")),
            Custody::Held if self.now() >= self.expires_at(&record) => {
                return Err(Refused(StatusCode::GONE, "expired"));
            }
            Custody::Held => {}
        }
        let claimed = Custody::Claimed {
            at: self.now(),
            to: address,
            key,
            hint: hint.to_ascii_lowercase(),
        };
        let mut next = self.copy(&book);
        next.escrows.get_mut(escrow).expect("held").held = claimed;
        self.commit(&mut book, next).await?;
        drop(book);
        let result = match self.account_for(escrow, &record.secret).await {
            Ok(mut account) => {
                let swept = account
                    .sweep_credited(&to, Duration::ZERO, tokio::time::sleep)
                    .await;
                let signed = account.wallet().ratchet_pending()
                    || account
                        .history()
                        .iter()
                        .any(|t| t.direction == Direction::Sent);
                swept.map_err(|e| (e, signed))
            }
            Err(e) => Err((e, false)),
        };
        let now = self.now();
        let mut book = self.book.lock().await;
        let answer = match result {
            Ok(_) => {
                let record = book.escrows.get(escrow).cloned();
                drop(book);
                return Ok(Claimed {
                    amount: record.as_ref().map_or(0, |r| r.amount),
                    handoff: record
                        .and_then(|r| self.payout(escrow, &r))
                        .and_then(|p| p.handoff),
                });
            }
            Err((Error::AlreadySwept, _)) => (
                Some(Custody::TakenBack { at: now }),
                Refused(StatusCode::GONE, "taken_back"),
            ),
            Err((e, signed)) => {
                eprintln!("names: sweeping escrow {escrow}: {e}");
                // Signed, the sweep is the poll's to finish to this claim;
                // not, nothing was swept and the account is held again.
                (
                    (!signed).then_some(Custody::Held),
                    Refused(StatusCode::BAD_GATEWAY, "failed"),
                )
            }
        };
        let (held, refused) = answer;
        if let Some(held) = held {
            let mut next = self.copy(&book);
            next.escrows.get_mut(escrow).expect("claimed").held = held;
            self.commit(&mut book, next).await?;
        }
        Err(refused)
    }

    /// Drop the payouts of `escrows` a signed `received` call (the escrows
    /// its arguments) says are credited: each escrow of the handle claimed
    /// by the key that signed, with its keyfile. The handle's current
    /// binding is not needed: a key replaced since acknowledges its own
    /// payouts, and one signed as no handle acknowledges them under every
    /// handle. Others, and escrows not held, are passed over.
    pub async fn received(&self, signed: &Signed, escrows: &[String]) -> Answer<Received> {
        if escrows.len() > MAX_RECEIVED {
            return Err(Refused(StatusCode::BAD_REQUEST, "too_many"));
        }
        let _accounts = self.accounts.lock().await;
        let arguments: Vec<&str> = escrows.iter().map(String::as_str).collect();
        let mut book = self.book.lock().await;
        let (handle, key, _) = self.caller(&book, signed, "received", &arguments)?;
        let dropped: Vec<String> = escrows
            .iter()
            .filter(|escrow| {
                book.escrows.get(*escrow).is_some_and(|r| {
                    handle.as_ref().is_none_or(|h| r.handle == *h)
                        && matches!(&r.held, Custody::Claimed { key: by, .. } if *by == key)
                })
            })
            .cloned()
            .collect();
        if !dropped.is_empty() {
            let mut next = self.copy(&book);
            for escrow in &dropped {
                next.escrows.remove(escrow);
            }
            self.commit(&mut book, next).await?;
            for escrow in &dropped {
                self.remove_keyfile(escrow);
            }
        }
        Ok(Received {
            dropped: dropped.len() as u32,
        })
    }
}

/// Whether the escrow keyfile at `path` reads as an account that never
/// signed a sweep: nothing it holds is anyone's payout, so it can go once no
/// record names it (its sender, holding the secret and the tip's proof,
/// still takes the tip back or uploads it again). One that does not read
/// is not taken for one.
fn unswept(path: &std::path::Path, prover: &NetworkProver) -> bool {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| {
            shielded_csv_wallet::Wallet::from_keyfile_with_prover(&bytes, prover.clone()).ok()
        })
        .is_some_and(|wallet| {
            !wallet.ratchet_pending()
                && wallet.unconfirmed_payments().next().is_none()
                && !wallet
                    .history()
                    .iter()
                    .any(|t| t.direction == Direction::Sent)
        })
}

/// Whether crediting a coin proof failed for a reason of the proof's own:
/// it does not verify, is another account's, or overflows. Anything else
/// (the proof services lagging or out of reach, storage) may pass later.
fn proof_refused(error: &Error) -> bool {
    use shielded_csv_core::account::BalanceError;
    use shielded_csv_wallet::WalletError;
    matches!(
        error,
        Error::Wallet(
            WalletError::BadCoinProof
                | WalletError::CoinProofRejected
                | WalletError::Balance(BalanceError::WrongRecipient | BalanceError::Overflow)
        ) | Error::Balance(BalanceError::WrongRecipient | BalanceError::Overflow)
    )
}

/// A JSON body, read without echoing it: a body that does not parse is
/// refused with a code alone, so no part of it (an escrow secret, say)
/// reaches an answer or a log.
pub fn body<T: serde::de::DeserializeOwned>(bytes: &Bytes) -> Answer<T> {
    serde_json::from_slice(bytes).map_err(|_| Refused(StatusCode::BAD_REQUEST, "body"))
}

/// A signed call's body: its credentials and its own fields.
#[derive(Deserialize)]
pub struct ClaimBody {
    #[serde(flatten)]
    pub signed: Signed,
    pub escrow: String,
    pub request: String,
    pub hint: String,
}

/// `POST /names/tips`'s body.
#[derive(Deserialize)]
pub struct TipsBody {
    #[serde(flatten)]
    pub signed: Signed,
    /// The escrow the page starts after; none, or `-`, from the first.
    #[serde(default)]
    pub after: Option<String>,
}

/// `POST /names/bundles`'s body.
#[derive(Deserialize)]
pub struct BundlesBody {
    #[serde(flatten)]
    pub signed: Signed,
    #[serde(flatten)]
    pub bundles: Bundles,
}

/// `POST /names/register`'s body.
#[derive(Deserialize)]
pub struct RegisterBody {
    #[serde(flatten)]
    pub signed: Signed,
    pub code: String,
    #[serde(default)]
    pub replace: bool,
    /// The account's X id, as the sign-in's return named it.
    pub user_id: String,
}

/// `POST /names/lookup`'s and `/names/key`'s body.
#[derive(Deserialize)]
pub struct LookupBody {
    pub handle: String,
    /// The sender's network ([`Names::on_network`]), hex.
    #[serde(default)]
    pub network: String,
}

#[derive(Deserialize)]
pub struct EscrowBody {
    pub handle: String,
    pub secret: String,
    /// The coin proof of the account's one tip, encoded.
    pub proof: String,
    /// The sender's network ([`Names::on_network`]), hex.
    #[serde(default)]
    pub network: String,
}

/// `POST /names/received`'s body.
#[derive(Deserialize)]
pub struct ReceivedBody {
    #[serde(flatten)]
    pub signed: Signed,
    pub escrows: Vec<String>,
}

/// An answer as JSON, never cached.
pub fn answer<T: Serialize>(result: Answer<T>) -> Response {
    let response = match result {
        Ok(value) => (StatusCode::OK, Json(value)).into_response(),
        Err(refused) => refused.into_response(),
    };
    ([(axum::http::header::CACHE_CONTROL, "no-store")], response).into_response()
}

/// How long a claim may take before it is answered `503`: proofs, the
/// sweep's publication and its pending delivery. The sweep goes on.
const CLAIM_TIMEOUT: Duration = Duration::from_secs(120);

/// The routes under `/names` that need no login state; the faucet's
/// [`crate::faucet::router`] adds the login (`/names/login/{provider}`)
/// and merges them.
pub fn routes(names: Arc<Names>) -> Router {
    use axum::extract::{Path, State};
    use axum::routing::{get, post};
    Router::new()
        .route(
            "/names/status",
            get(|State(n): State<Arc<Names>>| async move { answer(Ok(n.status())) }),
        )
        .route(
            "/names/lookup",
            post(|State(n): State<Arc<Names>>, bytes: Bytes| async move {
                answer(match body::<LookupBody>(&bytes) {
                    Ok(b) => match n.on_network(&b.network) {
                        Ok(()) => n.lookup(&b.handle).await,
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                })
            }),
        )
        .route(
            "/names/key",
            post(|State(n): State<Arc<Names>>, bytes: Bytes| async move {
                answer(match body::<LookupBody>(&bytes) {
                    Ok(b) => match n.on_network(&b.network) {
                        Ok(()) => n.key(&b.handle).await,
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                })
            }),
        )
        .route(
            "/names/account",
            post(|State(n): State<Arc<Names>>, bytes: Bytes| async move {
                answer(match body::<Signed>(&bytes) {
                    Ok(b) => n.account(&b).await,
                    Err(e) => Err(e),
                })
            }),
        )
        .route(
            "/names/issued",
            post(|State(n): State<Arc<Names>>, bytes: Bytes| async move {
                answer(match body::<Signed>(&bytes) {
                    Ok(b) => n.issued(&b).await,
                    Err(e) => Err(e),
                })
            }),
        )
        .route(
            "/names/register",
            post(|State(n): State<Arc<Names>>, bytes: Bytes| async move {
                answer(match body::<RegisterBody>(&bytes) {
                    Ok(b) => n.register(&b.signed, &b.code, b.replace, &b.user_id).await,
                    Err(e) => Err(e),
                })
            }),
        )
        .route(
            "/names/bundles",
            post(|State(n): State<Arc<Names>>, bytes: Bytes| async move {
                answer(match body::<BundlesBody>(&bytes) {
                    Ok(b) => n.upload_bundles(&b.signed, &b.bundles).await,
                    Err(e) => Err(e),
                })
            }),
        )
        .route(
            "/names/escrow",
            post(|State(n): State<Arc<Names>>, bytes: Bytes| async move {
                // In a task of its own, so a client that leaves does not cut
                // the record short.
                let task = tokio::spawn(async move {
                    let b = body::<EscrowBody>(&bytes)?;
                    n.on_network(&b.network)?;
                    n.upload_escrow(&b.handle, &b.secret, &b.proof).await
                });
                answer(
                    task.await
                        .unwrap_or(Err(Refused(StatusCode::BAD_GATEWAY, "failed"))),
                )
            }),
        )
        .route(
            "/names/tips",
            post(|State(n): State<Arc<Names>>, bytes: Bytes| async move {
                answer(match body::<TipsBody>(&bytes) {
                    Ok(b) => n.tips(&b.signed, b.after.as_deref()).await,
                    Err(e) => Err(e),
                })
            }),
        )
        .route(
            "/names/profile/{handle}",
            get(
                |State(n): State<Arc<Names>>, Path(handle): Path<String>| async move {
                    crate::profiles::profile(n.profiles.as_ref(), &handle).await
                },
            ),
        )
        .route(
            "/names/profile/{handle}/picture",
            get(
                |State(n): State<Arc<Names>>, Path(handle): Path<String>| async move {
                    crate::profiles::picture(n.profiles.as_ref(), &handle).await
                },
            ),
        )
        .route(
            "/names/received",
            post(|State(n): State<Arc<Names>>, bytes: Bytes| async move {
                answer(match body::<ReceivedBody>(&bytes) {
                    Ok(b) => n.received(&b.signed, &b.escrows).await,
                    Err(e) => Err(e),
                })
            }),
        )
        .layer(shielded_csv_node::rpc::timeout())
        .route(
            "/names/claim",
            post(|State(n): State<Arc<Names>>, bytes: Bytes| async move {
                let task = tokio::spawn(async move {
                    match body::<ClaimBody>(&bytes) {
                        Ok(b) => n.claim(&b.signed, &b.escrow, &b.request, &b.hint).await,
                        Err(e) => Err(e),
                    }
                });
                answer(
                    task.await
                        .unwrap_or(Err(Refused(StatusCode::BAD_GATEWAY, "failed"))),
                )
            })
            .layer(shielded_csv_node::rpc::timeout_after(CLAIM_TIMEOUT)),
        )
        .with_state(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use shielded_csv_core::parameters::Consensus;
    use shielded_csv_core::resource::id::IDSeed;
    use shielded_csv_wallet::transport::ReqwestTransport;

    fn network() -> Network {
        Network {
            publisher: "http://127.0.0.1:9".into(),
            vrpc: None,
            archive: None,
            courier: None,
            backup: None,
            chain: Chain::Local,
            validator: None,
            publisher_key: None,
            validator_url: None,
            consensus: Consensus::new(4, 8),
            marker: String::new(),
            unbound_for_testing: true,
            explorer: None,
            withdraw: None,
            names: None,
        }
    }

    async fn names(dir: &std::path::Path, section: NamesSection) -> Names {
        Names::open(
            network(),
            ReqwestTransport::shared(),
            NetworkProver::new(&network().consensus, None).unwrap(),
            &NamesSection {
                data_dir: Some(dir.join("names")),
                ..section
            },
            &[("the faucet's data_dir", &dir.join("faucet"))],
            &Url::parse("https://app.test/").unwrap(),
            "http://127.0.0.1:9",
        )
        .await
        .unwrap()
    }

    async fn names_reopened(dir: &std::path::Path) -> Names {
        names(dir, NamesSection::default()).await
    }

    fn temp(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("shielded-csv-names-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    /// A payment request naming `courier`, for a test address made of
    /// `seed` and `index` and signed by that address's key: the same request
    /// each time it is asked for.
    fn request_for(seed: u8, index: u8, courier: &str) -> String {
        let key = IDSeed([seed; 32]).mailbox_key(u32::from(index));
        let mut binding = [index; 32];
        binding[0] = seed;
        let opening = shielded_csv_core::resource::id::MailboxOpening {
            key: key.derive_pubkey(),
            binding,
        };
        PaymentRequest {
            courier: Some(courier.into()),
            ..PaymentRequest::new(Chain::Local, network().id(), opening, [0; 16])
        }
        .signed(&key)
        .unwrap()
        .encode()
        .unwrap()
    }

    /// The bundle of [`request_for`] `seed` and `index`, signed by the name
    /// key `key`.
    fn bundle(seed: u8, index: u8, key: &shielded_csv_core::resource::id::PrivateKey) -> String {
        names::sign_bundle(
            key,
            &network().id(),
            &request_for(seed, index, "https://courier.test"),
        )
    }

    /// Sign `user_id`, now `handle`, in, and register the code with `key`.
    async fn bind(
        names: &Names,
        user_id: &str,
        handle: &str,
        key: &shielded_csv_core::resource::id::PrivateKey,
        replace: bool,
    ) -> Answer<Registration> {
        let SignedIn { code, .. } = names.signed_in(user_id, handle, "").await.unwrap();
        register(names, &code, key, replace).await
    }

    /// Upload bundles for `handle` in a call signed by `key`, on the
    /// footing of the hint the service keeps for `key`, naming a hint the
    /// service cannot read.
    async fn upload(
        names: &Names,
        key: &shielded_csv_core::resource::id::PrivateKey,
        handle: &str,
        bundles: Vec<String>,
        last_resort: Option<String>,
    ) -> Answer<Account> {
        let previous = names
            .book
            .lock()
            .await
            .hints
            .get(&hex::encode(key.derive_pubkey().to_bytes()))
            .map(|h| h.issued.address.clone());
        let upload = Bundles {
            bundles,
            last_resort,
            issued: Some("00000000".into()),
            previous,
        };
        let signed = Signed::new(
            key,
            &network().id(),
            "bundles",
            handle,
            names.now(),
            &names::bundles_arguments(&upload),
        );
        names.upload_bundles(&signed, &upload).await
    }

    async fn register(
        names: &Names,
        code: &str,
        key: &shielded_csv_core::resource::id::PrivateKey,
        replace: bool,
    ) -> Answer<Registration> {
        // The id the code names, as the sign-in's return gives it.
        let user_id = names
            .codes
            .lock()
            .unwrap()
            .get(code)
            .map(|s| s.user_id.clone())
            .unwrap_or_default();
        let replace_arg = if replace { "true" } else { "false" };
        let signed = Signed::new(
            key,
            &network().id(),
            "register",
            names::REGISTER_HANDLE,
            names.now(),
            &[code, replace_arg, &user_id],
        );
        names.register(&signed, code, replace, &user_id).await
    }

    #[tokio::test]
    async fn a_sign_in_binds_only_once_its_code_is_registered_by_a_key() {
        let dir = temp("codes");
        let names = names(&dir, NamesSection::default()).await;
        let alice = IDSeed([1; 32]).name_key("1");
        let mallory = IDSeed([2; 32]).name_key("2");
        // A sign-in alone binds nothing.
        let SignedIn { code, handle, .. } = names.signed_in("42", "@Alice", "").await.unwrap();
        assert_eq!(handle, "alice");
        assert_eq!(code.len(), 22, "128 bits, base64url");
        assert_eq!(
            names.lookup("alice").await.unwrap_err(),
            Refused(StatusCode::NOT_FOUND, "not_registered")
        );
        // A signature over another code, or another key's claim to have
        // signed, does not bind.
        let signed = Signed::new(
            &alice,
            &network().id(),
            "register",
            "-",
            names.now(),
            &["other", "false", "42"],
        );
        assert_eq!(
            names
                .register(&signed, &code, false, "42")
                .await
                .unwrap_err(),
            Refused(StatusCode::UNAUTHORIZED, "signature")
        );
        // A key derived for another account than the code's is refused,
        // and the code kept for the right one.
        let signed = Signed::new(
            &alice,
            &network().id(),
            "register",
            "-",
            names.now(),
            &[&code, "false", "43"],
        );
        assert_eq!(
            names
                .register(&signed, &code, false, "43")
                .await
                .unwrap_err(),
            Refused(StatusCode::CONFLICT, "account")
        );
        let registration = register(&names, &code, &alice, false).await.unwrap();
        assert_eq!(registration.outcome, "registered");
        assert_eq!(
            (
                registration.account.handle.as_str(),
                registration.account.user_id.as_str()
            ),
            ("alice", "42")
        );
        // The code works once.
        assert_eq!(
            register(&names, &code, &mallory, true).await.unwrap_err(),
            Refused(StatusCode::NOT_FOUND, "code")
        );
        // Another key is refused without replace, and the code is kept for
        // a retry that asks to replace.
        let SignedIn { code, .. } = names.signed_in("42", "alice", "").await.unwrap();
        assert_eq!(
            register(&names, &code, &mallory, false).await.unwrap_err(),
            Refused(StatusCode::CONFLICT, "bound")
        );
        assert_eq!(
            register(&names, &code, &mallory, true)
                .await
                .unwrap()
                .outcome,
            "rekeyed"
        );
        // A code past its ten minutes is refused.
        let SignedIn { code, .. } = names.signed_in("42", "alice", "").await.unwrap();
        let start = names.now();
        names.set_clock(Box::new(move || start + CODE_TTL_SECS));
        assert_eq!(
            register(&names, &code, &alice, true).await.unwrap_err(),
            Refused(StatusCode::NOT_FOUND, "code")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_sign_in_returns_to_the_app_with_its_code_in_the_fragment() {
        let dir = temp("fragment");
        let names = names(
            &dir,
            NamesSection {
                app: Some("https://app.test/wallet?keep=1#old".into()),
                ..Default::default()
            },
        )
        .await;
        let signed_in = SignedIn {
            code: "c0d-e_".into(),
            handle: "alice".into(),
            id: "42".into(),
        };
        let back = Url::parse(&names.back(NamesOutcome::SignedIn, Some(&signed_in))).unwrap();
        // The app's own query stays; the outcome replaces its fragment, so
        // the code never reaches the app's server.
        assert_eq!(back.query(), Some("keep=1"));
        assert_eq!(
            back.fragment(),
            Some("names=signed_in&code=c0d-e_&handle=alice&id=42")
        );
        let back = Url::parse(&names.back(NamesOutcome::Denied, None)).unwrap();
        assert_eq!(back.fragment(), Some("names=denied"));
        assert_eq!(back.path(), "/wallet");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The command a CLI sign-in's result page shows runs as copied: a code
    /// that starts with `-` is joined to its flag, so it is no option, and
    /// the origin is in double quotes, which zsh (an IPv6 origin is no
    /// filename pattern there) and Windows' cmd.exe both take off.
    #[test]
    fn a_cli_sign_in_page_shows_a_command_a_shell_takes_as_copied() {
        let signed_in = SignedIn {
            code: "-Abc_d-9".into(),
            handle: "alice".into(),
            id: "42".into(),
        };
        let page = cli_page(
            NamesOutcome::SignedIn,
            Some(&signed_in),
            Some("http://[::1]:8140"),
        );
        assert!(
            page.contains(
                "shielded_csv wallet name register --code=-Abc_d-9 --id=42 \
                 --service=&quot;http://[::1]:8140&quot;"
            ),
            "{page}"
        );
    }

    /// A CLI sign-in's result page shows the code, the account and the
    /// issuing service as text, whatever they hold: nothing of them is read
    /// as markup.
    #[test]
    fn a_cli_sign_in_page_escapes_what_it_shows() {
        let signed_in = SignedIn {
            code: "<script>alert(1)</script>&\"'".into(),
            handle: "<b>alice</b>".into(),
            id: "4'2\"".into(),
        };
        let page = cli_page(
            NamesOutcome::SignedIn,
            Some(&signed_in),
            Some("https://a.test\"><img src=x>"),
        );
        for markup in ["<script>", "<b>", "<img", "\"><", "4'2\""] {
            assert!(!page.contains(markup), "{markup}: {page}");
        }
        assert!(
            page.contains(
                "shielded_csv wallet name register \
                 --code=&lt;script&gt;alert(1)&lt;/script&gt;&amp;&quot;&#39; --id=4&#39;2&quot; \
                 --service=&#39;https://a.test&quot;&gt;&lt;img src=x&gt;&#39;"
            ),
            "{page}"
        );
        assert!(page.contains("@&lt;b&gt;alice&lt;/b&gt;"), "{page}");
        // An outcome with no code says so, and shows no command.
        for outcome in [
            NamesOutcome::Expired,
            NamesOutcome::Denied,
            NamesOutcome::Failed,
        ] {
            let page = cli_page(outcome, None, Some("https://a.test"));
            assert!(!page.contains("--code"), "{page}");
            assert!(page.contains("Nothing was bound"), "{page}");
        }
        // Without the service's origin, no command can be shown.
        let page = cli_page(NamesOutcome::SignedIn, Some(&signed_in), None);
        assert!(!page.contains("--code"), "{page}");
    }

    #[tokio::test]
    async fn the_data_dir_is_not_the_faucets() {
        let dir = temp("shared");
        let section = NamesSection {
            data_dir: Some(dir.join("faucet/names")),
            ..Default::default()
        };
        let opened = Names::open(
            network(),
            ReqwestTransport::shared(),
            NetworkProver::new(&network().consensus, None).unwrap(),
            &section,
            &[("the faucet's data_dir", &dir.join("faucet"))],
            &Url::parse("https://app.test/").unwrap(),
            "https://courier.test",
        )
        .await;
        assert!(opened.is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn concurrent_lookups_exhaust_the_pool_without_using_a_legacy_shared_bundle() {
        let dir = temp("bundles");
        let names = names(
            &dir,
            NamesSection {
                max_bundles: Some(2),
                ..Default::default()
            },
        )
        .await;
        let key = IDSeed([1; 32]).name_key("1");
        assert_eq!(
            names.lookup("@Alice").await.unwrap_err(),
            Refused(StatusCode::NOT_FOUND, "not_registered")
        );
        assert_eq!(
            bind(&names, "42", "Alice", &key, false)
                .await
                .unwrap()
                .outcome,
            "registered"
        );
        assert_eq!(
            names.lookup("alice").await.unwrap_err(),
            Refused(StatusCode::SERVICE_UNAVAILABLE, "exhausted")
        );
        // Bundles signed by another key, or too many, are refused whole.
        let other = IDSeed([2; 32]).name_key("2");
        assert_eq!(
            upload(&names, &key, "alice", vec![bundle(1, 1, &other)], None)
                .await
                .unwrap_err(),
            Refused(StatusCode::BAD_REQUEST, "bundle")
        );
        assert_eq!(
            upload(
                &names,
                &key,
                "alice",
                vec![bundle(1, 1, &key), bundle(1, 2, &key), bundle(1, 3, &key)],
                None
            )
            .await
            .unwrap_err(),
            Refused(StatusCode::BAD_REQUEST, "too_many")
        );
        // The upload itself is made as the name: another key's call, even
        // carrying the name key's bundles, is refused.
        assert_eq!(
            upload(&names, &other, "alice", vec![bundle(1, 1, &key)], None)
                .await
                .unwrap_err(),
            Refused(StatusCode::FORBIDDEN, "key")
        );
        let account = upload(
            &names,
            &key,
            "alice",
            vec![bundle(1, 1, &key), bundle(1, 2, &key)],
            Some(bundle(1, 9, &key)),
        )
        .await
        .unwrap();
        assert_eq!((account.unused, account.last_resort), (2, true));
        // Asking who the handle names takes no bundle.
        let named = names.key("@ALICE").await.unwrap();
        assert_eq!(
            (named.handle.as_str(), named.user_id.as_str()),
            ("alice", "42")
        );
        assert_eq!(named.key, hex::encode(key.derive_pubkey().to_bytes()));
        assert_eq!(
            names.key("bob").await.unwrap_err(),
            Refused(StatusCode::NOT_FOUND, "not_registered")
        );
        let first = names.lookup("alice").await.unwrap();
        drop(names);
        let names = super::tests::names(
            &dir,
            NamesSection {
                max_bundles: Some(2),
                ..Default::default()
            },
        )
        .await;
        let (left, right) = tokio::join!(names.lookup("ALICE"), names.lookup("alice"));
        let (second, exhausted) = match (left, right) {
            (Ok(second), Err(exhausted)) | (Err(exhausted), Ok(second)) => (second, exhausted),
            pair => panic!("expected one available bundle, got {pair:?}"),
        };
        assert_ne!(first.request, second.request);
        assert!(!first.last_resort && !second.last_resort);
        assert_eq!(first.user_id, "42");
        assert_eq!(
            exhausted,
            Refused(StatusCode::SERVICE_UNAVAILABLE, "exhausted")
        );
        // A bundle handed out is not taken again.
        assert_eq!(
            upload(&names, &key, "alice", vec![first.request.clone()], None)
                .await
                .unwrap_err(),
            Refused(StatusCode::CONFLICT, "used")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A bundle's own signature names its signer, not its role: a pairwise
    /// bundle handed to one sender cannot be uploaded as a legacy shared
    /// bundle, nor can a shared one be uploaded as a pairwise bundle. The role is in the upload's signed call, and an address
    /// serves in one role only.
    #[tokio::test]
    async fn a_bundles_role_is_signed_and_no_address_serves_in_both() {
        let dir = temp("roles");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &key, false).await.unwrap();
        upload(
            &names,
            &key,
            "alice",
            vec![bundle(1, 1, &key)],
            Some(bundle(1, 9, &key)),
        )
        .await
        .unwrap();
        let handed = names.lookup("alice").await.unwrap();
        assert!(!handed.last_resort);
        // Replayed as the last resort, whether in a call the name key
        // signed or in one another key signed: refused.
        let replay = Bundles {
            bundles: Vec::new(),
            last_resort: Some(handed.request.clone()),
            issued: None,
            previous: None,
        };
        assert_eq!(
            upload(
                &names,
                &key,
                "alice",
                Vec::new(),
                replay.last_resort.clone()
            )
            .await
            .unwrap_err(),
            Refused(StatusCode::CONFLICT, "used")
        );
        let stranger = IDSeed([7; 32]).name_key("7");
        let signed = Signed::new(
            &stranger,
            &network().id(),
            "bundles",
            "alice",
            names.now(),
            &names::bundles_arguments(&replay),
        );
        assert_eq!(
            names.upload_bundles(&signed, &replay).await.unwrap_err(),
            Refused(StatusCode::FORBIDDEN, "key")
        );
        // A signature over another role does not carry over.
        let as_pairwise = Bundles {
            bundles: vec![handed.request.clone()],
            last_resort: None,
            issued: None,
            previous: None,
        };
        let signed = Signed::new(
            &key,
            &network().id(),
            "bundles",
            "alice",
            names.now(),
            &names::bundles_arguments(&as_pairwise),
        );
        assert_eq!(
            names.upload_bundles(&signed, &replay).await.unwrap_err(),
            Refused(StatusCode::UNAUTHORIZED, "signature")
        );
        // The last resort is not taken as a pairwise bundle, nor a fresh
        // address in both roles at once.
        assert_eq!(
            upload(&names, &key, "alice", vec![bundle(1, 9, &key)], None)
                .await
                .unwrap_err(),
            Refused(StatusCode::CONFLICT, "used")
        );
        assert_eq!(
            upload(
                &names,
                &key,
                "alice",
                vec![bundle(1, 5, &key)],
                Some(bundle(1, 5, &key))
            )
            .await
            .unwrap_err(),
            Refused(StatusCode::CONFLICT, "used")
        );
        // The legacy upload stays reserved even when the pool is empty.
        assert_eq!(
            names.lookup("alice").await.unwrap_err(),
            Refused(StatusCode::SERVICE_UNAVAILABLE, "exhausted")
        );
        // A replaced last resort is never taken as a pairwise bundle after.
        upload(&names, &key, "alice", Vec::new(), Some(bundle(1, 8, &key)))
            .await
            .unwrap();
        assert_eq!(
            upload(&names, &key, "alice", vec![bundle(1, 9, &key)], None)
                .await
                .unwrap_err(),
            Refused(StatusCode::CONFLICT, "used")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_name_follows_the_account_id_and_a_new_key_drops_the_bundles() {
        let dir = temp("pin");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &key, false).await.unwrap();
        upload(&names, &key, "alice", vec![bundle(1, 1, &key)], None)
            .await
            .unwrap();
        // Renamed on X: the name follows the id, bundles kept.
        assert_eq!(
            bind(&names, "42", "alice2", &key, false)
                .await
                .unwrap()
                .outcome,
            "registered"
        );
        assert_eq!(
            names.lookup("alice").await.unwrap_err(),
            Refused(StatusCode::NOT_FOUND, "not_registered")
        );
        assert!(!names.lookup("alice2").await.unwrap().last_resort);
        // Another account takes the old handle.
        let other = IDSeed([2; 32]).name_key("2");
        bind(&names, "43", "alice", &other, false).await.unwrap();
        assert_eq!(
            names.lookup("alice").await.unwrap_err(),
            Refused(StatusCode::SERVICE_UNAVAILABLE, "exhausted")
        );
        // A new key replaces the old and its bundles.
        upload(&names, &key, "alice2", vec![bundle(1, 2, &key)], None)
            .await
            .unwrap();
        let new = IDSeed([3; 32]).name_key("3");
        assert_eq!(
            bind(&names, "42", "alice2", &new, true)
                .await
                .unwrap()
                .outcome,
            "rekeyed"
        );
        assert_eq!(
            names.lookup("alice2").await.unwrap_err(),
            Refused(StatusCode::SERVICE_UNAVAILABLE, "exhausted")
        );
        // Signed calls are made with the bound key only.
        let now = names.now();
        let old = Signed::new(&key, &network().id(), "account", "alice2", now, &[]);
        assert_eq!(
            names.account(&old).await.unwrap_err(),
            Refused(StatusCode::FORBIDDEN, "key")
        );
        let current = Signed::new(&new, &network().id(), "account", "alice2", now, &[]);
        assert_eq!(names.account(&current).await.unwrap().user_id, "42");
        let stale = Signed::new(&new, &network().id(), "account", "alice2", now - 3_600, &[]);
        assert_eq!(
            names.account(&stale).await.unwrap_err(),
            Refused(StatusCode::UNAUTHORIZED, "signature")
        );
        // It all survives a restart.
        drop(names);
        let reopened = super::tests::names(&dir, NamesSection::default()).await;
        assert_eq!(reopened.account(&current).await.unwrap().handle, "alice2");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Two registrations with one sign-in code, racing: the code is read
    /// and spent within one registration, so only the first binds.
    #[tokio::test]
    async fn a_sign_in_code_binds_once_however_registrations_race() {
        let dir = temp("race");
        let names = Arc::new(names(&dir, NamesSection::default()).await);
        let SignedIn { code, .. } = names.signed_in("42", "alice", "").await.unwrap();
        // Both registrations are under way while the registry is busy.
        let busy = names.book.lock().await;
        let race = |seed: u8| {
            let names = names.clone();
            let code = code.clone();
            tokio::spawn(async move {
                let key = IDSeed([seed; 32]).name_key("1");
                register(&names, &code, &key, true).await
            })
        };
        let (first, second) = (race(1), race(2));
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        drop(busy);
        let results = [first.await.unwrap(), second.await.unwrap()];
        assert_eq!(
            results.iter().filter(|r| r.is_ok()).count(),
            1,
            "{results:?}"
        );
        assert!(results.contains(&Err(Refused(StatusCode::NOT_FOUND, "code"))));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A registry change that cannot be written is answered `503 storage`
    /// and served by no later call, nor made permanent by a later save:
    /// a rekey leaves the old key and its bundles, a lookup takes no
    /// bundle, a registration binds nothing, an upload adds nothing and an
    /// acknowledgement drops nothing. An address recorded in `used.bin`
    /// before the write failed stays recorded, and is not handed out.
    #[tokio::test]
    async fn a_change_the_registry_cannot_save_is_not_served() {
        let dir = temp("unsaved");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &key, false).await.unwrap();
        upload(
            &names,
            &key,
            "alice",
            vec![bundle(1, 1, &key), bundle(1, 2, &key)],
            Some(bundle(1, 9, &key)),
        )
        .await
        .unwrap();
        let now = names.now();
        let escrow = escrow_address(5);
        let record = held("alice", 5, now, claimed_by(&key, now), 25);
        drop(names.account_for(&escrow, &record.secret).await.unwrap());
        {
            let mut book = names.book.lock().await;
            let mut next = book.clone();
            next.escrows.insert(escrow.clone(), record);
            names.commit(&mut book, next).await.unwrap();
        }
        // Every write fails while the registry's temporary file is a
        // directory.
        let blocked = registry(&dir).join("names.json.tmp");
        std::fs::create_dir_all(&blocked).unwrap();
        let storage = Refused(StatusCode::SERVICE_UNAVAILABLE, "storage");
        let new = IDSeed([3; 32]).name_key("3");
        assert_eq!(
            bind(&names, "42", "alice", &new, true).await.unwrap_err(),
            storage
        );
        assert_eq!(names.lookup("alice").await.unwrap_err(), storage);
        let bob = IDSeed([2; 32]).name_key("2");
        assert_eq!(
            bind(&names, "43", "bob", &bob, false).await.unwrap_err(),
            storage
        );
        assert_eq!(
            upload(&names, &key, "alice", Vec::new(), Some(bundle(1, 8, &key)))
                .await
                .unwrap_err(),
            storage
        );
        let received = Signed::new(&key, &network().id(), "received", "alice", now, &[&escrow]);
        assert_eq!(
            names
                .received(&received, std::slice::from_ref(&escrow))
                .await
                .unwrap_err(),
            storage
        );
        async fn unchanged(
            names: &Names,
            key: &shielded_csv_core::resource::id::PrivateKey,
            escrow: &str,
        ) {
            let hex_key = hex::encode(key.derive_pubkey().to_bytes());
            assert_eq!(names.key("alice").await.unwrap().key, hex_key);
            assert_eq!(
                names.key("bob").await.unwrap_err(),
                Refused(StatusCode::NOT_FOUND, "not_registered")
            );
            // The bundle the refused lookup recorded used, and the last
            // resort the refused upload did, stay in the registry, but are
            // never handed out: `used.bin` names them.
            let signed = Signed::new(key, &network().id(), "account", "alice", names.now(), &[]);
            let account = names.account(&signed).await.unwrap();
            assert_eq!((account.unused, account.last_resort), (1, false));
            let book = names.book.lock().await;
            assert_eq!(book.names["42"].bundles.len(), 2);
            let name = &book.names["42"];
            assert_eq!(
                name.last_resort.as_deref(),
                Some(bundle(1, 9, key).as_str())
            );
            assert!(book.escrows.contains_key(escrow));
        }
        unchanged(&names, &key, &escrow).await;
        // A later save writes none of it.
        std::fs::remove_dir(&blocked).unwrap();
        let carl = IDSeed([4; 32]).name_key("4");
        bind(&names, "44", "carl", &carl, false).await.unwrap();
        unchanged(&names, &key, &escrow).await;
        drop(names);
        let reopened = super::tests::names(&dir, NamesSection::default()).await;
        unchanged(&reopened, &key, &escrow).await;
        assert_eq!(reopened.key("carl").await.unwrap().user_id, "44");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A sign-in supersedes every older one for its account or its handle:
    /// an older code, still within its ten minutes, can neither move a
    /// renamed account back to its old handle nor take that handle from
    /// the account that holds it now.
    #[tokio::test]
    async fn an_older_sign_in_cannot_undo_a_newer_one() {
        let dir = temp("superseded");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        let SignedIn { code: old, .. } = names.signed_in("42", "alice", "Alice").await.unwrap();
        let SignedIn { code: renamed, .. } =
            names.signed_in("42", "alice2", "Alice").await.unwrap();
        assert_eq!(
            register(&names, &renamed, &key, false)
                .await
                .unwrap()
                .account
                .handle,
            "alice2"
        );
        assert_eq!(
            register(&names, &old, &key, false).await.unwrap_err(),
            Refused(StatusCode::NOT_FOUND, "code")
        );
        assert_eq!(names.key("alice2").await.unwrap().user_id, "42");
        // Another account signs in with the old handle and registers it:
        // an earlier code for that handle, whosever, is spent with it.
        let SignedIn { code: stale, .. } = names.signed_in("42", "alice", "Alice").await.unwrap();
        let other = IDSeed([2; 32]).name_key("2");
        let SignedIn { code: newer, .. } =
            names.signed_in("43", "alice", "Not Alice").await.unwrap();
        register(&names, &newer, &other, false).await.unwrap();
        assert_eq!(
            register(&names, &stale, &key, false).await.unwrap_err(),
            Refused(StatusCode::NOT_FOUND, "code")
        );
        let holder = names.key("alice").await.unwrap();
        assert_eq!(
            (holder.user_id.as_str(), holder.name.as_str()),
            ("43", "Not Alice")
        );
        // The sign-in that named 42 @alice again said 42 no longer holds
        // @alice2: that binding waits for 42's next registration.
        assert_eq!(
            names.key("alice2").await.unwrap_err(),
            Refused(StatusCode::NOT_FOUND, "not_registered")
        );
        // Codes for other accounts and handles are left alone.
        let SignedIn { code: carl, .. } = names.signed_in("44", "carl", "").await.unwrap();
        names.signed_in("45", "dave", "").await.unwrap();
        register(&names, &carl, &IDSeed([4; 32]).name_key("4"), false)
            .await
            .unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A code held back while its caller decides is released only while
    /// it is still current: a newer sign-in for its handle, registered or
    /// not, has dropped it, and one not released is withdrawn.
    #[tokio::test]
    async fn a_held_back_code_is_released_only_while_still_current() {
        let dir = temp("held-back");
        let names = names(&dir, NamesSection::default()).await;
        let current = names.signed_in("41", "zed", "").await.unwrap();
        assert_eq!(names.release(current.clone(), true), Some(current));
        let withdrawn = names.signed_in("42", "amy", "").await.unwrap();
        assert_eq!(names.release(withdrawn.clone(), false), None);
        assert_eq!(
            register(
                &names,
                &withdrawn.code,
                &IDSeed([2; 32]).name_key("2"),
                false
            )
            .await
            .unwrap_err(),
            Refused(StatusCode::NOT_FOUND, "code")
        );
        // A newer sign-in for the handle, then registered.
        let older = names.signed_in("43", "bea", "").await.unwrap();
        bind(&names, "44", "bea", &IDSeed([4; 32]).name_key("4"), false)
            .await
            .unwrap();
        assert_eq!(names.release(older, true), None);
        assert_eq!(names.key("bea").await.unwrap().user_id, "44");
        // A newer sign-in for the account, under another handle.
        let older = names.signed_in("45", "cal", "").await.unwrap();
        names.signed_in("45", "cal2", "").await.unwrap();
        assert_eq!(names.release(older, true), None);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// X giving a registered handle to another account is X's word that
    /// the binding is stale: once that account's sign-in is verified,
    /// lookups and key queries answer the handle unregistered (a tip goes
    /// to escrow, a kept bundle is reported changed), saved first, so a
    /// restart serves the same, until the new account registers its code.
    /// A code that expires unredeemed leaves the handle unregistered. The
    /// former owner keeps its record (bundles, upload hint), and is active
    /// again under whichever handle its next registration names.
    #[tokio::test]
    async fn a_handle_x_gives_another_account_is_suspended_at_its_sign_in() {
        let dir = temp("reassigned");
        let names = names(&dir, NamesSection::default()).await;
        let old = IDSeed([1; 32]).name_key("1");
        let new = IDSeed([2; 32]).name_key("2");
        let unregistered = Refused(StatusCode::NOT_FOUND, "not_registered");
        bind(&names, "9", "carol", &old, false).await.unwrap();
        upload(
            &names,
            &old,
            "carol",
            vec![bundle(1, 1, &old), bundle(1, 2, &old)],
            None,
        )
        .await
        .unwrap();
        assert_eq!(names.key("carol").await.unwrap().user_id, "9");

        // X verifies account 19 as @carol; 19 has not registered its code.
        let start = names.now();
        let SignedIn { code, .. } = names.signed_in("19", "carol", "").await.unwrap();
        assert_eq!(names.lookup("carol").await.unwrap_err(), unregistered);
        assert_eq!(names.key("carol").await.unwrap_err(), unregistered);
        // Saved: a restart serves the same.
        drop(names);
        let names = names_reopened(&dir).await;
        assert_eq!(names.lookup("carol").await.unwrap_err(), unregistered);
        // The former owner's record stays: its bundles and its key's hint.
        {
            let book = names.book.lock().await;
            let former = &book.names["9"];
            assert!(former.handle.is_empty());
            assert_eq!(former.bundles.len(), 2);
            assert!(
                book.hints
                    .contains_key(&hex::encode(old.derive_pubkey().to_bytes()))
            );
        }
        // The code (lost with the restart, or expired) never redeemed: the
        // handle stays unregistered, not silently given back.
        assert_eq!(
            register(&names, &code, &new, false).await.unwrap_err(),
            Refused(StatusCode::NOT_FOUND, "code")
        );
        names.set_clock(Box::new(move || start + CODE_TTL_SECS + 1));
        assert_eq!(names.lookup("carol").await.unwrap_err(), unregistered);

        // 19 signs in again and registers: @carol is 19's.
        let SignedIn { code, .. } = names.signed_in("19", "carol", "").await.unwrap();
        register(&names, &code, &new, false).await.unwrap();
        assert_eq!(names.key("carol").await.unwrap().user_id, "19");
        // 9 signs in under a new handle and registers it, bundles and all.
        bind(&names, "9", "carol_two", &old, false).await.unwrap();
        assert_eq!(names.key("carol_two").await.unwrap().user_id, "9");
        assert_eq!(names.lookup("carol_two").await.unwrap().user_id, "9");
        // X gives @carol back to 9: suspended from 19 at the sign-in, and
        // @carol_two with it (9 no longer holds it); 9's once it registers.
        let SignedIn { code, .. } = names.signed_in("9", "carol", "").await.unwrap();
        assert_eq!(names.key("carol").await.unwrap_err(), unregistered);
        assert_eq!(names.key("carol_two").await.unwrap_err(), unregistered);
        register(&names, &code, &old, false).await.unwrap();
        assert_eq!(names.key("carol").await.unwrap().user_id, "9");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A suspension a verified sign-in could not save is served all the
    /// same: wherever the handle resolves to the stale binding (a lookup,
    /// even of a last resort, which writes nothing; a key query; a call
    /// signed as it) the service answers `503 storage` until a save holds
    /// the suspension, which the next one that succeeds makes. Held in
    /// memory to a bound, past which a sign-in fails rather than forget
    /// one. A registration the account makes from a newer sign-in for the
    /// handle is not undone by it.
    #[tokio::test]
    async fn a_suspension_that_cannot_be_saved_is_refused_until_one_is() {
        let dir = temp("unsaved-suspension");
        let names = names(&dir, NamesSection::default()).await;
        let old = IDSeed([1; 32]).name_key("1");
        let dave = IDSeed([2; 32]).name_key("2");
        let erin = IDSeed([3; 32]).name_key("3");
        let storage = Refused(StatusCode::SERVICE_UNAVAILABLE, "storage");
        let unregistered = Refused(StatusCode::NOT_FOUND, "not_registered");
        bind(&names, "9", "carol", &old, false).await.unwrap();
        upload(&names, &old, "carol", Vec::new(), Some(bundle(1, 9, &old)))
            .await
            .unwrap();
        bind(&names, "7", "dave", &dave, false).await.unwrap();
        bind(&names, "8", "erin", &erin, false).await.unwrap();
        let blocked = registry(&dir).join("names.json.tmp");
        std::fs::create_dir_all(&blocked).unwrap();

        // X verifies account 19 as @carol: the suspension cannot be saved.
        assert!(names.signed_in("19", "carol", "").await.is_none());
        assert_eq!(names.key("carol").await.unwrap_err(), storage);
        assert_eq!(names.lookup("carol").await.unwrap_err(), storage);
        let now = names.now();
        let account = Signed::new(&old, &network().id(), "account", "carol", now, &[]);
        assert_eq!(names.account(&account).await.unwrap_err(), storage);
        let tips = Signed::new(&old, &network().id(), "tips", "carol", now, &["-"]);
        assert_eq!(names.tips(&tips, None).await.unwrap_err(), storage);
        // Account 7 renamed: its binding under @dave is stale.
        assert!(names.signed_in("7", "dave2", "").await.is_none());
        assert_eq!(names.key("dave").await.unwrap_err(), storage);
        // At the bound, a sign-in that would hold one more fails.
        assert!(names.signed_in("18", "erin", "").await.is_none());
        assert_eq!(names.key("erin").await.unwrap().user_id, "8");
        // X gives @carol back to 9, which has nothing to save: a code.
        let SignedIn { code, .. } = names.signed_in("9", "carol", "").await.unwrap();
        assert_eq!(names.key("carol").await.unwrap_err(), storage);

        std::fs::remove_dir(&blocked).unwrap();
        // 9 registers that code: @carol is 9's, and the save holds @dave's
        // suspension too.
        let registered = register(&names, &code, &old, false).await.unwrap();
        assert_eq!(registered.account.handle, "carol");
        assert_eq!(names.key("carol").await.unwrap().user_id, "9");
        assert_eq!(names.key("dave").await.unwrap_err(), unregistered);
        assert!(names.unsaved.lock().unwrap().is_empty());
        drop(names);
        let names = names_reopened(&dir).await;
        assert_eq!(names.key("carol").await.unwrap().user_id, "9");
        assert_eq!(names.key("dave").await.unwrap_err(), unregistered);
        assert!(names.signed_in("18", "erin", "").await.is_some());
        assert_eq!(names.key("erin").await.unwrap_err(), unregistered);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A suspension never saved does not survive a restart: the service is
    /// back to what it last saved, as if that sign-in had not happened,
    /// until the new owner signs in again.
    #[tokio::test]
    async fn a_restart_serves_what_was_saved_until_the_new_owner_signs_in_again() {
        let dir = temp("unsaved-restart");
        let names = names(&dir, NamesSection::default()).await;
        let old = IDSeed([1; 32]).name_key("1");
        let storage = Refused(StatusCode::SERVICE_UNAVAILABLE, "storage");
        let unregistered = Refused(StatusCode::NOT_FOUND, "not_registered");
        bind(&names, "9", "carol", &old, false).await.unwrap();
        let blocked = registry(&dir).join("names.json.tmp");
        std::fs::create_dir_all(&blocked).unwrap();
        assert!(names.signed_in("19", "carol", "").await.is_none());
        assert_eq!(names.key("carol").await.unwrap_err(), storage);
        drop(names);
        std::fs::remove_dir(&blocked).unwrap();
        let names = names_reopened(&dir).await;
        assert_eq!(names.key("carol").await.unwrap().user_id, "9");
        assert!(names.signed_in("19", "carol", "").await.is_some());
        assert_eq!(names.key("carol").await.unwrap_err(), unregistered);
        drop(names);
        let names = names_reopened(&dir).await;
        assert_eq!(names.key("carol").await.unwrap_err(), unregistered);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The display name X's API gave at the registering sign-in is kept
    /// with the account (cleaned), answered with a lookup and a key query,
    /// and replaced by the next registration; the last upload's highest
    /// address and hint are kept and answered with the account.
    #[tokio::test]
    async fn the_registered_name_and_the_last_uploads_hint_are_kept() {
        let dir = temp("display");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        let SignedIn { code, .. } = names
            .signed_in("42", "alice", "Alice\u{202e} \u{7}Liddell")
            .await
            .unwrap();
        register(&names, &code, &key, false).await.unwrap();
        assert_eq!(names.key("alice").await.unwrap().name, "Alice Liddell");
        let upload = Bundles {
            bundles: vec![bundle(1, 1, &key)],
            last_resort: Some(bundle(1, 9, &key)),
            issued: Some("0A0b0c0d".into()),
            previous: None,
        };
        let signed = Signed::new(
            &key,
            &network().id(),
            "bundles",
            "alice",
            names.now(),
            &names::bundles_arguments(&upload),
        );
        let account = names.upload_bundles(&signed, &upload).await.unwrap();
        let top = PaymentRequest::decode(names::bundle_request(&bundle(1, 9, &key)))
            .unwrap()
            .opening
            .address();
        assert_eq!(
            account.issued,
            Some(names::Issued {
                address: hex::encode(top.to_bytes()),
                hint: "0a0b0c0d".into(),
                // The upload's last request names its one courier.
                couriers: vec![bundle(1, 9, &key)],
            })
        );
        assert_eq!(names.lookup("alice").await.unwrap().name, "Alice Liddell");
        // A hint that is not one is refused.
        let bad = Bundles {
            bundles: vec![bundle(1, 2, &key)],
            last_resort: None,
            issued: Some("nothex!!".into()),
            previous: None,
        };
        let signed = Signed::new(
            &key,
            &network().id(),
            "bundles",
            "alice",
            names.now(),
            &names::bundles_arguments(&bad),
        );
        assert_eq!(
            names.upload_bundles(&signed, &bad).await.unwrap_err(),
            Refused(StatusCode::BAD_REQUEST, "hint")
        );
        bind(&names, "42", "alice", &key, false).await.unwrap();
        assert_eq!(names.key("alice").await.unwrap().name, "");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An escrow record taken at `now`, quoted the default 14 days.
    fn held(handle: &str, secret: u8, now: u64, held: Custody, amount: u64) -> EscrowRecord {
        EscrowRecord {
            handle: handle.into(),
            secret: hex::encode([secret; 16]),
            coin: hex::encode([secret; 32]),
            amount,
            tipped_at: now,
            expires_at: now + 14 * DAY,
            held,
        }
    }

    /// A claim's address hint, which the service keeps and lists unread.
    const HINT: &str = "0a0b0c0d";

    fn escrow_address(secret: u8) -> String {
        let gift = Gift::from_secret(&network(), &hex::encode([secret; 16])).unwrap();
        hex::encode(gift.address.to_bytes())
    }

    /// The address (hex) [`claimed_by`] claims to: [`request_for`]`(3, 3)`'s.
    fn claimed_address() -> String {
        bundle_address(&request_for(3, 3, "http://127.0.0.1:9")).unwrap()
    }

    fn claimed_by(key: &shielded_csv_core::resource::id::PrivateKey, at: u64) -> Custody {
        Custody::Claimed {
            at,
            to: claimed_address(),
            key: hex::encode(key.derive_pubkey().to_bytes()),
            hint: "00000000".into(),
        }
    }

    /// A claim's request names the service's own courier, as a faucet
    /// payout's does: the sweep's coin is delivered to the courier the
    /// request names, so any other would have the service connect wherever
    /// a claimant says. A claim whose sweep fails before it is signed leaves
    /// the escrow held, for another claim.
    #[tokio::test]
    async fn a_claim_pays_only_a_request_naming_the_services_courier() {
        let dir = temp("claim-courier");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &key, false).await.unwrap();
        let now = names.now();
        let escrow = escrow_address(5);
        names
            .book
            .lock()
            .await
            .escrows
            .insert(escrow.clone(), held("alice", 5, now, Custody::Held, 10));
        let claim = |courier: &str| {
            let request = request_for(3, 3, courier);
            let signed = Signed::new(
                &key,
                &network().id(),
                "claim",
                "alice",
                now,
                &[&escrow, &request, HINT],
            );
            (signed, request)
        };
        for elsewhere in [
            "https://169.254.169.254/latest",
            "https://127.0.0.1:9",
            "http://localhost:9",
        ] {
            let (signed, request) = claim(elsewhere);
            assert_eq!(
                names
                    .claim(&signed, &escrow, &request, HINT)
                    .await
                    .unwrap_err(),
                Refused(StatusCode::BAD_REQUEST, "request"),
                "{elsewhere}"
            );
        }
        // The service's courier passes; this sweep then fails on the
        // unreachable test network, not on the request, before it is
        // signed: the escrow is held again.
        let (signed, request) = claim("http://127.0.0.1:9");
        assert_eq!(
            names
                .claim(&signed, &escrow, &request, HINT)
                .await
                .unwrap_err(),
            Refused(StatusCode::BAD_GATEWAY, "failed")
        );
        assert_eq!(names.book.lock().await.escrows[&escrow].held, Custody::Held);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An escrow is swept once: the claim that swept it is answered again
    /// when made again (its answer lost), any other claim is `409
    /// claimed`, and the listing shows the payout to the key that claimed
    /// it alone — the handle's next binding included — until that key says
    /// it is credited, which drops the record and its keyfile.
    #[tokio::test]
    async fn a_claimed_escrow_is_kept_for_its_claimant_until_it_says_it_is_credited() {
        let dir = temp("payout");
        let names = names(&dir, NamesSection::default()).await;
        let alice = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &alice, false).await.unwrap();
        let now = names.now();
        let escrow = escrow_address(5);
        names.book.lock().await.escrows.insert(
            escrow.clone(),
            held("alice", 5, now, claimed_by(&alice, now), 25),
        );
        std::fs::write(names.keyfile(&escrow), b"kept").unwrap();
        let request = |address: u8| request_for(address, address, "http://127.0.0.1:9");
        let claim = |key: &shielded_csv_core::resource::id::PrivateKey, address: u8| {
            let request = request(address);
            (
                Signed::new(
                    key,
                    &network().id(),
                    "claim",
                    "alice",
                    now,
                    &[&escrow, &request, HINT],
                ),
                request,
            )
        };
        let (signed, again) = claim(&alice, 3);
        assert_eq!(
            names
                .claim(&signed, &escrow, &again, HINT)
                .await
                .unwrap()
                .amount,
            25
        );
        let (signed, other) = claim(&alice, 4);
        assert_eq!(
            names
                .claim(&signed, &escrow, &other, HINT)
                .await
                .unwrap_err(),
            Refused(StatusCode::CONFLICT, "claimed")
        );
        // Months on, a poll keeps it.
        names.set_clock(Box::new(move || now + 365 * DAY));
        names.poll().await;
        assert!(names.book.lock().await.escrows.contains_key(&escrow));
        names.set_clock(Box::new(move || now));
        // The handle binds another key: another key's claim is not listed
        // to it; the key that claimed it still sees its payout.
        let bob = IDSeed([2; 32]).name_key("2");
        bind(&names, "42", "alice", &bob, true).await.unwrap();
        let listing = |key| Signed::new(key, &network().id(), "tips", "alice", now, &["-"]);
        assert!(
            names
                .tips(&listing(&bob), None)
                .await
                .unwrap()
                .tips
                .is_empty()
        );
        let tips = names.tips(&listing(&alice), None).await.unwrap().tips;
        assert_eq!(tips[0].payout.as_ref().unwrap().to, claimed_address());
        let stranger = IDSeed([7; 32]).name_key("7");
        assert_eq!(
            names.tips(&listing(&stranger), None).await.unwrap_err(),
            Refused(StatusCode::FORBIDDEN, "key")
        );
        // Only the claimant's own acknowledgement drops it.
        let received = |key| {
            Signed::new(
                key,
                &network().id(),
                "received",
                "alice",
                now,
                &[escrow.as_str()],
            )
        };
        let escrows = [escrow.clone()];
        assert_eq!(
            names
                .received(&received(&bob), &escrows)
                .await
                .unwrap()
                .dropped,
            0
        );
        assert_eq!(
            names
                .received(&received(&stranger), &escrows)
                .await
                .unwrap_err(),
            Refused(StatusCode::FORBIDDEN, "key")
        );
        assert_eq!(
            names
                .received(&received(&alice), &escrows)
                .await
                .unwrap()
                .dropped,
            1
        );
        assert!(names.book.lock().await.escrows.is_empty());
        assert!(!names.keyfile(&escrow).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What the poll drops: a taken-back escrow a week after, a held one a
    /// week past its expiry (the service no longer sweeps it, and its
    /// sender refunds it from its own copy), a claimed one never; and any
    /// keyfile no record names.
    #[tokio::test]
    async fn the_poll_drops_only_what_can_move_nothing() {
        let dir = temp("droppable");
        let names = names(&dir, NamesSection::default()).await;
        let start = system_now();
        let key = IDSeed([1; 32]).name_key("1");
        let waiting = held("carol", 5, start, Custody::Held, 10);
        let expiry = names.expires_at(&waiting);
        assert!(!names.droppable(&waiting, expiry + CLOSED_KEPT_SECS - 1));
        assert!(names.droppable(&waiting, expiry + CLOSED_KEPT_SECS));
        let back = held("carol", 5, start, Custody::TakenBack { at: start }, 10);
        assert!(!names.droppable(&back, start + CLOSED_KEPT_SECS - 1));
        assert!(names.droppable(&back, start + CLOSED_KEPT_SECS));
        let claimed = held("carol", 5, start, claimed_by(&key, start), 10);
        assert!(!names.droppable(&claimed, start + 10 * 365 * DAY));
        // A keyfile left credited by an upload whose record was not saved.
        let gift = Gift::from_secret(&network(), &hex::encode([9u8; 16])).unwrap();
        drop(
            names
                .account_for(&escrow_address(9), &gift.secret)
                .await
                .unwrap(),
        );
        names.poll().await;
        assert!(!names.keyfile(&escrow_address(9)).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An escrow is taken on only with a proof of its own coin: one that
    /// does not parse, or is another account's, is refused before anything
    /// is kept, and a body that does not parse echoes nothing. Escrows held
    /// for a handle, and kept in all, are bounded.
    #[tokio::test]
    async fn an_escrow_needs_its_own_coins_proof_and_escrows_are_bounded() {
        let dir = temp("bound");
        let names = names(
            &dir,
            NamesSection {
                max_escrows: Some(3),
                max_escrows_per_handle: Some(2),
                ..Default::default()
            },
        )
        .await;
        let secret = |n: u8| hex::encode([n; 16]);
        assert_eq!(
            names
                .upload_escrow("eve", &secret(2), "0a0b")
                .await
                .unwrap_err(),
            Refused(StatusCode::BAD_REQUEST, "proof")
        );
        assert_eq!(
            names
                .upload_escrow("eve", "nothex", "0a0b")
                .await
                .unwrap_err(),
            Refused(StatusCode::BAD_REQUEST, "secret")
        );
        assert!(!names.keyfile(&escrow_address(2)).exists());
        let refused = body::<EscrowBody>(&Bytes::from(format!(
            "{{\"handle\": 7, \"secret\": \"{}\", \"proof\": \"\"}}",
            secret(3)
        )))
        .err()
        .unwrap();
        assert_eq!(refused, Refused(StatusCode::BAD_REQUEST, "body"));
        let start = system_now();
        let key = IDSeed([1; 32]).name_key("1");
        let mut book = names.book.lock().await;
        book.escrows
            .insert(escrow_address(1), held("eve", 1, start, Custody::Held, 1));
        assert!(names.admits(&book, "eve"));
        book.escrows
            .insert(escrow_address(2), held("eve", 2, start, Custody::Held, 1));
        // Two held for eve: no third for her, one for another handle.
        assert!(!names.admits(&book, "eve"));
        assert!(names.admits(&book, "fay"));
        // A claimed one counts in all, until acknowledged; a taken-back one
        // does not.
        book.escrows.insert(
            escrow_address(3),
            held("fay", 3, start, claimed_by(&key, start), 1),
        );
        assert!(!names.admits(&book, "fay"));
        book.escrows.insert(
            escrow_address(3),
            held("fay", 3, start, Custody::TakenBack { at: start }, 1),
        );
        assert!(names.admits(&book, "fay"));
        drop(book);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A registry of another format, or naming none, is refused at start,
    /// clearly, rather than read in part.
    #[tokio::test]
    async fn a_registry_of_another_format_is_refused() {
        for book in [
            &br#"{"names":{},"escrows":{}}"#[..],
            &br#"{"format":1,"names":{},"escrows":{},"hints":{},"uploads":0}"#[..],
            &br#"{"format":3,"names":{},"escrows":{},"hints":{},"uploads":0}"#[..],
        ] {
            let dir = temp("old-book");
            std::fs::create_dir_all(registry(&dir)).unwrap();
            std::fs::write(registry(&dir).join("names.json"), book).unwrap();
            let opened = Names::open(
                network(),
                ReqwestTransport::shared(),
                NetworkProver::new(&network().consensus, None).unwrap(),
                &NamesSection {
                    data_dir: Some(dir.join("names")),
                    ..Default::default()
                },
                &[("the faucet's data_dir", &dir.join("faucet"))],
                &Url::parse("https://app.test/").unwrap(),
                "https://courier.test",
            )
            .await;
            let error = opened.err().unwrap().to_string();
            assert!(error.contains("this one reads format 2"), "{error}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// A listing is served in pages of at most [`TIPS_PAGE`], in the order
    /// of the escrows' addresses, each a call signed over where it starts:
    /// read in turn they name every tip shown to the caller once, and a
    /// page asked to start anywhere but where its signature says is
    /// refused.
    #[tokio::test]
    async fn a_listing_is_served_in_signed_pages() {
        let dir = temp("pages");
        let names = names(&dir, NamesSection::default()).await;
        let alice = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &alice, false).await.unwrap();
        let now = names.now();
        let total = 2 * TIPS_PAGE + TIPS_PAGE / 2;
        {
            let mut book = names.book.lock().await;
            for i in 0..total {
                let mut record = held("alice", 0, now, Custody::TakenBack { at: now }, i as u64);
                record.coin = format!("{i:064x}");
                book.escrows.insert(format!("{:064x}", i * 7 + 1), record);
                // Another handle's: never listed to alice.
                book.escrows.insert(
                    format!("{:064x}", i * 7 + 2),
                    held("bob", 0, now, Custody::TakenBack { at: now }, 0),
                );
            }
        }
        let mut seen = Vec::new();
        let mut sizes = Vec::new();
        let mut after: Option<String> = None;
        loop {
            let signed = Signed::new(
                &alice,
                &network().id(),
                "tips",
                "alice",
                now,
                &names::tips_arguments(after.as_deref()),
            );
            let page = names.tips(&signed, after.as_deref()).await.unwrap();
            sizes.push(page.tips.len());
            seen.extend(page.tips.iter().map(|t| t.amount));
            match page.next {
                Some(next) => {
                    assert_eq!(Some(&next), page.tips.last().map(|t| &t.escrow));
                    after = Some(next);
                }
                None => break,
            }
        }
        assert_eq!(sizes, [TIPS_PAGE, TIPS_PAGE, TIPS_PAGE / 2]);
        assert_eq!(seen, (0..total as u64).collect::<Vec<_>>());
        // Signed for the first page, asked for a later one.
        let first = Signed::new(&alice, &network().id(), "tips", "alice", now, &["-"]);
        assert_eq!(
            names
                .tips(&first, Some(&format!("{:064x}", 8)))
                .await
                .unwrap_err(),
            Refused(StatusCode::UNAUTHORIZED, "signature")
        );
        // A test page of one.
        names.set_page(1);
        let page = names.tips(&first, None).await.unwrap();
        assert_eq!(page.tips.len(), 1);
        assert_eq!(page.next, Some(format!("{:064x}", 1)));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Proof services that answer nothing, each request taking `delay`:
    /// counts the requests made through it.
    struct SlowProofs {
        delay: Duration,
        requests: std::sync::atomic::AtomicUsize,
    }

    impl SlowProofs {
        fn request(
            &self,
        ) -> shielded_csv_wallet::transport::BoxFuture<
            '_,
            Result<
                shielded_csv_wallet::transport::Response,
                shielded_csv_wallet::transport::TransportError,
            >,
        > {
            self.requests
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move {
                tokio::time::sleep(self.delay).await;
                Err("unreachable".into())
            })
        }
    }

    impl shielded_csv_wallet::transport::Transport for SlowProofs {
        fn request<'a>(
            &'a self,
            _: &'static str,
            _: &'a str,
            _: Option<String>,
            _: Vec<u8>,
            _: usize,
        ) -> shielded_csv_wallet::transport::BoxFuture<
            'a,
            Result<
                shielded_csv_wallet::transport::Response,
                shielded_csv_wallet::transport::TransportError,
            >,
        > {
            SlowProofs::request(self)
        }
        fn get<'a>(
            &'a self,
            _: &'a str,
            _: usize,
        ) -> shielded_csv_wallet::transport::BoxFuture<
            'a,
            Result<
                shielded_csv_wallet::transport::Response,
                shielded_csv_wallet::transport::TransportError,
            >,
        > {
            self.request()
        }
        fn post<'a>(
            &'a self,
            _: &'a str,
            _: &'static str,
            _: Vec<u8>,
            _: usize,
        ) -> shielded_csv_wallet::transport::BoxFuture<
            'a,
            Result<
                shielded_csv_wallet::transport::Response,
                shielded_csv_wallet::transport::TransportError,
            >,
        > {
            self.request()
        }
        fn put<'a>(
            &'a self,
            _: &'a str,
            _: &'static str,
            _: Vec<u8>,
            _: usize,
        ) -> shielded_csv_wallet::transport::BoxFuture<
            'a,
            Result<
                shielded_csv_wallet::transport::Response,
                shielded_csv_wallet::transport::TransportError,
            >,
        > {
            self.request()
        }
    }

    /// A full page of waiting tips is answered from the book, well inside a
    /// wallet's 30 s request deadline however slow the proof services are:
    /// the listing looks nothing up (a take-back the service has not seen
    /// is found by the claim, which answers `410 taken_back`), and it does
    /// not wait for the accounts' lock, which a poll or a claim holds
    /// across its own lookups. So a wallet always gets the page and its
    /// `next`, and moves on.
    #[tokio::test]
    async fn a_full_page_is_answered_without_lookups_or_the_accounts_lock() {
        let dir = temp("slow-page");
        let proofs = Arc::new(SlowProofs {
            delay: Duration::from_millis(350),
            requests: Default::default(),
        });
        let validator = shielded_csv_core::testing::validator_key(5).service_key();
        let names = Names::open(
            Network {
                vrpc: Some("http://127.0.0.1:9".into()),
                validator: Some(validator),
                validator_url: Some("http://127.0.0.1:9".into()),
                ..network()
            },
            proofs.clone(),
            NetworkProver::new(&network().consensus, None).unwrap(),
            &NamesSection {
                data_dir: Some(dir.join("names")),
                ..Default::default()
            },
            &[("the faucet's data_dir", &dir.join("faucet"))],
            &Url::parse("https://app.test/").unwrap(),
            "http://127.0.0.1:9",
        )
        .await
        .unwrap();
        let alice = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &alice, false).await.unwrap();
        let now = names.now();
        {
            let mut book = names.book.lock().await;
            for secret in 1..=TIPS_PAGE as u8 + 1 {
                book.escrows.insert(
                    escrow_address(secret),
                    held("alice", secret, now, Custody::Held, u64::from(secret)),
                );
            }
        }
        let first = Signed::new(&alice, &network().id(), "tips", "alice", now, &["-"]);
        let started = std::time::Instant::now();
        let page = tokio::time::timeout(Duration::from_secs(5), names.tips(&first, None))
            .await
            .expect("a page well inside the wallet's deadline")
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(page.tips.len(), TIPS_PAGE);
        assert!(page.tips.iter().all(|t| t.state == TipState::Waiting));
        assert_eq!(page.next, page.tips.last().map(|t| t.escrow.clone()));
        assert_eq!(
            proofs.requests.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the listing looks nothing up"
        );
        // A poll or a claim busy with an account's lookups: the next page
        // is answered all the same.
        let busy = names.accounts.lock().await;
        let after = page.next.unwrap();
        let signed = Signed::new(
            &alice,
            &network().id(),
            "tips",
            "alice",
            now,
            &[after.as_str()],
        );
        let rest = tokio::time::timeout(Duration::from_secs(5), names.tips(&signed, Some(&after)))
            .await
            .expect("not held behind the accounts' lock")
            .unwrap();
        assert_eq!((rest.tips.len(), rest.next), (1, None));
        drop(busy);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An upload signed by `key` for `handle`.
    async fn send(
        names: &Names,
        key: &shielded_csv_core::resource::id::PrivateKey,
        handle: &str,
        upload: &Bundles,
    ) -> Answer<Account> {
        let signed = Signed::new(
            key,
            &network().id(),
            "bundles",
            handle,
            names.now(),
            &names::bundles_arguments(upload),
        );
        names.upload_bundles(&signed, upload).await
    }

    /// Two copies of a wallet each read the account and upload, the one
    /// that issued further first: the other's upload, delayed, is not
    /// taken as the highest address issued. Its sender reads the account
    /// again, issues past the hint it finds, and uploads those.
    #[tokio::test]
    async fn a_delayed_upload_never_moves_the_hint_back() {
        let dir = temp("hint-order");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &key, false).await.unwrap();
        // Both read the account before either uploaded: no hint yet.
        let high = Bundles {
            bundles: vec![bundle(1, 15, &key)],
            last_resort: Some(bundle(1, 16, &key)),
            issued: Some("00000010".into()),
            previous: None,
        };
        let low = Bundles {
            bundles: vec![bundle(1, 5, &key)],
            last_resort: None,
            issued: Some("00000005".into()),
            previous: None,
        };
        send(&names, &key, "alice", &high).await.unwrap();
        assert_eq!(
            send(&names, &key, "alice", &low).await.unwrap_err(),
            Refused(StatusCode::CONFLICT, "issued")
        );
        let signed = Signed::new(&key, &network().id(), "account", "alice", names.now(), &[]);
        let top = hex::encode(
            PaymentRequest::decode(names::bundle_request(&bundle(1, 16, &key)))
                .unwrap()
                .opening
                .address()
                .to_bytes(),
        );
        let account = names.account(&signed).await.unwrap();
        assert_eq!(
            account.issued,
            Some(names::Issued {
                address: top.clone(),
                hint: "00000010".into(),
                couriers: vec![bundle(1, 16, &key)],
            })
        );
        assert_eq!(account.unused, 1);
        // Its sender reads the account again and issues past the hint.
        let again = Bundles {
            bundles: vec![bundle(1, 17, &key)],
            last_resort: None,
            issued: Some("00000011".into()),
            previous: Some(top),
        };
        let hint = send(&names, &key, "alice", &again)
            .await
            .unwrap()
            .issued
            .unwrap();
        assert_eq!(hint.hint, "00000011");
        // An upload adding an address names its hint.
        let unhinted = Bundles {
            bundles: vec![bundle(1, 18, &key)],
            last_resort: None,
            issued: None,
            previous: Some(hint.address),
        };
        assert_eq!(
            send(&names, &key, "alice", &unhinted).await.unwrap_err(),
            Refused(StatusCode::BAD_REQUEST, "hint")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A rekey whose write replaced the registry's file but could not be
    /// made durable (here its directory cannot be synced) is answered `503
    /// storage`, and is not made by reopening the registry either: the
    /// file, the service's memory and the answer agree.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_rekey_refused_for_storage_is_not_made_by_a_restart() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("rekey-sync");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &key, false).await.unwrap();
        let hex_key = hex::encode(key.derive_pubkey().to_bytes());
        // The directory can be written but not opened: a save renames its
        // file into place, then fails to sync the directory.
        let data = registry(&dir);
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o300)).unwrap();
        let new = IDSeed([3; 32]).name_key("3");
        let refused = bind(&names, "42", "alice", &new, true).await;
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            refused.unwrap_err(),
            Refused(StatusCode::SERVICE_UNAVAILABLE, "storage")
        );
        assert_eq!(names.key("alice").await.unwrap().key, hex_key);
        drop(names);
        let reopened = super::tests::names(&dir, NamesSection::default()).await;
        assert_eq!(reopened.key("alice").await.unwrap().key, hex_key);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// However many bundles a name has handed out, none is taken again, as
    /// a pairwise bundle or as the last resort, through a restart too.
    #[tokio::test]
    async fn a_handed_out_address_is_never_taken_again() {
        let dir = temp("used-forever");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &key, false).await.unwrap();
        let first = bundle(1, 0, &key);
        for batch in 1..=51u8 {
            let bundles: Vec<String> = (0..20).map(|i| bundle(batch, i, &key)).collect();
            upload(&names, &key, "alice", bundles, None).await.unwrap();
            for _ in 0..20 {
                assert!(!names.lookup("alice").await.unwrap().last_resort);
            }
        }
        let used = Refused(StatusCode::CONFLICT, "used");
        assert_eq!(
            upload(&names, &key, "alice", vec![first.clone()], None)
                .await
                .unwrap_err(),
            used
        );
        assert_eq!(
            upload(&names, &key, "alice", Vec::new(), Some(first.clone()))
                .await
                .unwrap_err(),
            used
        );
        drop(names);
        let names = super::tests::names(&dir, NamesSection::default()).await;
        assert_eq!(
            upload(&names, &key, "alice", vec![first], None)
                .await
                .unwrap_err(),
            used
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A listing is authorised against the registry it is read from: a
    /// rekey, and a tip that arrives after it, both queued behind the
    /// listing, are not seen by the key the rekey replaced.
    #[tokio::test]
    async fn a_listing_is_authorised_against_the_registry_it_reads() {
        let dir = temp("listing-snapshot");
        let names = Arc::new(names(&dir, NamesSection::default()).await);
        let alice = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &alice, false).await.unwrap();
        let now = names.now();
        names
            .book
            .lock()
            .await
            .escrows
            .insert(escrow_address(1), held("alice", 1, now, Custody::Held, 1));
        let SignedIn { code, .. } = names.signed_in("42", "alice", "").await.unwrap();
        let busy = names.book.lock().await;
        let listing = {
            let names = names.clone();
            let signed = Signed::new(&alice, &network().id(), "tips", "alice", now, &["-"]);
            tokio::spawn(async move { names.tips(&signed, None).await })
        };
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let rekey = {
            let names = names.clone();
            tokio::spawn(async move {
                register(&names, &code, &IDSeed([2; 32]).name_key("2"), true).await
            })
        };
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let later = {
            let names = names.clone();
            tokio::spawn(async move {
                names
                    .book
                    .lock()
                    .await
                    .escrows
                    .insert(escrow_address(2), held("alice", 2, now, Custody::Held, 2));
            })
        };
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        drop(busy);
        let page = listing.await.unwrap().unwrap();
        rekey.await.unwrap().unwrap();
        later.await.unwrap();
        assert_eq!(
            page.tips.iter().map(|t| t.amount).collect::<Vec<_>>(),
            [1],
            "{page:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An escrow's expiry is the one quoted to its sender when the service
    /// took it: a restart with another `escrow_days` moves no deadline
    /// already given.
    #[tokio::test]
    async fn an_escrows_expiry_is_the_one_quoted_when_it_was_taken() {
        let dir = temp("quoted-expiry");
        let names = names(
            &dir,
            NamesSection {
                escrow_days: Some(14),
                ..Default::default()
            },
        )
        .await;
        let alice = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &alice, false).await.unwrap();
        let now = names.now();
        let escrow = escrow_address(5);
        let record = held("alice", 5, now, Custody::Held, 10);
        drop(names.account_for(&escrow, &record.secret).await.unwrap());
        let quoted = names.expires_at(&record);
        assert_eq!(quoted, now + 14 * DAY);
        {
            let mut book = names.book.lock().await;
            let mut next = book.clone();
            next.escrows.insert(escrow.clone(), record);
            names.commit(&mut book, next).await.unwrap();
        }
        drop(names);
        let names = super::tests::names(
            &dir,
            NamesSection {
                escrow_days: Some(1),
                ..Default::default()
            },
        )
        .await;
        let record = names.book.lock().await.escrows[&escrow].clone();
        assert_eq!(names.expires_at(&record), quoted);
        names.set_clock(Box::new(move || now + 2 * DAY));
        let listing = Signed::new(
            &alice,
            &network().id(),
            "tips",
            "alice",
            now + 2 * DAY,
            &["-"],
        );
        let tip = &names.tips(&listing, None).await.unwrap().tips[0];
        assert_eq!((tip.expires_at, tip.state), (quoted, TipState::Waiting));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Calls that change nothing make no copy of the registry, which would
    /// hold its lock for as long as copying every name and escrow takes: a
    /// lookup of an unregistered handle or an exhausted pool, a refused
    /// upload, an acknowledgement of nothing, and a poll
    /// with nothing to drop.
    #[tokio::test]
    async fn calls_that_change_nothing_copy_no_registry() {
        let dir = temp("no-copy");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &key, false).await.unwrap();
        upload(&names, &key, "alice", Vec::new(), Some(bundle(1, 9, &key)))
            .await
            .unwrap();
        let copies = || names.copies.load(std::sync::atomic::Ordering::Relaxed);
        let before = copies();
        assert_eq!(
            names.lookup("bob").await.unwrap_err(),
            Refused(StatusCode::NOT_FOUND, "not_registered")
        );
        assert_eq!(
            names.lookup("alice").await.unwrap_err(),
            Refused(StatusCode::SERVICE_UNAVAILABLE, "exhausted")
        );
        let other = IDSeed([2; 32]).name_key("2");
        assert!(
            upload(&names, &other, "alice", Vec::new(), None)
                .await
                .is_err()
        );
        let received = Signed::new(&key, &network().id(), "received", "alice", names.now(), &[]);
        assert_eq!(names.received(&received, &[]).await.unwrap().dropped, 0);
        names.poll().await;
        assert_eq!(copies(), before);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A key's hint names, for each courier its uploads named, the last
    /// bundle uploaded naming it, newest courier first, at most
    /// [`names::ISSUED_COURIERS`] of them.
    #[tokio::test]
    async fn a_keys_hint_names_the_couriers_its_uploads_named() {
        let dir = temp("hint-couriers");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &key, false).await.unwrap();
        let at = |index: u8, courier: &str| {
            names::sign_bundle(&key, &network().id(), &request_for(1, index, courier))
        };
        let couriers = |names: &Names| {
            let book = names.book.try_lock().unwrap();
            let hint = &book.hints[&hex::encode(key.derive_pubkey().to_bytes())];
            hint.issued
                .couriers
                .iter()
                .map(|r| {
                    PaymentRequest::decode(names::bundle_request(r))
                        .unwrap()
                        .courier
                        .unwrap()
                })
                .collect::<Vec<_>>()
        };
        for (index, courier) in [
            (1, "https://a.test"),
            (2, "https://b.test"),
            (3, "https://a.test"),
        ] {
            upload(&names, &key, "alice", vec![at(index, courier)], None)
                .await
                .unwrap();
        }
        assert_eq!(couriers(&names), ["https://a.test", "https://b.test"]);
        let latest = &names.book.try_lock().unwrap().hints
            [&hex::encode(key.derive_pubkey().to_bytes())]
            .issued
            .couriers[0]
            .clone();
        assert_eq!(*latest, at(3, "https://a.test"));
        for (index, courier) in [
            (4, "https://c.test"),
            (5, "https://d.test"),
            (6, "https://e.test"),
        ] {
            upload(&names, &key, "alice", vec![at(index, courier)], None)
                .await
                .unwrap();
        }
        assert_eq!(
            couriers(&names),
            [
                "https://e.test",
                "https://d.test",
                "https://c.test",
                "https://a.test"
            ]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Each key keeps its own upload hint, which it alone reads, asked as
    /// no handle: the key the account was bound to before reads its own
    /// after a rekey, a key bound again uploads on the footing of its own,
    /// and a stranger reads none. At most [`KEYS_KEPT`] hints are kept per
    /// account, the one uploaded there longest ago going first; another
    /// account's uploads never push one out.
    #[tokio::test]
    async fn each_key_keeps_its_own_upload_hint() {
        let dir = temp("hints-per-key");
        let names = names(&dir, NamesSection::default()).await;
        let key = |n: u8| IDSeed([n; 32]).name_key("1");
        let address = |n: u8| {
            hex::encode(
                PaymentRequest::decode(names::bundle_request(&bundle(n, 1, &key(n))))
                    .unwrap()
                    .opening
                    .address()
                    .to_bytes(),
            )
        };
        let issued = |n: u8| {
            let names = &names;
            async move {
                let signed = Signed::new(&key(n), &network().id(), "issued", "-", names.now(), &[]);
                names
                    .issued(&signed)
                    .await
                    .map(|h| h.issued.map(|i| i.address))
            }
        };
        // Made as a handle, it is refused: the key alone names the hint.
        let signed = Signed::new(
            &key(1),
            &network().id(),
            "issued",
            "alice",
            names.now(),
            &[],
        );
        assert_eq!(
            names.issued(&signed).await.unwrap_err(),
            Refused(StatusCode::BAD_REQUEST, "handle")
        );
        bind(&names, "42", "alice", &key(1), false).await.unwrap();
        assert_eq!(issued(1).await.unwrap(), None);
        upload(&names, &key(1), "alice", vec![bundle(1, 1, &key(1))], None)
            .await
            .unwrap();
        bind(&names, "42", "alice", &key(2), true).await.unwrap();
        upload(&names, &key(2), "alice", vec![bundle(2, 1, &key(2))], None)
            .await
            .unwrap();
        assert_eq!(issued(1).await.unwrap(), Some(address(1)));
        assert_eq!(issued(2).await.unwrap(), Some(address(2)));
        assert_eq!(issued(7).await.unwrap(), None);
        // Bound again, the first key's account names its own hint.
        bind(&names, "42", "alice", &key(1), true).await.unwrap();
        let account = Signed::new(
            &key(1),
            &network().id(),
            "account",
            "alice",
            names.now(),
            &[],
        );
        assert_eq!(
            names
                .account(&account)
                .await
                .unwrap()
                .issued
                .map(|i| i.address),
            Some(address(1))
        );
        // Another account's uploads leave this account's hints alone.
        for n in 20..20 + KEYS_KEPT as u8 {
            bind(&names, "77", "bob", &key(n), true).await.unwrap();
            upload(&names, &key(n), "bob", vec![bundle(n, 1, &key(n))], None)
                .await
                .unwrap();
        }
        assert_eq!(issued(2).await.unwrap(), Some(address(2)));
        for n in 3..3 + KEYS_KEPT as u8 {
            bind(&names, "42", "alice", &key(n), true).await.unwrap();
            upload(&names, &key(n), "alice", vec![bundle(n, 1, &key(n))], None)
                .await
                .unwrap();
        }
        for gone in [1, 2] {
            assert_eq!(issued(gone).await.unwrap(), None);
        }
        assert_eq!(issued(3).await.unwrap(), Some(address(3)));
        assert_eq!(issued(20).await.unwrap(), Some(address(20)));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A handle another X account signs in with: the wallet bound to the
    /// account that held it before still reads its own upload hint.
    #[tokio::test]
    async fn a_hint_outlives_its_handle_going_to_another_account() {
        let dir = temp("hint-handle-moved");
        let names = names(&dir, NamesSection::default()).await;
        let carol = IDSeed([1; 32]).name_key("1");
        let dave = IDSeed([2; 32]).name_key("2");
        bind(&names, "9", "carol", &carol, false).await.unwrap();
        upload(&names, &carol, "carol", vec![bundle(1, 1, &carol)], None)
            .await
            .unwrap();
        // Another account takes the handle, with another wallet.
        bind(&names, "77", "carol", &dave, false).await.unwrap();
        let signed = Signed::new(&carol, &network().id(), "issued", "-", names.now(), &[]);
        let hint = names
            .issued(&signed)
            .await
            .unwrap()
            .issued
            .map(|i| i.address);
        let address = hex::encode(
            PaymentRequest::decode(names::bundle_request(&bundle(1, 1, &carol)))
                .unwrap()
                .opening
                .address()
                .to_bytes(),
        );
        assert_eq!(hint, Some(address));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// One wallet's key bound to two accounts: an address it uploaded under
    /// one handle, pairwise or as the last resort, is refused under the
    /// other, so no two lookups are given it as pairwise.
    #[tokio::test]
    async fn an_address_held_under_one_handle_is_refused_under_another() {
        let dir = temp("held-across-handles");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &key, false).await.unwrap();
        bind(&names, "43", "bob", &key, false).await.unwrap();
        upload(
            &names,
            &key,
            "alice",
            vec![bundle(1, 1, &key)],
            Some(bundle(1, 9, &key)),
        )
        .await
        .unwrap();
        let used = Refused(StatusCode::CONFLICT, "used");
        for (bundles, last_resort) in [
            (vec![bundle(1, 1, &key)], None),
            (vec![bundle(1, 9, &key)], None),
            (Vec::new(), Some(bundle(1, 1, &key))),
            (Vec::new(), Some(bundle(1, 9, &key))),
        ] {
            assert_eq!(
                upload(&names, &key, "bob", bundles, last_resort)
                    .await
                    .unwrap_err(),
                used
            );
        }
        assert!(names.lookup("bob").await.is_err());
        assert!(!names.lookup("alice").await.unwrap().last_resort);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Signed as no handle (`-`), a key is listed the payouts it claimed
    /// under every handle, each naming its handle, and nothing else; it
    /// acknowledges them the same way, and no other key's.
    #[tokio::test]
    async fn a_key_lists_and_acknowledges_its_payouts_under_every_handle() {
        let dir = temp("by-key");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        let other = IDSeed([2; 32]).name_key("2");
        let now = names.now();
        {
            let mut book = names.book.lock().await;
            let mut next = book.clone();
            for (secret, handle, held) in [
                (5, "alice", claimed_by(&key, now)),
                (6, "bob", claimed_by(&key, now)),
                (7, "alice", Custody::Held),
                (8, "bob", claimed_by(&other, now)),
            ] {
                next.escrows
                    .insert(escrow_address(secret), held_as(handle, secret, now, held));
            }
            names.commit(&mut book, next).await.unwrap();
        }
        let listing = Signed::new(
            &key,
            &network().id(),
            "tips",
            names::REGISTER_HANDLE,
            now,
            &["-"],
        );
        let tips = names.tips(&listing, None).await.unwrap();
        let mut shown: Vec<(String, Option<String>, bool)> = tips
            .tips
            .iter()
            .map(|t| (t.escrow.clone(), t.handle.clone(), t.payout.is_some()))
            .collect();
        shown.sort();
        let mut expected = vec![
            (escrow_address(5), Some("alice".to_owned()), true),
            (escrow_address(6), Some("bob".to_owned()), true),
        ];
        expected.sort();
        assert_eq!(shown, expected);
        assert_eq!(tips.next, None);
        // A listing by handle does not name it.
        let by_handle = Signed::new(&key, &network().id(), "tips", "alice", now, &["-"]);
        assert!(
            names
                .tips(&by_handle, None)
                .await
                .unwrap()
                .tips
                .iter()
                .all(|t| t.handle.is_none())
        );
        let all: Vec<String> = [5, 6, 7, 8].map(escrow_address).to_vec();
        let arguments: Vec<&str> = all.iter().map(String::as_str).collect();
        let received = Signed::new(
            &key,
            &network().id(),
            "received",
            names::REGISTER_HANDLE,
            now,
            &arguments,
        );
        assert_eq!(names.received(&received, &all).await.unwrap().dropped, 2);
        let book = names.book.lock().await;
        assert!(book.escrows.contains_key(&escrow_address(7)));
        assert!(book.escrows.contains_key(&escrow_address(8)));
        assert_eq!(book.escrows.len(), 2);
        drop(book);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn held_as(handle: &str, secret: u8, now: u64, held: Custody) -> EscrowRecord {
        super::tests::held(handle, secret, now, held, 10)
    }

    /// Open the service in `dir/names` beside a faucet in `dir/faucet`.
    /// Where the service under `dir` keeps the test network's registry.
    fn registry(dir: &std::path::Path) -> PathBuf {
        registry_dir(&dir.join("names"), &network().id())
    }

    async fn open_in(dir: &std::path::Path) -> anyhow::Result<Names> {
        open_on(dir, network()).await
    }

    async fn open_on(dir: &std::path::Path, network: Network) -> anyhow::Result<Names> {
        let prover = NetworkProver::new(&network.consensus, None).unwrap();
        Names::open(
            network,
            ReqwestTransport::shared(),
            prover,
            &NamesSection {
                data_dir: Some(dir.join("names")),
                ..Default::default()
            },
            &[("the faucet's data_dir", &dir.join("faucet"))],
            &Url::parse("https://app.test/").unwrap(),
            "http://127.0.0.1:9",
        )
        .await
    }

    /// A service that has handed out an address and holds an escrow
    /// keyfile, closed.
    async fn used_dir(name: &str) -> PathBuf {
        let dir = temp(name);
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &key, false).await.unwrap();
        upload(&names, &key, "alice", vec![bundle(1, 1, &key)], None)
            .await
            .unwrap();
        names.lookup("alice").await.unwrap();
        let gift = Gift::from_secret(&network(), &hex::encode([5u8; 16])).unwrap();
        drop(
            names
                .account_for(&escrow_address(5), &gift.secret)
                .await
                .unwrap(),
        );
        drop(names);
        dir
    }

    /// Every signed call is verified for the service's own network: one
    /// naming another is refused as such (`409 network`) before anything
    /// is read of it, so no code is spent and nothing is bound, and one
    /// signed for another but naming this one does not verify (`401
    /// signature`). The unsigned calls that hand out a bundle or take an
    /// escrow name their caller's network too ([`Names::on_network`]).
    #[tokio::test]
    async fn a_call_of_another_network_is_refused() {
        let dir = temp("call-network");
        let names = names(&dir, NamesSection::default()).await;
        let other = Network {
            unbound_for_testing: false,
            marker: "5c05".into(),
            ..network()
        }
        .id();
        let key = IDSeed([1; 32]).name_key("42");
        let SignedIn { code, .. } = names.signed_in("42", "alice", "").await.unwrap();
        let arguments = [code.as_str(), "false", "42"];
        let elsewhere = Signed::new(&key, &other, "register", "-", names.now(), &arguments);
        assert_eq!(
            names.register(&elsewhere, &code, false, "42").await.err(),
            Some(Refused(StatusCode::CONFLICT, "network"))
        );
        let relabelled = Signed {
            network: network().id().to_string(),
            ..elsewhere
        };
        assert_eq!(
            names.register(&relabelled, &code, false, "42").await.err(),
            Some(Refused(StatusCode::UNAUTHORIZED, "signature"))
        );
        // The code is still the account's, for a call of this network.
        register(&names, &code, &key, false).await.unwrap();
        let now = names.now();
        for (purpose, handle) in [("account", "alice"), ("issued", "-")] {
            let signed = Signed::new(&key, &other, purpose, handle, now, &[]);
            let refused = if purpose == "account" {
                names.account(&signed).await.err()
            } else {
                names.issued(&signed).await.err()
            };
            assert_eq!(refused, Some(Refused(StatusCode::CONFLICT, "network")));
        }
        let tips = Signed::new(&key, &other, "tips", "alice", now, &["-"]);
        assert_eq!(
            names.tips(&tips, None).await.err(),
            Some(Refused(StatusCode::CONFLICT, "network"))
        );
        assert!(names.on_network(&network().id().to_string()).is_ok());
        for named in [other.to_string(), String::new()] {
            assert_eq!(
                names.on_network(&named),
                Err(Refused(StatusCode::CONFLICT, "network"))
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Every file under `dir` with what it holds, by path.
    fn files(dir: &std::path::Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut todo = vec![dir.to_path_buf()];
        while let Some(at) = todo.pop() {
            for entry in std::fs::read_dir(&at).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    todo.push(path);
                } else {
                    files.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
        }
        files
    }

    /// Each network keeps a registry of its own under the data directory,
    /// named by its id. Opened under another network (one started over
    /// beside the same data directory: a new marker, say), the service
    /// starts that network's registry afresh and leaves the earlier one as
    /// it was, which opens again under its own network, however often each
    /// is reopened. A registry of another network found where this
    /// network's is kept (put there by hand), or one naming none, is
    /// refused at start, saying to move it aside, and nothing in it is
    /// changed. The unbound identity of tests is one network like any
    /// other, no wildcard between two real ones.
    #[tokio::test]
    async fn each_network_keeps_a_registry_of_its_own() {
        let real = |marker: &str| Network {
            unbound_for_testing: false,
            marker: marker.into(),
            ..network()
        };
        let at = |dir: &std::path::Path, network: &Network| {
            registry_dir(&dir.join("names"), &network.id())
        };
        let dir = used_dir("other-network").await;
        let before = files(&registry(&dir));
        for other in [real("5c05"), real("5c06"), real("5c05")] {
            let names = open_on(&dir, other.clone()).await.unwrap();
            assert_eq!(names.status().network, other.id().to_string());
            assert!(names.key("alice").await.is_err(), "a registry of its own");
            drop(names);
            assert!(at(&dir, &other).join("names.json").is_file());
            assert_eq!(files(&registry(&dir)), before, "the earlier one untouched");
        }
        let names = open_in(&dir).await.unwrap();
        assert_eq!(names.status().network, network().id().to_string());
        assert_eq!(names.key("alice").await.unwrap().user_id, "42");
        drop(names);

        // This network's registry put where another's is kept: refused
        // there, nothing changed.
        let moved = at(&dir, &real("5c07"));
        std::fs::rename(registry(&dir), &moved).unwrap();
        let before = files(&moved);
        let id = real("5c07").id();
        let error = format!("{:#}", open_on(&dir, real("5c07")).await.err().unwrap());
        assert!(
            error.contains(&format!("written for network {}", network().id())),
            "{error}"
        );
        assert!(error.contains(&format!("serves network {id}")), "{error}");
        assert!(error.contains("aside to start afresh"), "{error}");
        assert_eq!(files(&moved), before, "nothing changed");
        let _ = std::fs::remove_dir_all(&dir);

        // One that names no network is refused under every network.
        let dir = temp("real-network");
        drop(open_on(&dir, real("5c05")).await.unwrap());
        let path = at(&dir, &real("5c05")).join("names.json");
        let mut book: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        book.as_object_mut().unwrap().remove("network");
        std::fs::write(&path, serde_json::to_vec(&book).unwrap()).unwrap();
        let before = files(&dir.join("names"));
        let error = format!("{:#}", open_on(&dir, real("5c05")).await.err().unwrap());
        assert!(error.contains("names no network"), "{error}");
        assert_eq!(files(&dir.join("names")), before);
        let _ = std::fs::remove_dir_all(&dir);

        // A registry at the top of the data directory, where none is read,
        // is left as it is.
        let dir = temp("top-registry");
        std::fs::create_dir_all(dir.join("names")).unwrap();
        let top = dir.join("names").join("names.json");
        std::fs::write(&top, b"kept").unwrap();
        drop(open_in(&dir).await.unwrap());
        assert_eq!(std::fs::read(&top).unwrap(), b"kept");
        assert!(registry(&dir).join("names.json").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The data directory is either new, with nothing in it, or whole: a
    /// registry without the escrows and handed-out addresses kept beside
    /// it, or those without the registry, is refused, saying what to do,
    /// and nothing is changed or removed.
    #[tokio::test]
    async fn a_data_dir_that_is_not_whole_is_refused() {
        // The registry gone, its escrow keyfiles and used.bin left.
        let dir = used_dir("no-book").await;
        std::fs::remove_file(registry(&dir).join("names.json")).unwrap();
        let error = open_in(&dir).await.err().unwrap().to_string();
        assert!(error.contains("no names.json"), "{error}");
        assert!(error.contains("move the whole directory aside"), "{error}");
        assert!(
            registry(&dir)
                .join(format!("escrow/{}.bin", escrow_address(5)))
                .exists()
        );
        // Only the escrow keyfiles left.
        std::fs::remove_file(registry(&dir).join("used.bin")).unwrap();
        assert!(open_in(&dir).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
        // Only used.bin left.
        let dir = used_dir("no-book-used").await;
        std::fs::remove_file(registry(&dir).join("names.json")).unwrap();
        std::fs::remove_dir_all(registry(&dir).join("escrow")).unwrap();
        assert!(open_in(&dir).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
        // used.bin gone: an address handed out could be taken again.
        let dir = used_dir("no-used").await;
        std::fs::remove_file(registry(&dir).join("used.bin")).unwrap();
        let error = open_in(&dir).await.err().unwrap().to_string();
        assert!(error.contains("used.bin"), "{error}");
        assert!(!registry(&dir).join("used.bin").exists());
        let _ = std::fs::remove_dir_all(&dir);
        // The escrow directory gone.
        let dir = used_dir("no-escrow").await;
        std::fs::remove_dir_all(registry(&dir).join("escrow")).unwrap();
        assert!(open_in(&dir).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A new data directory is written whole when the service first opens
    /// it, the registry last: a start cut short before it leaves nothing
    /// recorded, and is new again; a registry with nothing in it is not.
    #[tokio::test]
    async fn a_new_data_dir_is_written_whole_registry_last() {
        let dir = temp("new-dir");
        drop(open_in(&dir).await.unwrap());
        assert!(registry(&dir).join("names.json").exists());
        assert!(registry(&dir).join("used.bin").exists());
        assert!(registry(&dir).join("escrow").is_dir());
        // Empty, it is still the registry: used.bin must stay beside it.
        drop(open_in(&dir).await.unwrap());
        std::fs::remove_file(registry(&dir).join("used.bin")).unwrap();
        assert!(open_in(&dir).await.is_err());
        // A first start cut short before the registry was written.
        std::fs::remove_file(registry(&dir).join("names.json")).unwrap();
        std::fs::write(registry(&dir).join("used.bin"), &USED_MAGIC[..3]).unwrap();
        drop(open_in(&dir).await.unwrap());
        assert!(registry(&dir).join("names.json").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Where the data directory really is decides: a path through `..`
    /// or a symbolic link into another component's directory is refused,
    /// for every directory named, not only the faucet's.
    #[tokio::test]
    async fn the_data_dir_is_checked_where_it_resolves() {
        let dir = temp("resolved");
        std::fs::create_dir_all(dir.join("faucet/wallet")).unwrap();
        std::fs::create_dir_all(dir.join("courier")).unwrap();
        std::os::unix::fs::symlink(dir.join("faucet"), dir.join("link")).unwrap();
        let open = |data_dir: PathBuf| {
            let dir = dir.clone();
            async move {
                Names::open(
                    network(),
                    ReqwestTransport::shared(),
                    NetworkProver::new(&network().consensus, None).unwrap(),
                    &NamesSection {
                        data_dir: Some(data_dir),
                        ..Default::default()
                    },
                    &[
                        ("the faucet's data_dir", &dir.join("faucet")),
                        ("[courier] data_dir", &dir.join("courier")),
                    ],
                    &Url::parse("https://app.test/").unwrap(),
                    "http://127.0.0.1:9",
                )
                .await
            }
        };
        for inside in [
            dir.join("other/../faucet/wallet/names"),
            dir.join("link/wallet/names"),
            dir.join("courier/names"),
            dir.join("names/../courier"),
            dir.clone(),
        ] {
            let error = open(inside.clone()).await.err();
            assert!(error.is_some(), "{} was taken", inside.display());
            assert!(!dir.join("faucet/wallet/names").exists());
        }
        assert!(open(dir.join("other/../names")).await.is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `used.bin` older than the registry (fewer records than the registry
    /// was written after, or other ones) is refused, saying what to do,
    /// and nothing is changed: an address it no longer names could be
    /// uploaded and handed out again.
    #[tokio::test]
    async fn a_used_log_older_than_the_registry_is_refused() {
        let dir = temp("older-used");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &key, false).await.unwrap();
        upload(&names, &key, "alice", vec![bundle(1, 1, &key)], None)
            .await
            .unwrap();
        let older = std::fs::read(registry(&dir).join("used.bin")).unwrap();
        names.lookup("alice").await.unwrap();
        drop(names);
        std::fs::write(registry(&dir).join("used.bin"), &older).unwrap();
        let error = open_in(&dir).await.err().unwrap().to_string();
        assert!(error.contains("used.bin"), "{error}");
        assert!(error.contains("from one backup"), "{error}");
        assert_eq!(
            std::fs::read(registry(&dir).join("used.bin")).unwrap(),
            older
        );
        // Another log of the same length is refused too.
        let mut other = older.clone();
        other.extend_from_slice(&[7; 32]);
        std::fs::write(registry(&dir).join("used.bin"), &other).unwrap();
        assert!(open_in(&dir).await.is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A registry older than `used.bin` (a stop after an address was
    /// recorded and before the registry that hands it out was written, or
    /// the registry restored alone) starts: `used.bin` names more than the
    /// registry, never less. No address it names is handed out again,
    /// even one the registry still holds as a bundle.
    #[tokio::test]
    async fn a_registry_behind_the_used_log_never_hands_an_address_out_twice() {
        let dir = temp("registry-behind");
        let names = names(&dir, NamesSection::default()).await;
        let key = IDSeed([1; 32]).name_key("1");
        bind(&names, "42", "alice", &key, false).await.unwrap();
        upload(
            &names,
            &key,
            "alice",
            vec![bundle(1, 1, &key), bundle(1, 2, &key)],
            None,
        )
        .await
        .unwrap();
        let older = std::fs::read(registry(&dir).join("names.json")).unwrap();
        let first = names.lookup("alice").await.unwrap().request;
        drop(names);
        std::fs::write(registry(&dir).join("names.json"), &older).unwrap();
        let names = open_in(&dir).await.unwrap();
        let second = names.lookup("alice").await.unwrap().request;
        assert_ne!(second, first);
        assert_eq!(
            names.lookup("alice").await.err(),
            Some(Refused(StatusCode::SERVICE_UNAVAILABLE, "exhausted"))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// What start-up cannot inspect is never taken for absent: an escrow
    /// directory it cannot list, beside no registry, is refused, and no
    /// registry is written.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_data_dir_start_up_cannot_read_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("unreadable");
        let escrow = registry(&dir).join("escrow");
        std::fs::create_dir_all(&escrow).unwrap();
        std::fs::write(escrow.join(format!("{}.bin", escrow_address(5))), b"kept").unwrap();
        std::fs::set_permissions(&escrow, std::fs::Permissions::from_mode(0o000)).unwrap();
        let opened = open_in(&dir).await;
        std::fs::set_permissions(&escrow, std::fs::Permissions::from_mode(0o755)).unwrap();
        let error = opened.err().expect("refused").to_string();
        assert!(error.contains("escrow"), "{error}");
        assert!(!registry(&dir).join("names.json").exists());
        // A data directory whose path cannot be resolved is refused too.
        let parent = dir.join("locked");
        std::fs::create_dir_all(parent.join("names")).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o000)).unwrap();
        let resolved = Names::prepare(
            &NamesSection {
                data_dir: Some(parent.join("names")),
                ..Default::default()
            },
            &[("the faucet's data_dir", &dir.join("faucet"))],
            &Url::parse("https://app.test/").unwrap(),
            "http://127.0.0.1:9",
        );
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(resolved.is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The poll removes an escrow keyfile no record names only when it
    /// holds no sweep: one it cannot read is kept, never taken for one.
    #[tokio::test]
    async fn the_poll_keeps_a_keyfile_it_cannot_show_unswept() {
        let dir = temp("orphans");
        let names = names(&dir, NamesSection::default()).await;
        let gift = Gift::from_secret(&network(), &hex::encode([5u8; 16])).unwrap();
        drop(
            names
                .account_for(&escrow_address(5), &gift.secret)
                .await
                .unwrap(),
        );
        std::fs::write(names.keyfile(&escrow_address(6)), b"unreadable").unwrap();
        names.poll().await;
        assert!(!names.keyfile(&escrow_address(5)).exists());
        assert!(names.keyfile(&escrow_address(6)).exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An append cut short leaves part of an address at the end of
    /// `used.bin`; the next append starts on a whole record all the same, so
    /// every address recorded whole is read back on reopening.
    #[test]
    fn an_append_after_a_torn_one_starts_on_a_whole_record() {
        use std::io::Write;
        let dir = temp("used-torn");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("used.bin");
        let address = |n: u8| hex::encode([n; 32]);
        let mut used = Used::open(&path, true, &UsedLog::default()).unwrap();
        used.add(&[address(1)]).unwrap();
        // A short write of a second address.
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&[2; 10])
            .unwrap();
        used.add(&[address(3)]).unwrap();
        let log = used.log();
        drop(used);
        let used = Used::open(&path, false, &log).unwrap();
        assert!(used.contains(&address(1)));
        assert!(used.contains(&address(3)));
        assert_eq!(used.set.len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }
}
