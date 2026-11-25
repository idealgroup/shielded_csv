//! The wallet a service runs as its own (`glass faucet`, `glass lightning`):
//! a keyfile in `<data_dir>/wallet/`, beside whatever the service keeps
//! with it there, opened under a lock on `<data_dir>/<service>.lock`.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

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
    let dir = data_dir.join("wallet");
    let keyfile = dir.join("wallet.bin");
    let dir_lock = lock_data_dir(data_dir, service)?;
    let opened = if !keyfile.exists() {
        None
    } else if Wallet::keyfile_is_older(&std::fs::read(&keyfile)?) {
        set_aside_wallet(&dir, service, "was saved by an older version")?;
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
                set_aside_wallet(&dir, service, "was made on another network")?;
                None
            }
            Err(e) => return Err(e.into()),
        }
    };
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
    })
}

fn set_aside_wallet(dir: &Path, service: &str, why: &str) -> anyhow::Result<()> {
    let aside = set_aside(dir)?;
    println!(
        "the {service}'s wallet {why}; moved {} to {} and starting afresh",
        dir.display(),
        aside.display()
    );
    Ok(())
}

/// Rename `dir` to `wallet.bak-<unix seconds>` beside it.
fn set_aside(dir: &Path) -> anyhow::Result<PathBuf> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let aside = dir.with_file_name(format!("wallet.bak-{secs}"));
    std::fs::rename(dir, &aside).with_context(|| format!("setting aside {}", dir.display()))?;
    Ok(aside)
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
