//! leviculum-std: Standard library extensions for reticulum
//!
//! This crate provides std-dependent functionality:
//! - Network interfaces (TCP, UDP, Local/IPC)
//! - Serial interfaces (KISS, RNode)
//! - Configuration loading and persistence
//! - File-based storage
//! - Async runtime integration (tokio)
//!
//! Use leviculum-core for the no_std compatible core functionality,
//! including the buffer system types (RawChannelReader, RawChannelWriter).

#![warn(unreachable_pub)]

pub mod api;
pub mod auto_bluetooth;
pub mod auto_layer;
pub mod auto_serial;
pub mod auto_servers;
pub(crate) mod autoconnect;
/// What every daemon's own census shares: RSS, hash-table spines, one
/// dump for a process holding several nodes (order 1585).
pub mod census;
pub(crate) mod clock;
pub mod config;
/// Which config directory a client tool took, why, and which other
/// candidates hold a config: the voice of a connect or auth failure.
pub mod config_dir;
pub(crate) mod counter64;
/// Reaching a running daemon's shared-instance RPC from a client tool: the
/// instance name and authkey a config directory implies.
pub mod daemon_rpc;
pub(crate) mod discovery;
pub mod driver;
pub mod durable;
pub mod error;
/// `EVENT_CATALOG` completeness, checked against the tree.
///
/// A `#[cfg(test)]` module in `src/` and not an integration test under
/// `tests/`, on purpose: the forge gate and `just fast` run
/// `cargo test --workspace --lib`, so a check that lives in `tests/`
/// would not run on the push path. A completeness check that five names
/// already escaped needs to run where escapes happen.
#[cfg(test)]
mod event_catalog_completeness;
pub mod event_log;
pub mod fd_limit;
pub mod file_identity_store;
pub(crate) mod file_known_destinations_store;
pub mod file_lock;
pub mod file_lxmf_store;
pub(crate) mod file_packet_hash_store;
pub mod file_peer_store;
pub mod file_propagation_store;
pub(crate) mod file_ratchet_store;
/// Fuzzing-only entry points exposing crate-internal parsers to the detached
/// cargo-fuzz harness. Compiled only under `--cfg fuzzing` (set by cargo-fuzz).
#[cfg(fuzzing)]
pub mod fuzz;
/// The counting allocator shim that answers "how many bytes are live" by
/// measurement rather than by the dump's model. Inert in a process that does
/// not install it as the global allocator.
pub mod heap_accounting;
pub(crate) mod ini_config;
pub mod instance;
pub mod interfaces;
pub(crate) mod known_destinations;
pub mod local_time;
pub(crate) mod packet_hashlist;
pub(crate) mod path_self_repair;
pub mod peer_tag;
/// The process's own memory view for the SIGUSR1 census: allocator totals,
/// the anonymous-mapping histogram and the gap arithmetic (Codeberg #437).
pub mod proc_memory;
pub mod process;
pub mod remote_dfu;
pub mod remote_status;
pub mod resolver;
pub mod resource_policy;
pub mod reticulum;
pub(crate) mod rpc;
pub(crate) mod sequence_counts;
pub mod socket_hook;
pub(crate) mod storage;
/// One daemon per storage directory: the `flock` lnsd holds on it.
pub mod storage_lock;
pub(crate) mod sync_ext;
pub mod table_budget;
pub mod test_support;
pub mod user;

// Re-export commonly used core types for the high-level API
// ANCHOR: root-reexports
pub use leviculum_core::node::{DeliveryError, EventClass, LinkStats, NodeEvent};
pub use leviculum_core::transport::{InterfaceId, PathTableExport};
pub use leviculum_core::{
    AnnounceError, Destination, DestinationHash, DestinationType, Direction, Identity,
    LinkCloseReason, LinkError, LinkId, PeerKeys, ProofStrategy, ReceivedAnnounce, SendError,
    TransportStats,
};

/// Generate a new random identity using the system RNG.
///
/// Convenience wrapper around `Identity::generate(&mut OsRng)` for std apps.
/// Embedded code should use `Identity::generate()` with a platform-specific RNG.
pub fn generate_identity() -> Identity {
    Identity::generate(&mut rand_core::OsRng)
}

pub use config::Config;
pub use driver::{
    Completion, CompletionError, EventReceiver, EventTap, FilteredEventTap,
    InterfaceStatusSnapshot, LinkEstablishedFuture, LinkHandle, PacketSender,
    RequestResponseFuture, ResourceSentFuture, ResourceSentInfo, ResponseInfo, ReticulumNode,
    ReticulumNodeBuilder, TapEvent, DEFAULT_EVENT_TAP_CAPACITY,
};
pub use error::{Error, Result};
pub use file_lxmf_store::FileLxmfStorage;
pub use file_peer_store::FilePeerStore;
pub use file_propagation_store::{FilePropagationStore, StoreHeapCensus};
pub use file_ratchet_store::dest_ratchet_keys_path;
pub use reticulum::Reticulum;
// ANCHOR_END: root-reexports
/// Client for the shared-instance RPC socket (`rnstatus`/`rnpath` protocol).
/// Used by `lnstest diag` to query a running `lnsd`/`rnsd`.
pub use rpc::{
    first_hop_timeout_ms_from_answer, rpc_authenticates, rpc_drop_path, rpc_query,
    rpc_query_hash_param, rpc_query_transport_tables, TRANSPORT_TABLE_NAMES,
};
/// Durable atomic write of a file that is no secret (order 1972).
pub use storage::atomic_write_durable;
/// Would a build fail on this storage directory? Asked without writing.
pub use storage::check_storage_usable;
/// Writers for private key material: owner-only from creation (L-0039).
pub use storage::{
    atomic_write_secret, create_secret_dir_all, create_secret_file, narrow_secret_mode,
};
