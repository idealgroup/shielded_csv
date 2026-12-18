//! Where the wallet keeps its keyfile: a [`Storage`] the platform supplies —
//! a file ([`FileStorage`]), the browser's storage, a keychain, or memory
//! ([`MemoryStorage`]) in tests.

use crate::transport::{BoxFuture, MaybeSendSync};

/// A keyfile could not be read or written.
pub type StorageError = Box<dyn std::error::Error + Send + Sync>;

/// One opaque keyfile: the whole wallet, as [`Wallet::to_keyfile`](crate::Wallet::to_keyfile)
/// serialises it.
pub trait Storage: MaybeSendSync {
    /// The stored keyfile, or `None` if nothing has been saved.
    fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>>;

    /// Replace the stored keyfile.
    fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>>;

    /// A short name for error messages, e.g. the file path.
    fn describe(&self) -> String;
}

/// In-memory storage.
#[derive(Debug, Default)]
pub struct MemoryStorage(std::sync::Mutex<Option<Vec<u8>>>);

impl MemoryStorage {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Storage for MemoryStorage {
    fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
        Box::pin(async move { Ok(self.0.lock().unwrap().clone()) })
    }

    fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>> {
        Box::pin(async move {
            *self.0.lock().unwrap() = Some(bytes.to_vec());
            Ok(())
        })
    }

    fn describe(&self) -> String {
        "memory".into()
    }
}

/// A keyfile on disk, written with owner-only permissions (0600) in a 0700
/// parent directory: the seed is sensitive.
///
/// A save writes a temporary file beside the keyfile, syncs it, and renames
/// it over the keyfile, so a crash leaves either the old keyfile or the new
/// one whole — never a truncated one that has lost the pending sigil. Opening
/// takes an exclusive lock on `<keyfile>.lock`, held until the storage is
/// dropped, so two processes cannot load, mutate and save the same keyfile
/// over each other.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug)]
pub struct FileStorage {
    path: std::path::PathBuf,
    _lock: std::fs::File,
}

#[cfg(not(target_arch = "wasm32"))]
impl FileStorage {
    /// Lock the keyfile at `path` for this process, creating its parent
    /// directory. Fails if another process holds the lock.
    pub fn open(path: impl Into<std::path::PathBuf>) -> std::io::Result<Self> {
        let path = path.into();
        // Every directory made here is created 0700: an existing one, such
        // as the home directory or /tmp, keeps the mode its owner chose.
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let mut dirs = std::fs::DirBuilder::new();
            dirs.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                dirs.mode(0o700);
            }
            dirs.create(parent)?;
        }
        let lock = owner_only()
            .read(true)
            .write(true)
            .truncate(false)
            .open(sibling(&path, "lock"))?;
        lock.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!("another process is using the keyfile {}", path.display()),
            ),
            std::fs::TryLockError::Error(e) => e,
        })?;
        Ok(Self { path, _lock: lock })
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    fn write(&self, contents: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        let tmp = sibling(&self.path, "tmp");
        let mut file = owner_only().write(true).truncate(true).open(&tmp)?;
        // `owner_only` sets the mode only when it creates the file; a leftover
        // temporary file keeps whatever mode it has, which the rename would
        // hand to the keyfile.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(contents)?;
        file.sync_all()?;
        std::fs::rename(&tmp, &self.path)?;
        // The rename is durable only once the directory entry is.
        #[cfg(unix)]
        {
            let parent = match self.path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => std::path::Path::new("."),
            };
            std::fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    }
}

/// `path` with `.<suffix>` appended to its file name.
#[cfg(not(target_arch = "wasm32"))]
fn sibling(path: &std::path::Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".");
    name.push(suffix);
    name.into()
}

/// Options that create a file readable by its owner only.
#[cfg(not(target_arch = "wasm32"))]
fn owner_only() -> std::fs::OpenOptions {
    let mut options = std::fs::OpenOptions::new();
    options.create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

#[cfg(not(target_arch = "wasm32"))]
impl Storage for FileStorage {
    fn load(&self) -> BoxFuture<'_, Result<Option<Vec<u8>>, StorageError>> {
        Box::pin(async move {
            match std::fs::read(&self.path) {
                Ok(bytes) => Ok(Some(bytes)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e.into()),
            }
        })
    }

    fn save<'a>(&'a self, bytes: &'a [u8]) -> BoxFuture<'a, Result<(), StorageError>> {
        Box::pin(async move { self.write(bytes).map_err(Into::into) })
    }

    fn describe(&self) -> String {
        self.path.display().to_string()
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    fn keyfile(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "shielded-csv-storage-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("wallet").join("keyfile")
    }

    #[tokio::test]
    async fn a_save_replaces_the_keyfile_whole() {
        let path = keyfile("replace");
        let storage = FileStorage::open(&path).unwrap();
        assert_eq!(storage.load().await.unwrap(), None);
        storage.save(b"first, the longer one").await.unwrap();
        storage.save(b"second").await.unwrap();
        assert_eq!(
            storage.load().await.unwrap().as_deref(),
            Some(&b"second"[..])
        );
        assert!(
            !sibling(&path, "tmp").exists(),
            "the temporary file is renamed away"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_keyfile_is_locked_while_open() {
        let path = keyfile("lock");
        let storage = FileStorage::open(&path).unwrap();
        let err = FileStorage::open(&path).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        assert!(
            err.to_string()
                .contains("another process is using the keyfile")
        );
        drop(storage);
        FileStorage::open(&path).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn only_the_directories_it_creates_are_made_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let path = keyfile("dir-mode");
        let made = path.parent().unwrap();
        let outer = made.parent().unwrap();
        FileStorage::open(&path).unwrap();
        for dir in [made, outer] {
            let mode = std::fs::metadata(dir).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
        }

        std::fs::set_permissions(outer, std::fs::Permissions::from_mode(0o755)).unwrap();
        FileStorage::open(outer.join("other-keyfile")).unwrap();
        let mode = std::fs::metadata(outer).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o755);
    }
}
