//! File-based storage with in-memory runtime state
//!
//! Wraps `MemoryStorage` for all runtime collections (paths, reverses, links,
//! announces, etc.) and adds disk persistence for four Python-compatible
//! collections:
//! - `known_destinations`: msgpack map of identity data (flush-on-shutdown)
//! - `packet_hashlist`: msgpack array of 32-byte dedup hashes (flush-on-shutdown)
//! - `ratchets/{hex_hash}`: receiver-side known ratchets (write-through)
//! - `ratchetkeys/{hex_hash}`: sender-side ratchet private keys (write-through)
//!
//! All non-persistent collections live in the inner `MemoryStorage` and are
//! lost on process exit. Flush-on-shutdown data is written by [`Storage::flush()`]
//! (called at shutdown from the driver). Ratchet data uses write-through
//! persistence (written immediately on each update).

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use leviculum_core::cached_announce_app_data;
use leviculum_core::constants::{IDENTITY_KEY_SIZE, TRUNCATED_HASHBYTES};
use leviculum_core::memory_storage::{MemoryStorage, TableCaps};
use leviculum_core::storage_census::CollectionCount;
use leviculum_core::traits::Storage as CoreStorage;
use leviculum_core::Identity;

use crate::error::{Error, Result};
use crate::file_known_destinations_store::{Announced, FileKnownDestinationsStore, NewestRanks};
use crate::file_packet_hash_store::FilePacketHashStore;
use crate::file_ratchet_store::FileRatchetStore;
use crate::known_destinations::{KnownDestEntry, KnownDestUseState, PACKET_HASH_LEN};
use leviculum_core::packet_hash_store::PacketHashStore;
use leviculum_core::ratchet_store::RatchetStore;

/// Storage manager with in-memory runtime state and file-based persistence.
///
/// All runtime collections (paths, reverse entries, links, announces, receipts,
/// etc.) are delegated to the inner `MemoryStorage`. Two collections are
/// additionally persisted to disk in Python-compatible formats:
/// - known_destinations (identities)
/// - packet_hashlist (dedup hashes)
///
/// The legacy generic API (`load/store/delete/list_keys`) provides raw
/// file-based key-value storage for ratchets.
/// Default packet hash capacity for FileStorage (100k entries).
/// Two-generation rotation: each generation holds up to cap/2 entries.
/// At 32 bytes/entry × 1.5x HashSet overhead ≈ 4.8 MB max.
///
/// `pub(crate)` so the RPC census test can assert the daemon reports THIS
/// cap and not `HASHLIST_MAXSIZE`, which is the inner `MemoryStorage`'s and
/// ten times larger.
pub(crate) const FILE_STORAGE_PACKET_HASH_CAP: usize = 100_000;

pub struct Storage {
    // Snapshotted by take_flush_snapshot: the off-lock flush writer builds
    // its own store handles from this root (leviculum#44).
    base_path: PathBuf,
    inner: MemoryStorage,
    // Persistent store for write-through ratchets. The flush-on-interval
    // stores are stateless path wrappers, built on demand from base_path.
    ratchet_store: FileRatchetStore,
    // Known dest entries for merge logic. Shared with an in-flight flush,
    // which folds and writes a copy off the node lock (leviculum#563).
    // Spelled out rather than `KnownDestTable`: the census test finds
    // collections by their type name.
    known_dest_entries: Arc<BTreeMap<[u8; TRUNCATED_HASHBYTES], KnownDestEntry>>,
    // How many of them memory keeps (order 1585): the identity ceiling, the
    // newest by announce time. The file keeps them all; a flush merges
    // those memory let go of back into it from disk.
    known_dest_cap: usize,
    // Packet hash state (two-generation rotation)
    packet_cache: HashSet<[u8; 32]>,
    packet_cache_prev: HashSet<[u8; 32]>,
    packet_hash_cap: usize,
    packet_hashes_dirty: bool,
    identities_dirty: bool,
    // Bumped on every dirtying mutation, not just false→true transitions:
    // finish_flush clears a dirty flag only while the generation still
    // matches its snapshot, so state dirtied mid-write stays dirty for the
    // next interval (leviculum#44).
    packet_hashes_gen: u64,
    identities_gen: u64,
    // When each identity was last remembered, in wall-clock seconds, with
    // the identities generation of that remember. The reference stamps
    // `time.time()` into an entry's first element in `Identity.remember`
    // (Identity.py:107, :109), and its cull reads that element as the last
    // announce (Identity.py:331, :351); a flush folds the stamp into the
    // table, which carries it from then on, and finish_flush drops it here
    // (Codeberg #462).
    remembered_at: BTreeMap<[u8; TRUNCATED_HASHBYTES], (f64, u64)>,
    mono_offset_ms: u64,
    #[cfg(test)]
    flush_io_hook: Option<FlushIoHook>,
}

impl Storage {
    /// Create a new storage manager, loading persistent data from disk.
    ///
    /// Loads known_destinations and packet_hashlist from the given path
    /// and feeds them into the inner MemoryStorage for runtime use.
    ///
    /// `pub` for Codeberg #202: the type is already public as
    /// [`StdStorage`](crate::driver::StdStorage), because the alias
    /// [`StdNodeCore`](crate::driver::StdNodeCore) that a
    /// [`CoreProcessor`](crate::driver::CoreProcessor) is handed names it. A
    /// downstream crate that wants to drive its processor against a real core
    /// — in production, or in a unit test of its own hooks — needs to build
    /// one, and this is the only constructor. Everything else on this type
    /// stays `pub(crate)`; the core reaches it through
    /// [`leviculum_core::traits::Storage`], which is public already.
    pub fn new<P: AsRef<Path>>(base_path: P) -> Result<Self> {
        Self::new_with_caps(base_path, TableCaps::desktop())
    }

    /// Like [`Self::new`], with explicit per-table ceilings (Codeberg #421).
    ///
    /// This is the constructor the daemon uses: the operator's `[reticulum]`
    /// table-cap keys reach the runtime collections through here, so a node
    /// on a Raspberry Pi Zero 2W can be given a memory ceiling it fits under
    /// without a rebuild.
    pub fn new_with_caps<P: AsRef<Path>>(base_path: P, caps: TableCaps) -> Result<Self> {
        Self::new_with_limits(base_path, caps, FILE_STORAGE_PACKET_HASH_CAP)
    }

    /// Like [`Self::new_with_caps`], with the duplicate filter's ceiling as
    /// well (Codeberg #464): `packet_hash_cap` hashes across both
    /// generations, each rotating at half of it. The daemon passes the
    /// operator's `max_packet_hashes` here.
    pub fn new_with_limits<P: AsRef<Path>>(
        base_path: P,
        caps: TableCaps,
        packet_hash_cap: usize,
    ) -> Result<Self> {
        let base_path = base_path.as_ref().to_path_buf();

        // Create directories if they don't exist
        // Owner-only when created here: the directory holds the private keys.
        create_secret_dir_all(&base_path)
            .map_err(|e| Error::Storage(format!("Failed to create storage dir: {e}")))?;

        let mut inner = MemoryStorage::with_caps(caps);

        // Memory keeps the newest `identity_cap` (order 1585): a node that
        // learned 80 000 destinations held every one of them here for its
        // whole run, beside the identity table's own 50 000.
        let known_dest_cap = caps.identity_cap;
        let known_dest_entries = load_newest_known_destinations(&base_path, known_dest_cap);

        // Feed identities into runtime storage, oldest first, so the
        // identity table's own ceiling lets go of the oldest.
        let mut by_age: Vec<_> = known_dest_entries.iter().collect();
        by_age.sort_by(|a, b| a.1.timestamp.total_cmp(&b.1.timestamp));
        for (hash, entry) in by_age {
            if let Ok(identity) = Identity::from_public_key_bytes(&entry.public_key) {
                CoreStorage::set_identity(&mut inner, *hash, identity);
            }
        }

        // Load packet_hashlist via store
        let mut ph_store = FilePacketHashStore::new(&base_path);
        let packet_cache: HashSet<[u8; 32]> = match ph_store.load_all() {
            Ok(hashes) => {
                if !hashes.is_empty() {
                    tracing::info!("Loaded {} packet hashes from storage", hashes.len());
                }
                // The file holds both generations, the newer first; a file
                // written under a larger ceiling (the desktop 100 000 a
                // client ran before order 1586) comes in as one generation
                // of this one.
                hashes
                    .into_iter()
                    .take((packet_hash_cap / 2).max(1))
                    .collect()
            }
            Err(e) => {
                tracing::warn!("Failed to load packet_hashlist: {e}");
                HashSet::new()
            }
        };

        let mono_offset_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        // Load ratchets via store
        let mut ratchet_store = FileRatchetStore::new(&base_path);
        if let Ok(ratchets) = ratchet_store.load_known_ratchets() {
            for (dest_hash, entry) in ratchets {
                let mono_ms = wallclock_secs_to_mono_ms(entry.received_at_secs, mono_offset_ms);
                inner.remember_known_ratchet(dest_hash, entry.ratchet, mono_ms);
            }
        }
        if let Ok(keys) = ratchet_store.load_dest_ratchet_keys() {
            for (dest_hash, data) in keys {
                CoreStorage::store_dest_ratchet_keys(&mut inner, dest_hash, data);
            }
        }

        // The load decoded the whole file a slice at a time and sorted a
        // copy of its index; on a node with 180 000 known destinations that
        // is tens of MB freed just now. Hand it back at once instead of in
        // ten seconds (1805, docs/src/architecture.md "Memory allocator").
        leviculum_alloc::release();

        Ok(Self {
            base_path,
            inner,
            ratchet_store,
            known_dest_entries: Arc::new(known_dest_entries),
            known_dest_cap,
            packet_cache,
            packet_cache_prev: HashSet::new(),
            packet_hash_cap,
            packet_hashes_dirty: false,
            identities_dirty: false,
            packet_hashes_gen: 0,
            identities_gen: 0,
            remembered_at: BTreeMap::new(),
            mono_offset_ms,
            #[cfg(test)]
            flush_io_hook: None,
        })
    }

    /// Get path for a specific storage category
    #[cfg(test)]
    pub(crate) fn category_path(&self, category: &str) -> PathBuf {
        self.base_path.join(category)
    }

    /// Ensure a category directory exists
    #[cfg(test)]
    pub(crate) fn ensure_category(&self, category: &str) -> Result<PathBuf> {
        let path = self.category_path(category);
        std::fs::create_dir_all(&path)
            .map_err(|e| Error::Storage(format!("Failed to create category dir: {e}")))?;
        Ok(path)
    }

    /// Read raw bytes from the storage root (no category subdirectory).
    #[cfg(test)]
    pub(crate) fn read_root(&self, name: &str) -> Result<Vec<u8>> {
        let path = self.base_path.join(name);
        std::fs::read(&path)
            .map_err(|e| Error::Storage(format!("Failed to read {}: {e}", path.display())))
    }

    /// Write raw bytes to the storage root (atomic via .tmp + rename)
    #[cfg(test)]
    pub(crate) fn write_root(&self, name: &str, data: &[u8]) -> Result<()> {
        atomic_write(&self.base_path.join(name), data)
    }

    /// Read raw bytes from storage
    #[cfg(test)]
    pub(crate) fn read_raw(&self, category: &str, name: &str) -> Result<Vec<u8>> {
        let path = self.category_path(category).join(name);
        std::fs::read(&path)
            .map_err(|e| Error::Storage(format!("Failed to read {}: {e}", path.display())))
    }

    /// Write raw bytes to storage (atomic via .tmp + rename)
    #[cfg(test)]
    pub(crate) fn write_raw(&self, category: &str, name: &str, data: &[u8]) -> Result<()> {
        let category_path = self.ensure_category(category)?;
        atomic_write(&category_path.join(name), data)
    }

    /// Read msgpack-serialized data
    #[cfg(test)]
    pub(crate) fn read<T: serde::de::DeserializeOwned>(
        &self,
        category: &str,
        name: &str,
    ) -> Result<T> {
        let data = self.read_raw(category, name)?;
        rmp_serde::from_slice(&data)
            .map_err(|e| Error::Serialization(format!("Failed to deserialize: {e}")))
    }

    /// Write msgpack-serialized data
    #[cfg(test)]
    pub(crate) fn write<T: serde::Serialize>(
        &self,
        category: &str,
        name: &str,
        value: &T,
    ) -> Result<()> {
        let data = rmp_serde::to_vec(value)
            .map_err(|e| Error::Serialization(format!("Failed to serialize: {e}")))?;
        self.write_raw(category, name, &data)
    }

    /// Check if a file exists
    #[cfg(test)]
    pub(crate) fn exists(&self, category: &str, name: &str) -> bool {
        self.category_path(category).join(name).exists()
    }

    /// Delete a file
    #[cfg(test)]
    pub(crate) fn delete(&self, category: &str, name: &str) -> Result<()> {
        let path = self.category_path(category).join(name);
        if path.exists() {
            std::fs::remove_file(&path)
                .map_err(|e| Error::Storage(format!("Failed to delete {}: {e}", path.display())))?;
        }
        Ok(())
    }

    /// Count validated relay entries without copying the relay table for RPC.
    pub(crate) fn active_link_entry_count(&self) -> usize {
        self.inner
            .link_entry_values()
            .filter(|entry| entry.validated)
            .count()
    }

    // Ratchet disk persistence
    // load_known_ratchets_from_disk and load_dest_ratchet_keys_from_disk
    // moved to FileRatchetStore. encode/decode_known_ratchet moved to
    // file_ratchet_store.rs.
}

/// Convert monotonic milliseconds to wall-clock seconds (for disk storage).
fn mono_to_wallclock_secs(mono_ms: u64, mono_offset_ms: u64) -> f64 {
    mono_offset_ms.saturating_add(mono_ms) as f64 / 1000.0
}

/// Convert wall-clock seconds to monotonic milliseconds (for loading from disk).
fn wallclock_secs_to_mono_ms(secs: f64, mono_offset_ms: u64) -> u64 {
    let wallclock_ms = (secs * 1000.0) as u64;
    wallclock_ms.saturating_sub(mono_offset_ms)
}

/// Atomic write: write to .tmp then rename into place.
pub(crate) fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let temp_path = path.with_extension("tmp");
    std::fs::write(&temp_path, data)
        .map_err(|e| Error::Storage(format!("Failed to write temp file: {e}")))?;
    std::fs::rename(&temp_path, path)
        .map_err(|e| Error::Storage(format!("Failed to rename temp file: {e}")))?;
    Ok(())
}

/// Open `path` as a fresh file for a secret: owner-only (0600) on Unix from
/// the moment it exists, never widened by the umask and never chmodded after
/// the fact, so no reader can open it in between (L-0039). A file already at
/// `path` is removed first; `create_new` then refuses to follow a link
/// planted there in the meantime.
pub fn create_secret_file(path: &Path) -> std::io::Result<std::fs::File> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)
}

