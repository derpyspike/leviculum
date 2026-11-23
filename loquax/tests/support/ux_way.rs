//! Stage 0a (order 1989): a way is a file, and the walk plays it.
//!
//! A **way** is one recorded or scripted user session as text, extension
//! `.uxt`, kept under `loquax/tests/ways/`: a header (format version,
//! window and scale, start view, the store by NAME, the source, the
//! theme), then timed input records in milliseconds from the way's
//! start. The format is documented in `docs/src/developer/ux-walk.md`;
//! this module is its one parser ([`parse_way`]), player ([`play`]) and
//! writer ([`Walk::way`]). The player drives the load walk's [`Walk`] —
//! the window's real path — feeding each record once the walk's own
//! clock reaches the record's time, so a way runs the same on a loaded
//! host (inputs land late there, never early, and never reordered).
//!
//! What "the same walk" means, exactly ([`equivalent`]): the same
//! inputs at the same scheduled times, the same rests (label, view,
//! filled, picture pixels), and the same rule results. The per-frame
//! trace (`frames.tsv`) also carries wall-clock times, drawn-frame
//! coalescing and glide sampling, which the real-time path does not
//! reproduce bit for bit; those columns are measurement, not identity.

use std::path::{Path, PathBuf};

use super::load_walk::{
    rules, run_set, store_recipe, walk_for_way, write_out, Inject, Strip, Verdict, Walk,
};

/// A way's header: what the walk is built from before any record plays.
#[derive(Clone, Debug, PartialEq)]
pub struct WayHead {
    /// The store by NAME ([`store_recipe`]), never a path: `fresh`,
    /// `patchwork-<n>`, `ladder-<n>`.
    pub store: String,
    /// The source's rate in bytes a second (0 for full speed) and the
    /// latency to each first byte. In the file: `source local` or
    /// `source throttle <kB/s> <latency_ms>`.
    pub rate: u64,
    pub latency_ms: u64,
    /// The start view's centre in degrees (latitude, longitude).
    pub deg: (f64, f64),
    /// The start view's zoom in thousandths of a step.
    pub zoom_milli: u32,
    /// The window's map pane in pixels.
    pub size: (u32, u32),
    /// Screen pixels a logical one.
    pub scale: f32,
    pub dark: bool,
    pub autoload: bool,
}

/// One timed record of a way.
#[derive(Clone, Debug, PartialEq)]
pub enum Rec {
    Press(f32, f32),
    Move(f32, f32),
    Release,
    /// Thousandths of a wheel step, and the pointer's position.
    Wheel(i32, f32, f32),
    /// A named key of the map's keymap ([`Walk::key`]).
    Key(String),
    Resize(u32, u32),
    /// A pause until the map is at rest, and its picture. No bound
    /// given: the derived fill bound, a fill expected. With a bound:
    /// `fill` holds the rest to it, `free` only takes the picture.
    Rest {
        label: String,
        bound_ms: Option<u64>,
        expects: bool,
    },
    /// The view jumped to (latitude, longitude) at a zoom step, as
    /// "show where I am" moves it.
    Jump(f64, f64, u8),
    /// The settle measurement: the longest of the next `steps` steps is
    /// kept as zoom `zoom`'s settle draw ([`Walk::settle_measure`]).
    Settle(u8, u32),
    /// Step until the loader is idle, at most this long.
    Drain(u64),
    NetDown,
    NetUp,
    /// An injected source fault: `503`, or `stall` with the bytes the
    /// source still sends before holding.
    Fault(String, u64),
    /// Hands off until the view fills or the recovery bound passes,
    /// after a `net up` ([`Walk::await_recovery`]).
    Recover,
}

impl Rec {
    /// The record as the tape writes it, without its time: the player
    /// re-tapes exactly this line, so a played way dumps as itself.
    pub fn line(&self) -> String {
        match self {
            Rec::Press(x, y) => format!("press {x} {y}"),
            Rec::Move(x, y) => format!("move {x} {y}"),
            Rec::Release => "release".into(),
            Rec::Wheel(m, x, y) => format!("wheel {m} {x} {y}"),
            Rec::Key(name) => format!("key {name}"),
            Rec::Resize(w, h) => format!("resize {w}x{h}"),
            Rec::Rest {
                label,
                bound_ms,
                expects,
            } => match bound_ms {
                None => format!("rest {label}"),
                Some(b) => format!(
                    "rest {label} {b} {}",
                    if *expects { "fill" } else { "free" }
                ),
            },
            Rec::Jump(lat, lon, z) => format!("jump {lat} {lon} {z}"),
            Rec::Settle(z, steps) => format!("settle {z} {steps}"),
            Rec::Drain(b) => format!("drain {b}"),
            Rec::NetDown => "net down".into(),
            Rec::NetUp => "net up".into(),
            Rec::Fault(kind, bytes) => match kind.as_str() {
                "stall" => format!("source fault stall {bytes}"),
                _ => format!("source fault {kind}"),
            },
            Rec::Recover => "recover".into(),
        }
    }
}

/// A parsed way: its name (the file stem), header and records.
#[derive(Clone, Debug, PartialEq)]
pub struct Way {
    pub name: String,
    pub head: WayHead,
    pub records: Vec<(u64, Rec)>,
}

/// A refused way: the line and what is wrong with it.
#[derive(Debug)]
pub struct WayError {
    pub line: usize,
    pub what: String,
}

impl std::fmt::Display for WayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "way line {}: {}", self.line, self.what)
    }
}

fn err<T>(line: usize, what: impl Into<String>) -> Result<T, WayError> {
    Err(WayError {
        line,
        what: what.into(),
    })
}

