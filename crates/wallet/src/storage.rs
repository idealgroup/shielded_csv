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
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Clone)]
pub struct FileStorage {
    path: std::path::PathBuf,
}

#[cfg(not(target_arch = "wasm32"))]
impl FileStorage {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    fn write(&self, contents: &[u8]) -> std::io::Result<()> {
        use std::fs;
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::os::unix::fs::OpenOptionsExt;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&self.path)?;
            file.write_all(contents)
        }
        #[cfg(not(unix))]
        {
            fs::write(&self.path, contents)
        }
    }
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
