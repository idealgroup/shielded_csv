//! The wallet a service runs as its own (`glass faucet`, `glass lightning`):
//! a keyfile in `<data_dir>/wallet/`, beside whatever the service keeps
//! with it there, opened under a lock on `<data_dir>/<service>.lock`.
//!
//! A service may set aside a keyfile it cannot open and make another
//! ([`open`]). The genesis deposit commits to the faucet's address, so
//! [`open_faucet`] instead keeps that wallet in place and reads the current
//! format only.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use std::io::Write;

use anyhow::Context;
use glass_core::resource::id::Address;
use glass_morps::network::NetworkProver;
use glass_wallet::storage::FileStorage;
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{Network, Wallet, WalletError, WalletService, service::Error};

/// A service's wallet, opened or made by [`open`].
pub struct OwnWallet {
    pub wallet: WalletService<NetworkProver>,
    /// `<data_dir>/wallet/`, where the keyfile is and the service keeps its
    /// records of what the wallet paid.
    pub dir: PathBuf,
    /// The lock on `data_dir`. Held until dropped, so that two starts
    /// cannot both find an older keyfile and one rename the other's fresh
    /// directory away: a service holds it while it reads or makes the
    /// records beside the keyfile. It sits in `data_dir`, beside `wallet/`,
    /// which may be renamed under it; the running wallet is guarded by its
    /// own keyfile lock as usual.
    pub dir_lock: std::fs::File,
    /// Where an earlier `wallet/` was set aside to, if [`open`] set one
    /// aside and made this wallet in its place: a service that keeps
    /// records of what an earlier wallet paid outside its own files (the
    /// payout service's, in LND) takes those as the earlier wallet's.
    pub set_aside: Option<PathBuf>,
    /// With [`open_recording_set_aside`] and `set_aside`: the record of the
    /// setting aside, which the service removes ([`set_aside_settled`]) once
    /// it has durably taken the earlier wallet's records as settled.
    pub set_aside_record: Option<PathBuf>,
}

/// Open `<data_dir>/wallet/wallet.bin`, or make a wallet there.
///
/// A keyfile format bump (a protocol change) leaves a service's wallet
/// unreadable, like every other wallet's. A service wallet holds demo coins
/// only, so rather than stay down until an operator moves it aside,
/// `wallet/` is set aside, with the service's records in it, and a wallet
/// made afresh, as the node does with a data directory it cannot resume.
/// A keyfile of another network, as after a consensus change starts the
/// network anew, is set aside the same way.
/// Only the leading format tells an older keyfile from a corrupt one:
/// corruption that leaves it intact stops the service, corruption of that
/// one integer cannot be told apart, and either way nothing is deleted.
pub async fn open(
    network: Network,
    prover: NetworkProver,
    data_dir: &Path,
    service: &str,
) -> anyhow::Result<OwnWallet> {
    open_with(network, prover, data_dir, service, Unreadable::SetAside).await
}

/// Open the wallet which the genesis deposit pays, retaining its keyfile
/// if it cannot be opened. The address command passes no recipient so that
/// it can create a wallet before a new network has a configured deposit.
pub async fn open_faucet(
    network: Network,
    prover: NetworkProver,
    data_dir: &Path,
    recipient: Option<Address>,
) -> anyhow::Result<OwnWallet> {
    let dir = data_dir.join("wallet");
    let keyfile = dir.join("wallet.bin");
    let dir_lock = lock_data_dir(data_dir, "faucet")?;
    let wallet = match std::fs::symlink_metadata(&keyfile) {
        Ok(_) => {
            let opened = WalletService::open_with_prover(
                network,
                ReqwestTransport::shared(),
                Box::new(FileStorage::open(&keyfile)?),
                prover,
            )
            .await;
            let why = match &opened {
                Err(Error::OtherNetwork { .. }) => Some("was made on another network"),
                Err(Error::Wallet(WalletError::BadKeyfile))
                    if Wallet::keyfile_is_older(&std::fs::read(&keyfile)?) =>
                {
                    Some("was saved by an older version or is damaged")
                }
                _ => None,
            };
            if let Some(why) = why {
                anyhow::bail!(
                    "the faucet's wallet in {} {why}; it is the wallet this network's genesis \
                     deposit pays (`[genesis_deposit] recipient`) and has been kept in place",
                    dir.display()
                );
            }
            let wallet = opened?;
            if let Some(recipient) = recipient {
                anyhow::ensure!(
                    wallet.wallet().index_of_address(recipient).is_some(),
                    "[genesis_deposit] recipient is not this faucet's address: `glass faucet \
                     address` prints it"
                );
            }
            wallet
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && recipient.is_none() => {
            WalletService::create_with_prover(
                network,
                ReqwestTransport::shared(),
                Box::new(FileStorage::open(&keyfile)?),
                prover,
            )
            .await?
            .0
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("finding the faucet's wallet at {}", keyfile.display()));
        }
    };
    Ok(OwnWallet {
        wallet,
        dir,
        dir_lock,
        set_aside: None,
        set_aside_record: None,
    })
}