fn num<T: std::str::FromStr>(line: usize, word: Option<&str>, what: &str) -> Result<T, WayError> {
    let word = match word {
        Some(w) => w,
        None => return err(line, format!("{what} is missing")),
    };
    match word.parse() {
        Ok(v) => Ok(v),
        Err(_) => err(line, format!("{what} is not a number: {word}")),
    }
}

fn size_of(line: usize, word: Option<&str>, what: &str) -> Result<(u32, u32), WayError> {
    let word = match word {
        Some(w) => w,
        None => return err(line, format!("{what} is missing")),
    };
    let Some((w, h)) = word.split_once('x') else {
        return err(line, format!("{what} is not <w>x<h>: {word}"));
    };
    match (w.parse(), h.parse()) {
        (Ok(w), Ok(h)) => Ok((w, h)),
        _ => err(line, format!("{what} is not <w>x<h>: {word}")),
    }
}

/// Parse a way's text. Strict by design: an unknown header key or record
/// is an error with its line number, never skipped — that is how the
/// format stays readable when it grows; a new key comes with a version
/// bump or with a player that knows it.
pub fn parse_way(name: &str, text: &str) -> Result<Way, WayError> {
    let mut version = false;
    let mut window = None;
    let mut scale = None;
    let mut view = None;
    let mut store = None;
    let mut source = None;
    let mut theme = None;
    let mut autoload = None;
    let mut records: Vec<(u64, Rec)> = Vec::new();
    let mut last_t = 0u64;
    let mut last_line = 0usize;
    for (n, raw) in text.lines().enumerate() {
        let n = n + 1;
        last_line = n;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut words = line.split_whitespace();
        let first = words.next().unwrap_or_default();
        if !version {
            if first != "uxt" {
                return err(n, "a way begins with its version line: uxt 1");
            }
            let v: u64 = num(n, words.next(), "the version")?;
            if v != 1 {
                return err(
                    n,
                    format!("version {v} is not this player's (1); a version bump is explicit"),
                );
            }
            version = true;
            continue;
        }
        if first.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            // A record: <t> <kind> <args...>.
            let t: u64 = num(n, Some(first), "the record's time")?;
            if t < last_t {
                return err(n, format!("time {t} goes backwards (after {last_t})"));
            }
            last_t = t;
            let kind = words.next().unwrap_or_default();
            let rec = match kind {
                "press" => Rec::Press(
                    num(n, words.next(), "the press's x")?,
                    num(n, words.next(), "the press's y")?,
                ),
                "move" => Rec::Move(
                    num(n, words.next(), "the move's x")?,
                    num(n, words.next(), "the move's y")?,
                ),
                "release" => Rec::Release,
                "wheel" => Rec::Wheel(
                    num(n, words.next(), "the wheel's milli")?,
                    num(n, words.next(), "the wheel's x")?,
                    num(n, words.next(), "the wheel's y")?,
                ),
                "key" => match words.next() {
                    Some(name) => Rec::Key(name.to_string()),
                    None => return err(n, "the key's name is missing"),
                },
                "resize" => {
                    let (w, h) = size_of(n, words.next(), "the new size")?;
                    Rec::Resize(w, h)
                }
                "rest" => {
                    let Some(label) = words.next() else {
                        return err(n, "the rest's label is missing");
                    };
                    match words.next() {
                        None => Rec::Rest {
                            label: label.to_string(),
                            bound_ms: None,
                            expects: true,
                        },
                        Some(bound) => {
                            let bound_ms: u64 = num(n, Some(bound), "the rest's bound")?;
                            let expects = match words.next() {
                                Some("fill") => true,
                                Some("free") => false,
                                other => {
                                    return err(
                                        n,
                                        format!("a bounded rest says fill or free, not {other:?}"),
                                    )
                                }
                            };
                            Rec::Rest {
                                label: label.to_string(),
                                bound_ms: Some(bound_ms),
                                expects,
                            }
                        }
                    }
                }
                "jump" => Rec::Jump(
                    num(n, words.next(), "the jump's latitude")?,
                    num(n, words.next(), "the jump's longitude")?,
                    num(n, words.next(), "the jump's zoom")?,
                ),
                "settle" => Rec::Settle(
                    num(n, words.next(), "the settle's zoom")?,
                    num(n, words.next(), "the settle's steps")?,
                ),
                "drain" => Rec::Drain(num(n, words.next(), "the drain's bound")?),
                "net" => match words.next() {
                    Some("down") => Rec::NetDown,
                    Some("up") => Rec::NetUp,
                    other => return err(n, format!("net goes down or up, not {other:?}")),
                },
                "source" => match words.next() {
                    Some("fault") => match words.next() {
                        Some("503") => Rec::Fault("503".into(), 0),
                        Some("stall") => {
                            Rec::Fault("stall".into(), num(n, words.next(), "the stall's bytes")?)
                        }
                        other => return err(n, format!("no source fault named {other:?}")),
                    },
                    other => return err(n, format!("source {other:?} is not a record")),
                },
                "recover" => Rec::Recover,
                other => return err(n, format!("no record named {other}")),
            };
            if words.next().is_some() {
                return err(n, format!("the {kind} record carries extra words: {line}"));
            }
            records.push((t, rec));
            continue;
        }
        // A header key.
        if !records.is_empty() {
            return err(n, format!("header key {first} after the records began"));
        }
        let dup = |n: usize, key: &str| -> Result<Way, WayError> {
            err(n, format!("header key {key} given twice"))
        };
        match first {
            "window" if window.is_some() => return dup(n, "window"),
            "window" => window = Some(size_of(n, words.next(), "the window")?),
            "scale" if scale.is_some() => return dup(n, "scale"),
            "scale" => scale = Some(num::<f32>(n, words.next(), "the scale")?),
            "view" if view.is_some() => return dup(n, "view"),
            "view" => {
                let lat: f64 = num(n, words.next(), "the view's latitude")?;
                let lon: f64 = num(n, words.next(), "the view's longitude")?;
                let z = match words.next() {
                    Some(z) if z.starts_with('z') => {
                        num::<u32>(n, Some(&z[1..]), "the view's zoom")?
                    }
                    other => return err(n, format!("the view's zoom is z<milli>, not {other:?}")),
                };
                if let Some(word) = words.next() {
                    // Rotation is in the format so a recorded globe turn
                    // has its place, but no view carries one yet.
                    let rot: i32 = match word {
                        "rot" => num(n, words.next(), "the view's rotation")?,
                        other => return err(n, format!("the view carries rot, not {other}")),
                    };
                    if rot != 0 {
                        return err(n, "no view carries a rotation yet; rot must be 0");
                    }
                }
                view = Some((lat, lon, z));
            }
            "store" if store.is_some() => return dup(n, "store"),
            "store" => match words.next() {
                Some(name) => store = Some(name.to_string()),
                None => return err(n, "the store's name is missing"),
            },
            "source" if source.is_some() => return dup(n, "source"),
            "source" => match words.next() {
                Some("local") => source = Some((0u64, 0u64)),
                Some("throttle") => {
                    let kbps: u64 = num(n, words.next(), "the throttle's kB/s")?;
                    let latency: u64 = num(n, words.next(), "the throttle's latency")?;
                    source = Some((kbps * 1000, latency));
                }
                other => return err(n, format!("the source is local or throttle, not {other:?}")),
            },
            "theme" if theme.is_some() => return dup(n, "theme"),
            "theme" => match words.next() {
                Some("light") => theme = Some(false),
                Some("dark") => theme = Some(true),
                other => return err(n, format!("the theme is light or dark, not {other:?}")),
            },
            "autoload" if autoload.is_some() => return dup(n, "autoload"),
            "autoload" => match words.next() {
                Some("on") => autoload = Some(true),
                Some("off") => autoload = Some(false),
                other => return err(n, format!("autoload is on or off, not {other:?}")),
            },
            other => return err(n, format!("no header key named {other}")),
        }
        if words.next().is_some() {
            return err(n, format!("the {first} line carries extra words: {line}"));
        }
    }
    if !version {
        return err(
            last_line.max(1),
            "a way begins with its version line: uxt 1",
        );
    }
    let Some(size) = window else {
        return err(last_line, "the header lacks window");
    };
    let Some((lat, lon, zoom_milli)) = view else {
        return err(last_line, "the header lacks view");
    };
    let Some(store) = store else {
        return err(last_line, "the header lacks store");
    };
    let Some((rate, latency_ms)) = source else {
        return err(last_line, "the header lacks source");
    };
    Ok(Way {
        name: name.to_string(),
        head: WayHead {
            store,
            rate,
            latency_ms,
            deg: (lat, lon),
            zoom_milli,
            size,
            scale: scale.unwrap_or(1.0),
            dark: theme.unwrap_or(false),
            autoload: autoload.unwrap_or(true),
        },
        records,
    })
}

