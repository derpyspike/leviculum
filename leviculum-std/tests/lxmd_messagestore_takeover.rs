//! Can `lnpnd` serve messages out of a store Python `lxmd` left behind?
//!
//! The question is not academic: `leviculum.network` is to swap `lxmd` for
//! `lnpnd`, and every message in the old store is somebody's undelivered
//! mail. Either our reader picks them up or the swap starts empty, and which
//! of those it is has to be a measurement rather than a reading of the code.
//!
//! The store under test is written by `scripts/make-lxmd-messagestore.py`,
//! which drives the reference's own ingest chain
//! (`LXStamper.validate_pn_stamps` then `LXMRouter.lxmf_propagation`,
//! `reference/LXMF/LXMF/LXMRouter.py:2512-2515`) — the only place the
//! reference ever creates a store file. A fixture written here would prove
//! nothing except that we can read our own idea of the format.
//!
//! Two properties of a real store this pins:
//!
//! 1. The receive timestamp in the filename is a Python **float**
//!    (`time.time()`), not an integer.
//! 2. At stamp value 0 the reference omits the value component entirely, so
//!    the name has two components. Its own re-index then skips such files
//!    (`enable_propagation`, `:565-592`, requires three), so they are lost
//!    to `lxmd` across a restart; they are somebody's mail all the same,
//!    and the takeover serves them (stamp value 0).

use std::path::{Path, PathBuf};
use std::process::Command;

use leviculum_lxmf::propagation_store::{PropagationBodyStore, PropagationStore};
use leviculum_std::FilePropagationStore;

#[path = "support/lxmd_store_generator.rs"]
mod lxmd_store_generator;

use lxmd_store_generator::Written;

/// Run the generator into `dir`, or `None` when the reference submodules are
/// not checked out (a plain clone without `--recursive`).
fn generate(dir: &Path) -> Option<(PathBuf, Vec<Written>)> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..");
    if !root.join("reference/LXMF/LXMF").is_dir() || !root.join("reference/Reticulum/RNS").is_dir()
    {
        eprintln!("reference/LXMF or reference/Reticulum not checked out, skipping");
        return None;
    }
    let output = Command::new("python3")
        .arg(root.join("scripts/make-lxmd-messagestore.py"))
        .arg(dir)
        .output()
        .expect("python3 runs");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "the reference refused to build its own store:\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let generated = lxmd_store_generator::parse(&stdout)
        .unwrap_or_else(|e| panic!("the generator's report does not read: {e}\nstdout:\n{stdout}"));
    Some((generated.store_dir, generated.written))
}

/// The reference logs to stdout, and a log line there is not a message the
/// generator wrote. This is the generator's stdout from a run in which the
/// reference's stamp worker missed its round-stats read
/// (`reference/LXMF/LXMF/LXStamper.py:349`), the line that turned the
/// post-pass workspace run red after order 2117 (the path is shortened).
#[test]
fn a_reference_log_line_on_stdout_is_not_read_as_a_message() {
    let generated = lxmd_store_generator::parse(CAPTURED_WITH_A_LOG_LINE)
        .unwrap_or_else(|e| panic!("the report must read past a log line: {e}"));
    assert_eq!(
        generated.store_dir,
        PathBuf::from("/work/o2/storage/lxmf/messagestore")
    );
    assert_eq!(
        generated
            .written
            .iter()
            .map(|w| w.stamp_value)
            .collect::<Vec<_>>(),
        vec![1, 2, 0, 0]
    );
    assert_eq!(
        generated.written[0].transient_id[..4],
        [0x3e, 0x4f, 0x3f, 0x87]
    );
}

const CAPTURED_WITH_A_LOG_LINE: &str = "\
[2026-11-26 21:10:22] [Error]    Failed to get round stats part 0: 
lxmd-store-written 3e4f3f879d65507fd276f44d7bde2b9fafb9f15ee7ae9fcffc26cba1b61881df 1 256
lxmd-store-written c4769b8ef5814415f1c0353fdab0e4c8256f9f031a0066ba6f0beb5896a66077 2 256
lxmd-store-written 9657201394f32ce0443a2083b8640608e896ef0421774d02e006b5677286f32a 0 256
lxmd-store-written 359644271138b6e24249cc915fd6ce816530f014daba8fd670daa36fd5ab8371 0 256
lxmd-store-path /work/o2/storage/lxmf/messagestore
";