/// Create `path` and any missing parents owner-only (0700 on Unix), for a
/// directory that will hold secrets. Directories that already exist keep the
/// mode they have.
pub fn create_secret_dir_all(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt as _;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Would a node build fail on the storage directory `base`? Answers without
/// writing anything: it creates no directory, mints no identity and leaves
/// every mode as it found it.
///
/// For a caller that asks for the daemon before building and still owes its
/// operator the permanent fault rather than "no daemon". Each of these is
/// an [`Error::Storage`]:
///
/// - the path, or an ancestor of it, exists and is not a directory;
/// - the path, or a missing ancestor, is a dangling symlink or a symlink
///   loop, or `stat` fails on it for any reason other than absence;
/// - on Linux, the nearest existing directory has been deleted (a relative
///   path under a removed working directory);
/// - a directory has to be created and the nearest existing one is not
///   writable by this process;
/// - `transport_identity` is missing and the directory is not writable;
/// - `transport_identity` cannot be read (a directory, no permission), has
///   the wrong size or is not a key;
/// - on Unix, a valid `transport_identity` has group or other bits that
///   `load` could not narrow: another user owns it, or its filesystem is
///   mounted read-only.
///
/// Not covered, because only a real write shows them: a full disk, a quota,
/// an immutable or append-only file attribute, a filesystem that refuses the
/// rename or the fsync. Nor a wide key whose narrowing chmod is refused for
/// a reason the ownership and read-only tests cannot see, such as root on
/// a root-squashed NFS export or a denial by an LSM (SELinux, AppArmor):
/// the check passes it and `load` fails.
///
/// The other way round, a process that is not euid 0 but holds CAP_FOWNER
/// is refused a wide key another user owns, although `load` could narrow
/// it: the owner test asks for euid 0, not for the capability.
pub fn check_storage_usable(base: &Path) -> Result<()> {
    let mut existing = base;
    let found = loop {
        match std::fs::metadata(existing) {
            Ok(meta) if meta.is_dir() => break meta,
            Ok(_) => {
                return Err(Error::Storage(format!(
                    "Failed to create storage dir: {} is not a directory",
                    existing.display()
                )))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // `metadata` follows links: a link to nothing is NotFound
                // too, and `create_dir_all` cannot create through it.
                if std::fs::symlink_metadata(existing).is_ok() {
                    return Err(Error::Storage(format!(
                        "Failed to create storage dir: {} is a dangling symlink",
                        existing.display()
                    )));
                }
                existing = match existing.parent() {
                    Some(parent) if !parent.as_os_str().is_empty() => parent,
                    _ if existing != Path::new(".") => Path::new("."),
                    // Nothing left to walk up to: the working directory
                    // itself is gone.
                    _ => {
                        return Err(Error::Storage(format!(
                            "Failed to create storage dir: {}: {e}",
                            base.display()
                        )))
                    }
                };
            }
            Err(e) => {
                return Err(Error::Storage(format!(
                    "Failed to create storage dir: {}: {e}",
                    existing.display()
                )))
            }
        }
    };
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;
        // A removed directory keeps answering `stat` for whoever still holds
        // it, the working directory included, with no links left.
        if found.nlink() == 0 {
            return Err(Error::Storage(format!(
                "Failed to create storage dir: {} has been deleted",
                existing.display()
            )));
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = found;
    if existing == base {
        let holds_identity = crate::file_identity_store::FileIdentityStore::new(base)
            .holds_valid_identity()
            .map_err(|e| Error::Storage(format!("failed to load identity: {e}")))?;
        if holds_identity {
            return Ok(());
        }
    }
    if dir_is_writable(existing) {
        Ok(())
    } else {
        Err(Error::Storage(format!(
            "Failed to create storage dir: {} is not writable",
            existing.display()
        )))
    }
}

/// Whether this process may create entries in `dir`, as the kernel answers
/// it (ownership, mode, a read-only mount).
#[cfg(unix)]
fn dir_is_writable(dir: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(path) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string that outlives the call,
    // and `access` keeps no reference to it.
    unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}

/// No `access` here: the build's own write reports a refusal.
#[cfg(not(unix))]
fn dir_is_writable(_dir: &Path) -> bool {
    true
}

/// `atomic_write` for a secret: the `.tmp` file is created through
/// [`create_secret_file`], so the mode is set before a byte is written and
/// the rename carries it into place. The private keys of a node (its
/// identity, its ratchet keys) go through here; the RPC authkey of a shared
/// instance is the hash of `transport_identity`, so a readable identity
/// file hands out the control socket too.
///
/// Durable as well: the data reaches the disk before the rename and, on
/// Unix, the directory entry after it, so a power cut leaves the old key or
/// the new one, never a short file a loader refuses to start on.
pub fn atomic_write_secret(path: &Path, data: &[u8]) -> std::io::Result<()> {
    write_synced_then_rename(path, data, create_secret_file)
}

/// Durable atomic write of a file that is no secret: the data goes to a
/// `.tmp` file beside `path`, reaches the disk, is renamed over `path`, and
/// on Unix the directory entry is synced after it. A kill or power cut at
/// any point leaves the old file or the new one, never a short one.
/// The mailbox move-in writes the `known_destinations` it received through
/// here (order 1972): a truncated file there made the next flush rewrite it
/// with nothing the file alone held.
pub fn atomic_write_durable(path: &Path, data: &[u8]) -> std::io::Result<()> {
    write_synced_then_rename(path, data, |temp: &Path| std::fs::File::create(temp))
}

/// The steps both durable writers share; `create` opens the temp file.
fn write_synced_then_rename(
    path: &Path,
    data: &[u8],
    create: impl FnOnce(&Path) -> std::io::Result<std::fs::File>,
) -> std::io::Result<()> {
    use std::io::Write as _;

    let temp_path = path.with_extension("tmp");
    {
        let mut file = create(&temp_path)?;
        file.write_all(data)?;
        file.sync_all()?;
    }
    std::fs::rename(&temp_path, path)?;
    // Windows cannot open a directory as a file, and NTFS commits the
    // rename's metadata with the rename (see `FileIdentityStore::save`).
    #[cfg(unix)]
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

/// Narrow a secret file that is readable beyond its owner back to 0600, for
/// a key a loader is about to use. Files written before every writer went
/// through [`atomic_write_secret`] took the umask (0664 under 0002), and
/// rewriting the key to fix that would risk the key itself; a chmod does
/// not. Logs once, when it narrows, which is once per file. Returns whether
/// it did; never refuses, the key is still the node's address.
pub fn narrow_secret_mode(path: &Path) -> std::io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        // Both errors name the file: an EPERM on a key another user owns
        // (a client tool reading `/etc/reticulum`'s identity) said only
        // "Operation not permitted" before (order 1675).
        let named =
            |e: std::io::Error| std::io::Error::new(e.kind(), format!("{}: {e}", path.display()));
        let mode = std::fs::metadata(path).map_err(named)?.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .map_err(named)?;
            tracing::warn!(
                "{} holds a private key and was mode {mode:03o}; narrowed to 600",
                path.display()
            );
            return Ok(true);
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(false)
}

/// Whether [`narrow_secret_mode`] would succeed on `path`, asked without
/// changing it: `Ok` for a mode that needs no narrowing or a file this
/// process may chmod, the reason as an error otherwise. The chmod is refused
/// when another user owns the file and this process is not root, and on a
/// filesystem mounted read-only.
pub(crate) fn check_secret_mode_narrowable(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::MetadataExt as _;
        let meta = std::fs::metadata(path)?;
        if meta.mode() & 0o077 == 0 {
            return Ok(());
        }
        let refused = |why: String| {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "{} holds a private key and is mode {:03o}; cannot narrow it to 600: {why}",
                    path.display(),
                    meta.mode() & 0o777
                ),
            )
        };
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        let euid = unsafe { libc::geteuid() };
        if euid != 0 && meta.uid() != euid {
            return Err(refused(format!("owned by uid {}", meta.uid())));
        }
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: `c_path` is NUL-terminated and `stat` is a valid
        // out-pointer; the struct is read only when the call succeeded.
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: `statvfs` returned 0, so it filled the struct.
        let flags = unsafe { stat.assume_init() }.f_flag;
        if flags & libc::ST_RDONLY != 0 {
            return Err(refused("read-only file system".to_string()));
        }
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

/// Current Unix timestamp in seconds (f64), matching Python `time.time()`.
fn unix_timestamp_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Lowercase hex of `bytes`, through the stack's one hex encoder
/// ([`leviculum_core::hex_fmt::write_hex`]); every host helper that turns
/// a hash into a `String` comes here.
pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    // Writing to a String cannot fail.
    let _ = leviculum_core::hex_fmt::write_hex(&mut s, bytes);
    s
}

/// Decode a hex string, or `None` for anything that is not one.
///
/// The input is a filename from the storage directory, which means it is
/// whatever the filesystem holds and not what this store wrote. It is read
/// as bytes: `&s[i..i + 2]` panicked on any name whose character crossed
/// that boundary (`"\u{1F600}"` is four bytes, so an even length and a
/// slice inside a character), and one stray file with a non-ASCII name
/// took the node down on enumeration (Codeberg #336).
pub(crate) fn hex_decode(s: &str) -> Option<Vec<u8>> {
    fn nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }

    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    bytes
        .chunks_exact(2)
        .map(|pair| Some(nibble(pair[0])? << 4 | nibble(pair[1])?))
        .collect()
}

/// Name a directory entry the store could not interpret, once per name.
///
/// Enumeration runs again on every restore and every key listing, so a line
/// per pass would turn one stray file into a log flood. The memo is per
/// process and capped: past [`UNREADABLE_ENTRY_LOG_CAP`] the store stops
/// naming entries rather than grow a set whose size is chosen by whoever
/// drops files in the directory. Skipping is unchanged and unconditional —
/// this only decides whether the skip is audible (Codeberg #336).
pub(crate) fn note_unreadable_entry(dir: &Path, name: &std::ffi::OsStr) {
    use std::sync::{LazyLock, Mutex};

    static SEEN: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(|| Mutex::new(HashSet::new()));

    let path = dir.join(name);
    let Ok(mut seen) = SEEN.lock() else {
        return;
    };
    if seen.len() >= UNREADABLE_ENTRY_LOG_CAP || !seen.insert(path.clone()) {
        return;
    }
    tracing::warn!("Skipping unreadable storage entry: {}", path.display());
    if seen.len() == UNREADABLE_ENTRY_LOG_CAP {
        tracing::warn!(
            "{UNREADABLE_ENTRY_LOG_CAP} unreadable storage entries named; \
             further ones are skipped silently"
        );
    }
}

/// How many distinct unreadable entries [`note_unreadable_entry`] names
/// before it goes quiet.
const UNREADABLE_ENTRY_LOG_CAP: usize = 32;

/// Test seam: stalls/observes the off-lock write (compiled out of release).
#[cfg(test)]
pub(crate) type FlushIoHook = std::sync::Arc<dyn Fn() + Send + Sync>;

/// The known-destinations table: what `known_destinations` on disk holds
/// for this node, minus the entries only another process wrote there.
type KnownDestTable = BTreeMap<[u8; TRUNCATED_HASHBYTES], KnownDestEntry>;

/// The `cap` entries of `table` with the newest announce time (order 1585).
///
/// The fold adds every identity the node remembered since the last flush
/// and dropped none, so without this the table grew with uptime while the
/// identity table beside it stayed at its ceiling. What goes here stays in
/// the file: the next flush merges it back from disk.
///
/// The rule is the flush's ([`NewestRanks`], which
/// [`FileKnownDestinationsStore::merge_and_save`] ranks disk-only entries
/// by): ties at the floor are kept in table order until the cap is met,
/// and announce times compare by `f64::total_cmp`, so a NaN floor keeps
/// `cap` entries and not none (order 1972).
fn newest_known_destinations(table: KnownDestTable, cap: usize) -> KnownDestTable {
    if table.len() <= cap {
        return table;
    }
    let mut newest = NewestRanks::new(cap);
    for entry in table.values() {
        newest.offer(Announced(entry.timestamp));
    }
    let mut selection = newest.selection();
    table
        .into_iter()
        .filter(|(_, entry)| selection.take(Announced(entry.timestamp)))
        .collect()
}

/// The newest `cap` entries of the `known_destinations` file, read one entry
/// at a time and trimmed whenever twice `cap` are held, so loading costs
/// memory in the cap and not in the file (order 1749: the whole-file decode
/// this replaced held 59 MB for the mailbox's 9 MB file). An unreadable file
/// loads as far as it reads.
fn load_newest_known_destinations(base_path: &Path, cap: usize) -> KnownDestTable {
    let mut table = KnownDestTable::new();
    let mut read = 0usize;
    let trim_at = cap.saturating_mul(2).max(1);
    let loaded = FileKnownDestinationsStore::new(base_path).for_each(|hash, entry| {
        read += 1;
        table.insert(hash, entry);
        if table.len() >= trim_at {
            table = newest_known_destinations(std::mem::take(&mut table), cap);
        }
        Ok(())
    });
    if let Err(e) = loaded {
        tracing::warn!("Failed to load known_destinations: {e}");
    }
    if read > 0 {
        tracing::info!("Loaded {read} known destinations from storage");
    }
    newest_known_destinations(table, cap)
}

/// Runtime identities read per core-lock hold when a flush collects them
/// (leviculum#563).
///
/// The soak node holds 50 000 identities (the `identity_cap`), and reading
/// all of them in one hold, together with a deep copy of the 87 000 entry
/// table, kept the lock for 1.9 to 2.6 s once an hour. One slice of this
/// size reads 1024 identities and clones the cached announce of those that
/// have one. In a host debug build the walk over all 50 000 cost 10 ms and
/// the announce clones of the 17 000 that had one 28 ms, so a slice holds
/// the lock for under a millisecond there.
pub(crate) const FLUSH_IDENTITY_SLICE: usize = 1024;

/// Dirty state captured for one flush, written off the node lock
/// (leviculum#44). Carries the storage root, not the live store handles:
/// the file stores are stateless path wrappers, so the off-lock writer
/// builds its own; the in-struct ratchet store stays with the write-through
/// path.
///
/// Three phases share it (leviculum#563): [`Storage::take_flush_snapshot`]
/// opens it in one short hold, [`Storage::collect_flush_slice`] fills in the
/// runtime identities a slice per hold, and [`FlushSnapshot::write`] does
/// everything that scales with the tables — the fold, the announce parses,
/// the copy and the file IO — with no lock at all.
pub(crate) struct FlushSnapshot {
    base_path: PathBuf,
    identities: Option<IdentityFlush>,
    packet_hashes: Option<(u64, Vec<[u8; 32]>)>,
    #[cfg(test)]
    io_hook: Option<FlushIoHook>,
}

/// The known-destinations half of a flush.
struct IdentityFlush {
    generation: u64,
    /// Read once when the flush opens. Only an identity that reaches the
    /// fold with no remember stamp and no entry gets it, which no path
    /// through this type produces: every identity is either loaded with its
    /// entry or remembered through `set_identity`.
    timestamp: f64,
    /// The table as the flush found it, shared rather than copied: only a
    /// flush writes it, and flushes do not overlap, so it cannot change
    /// under the writer.
    table: Arc<KnownDestTable>,
    runtime: Vec<RuntimeIdentity>,
    /// The last destination hash collected, where the next slice resumes.
    cursor: Option<[u8; TRUNCATED_HASHBYTES]>,
    collected: bool,
    /// How many entries only the file holds stay in it (order 1749): the
    /// node's own memory cap, so the file holds at most twice what memory
    /// does.
    disk_only_cap: usize,
}

/// What a flush needs of one runtime identity, read under the lock.
struct RuntimeIdentity {
    hash: [u8; TRUNCATED_HASHBYTES],
    public_key: [u8; IDENTITY_KEY_SIZE],
    /// The cached announce, raw; its `app_data` is parsed off the lock.
    announce: Option<Vec<u8>>,
    /// When `set_identity` last remembered it, if no flush has folded that
    /// in yet.
    remembered_at: Option<f64>,
}

/// Which stores the write landed, tagged with the snapshot's generations;
/// finish_flush clears a dirty flag only while its generation still matches.
pub(crate) struct FlushOutcome {
    identities_written: Option<u64>,
    packet_hashes_written: Option<u64>,
    /// The table with the runtime identities folded in, for finish_flush to
    /// install whether or not the file write succeeded, tagged with the
    /// generation the flush opened at: every remember stamp up to it is in
    /// the table now.
    known_dest_entries: Option<(u64, KnownDestTable)>,
}

impl FlushOutcome {
    /// A flush that wrote nothing: every dirty flag stays set for the next
    /// interval, and the table stays as it was.
    pub(crate) fn abandoned() -> Self {
        Self {
            identities_written: None,
            packet_hashes_written: None,
            known_dest_entries: None,
        }
    }
}

impl FlushSnapshot {
    /// Blocking work — blocking pool from the event loop and at shutdown,
    /// inline only through `Storage::flush`. Folds the runtime identities into a copy of the table, then
    /// merges on-disk entries written by other processes (Python-compatible)
    /// before rewriting. Never touches the node lock.
    pub(crate) fn write(self) -> FlushOutcome {
        #[cfg(test)]
        if let Some(hook) = &self.io_hook {
            hook();
        }

        let mut outcome = FlushOutcome::abandoned();

        if let Some(flush) = self.identities {
            debug_assert!(flush.collected, "a flush writes only collected identities");
            let generation = flush.generation;
            let merged = fold_runtime_identities(&flush.table, flush.runtime, flush.timestamp);
            drop(flush.table);

            // Merge with on-disk entries (preserving entries added by other
            // processes, matching Python behavior) by streaming the old file
            // into the new one (order 1749). They go into the file only: the
            // in-memory table never held them.
            let kd_store = FileKnownDestinationsStore::new(&self.base_path);
            match kd_store.merge_and_save(&merged, flush.timestamp, flush.disk_only_cap) {
                Ok(()) => {
                    outcome.identities_written = Some(generation);
                    tracing::debug!("Saved {} known destinations to storage", merged.len());
                }
                Err(e) => {
                    tracing::error!("Failed to save known_destinations: {e}");
                }
            }
            outcome.known_dest_entries = Some((generation, merged));
        }

        if let Some((generation, hashes)) = self.packet_hashes {
            let mut ph_store = FilePacketHashStore::new(&self.base_path);
            match ph_store.save_all(&hashes) {
                Ok(()) => {
                    outcome.packet_hashes_written = Some(generation);
                    tracing::debug!("Saved {} packet hashes to storage", hashes.len());
                }
                Err(e) => {
                    tracing::error!("Failed to save packet_hashlist: {e}");
                }
            }
        }

        outcome
    }
}

/// Merge runtime identities into a copy of the known-destinations table.
///
/// New identities get a minimal entry; existing entries get their public_key
/// refreshed (the runtime version was just validated from a live announce,
/// so it takes precedence over the disk version). packet_hash is preserved:
/// it belongs to the announce packet and is not available here.
///
/// The timestamp is the time the identity was remembered, which is the
/// announce time the reference's cull reads (Identity.py:107, :331). An
/// identity remembered since the last fold carries its stamp; one that was
/// not keeps the time its entry already holds, so a flush never makes an
/// old announce look fresh (Codeberg #462). `timestamp` is only the fallback
/// for an identity that has neither.
///
/// app_data comes from the cached announce, which is what Python hands
/// `Identity.remember` at validate time
/// (`reference/Reticulum/RNS/Identity.py:598`). Writing it is what lets the
/// recall survive a restart (Codeberg #420); writing `None` instead left
/// every runtime-learned destination unrecallable for a full announce
/// interval after every start, and a propagation peer that syncs into such a
/// node in that window is read as "not a node" (#417). A destination whose
/// announce has since been swept from the cache keeps whatever was
/// remembered before — the reference overwrites the field only on a new
/// announce too.
fn fold_runtime_identities(
    table: &KnownDestTable,
    runtime: Vec<RuntimeIdentity>,
    timestamp: f64,
) -> KnownDestTable {
    let mut folded = table.clone();
    for identity in runtime {
        let announced = identity
            .announce
            .as_deref()
            .and_then(cached_announce_app_data)
            .filter(|data| !data.is_empty());
        folded
            .entry(identity.hash)
            .and_modify(|e| {
                if let Some(at) = identity.remembered_at {
                    e.timestamp = at;
                }
                e.public_key = identity.public_key;
                if announced.is_some() {
                    e.app_data = announced.clone();
                }
            })
            .or_insert_with(|| KnownDestEntry {
                timestamp: identity.remembered_at.unwrap_or(timestamp),
                packet_hash: vec![0u8; PACKET_HASH_LEN],
                public_key: identity.public_key,
                app_data: announced,
                // Freshly remembered, so never used — the value
                // `Identity.remember` writes (Identity.py:107). An entry that
                // already existed keeps whatever use-state came off disk:
                // `and_modify` above touches only the fields a new announce
                // refreshes, as `remember` does for a known destination
                // (Identity.py:108-113).
                use_state: KnownDestUseState::default(),
            });
    }
    folded
}