impl Walk {
    /// The way this walk just ran (deliverable 4): the header from how
    /// it was built and one line per input it applied, so a coded
    /// session is dumped once and edited from then on. Only walks over
    /// a named store ([`store_recipe`]) replay; the rest dump for
    /// reading.
    pub fn way(&self) -> String {
        let h = &self.head;
        let mut out = String::new();
        out.push_str("uxt 1\n");
        out.push_str(&format!("window {}x{}\n", h.size.0, h.size.1));
        out.push_str(&format!("scale {}\n", h.scale));
        out.push_str(&format!("view {} {} z{}\n", h.deg.0, h.deg.1, h.zoom_milli));
        out.push_str(&format!("store {}\n", h.store));
        match (h.rate, h.latency_ms) {
            (0, 0) => out.push_str("source local\n"),
            (rate, latency) => {
                out.push_str(&format!("source throttle {} {latency}\n", rate / 1000));
            }
        }
        out.push_str(&format!(
            "theme {}\n",
            if h.dark { "dark" } else { "light" }
        ));
        out.push_str(&format!(
            "autoload {}\n",
            if h.autoload { "on" } else { "off" }
        ));
        out.push('\n');
        for (t, line) in &self.tape {
            out.push_str(&format!("{t} {line}\n"));
        }
        out
    }
}

/// A played way: the walk it drove and each input with its scheduled
/// time, its line and the frame count when it was applied.
pub struct Played {
    pub walk: Walk,
    pub inputs: Vec<(u64, String, usize)>,
    /// When each input was actually applied, on the walk's clock.
    pub applied: Vec<u64>,
}

/// How late an input may land before [`late_inputs`] names it: two step
/// intervals, the grid's own rounding and one step of slack.
pub const INPUT_LATE_MS: u64 = 32;

/// The inputs applied more than [`INPUT_LATE_MS`] after their time.
pub fn late_inputs(played: &Played) -> Vec<String> {
    played
        .inputs
        .iter()
        .zip(&played.applied)
        .filter(|((t, _, _), at)| at.saturating_sub(*t) > INPUT_LATE_MS)
        .map(|((t, line, _), at)| format!("{line} at {at} ms, due {t} ms"))
        .collect()
}