/// Passing over the log must not become passing over data: a data line that
/// does not read is refused, and the refusal names the line.
#[test]
fn a_data_line_that_does_not_read_is_refused_by_name() {
    for (bad, why) in [
        ("lxmd-store-written 3e4f 1 256", "transient id is 4 characters"),
        (
            "lxmd-store-written 3e4f3f879d65507fd276f44d7bde2b9fafb9f15ee7ae9fcffc26cba1b61881df x 256",
            "stamp value is not a number",
        ),
        (
            "lxmd-store-written 3e4f3f879d65507fd276f44d7bde2b9fafb9f15ee7ae9fcffc26cba1b61881df 1",
            "2 fields, not three",
        ),
        ("lxmd-store-moved /elsewhere", "no known kind"),
    ] {
        let stdout = format!("{bad}\nlxmd-store-path /work/store\n");
        let error = lxmd_store_generator::parse(&stdout)
            .expect_err("a data line that does not read must be refused");
        assert!(
            error.contains(why) && error.contains(bad),
            "the refusal must say why and name the line {bad:?}, got {error:?}"
        );
    }
    // Output with no data at all, such as an unprefixed report, is refused
    // too, rather than read as an empty store.
    let error = lxmd_store_generator::parse("abc 1 256\n/work/store\n")
        .expect_err("a report without a store path must be refused");
    assert!(error.contains("no store path"), "{error}");
    let error = lxmd_store_generator::parse("lxmd-store-path /work/a\nlxmd-store-path /work/b\n")
        .expect_err("two store paths must be refused");
    assert!(error.contains("a second store path"), "{error}");
}

#[test]
fn lnpnd_reads_a_store_python_lxmd_wrote() {
    let work = tempfile::tempdir().expect("temp dir");
    let Some((store_dir, written)) = generate(work.path()) else {
        return;
    };

    // Every message the reference wrote, the two-component names included.
    let expected: Vec<&Written> = written.iter().collect();
    assert!(
        written.iter().any(|w| w.stamp_value == 0) && written.iter().any(|w| w.stamp_value > 0),
        "the generator must produce both name shapes"
    );

    let store = FilePropagationStore::open(&store_dir, 10_000_000).expect("the store opens");
    assert_eq!(
        store.len(),
        expected.len(),
        "every message lxmd wrote must be recovered here; \
         the store held {} file(s)",
        std::fs::read_dir(&store_dir)
            .map(|d| d.count())
            .unwrap_or(0)
    );

    let mut recovered = Vec::new();
    store
        .for_each(&mut |meta| recovered.push(*meta))
        .expect("iterates");
    for message in &expected {
        let meta = recovered
            .iter()
            .find(|meta| meta.transient_id == message.transient_id)
            .unwrap_or_else(|| panic!("message {:02x?} is missing", &message.transient_id[..4]));
        assert_eq!(meta.stamp_value, message.stamp_value);
        assert!(
            meta.received_at > 1_700_000_000,
            "the float receive timestamp must survive as whole seconds, got {}",
            meta.received_at
        );
        // The body is what a peer or client gets served, byte for byte.
        let body = store
            .read_body(&message.transient_id)
            .expect("the body reads")
            .expect("the body is there");
        assert_eq!(body.len(), meta.size as usize);
        assert_eq!(
            &body[..16],
            &meta.destination_hash[..],
            "the first 16 bytes are the destination hash, as the reference reads them back"
        );
    }
}

/// Reopening must not renumber: a foreign name is assigned a
/// sequence on first open and that assignment is persisted, or every restart
/// re-offers the whole store to every peer.
#[test]
fn a_reopened_foreign_store_keeps_its_sequences() {
    let work = tempfile::tempdir().expect("temp dir");
    let Some((store_dir, _)) = generate(work.path()) else {
        return;
    };

    let first = FilePropagationStore::open(&store_dir, 10_000_000).expect("opens");
    let mut before: Vec<([u8; 32], u64)> = Vec::new();
    first
        .for_each(&mut |meta| before.push((meta.transient_id, meta.sequence)))
        .expect("iterates");
    drop(first);

    let second = FilePropagationStore::open(&store_dir, 10_000_000).expect("reopens");
    let mut after: Vec<([u8; 32], u64)> = Vec::new();
    second
        .for_each(&mut |meta| after.push((meta.transient_id, meta.sequence)))
        .expect("iterates");

    before.sort();
    after.sort();
    assert_eq!(
        before, after,
        "a reopen must not renumber a recovered store"
    );
    assert!(
        before.iter().all(|(_, sequence)| *sequence > 0),
        "every recovered message needs a sequence a peer cursor can index"
    );
}