impl Storage {
    /// Phase 1, under the node lock, and short whatever the table sizes:
    /// shares the known-destinations table and copies out the packet hashes.
    /// None when nothing is dirty. Dirty flags stay set until finish_flush.
    ///
    /// The runtime identities are not read here; the caller collects them
    /// with [`Self::collect_flush_slice`] before it writes.
    pub(crate) fn take_flush_snapshot(&mut self) -> Option<FlushSnapshot> {
        if !self.identities_dirty && !self.packet_hashes_dirty {
            tracing::debug!("Flush skipped — nothing dirty");
            return None;
        }

        let identities = self.identities_dirty.then(|| IdentityFlush {
            generation: self.identities_gen,
            timestamp: unix_timestamp_secs(),
            table: Arc::clone(&self.known_dest_entries),
            runtime: Vec::new(),
            cursor: None,
            collected: false,
            disk_only_cap: self.known_dest_cap,
        });

        let packet_hashes = if self.packet_hashes_dirty {
            let hashes: Vec<[u8; 32]> = self
                .packet_cache
                .iter()
                .chain(self.packet_cache_prev.iter())
                .copied()
                .collect();
            Some((self.packet_hashes_gen, hashes))
        } else {
            None
        };

        Some(FlushSnapshot {
            base_path: self.base_path.clone(),
            identities,
            packet_hashes,
            #[cfg(test)]
            io_hook: self.flush_io_hook.clone(),
        })
    }

    /// Phase 1b, under the node lock, one slice per call: reads the next
    /// [`FLUSH_IDENTITY_SLICE`] runtime identities in hash order. `true` once
    /// there is nothing left to read, and from then on.
    ///
    /// The lock is let go between slices, so the identities can change while
    /// a flush collects them. An identity learned meanwhile bumps the
    /// generation, which keeps the store dirty for the next interval
    /// (finish_flush); one evicted meanwhile is written once more if its
    /// slice was already read, as it would have been by a flush a moment
    /// earlier.
    pub(crate) fn collect_flush_slice(&self, snapshot: &mut FlushSnapshot) -> bool {
        let Some(flush) = snapshot.identities.as_mut() else {
            return true;
        };
        if flush.collected {
            return true;
        }
        let before = flush.runtime.len();
        for (hash, identity) in self
            .inner
            .known_identities_after(flush.cursor.as_ref())
            .take(FLUSH_IDENTITY_SLICE)
        {
            flush.runtime.push(RuntimeIdentity {
                hash: *hash,
                public_key: identity.public_key_bytes(),
                announce: self.inner.get_announce_cache(hash).cloned(),
                remembered_at: self.remembered_at.get(hash).map(|(at, _)| *at),
            });
        }
        if let Some(last) = flush.runtime.last() {
            flush.cursor = Some(last.hash);
        }
        flush.collected = flush.runtime.len() - before < FLUSH_IDENTITY_SLICE;
        flush.collected
    }

    /// Phase 3, under the node lock, map ops only: generation-guarded
    /// dirty-flag clear (an entry dirtied mid-write stays dirty), and the
    /// folded table swapped in. The remember stamps the fold took leave
    /// `remembered_at` with it; one taken after the flush opened has a later
    /// generation and stays for the next fold.
    ///
    /// Returns the table it replaced, so the caller can free it after letting
    /// go of the lock: dropping 87 000 entries is the same order of work as
    /// copying them.
    #[must_use = "drop the replaced table outside the node lock"]
    pub(crate) fn finish_flush(&mut self, outcome: FlushOutcome) -> Option<Arc<KnownDestTable>> {
        if outcome.identities_written == Some(self.identities_gen) {
            self.identities_dirty = false;
        }
        if outcome.packet_hashes_written == Some(self.packet_hashes_gen) {
            self.packet_hashes_dirty = false;
        }
        outcome.known_dest_entries.map(|(generation, folded)| {
            self.remembered_at
                .retain(|_, (_, stamped)| *stamped > generation);
            let folded = newest_known_destinations(folded, self.known_dest_cap);
            std::mem::replace(&mut self.known_dest_entries, Arc::new(folded))
        })
    }

    #[cfg(test)]
    pub(crate) fn set_flush_io_hook(&mut self, hook: FlushIoHook) {
        self.flush_io_hook = Some(hook);
    }
}

// Storage Trait Implementation
//
// All runtime collection methods delegate to the inner MemoryStorage.
// The legacy generic API (load/store/delete/list_keys) stays file-based
// for ratchet compatibility.

impl leviculum_core::traits::Storage for Storage {
    // Packet Dedup (own HashSet, not inner MemoryStorage)
    fn has_packet_hash(&self, hash: &[u8; 32]) -> bool {
        self.packet_cache.contains(hash) || self.packet_cache_prev.contains(hash)
    }
    fn add_packet_hash(&mut self, hash: [u8; 32]) {
        self.packet_cache.insert(hash);
        // At the ceiling, not one past it: the census states half the cap
        // as each generation's ceiling, and the growth soak found the
        // previous generation one over it (order 1586).
        if self.packet_cache.len() >= (self.packet_hash_cap / 2).max(1) {
            std::mem::swap(&mut self.packet_cache, &mut self.packet_cache_prev);
            self.packet_cache.clear();
        }
        self.packet_hashes_dirty = true;
        self.packet_hashes_gen = self.packet_hashes_gen.wrapping_add(1);
    }