/// Play `way` on the window's real path: build the walk from the
/// header (over `store` instead of the named store's recipe when
/// given), then feed each record once the walk's clock reaches its
/// time. `strip` names a directory for every presented frame as a
/// small numbered image ([`Strip`]).
pub fn play(way: &Way, store: Option<&Path>, strip: Option<&Path>) -> Result<Played, String> {
    play_with(way, store, strip, Inject::None)
}

/// [`play`] with a fault injected into the walk: the rule controls run
/// on the committed way itself, so they cannot drift from it.
fn play_with(
    way: &Way,
    store: Option<&Path>,
    strip: Option<&Path>,
    inject: Inject,
) -> Result<Played, String> {
    let mut walk = walk_for_way(&way.name, &way.head, store, inject)?;
    if let Some(dir) = strip {
        std::fs::create_dir_all(dir).map_err(|e| format!("the strip directory: {e}"))?;
        walk.strip = Some(Strip::new(dir.to_path_buf()));
    }
    let mut inputs = Vec::new();
    let mut applied = Vec::new();
    for (t, rec) in &way.records {
        while walk.now_ms() < *t {
            walk.step();
            if walk.wheel_rested() {
                walk.end_wheel();
            }
        }
        // The tape keeps the SCHEDULED time: what the way says, not the
        // step grid's jitter, so a way played twice tapes identically.
        walk.tape_clock = Some(*t);
        inputs.push((*t, rec.line(), walk.frames.len()));
        applied.push(walk.now_ms());
        apply_rec(&mut walk, rec).map_err(|e| format!("the record at {t} ms: {e}"))?;
        walk.tape_clock = None;
    }
    walk.run(4);
    Ok(Played {
        walk,
        inputs,
        applied,
    })
}

fn apply_rec(walk: &mut Walk, rec: &Rec) -> Result<(), String> {
    match rec {
        Rec::Press(x, y) => walk.press(*x, *y),
        Rec::Move(x, y) => walk.pointer_move(*x, *y),
        Rec::Release => walk.release(),
        Rec::Wheel(m, x, y) => walk.wheel_input(*m, *x, *y),
        Rec::Key(name) => walk.key(name)?,
        Rec::Resize(w, h) => walk.resize(*w, *h),
        Rec::Rest {
            label,
            bound_ms,
            expects,
        } => match bound_ms {
            Some(b) => walk.rest_bounded(label, *b, *expects),
            None => walk.rest(label, *expects),
        },
        Rec::Jump(lat, lon, z) => walk.jump((*lat, *lon), *z),
        Rec::Settle(z, steps) => walk.settle_measure(*z, *steps),
        Rec::Drain(b) => walk.drain(*b),
        Rec::NetDown => walk.net_down(),
        Rec::NetUp => walk.net_up(),
        Rec::Fault(kind, bytes) => walk.source_fault(kind, *bytes)?,
        Rec::Recover => walk.recover(),
    }
    Ok(())
}

/// The proof the player is the same walk (deliverable 3): the same
/// inputs at the same tape times (within `tol_ms`; 0 for two plays of
/// one file, whose tapes carry the scheduled times), the same rests —
/// label, view, filled, the picture's pixels — and the same rule
/// results. Err names the first difference.
pub fn equivalent(
    a: &Walk,
    va: &[Verdict],
    b: &Walk,
    vb: &[Verdict],
    tol_ms: u64,
) -> Result<(), String> {
    if a.tape.len() != b.tape.len() {
        return Err(format!("{} inputs against {}", a.tape.len(), b.tape.len()));
    }
    for (i, ((ta, la), (tb, lb))) in a.tape.iter().zip(&b.tape).enumerate() {
        if la != lb {
            return Err(format!("input {i}: {la} against {lb}"));
        }
        if ta.abs_diff(*tb) > tol_ms {
            return Err(format!(
                "input {i} ({la}): at {ta} ms against {tb} ms, over the {tol_ms} ms tolerance"
            ));
        }
    }
    same_frames(a, b)?;
    if a.tape_applied.len() != b.tape_applied.len() {
        return Err(format!(
            "{} applied inputs against {}",
            a.tape_applied.len(),
            b.tape_applied.len()
        ));
    }
    for (i, (x, y)) in a.tape_applied.iter().zip(&b.tape_applied).enumerate() {
        if x.abs_diff(*y) > tol_ms {
            return Err(format!(
                "input {i} applied at {x} ms against {y} ms, over the {tol_ms} ms tolerance"
            ));
        }
    }
    if a.checks.len() != b.checks.len() {
        return Err(format!(
            "{} rests against {}",
            a.checks.len(),
            b.checks.len()
        ));
    }
    for (i, (ca, cb)) in a.checks.iter().zip(&b.checks).enumerate() {
        if ca.label != cb.label {
            return Err(format!("rest {i}: {} against {}", ca.label, cb.label));
        }
        if ca.centre != cb.centre || ca.zoom_milli != cb.zoom_milli {
            return Err(format!(
                "rest {} at {},{} z{} against {},{} z{}",
                ca.label,
                ca.centre.x,
                ca.centre.y,
                ca.zoom_milli,
                cb.centre.x,
                cb.centre.y,
                cb.zoom_milli
            ));
        }
        if ca.filled != cb.filled {
            return Err(format!(
                "rest {}: filled {} against {}",
                ca.label, ca.filled, cb.filled
            ));
        }
        if super::load_walk::hash_of(&ca.crop) != super::load_walk::hash_of(&cb.crop) {
            let (w, _) = a.app.view.size();
            let w = w.max(1) as usize;
            let differ: Vec<usize> = ca
                .crop
                .chunks_exact(4)
                .zip(cb.crop.chunks_exact(4))
                .enumerate()
                .filter(|(_, (x, y))| x != y)
                .map(|(i, _)| i)
                .collect();
            let (x0, x1) = differ
                .iter()
                .fold((usize::MAX, 0), |(l, h), i| (l.min(i % w), h.max(i % w)));
            let (y0, y1) = (
                differ.first().map_or(0, |i| i / w),
                differ.last().map_or(0, |i| i / w),
            );
            return Err(format!(
                "rest {}: the pictures differ in {} pixels, x {x0}..{x1}, y {y0}..{y1}",
                ca.label,
                differ.len()
            ));
        }
    }
    if va.len() != vb.len() {
        return Err(format!("{} rules against {}", va.len(), vb.len()));
    }
    for (x, y) in va.iter().zip(vb) {
        if x.rule != y.rule || x.pass != y.pass {
            return Err(format!(
                "rule {} {} against {} {}",
                x.rule,
                if x.pass { "pass" } else { "FAIL" },
                y.rule,
                if y.pass { "pass" } else { "FAIL" }
            ));
        }
    }
    Ok(())
}