/// [`open`], for a service that takes what an earlier wallet paid outside its
/// own files as that wallet's once it is set aside: the setting aside is
/// recorded in `<data_dir>/<service>.set-aside`, written durably before the
/// rename, naming where the wallet goes. The record outlasts the start that
/// set the wallet aside, until the service removes it
/// ([`set_aside_settled`]): a start stopped after the rename, before the
/// service took the earlier wallet's records as settled, leaves it, and the
/// next start reports the wallet set aside all the same
/// ([`OwnWallet::set_aside`]). A record naming a directory that is not there
/// (a start stopped before the rename, whose wallet is then in place and set
/// aside again, or not at all) is no setting aside, and is removed.
pub async fn open_recording_set_aside(
    network: Network,
    prover: NetworkProver,
    data_dir: &Path,
    service: &str,
) -> anyhow::Result<OwnWallet> {
    open_with(
        network,
        prover,
        data_dir,
        service,
        Unreadable::SetAsideRecorded,
    )
    .await
}

/// What [`open_with`] does with a keyfile it cannot open as this network's
/// current-format wallet: one of an older format or of another network.
#[derive(Clone, Copy)]
enum Unreadable {
    /// Set `wallet/` aside and make a wallet afresh ([`open`]).
    SetAside,
    /// The same, recording the setting aside ([`open_recording_set_aside`]).
    SetAsideRecorded,
}

/// Remove the record [`open_recording_set_aside`] keeps of a setting aside,
/// once the service has durably settled it. Gone already is fine.
pub fn set_aside_settled(record: &Path) -> anyhow::Result<()> {
    match std::fs::remove_file(record) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("removing {}", record.display())),
    }
    if let Some(parent) = record.parent() {
        sync_dir(parent)?;
    }
    Ok(())
}

async fn open_with(
    network: Network,
    prover: NetworkProver,
    data_dir: &Path,
    service: &str,
    unreadable: Unreadable,
) -> anyhow::Result<OwnWallet> {
    let dir = data_dir.join("wallet");
    let keyfile = dir.join("wallet.bin");
    let dir_lock = lock_data_dir(data_dir, service)?;
    let record = matches!(unreadable, Unreadable::SetAsideRecorded)
        .then(|| data_dir.join(format!("{service}.set-aside")));
    let record = record.as_deref();
    let set_aside_wallet = |why: &str| {
        anyhow::ensure!(
            !(service == "lightning" && network.chain == glass_wallet::request::Chain::Main),
            "mainnet Lightning wallet {why}, stop and reconcile the wallet and log"
        );
        set_aside_wallet(&dir, service, why, record)
    };
    let mut set_aside = None;
    let opened = if !keyfile.exists() {
        None
    } else if Wallet::keyfile_is_older(&std::fs::read(&keyfile)?) {
        set_aside = Some(set_aside_wallet("was saved by an older version")?);
        None
    } else {
        match WalletService::open_with_prover(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(FileStorage::open(&keyfile)?),
            prover.clone(),
        )
        .await
        {
            Ok(wallet) => Some(wallet),
            // A network started anew (a consensus change) cannot resume a
            // wallet made on the one before: set aside like an older one.
            Err(Error::OtherNetwork { .. }) => {
                set_aside = Some(set_aside_wallet("was made on another network")?);
                None
            }
            Err(e) => return Err(e.into()),
        }
    };
    // A setting aside recorded by an earlier start that stopped before the
    // service settled it: reported as this start's.
    if let Some(record) = record
        && set_aside.is_none()
    {
        set_aside = recorded_set_aside(data_dir, record)?;
    }
    let wallet = match opened {
        Some(wallet) => wallet,
        None => {
            WalletService::create_with_prover(
                network,
                ReqwestTransport::shared(),
                Box::new(FileStorage::open(&keyfile)?),
                prover,
            )
            .await?
            .0
        }
    };
    Ok(OwnWallet {
        wallet,
        dir,
        dir_lock,
        set_aside_record: set_aside.as_ref().and(record).map(Path::to_path_buf),
        set_aside,
    })
}

