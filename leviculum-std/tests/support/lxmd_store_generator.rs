//! Reading what `scripts/make-lxmd-messagestore.py` reports it wrote.
//!
//! The generator runs the reference's own code, and the reference logs to
//! stdout: at stamp cost 0 a starved stamp worker makes
//! `LXStamper.job_linux` log "Failed to get round stats part N"
//! (`reference/LXMF/LXMF/LXStamper.py:349`, `LOG_ERROR`, printed by
//! `RNS.log` to stdout). Shared by `leviculum-std`'s
//! `lxmd_messagestore_takeover` and `lnpnd`'s `lxmd_messagestore_path`.

#![allow(dead_code)]

use std::path::PathBuf;

/// One message the generator reported writing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Written {
    pub transient_id: [u8; 32],
    pub stamp_value: u8,
}

/// The generator's report: the store directory and every message in it.
#[derive(Debug)]
pub struct Generated {
    pub store_dir: PathBuf,
    pub written: Vec<Written>,
}

/// The prefix every data line of the generator carries. Nothing the
/// reference logs starts with it: `RNS.log` lines open with `[`.
pub const DATA_PREFIX: &str = "lxmd-store-";

/// Parse the generator's stdout: the `lxmd-store-written` lines and the one
/// `lxmd-store-path` line. Every other line is the reference's log and is
/// passed over. A line with the prefix that does not read is refused, and
/// the error names it.
pub fn parse(stdout: &str) -> Result<Generated, String> {
    let mut store_dir = None;
    let mut written = Vec::new();
    for line in stdout.lines() {
        let Some(data) = line.strip_prefix(DATA_PREFIX) else {
            continue;
        };
        if let Some(fields) = data.strip_prefix("written ") {
            written.push(parse_written(fields).map_err(|e| format!("{e}: {line:?}"))?);
        } else if let Some(path) = data.strip_prefix("path ") {
            if store_dir.is_some() {
                return Err(format!("a second store path: {line:?}"));
            }
            if path.trim().is_empty() {
                return Err(format!("an empty store path: {line:?}"));
            }
            store_dir = Some(PathBuf::from(path));
        } else {
            return Err(format!("a data line of no known kind: {line:?}"));
        }
    }
    let store_dir = store_dir.ok_or("the generator printed no store path")?;
    Ok(Generated { store_dir, written })
}

fn parse_written(line: &str) -> Result<Written, String> {
    let fields: Vec<&str> = line.split_whitespace().collect();
    let [hex, value, size] = fields[..] else {
        return Err(format!(
            "{} fields, not three (transient id, stamp value, size)",
            fields.len()
        ));
    };
    let stamp_value: u8 = value
        .parse()
        .map_err(|e| format!("stamp value is not a number ({e})"))?;
    size.parse::<usize>()
        .map_err(|e| format!("size is not a number ({e})"))?;
    if hex.len() != 64 || !hex.is_ascii() {
        return Err(format!("transient id is {} characters, not 64", hex.len()));
    }
    let mut transient_id = [0u8; 32];
    for (index, byte) in transient_id.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[2 * index..2 * index + 2], 16)
            .map_err(|e| format!("transient id is not hex ({e})"))?;
    }
    Ok(Written {
        transient_id,
        stamp_value,
    })
}