/// The presented frames of two walks, one by one: how many, the view
/// each shows, and what each drew (tiles, memo rides, whole curved draws).
fn same_frames(a: &Walk, b: &Walk) -> Result<(), String> {
    let shown = |w: &'_ Walk| -> Vec<_> {
        w.frames
            .iter()
            .filter(|f| f.drew)
            .map(|f| {
                let (centre, zoom) = f.drawn_view.unwrap_or((f.centre, f.zoom_milli));
                (centre.x, centre.y, zoom, f.tiles, f.memo, f.whole)
            })
            .collect()
    };
    let (fa, fb) = (shown(a), shown(b));
    if fa.len() != fb.len() {
        return Err(format!(
            "{} presented frames against {}",
            fa.len(),
            fb.len()
        ));
    }
    for (n, (x, y)) in fa.iter().zip(&fb).enumerate() {
        if x != y {
            return Err(format!("frame {n}: {x:?} against {y:?}"));
        }
    }
    Ok(())
}

/// A way's verdicts: the load walk's rules, and `input_on_time`, which
/// names a record the player applied later than the step grid explains.
pub fn way_rules(played: &Played) -> Vec<Verdict> {
    let mut out = rules(&played.walk);
    let late = late_inputs(played);
    out.push(Verdict {
        session: played.walk.name.clone(),
        rule: "input_on_time",
        pass: late.is_empty(),
        value: format!("{} late inputs", late.len()),
        limit: format!("0 over {INPUT_LATE_MS} ms"),
        note: late.into_iter().take(3).collect::<Vec<_>>().join("; "),
        image: String::new(),
        zoom: String::new(),
    });
    out
}

/// The committed ways' directory.
pub fn ways_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/ways")
}

/// Play a committed way for a session set ([`run_set`]): the file is
/// the one source of the session.
pub fn play_committed(name: &str) -> Walk {
    let path = ways_dir().join(format!("{name}.uxt"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("the way {}: {e}", path.display()));
    let way = parse_way(name, &text).unwrap_or_else(|e| panic!("the way {name}: {e}"));
    play(&way, None, None)
        .unwrap_or_else(|e| panic!("the way {name}: {e}"))
        .walk
}

/// `frames.tsv` of a walk: one line a presented frame, and each presented
/// frame's index into [`Walk::frames`] with its time. `draw_ms` is the one
/// measured column; every other column is the way's own.
pub fn frames_tsv(walk: &Walk) -> (String, Vec<(usize, u64)>) {
    let strip_files = walk.strip.as_ref().map_or(0, |s| s.files);
    let mut frames = String::from(
        "frame\tt_ms\tcentre_x\tcentre_y\tzoom_milli\tdraw_ms\ttiles\tmemo\twhole\tmissing\timage\n",
    );
    let mut presented = Vec::new();
    for (i, f) in walk.frames.iter().enumerate() {
        if !f.drew {
            continue;
        }
        let n = presented.len() as u64;
        presented.push((i, f.t));
        let (centre, zoom) = f.drawn_view.unwrap_or((f.centre, f.zoom_milli));
        let image = match n < strip_files {
            true => format!("f{n:05}"),
            false => String::new(),
        };
        frames.push_str(&format!(
            "{n}\t{}\t{}\t{}\t{}\t{:.1}\t{}\t{}\t{}\t{}\t{image}\n",
            f.t,
            centre.x,
            centre.y,
            zoom,
            f.draw_ms.unwrap_or(0.0),
            f.tiles,
            f.memo,
            f.whole,
            f.missing
        ));
    }
    (frames, presented)
}

/// `frames.tsv` without its one measured column, `draw_ms`: what two plays
/// of one way must agree on byte for byte.
pub fn frames_identity(tsv: &str) -> String {
    let mut out = String::with_capacity(tsv.len());
    for line in tsv.lines() {
        let cells: Vec<&str> = line.split('\t').collect();
        for (i, cell) in cells.iter().enumerate() {
            if i == 5 {
                continue;
            }
            if i > 0 {
                out.push('\t');
            }
            out.push_str(cell);
        }
        out.push('\n');
    }
    out
}

/// A committed way played under `session`'s name with `inject`.
pub fn play_injected(name: &str, session: &str, inject: Inject) -> Walk {
    let path = ways_dir().join(format!("{name}.uxt"));
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("the way {}: {e}", path.display()));
    let way = parse_way(session, &text).unwrap_or_else(|e| panic!("the way {name}: {e}"));
    play_with(&way, None, None, inject)
        .unwrap_or_else(|e| panic!("the way {name}: {e}"))
        .walk
}