    // Path Table
    fn get_path(
        &self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<&leviculum_core::storage_types::PathEntry> {
        self.inner.get_path(dest_hash)
    }
    fn set_path(
        &mut self,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        entry: leviculum_core::storage_types::PathEntry,
    ) {
        self.inner.set_path(dest_hash, entry)
    }
    fn remove_path(
        &mut self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<leviculum_core::storage_types::PathEntry> {
        self.inner.remove_path(dest_hash)
    }
    fn path_count(&self) -> usize {
        self.inner.path_count()
    }
    fn expire_paths(&mut self, now_ms: u64) -> Vec<[u8; TRUNCATED_HASHBYTES]> {
        self.inner.expire_paths(now_ms)
    }
    fn earliest_path_expiry(&self) -> Option<u64> {
        self.inner.earliest_path_expiry()
    }
    fn path_entries(
        &self,
    ) -> Vec<(
        [u8; TRUNCATED_HASHBYTES],
        leviculum_core::storage_types::PathEntry,
    )> {
        self.inner.path_entries()
    }
    fn announce_rate_entries(
        &self,
    ) -> Vec<(
        [u8; TRUNCATED_HASHBYTES],
        leviculum_core::storage_types::AnnounceRateEntry,
    )> {
        self.inner.announce_rate_entries()
    }

    // Path State
    fn get_path_state(
        &self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<leviculum_core::storage_types::PathState> {
        self.inner.get_path_state(dest_hash)
    }
    fn set_path_state(
        &mut self,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        state: leviculum_core::storage_types::PathState,
    ) {
        self.inner.set_path_state(dest_hash, state)
    }

    // Reverse Table
    fn get_reverse(
        &self,
        hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<&leviculum_core::storage_types::ReverseEntry> {
        self.inner.get_reverse(hash)
    }
    fn set_reverse(
        &mut self,
        hash: [u8; TRUNCATED_HASHBYTES],
        entry: leviculum_core::storage_types::ReverseEntry,
    ) {
        self.inner.set_reverse(hash, entry)
    }
    fn remove_reverse(
        &mut self,
        hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<leviculum_core::storage_types::ReverseEntry> {
        self.inner.remove_reverse(hash)
    }
    fn reverse_entries(
        &self,
    ) -> Vec<(
        [u8; TRUNCATED_HASHBYTES],
        leviculum_core::storage_types::ReverseEntry,
    )> {
        self.inner.reverse_entries()
    }

    // Link Table
    fn get_link_entry(
        &self,
        link_id: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<&leviculum_core::storage_types::LinkEntry> {
        self.inner.get_link_entry(link_id)
    }
    fn get_link_entry_mut(
        &mut self,
        link_id: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<&mut leviculum_core::storage_types::LinkEntry> {
        self.inner.get_link_entry_mut(link_id)
    }
    fn set_link_entry(
        &mut self,
        link_id: [u8; TRUNCATED_HASHBYTES],
        entry: leviculum_core::storage_types::LinkEntry,
    ) {
        self.inner.set_link_entry(link_id, entry)
    }
    fn link_entries(
        &self,
    ) -> Vec<(
        [u8; TRUNCATED_HASHBYTES],
        leviculum_core::storage_types::LinkEntry,
    )> {
        self.inner.link_entries()
    }
    fn link_entry_count(&self) -> usize {
        self.inner.link_entry_count()
    }
    // Announce Table
    fn get_announce(
        &self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<&leviculum_core::storage_types::AnnounceEntry> {
        self.inner.get_announce(dest_hash)
    }
    fn get_announce_mut(
        &mut self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<&mut leviculum_core::storage_types::AnnounceEntry> {
        self.inner.get_announce_mut(dest_hash)
    }
    fn set_announce(
        &mut self,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        entry: leviculum_core::storage_types::AnnounceEntry,
    ) {
        self.inner.set_announce(dest_hash, entry)
    }
    fn remove_announce(
        &mut self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<leviculum_core::storage_types::AnnounceEntry> {
        self.inner.remove_announce(dest_hash)
    }
    fn announce_keys(&self) -> Vec<[u8; TRUNCATED_HASHBYTES]> {
        self.inner.announce_keys()
    }
    fn for_each_announce(
        &self,
        f: &mut dyn FnMut(
            &[u8; TRUNCATED_HASHBYTES],
            &leviculum_core::storage_types::AnnounceEntry,
        ),
    ) {
        self.inner.for_each_announce(f)
    }

    // Announce Cache
    fn get_announce_cache(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<&Vec<u8>> {
        self.inner.get_announce_cache(dest_hash)
    }
    fn set_announce_cache(&mut self, dest_hash: [u8; TRUNCATED_HASHBYTES], raw: Vec<u8>) {
        self.inner.set_announce_cache(dest_hash, raw)
    }
    fn announce_cache_keys(&self) -> Vec<[u8; TRUNCATED_HASHBYTES]> {
        self.inner.announce_cache_keys()
    }

    /// The `app_data` of the last announce this destination made in an
    /// earlier run (Codeberg #420), straight out of the known-destinations
    /// table this storage loaded at startup — the daemon's counterpart of
    /// Python reading `Identity.known_destinations[dest][3]`
    /// (`reference/Reticulum/RNS/Identity.py:162-172`).
    ///
    /// The table is also the live one, so this answers for a destination
    /// heard in THIS run as soon as a flush has folded it in; the recall
    /// prefers the announce cache anyway, which is the fresher of the two.
    fn recalled_app_data(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<&[u8]> {
        self.known_dest_entries
            .get(dest_hash)
            .and_then(|entry| entry.app_data.as_deref())
    }

    // Known-destination cache lifecycle (Codeberg #84)
    fn retain_known_dest(&mut self, dest: &[u8; TRUNCATED_HASHBYTES]) -> bool {
        self.inner.retain_known_dest(dest)
    }
    fn unretain_known_dest(&mut self, dest: &[u8; TRUNCATED_HASHBYTES], now_ms: u64) -> bool {
        self.inner.unretain_known_dest(dest, now_ms)
    }
    fn used_known_dest(&mut self, dest: &[u8; TRUNCATED_HASHBYTES], now_ms: u64) -> bool {
        self.inner.used_known_dest(dest, now_ms)
    }
    fn is_known_dest_retained(&self, dest: &[u8; TRUNCATED_HASHBYTES]) -> bool {
        self.inner.is_known_dest_retained(dest)
    }
    fn known_dest_last_used(&self, dest: &[u8; TRUNCATED_HASHBYTES]) -> Option<u64> {
        self.inner.known_dest_last_used(dest)
    }

    // Announce Rate
    fn get_announce_rate(
        &self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<&leviculum_core::storage_types::AnnounceRateEntry> {
        self.inner.get_announce_rate(dest_hash)
    }
    fn set_announce_rate(
        &mut self,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        entry: leviculum_core::storage_types::AnnounceRateEntry,
    ) {
        self.inner.set_announce_rate(dest_hash, entry)
    }
    fn record_announce_rate_timestamp(
        &mut self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
        now_ms: u64,
    ) {
        self.inner.record_announce_rate_timestamp(dest_hash, now_ms)
    }
    fn announce_rate_timestamps(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Vec<u64> {
        self.inner.announce_rate_timestamps(dest_hash)
    }

    // Receipts
    fn get_receipt(
        &self,
        hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<&leviculum_core::storage_types::PacketReceipt> {
        self.inner.get_receipt(hash)
    }
    fn set_receipt(
        &mut self,
        hash: [u8; TRUNCATED_HASHBYTES],
        receipt: leviculum_core::storage_types::PacketReceipt,
    ) {
        self.inner.set_receipt(hash, receipt)
    }
    // Path Requests
    fn get_path_request_time(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<u64> {
        self.inner.get_path_request_time(dest_hash)
    }
    fn set_path_request_time(&mut self, dest_hash: [u8; TRUNCATED_HASHBYTES], time_ms: u64) {
        self.inner.set_path_request_time(dest_hash, time_ms)
    }
    fn expire_path_requests(&mut self, now_ms: u64, max_age_ms: u64) {
        self.inner.expire_path_requests(now_ms, max_age_ms)
    }
    fn check_path_request_tag(&mut self, tag: &[u8; 32]) -> bool {
        self.inner.check_path_request_tag(tag)
    }

    // Known Identities
    fn get_identity(
        &self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<&leviculum_core::Identity> {
        self.inner.get_identity(dest_hash)
    }
    fn set_identity(
        &mut self,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        identity: leviculum_core::Identity,
    ) {
        self.inner.set_identity(dest_hash, identity);
        self.identities_dirty = true;
        self.identities_gen = self.identities_gen.wrapping_add(1);
        self.remembered_at
            .insert(dest_hash, (unix_timestamp_secs(), self.identities_gen));
        // Bounded by the identity table (order 1585): the stamps were
        // dropped only by the hourly flush's fold, so a node hearing the
        // network's announces held one for every identity of the hour,
        // 111 kB/min at 40 announces a second in the mailbox soak. A stamp
        // whose identity the table let go of is never folded, since the
        // fold reads the table; once the stamps reach twice the table's
        // ceiling those go, which keeps the work amortised.
        if self.remembered_at.len() > 2 * self.known_dest_cap.max(1) {
            let inner = &self.inner;
            self.remembered_at
                .retain(|hash, _| inner.get_identity(hash).is_some());
        }
    }

    // Cleanup
    fn expire_reverses(&mut self, now_ms: u64, timeout_ms: u64) -> usize {
        self.inner.expire_reverses(now_ms, timeout_ms)
    }
    fn remove_reverse_entries_for_interface(&mut self, iface_index: usize) {
        self.inner.remove_reverse_entries_for_interface(iface_index)
    }
    fn expire_receipts(
        &mut self,
        now_ms: u64,
    ) -> Vec<leviculum_core::storage_types::PacketReceipt> {
        self.inner.expire_receipts(now_ms)
    }
    fn expire_link_entries(
        &mut self,
        now_ms: u64,
        link_timeout_ms: u64,
    ) -> Vec<(
        [u8; TRUNCATED_HASHBYTES],
        leviculum_core::storage_types::LinkEntry,
    )> {
        self.inner.expire_link_entries(now_ms, link_timeout_ms)
    }
    fn clean_stale_path_metadata(&mut self) {
        self.inner.clean_stale_path_metadata()
    }
    fn clean_announce_cache(
        &mut self,
        local_destinations: &std::collections::BTreeSet<[u8; TRUNCATED_HASHBYTES]>,
        now_ms: u64,
    ) {
        self.inner.clean_announce_cache(local_destinations, now_ms)
    }
    fn remove_link_entries_for_interface(
        &mut self,
        iface_index: usize,
    ) -> Vec<(
        [u8; TRUNCATED_HASHBYTES],
        leviculum_core::storage_types::LinkEntry,
    )> {
        self.inner.remove_link_entries_for_interface(iface_index)
    }
    fn remove_paths_for_interface(&mut self, iface_index: usize) -> Vec<[u8; TRUNCATED_HASHBYTES]> {
        self.inner.remove_paths_for_interface(iface_index)
    }

    // Deadlines
    fn earliest_receipt_deadline(&self) -> Option<u64> {
        self.inner.earliest_receipt_deadline()
    }
    fn earliest_link_deadline(&self, link_timeout_ms: u64) -> Option<u64> {
        self.inner.earliest_link_deadline(link_timeout_ms)
    }

    // Flush (persist to disk)
    //
    // The synchronous entry, for a caller with no runtime: all three phases
    // run back-to-back on the caller's thread, under whatever lock it holds.
    // The driver never calls it: the event loop and `stop()` both run
    // `FlushSnapshot::write` on the blocking pool between the two
    // lock-holding phases (leviculum#44, 698).
    fn flush(&mut self) {
        if let Some(mut snapshot) = self.take_flush_snapshot() {
            while !self.collect_flush_slice(&mut snapshot) {}
            drop(self.finish_flush(snapshot.write()));
        }
    }

    // Diagnostics
    /// The inner census with this wrapper's own collections substituted in
    /// (Codeberg #174).
    ///
    /// Three of these rows would otherwise be wrong on a daemon. The two
    /// dedup generations are *not* the inner `MemoryStorage`'s: `FileStorage`
    /// overrides `add_packet_hash` and keeps its own `HashSet`s with its own
    /// cap, so the inner ones sit permanently at zero — reporting them would
    /// state that the largest structure in the daemon is empty. And
    /// `known_dest_entries` exists only here, so the inner census cannot know
    /// about it at all.
    ///
    /// Everything else is delegated, which keeps this wrapper from having to
    /// be edited when a collection is added to `MemoryStorage`.
    fn collection_counts(&self) -> Vec<CollectionCount> {
        // Same rotation rule as MemoryStorage: a generation rotates once it
        // passes half the cap, so half the cap is what it is held to.
        let generation_cap = self.packet_hash_cap / 2;
        let mut counts: Vec<CollectionCount> = self
            .inner
            .collection_counts()
            .into_iter()
            .map(|row| match row.name {
                "packet_cache" => CollectionCount::bounded(
                    "packet_cache",
                    self.packet_cache.len(),
                    generation_cap,
                ),
                "packet_cache_prev" => CollectionCount::bounded(
                    "packet_cache_prev",
                    self.packet_cache_prev.len(),
                    generation_cap,
                ),
                _ => row,
            })
            .collect();
        // Both are bounded since order 1585, and the census says so with
        // the rule's own figures (order 1586): memory keeps the newest
        // `known_dest_cap` known destinations at load and after every
        // flush, and the stamps go once they pass twice that.
        counts.push(CollectionCount::bounded(
            "known_dest_entries",
            self.known_dest_entries.len(),
            self.known_dest_cap,
        ));
        counts.push(CollectionCount::bounded(
            "remembered_at",
            self.remembered_at.len(),
            2 * self.known_dest_cap.max(1),
        ));
        counts
    }

    fn diagnostic_dump(&self) -> (String, u64) {
        use std::fmt::Write;
        let mut s = String::new();
        let mut total = 0u64;

        // packet_cache: HashSet<[u8; 32]>, 1.5x overhead
        let n = self.packet_cache.len();
        let raw = (n * 32) as u64;
        let est = raw * 3 / 2;
        total += est;
        let _ = writeln!(
            s,
            "packet_cache: {} entries, raw {} bytes, estimated {} bytes (HashSet 1.5x)",
            n, raw, est
        );

        // packet_cache_prev: HashSet<[u8; 32]>, 1.5x
        let n = self.packet_cache_prev.len();
        let raw = (n * 32) as u64;
        let est = raw * 3 / 2;
        total += est;
        let _ = writeln!(
            s,
            "packet_cache_prev: {} entries, raw {} bytes, estimated {} bytes (HashSet 1.5x)",
            n, raw, est
        );

        // known_dest_entries: BTreeMap<[u8; 16], KnownDestEntry>, 1.5x.
        // Held only here, so the inner dump cannot account for it: the
        // identity plus its announce hash and app data, per known
        // destination.
        //
        // Priced by `size_of` plus the heap the entry actually holds, the
        // same rule the inner dump follows: the public key is stored
        // inline and the two Vec headers are not free, so spelling the
        // fixed part out by hand under-reported the largest table that
        // only ever grows (Codeberg #421).
        let n = self.known_dest_entries.len();
        let raw: u64 = self
            .known_dest_entries
            .values()
            .map(|e| {
                (TRUNCATED_HASHBYTES
                    + std::mem::size_of::<KnownDestEntry>()
                    + e.packet_hash.capacity()
                    + e.app_data.as_ref().map_or(0, |d| d.capacity())) as u64
            })
            .sum();
        let est = raw * 3 / 2;
        total += est;
        let _ = writeln!(
            s,
            "known_dest_entries: {} entries, raw {} bytes, estimated {} bytes (BTreeMap 1.5x)",
            n, raw, est
        );

        // remembered_at: BTreeMap<[u8; 16], (f64, u64)>, 1.5x. Only the
        // identities remembered since the last flush.
        let n = self.remembered_at.len();
        let raw = (n * (TRUNCATED_HASHBYTES + std::mem::size_of::<(f64, u64)>())) as u64;
        let est = raw * 3 / 2;
        total += est;
        let _ = writeln!(
            s,
            "remembered_at: {} entries, raw {} bytes, estimated {} bytes (BTreeMap 1.5x)",
            n, raw, est
        );

        // Delegate remaining collections to inner MemoryStorage
        let (s2, total2) = self.inner.diagnostic_dump_non_packet_cache();
        s.push_str(&s2);
        total += total2;

        (s, total)
    }

    // Known Ratchets (write-through to disk)
    fn get_known_ratchet(
        &self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<[u8; leviculum_core::constants::RATCHET_SIZE]> {
        self.inner.get_known_ratchet(dest_hash)
    }
    fn remember_known_ratchet(
        &mut self,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        ratchet: [u8; leviculum_core::constants::RATCHET_SIZE],
        received_at_ms: u64,
    ) {
        self.inner
            .remember_known_ratchet(dest_hash, ratchet, received_at_ms);

        // Write-through to disk via ratchet store
        let received_secs = mono_to_wallclock_secs(received_at_ms, self.mono_offset_ms);
        let entry = leviculum_core::ratchet_store::KnownRatchetEntry {
            ratchet,
            received_at_secs: received_secs,
        };
        if let Err(e) = self.ratchet_store.save_known_ratchet(&dest_hash, &entry) {
            tracing::warn!("Failed to persist known ratchet: {e}");
        }
    }
    fn expire_known_ratchets(&mut self, now_ms: u64, expiry_ms: u64) -> usize {
        // Collect hashes that will be expired (before memory expiry removes them)
        let expired_hashes: Vec<[u8; TRUNCATED_HASHBYTES]> = self
            .inner
            .known_ratchet_iter()
            .filter(|(_, (_, received_at))| now_ms.saturating_sub(*received_at) >= expiry_ms)
            .map(|(hash, _)| *hash)
            .collect();

        let count = self.inner.expire_known_ratchets(now_ms, expiry_ms);

        // Delete corresponding files from disk
        for hash in &expired_hashes {
            self.ratchet_store.delete_known_ratchet(hash);
        }

        count
    }

    // Local Client Destinations
    fn add_local_client_dest(
        &mut self,
        iface_id: usize,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
    ) -> bool {
        self.inner.add_local_client_dest(iface_id, dest_hash)
    }
    fn remove_local_client_dests(&mut self, iface_id: usize) {
        self.inner.remove_local_client_dests(iface_id)
    }
    // Local Client Known Destinations
    fn set_local_client_known_dest(
        &mut self,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        last_seen_ms: u64,
    ) {
        self.inner
            .set_local_client_known_dest(dest_hash, last_seen_ms)
    }
    fn local_client_known_dest_hashes(&self) -> Vec<[u8; TRUNCATED_HASHBYTES]> {
        self.inner.local_client_known_dest_hashes()
    }
    fn has_local_client_known_dest(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> bool {
        leviculum_core::traits::Storage::has_local_client_known_dest(&self.inner, dest_hash)
    }
    fn expire_local_client_known_dests(&mut self, now_ms: u64, expiry_ms: u64) -> usize {
        self.inner
            .expire_local_client_known_dests(now_ms, expiry_ms)
    }

    // Discovery Path Requests
    fn set_discovery_path_request(
        &mut self,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        requesting_interface: usize,
        timeout_ms: u64,
    ) {
        self.inner
            .set_discovery_path_request(dest_hash, requesting_interface, timeout_ms);
    }

    fn get_discovery_path_request(
        &self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<(usize, u64)> {
        self.inner.get_discovery_path_request(dest_hash)
    }

    fn remove_discovery_path_request(&mut self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) {
        self.inner.remove_discovery_path_request(dest_hash);
    }

    fn expire_discovery_path_requests(&mut self, now_ms: u64) -> usize {
        self.inner.expire_discovery_path_requests(now_ms)
    }

    fn discovery_path_request_dest_hashes(&self) -> Vec<[u8; TRUNCATED_HASHBYTES]> {
        self.inner.discovery_path_request_dest_hashes()
    }

    // Sender-Side Ratchet Keys (write-through to disk)
    fn store_dest_ratchet_keys(
        &mut self,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        serialized: Vec<u8>,
    ) {
        // Write-through to disk via ratchet store
        if let Err(e) = self
            .ratchet_store
            .save_dest_ratchet_keys(&dest_hash, &serialized)
        {
            tracing::warn!("Failed to persist ratchet keys: {e}");
        }
        self.inner.store_dest_ratchet_keys(dest_hash, serialized)
    }
    fn load_dest_ratchet_keys(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<Vec<u8>> {
        self.inner.load_dest_ratchet_keys(dest_hash)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Order 1675: a key the tool cannot inspect or narrow names its path.
    /// Before, `lnpath` on a host with another user's `/etc/reticulum`
    /// printed "failed to load identity: Operation not permitted" and no
    /// file. A missing file stands in for the EPERM: same `?`, same wrap.
    #[test]
    fn narrow_secret_mode_errors_name_the_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("transport_identity");
        let err = narrow_secret_mode(&path).expect_err("no such file");
        assert!(
            err.to_string().contains(&path.display().to_string()),
            "{err}"
        );
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    /// Order 1972: the mailbox move-in's writer replaces the file whole and
    /// leaves no temp file behind; into a directory that is gone it fails
    /// and leaves nothing either.
    #[test]
    fn atomic_write_durable_replaces_the_file_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("known_destinations");
        std::fs::write(&path, vec![0xAA; 4096]).expect("old file");
        atomic_write_durable(&path, b"new").expect("written");
        assert_eq!(std::fs::read(&path).expect("read back"), b"new");
        assert!(!path.with_extension("tmp").exists(), "no temp file left");

        let gone = dir.path().join("gone").join("known_destinations");
        assert!(atomic_write_durable(&gone, b"new").is_err());
        assert!(!gone.exists() && !gone.with_extension("tmp").exists());
    }

    use crate::file_ratchet_store::{RATCHETKEYS_DIR, RATCHETS_DIR};
    use crate::known_destinations::{
        decode_known_destinations, disk_only_entry_is_kept, encode_known_destinations,
        write_known_destination, write_known_destinations_header, KNOWN_DESTINATIONS_FILE,
    };
    use crate::packet_hashlist::{encode_packet_hashlist, PACKET_HASHLIST_FILE};

    /// A storage in a directory of its own, with that directory; hold the
    /// second for as long as the first. Until 730 every caller shared one
    /// `reticulum_test_<pid>` directory, which outlived the run.
    fn temp_storage() -> (Storage, tempfile::TempDir) {
        let path = tempfile::Builder::new()
            .prefix("reticulum_test_")
            .tempdir()
            .unwrap();
        (Storage::new(&path).unwrap(), path)
    }

    /// Codeberg #336: the names come off the filesystem, so `hex_decode`
    /// reads bytes. The old body sliced the `&str` at even byte offsets,
    /// which panics whenever a character straddles one — and an emoji is
    /// four bytes, so the length check waved it through first.
    #[test]
    fn hex_decode_survives_a_name_it_cannot_interpret() {
        assert_eq!(hex_decode("a7b2"), Some(vec![0xa7, 0xb2]));
        assert_eq!(hex_decode("A7B2"), Some(vec![0xa7, 0xb2]));

        // Four bytes, even length, and every slice boundary inside the
        // character: this is the input that took the node down.
        assert_eq!(hex_decode("\u{1F600}"), None);
        assert_eq!(hex_decode("ä"), None);
        assert_eq!(hex_decode("abc"), None);
        // from_str_radix accepted a sign, so "+f" used to decode to 0x0f
        // and name a key nothing wrote.
        assert_eq!(hex_decode("+f"), None);
    }

    #[test]
    fn test_raw_storage() {
        let (storage, _dir) = temp_storage();

        storage.write_raw("test", "data.bin", b"hello").unwrap();
        let data = storage.read_raw("test", "data.bin").unwrap();
        assert_eq!(data, b"hello");

        // Cleanup
        storage.delete("test", "data.bin").unwrap();
    }

    #[test]
    fn test_serialized_storage() {
        let (storage, _dir) = temp_storage();

        let value = vec![1u32, 2, 3, 4, 5];
        storage.write("test", "numbers.mp", &value).unwrap();

        let loaded: Vec<u32> = storage.read("test", "numbers.mp").unwrap();
        assert_eq!(loaded, value);

        // Cleanup
        storage.delete("test", "numbers.mp").unwrap();
    }

    #[test]
    fn test_exists() {
        let (storage, _dir) = temp_storage();

        assert!(!storage.exists("test", "nonexistent"));

        storage.write_raw("test", "exists.bin", b"data").unwrap();
        assert!(storage.exists("test", "exists.bin"));

        // Cleanup
        storage.delete("test", "exists.bin").unwrap();
    }

    #[test]
    fn test_root_storage() {
        let (storage, _dir) = temp_storage();

        storage.write_root("root_data.bin", b"root_hello").unwrap();
        let data = storage.read_root("root_data.bin").unwrap();
        assert_eq!(data, b"root_hello");

        // Verify file is directly in base path, not in a subdirectory
        let expected_path = storage.base_path.join("root_data.bin");
        assert!(expected_path.exists());

        // Cleanup
        std::fs::remove_file(expected_path).unwrap();
    }

    #[test]
    fn test_read_root_missing_file() {
        let (storage, _dir) = temp_storage();
        let result = storage.read_root("nonexistent");
        assert!(result.is_err());
    }

    #[test]
    fn test_runtime_storage_delegates_to_inner() {
        use leviculum_core::traits::Storage as CoreStorage;

        let (mut storage, _dir) = temp_storage();

        // Verify packet hash dedup works (was no-op before this commit)
        let hash = [0x42u8; 32];
        assert!(!CoreStorage::has_packet_hash(&storage, &hash));
        CoreStorage::add_packet_hash(&mut storage, hash);
        assert!(CoreStorage::has_packet_hash(&storage, &hash));

        // Verify path table works
        let dest = [0x01u8; TRUNCATED_HASHBYTES];
        assert!(CoreStorage::get_path(&storage, &dest).is_none());
        CoreStorage::set_path(
            &mut storage,
            dest,
            leviculum_core::storage_types::PathEntry {
                hops: 2,
                expires_ms: 5000,
                interface_index: 0,
                random_blobs: Vec::new(),
                next_hop: None,
                via_peer: None,
            },
        );
        assert_eq!(CoreStorage::get_path(&storage, &dest).unwrap().hops, 2);
        assert_eq!(CoreStorage::path_count(&storage), 1);

        // Verify identity storage works
        let id = Identity::generate(&mut rand_core::OsRng);
        let id_hash = [0x02u8; TRUNCATED_HASHBYTES];
        CoreStorage::set_identity(&mut storage, id_hash, id);
        assert!(CoreStorage::get_identity(&storage, &id_hash).is_some());
    }

    #[test]
    fn test_flush_persists_identities() {
        use leviculum_core::traits::Storage as CoreStorage;

        let path = tempfile::Builder::new()
            .prefix("reticulum_test_flush_id_")
            .tempdir()
            .unwrap();

        // Create storage, add identity, flush
        {
            let mut storage = Storage::new(&path).unwrap();
            let id = Identity::generate(&mut rand_core::OsRng);
            CoreStorage::set_identity(&mut storage, [0xAA; TRUNCATED_HASHBYTES], id);
            CoreStorage::flush(&mut storage);
        }

        // Re-open storage, identity should be loaded from disk
        {
            let storage = Storage::new(&path).unwrap();
            assert!(
                CoreStorage::get_identity(&storage, &[0xAA; TRUNCATED_HASHBYTES]).is_some(),
                "identity should persist across restarts"
            );
        }
    }

    #[test]
    fn test_flush_persists_packet_hashes() {
        use leviculum_core::traits::Storage as CoreStorage;

        let path = tempfile::Builder::new()
            .prefix("reticulum_test_flush_hash_")
            .tempdir()
            .unwrap();

        let hash = [0xBB; 32];

        // Create storage, add hash, flush
        {
            let mut storage = Storage::new(&path).unwrap();
            CoreStorage::add_packet_hash(&mut storage, hash);
            CoreStorage::flush(&mut storage);
        }

        // Re-open storage, hash should be loaded from disk
        {
            let storage = Storage::new(&path).unwrap();
            assert!(
                CoreStorage::has_packet_hash(&storage, &hash),
                "packet hash should persist across restarts"
            );
        }
    }

    #[test]
    fn test_flush_merges_with_disk() {
        use leviculum_core::traits::Storage as CoreStorage;

        let path = tempfile::Builder::new()
            .prefix("reticulum_test_flush_merge_")
            .tempdir()
            .unwrap();

        // Create storage with identity A, flush
        let id_a = Identity::generate(&mut rand_core::OsRng);
        {
            let mut storage = Storage::new(&path).unwrap();
            CoreStorage::set_identity(&mut storage, [0x01; TRUNCATED_HASHBYTES], id_a);
            CoreStorage::flush(&mut storage);
        }

        // Create new storage, add identity B (not A), flush
        // A should be preserved from disk
        let id_b = Identity::generate(&mut rand_core::OsRng);
        {
            let mut storage = Storage::new(&path).unwrap();
            // A was loaded from disk
            assert!(CoreStorage::get_identity(&storage, &[0x01; TRUNCATED_HASHBYTES]).is_some());
            CoreStorage::set_identity(&mut storage, [0x02; TRUNCATED_HASHBYTES], id_b);
            CoreStorage::flush(&mut storage);
        }

        // Re-open: both A and B should be present
        {
            let storage = Storage::new(&path).unwrap();
            assert!(CoreStorage::get_identity(&storage, &[0x01; TRUNCATED_HASHBYTES]).is_some());
            assert!(CoreStorage::get_identity(&storage, &[0x02; TRUNCATED_HASHBYTES]).is_some());
        }
    }

    /// L-0039: the storage directory holds `transport_identity` and the
    /// ratchet keys, so a directory the store creates is owner-only. One that
    /// already exists keeps its mode.
    #[cfg(unix)]
    #[test]
    fn a_storage_dir_the_store_creates_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let parent = tempfile::tempdir().unwrap();
        let path = parent.path().join("storage");
        Storage::new(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        println!("{}: mode {mode:o}", path.display());
        assert_eq!(mode, 0o700);
    }

    #[test]
    fn test_new_storage_loads_persistent_data() {
        let path = tempfile::Builder::new()
            .prefix("reticulum_test_autoload_")
            .tempdir()
            .unwrap();

        // Manually write a known_destinations file and packet_hashlist

        // Write a known_destinations file with one entry
        let id = Identity::generate(&mut rand_core::OsRng);
        let mut entries = BTreeMap::new();
        entries.insert(
            [0xCC; TRUNCATED_HASHBYTES],
            KnownDestEntry {
                timestamp: 1708300000.0,
                packet_hash: vec![0; 32],
                public_key: id.public_key_bytes(),
                app_data: None,
                use_state: KnownDestUseState::default(),
            },
        );
        let encoded = encode_known_destinations(&entries).unwrap();
        std::fs::write(path.path().join(KNOWN_DESTINATIONS_FILE), &encoded).unwrap();

        // Write a packet_hashlist with one hash
        let hash = [0xDD; 32];
        let hashes = [hash];
        let (encoded, _) = encode_packet_hashlist(hashes.iter()).unwrap();
        std::fs::write(path.path().join(PACKET_HASHLIST_FILE), &encoded).unwrap();

        // Create storage, should load both automatically
        let storage = Storage::new(&path).unwrap();

        use leviculum_core::traits::Storage as CoreStorage;
        assert!(
            CoreStorage::get_identity(&storage, &[0xCC; TRUNCATED_HASHBYTES]).is_some(),
            "should auto-load identity from known_destinations"
        );
        assert!(
            CoreStorage::has_packet_hash(&storage, &hash),
            "should auto-load packet hash from packet_hashlist"
        );
    }

    /// Codeberg #420: the known-destinations file must carry what a
    /// destination said about itself in the field Python reads for it —
    /// entry index 3, `Identity.recall_app_data`
    /// (`reference/Reticulum/RNS/Identity.py:162-172`), written by
    /// `remember` from the validated announce (`:598`).
    ///
    /// Before this, a destination learned at runtime was written with
    /// `app_data` nil, so the file said "this destination announced nothing
    /// about itself" — to our own next start and to an `rnsd` sharing the
    /// storage directory alike.
    #[test]
    fn test_flush_writes_the_announced_app_data_of_a_runtime_destination() {
        use leviculum_core::traits::Storage as CoreStorage;
        use leviculum_core::{Destination, DestinationType, Direction};

        let path = tempfile::Builder::new()
            .prefix("reticulum_test_flush_appdata_")
            .tempdir()
            .unwrap();

        // The state a validated announce leaves behind in storage: the
        // identity in the runtime table, the raw packet in the announce cache.
        let mut destination = Destination::new(
            Some(crate::generate_identity()),
            Direction::In,
            DestinationType::Single,
            "lxmf",
            &["propagation"],
        )
        .expect("a propagation destination");
        let dest_hash = *destination.hash().as_bytes();
        let identity = destination
            .identity()
            .expect("the destination carries its identity")
            .clone();
        let app_data = b"\x93\xc2\xce\x6a\xb1\xb4\x91".to_vec();
        let packet = destination
            .announce(Some(&app_data), &mut rand_core::OsRng, 0, 1_700_000_000)
            .expect("announce packet");
        let mut raw = vec![0u8; 600];
        let len = packet.pack(&mut raw).expect("pack the announce");
        raw.truncate(len);

        {
            let mut storage = Storage::new(&path).unwrap();
            CoreStorage::set_identity(&mut storage, dest_hash, identity);
            CoreStorage::set_announce_cache(&mut storage, dest_hash, raw);
            CoreStorage::flush(&mut storage);
        }

        let bytes =
            std::fs::read(path.path().join(KNOWN_DESTINATIONS_FILE)).expect("the file was written");
        let entries = decode_known_destinations(&bytes).expect("decodes as Python would");
        let entry = entries
            .get(&dest_hash)
            .expect("the destination was written");
        assert_eq!(
            entry.app_data.as_deref(),
            Some(app_data.as_slice()),
            "the file must carry the announced app_data, not nil"
        );

        // And the storage that reads that file answers the recall with it.
        let storage = Storage::new(&path).unwrap();
        assert_eq!(
            CoreStorage::recalled_app_data(&storage, &dest_hash),
            Some(app_data.as_slice()),
            "a restarted node must recall what the destination announced"
        );
    }

    /// Order 1585: memory keeps the newest `identity_cap` known
    /// destinations, at load and after every flush. Order 1749: the file
    /// keeps what memory holds and, of the rest, what the reference's cull
    /// keeps: here the pinned one, not the never-used one silent since 1970.
    #[test]
    fn memory_keeps_the_newest_known_destinations_and_the_file_what_the_cull_keeps() {
        use leviculum_core::traits::Storage as CoreStorage;

        let path = tempfile::tempdir().unwrap();
        let caps = TableCaps {
            identity_cap: 3,
            ..TableCaps::desktop()
        };
        let entry = |at: f64| KnownDestEntry {
            timestamp: at,
            packet_hash: vec![0; PACKET_HASH_LEN],
            public_key: Identity::generate(&mut rand_core::OsRng).public_key_bytes(),
            app_data: None,
            use_state: KnownDestUseState::default(),
        };
        {
            let mut storage = Storage::new_with_caps(&path, TableCaps::desktop()).unwrap();
            for n in 0..5u8 {
                let mut e = entry(1000.0 + f64::from(n));
                if n == 0 {
                    e.use_state = KnownDestUseState::Retained;
                }
                Arc::make_mut(&mut storage.known_dest_entries).insert([n; TRUNCATED_HASHBYTES], e);
            }
            storage.identities_dirty = true;
            CoreStorage::flush(&mut storage);
        }
        let mut storage = Storage::new_with_caps(&path, caps).unwrap();
        let kept: Vec<u8> = storage.known_dest_entries.keys().map(|k| k[0]).collect();
        assert_eq!(kept, [2, 3, 4], "the three newest stay in memory");
        // Three fresh identities in a run, then a flush: still three.
        for n in 10..13u8 {
            CoreStorage::set_identity(
                &mut storage,
                [n; TRUNCATED_HASHBYTES],
                Identity::generate(&mut rand_core::OsRng),
            );
        }
        CoreStorage::flush(&mut storage);
        assert_eq!(storage.known_dest_entries.len(), 3);
        let kept: Vec<u8> = storage.known_dest_entries.keys().map(|k| k[0]).collect();
        assert_eq!(kept, [10, 11, 12], "the fresh ones replace the old");
        // The file: the six the flush held (memory let go of three of them
        // after the write), and the pinned one only the file had.
        let on_disk = FileKnownDestinationsStore::new(path.path())
            .load_all()
            .unwrap();
        let on_disk: Vec<u8> = on_disk.keys().map(|k| k[0]).collect();
        assert_eq!(
            on_disk,
            [0, 2, 3, 4, 10, 11, 12],
            "the pinned entry stays, the stale never-used one goes"
        );
    }

    /// Order 1585: the remember stamps are held to what the identity
    /// table still holds, not to an hour of announces.
    #[test]
    fn remember_stamps_are_held_to_the_identity_table() {
        use leviculum_core::traits::Storage as CoreStorage;

        let path = tempfile::tempdir().unwrap();
        let caps = TableCaps {
            identity_cap: 3,
            ..TableCaps::desktop()
        };
        let mut storage = Storage::new_with_caps(&path, caps).unwrap();
        for n in 0..50u8 {
            CoreStorage::set_identity(
                &mut storage,
                [n; TRUNCATED_HASHBYTES],
                Identity::generate(&mut rand_core::OsRng),
            );
        }
        assert!(
            storage.remembered_at.len() <= 6,
            "{} stamps for a table of 3",
            storage.remembered_at.len()
        );
        // The newest identity keeps its stamp for the fold.
        assert!(storage
            .remembered_at
            .contains_key(&[49; TRUNCATED_HASHBYTES]));
    }

    #[test]
    fn newest_known_destinations_keeps_ties_up_to_the_cap() {
        let entry = |at: f64| KnownDestEntry {
            timestamp: at,
            packet_hash: vec![0; PACKET_HASH_LEN],
            public_key: [0; 64],
            app_data: None,
            use_state: KnownDestUseState::default(),
        };
        let table: KnownDestTable = (0..6u8)
            .map(|n| {
                (
                    [n; TRUNCATED_HASHBYTES],
                    entry(if n < 4 { 5.0 } else { 9.0 }),
                )
            })
            .collect();
        assert_eq!(newest_known_destinations(table.clone(), 3).len(), 3);
        assert_eq!(newest_known_destinations(table.clone(), 6).len(), 6);
        assert_eq!(newest_known_destinations(table, 0).len(), 0);
    }

    #[test]
    fn test_flush_updates_timestamp_on_existing_entry() {
        use leviculum_core::traits::Storage as CoreStorage;

        let path = tempfile::Builder::new()
            .prefix("reticulum_test_flush_ts_")
            .tempdir()
            .unwrap();

        let dest_hash = [0xEE; TRUNCATED_HASHBYTES];
        let id = Identity::generate(&mut rand_core::OsRng);
        let app_data = Some(b"test_app_data".to_vec());

        // Create storage, seed a known_dest_entry with old timestamp and app_data,
        // add the identity to runtime, flush
        {
            let mut storage = Storage::new(&path).unwrap();

            // Manually insert an old entry with app_data (simulates a previous flush
            // or disk load)
            Arc::make_mut(&mut storage.known_dest_entries).insert(
                dest_hash,
                KnownDestEntry {
                    timestamp: 1000.0,
                    packet_hash: vec![0xAB; PACKET_HASH_LEN],
                    public_key: id.public_key_bytes(),
                    app_data: app_data.clone(),
                    use_state: KnownDestUseState::default(),
                },
            );

            // Add the same identity to runtime storage (simulates a fresh announce)
            CoreStorage::set_identity(&mut storage, dest_hash, id);

            // Flush, should update timestamp but preserve app_data and packet_hash
            CoreStorage::flush(&mut storage);
        }

        // Re-open and verify the timestamp was updated
        {
            let storage = Storage::new(&path).unwrap();
            let entry = storage.known_dest_entries.get(&dest_hash);
            assert!(entry.is_some(), "entry should exist after flush");
            let entry = entry.unwrap();

            // Timestamp should be much larger than the old value of 1000.0
            assert!(
                entry.timestamp > 1_000_000.0,
                "timestamp should be updated to current time, got {}",
                entry.timestamp
            );

            // app_data should be preserved (not overwritten with None)
            assert_eq!(
                entry.app_data, app_data,
                "app_data should be preserved across flush"
            );

            // packet_hash should be preserved (not overwritten with zeros)
            assert_eq!(
                entry.packet_hash,
                vec![0xAB; PACKET_HASH_LEN],
                "packet_hash should be preserved across flush"
            );
        }
    }

    // Three-phase flush (leviculum#44)

    /// Phase 1b to the end, as the shutdown flush runs it.
    fn collect_all(storage: &Storage, snapshot: &mut FlushSnapshot) {
        while !storage.collect_flush_slice(snapshot) {}
    }

    /// Codeberg #462: the fold writes the remember time, never the flush
    /// time. An identity remembered since the last fold takes its stamp, one
    /// that was not keeps the time its entry holds, and the flush time is
    /// only the fallback for an identity with neither.
    #[test]
    fn the_fold_keeps_the_announce_time_not_the_flush_time() {
        const ANNOUNCED_LONG_AGO: f64 = 1_700_000_000.0;
        const REMEMBERED: f64 = 1_790_000_000.0;
        const FLUSHED: f64 = 1_799_000_000.0;
        let runtime = |hash: u8, remembered_at: Option<f64>| RuntimeIdentity {
            hash: [hash; TRUNCATED_HASHBYTES],
            public_key: Identity::generate(&mut rand_core::OsRng).public_key_bytes(),
            announce: None,
            remembered_at,
        };
        let entry = || KnownDestEntry {
            timestamp: ANNOUNCED_LONG_AGO,
            packet_hash: vec![0x5A; PACKET_HASH_LEN],
            public_key: [0u8; IDENTITY_KEY_SIZE],
            app_data: None,
            use_state: KnownDestUseState::default(),
        };
        let mut table = KnownDestTable::new();
        table.insert([0x01; TRUNCATED_HASHBYTES], entry());
        table.insert([0x02; TRUNCATED_HASHBYTES], entry());

        let folded = fold_runtime_identities(
            &table,
            vec![
                runtime(0x01, None),
                runtime(0x02, Some(REMEMBERED)),
                runtime(0x03, Some(REMEMBERED)),
                runtime(0x04, None),
            ],
            FLUSHED,
        );

        let at = |hash: u8| folded[&[hash; TRUNCATED_HASHBYTES]].timestamp;
        assert_eq!(at(0x01), ANNOUNCED_LONG_AGO, "no new announce, no new time");
        assert_eq!(at(0x02), REMEMBERED, "a new announce moves the time to it");
        assert_eq!(at(0x03), REMEMBERED, "a new entry starts at its announce");
        assert_eq!(at(0x04), FLUSHED, "the flush time is the fallback only");
        assert_eq!(
            folded[&[0x02; TRUNCATED_HASHBYTES]].packet_hash,
            vec![0x5A; PACKET_HASH_LEN],
            "the fold still leaves the packet hash alone"
        );
    }

    /// Codeberg #462 through the three phases: a stamp the fold took leaves
    /// `remembered_at`, the table keeps the time across the next flush, and a
    /// remember that lands while a flush is writing stays for the next one.
    #[test]
    fn a_remember_stamp_outlives_the_flush_that_wrote_it_only_in_the_table() {
        let dir = tempfile::tempdir().unwrap();
        let mut storage = Storage::new(dir.path()).unwrap();
        let first = [0x01; TRUNCATED_HASHBYTES];
        CoreStorage::set_identity(
            &mut storage,
            first,
            Identity::generate(&mut rand_core::OsRng),
        );
        let stamped = storage.remembered_at[&first].0;
        CoreStorage::flush(&mut storage);
        assert!(storage.remembered_at.is_empty(), "the fold took the stamp");
        assert_eq!(storage.known_dest_entries[&first].timestamp, stamped);

        // A later flush, dirtied by someone else, leaves the first alone.
        CoreStorage::set_identity(
            &mut storage,
            [0x02; TRUNCATED_HASHBYTES],
            Identity::generate(&mut rand_core::OsRng),
        );
        CoreStorage::flush(&mut storage);
        assert_eq!(
            storage.known_dest_entries[&first].timestamp, stamped,
            "a flush is not an announce"
        );

        // Remembered again while a flush writes: that stamp is newer than
        // the flush and must survive it.
        CoreStorage::set_identity(
            &mut storage,
            [0x03; TRUNCATED_HASHBYTES],
            Identity::generate(&mut rand_core::OsRng),
        );
        let mut snapshot = storage.take_flush_snapshot().expect("dirty");
        collect_all(&storage, &mut snapshot);
        CoreStorage::set_identity(
            &mut storage,
            first,
            Identity::generate(&mut rand_core::OsRng),
        );
        let again = storage.remembered_at[&first].0;
        drop(storage.finish_flush(snapshot.write()));
        assert_eq!(
            storage.remembered_at.keys().collect::<Vec<_>>(),
            vec![&first],
            "only the remember after the flush opened is still owed"
        );
        CoreStorage::flush(&mut storage);
        assert_eq!(storage.known_dest_entries[&first].timestamp, again);
        assert!(storage.remembered_at.is_empty());
    }

    #[test]
    fn test_take_flush_snapshot_defers_dirty_clear() {
        let path = tempfile::Builder::new()
            .prefix("reticulum_test_snap_defer_")
            .tempdir()
            .unwrap();

        let mut storage = Storage::new(&path).unwrap();
        let id = Identity::generate(&mut rand_core::OsRng);
        CoreStorage::set_identity(&mut storage, [0xA1; TRUNCATED_HASHBYTES], id);

        let mut snapshot = storage
            .take_flush_snapshot()
            .expect("dirty storage must snapshot");
        collect_all(&storage, &mut snapshot);
        assert!(
            storage.identities_dirty,
            "the snapshot must not clear the dirty flag; only finish_flush may"
        );

        drop(storage.finish_flush(snapshot.write()));
        assert!(
            !storage.identities_dirty,
            "an undisturbed write must clear the dirty flag"
        );

        let bytes = std::fs::read(path.path().join(KNOWN_DESTINATIONS_FILE)).unwrap();
        let entries = decode_known_destinations(&bytes).unwrap();
        assert!(
            entries.contains_key(&[0xA1; TRUNCATED_HASHBYTES]),
            "the snapshotted identity must land on disk"
        );
    }

    #[test]
    fn test_dirtied_mid_write_stays_dirty() {
        let path = tempfile::Builder::new()
            .prefix("reticulum_test_snap_gen_")
            .tempdir()
            .unwrap();

        let mut storage = Storage::new(&path).unwrap();
        let id_a = Identity::generate(&mut rand_core::OsRng);
        CoreStorage::set_identity(&mut storage, [0x01; TRUNCATED_HASHBYTES], id_a);
        CoreStorage::add_packet_hash(&mut storage, [0x0A; 32]);

        let mut snapshot = storage.take_flush_snapshot().unwrap();
        collect_all(&storage, &mut snapshot);

        // Dirtied between snapshot and finish: both generations bump, so the
        // finished write must not clear either flag.
        let id_b = Identity::generate(&mut rand_core::OsRng);
        CoreStorage::set_identity(&mut storage, [0x02; TRUNCATED_HASHBYTES], id_b);
        CoreStorage::add_packet_hash(&mut storage, [0x0B; 32]);

        drop(storage.finish_flush(snapshot.write()));
        assert!(
            storage.identities_dirty,
            "identity added mid-write must stay dirty for the next interval"
        );
        assert!(
            storage.packet_hashes_dirty,
            "packet hash added mid-write must stay dirty for the next interval"
        );

        // The next snapshot carries both: the flushed identity in the table
        // the first flush folded it into, the mid-write one as a runtime
        // identity still to fold.
        let mut second = storage.take_flush_snapshot().unwrap();
        collect_all(&storage, &mut second);
        let identities = second.identities.as_ref().unwrap();
        assert!(identities.table.contains_key(&[0x01; TRUNCATED_HASHBYTES]));
        assert!(identities
            .runtime
            .iter()
            .any(|r| r.hash == [0x02; TRUNCATED_HASHBYTES]));
        let (_, hashes) = second.packet_hashes.as_ref().unwrap();
        assert!(hashes.contains(&[0x0A; 32]));
        assert!(hashes.contains(&[0x0B; 32]));
    }

    #[test]
    fn test_failed_write_leaves_dirty_for_retry() {
        let path = tempfile::Builder::new()
            .prefix("reticulum_test_snap_retry_")
            .tempdir()
            .unwrap();

        let mut storage = Storage::new(&path).unwrap();
        let id = Identity::generate(&mut rand_core::OsRng);
        CoreStorage::set_identity(&mut storage, [0x03; TRUNCATED_HASHBYTES], id);
        CoreStorage::add_packet_hash(&mut storage, [0x0C; 32]);

        let mut snapshot = storage.take_flush_snapshot().unwrap();
        collect_all(&storage, &mut snapshot);
        // Yank the storage root: both saves fail, nothing is written.
        std::fs::remove_dir_all(&path).unwrap();
        drop(storage.finish_flush(snapshot.write()));
        assert!(
            storage.identities_dirty,
            "a failed identities write must leave the flag set"
        );
        assert!(
            storage.packet_hashes_dirty,
            "a failed packet-hash write must leave the flag set"
        );

        // Next interval retries and succeeds.
        std::fs::create_dir_all(&path).unwrap();
        let mut snapshot = storage.take_flush_snapshot().unwrap();
        collect_all(&storage, &mut snapshot);
        drop(storage.finish_flush(snapshot.write()));
        assert!(!storage.identities_dirty);
        assert!(!storage.packet_hashes_dirty);
        assert!(path.path().join(KNOWN_DESTINATIONS_FILE).exists());
        assert!(path.path().join(PACKET_HASHLIST_FILE).exists());
    }

    #[test]
    fn test_take_flush_snapshot_none_when_clean() {
        let path = tempfile::Builder::new()
            .prefix("reticulum_test_snap_clean_")
            .tempdir()
            .unwrap();

        let mut storage = Storage::new(&path).unwrap();
        assert!(storage.take_flush_snapshot().is_none());

        // The trait-level shutdown flush stays a no-op on clean storage.
        CoreStorage::flush(&mut storage);
        assert!(!path.path().join(KNOWN_DESTINATIONS_FILE).exists());
        assert!(!path.path().join(PACKET_HASHLIST_FILE).exists());
    }

    #[test]
    fn test_hashset_packet_cache_has_add() {
        use leviculum_core::traits::Storage as CoreStorage;

        let (mut storage, _dir) = temp_storage();
        let hash = [0x42u8; 32];

        assert!(!CoreStorage::has_packet_hash(&storage, &hash));
        CoreStorage::add_packet_hash(&mut storage, hash);
        assert!(CoreStorage::has_packet_hash(&storage, &hash));

        // Inner MemoryStorage's packet_cache should stay empty
        assert_eq!(storage.inner.packet_hash_count(), 0);
    }

    #[test]
    fn test_hashset_packet_cache_rotation() {
        use leviculum_core::traits::Storage as CoreStorage;

        let path = tempfile::Builder::new()
            .prefix("reticulum_test_rotation_")
            .tempdir()
            .unwrap();

        let mut storage = Storage::new(&path).unwrap();
        // Override cap to a small value for testing
        storage.packet_hash_cap = 10;

        // Add 6 hashes: the 5th fills half of 10 and rotates
        for i in 0..6u8 {
            let mut hash = [0u8; 32];
            hash[0] = i;
            CoreStorage::add_packet_hash(&mut storage, hash);
            assert!(storage.packet_cache.len() < 5 && storage.packet_cache_prev.len() <= 5);
        }

        // All 6 should still be findable (5 in prev, 1 in current after rotation)
        for i in 0..6u8 {
            let mut hash = [0u8; 32];
            hash[0] = i;
            assert!(
                CoreStorage::has_packet_hash(&storage, &hash),
                "hash {i} should be found after rotation"
            );
        }

        // add_packet_hash inserts first, then checks: the 5th insert fills
        // the generation to its ceiling of 5 and rotates it, so no
        // generation ever holds more than the ceiling the census states
        // (order 1586); the 6th lands in the fresh one.
        assert_eq!(storage.packet_cache.len(), 1);
        assert_eq!(storage.packet_cache_prev.len(), 5);
    }

    #[test]
    fn test_hashset_packet_cache_persistence() {
        use leviculum_core::traits::Storage as CoreStorage;

        let path = tempfile::Builder::new()
            .prefix("reticulum_test_hash_persist_")
            .tempdir()
            .unwrap();

        let hash_a = [0xAA; 32];
        let hash_b = [0xBB; 32];

        // Create, add hashes to both generations, flush
        {
            let mut storage = Storage::new(&path).unwrap();
            storage.packet_hash_cap = 4; // cap/2 = 2

            CoreStorage::add_packet_hash(&mut storage, hash_a);
            CoreStorage::add_packet_hash(&mut storage, hash_b);
            // The second insert fills cap/2 = 2 and rotates: prev=[A,B].
            let hash_c = [0xCC; 32];
            CoreStorage::add_packet_hash(&mut storage, hash_c);
            // current=[C]

            CoreStorage::flush(&mut storage);
        }

        // Re-open, all hashes should be loaded
        {
            let storage = Storage::new(&path).unwrap();
            assert!(
                CoreStorage::has_packet_hash(&storage, &hash_a),
                "hash_a should persist"
            );
            assert!(
                CoreStorage::has_packet_hash(&storage, &hash_b),
                "hash_b should persist"
            );
        }
    }

    /// Codeberg #174: this wrapper's own collections are bound to its census
    /// the same way `MemoryStorage`'s are, because the daemon's dedup cache
    /// and known-destination map live HERE, not in the inner storage. A
    /// collection added to this struct without a counter fails this test.
    #[test]
    fn collection_counts_names_every_collection_field_of_the_wrapper() {
        use leviculum_core::storage_census::collection_fields;
        use leviculum_core::traits::Storage as CoreStorage;

        let fields = collection_fields(include_str!("storage.rs"), "Storage")
            .expect("Storage is declared in this file");
        assert!(
            fields.contains(&"packet_cache".to_string())
                && fields.contains(&"known_dest_entries".to_string()),
            "the parse found only {fields:?}, which cannot be this struct"
        );

        let (storage, _dir) = temp_storage();
        let counted: Vec<&str> = CoreStorage::collection_counts(&storage)
            .iter()
            .map(|c| c.name)
            .collect();
        for field in &fields {
            assert!(
                counted.contains(&field.as_str()),
                "Storage.{field} is a collection that collection_counts() does not report"
            );
        }
        // Everything the inner storage holds is reported too, delegated.
        for row in
            leviculum_core::traits::Storage::collection_counts(&MemoryStorage::with_defaults())
        {
            assert!(
                counted.contains(&row.name),
                "the inner MemoryStorage collection {} is not reported",
                row.name
            );
        }
    }

    /// The census must report the daemon's OWN dedup cache. The inner
    /// `MemoryStorage` never sees a packet hash here, so a delegated count
    /// would report a full cache as empty — the exact blindness that made a
    /// 100 MB sawtooth unattributable.
    #[test]
    fn the_census_counts_this_wrappers_dedup_cache_not_the_inner_one() {
        use leviculum_core::traits::Storage as CoreStorage;

        let (mut storage, _dir) = temp_storage();
        for i in 0..5u8 {
            CoreStorage::add_packet_hash(&mut storage, [i; 32]);
        }
        let row = CoreStorage::collection_counts(&storage)
            .into_iter()
            .find(|c| c.name == "packet_cache")
            .expect("packet_cache must be reported");
        assert_eq!(row.entries, 5);
        assert_eq!(
            row.capacity,
            Some(FILE_STORAGE_PACKET_HASH_CAP / 2),
            "the reported ceiling is the rotation threshold of one generation"
        );
    }

    /// The text dump enumerates the same collections by hand; bind it too, so
    /// the two surfaces cannot drift apart.
    #[test]
    fn diagnostic_dump_names_every_counted_collection() {
        use leviculum_core::traits::Storage as CoreStorage;

        let (storage, _dir) = temp_storage();
        let (dump, _) = CoreStorage::diagnostic_dump(&storage);
        for row in CoreStorage::collection_counts(&storage) {
            assert!(
                dump.contains(row.name),
                "diagnostic_dump() does not mention {}",
                row.name
            );
        }
    }

    #[test]
    fn test_hashset_diagnostic_dump() {
        use leviculum_core::traits::Storage as CoreStorage;

        let (mut storage, _dir) = temp_storage();
        CoreStorage::add_packet_hash(&mut storage, [0x01; 32]);
        CoreStorage::add_packet_hash(&mut storage, [0x02; 32]);

        let (dump, total) = CoreStorage::diagnostic_dump(&storage);
        assert!(
            dump.contains("HashSet 1.5x"),
            "should report HashSet overhead"
        );
        assert!(
            dump.contains("packet_cache: 2 entries"),
            "should show 2 entries in packet_cache"
        );
        assert!(total > 0);
    }

    // Ratchet Persistence Tests
    /// Create a temp storage with a unique per-test directory.
    fn unique_temp_storage(suffix: &str) -> (Storage, tempfile::TempDir) {
        let path = tempfile::Builder::new()
            .prefix(&format!("reticulum_ratchet_{suffix}_"))
            .tempdir()
            .unwrap();
        let storage = Storage::new(&path).unwrap();
        (storage, path)
    }

    #[test]
    fn test_known_ratchet_persists_to_disk() {
        let (mut storage, path) = unique_temp_storage("kr_persist");

        let hash = [0x11; TRUNCATED_HASHBYTES];
        let ratchet = [0xaa; 32];
        CoreStorage::remember_known_ratchet(&mut storage, hash, ratchet, 5000);

        // Verify file exists
        let hex = hex_encode(&hash);
        let file_path = path.path().join(RATCHETS_DIR).join(&hex);
        assert!(file_path.exists(), "Ratchet file should exist on disk");

        // Drop and recreate from same directory
        drop(storage);
        let storage2 = Storage::new(&path).unwrap();
        let loaded = CoreStorage::get_known_ratchet(&storage2, &hash);
        assert_eq!(loaded, Some(ratchet), "Ratchet should survive restart");
    }

    #[test]
    fn test_dest_ratchet_keys_persist_to_disk() {
        let (mut storage, path) = unique_temp_storage("drk_persist");

        let hash = [0x22; TRUNCATED_HASHBYTES];
        let data = vec![0x82, 0xa9]; // fake signed msgpack header
        CoreStorage::store_dest_ratchet_keys(&mut storage, hash, data.clone());

        // Verify file exists
        let hex = hex_encode(&hash);
        let file_path = path.path().join(RATCHETKEYS_DIR).join(&hex);
        assert!(file_path.exists(), "Ratchet keys file should exist on disk");

        // Drop and recreate from same directory
        drop(storage);
        let storage2 = Storage::new(&path).unwrap();
        let loaded = CoreStorage::load_dest_ratchet_keys(&storage2, &hash);
        assert_eq!(loaded, Some(data), "Ratchet keys should survive restart");
    }

    #[test]
    fn test_known_ratchet_expire_deletes_file() {
        let (mut storage, path) = unique_temp_storage("kr_expire");

        let h1 = [0x01; TRUNCATED_HASHBYTES];
        let h2 = [0x02; TRUNCATED_HASHBYTES];
        let ratchet = [0xbb; 32];

        CoreStorage::remember_known_ratchet(&mut storage, h1, ratchet, 1000);
        CoreStorage::remember_known_ratchet(&mut storage, h2, ratchet, 5000);

        // Both files should exist
        let hex1 = hex_encode(&h1);
        let hex2 = hex_encode(&h2);
        assert!(path.path().join(RATCHETS_DIR).join(&hex1).exists());
        assert!(path.path().join(RATCHETS_DIR).join(&hex2).exists());

        // Expire: h1 is 4000ms old at now=5000, threshold=3000
        let removed = CoreStorage::expire_known_ratchets(&mut storage, 5000, 3000);
        assert_eq!(removed, 1);

        // h1 file should be deleted, h2 should remain
        assert!(
            !path.path().join(RATCHETS_DIR).join(&hex1).exists(),
            "Expired ratchet file should be deleted"
        );
        assert!(
            path.path().join(RATCHETS_DIR).join(&hex2).exists(),
            "Non-expired ratchet file should remain"
        );
    }

    #[test]
    fn test_corrupted_ratchet_file_skipped() {
        let (_, path) = unique_temp_storage("kr_corrupt");

        // Write a corrupted file manually
        let ratchets_dir = path.path().join(RATCHETS_DIR);
        std::fs::create_dir_all(&ratchets_dir).unwrap();
        let hex = hex_encode(&[0x33; TRUNCATED_HASHBYTES]);
        std::fs::write(ratchets_dir.join(&hex), b"garbage data").unwrap();

        // Recreate storage, should load without panic, skip corrupted file
        let storage = Storage::new(&path).unwrap();
        let loaded = CoreStorage::get_known_ratchet(&storage, &[0x33; TRUNCATED_HASHBYTES]);
        assert!(loaded.is_none(), "Corrupted ratchet should not be loaded");

        // Corrupted file should be deleted
        assert!(
            !ratchets_dir.join(&hex).exists(),
            "Corrupted file should be deleted"
        );
    }

    #[test]
    fn test_wallclock_conversion_roundtrip() {
        let offset = 1_700_000_000_000u64; // ~2023 in ms
        let mono = 5_000u64; // 5 seconds into process

        let secs = mono_to_wallclock_secs(mono, offset);
        let back = wallclock_secs_to_mono_ms(secs, offset);

        // Should round-trip (within f64 precision)
        assert_eq!(back, mono);
    }

    /// The fold as one node-lock hold ran it before leviculum#563, kept
    /// verbatim as the oracle the sliced flush is held to: the runtime
    /// identities folded into a copy of the table, then the on-disk entries
    /// of other processes merged in for the file.
    fn single_hold_flush(storage: &Storage, timestamp: f64) -> (KnownDestTable, Vec<u8>) {
        let mut entries = (*storage.known_dest_entries).clone();
        for (hash, identity) in storage.inner.known_identity_iter() {
            let announced = storage
                .inner
                .get_announce_cache(hash)
                .and_then(|raw| cached_announce_app_data(raw))
                .filter(|data| !data.is_empty());
            let remembered_at = storage.remembered_at.get(hash).map(|(at, _)| *at);
            entries
                .entry(*hash)
                .and_modify(|e| {
                    if let Some(at) = remembered_at {
                        e.timestamp = at;
                    }
                    e.public_key = identity.public_key_bytes();
                    if announced.is_some() {
                        e.app_data = announced.clone();
                    }
                })
                .or_insert_with(|| KnownDestEntry {
                    timestamp: remembered_at.unwrap_or(timestamp),
                    packet_hash: vec![0u8; PACKET_HASH_LEN],
                    public_key: identity.public_key_bytes(),
                    app_data: announced,
                    use_state: KnownDestUseState::default(),
                });
        }
        // The file since order 1749: the table in key order, then the
        // entries only the old file had that the cull keeps, in file order.
        let disk = FileKnownDestinationsStore::new(&storage.base_path)
            .load_all()
            .unwrap_or_default();
        let kept: Vec<_> = disk
            .iter()
            .filter(|(hash, entry)| {
                !entries.contains_key(*hash) && disk_only_entry_is_kept(entry, timestamp)
            })
            .collect();
        let mut bytes = Vec::new();
        write_known_destinations_header(&mut bytes, entries.len() + kept.len()).unwrap();
        for (hash, entry) in entries.iter().chain(kept) {
            write_known_destination(&mut bytes, hash, entry).unwrap();
        }
        (entries, bytes)
    }

    /// leviculum#563: the sliced, off-lock flush writes byte for byte the
    /// file the single-hold flush wrote, and leaves the same table in memory.
    ///
    /// The state covers every branch of the fold across more than two
    /// slices: identities with and without a cached announce, an announce
    /// with empty `app_data`, table entries no runtime identity refreshes,
    /// and an entry only another process wrote to the file, which the file
    /// keeps and the memory table does not take in.
    #[test]
    fn sliced_flush_writes_the_bytes_the_single_hold_flush_wrote() {
        use leviculum_core::{Destination, DestinationType, Direction};

        const TIMESTAMP: f64 = 1_760_000_000.25;
        let td = tempfile::tempdir().unwrap();
        let mut storage = Storage::new(td.path()).unwrap();

        let announce = |app_data: &[u8]| {
            let mut destination = Destination::new(
                Some(crate::generate_identity()),
                Direction::In,
                DestinationType::Single,
                "lxmf",
                &["delivery"],
            )
            .unwrap();
            let packet = destination
                .announce(Some(app_data), &mut rand_core::OsRng, 0, 1_700_000_000)
                .unwrap();
            let mut raw = vec![0u8; 600];
            let len = packet.pack(&mut raw).unwrap();
            raw.truncate(len);
            raw
        };
        let named = announce(b"\x92\xc4\x04name\xc0");
        let empty = announce(b"");

        let key = |i: usize, tag: u8| {
            let mut hash = [tag; TRUNCATED_HASHBYTES];
            hash[..8].copy_from_slice(&(i as u64).to_be_bytes());
            hash
        };
        // Already in the table, some of them refreshed below.
        for i in 0..FLUSH_IDENTITY_SLICE {
            Arc::make_mut(&mut storage.known_dest_entries).insert(
                key(i * 3, 0x11),
                KnownDestEntry {
                    timestamp: 1000.0 + i as f64,
                    packet_hash: vec![i as u8; PACKET_HASH_LEN],
                    public_key: [0x42; IDENTITY_KEY_SIZE],
                    app_data: (i % 2 == 0).then(|| vec![0xA0, i as u8]),
                    use_state: KnownDestUseState::default(),
                },
            );
        }
        let identity = crate::generate_identity();
        for i in 0..2 * FLUSH_IDENTITY_SLICE + 7 {
            let hash = key(i, 0x11);
            CoreStorage::set_identity(&mut storage, hash, identity.clone());
            match i % 3 {
                0 => CoreStorage::set_announce_cache(&mut storage, hash, named.clone()),
                1 => CoreStorage::set_announce_cache(&mut storage, hash, empty.clone()),
                _ => {}
            }
        }
        // Another process's entries, on disk only: one the cull keeps
        // (pinned) and one it drops (never used, silent since 1970).
        let mut foreign = BTreeMap::new();
        for (tag, use_state) in [
            (0xF0, KnownDestUseState::Retained),
            (0xF1, KnownDestUseState::NeverUsed),
        ] {
            foreign.insert(
                [tag; TRUNCATED_HASHBYTES],
                KnownDestEntry {
                    timestamp: 5.0,
                    packet_hash: vec![tag; PACKET_HASH_LEN],
                    public_key: [tag; IDENTITY_KEY_SIZE],
                    app_data: Some(b"foreign".to_vec()),
                    use_state,
                },
            );
        }
        storage
            .write_root(
                KNOWN_DESTINATIONS_FILE,
                &encode_known_destinations(&foreign).unwrap(),
            )
            .unwrap();

        let (expected_table, expected_bytes) = single_hold_flush(&storage, TIMESTAMP);

        let mut snapshot = storage.take_flush_snapshot().expect("identities are dirty");
        snapshot.identities.as_mut().unwrap().timestamp = TIMESTAMP;
        let mut slices = 1;
        while !storage.collect_flush_slice(&mut snapshot) {
            slices += 1;
        }
        assert_eq!(slices, 3, "the state must span more than two slices");
        drop(storage.finish_flush(snapshot.write()));

        let written = storage.read_root(KNOWN_DESTINATIONS_FILE).unwrap();
        assert!(
            written == expected_bytes,
            "the sliced flush must write the single-hold flush's bytes \
             ({} against {} bytes)",
            written.len(),
            expected_bytes.len()
        );
        assert!(
            encode_known_destinations(&storage.known_dest_entries).unwrap()
                == encode_known_destinations(&expected_table).unwrap(),
            "the table left in memory must be the single-hold flush's, \
             without the entry only the file holds"
        );
        assert!(!storage
            .known_dest_entries
            .contains_key(&[0xF0; TRUNCATED_HASHBYTES]));
        let file = decode_known_destinations(&written).unwrap();
        assert!(
            file.contains_key(&[0xF0; TRUNCATED_HASHBYTES]),
            "pinned foreign kept"
        );
        assert!(
            !file.contains_key(&[0xF1; TRUNCATED_HASHBYTES]),
            "stale foreign dropped"
        );
    }

    /// Order 1586: a hash list written under a larger ceiling (a client
    /// that ran the desktop 100 000 before) loads as one generation of
    /// this one, not as a generation the census reports over its ceiling.
    #[test]
    fn a_hash_list_from_a_larger_ceiling_loads_at_this_one() {
        use leviculum_core::traits::Storage as CoreStorage;
        let path = tempfile::Builder::new()
            .prefix("reticulum_test_hash_ceiling_")
            .tempdir()
            .unwrap();
        {
            let mut storage = Storage::new(&path).unwrap();
            for i in 0..1000u32 {
                let mut hash = [0u8; 32];
                hash[..4].copy_from_slice(&i.to_be_bytes());
                CoreStorage::add_packet_hash(&mut storage, hash);
            }
            CoreStorage::flush(&mut storage);
        }
        let storage = Storage::new_with_limits(&path, TableCaps::desktop(), 64).unwrap();
        assert_eq!(storage.packet_cache.len(), 32);
        for row in CoreStorage::collection_counts(&storage) {
            if let Some(cap) = row.capacity {
                assert!(
                    row.entries <= cap,
                    "{} {} over {cap}",
                    row.name,
                    row.entries
                );
            }
        }
    }
}

#[cfg(test)]
mod check_storage_usable_tests {
    use super::check_storage_usable;
    use crate::error::Error;
    use leviculum_core::Identity;

    fn assert_storage_fault(result: crate::error::Result<()>, expected: &str) {
        match result {
            Err(Error::Storage(message)) => assert!(
                message.contains(expected),
                "expected {expected:?} in: {message}"
            ),
            other => panic!("expected a storage fault, got {other:?}"),
        }
    }

    #[test]
    fn a_missing_directory_is_usable_and_stays_missing() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("a/b/storage");
        check_storage_usable(&base).unwrap();
        assert!(!dir.path().join("a").exists(), "the check created a path");
    }

    /// A relative path walks up to the working directory and stops there.
    #[test]
    fn a_missing_relative_path_is_usable_and_stays_missing() {
        let top = format!("no-such-storage-{}", std::process::id());
        check_storage_usable(std::path::Path::new(&top).join("storage").as_path()).unwrap();
        assert!(!std::path::Path::new(&top).exists());
    }

    #[test]
    fn a_file_at_the_path_or_above_it_is_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("storage");
        std::fs::write(&file, b"x").unwrap();
        assert_storage_fault(check_storage_usable(&file), "is not a directory");
        assert_storage_fault(
            check_storage_usable(&file.join("below")),
            "Failed to create storage dir",
        );
    }

    #[test]
    fn a_damaged_identity_is_a_fault_and_stays_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let identity = dir.path().join("transport_identity");
        std::fs::write(&identity, b"short").unwrap();
        assert_storage_fault(check_storage_usable(dir.path()), "wrong size");
        assert_eq!(std::fs::read(&identity).unwrap(), b"short");
    }

    /// `load` narrows a wide mode; the check must not, it writes nothing.
    #[cfg(unix)]
    #[test]
    fn a_valid_identity_passes_and_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let identity = dir.path().join("transport_identity");
        let key = Identity::generate(&mut rand_core::OsRng)
            .private_key_bytes()
            .unwrap();
        std::fs::write(&identity, key).unwrap();
        std::fs::set_permissions(&identity, std::fs::Permissions::from_mode(0o644)).unwrap();
        check_storage_usable(dir.path()).unwrap();
        let mode = std::fs::metadata(&identity).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
    }

    /// Root passes every `access` check, so this says nothing under root
    /// (the forge's container) and returns there.
    #[cfg(unix)]
    #[test]
    fn a_directory_that_cannot_take_the_identity_is_a_fault() {
        use std::os::unix::fs::PermissionsExt as _;
        // SAFETY: `geteuid` takes no arguments and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
        let in_place = check_storage_usable(&locked);
        let below = check_storage_usable(&locked.join("storage"));
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_storage_fault(in_place, "is not writable");
        assert_storage_fault(below, "is not writable");
    }

    /// 2071: a dangling symlink is a path the build cannot create, at the
    /// storage path itself and at a missing ancestor.
    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_at_the_path_or_above_it_is_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("storage");
        std::os::unix::fs::symlink(dir.path().join("gone"), &link).unwrap();
        assert_storage_fault(check_storage_usable(&link), "dangling symlink");
        assert_storage_fault(
            check_storage_usable(&link.join("below")),
            "dangling symlink",
        );
        assert!(
            !dir.path().join("gone").exists(),
            "the check created a path"
        );
    }

    /// 2071: a symlink loop is the same fault.
    #[cfg(unix)]
    #[test]
    fn a_symlink_loop_at_the_path_or_above_it_is_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        std::os::unix::fs::symlink(&b, &a).unwrap();
        std::os::unix::fs::symlink(&a, &b).unwrap();
        assert_storage_fault(check_storage_usable(&a), "Failed to create storage dir");
        assert_storage_fault(
            check_storage_usable(&a.join("storage")),
            "Failed to create storage dir",
        );
    }

    /// 2071: a directory where the key belongs is a fault the build hits.
    #[test]
    fn a_directory_at_the_identity_path_is_a_fault() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("transport_identity")).unwrap();
        assert_storage_fault(check_storage_usable(dir.path()), "failed to load identity");
    }

    /// The environment variable that tells a re-executed test binary it is
    /// the child half of one of the tests below, and where its directory is.
    #[cfg(target_os = "linux")]
    const CHILD_DIR: &str = "LEV_STORAGE_CHECK_CHILD_DIR";

    /// The opt-out for a host whose kernel refuses user namespaces (a
    /// container under the default seccomp profile). Without it such a host
    /// fails the tests below instead of letting them pass untested (2073).
    #[cfg(target_os = "linux")]
    const ALLOW_NO_USERNS: &str = "LEV_ALLOW_NO_USERNS";

    /// The names of the steps a `pre_exec` set-up records in a `SetupStep`,
    /// by index; 0 means it recorded none, `SETUP_DONE` that every step
    /// succeeded.
    #[cfg(target_os = "linux")]
    const SETUP_STEPS: [&str; 7] = [
        "the set-up",
        "unshare",
        "uid_map",
        "making / private",
        "bind",
        "remount",
        "set-up done",
    ];

    /// The index a `pre_exec` set-up records once its last step succeeded:
    /// an EPERM after it comes from the exec, not from the set-up (2106).
    #[cfg(target_os = "linux")]
    const SETUP_DONE: u8 = 6;

    /// One byte of memory shared across the fork, into which a `pre_exec`
    /// set-up writes the index of the step it is about to take. An error from
    /// `pre_exec` reaches the parent as a bare errno, so without it the parent
    /// cannot say which step failed (2104: an EPERM from the remount read as
    /// "no user namespaces").
    #[cfg(target_os = "linux")]
    struct SetupStep(std::ptr::NonNull<u8>);

    // SAFETY: the byte is only ever read and written with volatile single-byte
    // accesses, and the mapping lives until the last `Arc` drops.
    #[cfg(target_os = "linux")]
    unsafe impl Send for SetupStep {}
    #[cfg(target_os = "linux")]
    unsafe impl Sync for SetupStep {}

    #[cfg(target_os = "linux")]
    impl SetupStep {
        fn new() -> std::io::Result<std::sync::Arc<Self>> {
            // SAFETY: an anonymous shared mapping of one page, checked below.
            let page = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    1,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if page == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error());
            }
            let byte = std::ptr::NonNull::new(page.cast::<u8>())
                .ok_or_else(|| std::io::Error::other("mmap returned null"))?;
            Ok(std::sync::Arc::new(Self(byte)))
        }

        /// Record step `index` of `SETUP_STEPS`; async-signal-safe.
        fn set(&self, index: u8) {
            // SAFETY: the byte is mapped for the life of `self`.
            unsafe { std::ptr::write_volatile(self.0.as_ptr(), index) }
        }

        /// The index last recorded.
        fn index(&self) -> u8 {
            // SAFETY: the byte is mapped for the life of `self`.
            unsafe { std::ptr::read_volatile(self.0.as_ptr()) }
        }

        fn name(&self) -> &'static str {
            SETUP_STEPS
                .get(usize::from(self.index()))
                .copied()
                .unwrap_or(SETUP_STEPS[0])
        }
    }

    #[cfg(target_os = "linux")]
    impl Drop for SetupStep {
        fn drop(&mut self) {
            // SAFETY: the mapping `new` made, unmapped once.
            unsafe { libc::munmap(self.0.as_ptr().cast(), 1) };
        }
    }

    /// What `run_child` does when the child's set-up is refused with EPERM.
    /// Only a namespace set-up may be skipped: a host that refuses user
    /// namespaces is a real host, but every other set-up (a chdir, an rmdir)
    /// needs no privilege, and its failure is a defect the opt-out must not
    /// hide.
    #[cfg(target_os = "linux")]
    #[derive(Clone, Copy)]
    enum OnSetUpFailure {
        /// Skip with `Ok(false)` when `ALLOW_NO_USERNS` is 1, else panic.
        SkipWithOptOut,
        /// Panic, whatever `ALLOW_NO_USERNS` says.
        Fail,
    }

    /// Run the test `name` again in a child process of this test binary,
    /// with `CHILD_DIR` set to `dir` and `pre_exec` run in the child just
    /// before the exec. When the kernel refuses what `pre_exec` asks for
    /// with EPERM the test cannot set up its condition: that panics, naming
    /// the step `step` recorded, unless `on_failure` allows the skip and
    /// `ALLOW_NO_USERNS` is set to 1, which skips it with `Ok(false)` and
    /// says so. Once `step` reads
    /// `SETUP_DONE` an error is the exec's and comes back as `Err`. A child
    /// counts as passed only
    /// when its output shows exactly one test that ran and passed; anything
    /// else panics with its stdout.
    #[cfg(target_os = "linux")]
    fn run_child(
        name: &str,
        dir: &std::path::Path,
        on_failure: OnSetUpFailure,
        step: Option<&SetupStep>,
        pre_exec: impl FnMut() -> std::io::Result<()> + Send + Sync + 'static,
    ) -> std::io::Result<bool> {
        use std::os::unix::process::CommandExt as _;
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env(CHILD_DIR, dir);
        // SAFETY: every closure passed here calls only async-signal-safe
        // libc functions on data prepared before the fork.
        unsafe { command.pre_exec(pre_exec) };
        let output = match command.output() {
            Ok(output) => output,
            // Every set-up step succeeded: the EPERM is the exec's own, and
            // naming the last step would blame one that worked (2106).
            Err(e) if step.is_some_and(|s| s.index() == SETUP_DONE) => return Err(e),
            Err(e) if e.raw_os_error() == Some(libc::EPERM) => {
                let failed = step.map_or(SETUP_STEPS[0], SetupStep::name);
                let opted_out = std::env::var_os(ALLOW_NO_USERNS).is_some_and(|v| v == "1");
                if matches!(on_failure, OnSetUpFailure::SkipWithOptOut) && opted_out {
                    // Straight to the stream, past libtest's capture, so the
                    // skip shows in a gate log even when the test passes.
                    use std::io::Write as _;
                    let _ = writeln!(
                        std::io::stderr(),
                        "SKIPPED {name}: the child's set-up failed at {failed} ({e}); \
                         {ALLOW_NO_USERNS}=1 allows the skip"
                    );
                    return Ok(false);
                }
                match on_failure {
                    OnSetUpFailure::SkipWithOptOut => panic!(
                        "{name}: the child's set-up failed at {failed} ({e}); \
                         set {ALLOW_NO_USERNS}=1 to skip it on a host that refuses this step"
                    ),
                    OnSetUpFailure::Fail => panic!(
                        "{name}: the child's set-up failed at {failed} ({e}); \
                         this set-up needs no privilege and is never skipped"
                    ),
                }
            }
            Err(e) => return Err(e),
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        println!("RAN {name} in a child process");
        println!("{stdout}");
        assert!(
            output.status.success(),
            "child failed: {}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        // libtest exits 0 when the name matches no test at all, so the exit
        // status alone cannot tell a pass from a test that never ran (2076).
        assert!(
            stdout.contains("test result: ok. 1 passed;"),
            "{name}: the child did not run exactly one test that passed:\n{stdout}"
        );
        Ok(true)
    }

    /// 2076, the positive control for `run_child`: a child run under a name
    /// that matches no test exits 0 having run nothing, and `run_child` must
    /// not count that as a pass. A renamed or mistyped test name would
    /// otherwise keep the namespace tests green while they test nothing.
    #[cfg(target_os = "linux")]
    #[test]
    #[should_panic(expected = "the child did not run exactly one test")]
    fn a_child_that_runs_no_test_is_not_a_pass() {
        if std::env::var_os(CHILD_DIR).is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let _ = run_child(
            "storage::check_storage_usable_tests::no_test_has_this_name_2076",
            dir.path(),
            OnSetUpFailure::Fail,
            None,
            || Ok(()),
        );
    }

    /// A set-up that is not a namespace's fails its test even where
    /// `ALLOW_NO_USERNS` is 1: the opt-out is for hosts that refuse user
    /// namespaces, and must not turn a refused chdir into a pass. The child
    /// half runs with the opt-out set and asks `run_child` for a set-up that
    /// fails with EPERM; the parent counts the child's verdict.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_set_up_failure_outside_the_namespace_tests_is_never_skipped() {
        const NAME: &str = "storage::check_storage_usable_tests::\
                            a_set_up_failure_outside_the_namespace_tests_is_never_skipped";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            assert_eq!(
                std::env::var_os(ALLOW_NO_USERNS).as_deref(),
                Some(std::ffi::OsStr::new("1")),
                "the set-up: the child runs with the opt-out"
            );
            let dir = std::path::PathBuf::from(dir);
            let outcome = std::panic::catch_unwind(|| {
                run_child(
                    "storage::check_storage_usable_tests::no_test_has_this_name_cleanup_e",
                    &dir,
                    OnSetUpFailure::Fail,
                    None,
                    || Err(std::io::Error::from_raw_os_error(libc::EPERM)),
                )
                .map_err(|e| e.to_string())
            });
            let message = match outcome {
                Ok(result) => panic!("a refused set-up was not a failure: {result:?}"),
                Err(payload) => payload
                    .downcast_ref::<String>()
                    .cloned()
                    .unwrap_or_default(),
            };
            assert!(
                message.contains("the child's set-up failed at the set-up")
                    && message.contains("is never skipped"),
                "failed for another reason: {message}"
            );
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
            .env(CHILD_DIR, dir.path())
            .env(ALLOW_NO_USERNS, "1")
            .output()
            .unwrap();
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            output.status.success() && text.contains("test result: ok. 1 passed;"),
            "the child did not see the refused set-up fail:\n{text}"
        );
        assert!(
            !text.contains("SKIPPED"),
            "a refused chdir was skipped:\n{text}"
        );
    }

    /// The twin of the test above, for the namespace side: a set-up that
    /// may be skipped is skipped, with a `SKIPPED` line, only when
    /// `ALLOW_NO_USERNS` is exactly 1, and fails with every other value.
    /// A host that grants user namespaces never reaches this arm through
    /// the real namespace tests, and the seccomp check of 2073 runs on
    /// x86_64 only; this one asks `run_child` for a refused set-up
    /// directly, so the arm runs on every Linux host (2178).
    #[cfg(target_os = "linux")]
    #[test]
    fn a_refused_namespace_set_up_is_skipped_only_with_the_opt_out() {
        const NAME: &str = "storage::check_storage_usable_tests::\
                            a_refused_namespace_set_up_is_skipped_only_with_the_opt_out";
        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            let dir = std::path::PathBuf::from(dir);
            let opted_out = std::env::var_os(ALLOW_NO_USERNS).is_some_and(|v| v == "1");
            let outcome = std::panic::catch_unwind(|| {
                run_child(
                    "storage::check_storage_usable_tests::no_test_has_this_name_2178",
                    &dir,
                    OnSetUpFailure::SkipWithOptOut,
                    None,
                    || Err(std::io::Error::from_raw_os_error(libc::EPERM)),
                )
                .map_err(|e| e.to_string())
            });
            if opted_out {
                match outcome {
                    Ok(result) => assert_eq!(
                        result,
                        Ok(false),
                        "an opted-out refused namespace is a skip"
                    ),
                    Err(_) => panic!("the opt-out did not skip a refused namespace"),
                }
            } else {
                let message = match outcome {
                    Ok(result) => panic!("a refused namespace was not a failure: {result:?}"),
                    Err(payload) => payload
                        .downcast_ref::<String>()
                        .cloned()
                        .unwrap_or_default(),
                };
                assert!(
                    message.contains("the child's set-up failed at the set-up")
                        && message.contains("=1 to skip it"),
                    "failed for another reason: {message}"
                );
            }
            return;
        }

        for value in [Some("1"), None, Some("0"), Some("yes")] {
            let dir = tempfile::tempdir().unwrap();
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--exact", NAME, "--nocapture", "--test-threads=1"])
                .env(CHILD_DIR, dir.path())
                .env_remove(ALLOW_NO_USERNS);
            if let Some(value) = value {
                command.env(ALLOW_NO_USERNS, value);
            }
            let output = command.output().unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                output.status.success() && text.contains("test result: ok. 1 passed;"),
                "{ALLOW_NO_USERNS}={value:?}: the child did not see what it expects:\n{text}"
            );
            assert_eq!(
                text.contains("SKIPPED"),
                value == Some("1"),
                "{ALLOW_NO_USERNS}={value:?}: SKIPPED shows only for the opt-out:\n{text}"
            );
        }
    }

    /// The result of a libc call as an `io::Result`.
    #[cfg(target_os = "linux")]
    fn cvt(rc: libc::c_int) -> std::io::Result<()> {
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    /// Write `data` to the file `path`, with nothing but `open`, `write` and
    /// `close`, for a `pre_exec` closure.
    #[cfg(target_os = "linux")]
    fn write_proc_file(path: &std::ffi::CStr, data: &[u8]) -> std::io::Result<()> {
        // SAFETY: `path` is NUL-terminated and `data` outlives the call.
        unsafe {
            let fd = libc::open(path.as_ptr(), libc::O_WRONLY);
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let written = libc::write(fd, data.as_ptr().cast(), data.len());
            libc::close(fd);
            if written != data.len() as isize {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// 2071: a valid key with group or other bits that `load` cannot narrow
    /// makes the build fail, so the check must refuse it too. The child sits
    /// in its own user and mount namespace with the key's directory bound
    /// read-only, which is where `narrow_secret_mode`'s chmod fails (EROFS)
    /// without root and without a second user.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_wide_key_that_cannot_be_narrowed_is_a_fault() {
        use crate::file_identity_store::FileIdentityStore;
        use leviculum_core::identity_store::IdentityStore as _;
        use std::os::unix::fs::PermissionsExt as _;

        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            let dir = std::path::PathBuf::from(dir);
            let load = FileIdentityStore::new(&dir).load();
            assert!(load.is_err(), "the oracle: load must fail on this key");
            println!(
                "load: {}",
                load.err().map(|e| e.to_string()).unwrap_or_default()
            );
            assert_storage_fault(check_storage_usable(&dir), "cannot narrow");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let identity = dir.path().join("transport_identity");
        let key = Identity::generate(&mut rand_core::OsRng)
            .private_key_bytes()
            .unwrap();
        std::fs::write(&identity, key).unwrap();
        std::fs::set_permissions(&identity, std::fs::Permissions::from_mode(0o644)).unwrap();

        let (step, pre_exec) = bind_read_only(dir.path());
        let ran = run_child(
            "storage::check_storage_usable_tests::a_wide_key_that_cannot_be_narrowed_is_a_fault",
            dir.path(),
            OnSetUpFailure::SkipWithOptOut,
            Some(&step),
            pre_exec,
        )
        .unwrap();
        if ran {
            let mode = std::fs::metadata(&identity).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o644, "the check changed the key's mode");
        }
    }

    /// `ST_RELATIME` from the kernel's statfs.h; the libc crate has it for
    /// glibc but not for musl, the workspace's default target.
    #[cfg(target_os = "linux")]
    const ST_RELATIME: libc::c_ulong = 0x1000;

    /// The `MS_*` flags that carry the per-mount flags `statvfs` reports in
    /// `f_flag`. A remount in a user namespace must keep every flag the
    /// source mount has locked, or the kernel refuses it with EPERM (2104:
    /// `/tmp` is a `nosuid,nodev` tmpfs on the coder host).
    #[cfg(target_os = "linux")]
    fn locked_mount_flags(f_flag: libc::c_ulong) -> libc::c_ulong {
        [
            (libc::ST_NOSUID, libc::MS_NOSUID),
            (libc::ST_NODEV, libc::MS_NODEV),
            (libc::ST_NOEXEC, libc::MS_NOEXEC),
            (libc::ST_NOATIME, libc::MS_NOATIME),
            (libc::ST_NODIRATIME, libc::MS_NODIRATIME),
            (ST_RELATIME, libc::MS_RELATIME),
        ]
        .into_iter()
        .filter(|(st, _)| f_flag & st != 0)
        .fold(0, |ms, (_, flag)| ms | flag)
    }

    /// 2106: each `ST_*` bit maps to its own `MS_*` flag and to nothing
    /// else; `ST_RDONLY` is not carried (the remount sets `MS_RDONLY`
    /// itself). The coder host's `/tmp` exercises only NOSUID and NODEV, so
    /// a wrong pair for the others would pass every other gate here.
    #[cfg(target_os = "linux")]
    #[test]
    fn each_locked_flag_maps_to_its_own_mount_flag() {
        assert_eq!(ST_RELATIME, 0x1000, "the kernel's ST_RELATIME");
        let pairs = [
            (libc::ST_NOSUID, libc::MS_NOSUID),
            (libc::ST_NODEV, libc::MS_NODEV),
            (libc::ST_NOEXEC, libc::MS_NOEXEC),
            (libc::ST_NOATIME, libc::MS_NOATIME),
            (libc::ST_NODIRATIME, libc::MS_NODIRATIME),
            (ST_RELATIME, libc::MS_RELATIME),
            (libc::ST_RDONLY, 0),
        ];
        for (st, ms) in pairs {
            assert_eq!(locked_mount_flags(st), ms, "ST bit {st:#x}");
        }
        assert_eq!(locked_mount_flags(0), 0);
        let all_st = pairs.iter().fold(0, |acc, (st, _)| acc | st);
        assert_eq!(
            locked_mount_flags(all_st),
            libc::MS_NOSUID
                | libc::MS_NODEV
                | libc::MS_NOEXEC
                | libc::MS_NOATIME
                | libc::MS_NODIRATIME
                | libc::MS_RELATIME
        );
    }

    /// 2106: an EPERM that comes after the whole set-up succeeded (from the
    /// exec itself) is not a set-up failure, so `run_child` must hand it back
    /// as an error instead of blaming the last step it recorded (the
    /// remount). The closure runs the real set-up and then fails as an exec
    /// refused with EPERM would; where the host refuses the namespace and
    /// the opt-out is set, the set-up skip is the only other answer allowed.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_eperm_after_the_set_up_is_not_blamed_on_the_remount() {
        if std::env::var_os(CHILD_DIR).is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let (step, mut set_up) = bind_read_only(dir.path());
        let result = run_child(
            "storage::check_storage_usable_tests::no_test_has_this_name_2106",
            dir.path(),
            OnSetUpFailure::SkipWithOptOut,
            Some(&step),
            move || {
                set_up()?;
                Err(std::io::Error::from_raw_os_error(libc::EPERM))
            },
        );
        match result {
            Err(e) => assert_eq!(e.raw_os_error(), Some(libc::EPERM), "{e}"),
            Ok(ran) => {
                assert!(!ran, "the child cannot have run");
                assert!(
                    std::env::var_os(ALLOW_NO_USERNS).is_some_and(|v| v == "1"),
                    "skipped without the opt-out"
                );
            }
        }
    }

    /// A `pre_exec` closure that puts the child in its own user and mount
    /// namespace, mapped to the caller's uid and gid, with `dir` bound
    /// read-only onto itself and the mount flags of `dir` kept, and the
    /// `SetupStep` it records each step in.
    #[cfg(target_os = "linux")]
    fn bind_read_only(
        dir: &std::path::Path,
    ) -> (
        std::sync::Arc<SetupStep>,
        impl FnMut() -> std::io::Result<()> + Send + Sync + 'static,
    ) {
        // SAFETY: `geteuid` and `getegid` take no arguments and cannot fail.
        let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
        let uid_map = format!("0 {uid} 1");
        let gid_map = format!("0 {gid} 1");
        let target = std::ffi::CString::new(dir.as_os_str().as_encoded_bytes()).unwrap();
        // Taken before the fork: `statvfs` is not async-signal-safe.
        let mut stat = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: `target` is NUL-terminated and `stat` a valid out-pointer.
        cvt(unsafe { libc::statvfs(target.as_ptr(), stat.as_mut_ptr()) }).unwrap();
        // SAFETY: `statvfs` returned 0, so it filled the struct.
        let kept = locked_mount_flags(unsafe { stat.assume_init() }.f_flag);
        let step = SetupStep::new().unwrap();
        let marker = std::sync::Arc::clone(&step);
        let pre_exec = move || {
            // SAFETY: only async-signal-safe calls on prepared data.
            unsafe {
                marker.set(1);
                cvt(libc::unshare(libc::CLONE_NEWUSER | libc::CLONE_NEWNS))?;
                marker.set(2);
                write_proc_file(c"/proc/self/setgroups", b"deny")?;
                write_proc_file(c"/proc/self/uid_map", uid_map.as_bytes())?;
                write_proc_file(c"/proc/self/gid_map", gid_map.as_bytes())?;
                let none = std::ptr::null();
                marker.set(3);
                cvt(libc::mount(
                    none,
                    c"/".as_ptr(),
                    none,
                    libc::MS_REC | libc::MS_PRIVATE,
                    std::ptr::null(),
                ))?;
                marker.set(4);
                cvt(libc::mount(
                    target.as_ptr(),
                    target.as_ptr(),
                    none,
                    libc::MS_BIND,
                    std::ptr::null(),
                ))?;
                marker.set(5);
                cvt(libc::mount(
                    none,
                    target.as_ptr(),
                    none,
                    libc::MS_REMOUNT | libc::MS_BIND | libc::MS_RDONLY | kept,
                    std::ptr::null(),
                ))?;
                marker.set(SETUP_DONE);
            }
            Ok(())
        };
        (step, pre_exec)
    }

    /// 2073: the twin of the test above. An owner-only key on the same
    /// read-only bind needs no narrowing, so `load` takes it and the check
    /// must pass it: a read-only directory alone is no fault.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_narrow_key_on_a_read_only_directory_is_usable() {
        use crate::file_identity_store::FileIdentityStore;
        use leviculum_core::identity_store::IdentityStore as _;
        use std::os::unix::fs::PermissionsExt as _;

        if let Some(dir) = std::env::var_os(CHILD_DIR) {
            let dir = std::path::PathBuf::from(dir);
            assert!(
                std::fs::write(dir.join("probe"), b"x").is_err(),
                "the set-up: the directory must be read-only"
            );
            match FileIdentityStore::new(&dir).load() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("the oracle: load must take this key, got none"),
                Err(e) => panic!("the oracle: load must take this key, got {e}"),
            }
            check_storage_usable(&dir).unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let identity = dir.path().join("transport_identity");
        let key = Identity::generate(&mut rand_core::OsRng)
            .private_key_bytes()
            .unwrap();
        std::fs::write(&identity, key).unwrap();
        std::fs::set_permissions(&identity, std::fs::Permissions::from_mode(0o600)).unwrap();

        let (step, pre_exec) = bind_read_only(dir.path());
        let ran = run_child(
            "storage::check_storage_usable_tests::a_narrow_key_on_a_read_only_directory_is_usable",
            dir.path(),
            OnSetUpFailure::SkipWithOptOut,
            Some(&step),
            pre_exec,
        )
        .unwrap();
        if ran {
            let mode = std::fs::metadata(&identity).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "the check changed the key's mode");
        }
    }

    /// 2071: a relative path under a working directory that was deleted
    /// cannot be created; Linux still answers `stat(".")` there, so the walk
    /// used to call it usable. The child changes into a fresh directory and
    /// removes it before it runs.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_relative_path_under_a_deleted_working_directory_is_a_fault() {
        if std::env::var_os(CHILD_DIR).is_some() {
            let base = std::path::Path::new("rel/storage");
            assert!(
                std::fs::create_dir_all(base).is_err(),
                "the oracle: the build's create_dir_all must fail here"
            );
            assert_storage_fault(check_storage_usable(base), "has been deleted");
            return;
        }

        let top = tempfile::tempdir().unwrap();
        let gone = top.path().join("cwd");
        std::fs::create_dir(&gone).unwrap();
        let path = std::ffi::CString::new(gone.as_os_str().as_encoded_bytes()).unwrap();
        let ran = run_child(
            "storage::check_storage_usable_tests::a_relative_path_under_a_deleted_working_directory_is_a_fault",
            &gone,
            OnSetUpFailure::Fail,
            None,
            move || {
                // SAFETY: `path` is NUL-terminated and prepared before fork.
                unsafe {
                    cvt(libc::chdir(path.as_ptr()))?;
                    cvt(libc::rmdir(path.as_ptr()))?;
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(ran, "chdir and rmdir need no privilege");
    }
}
