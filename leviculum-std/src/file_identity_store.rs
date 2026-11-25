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

    /// Audit 2073: re-run `test` from this binary in a child whose syscalls
    /// pass a seccomp filter that refuses `unshare` with EPERM, the way a
    /// container under the default profile does. `opt_out` is the value of
    /// LEV_ALLOW_NO_USERNS, `None` for unset.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    fn audit_2073_run_under_unshare_refusal(
        test: &str,
        opt_out: Option<&str>,
    ) -> std::process::Output {
        use std::os::unix::process::CommandExt as _;
        #[repr(C)]
        struct SockFilter {
            code: u16,
            jt: u8,
            jf: u8,
            k: u32,
        }
        #[repr(C)]
        struct SockFprog {
            len: libc::c_ushort,
            filter: *const SockFilter,
        }
        let mut command = std::process::Command::new(std::env::current_exe().expect("exe"));
        command
            .args(["--exact", test, "--nocapture", "--test-threads=1"])
            .env_remove("LEV_ALLOW_NO_USERNS")
            .env_remove("LEV_STORAGE_CHECK_CHILD_DIR");
        if let Some(value) = opt_out {
            command.env("LEV_ALLOW_NO_USERNS", value);
        }
        let nr = libc::SYS_unshare as u32;
        let eperm = libc::EPERM as u32;
        // SAFETY: only prctl on data built on the child's own stack.
        unsafe {
            command.pre_exec(move || {
                let filter = [
                    // ld [0]: seccomp_data.nr
                    SockFilter {
                        code: 0x20,
                        jt: 0,
                        jf: 0,
                        k: 0,
                    },
                    // jeq unshare ? next : skip one
                    SockFilter {
                        code: 0x15,
                        jt: 0,
                        jf: 1,
                        k: nr,
                    },
                    // ret SECCOMP_RET_ERRNO | EPERM
                    SockFilter {
                        code: 0x06,
                        jt: 0,
                        jf: 0,
                        k: 0x0005_0000 | eperm,
                    },
                    // ret SECCOMP_RET_ALLOW
                    SockFilter {
                        code: 0x06,
                        jt: 0,
                        jf: 0,
                        k: 0x7fff_0000,
                    },
                ];
                let prog = SockFprog {
                    len: filter.len() as libc::c_ushort,
                    filter: filter.as_ptr(),
                };
                // PR_SET_NO_NEW_PRIVS = 38
                if libc::prctl(
                    38,
                    1 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                    0 as libc::c_ulong,
                ) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                // PR_SET_SECCOMP = 22, SECCOMP_MODE_FILTER = 2
                if libc::prctl(22, 2 as libc::c_ulong, &prog as *const SockFprog) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command
            .output()
            .expect("spawn the test binary under the seccomp filter")
    }

    /// Audit 2073, the attack on the opt-out: where the namespace is
    /// refused, a namespace test must FAIL unless LEV_ALLOW_NO_USERNS is
    /// exactly "1"; with "1" it passes and says SKIPPED.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn audit_2073_a_refused_namespace_fails_unless_opted_out_with_1() {
        for test in [
            "storage::check_storage_usable_tests::a_narrow_key_on_a_read_only_directory_is_usable",
            "storage::check_storage_usable_tests::a_wide_key_that_cannot_be_narrowed_is_a_fault",
        ] {
            for value in [None, Some("0"), Some(""), Some("yes"), Some("true")] {
                let out = audit_2073_run_under_unshare_refusal(test, value);
                let text = format!(
                    "{}{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
                assert!(
                    !out.status.success(),
                    "{test} with LEV_ALLOW_NO_USERNS={value:?}: a refused namespace passed\n{text}"
                );
                assert!(
                    text.contains("1 failed"),
                    "{test} with {value:?}: the test did not run and fail\n{text}"
                );
                assert!(
                    text.contains("cannot set up the child's condition here"),
                    "{test} with {value:?}: failed for another reason\n{text}"
                );
                assert!(
                    !text.contains("SKIPPED"),
                    "{test} with {value:?}: skipped without the opt-out\n{text}"
                );
            }
            let out = audit_2073_run_under_unshare_refusal(test, Some("1"));
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                out.status.success(),
                "{test} with the opt-out failed\n{text}"
            );
            assert!(
                text.contains("1 passed"),
                "{test}: the filter matched no test\n{text}"
            );
            assert!(
                text.contains(&format!("SKIPPED {test}")),
                "{test}: the skip was not reported\n{text}"
            );
            assert!(
                !text.contains(&format!("RAN {test}")),
                "{test}: claims to have run under a refused namespace\n{text}"
            );
        }
    }
}