/// Write a played way's outputs under `out`: `frames.tsv` (one line a
/// presented frame: when, the view it shows, its draw time, what it
/// drew — tiles, memo rides, whole curved draws), `inputs.tsv` (each
/// input and the presented frame that first reflected it), the rest
/// pictures and per-frame trace as the load walk writes them, and the
/// verdict rows.
pub fn write_play(played: &Played, verdicts: &[Verdict], out: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(out)?;
    let walk = &played.walk;
    let mut rows = String::new();
    write_out(walk, verdicts, Some(out), &mut rows);
    std::fs::write(out.join(format!("rows-ux-{}.tsv", walk.name)), rows)?;
    let (frames, presented) = frames_tsv(walk);
    std::fs::write(out.join("frames.tsv"), frames)?;
    let mut inputs = String::from("t_ms\tapplied_ms\trecord\tframe\tframe_t_ms\n");
    for ((t, line, at), applied) in played.inputs.iter().zip(&played.applied) {
        let first = presented.iter().position(|(i, _)| *i >= *at);
        let (frame, frame_t) = match first {
            Some(n) => (format!("{n}"), format!("{}", presented[n].1)),
            None => (String::new(), String::new()),
        };
        inputs.push_str(&format!("{t}\t{applied}\t{line}\t{frame}\t{frame_t}\n"));
    }
    std::fs::write(out.join("inputs.tsv"), inputs)?;
    if let Some(strip) = &walk.strip {
        let minutes = walk.frames.last().map_or(0, |f| f.t) as f64 / 60_000.0;
        let a_minute = strip.bytes as f64 / minutes.max(1.0 / 60.0);
        std::fs::write(
            out.join("strip.txt"),
            format!(
                "frames={} files={} bytes={} capped={} bytes_a_minute={:.0}\n",
                strip.seen, strip.files, strip.bytes, strip.capped, a_minute
            ),
        )?;
    }
    Ok(())
}

/// The player as `just ux-walk --play <way>` runs it: the way from
/// `LOQUAX_UX_WALK_PLAY`, the store override from
/// `LOQUAX_UX_WALK_STORE`, the outputs under `LOQUAX_UX_WALK_OUT`.
/// Without a way named, the committed ways must parse and name known
/// stores — the cheap check every `cargo test` run makes.
#[test]
fn the_ux_walk_plays_a_way() {
    let Some(path) = std::env::var_os("LOQUAX_UX_WALK_PLAY").map(PathBuf::from) else {
        for name in ["patchwork", "settle-ladder"] {
            let path = ways_dir().join(format!("{name}.uxt"));
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("the committed way {}: {e}", path.display()));
            let way = parse_way(name, &text).unwrap_or_else(|e| panic!("the way {name}: {e}"));
            store_recipe(&way.head.store).unwrap_or_else(|e| panic!("the way {name}: {e}"));
        }
        return;
    };
    let name = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "way".into());
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("the way {}: {e}", path.display()));
    let way = parse_way(&name, &text).unwrap_or_else(|e| panic!("{e}"));
    let store = std::env::var_os("LOQUAX_UX_WALK_STORE").map(PathBuf::from);
    let out = std::env::var_os("LOQUAX_UX_WALK_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/ux-walk"));
    let played =
        play(&way, store.as_deref(), Some(&out.join("frames"))).unwrap_or_else(|e| panic!("{e}"));
    let verdicts = way_rules(&played);
    write_play(&played, &verdicts, &out).expect("the outputs");
    let mut failed = Vec::new();
    for v in &verdicts {
        eprintln!(
            "ux-walk {} {}: {} ({}; limit {}) {}",
            v.session,
            v.rule,
            if v.pass { "pass" } else { "FAIL" },
            v.value,
            v.limit,
            v.note
        );
        if !v.pass {
            failed.push(format!(
                "{} {}: {} (limit {})",
                v.session, v.rule, v.value, v.limit
            ));
        }
    }
    assert!(
        failed.is_empty(),
        "the way's rules failed:\n{}",
        failed.join("\n")
    );
}

/// Dump a session as a way: `LOQUAX_UX_WALK_DUMP=<set>:<file>` runs
/// [`run_set`]'s single-session set and writes the way it ran.
#[test]
fn dump_a_way() {
    let Some(spec) = std::env::var_os("LOQUAX_UX_WALK_DUMP") else {
        eprintln!("ux-walk dump: set LOQUAX_UX_WALK_DUMP=<set>:<file> to dump a session");
        return;
    };
    let spec = spec.to_string_lossy().into_owned();
    let (set, file) = spec
        .split_once(':')
        .expect("LOQUAX_UX_WALK_DUMP is <set>:<file>");
    let (walk, _) = run_set(set).pop().expect("one session");
    std::fs::write(file, walk.way()).expect("the way file");
    eprintln!("ux-walk dumped {set} to {file}");
}