/// The directory `record` names, if it is there; a record naming none is
/// removed.
fn recorded_set_aside(data_dir: &Path, record: &Path) -> anyhow::Result<Option<PathBuf>> {
    let name = match std::fs::read_to_string(record) {
        Ok(name) => name,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", record.display())),
    };
    let name = name.trim();
    // Only a name `set_aside` gives, beside `wallet/`.
    let aside = (name.starts_with("wallet.bak-")
        && Path::new(name).file_name() == Some(std::ffi::OsStr::new(name)))
    .then(|| data_dir.join(name))
    .filter(|aside| aside.is_dir());
    match aside {
        Some(aside) => {
            println!(
                "a start stopped after setting the wallet aside in {}: taking it up again",
                aside.display()
            );
            Ok(Some(aside))
        }
        None => {
            set_aside_settled(record)?;
            Ok(None)
        }
    }
}

/// Set `dir` aside, saying why; returns where it went. With `record`, where
/// it goes is written there durably first ([`open_recording_set_aside`]).
fn set_aside_wallet(
    dir: &Path,
    service: &str,
    why: &str,
    record: Option<&Path>,
) -> anyhow::Result<PathBuf> {
    let aside = set_aside(dir, record)?;
    println!(
        "the {service}'s wallet {why}; moved {} to {} and starting afresh",
        dir.display(),
        aside.display()
    );
    Ok(aside)
}

/// Rename `dir` to `wallet.bak-<unix seconds>` beside it, first writing
/// that name to `record`, if given, and syncing it.
fn set_aside(dir: &Path, record: Option<&Path>) -> anyhow::Result<PathBuf> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = format!("wallet.bak-{secs}");
    let aside = dir.with_file_name(&name);
    let parent = dir.parent().context("a wallet directory has a parent")?;
    if let Some(record) = record {
        // Written whole beside it, then renamed over it: a record is never
        // read torn.
        let partial = record.with_extension("set-aside.partial");
        let mut file = std::fs::File::create(&partial)
            .with_context(|| format!("writing {}", partial.display()))?;
        file.write_all(name.as_bytes())
            .and_then(|()| file.sync_all())
            .with_context(|| format!("writing {}", partial.display()))?;
        std::fs::rename(&partial, record)
            .with_context(|| format!("writing {}", record.display()))?;
        sync_dir(parent)?;
    }
    std::fs::rename(dir, &aside).with_context(|| format!("setting aside {}", dir.display()))?;
    sync_dir(parent)?;
    Ok(aside)
}

/// Make the renames and removals in `dir` durable.
fn sync_dir(dir: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)
        .and_then(|dir| dir.sync_all())
        .with_context(|| format!("syncing {}", dir.display()))?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// An exclusive lock on `<data_dir>/<service>.lock`. Creates `data_dir` if
/// need be. Fails at once if another start of the service holds it.
fn lock_data_dir(data_dir: &Path, service: &str) -> anyhow::Result<std::fs::File> {
    std::fs::create_dir_all(data_dir)
        .with_context(|| format!("creating {}", data_dir.display()))?;
    let path = data_dir.join(format!("{service}.lock"));
    let mut options = std::fs::OpenOptions::new();
    options.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    lock.try_lock().map_err(|e| match e {
        std::fs::TryLockError::WouldBlock => anyhow::anyhow!(
            "another {service} is starting from {}: it holds {}",
            data_dir.display(),
            path.display()
        ),
        std::fs::TryLockError::Error(e) => e.into(),
    })?;
    Ok(lock)
}
