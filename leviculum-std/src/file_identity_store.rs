//! File-backed identity store for std targets.
//!
//! Stores the identity as raw 64 bytes at `{storage_path}/transport_identity`,
//! compatible with Python Reticulum (`rnsd`, `rnstatus`, etc.).

use leviculum_core::constants::IDENTITY_KEY_SIZE;
use leviculum_core::identity::Identity;
use leviculum_core::identity_store::IdentityStore;
use std::path::{Path, PathBuf};

const IDENTITY_FILE: &str = "transport_identity";

/// File-backed identity store, Python-compatible.
///
/// The identity file is raw 64 bytes (32 X25519 + 32 Ed25519 private keys),
/// the same format Python Reticulum uses. No magic bytes, no checksum./// the filesystem provides existence checking.
pub struct FileIdentityStore {
    path: PathBuf,
}

impl FileIdentityStore {
    /// Create a store that reads/writes `{storage_dir}/transport_identity`.
    pub fn new(storage_dir: &Path) -> Self {
        Self {
            path: storage_dir.join(IDENTITY_FILE),
        }
    }

    /// Whether the file holds an identity [`load`](IdentityStore::load)
    /// would accept, `false` when there is none. Unlike `load` it changes
    /// nothing, not even the file's mode; a wide mode that `load` could not
    /// narrow is an error here, as it is there.
    pub(crate) fn holds_valid_identity(&self) -> std::io::Result<bool> {
        match std::fs::read(&self.path) {
            Ok(bytes) => {
                self.decode(&bytes)?;
                crate::storage::check_secret_mode_narrowable(&self.path)?;
                Ok(true)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// The file's bytes as an identity, or the error naming what is wrong
    /// with them.
    fn decode(&self, bytes: &[u8]) -> std::io::Result<Identity> {
        if bytes.len() != IDENTITY_KEY_SIZE {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "{} has wrong size: {} (expected {}); \
                     refusing to replace it, restore a backup or move the file aside",
                    self.path.display(),
                    bytes.len(),
                    IDENTITY_KEY_SIZE
                ),
            ));
        }
        Identity::from_private_key_bytes(bytes).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "{} holds {} bytes that are not a valid identity ({:?}); \
                     refusing to replace it, restore a backup or move the file aside",
                    self.path.display(),
                    IDENTITY_KEY_SIZE,
                    e
                ),
            )
        })
    }
}

impl IdentityStore for FileIdentityStore {
    type Error = std::io::Error;

    /// Absence of the file is the only "no identity" answer.
    ///
    /// A file that exists but does not parse is a damaged key, not a missing
    /// one. Answering `Ok(None)` there makes the caller mint a fresh identity
    /// and save it over the same path, which destroys the evidence and the
    /// node's address in one step; a hard error keeps the damaged file for the
    /// operator to restore from backup.
    fn load(&mut self) -> Result<Option<Identity>, Self::Error> {
        match std::fs::read(&self.path) {
            Ok(bytes) => {
                if bytes.len() == IDENTITY_KEY_SIZE {
                    // An older writer may have left it with the umask's mode.
                    crate::storage::narrow_secret_mode(&self.path)?;
                }
                self.decode(&bytes).map(Some)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Durable atomic write, owner-only from creation (L-0039): the data
    /// reaches the disk before the rename and the directory entry after it.
    /// Without both fsyncs a power cut can resurrect the file short or empty,
    /// which is exactly the state `load` refuses to start on. The stack's one
    /// writer for a secret, [`crate::storage::atomic_write_secret`], does all
    /// of it.
    fn save(&mut self, identity: &Identity) -> Result<(), Self::Error> {
        let bytes = identity
            .private_key_bytes()
            .map_err(|e| std::io::Error::other(format!("{:?}", e)))?;
        crate::storage::atomic_write_secret(&self.path, &bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// L-0039: the identity is the node's private key, and the shared
    /// instance's RPC authkey is its hash, so the file must be owner-only.
    /// It used to inherit the umask (0644 on Debian).
    #[cfg(unix)]
    #[test]
    fn saved_identity_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let mut store = FileIdentityStore::new(dir.path());
        store
            .save(&crate::generate_identity())
            .expect("save identity");

        let path = dir.path().join(IDENTITY_FILE);
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        println!("{}: mode {mode:o}", path.display());
        assert_eq!(mode, 0o600, "transport_identity mode {mode:o}");
    }

    /// 1119: a key an older writer left group- or world-readable is narrowed
    /// to 0600 when it is loaded, and loads as the same key.
    #[cfg(unix)]
    #[test]
    fn a_wide_identity_is_narrowed_at_load() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let identity = crate::generate_identity();
        let path = dir.path().join(IDENTITY_FILE);
        std::fs::write(&path, identity.private_key_bytes().expect("key")).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o664)).expect("chmod");

        let loaded = FileIdentityStore::new(dir.path())
            .load()
            .expect("load")
            .expect("an identity");
        assert_eq!(loaded.hash(), identity.hash());
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "transport_identity mode {mode:o}");
    }

    /// 2071: a directory where the key belongs is a storage fault, not "no
    /// identity yet". `Ok(None)` would send the build off to mint a key it
    /// can never save there.
    #[test]
    fn a_directory_at_the_identity_path_is_an_error() {
        let dir = tempfile::tempdir().expect("temp dir");
        std::fs::create_dir(dir.path().join(IDENTITY_FILE)).expect("mkdir");
        let result = FileIdentityStore::new(dir.path()).load();
        match result {
            Err(e) => {
                println!("load: {e}");
                // The error is the read hitting a directory, not some other
                // fault on the way (2073).
                #[cfg(unix)]
                {
                    assert_eq!(e.kind(), std::io::ErrorKind::IsADirectory, "{e}");
                    assert_eq!(e.raw_os_error(), Some(libc::EISDIR), "{e}");
                }
            }
            Ok(found) => panic!("expected an error, got Ok(some={})", found.is_some()),
        }
    }

    /// Audit 2071: the normal state of a key (0600, owned by us, writable
    /// directory) must pass the storage check, unchanged.
    #[cfg(unix)]
    #[test]
    fn audit_2071_an_owner_only_key_passes_the_check_and_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let identity = crate::generate_identity();
        let path = dir.path().join(IDENTITY_FILE);
        std::fs::write(&path, identity.private_key_bytes().expect("key")).expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("chmod");

        assert!(
            FileIdentityStore::new(dir.path())
                .holds_valid_identity()
                .expect("an owner-only key is no error"),
            "an owner-only key must count as a valid identity"
        );
        crate::storage::check_storage_usable(dir.path())
            .expect("an owner-only key in a writable directory is usable");
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the check changed the key's mode to {mode:o}");
    }

    /// Audit 2071: the positive twin of the dangling-symlink refusal. A
    /// symlink to a directory that exists, and a missing path below such a
    /// link, are buildable and must not be called dangling; the check
    /// creates nothing.
    #[cfg(unix)]
    #[test]
    fn audit_2071_a_symlink_to_a_live_directory_is_usable() {
        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("real");
        std::fs::create_dir(&target).expect("mkdir");
        let link = dir.path().join("storage");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");

        crate::storage::check_storage_usable(&link).expect("a link to a live directory is usable");
        crate::storage::check_storage_usable(&link.join("below"))
            .expect("a missing path under a live link is usable");
        assert!(!target.join("below").exists(), "the check created a path");
        assert!(
            !target.join(IDENTITY_FILE).exists(),
            "the check minted an identity"
        );
    }
}
