//! The wallet a service runs as its own (`glass faucet`, `glass lightning`):
//! a keyfile in `<data_dir>/wallet/`, beside whatever the service keeps
//! with it there, opened under a lock on `<data_dir>/<service>.lock`.
//!
//! A running service sets aside a keyfile it cannot open as this network's
//! current-format wallet and makes another ([`open`]). Where the wallet's
//! address is configuration elsewhere, as the faucet's is the network's
//! genesis deposit recipient, [`open_keeping`] makes one only where there is
//! no keyfile and otherwise refuses, changing nothing on disk.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use std::io::Write;

use anyhow::Context;
use glass_wallet::storage::FileStorage;
use glass_wallet::transport::ReqwestTransport;
use glass_wallet::{Network, Wallet, WalletService};

/// A service's wallet, opened or made by [`open`].
pub struct OwnWallet {
    pub wallet: WalletService,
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
pub async fn open(network: Network, data_dir: &Path, service: &str) -> anyhow::Result<OwnWallet> {
    open_with(network, data_dir, service, Unreadable::SetAside).await
}

/// [`open`], except that a keyfile it would set aside (an older format, or
/// another network's) is kept where it is and refused, with `kept` saying
/// why it must be kept, and nothing on disk changes: a wallet is made only
/// where there is no keyfile. For a wallet whose address is configured
/// elsewhere, so that a new one in its place would silently change what that
/// configuration names (the faucet's, which the genesis deposit pays). The
/// same lock is taken, so it fails while the service runs.
pub async fn open_keeping(
    network: Network,
    data_dir: &Path,
    service: &str,
    kept: &'static str,
) -> anyhow::Result<OwnWallet> {
    open_with(network, data_dir, service, Unreadable::Keep(kept)).await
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
    data_dir: &Path,
    service: &str,
) -> anyhow::Result<OwnWallet> {
    open_with(network, data_dir, service, Unreadable::SetAsideRecorded).await
}

/// What [`open_with`] does with a keyfile it cannot open as this network's
/// current-format wallet: one of an older format or of another network.
#[derive(Clone, Copy)]
enum Unreadable {
    /// Set `wallet/` aside and make a wallet afresh ([`open`]).
    SetAside,
    /// The same, recording the setting aside ([`open_recording_set_aside`]).
    SetAsideRecorded,
    /// Refuse, saying why the wallet is kept, and change nothing
    /// ([`open_keeping`]).
    Keep(&'static str),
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
    // Sets `dir` aside, or refuses to with `kept`.
    let set_aside_or_keep = |why: &str| match unreadable {
        Unreadable::Keep(kept) => Err(anyhow::anyhow!(
            "the {service}'s wallet in {} {why}; {kept}",
            dir.display()
        )),
        Unreadable::SetAside | Unreadable::SetAsideRecorded => {
            set_aside_wallet(&dir, service, why, record)
        }
    };
    let mut set_aside = None;
    let opened = if !keyfile.exists() {
        None
    } else if Wallet::keyfile_is_older(&std::fs::read(&keyfile)?) {
        set_aside = Some(set_aside_or_keep("was saved by an older version")?);
        None
    } else {
        match WalletService::open(
            network.clone(),
            ReqwestTransport::shared(),
            Box::new(FileStorage::open(&keyfile)?),
        )
        .await
        {
            Ok(wallet) => Some(wallet),
            // A network started anew (a consensus change) cannot resume a
            // wallet made on the one before: set aside like an older one.
            Err(glass_wallet::service::Error::OtherNetwork { .. }) => {
                set_aside = Some(set_aside_or_keep("was made on another network")?);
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
            WalletService::create(
                network,
                ReqwestTransport::shared(),
                Box::new(FileStorage::open(&keyfile)?),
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

#[cfg(test)]
mod tests {
    use super::*;
    use glass_core::claim::sigil::PublisherKey;
    use glass_core::parameters::{Consensus, MAX_ANCHOR_AGE};
    use glass_wallet::request::Chain;

    /// A bound network with no service to reach, under `marker`.
    fn network(marker: &str) -> Network {
        let key = PublisherKey::new(secp256k1::SecretKey::from_slice(&[9u8; 32]).unwrap());
        Network {
            publisher: "http://127.0.0.1:1".into(),
            vrpc: None,
            archive: None,
            backup: None,
            courier: None,
            chain: Chain::Local,
            validator: None,
            publisher_key: Some(key.public().0),
            validator_url: None,
            consensus: Consensus::new(MAX_ANCHOR_AGE, MAX_ANCHOR_AGE),
            marker: marker.into(),
            unbound_for_testing: false,
            explorer: None,
            withdraw: None,
            names: None,
        }
    }

    /// The names in `dir`, sorted.
    fn entries(dir: &Path) -> Vec<std::ffi::OsString> {
        let mut names: Vec<_> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    /// [`open`] sets aside an older keyfile and another network's and makes
    /// a wallet afresh; [`open_keeping`] refuses both, changing nothing.
    #[tokio::test]
    async fn only_open_sets_an_unreadable_wallet_aside() {
        let dir = std::env::temp_dir().join(format!("glass-own-wallet-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let keyfile = dir.join("wallet").join("wallet.bin");
        let made = open_keeping(network(""), &dir, "test", "kept")
            .await
            .unwrap()
            .wallet
            .address();
        let saved = std::fs::read(&keyfile).unwrap();
        let mut older = saved.clone();
        older[0] = 41; // Last incompatible format for a wallet without Lightning history.
        for (unreadable, marker, why) in [
            (&saved, "5c06", "was made on another network"),
            (&older, "", "was saved by an older version"),
        ] {
            std::fs::write(&keyfile, unreadable).unwrap();
            let before = entries(&dir);
            let refused = open_keeping(network(marker), &dir, "test", "kept").await;
            let message = format!("{:#}", refused.err().expect("refused"));
            assert!(
                message.contains(why) && message.ends_with("; kept"),
                "{message}"
            );
            assert_eq!(&std::fs::read(&keyfile).unwrap(), unreadable);
            assert_eq!(entries(&dir), before);

            let opened = open(network(marker), &dir, "test").await.unwrap();
            let aside = opened.set_aside.clone().expect("set aside");
            assert_eq!(
                &std::fs::read(aside.join("wallet.bin")).unwrap(),
                unreadable
            );
            assert_ne!(opened.wallet.address(), made);
            drop(opened);
            std::fs::remove_dir_all(&aside).unwrap();
            std::fs::write(&keyfile, &saved).unwrap();
        }
        // Readable again, it is opened, not made: the same address.
        let opened = open_keeping(network(""), &dir, "test", "kept")
            .await
            .unwrap();
        assert_eq!(opened.wallet.address(), made);
        assert!(opened.set_aside.is_none());
        drop(opened);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