/// The equivalence run: `LOQUAX_UX_WALK_MATCH=<set>:<file>` plays the
/// way and runs the session set, and both must be the same walk
/// ([`equivalent`]; 400 ms of input-time tolerance, since a session's
/// own tape carries the step grid's jitter).
#[test]
fn a_played_way_matches_its_session() {
    let Some(spec) = std::env::var_os("LOQUAX_UX_WALK_MATCH") else {
        eprintln!("ux-walk match: set LOQUAX_UX_WALK_MATCH=<set>:<file> to prove a way");
        return;
    };
    let spec = spec.to_string_lossy().into_owned();
    let (set, file) = spec
        .split_once(':')
        .expect("LOQUAX_UX_WALK_MATCH is <set>:<file>");
    let text = std::fs::read_to_string(file).expect("the way file");
    let way = parse_way(set, &text).unwrap_or_else(|e| panic!("{e}"));
    let played = play(&way, None, None).unwrap_or_else(|e| panic!("{e}"));
    let vp = rules(&played.walk);
    let (coded, vc) = run_set(set).pop().expect("one session");
    if let Err(what) = equivalent(&coded, &vc, &played.walk, &vp, 400) {
        panic!("the played way is not the session: {what}");
    }
    eprintln!(
        "ux-walk match {set}: {} inputs, {} rests, {} rules are the same walk",
        coded.tape.len(),
        coded.checks.len(),
        vc.len()
    );
}

/// A small way over loading ground: enough for the player's own
/// controls without the committed ways' minutes.
const TINY_WAY: &str = "\
uxt 1
window 480x360
view 52.4715 13.3 z13000
store fresh
source local

100 wheel 1000 240 180
800 rest z14 20000 fill
900 press 240 180
916 move 232 180
932 move 224 180
948 move 216 180
964 move 208 180
980 release
1400 rest east 20000 fill
";

/// The positive and the negative control of the parser: a malformed way
/// is refused with its line number, a well-formed one parses.
#[test]
fn a_malformed_way_is_refused_with_its_line_number() {
    parse_way("tiny", TINY_WAY).expect("the well-formed way parses");
    let cases: &[(&str, usize, &str)] = &[
        ("uxt 2\nwindow 1x1\n", 1, "version 2"),
        ("uxt 1\ncolour blue\n", 2, "no header key named colour"),
        (
            "uxt 1\nwindow 1x1\n5 teleport 1 2\n",
            3,
            "no record named teleport",
        ),
        (
            "uxt 1\nwindow 1x1\n500 release\n400 release\n",
            4,
            "backwards",
        ),
        (
            "uxt 1\nwindow 1x1\nview 52 13 z13000\nsource local\n1 release\n",
            5,
            "store",
        ),
        ("uxt 1\nwindow 1x1\n5 press abc 2\n", 3, "not a number"),
        (
            "uxt 1\nwindow 1x1\nview 52 13 z13000 rot 90\n",
            3,
            "rot must be 0",
        ),
        (
            "uxt 1\nwindow 1x1\n5 rest here 100 maybe\n",
            3,
            "fill or free",
        ),
    ];
    for (text, line, what) in cases {
        let e = parse_way("bad", text).expect_err("the malformed way must be refused");
        assert_eq!(e.line, *line, "the wrong line for {what}: {e}");
        assert!(e.what.contains(what), "the error does not name {what}: {e}");
    }
}

/// A way round-trips through its text: parse, render, parse again —
/// with every record kind and header option the format has.
#[test]
fn a_way_round_trips_through_its_text() {
    let every = "\
uxt 1
window 800x600
scale 1.5
view 51.95 12.8 z8000 rot 0
store ladder-16
source throttle 200 40
theme dark
autoload off

0 rest start 1500 free
100 jump 52.4715 13.3 10
200 key zoom-in
300 press 400 300
316 move 392 300
400 release
500 wheel -1000 400 300
700 resize 640x480
800 settle 10 60
900 rest later
1000 net down
1100 source fault 503
1200 source fault stall 120000
1300 net up
1400 recover
1500 drain 6000
";
    for (name, source) in [("tiny", TINY_WAY), ("every", every)] {
        let way = parse_way(name, source).expect("parses");
        let mut text = String::from("uxt 1\n");
        text.push_str(&format!("window {}x{}\n", way.head.size.0, way.head.size.1));
        text.push_str(&format!("scale {}\n", way.head.scale));
        text.push_str(&format!(
            "view {} {} z{}\n",
            way.head.deg.0, way.head.deg.1, way.head.zoom_milli
        ));
        text.push_str(&format!("store {}\n", way.head.store));
        match (way.head.rate, way.head.latency_ms) {
            (0, 0) => text.push_str("source local\n"),
            (rate, latency) => {
                text.push_str(&format!("source throttle {} {latency}\n", rate / 1000));
            }
        }
        text.push_str(&format!(
            "theme {}\nautoload {}\n",
            if way.head.dark { "dark" } else { "light" },
            if way.head.autoload { "on" } else { "off" }
        ));
        for (t, rec) in &way.records {
            text.push_str(&format!("{t} {}\n", rec.line()));
        }
        let again = parse_way(name, &text).expect("the rendered way parses");
        assert_eq!(way.head, again.head, "{name}");
        assert_eq!(way.records, again.records, "{name}");
    }
}

/// The player's own controls (deliverable 5): a way played twice gives
/// the same walk — the same tape, the same rest pictures, the same
/// rule results — and a way with a shifted input time fails the
/// equivalence (the positive control: the comparison must see time).
#[test]
fn a_way_played_twice_matches_and_a_shifted_time_does_not() {
    let way = parse_way("tiny", TINY_WAY).expect("parses");
    let a = play(&way, None, None).expect("plays");
    let va = rules(&a.walk);
    let b = play(&way, None, None).expect("plays");
    let vb = rules(&b.walk);
    if let Err(what) = equivalent(&a.walk, &va, &b.walk, &vb, 0) {
        panic!("the same way played twice differs: {what}");
    }
    let shifted = parse_way(
        "tiny-shifted",
        &TINY_WAY.replace("\n1400 rest", "\n2900 rest"),
    )
    .expect("parses");
    let c = play(&shifted, None, None).expect("plays");
    let vc = rules(&c.walk);
    let what = equivalent(&a.walk, &va, &c.walk, &vc, 0)
        .expect_err("a shifted input time must fail the equivalence");
    assert!(
        what.contains("ms"),
        "the failure does not name the time: {what}"
    );
}

/// Order 2028, condition 1: the same way played twice writes the same
/// `frames.tsv` file, byte for byte, but for the measured `draw_ms`.
#[test]
fn a_way_played_twice_writes_the_same_frames() {
    let way = parse_way("tiny", TINY_WAY).expect("parses");
    let dir = tempfile::tempdir().expect("a directory");
    let mut files = Vec::new();
    for side in ["a", "b"] {
        let played = play(&way, None, None).expect("plays");
        let verdicts = rules(&played.walk);
        let out = dir.path().join(side);
        write_play(&played, &verdicts, &out).expect("the outputs");
        files.push(std::fs::read_to_string(out.join("frames.tsv")).expect("frames.tsv"));
    }
    let (ia, ib) = (frames_identity(&files[0]), frames_identity(&files[1]));
    assert!(ia.lines().count() > 1, "the way presented no frame");
    if ia != ib {
        let at = ia.lines().zip(ib.lines()).position(|(x, y)| x != y);
        panic!(
            "two plays differ at line {at:?} ({} against {} lines):\n{:?}\n{:?}",
            ia.lines().count(),
            ib.lines().count(),
            at.and_then(|n| ia.lines().nth(n)),
            at.and_then(|n| ib.lines().nth(n)),
        );
    }
}

/// The committed ways land every input on time.
#[test]
fn the_committed_ways_land_their_inputs_on_time() {
    for name in ["patchwork", "settle-ladder"] {
        let text = std::fs::read_to_string(ways_dir().join(format!("{name}.uxt"))).expect("way");
        let played = play(&parse_way(name, &text).expect("parses"), None, None).expect("plays");
        assert_eq!(late_inputs(&played), Vec::<String>::new(), "{name}");
    }
}

/// The committed ways are as repeatable as the small one.
#[test]
fn a_committed_way_played_twice_writes_the_same_frames() {
    for name in ["patchwork", "settle-ladder"] {
        let a = play_committed(name);
        let b = play_committed(name);
        let (fa, _) = frames_tsv(&a);
        let (fb, _) = frames_tsv(&b);
        assert!(fa.lines().count() > 1, "{name} presented no frame");
        assert_eq!(frames_identity(&fa), frames_identity(&fb), "{name}");
    }
}

/// Order 2028, condition 2: a drag whose moves arrive as one, with the
/// same rests and the same tape, is not the same walk. The patchwork's
/// drag draws on its moves; a small drag inside the frame's margin would
/// present the same frames either way.
#[test]
fn a_coalesced_drag_is_not_the_same_walk() {
    let text = std::fs::read_to_string(ways_dir().join("patchwork.uxt")).expect("the way");
    let way = parse_way("patchwork", &text).expect("parses");
    let a = play(&way, None, None).expect("plays");
    let va = rules(&a.walk);
    let coalesced: String = text
        .lines()
        .filter(|l| {
            let mut w = l.split_whitespace();
            let t = w.next().and_then(|t| t.parse::<u64>().ok());
            !(w.next() == Some("move") && t.is_some_and(|t| (1622..=1947).contains(&t)))
        })
        .map(|l| format!("{l}\n"))
        .collect();
    let way = parse_way("patchwork", &coalesced).expect("parses");
    assert!(
        way.records.len() < text.lines().count() - 20,
        "moves removed"
    );
    let mut b = play(&way, None, None).expect("plays");
    let vb = rules(&b.walk);
    b.walk.tape = a.walk.tape.clone();
    let what = equivalent(&a.walk, &va, &b.walk, &vb, 0)
        .expect_err("a coalesced drag must fail the equivalence");
    assert!(what.contains("frame"), "not named as a frame: {what}");
}

/// Order 2028, condition 3: a record that lands late is named, with
/// when it was due and when it was applied.
#[test]
fn a_record_that_lands_late_is_named() {
    let text = "uxt 1\nwindow 480x360\nview 52.4715 13.3 z13000\nstore fresh\nsource local\n\n\
                100 rest first 1500 free\n101 press 240 180\n102 release\n";
    let played = play(&parse_way("late", text).expect("parses"), None, None).expect("plays");
    let late = late_inputs(&played);
    assert!(
        late.iter()
            .any(|l| l.starts_with("press") && l.ends_with("due 101 ms")),
        "the late press is not named: {late:?}"
    );
}

/// The player's wait: no input is applied before its time, and on a way
/// with room between its records each lands within the step grid.
#[test]
fn an_input_is_applied_at_its_time() {
    let way = parse_way("tiny", TINY_WAY).expect("parses");
    let played = play(&way, None, None).expect("plays");
    assert_eq!(played.applied.len(), way.records.len());
    let walked = played.walk.frames.len();
    assert!(walked > 40, "the wait loop stepped only {walked} frames");
    for ((t, line, _), at) in played.inputs.iter().zip(&played.applied) {
        assert!(at >= t, "{line} applied at {at} ms, before its {t} ms");
    }
    assert_eq!(late_inputs(&played), Vec::<String>::new());
}
