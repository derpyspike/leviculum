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
//! clock reaches the record's time.
//!
//! A way runs on a virtual clock (order 2028), so its frames do not
//! depend on the host. What "the same walk" means, exactly
//! ([`equivalent`]): the same inputs applied at the same times, the same
//! presented frames (view, tiles, memo rides, whole draws), the same rests
//! (label, view, filled, picture pixels), and the same rule results.
//! `draw_ms` is the one measured column of `frames.tsv`.

use std::path::{Path, PathBuf};

use super::load_walk::{
    judge, rules, run_set, store_recipe, walk_for_way, write_out, Inject, StoreRecipe, Strip,
    Verdict, ViewKey, Walk,
};

/// A way's header: what the walk is built from before any record plays.
#[derive(Clone, Debug, PartialEq)]
pub struct WayHead {
    /// The store by NAME ([`store_recipe`]), never a path: `fresh`,
    /// `patchwork-<n>`, `ladder-<n>`; since order 1991 also
    /// `grown-small`, `grown-<seed>-<minutes>` and `lived:<name>`.
    pub store: String,
    /// The `stores` line (order 1991): the stores of this way's matrix,
    /// as written ([`expand_stores`]). Empty when the way declares none.
    pub stores: Vec<String>,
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
    /// The link breaks after this many more bytes, 0 for now.
    NetDown(u64),
    NetUp,
    /// An injected source fault: `503`, or `stall` with the bytes the
    /// source still sends before holding.
    Fault(String, u64),
    /// Hands off until the view fills or the recovery bound passes,
    /// after a `net up` ([`Walk::await_recovery`]).
    Recover,
}

impl Rec {
    /// The record as a way's text says it, without its time. A rest
    /// without a bound is taped with the bound it derived, so its dump
    /// names that bound; every other record dumps as this line.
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
            Rec::NetDown(0) => "net down".into(),
            Rec::NetDown(n) => format!("net down {n}"),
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

/// A number within `lo..=hi`. A NaN compares false and is refused with
/// the infinities.
fn within<T>(line: usize, word: Option<&str>, what: &str, lo: T, hi: T) -> Result<T, WayError>
where
    T: std::str::FromStr + PartialOrd + Copy + std::fmt::Display,
{
    let v: T = num(line, word, what)?;
    if v >= lo && v <= hi {
        return Ok(v);
    }
    err(line, format!("{what} is {v}, outside {lo} to {hi}"))
}

/// The longest time a way speaks of: a day, in milliseconds.
const MAX_MS: u64 = 86_400_000;
/// The largest pane side, pixels.
const MAX_PANE: u32 = 8192;
/// The deepest zoom a view or a jump names, whole steps.
const MAX_ZOOM_STEP: u8 = 20;
/// How far outside the pane a pointer may be, pixels.
const MAX_POINTER: f32 = 100_000.0;
/// The largest wheel turn, thousandths of a step.
const MAX_WHEEL: i32 = 100_000;
/// The most steps a settle measures.
const MAX_SETTLE_STEPS: u32 = 100_000;
/// The most bytes a fault counts.
const MAX_FAULT_BYTES: u64 = 1 << 40;
/// The fastest throttle, kB/s, and the longest latency, ms.
const MAX_THROTTLE_KBPS: u64 = 10_000_000;
const MAX_LATENCY_MS: u64 = 60_000;
/// The most regions a named store is cut into.
const MAX_STORE_REGIONS: usize = 64;
/// The longest wander a grown store's name may ask for.
const MAX_GROWN_MINUTES: u32 = 240;
/// The latitude Web Mercator ends at.
const MAX_LAT: f64 = 85.051_13;
/// The longest rest label.
const MAX_LABEL: usize = 64;
/// The keys of the map's keymap ([`Walk::key`]).
const MAP_KEYS: [&str; 7] = ["zoom-in", "zoom-out", "left", "right", "up", "down", "fit"];

fn size_of(line: usize, word: Option<&str>, what: &str) -> Result<(u32, u32), WayError> {
    let word = match word {
        Some(w) => w,
        None => return err(line, format!("{what} is missing")),
    };
    let Some((w, h)) = word.split_once('x') else {
        return err(line, format!("{what} is not <w>x<h>: {word}"));
    };
    Ok((
        within(line, Some(w), what, 1, MAX_PANE)?,
        within(line, Some(h), what, 1, MAX_PANE)?,
    ))
}

/// A pointer coordinate.
fn coord(line: usize, word: Option<&str>, what: &str) -> Result<f32, WayError> {
    within(line, word, what, -MAX_POINTER, MAX_POINTER)
}

/// A latitude and a longitude, in degrees.
fn place<'a>(
    line: usize,
    words: &mut impl Iterator<Item = &'a str>,
    what: &str,
) -> Result<(f64, f64), WayError> {
    Ok((
        within(
            line,
            words.next(),
            &format!("{what}'s latitude"),
            -MAX_LAT,
            MAX_LAT,
        )?,
        within(
            line,
            words.next(),
            &format!("{what}'s longitude"),
            -180.0,
            180.0,
        )?,
    ))
}

/// A rest's label: it becomes part of a picture's file name.
fn label_of(line: usize, word: Option<&str>) -> Result<String, WayError> {
    let Some(label) = word else {
        return err(line, "the rest's label is missing");
    };
    let safe = label.len() <= MAX_LABEL
        && !label.starts_with('.')
        && label
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if !safe {
        return err(
            line,
            format!("the rest's label is no safe file name part: {label}"),
        );
    }
    Ok(label.to_string())
}

/// A store's name: a known recipe of a size the walk can cut.
fn store_of(line: usize, word: Option<&str>) -> Result<String, WayError> {
    let Some(name) = word else {
        return err(line, "the store's name is missing");
    };
    if let Ok(StoreRecipe::Grown(_, minutes)) = store_recipe(name) {
        if !(1..=MAX_GROWN_MINUTES).contains(&minutes) {
            return err(
                line,
                format!(
                    "the store {name} grows {minutes} minutes, outside 1 to {MAX_GROWN_MINUTES}"
                ),
            );
        }
    }
    let count = match store_recipe(name) {
        Ok(
            StoreRecipe::Fresh
            | StoreRecipe::GrowGround
            | StoreRecipe::Grown(..)
            | StoreRecipe::Lived(_),
        ) => 1,
        Ok(StoreRecipe::Patchwork(n) | StoreRecipe::Ladder(n)) => n,
        Err(e) => return err(line, e),
    };
    if !(1..=MAX_STORE_REGIONS).contains(&count) {
        return err(
            line,
            format!("the store {name} has {count} regions, outside 1 to {MAX_STORE_REGIONS}"),
        );
    }
    Ok(name.to_string())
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
    let mut stores: Option<Vec<String>> = None;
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
            if let Some(extra) = words.next() {
                return err(n, format!("the version line carries extra words: {extra}"));
            }
            version = true;
            continue;
        }
        if first.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            // A record: <t> <kind> <args...>.
            let t: u64 = within(n, Some(first), "the record's time", 0, MAX_MS)?;
            if t < last_t {
                return err(n, format!("time {t} goes backwards (after {last_t})"));
            }
            last_t = t;
            let kind = words.next().unwrap_or_default();
            let rec = match kind {
                "press" => Rec::Press(
                    coord(n, words.next(), "the press's x")?,
                    coord(n, words.next(), "the press's y")?,
                ),
                "move" => Rec::Move(
                    coord(n, words.next(), "the move's x")?,
                    coord(n, words.next(), "the move's y")?,
                ),
                "release" => Rec::Release,
                "wheel" => Rec::Wheel(
                    within(n, words.next(), "the wheel's milli", -MAX_WHEEL, MAX_WHEEL)?,
                    coord(n, words.next(), "the wheel's x")?,
                    coord(n, words.next(), "the wheel's y")?,
                ),
                "key" => match words.next() {
                    Some(name) if MAP_KEYS.contains(&name) => Rec::Key(name.to_string()),
                    Some(name) => return err(n, format!("no key named {name}")),
                    None => return err(n, "the key's name is missing"),
                },
                "resize" => {
                    let (w, h) = size_of(n, words.next(), "the new size")?;
                    Rec::Resize(w, h)
                }
                "rest" => {
                    let label = label_of(n, words.next())?;
                    match words.next() {
                        None => Rec::Rest {
                            label,
                            bound_ms: None,
                            expects: true,
                        },
                        Some(bound) => {
                            let bound_ms = within(n, Some(bound), "the rest's bound", 0, MAX_MS)?;
                            // `rest <label> <bound_ms>` holds the rest to
                            // its bound, as `fill` says.
                            let expects = match words.next() {
                                None | Some("fill") => true,
                                Some("free") => false,
                                other => {
                                    return err(
                                        n,
                                        format!("a bounded rest says fill or free, not {other:?}"),
                                    )
                                }
                            };
                            Rec::Rest {
                                label,
                                bound_ms: Some(bound_ms),
                                expects,
                            }
                        }
                    }
                }
                "jump" => {
                    let (lat, lon) = place(n, &mut words, "the jump")?;
                    Rec::Jump(
                        lat,
                        lon,
                        within(n, words.next(), "the jump's zoom", 0, MAX_ZOOM_STEP)?,
                    )
                }
                "settle" => Rec::Settle(
                    within(n, words.next(), "the settle's zoom", 0, MAX_ZOOM_STEP)?,
                    within(n, words.next(), "the settle's steps", 1, MAX_SETTLE_STEPS)?,
                ),
                "drain" => Rec::Drain(within(n, words.next(), "the drain's bound", 0, MAX_MS)?),
                "net" => match words.next() {
                    Some("down") => Rec::NetDown(match words.next() {
                        None => 0,
                        word => within(n, word, "the bytes before the break", 0, MAX_FAULT_BYTES)?,
                    }),
                    Some("up") => Rec::NetUp,
                    other => return err(n, format!("net goes down or up, not {other:?}")),
                },
                "source" => match words.next() {
                    Some("fault") => match words.next() {
                        Some("503") => Rec::Fault("503".into(), 0),
                        Some("stall") => Rec::Fault(
                            "stall".into(),
                            within(n, words.next(), "the stall's bytes", 0, MAX_FAULT_BYTES)?,
                        ),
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
            "scale" => scale = Some(within(n, words.next(), "the scale", 0.25f32, 8.0)?),
            "view" if view.is_some() => return dup(n, "view"),
            "view" => {
                let (lat, lon) = place(n, &mut words, "the view")?;
                let z = match words.next() {
                    Some(z) if z.starts_with('z') => within(
                        n,
                        Some(&z[1..]),
                        "the view's zoom",
                        0,
                        u32::from(MAX_ZOOM_STEP) * 1000,
                    )?,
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
            "store" => store = Some(store_of(n, words.next())?),
            "stores" if stores.is_some() => return dup(n, "stores"),
            "stores" => {
                let mut list = Vec::new();
                for word in words.by_ref() {
                    if !matches!(word, "own" | "default" | "empty") {
                        store_of(n, Some(word))?;
                    }
                    list.push(word.to_string());
                }
                if list.is_empty() {
                    return err(n, "the stores line names no store");
                }
                stores = Some(list);
            }
            "source" if source.is_some() => return dup(n, "source"),
            "source" => match words.next() {
                Some("local") => source = Some((0u64, 0u64)),
                Some("throttle") => {
                    let kbps =
                        within(n, words.next(), "the throttle's kB/s", 0, MAX_THROTTLE_KBPS)?;
                    let latency =
                        within(n, words.next(), "the throttle's latency", 0, MAX_LATENCY_MS)?;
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
            stores: stores.unwrap_or_default(),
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
    /// a named store ([`store_recipe`]) replay: any other walk is refused
    /// ([`Walk::way_refusal`]) rather than dumped as a way that plays
    /// different ground.
    pub fn way(&self) -> Result<String, String> {
        if let Some(why) = self.way_refusal() {
            return Err(why);
        }
        let h = &self.head;
        let mut out = String::new();
        out.push_str("uxt 1\n");
        out.push_str(&format!("window {}x{}\n", h.size.0, h.size.1));
        out.push_str(&format!("scale {}\n", h.scale));
        out.push_str(&format!("view {} {} z{}\n", h.deg.0, h.deg.1, h.zoom_milli));
        out.push_str(&format!("store {}\n", h.store));
        if !h.stores.is_empty() {
            out.push_str(&format!("stores {}\n", h.stores.join(" ")));
        }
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
        for (t, (_, line)) in self.tape_due.iter().zip(&self.tape) {
            out.push_str(&format!("{t} {line}\n"));
        }
        Ok(out)
    }
}

/// A played way: the walk it drove and each input with its scheduled
/// time, its line and the frame count when it was applied.
pub struct Played {
    pub walk: Walk,
    pub inputs: Vec<(u64, String, usize)>,
    /// When each input was actually applied, on the walk's clock.
    pub applied: Vec<u64>,
    /// For an input that moved the view: the view before it. `None` for
    /// an input with no visible effect.
    pub effects: Vec<Option<ViewKey>>,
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
    let mut effects = Vec::new();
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
        // A rest, a settle, a drain or a recovery steps on its own and
        // only shows what earlier inputs asked for.
        let inert = matches!(
            rec,
            Rec::Rest { .. } | Rec::Settle(..) | Rec::Drain(_) | Rec::Recover
        );
        // Each is its own time, whatever of the wheel's timer is left:
        // its steps are not the glide's (order 2028 for the rest, 2091
        // for the other three).
        if inert {
            walk.end_wheel();
        }
        let before = walk.view_key();
        apply_rec(&mut walk, rec).map_err(|e| format!("the record at {t} ms: {e}"))?;
        walk.tape_clock = None;
        effects.push(before.filter(|b| !inert && walk.view_key().as_ref() != Some(b)));
    }
    walk.run(4);
    Ok(Played {
        walk,
        inputs,
        applied,
        effects,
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
        Rec::NetDown(n) => walk.net_down(*n),
        Rec::NetUp => walk.net_up(),
        Rec::Fault(kind, bytes) => walk.source_fault(kind, *bytes)?,
        Rec::Recover => walk.recover(),
    }
    Ok(())
}

/// The proof the player is the same walk (deliverable 3): the same
/// inputs applied at the same times (within `tol_ms`) and scheduled at the
/// same times, the same presented frames, the same rests — label, view,
/// filled, the picture's pixels — and the same rule results. Err names
/// the first difference.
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
    if a.tape_due != b.tape_due {
        return Err("the inputs' scheduled times differ".to_string());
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
        // A rule over measured time says how this host drew, not what the
        // way did: it cannot decide whether two plays are the same.
        let measured = MEASURED_RULES.contains(&x.rule);
        if x.rule != y.rule || (x.pass != y.pass && !measured) {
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

/// The rules judged on wall-clock step and draw times.
const MEASURED_RULES: [&str; 2] = super::load_walk::WALL_CLOCK_RULES;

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

/// The small grown store every test run builds (order 1991): seed and
/// minutes of its wander.
pub const GROWN_SMALL: (u64, u32) = (1, 1);
/// The two window sizes a store under `LOQUAX_UX_STORES` is walked at.
pub const LIVED_WINDOWS: [(u32, u32); 2] = [(2560, 1377), (3840, 2097)];

thread_local! {
    /// A test's own stores root, so it need not set the process's
    /// environment under other running tests.
    static STORES_ROOT: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Where lived stores are: a test's own root, else `LOQUAX_UX_STORES`.
pub fn stores_root() -> Option<PathBuf> {
    STORES_ROOT
        .with(|r| r.borrow().clone())
        .or_else(|| std::env::var_os("LOQUAX_UX_STORES").map(PathBuf::from))
}

/// The directory of the lived store `name`, or an error that names it:
/// absent, or holding no `.lmr` region (order 2094).
pub fn lived_dir(name: &str) -> Result<PathBuf, String> {
    let Some(root) = stores_root() else {
        return Err(format!(
            "the store lived:{name} is missing: LOQUAX_UX_STORES is not set"
        ));
    };
    let dir = root.join(name);
    if !dir.is_dir() {
        return Err(format!(
            "the store lived:{name} is missing: no directory {}",
            dir.display()
        ));
    }
    let has_region = std::fs::read_dir(&dir)
        .map_err(|e| format!("the store lived:{name} cannot be read: {e}"))?
        .flatten()
        .any(|e| e.file_name().to_string_lossy().ends_with(".lmr"));
    if !has_region {
        return Err(format!(
            "the store lived:{name} holds no .lmr region: {}",
            dir.display()
        ));
    }
    Ok(dir)
}

/// The names of the stores present under `root`, sorted.
pub fn lived_present(root: Option<&Path>) -> Vec<String> {
    let Some(entries) = root.and_then(|r| std::fs::read_dir(r).ok()) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A way's `stores` line as concrete store names, in order, each once.
/// `own` is the header's store, `empty` is `fresh`, and `default` is
/// `fresh`, `grown-small` and every store present under `root`. A way
/// that declares nothing has the default.
pub fn expand_stores(head: &WayHead, root: Option<&Path>) -> Vec<String> {
    let default = ["default".to_string()];
    let words: &[String] = match head.stores.is_empty() {
        true => &default,
        false => &head.stores,
    };
    let mut out: Vec<String> = Vec::new();
    let mut add = |name: String| {
        if !out.contains(&name) {
            out.push(name);
        }
    };
    for word in words {
        match word.as_str() {
            "own" => add(head.store.clone()),
            "empty" => add("fresh".into()),
            "default" => {
                add("fresh".into());
                add("grown-small".into());
                for name in lived_present(root) {
                    add(format!("lived:{name}"));
                }
            }
            other => add(other.to_string()),
        }
    }
    out
}

/// One cell of the matrix: a way on a store at a window.
#[derive(Clone, Debug, PartialEq)]
pub struct Cell {
    pub store: String,
    pub size: (u32, u32),
    pub scale: f32,
}

/// The cells of a way: a lived store at both [`LIVED_WINDOWS`] at scale
/// 1, any other store at the way's own window. A lived store that is not
/// under `root` is returned in the second list, by name.
pub fn matrix_cells(way: &Way, root: Option<&Path>) -> (Vec<Cell>, Vec<String>) {
    let present = lived_present(root);
    let (mut cells, mut missing) = (Vec::new(), Vec::new());
    for store in expand_stores(&way.head, root) {
        match store.strip_prefix("lived:") {
            Some(name) if !present.iter().any(|p| p == name) => missing.push(store.clone()),
            Some(_) => cells.extend(LIVED_WINDOWS.iter().map(|&size| Cell {
                store: store.clone(),
                size,
                scale: 1.0,
            })),
            None => cells.push(Cell {
                store: store.clone(),
                size: way.head.size,
                scale: way.head.scale,
            }),
        }
    }
    (cells, missing)
}

/// `way` as it plays in `cell`, named for the cell so its pictures and
/// rows are its own.
pub fn way_in_cell(way: &Way, cell: &Cell) -> Way {
    let mut out = way.clone();
    out.name = format!(
        "{}--{}--{}x{}",
        way.name,
        cell.store.replace(':', "-"),
        cell.size.0,
        cell.size.1
    );
    out.head.store = cell.store.clone();
    out.head.size = cell.size;
    out.head.scale = cell.scale;
    out
}

/// A seeded wander (order 1991) as a way's text: pans, zoom ladders and
/// jumps between a few places, over the grower's archive through a
/// throttled local source, with the autoload on. The same seed and
/// minutes write the same text.
pub fn wander(seed: u64, minutes: u32) -> String {
    const PLACES: [(f64, f64, u8, u8); 5] = [
        (52.4715, 13.30, 11, 14),
        (52.4715, 13.46, 12, 14),
        (52.10, 12.60, 7, 11),
        (52.90, 14.40, 7, 10),
        (48.00, 8.00, 4, 6),
    ];
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut next = move |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state % n
    };
    let mut out = String::from(
        "uxt 1\nwindow 960x600\nview 52.4715 13.3 z12000\nstore grow-ground\n\
         source throttle 4000 10\ntheme light\nautoload on\n\n",
    );
    let end = u64::from(minutes) * 60_000;
    let mut t = 0u64;
    while t < end {
        match next(10) {
            0..=3 => {
                let (dx, dy) = (next(61) as i32 - 30, next(41) as i32 - 20);
                let (mut x, mut y) = (480, 300);
                out.push_str(&format!("{t} press {x} {y}\n"));
                for _ in 0..12 {
                    t += 16;
                    x += dx;
                    y += dy;
                    out.push_str(&format!("{t} move {x} {y}\n"));
                }
                t += 16;
                out.push_str(&format!("{t} release\n"));
            }
            4..=6 => {
                let turn = if next(2) == 0 { 1000 } else { -1000 };
                for _ in 0..3 {
                    out.push_str(&format!("{t} wheel {turn} 480 300\n"));
                    t += 250;
                }
            }
            _ => {
                let (lat, lon, low, high) = PLACES[next(PLACES.len() as u64) as usize];
                let zoom = low + next(u64::from(high - low) + 1) as u8;
                out.push_str(&format!("{t} jump {lat} {lon} {zoom}\n"));
            }
        }
        t += 100;
        out.push_str(&format!("{t} drain 6000\n"));
        t += 2_900;
    }
    out
}

/// Grow the store of `seed` and `minutes` into `to`: the wander played on
/// the real path, then its files copied with times that depend only on
/// their order, so the same seed leaves the same listing and bytes.
pub fn grow_into(seed: u64, minutes: u32, to: &Path) -> Result<(), String> {
    let text = wander(seed, minutes);
    let way = parse_way("grow", &text).map_err(|e| e.to_string())?;
    let played = play(&way, None, None)?;
    let from = played
        .walk
        .maps
        .dir()
        .ok_or("the wander has no maps directory")?;
    std::fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    let mut names: Vec<_> = std::fs::read_dir(from)
        .map_err(|e| e.to_string())?
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name())
        .filter(|n| {
            let n = n.to_string_lossy();
            n.ends_with(".lmr") || n.ends_with(".lmh") || n.ends_with(".lmg")
        })
        .collect();
    names.sort();
    let base = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    for (i, name) in names.iter().enumerate() {
        let target = to.join(name);
        std::fs::copy(from.join(name), &target).map_err(|e| e.to_string())?;
        std::fs::File::options()
            .write(true)
            .open(&target)
            .and_then(|f| f.set_modified(base + std::time::Duration::from_secs(i as u64)))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// A grown store, held ([`grown_store`]): its directory lives while a
/// holder does and goes with the last one. A `TempDir` in a static is
/// never dropped, so the store outlived every test process that built it.
#[derive(Clone)]
pub struct GrownStore(std::sync::Arc<tempfile::TempDir>);

impl GrownStore {
    /// The store's directory, there while this holder is.
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

/// The grown store of `seed` and `minutes`, built once while anyone holds
/// it: a second call while the first holder lives gets the same directory.
pub fn grown_store(seed: u64, minutes: u32) -> Result<GrownStore, String> {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
    type Built = HashMap<(u64, u32), Weak<tempfile::TempDir>>;
    static BUILT: OnceLock<Mutex<Built>> = OnceLock::new();
    let mut built = BUILT
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(dir) = built.get(&(seed, minutes)).and_then(Weak::upgrade) {
        return Ok(GrownStore(dir));
    }
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    grow_into(seed, minutes, dir.path())?;
    let dir = Arc::new(dir);
    built.insert((seed, minutes), Arc::downgrade(&dir));
    Ok(GrownStore(dir))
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
    for (((t, line, at), applied), effect) in played
        .inputs
        .iter()
        .zip(&played.applied)
        .zip(&played.effects)
    {
        // The first presented frame that shows another view than the one
        // before the input; none for an input that moved nothing.
        let first = effect.as_ref().and_then(|before| {
            presented.iter().position(|(i, _)| {
                let f = &walk.frames[*i];
                *i >= *at
                    && f.drawn_view
                        .is_some_and(|(c, z)| (c, z, f.drawn_size) != *before)
            })
        });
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
    eprintln!("ux-walk-complete {name}");
    let failed = way_decision(&verdicts);
    assert!(
        failed.is_empty(),
        "the way's rules failed:\n{}",
        failed.join("\n")
    );
}

/// The way test's decision over a play's verdicts: every verdict
/// printed, and the failures that fail the play returned, decided by
/// [`judge`] as the load walk is (order 2136): a wall-clock rule's
/// failure is printed as counted and does not fail the play.
fn way_decision(verdicts: &[Verdict]) -> Vec<String> {
    for v in verdicts {
        eprintln!(
            "ux-walk {} {}: {} ({}; limit {}) {}",
            v.session,
            v.rule,
            if v.pass { "pass" } else { "FAIL" },
            v.value,
            v.limit,
            v.note
        );
    }
    let (failed, counted) = judge(verdicts);
    for line in &counted {
        eprintln!("ux-walk wall-clock {line} counted, not judged");
    }
    failed
}

/// Order 2136: a play decides as the load walk does: a red wall-clock
/// rule is counted, a red `no_spin` fails the play.
#[test]
fn a_way_counts_a_slow_step_and_judges_a_spin() {
    let verdict = |rule: &'static str, pass: bool| Verdict {
        session: "way".to_string(),
        rule,
        pass,
        value: "longest step 265 ms".to_string(),
        limit: "250 ms".to_string(),
        note: String::new(),
        image: String::new(),
        zoom: String::new(),
    };
    let slow = way_decision(&[
        verdict("input_never_waits", false),
        verdict("no_spin", true),
    ]);
    assert!(slow.is_empty(), "a wall-clock failure was judged: {slow:?}");
    let spun = way_decision(&[
        verdict("input_never_waits", true),
        verdict("no_spin", false),
    ]);
    assert_eq!(spun.len(), 1, "{spun:?}");
    assert!(spun[0].contains("no_spin"), "{spun:?}");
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
    let text = walk.way().unwrap_or_else(|e| panic!("{e}"));
    std::fs::write(file, text).expect("the way file");
    eprintln!("ux-walk dumped {set} to {file}");
}

/// What the recorder wrote plays as the way it recorded (order 2028):
/// the second side comes from the tape through [`Walk::way`] and the
/// parser, so this cannot compare a file with itself. A recording that
/// lost an input fails.
#[test]
fn a_played_way_matches_its_recording() {
    for name in ["patchwork", "settle-ladder", "every-record"] {
        let path = ways_dir().join(format!("{name}.uxt"));
        let text = std::fs::read_to_string(&path).expect("the committed way");
        let way = parse_way(name, &text).unwrap_or_else(|e| panic!("{e}"));
        let first = play(&way, None, None).unwrap_or_else(|e| panic!("{e}"));
        let v1 = rules(&first.walk);
        let recorded = first.walk.way().unwrap_or_else(|e| panic!("{e}"));
        assert_ne!(recorded, text, "{name}: the recording is the file itself");
        let again = parse_way(name, &recorded).unwrap_or_else(|e| panic!("{e}"));
        let second = play(&again, None, None).unwrap_or_else(|e| panic!("{e}"));
        let v2 = rules(&second.walk);
        if let Err(what) = equivalent(&first.walk, &v1, &second.walk, &v2, 0) {
            panic!("{name}: the recording is not the way: {what}");
        }
        let mut lines: Vec<&str> = recorded.lines().collect();
        let input = lines
            .iter()
            .rposition(|l| l.starts_with(|c: char| c.is_ascii_digit()))
            .expect("an input");
        lines.remove(input);
        let lost = parse_way(name, &(lines.join("\n") + "\n")).expect("parses");
        let third = play(&lost, None, None).unwrap_or_else(|e| panic!("{e}"));
        let v3 = rules(&third.walk);
        equivalent(&first.walk, &v1, &third.walk, &v3, 0)
            .expect_err("a recording that lost an input must fail");
    }
}

/// A walk whose ground the format cannot say dumps no way.
#[test]
fn a_walk_a_way_cannot_say_is_refused() {
    let capped = Walk::with_cache("capped", 0, 0, 12, Inject::None, 1 << 20, 0);
    assert!(capped.way().expect_err("a cache cap").contains("cache cap"));
    let mut unnamed = Walk::new("unnamed", 0, 0, 12, Inject::None);
    assert!(unnamed.way().is_ok(), "the control dumps");
    unnamed.head.store.clear();
    assert!(unnamed
        .way()
        .expect_err("no store")
        .contains("no named store"));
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
    for name in ["patchwork", "settle-ladder", "every-record"] {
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

const HEAD_480: &str =
    "uxt 1\nwindow 480x360\nview 52.4715 13.3 z13000\nstore fresh\nsource local\n\n";

#[test]
fn audit_way_key_and_store_names_are_refused_with_their_line() {
    let good = "uxt 1\nwindow 480x360\nview 52.4715 13.3 z13000\nstore fresh\nsource local\n\n100 release\n";
    parse_way("good", good).expect("the control parses");
    let key = good.replace("100 release", "100 key nosuch");
    assert_eq!(parse_way("key", &key).expect_err("unknown key").line, 7);
    let store = good.replace("store fresh", "store nosuch");
    assert_eq!(
        parse_way("store", &store).expect_err("unknown store").line,
        4
    );
}

#[test]
fn audit_way_non_finite_and_zero_values_are_refused() {
    let good = "uxt 1\nwindow 480x360\nview 52.4715 13.3 z13000\nstore fresh\nsource local\n\n100 press 5 5\n";
    parse_way("good", good).expect("the control parses");
    let cases = [
        (good.replace("window 480x360", "window 0x360"), 2),
        (good.replace("view 52.4715", "view NaN"), 3),
        (good.replace("13.3 z13000", "inf z13000"), 3),
        (good.replace("100 press 5 5", "100 press NaN 5"), 7),
        (good.replace("store fresh", "scale NaN\nstore fresh"), 4),
    ];
    for (text, line) in cases {
        let e = parse_way("bad", &text).expect_err("a hostile value must be refused");
        assert_eq!(e.line, line, "{text}");
    }
}

#[test]
fn audit_way_throttle_overflow_is_refused() {
    let text = "uxt 1\nwindow 480x360\nview 52.4715 13.3 z13000\nstore fresh\nsource throttle 18446744073709552 0\n";
    let e = parse_way("overflow", text).expect_err("an overflowing rate must be refused");
    assert_eq!(e.line, 5);
}

#[test]
fn audit_way_version_line_refuses_extra_words() {
    let text = "uxt 1 junk\nwindow 480x360\nview 52.4715 13.3 z13000\nstore fresh\nsource local\n";
    let e = parse_way("version", text).expect_err("extra words must be refused");
    assert_eq!(e.line, 1);
}

#[test]
fn audit_way_refuses_late_errors_at_parse() {
    for (text, line) in [
        (format!("{HEAD_480}5 key nosuch\n"), 7),
        (HEAD_480.replace("store fresh", "store nosuch"), 4),
        (HEAD_480.replace("uxt 1", "uxt 1 more"), 1),
        (format!("{HEAD_480}5 rest ../evil\n"), 7),
        (format!("{HEAD_480}5 rest a/b 100 free\n"), 7),
    ] {
        let e = parse_way("bad", &text).expect_err("refused at parse");
        assert_eq!(e.line, line, "{text}");
    }
}

/// Every number of the format is bounded, each refused on its own line.
#[test]
fn audit_way_refuses_every_hostile_number() {
    parse_way("control", &format!("{HEAD_480}5 rest a 100\n")).expect("the control parses");
    for rec in [
        "18446744073709551615 release",
        "5 rest a 18446744073709551615 free",
        "5 drain 18446744073709551615",
        "5 source fault stall 18446744073709551615",
        "5 settle 10 4294967295",
        "5 settle 200 4",
        "5 jump 91 13 10",
        "5 jump 52 181 10",
        "5 jump 52 13 200",
        "5 jump NaN 13 10",
        "5 move inf 1",
        "5 wheel 2147483647 1 1",
        "5 resize 0x0",
        "5 resize 70000x70000",
    ] {
        let e = parse_way("bad", &format!("{HEAD_480}{rec}\n"))
            .expect_err(&format!("{rec} must be refused"));
        assert_eq!(e.line, 7, "{rec}");
    }
    for (from, to, line) in [
        ("window 480x360", "window 70000x70000", 2),
        ("z13000", "z4000000000", 3),
        ("view 52.4715", "view 91", 3),
        ("source local", "source throttle 18446744073709552 0", 5),
        ("source local", "source throttle 10 18446744073709551615", 5),
        ("store fresh", "store patchwork-100000", 4),
        ("store fresh", "scale 0\nstore fresh", 4),
        ("store fresh", "scale inf\nstore fresh", 4),
    ] {
        let e = parse_way("bad", &HEAD_480.replace(from, to))
            .expect_err(&format!("{to} must be refused"));
        assert_eq!(e.line, line, "{to}");
    }
}

/// `rest <label> <bound_ms>`, as order 1989 specified it, holds the rest
/// to the bound.
#[test]
fn a_rest_takes_a_bound_alone() {
    let way = parse_way("rest", &format!("{HEAD_480}5 rest a 700\n")).expect("parses");
    assert_eq!(
        way.records[0].1,
        Rec::Rest {
            label: "a".into(),
            bound_ms: Some(700),
            expects: true
        }
    );
}

#[test]
fn audit_way_with_a_resize_between_rests_writes_its_outputs() {
    let text = "uxt 1\nwindow 480x360\nview 52.4715 13.3 z13000\nstore fresh\nsource local\n\n0 rest a 1500 free\n1 resize 400x300\n2 rest b 1500 free\n";
    let way = parse_way("resize", text).expect("parses");
    let played = play(&way, None, None).expect("plays");
    let verdicts = rules(&played.walk);
    let out = tempfile::tempdir().expect("out");
    write_play(&played, &verdicts, out.path()).expect("the outputs");
    assert!(out.path().join("frames.tsv").exists());
}

/// The committed way with a rest, a resize and a rest writes every output.
#[test]
fn audit_a_resize_between_rests_writes_its_outputs() {
    let text = std::fs::read_to_string(ways_dir().join("resize-rests.uxt")).expect("the way");
    let played = play(
        &parse_way("resize-rests", &text).expect("parses"),
        None,
        None,
    )
    .expect("plays");
    let verdicts = rules(&played.walk);
    let out = tempfile::tempdir().expect("out");
    write_play(&played, &verdicts, out.path()).expect("the outputs");
    let pictures = std::fs::read_dir(out.path().join("full"))
        .expect("full")
        .count();
    assert!(pictures >= 2, "{pictures} files under full/");
    for file in ["frames.tsv", "inputs.tsv", "rows-ux-resize-rests.tsv"] {
        assert!(out.path().join(file).exists(), "{file}");
    }
}

#[test]
fn audit_a_played_store_is_left_untouched() {
    let store = tempfile::tempdir().expect("store");
    let way = parse_way("tiny", TINY_WAY).expect("parses");
    let played = play(&way, Some(store.path()), None).expect("plays");
    drop(played);
    let left: Vec<_> = std::fs::read_dir(store.path())
        .expect("the store")
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert!(
        left.is_empty(),
        "the play wrote into the given store: {left:?}"
    );
}

/// A store with regions in it, autoload on: names, sizes and modification
/// times are the same after the play, and the play did see the regions.
#[test]
fn audit_play_leaves_the_store_untouched() {
    let seed = play(&parse_way("tiny", TINY_WAY).expect("parses"), None, None).expect("plays");
    let store = tempfile::tempdir().expect("store");
    let from = seed.walk.maps.dir().expect("the maps").to_path_buf();
    let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    for entry in std::fs::read_dir(&from).expect("maps").flatten() {
        let to = store.path().join(entry.file_name());
        std::fs::copy(entry.path(), &to).expect("copy");
        std::fs::File::options()
            .write(true)
            .open(&to)
            .expect("open")
            .set_modified(old)
            .expect("mtime");
    }
    let listing = || -> Vec<(std::ffi::OsString, u64, std::time::SystemTime)> {
        let mut v: Vec<_> = std::fs::read_dir(store.path())
            .expect("the store")
            .flatten()
            .map(|e| {
                let m = e.metadata().expect("metadata");
                (e.file_name(), m.len(), m.modified().expect("mtime"))
            })
            .collect();
        v.sort();
        v
    };
    let before = listing();
    assert!(!before.is_empty(), "the seed left no region");
    let way = parse_way("tiny", TINY_WAY).expect("parses");
    let played = play(&way, Some(store.path()), None).expect("plays");
    assert!(
        played.walk.checks.iter().any(|c| c.filled),
        "the play did not stand on the store"
    );
    drop(played);
    assert_eq!(before, listing(), "the play changed the store");
}

#[test]
fn audit_the_tape_does_not_hide_a_late_input() {
    let text = "uxt 1\nwindow 480x360\nview 52.4715 13.3 z13000\nstore fresh\nsource local\n\n0 rest a 1500 free\n1 release\n";
    let way = parse_way("late", text).expect("parses");
    let played = play(&way, None, None).expect("plays");
    let rested = played.walk.checks[0].t;
    let taped = played.walk.tape[1].0;
    assert!(
        taped >= rested,
        "the release was applied after the rest at {rested} ms but taped at {taped} ms"
    );
}

#[test]
fn audit_a_dump_keeps_its_start_window() {
    let text = format!("{HEAD_480}10 resize 400x300\n20 rest a 300 free\n");
    let played = play(&parse_way("dump", &text).expect("parses"), None, None).expect("plays");
    assert_eq!(played.walk.head.size, (480, 360));
}

/// Order 2091: a settle, a drain or a recovery that starts before the
/// wheel's rest timer fired is not the wheel's glide. Its steps were
/// booked as wheel steps until the timer, and past it, because nothing
/// inside the record ended the booking. The `net up` before the wheel
/// gives the recovery its fault's end, so it steps at all (order 2093).
#[test]
fn a_record_inside_the_wheels_timer_is_not_booked_as_wheel_steps() {
    for rec in ["settle 13 8", "drain 2000", "recover"] {
        let text = format!("{HEAD_480}90 net up\n100 wheel 1000 240 180\n116 {rec}\n");
        let played =
            play(&parse_way("wheel-then", &text).expect("parses"), None, None).expect("plays");
        // The one step between the notch and the record is the glide's.
        assert_eq!(played.walk.wheel_steps, 1, "{rec}");
    }
}

#[test]
fn audit_a_played_drain_is_taped() {
    let text = format!("{HEAD_480}10 drain 500\n");
    let played = play(&parse_way("drain", &text).expect("parses"), None, None).expect("plays");
    let lines: Vec<&str> = played.walk.tape.iter().map(|(_, l)| l.as_str()).collect();
    assert_eq!(lines, ["drain 500"]);
}

#[test]
fn audit_a_scaled_window_is_in_pixels() {
    let text = HEAD_480.replace("store fresh", "scale 2\nstore fresh") + "10 rest a 300 free\n";
    let played = play(&parse_way("scaled", &text).expect("parses"), None, None).expect("plays");
    assert_eq!(played.walk.checks[0].crop.len(), 480 * 360 * 4);
}

/// The rest after a wheel is the rest's: its steps are not wheel steps,
/// however long after the wheel's timer it comes.
#[test]
fn the_rest_after_a_wheel_is_not_booked_as_wheel_steps() {
    let text = format!("{HEAD_480}100 wheel 1000 240 180\n116 rest a 900 free\n");
    let played = play(&parse_way("wheel", &text).expect("parses"), None, None).expect("plays");
    assert!(
        played.walk.wheel_steps <= 2,
        "{} steps booked to a wheel the rest followed at once",
        played.walk.wheel_steps
    );
}

/// Writing the strip is not a step's time: an image that costs 1.5 s,
/// far above any draw of this small pane in any build, stays out of the
/// moving steps' gap.
#[test]
fn audit_the_strip_is_not_charged_to_the_step() {
    const IMAGE_MS: u64 = 1_500;
    let text = std::fs::read_to_string(ways_dir().join("patchwork.uxt")).expect("the way");
    let mut way = parse_way("patchwork", &text).expect("parses");
    way.head.size = (480, 360);
    let dir = tempfile::tempdir().expect("strip");
    let mut walk = walk_for_way(&way.name, &way.head, None, Inject::None).expect("the walk");
    let mut strip = Strip::new(dir.path().to_path_buf());
    strip.slow_ms = IMAGE_MS;
    walk.strip = Some(strip);
    walk.press(240.0, 180.0);
    for k in 1..4 {
        walk.pointer_move(240.0 - 60.0 * k as f32, 180.0);
        walk.step();
    }
    walk.release();
    assert!(
        walk.strip.as_ref().is_some_and(|s| s.files > 0),
        "no strip image"
    );
    assert!(
        walk.drag_gap_max < IMAGE_MS,
        "the strip's cost reached the drag gap: {} ms",
        walk.drag_gap_max
    );
}

/// `inputs.tsv` names the first frame showing the input, and nothing for
/// an input with no visible effect.
#[test]
fn the_frame_column_names_the_first_frame_with_the_effect() {
    let text = format!(
        "{HEAD_480}0 rest a 1500 free\n1700 net down\n1800 press 240 180\n1816 move 100 180\n1832 move 20 180\n1900 release\n1950 rest b 300 free\n"
    );
    let played = play(&parse_way("column", &text).expect("parses"), None, None).expect("plays");
    let verdicts = rules(&played.walk);
    let out = tempfile::tempdir().expect("out");
    write_play(&played, &verdicts, out.path()).expect("the outputs");
    let inputs = std::fs::read_to_string(out.path().join("inputs.tsv")).expect("inputs");
    let frames = std::fs::read_to_string(out.path().join("frames.tsv")).expect("frames");
    let cell = |rec: &str| -> String {
        let row = inputs
            .lines()
            .find(|l| l.split('\t').nth(2) == Some(rec))
            .unwrap_or_else(|| panic!("no row {rec}"));
        row.split('\t').nth(3).unwrap_or_default().to_string()
    };
    assert_eq!(cell("net down"), "", "a net down shows nothing");
    assert_eq!(cell("press 240 180"), "", "a press moves nothing");
    let n = cell("move 100 180");
    let frame = frames
        .lines()
        .find(|l| l.split('\t').next() == Some(n.as_str()))
        .unwrap_or_else(|| panic!("the move names frame {n:?}"));
    let start = frames.lines().nth(1).expect("a first frame");
    assert_ne!(
        frame.split('\t').nth(2),
        start.split('\t').nth(2),
        "the named frame does not show the move"
    );
}

/// A held drag books no curved draws, as before the way's `release`
/// record: the load walk's `input_rides_the_memo` judges the same frames.
#[test]
fn a_held_drag_books_no_curved_draws() {
    let text = std::fs::read_to_string(ways_dir().join("patchwork.uxt")).expect("the way");
    let way = parse_way("held", &text).expect("parses");
    let mut walk = walk_for_way(&way.name, &way.head, None, Inject::None).expect("the walk");
    walk.run(4);
    walk.drag_held(-10.0, 0.0, 6, 4);
    walk.release();
    assert_eq!(walk.drag_curved_drawn, 0);
}

/// A measured rule cannot decide the equivalence, and any other rule can.
#[test]
fn a_measured_rule_does_not_decide_the_equivalence() {
    let way = parse_way("tiny", TINY_WAY).expect("parses");
    let a = play(&way, None, None).expect("plays");
    let b = play(&way, None, None).expect("plays");
    let va = rules(&a.walk);
    let mut vb = rules(&b.walk);
    // A session without a settle measurement has no settle verdict.
    let mut flipped = 0;
    for v in vb.iter_mut().filter(|v| MEASURED_RULES.contains(&v.rule)) {
        v.pass = !v.pass;
        flipped += 1;
    }
    assert!(flipped > 0, "no measured rule to flip");
    equivalent(&a.walk, &va, &b.walk, &vb, 0).expect("a slow host is the same walk");
    let v = vb
        .iter_mut()
        .find(|v| v.rule == "no_spin")
        .expect("the rule");
    v.pass = !v.pass;
    let what = equivalent(&a.walk, &va, &b.walk, &vb, 0).expect_err("a judged rule differs");
    assert!(what.contains("no_spin"), "{what}");
}

/// `just ux-walk --grow`: `LOQUAX_UX_WALK_GROW=<seed>:<minutes>:<dir>`
/// leaves the grown store in the directory.
#[test]
fn the_ux_walk_grows_a_store() {
    let Some(spec) = std::env::var_os("LOQUAX_UX_WALK_GROW") else {
        return;
    };
    let spec = spec.to_string_lossy().into_owned();
    let mut parts = spec.splitn(3, ':');
    let seed: u64 = parts.next().and_then(|s| s.parse().ok()).expect("the seed");
    let minutes: u32 = parts.next().and_then(|s| s.parse().ok()).expect("minutes");
    let dir = PathBuf::from(parts.next().expect("the directory"));
    grow_into(seed, minutes, &dir).unwrap_or_else(|e| panic!("{e}"));
    eprintln!("ux-walk-complete grow");
}

/// The way book: every committed way, parsed, sorted by name.
fn way_book() -> Vec<Way> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(ways_dir())
        .expect("the way book")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "uxt"))
        .collect();
    paths.sort();
    paths
        .iter()
        .map(|p| {
            let name = p
                .file_stem()
                .expect("a stem")
                .to_string_lossy()
                .into_owned();
            let text = std::fs::read_to_string(p).expect("the way");
            parse_way(&name, &text).unwrap_or_else(|e| panic!("the way {name}: {e}"))
        })
        .collect()
}

/// A comma list from the environment; `None` when unset.
fn env_list(key: &str) -> Option<Vec<String>> {
    let value = std::env::var(key).ok()?;
    Some(value.split(',').map(str::to_string).collect())
}

/// The p50, p95 and largest draw of a walk's presented frames, in ms.
fn draw_times(walk: &Walk) -> (f64, f64, f64) {
    let mut ms: Vec<f64> = walk
        .frames
        .iter()
        .filter(|f| f.drew)
        .filter_map(|f| f.draw_ms)
        .collect();
    if ms.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    ms.sort_by(f64::total_cmp);
    let at = |q: f64| ms[((ms.len() - 1) as f64 * q).round() as usize];
    (at(0.5), at(0.95), ms[ms.len() - 1])
}

/// `just ux-walk` (order 1991): every way of the book on each of its
/// stores and windows, one directory a cell, and `cells.tsv` over them.
/// A declared store that is absent is named and fails the run, after the
/// cells that could play have played.
#[test]
fn the_ux_walk_plays_the_matrix() {
    let Some(out) = std::env::var_os("LOQUAX_UX_WALK_MATRIX").map(PathBuf::from) else {
        return;
    };
    let root = stores_root();
    let only_ways = env_list("LOQUAX_UX_WALK_ONLY_WAY");
    let only_stores = env_list("LOQUAX_UX_WALK_ONLY_STORE");
    let mut table = String::from(
        "way\tstore\twindow\tverdicts\tfailed\tdraw_p50_ms\tdraw_p95_ms\tdraw_max_ms\tstatus\n",
    );
    let mut missing = Vec::new();
    // The grown stores held for the whole matrix: each is built once, not
    // once a cell, and goes when the matrix ends.
    let mut grown = std::collections::HashMap::new();
    for way in way_book() {
        if only_ways.as_ref().is_some_and(|o| !o.contains(&way.name)) {
            continue;
        }
        let (cells, absent) = matrix_cells(&way, root.as_deref());
        for store in absent {
            if only_stores.as_ref().is_none_or(|o| o.contains(&store)) {
                eprintln!("ux-walk MISSING {} {store}", way.name);
                table.push_str(&format!(
                    "{}\t{store}\t-\t0\t0\t0\t0\t0\tmissing\n",
                    way.name
                ));
                missing.push(format!("{}: {store}", way.name));
            }
        }
        for cell in cells {
            if only_stores
                .as_ref()
                .is_some_and(|o| !o.contains(&cell.store))
            {
                continue;
            }
            if let Ok(StoreRecipe::Grown(seed, minutes)) = store_recipe(&cell.store) {
                if let std::collections::hash_map::Entry::Vacant(slot) =
                    grown.entry(cell.store.clone())
                {
                    if let Ok(store) = grown_store(seed, minutes) {
                        slot.insert(store);
                    }
                }
            }
            let run = way_in_cell(&way, &cell);
            let window = format!("{}x{}", cell.size.0, cell.size.1);
            eprintln!("ux-walk cell {}", run.name);
            match play(&run, None, None) {
                Ok(played) => {
                    let verdicts = way_rules(&played);
                    write_play(&played, &verdicts, &out.join(&run.name)).expect("the outputs");
                    let failed = verdicts.iter().filter(|v| !v.pass).count();
                    let (p50, p95, max) = draw_times(&played.walk);
                    table.push_str(&format!(
                        "{}\t{}\t{window}\t{}\t{failed}\t{p50:.1}\t{p95:.1}\t{max:.1}\tplayed\n",
                        way.name,
                        cell.store,
                        verdicts.len()
                    ));
                }
                Err(e) => {
                    eprintln!("ux-walk ERROR {}: {e}", run.name);
                    table.push_str(&format!(
                        "{}\t{}\t{window}\t0\t0\t0\t0\t0\terror\n",
                        way.name, cell.store
                    ));
                    missing.push(format!("{}: {e}", run.name));
                }
            }
            std::fs::write(out.join("cells.tsv"), &table).expect("cells.tsv");
        }
    }
    std::fs::create_dir_all(&out).expect("the matrix directory");
    std::fs::write(out.join("cells.tsv"), &table).expect("cells.tsv");
    eprintln!("ux-walk-complete matrix");
    assert!(
        missing.is_empty(),
        "stores missing or unplayable:\n{}",
        missing.join("\n")
    );
}

/// What a directory holds: name, length, modification time and bytes.
fn listing(dir: &Path) -> Vec<(String, u64, std::time::SystemTime, Vec<u8>)> {
    let mut out: Vec<_> = std::fs::read_dir(dir)
        .expect("the directory")
        .flatten()
        .map(|e| {
            let m = e.metadata().expect("metadata");
            (
                e.file_name().to_string_lossy().into_owned(),
                m.len(),
                m.modified().expect("mtime"),
                std::fs::read(e.path()).expect("the file"),
            )
        })
        .collect();
    out.sort();
    out
}

/// A region file's zoom span, from its name's `-z<a>-<b>.lmr`.
fn span_of(name: &str) -> Option<(u8, u8)> {
    let stem = name.strip_suffix(".lmr")?;
    let (_, zooms) = stem.rsplit_once("-z")?;
    let (a, b) = zooms.split_once('-')?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

/// The small grown store is lived-in and under its size bound: many
/// regions, mixed spans, low-zoom ones, and a seed decides every byte.
#[test]
fn a_grown_store_is_lived_in_and_deterministic() {
    let (seed, minutes) = GROWN_SMALL;
    let (a, b, other) = (
        tempfile::tempdir().expect("a"),
        tempfile::tempdir().expect("b"),
        tempfile::tempdir().expect("other"),
    );
    grow_into(seed, minutes, a.path()).expect("grows");
    grow_into(seed, minutes, b.path()).expect("grows again");
    grow_into(seed + 1, minutes, other.path()).expect("another seed grows");
    let (la, lb) = (listing(a.path()), listing(b.path()));
    assert_eq!(la, lb, "one seed left two different stores");
    assert_ne!(la, listing(other.path()), "the seed decides nothing");
    let bytes: u64 = la.iter().map(|f| f.1).sum();
    assert!(bytes < 20 << 20, "the small store has {bytes} bytes");
    let spans: Vec<(u8, u8)> = la.iter().filter_map(|f| span_of(&f.0)).collect();
    assert!(spans.len() >= 8, "only {} regions", spans.len());
    let kinds: std::collections::BTreeSet<_> = spans.iter().collect();
    assert!(kinds.len() >= 4, "the spans are not mixed: {kinds:?}");
    assert!(
        spans.iter().any(|s| s.0 <= 6),
        "no low-zoom region: {kinds:?}"
    );
    assert!(spans.iter().any(|s| s.1 >= 12), "no deep region: {kinds:?}");
}

/// The `stores` line: what parses, what is refused with its line, and
/// the default's expansion, each name once.
#[test]
fn a_way_declares_its_stores() {
    let with =
        |line: &str| TINY_WAY.replacen("store fresh\n", &format!("store fresh\n{line}\n"), 1);
    let way = parse_way("t", &with("stores own default lived:a")).expect("parses");
    let root = tempfile::tempdir().expect("root");
    std::fs::create_dir(root.path().join("b")).expect("a store");
    assert_eq!(
        expand_stores(&way.head, Some(root.path())),
        ["fresh", "grown-small", "lived:b", "lived:a"]
    );
    let (cells, absent) = matrix_cells(&way, Some(root.path()));
    assert_eq!(absent, ["lived:a"], "the absent store is named");
    let lived: Vec<_> = cells.iter().filter(|c| c.store == "lived:b").collect();
    assert_eq!(
        lived.iter().map(|c| c.size).collect::<Vec<_>>(),
        LIVED_WINDOWS,
        "a lived store runs at both windows"
    );
    assert_eq!(
        cells.iter().find(|c| c.store == "fresh").map(|c| c.size),
        Some(way.head.size),
        "any other store runs at the way's window"
    );
    for bad in [
        "stores grown-1-0",
        "stores grown-1-241",
        "stores",
        "stores nonsense",
        "stores lived:../x",
        "stores own\nstores own",
    ] {
        let e = parse_way("t", &with(bad)).expect_err(bad);
        assert!(e.line >= 4, "{bad}: refused at line {}", e.line);
    }
    let bare = parse_way("t", TINY_WAY).expect("parses");
    assert_eq!(expand_stores(&bare.head, None), ["fresh", "grown-small"]);
}

/// Every way of the book says where it runs.
#[test]
fn every_way_declares_its_stores() {
    let book = way_book();
    assert!(book.len() >= 4, "the way book has {} ways", book.len());
    for way in book {
        assert!(
            !way.head.stores.is_empty(),
            "{} declares no stores",
            way.name
        );
    }
}

/// A named lived store that is absent stops the play with its name.
#[test]
fn a_missing_store_is_named() {
    let root = tempfile::tempdir().expect("root");
    STORES_ROOT.with(|r| *r.borrow_mut() = Some(root.path().to_path_buf()));
    let text = TINY_WAY.replacen("store fresh", "store lived:gone-away", 1);
    let way = parse_way("t", &text).expect("parses");
    let e = play(&way, None, None).err().expect("an absent store");
    STORES_ROOT.with(|r| *r.borrow_mut() = None);
    assert!(e.contains("lived:gone-away"), "not named: {e}");
}

/// A lived store without a single `.lmr` region is no store: the play
/// refuses it with its name instead of walking a fresh map (order 2094).
#[test]
fn a_lived_store_without_a_region_is_refused() {
    let root = tempfile::tempdir().expect("root");
    let bare = root.path().join("bare");
    std::fs::create_dir(&bare).expect("bare");
    std::fs::write(bare.join("notes.txt"), "no region here").expect("a stray file");
    STORES_ROOT.with(|r| *r.borrow_mut() = Some(root.path().to_path_buf()));
    let text = TINY_WAY.replacen("store fresh", "store lived:bare", 1);
    let way = parse_way("t", &text).expect("parses");
    let played = play(&way, None, None);
    STORES_ROOT.with(|r| *r.borrow_mut() = None);
    let e = played.err().expect("a store without a region");
    assert!(e.contains("lived:bare"), "not named: {e}");
    assert!(e.contains(".lmr"), "the reason is not given: {e}");
}

/// A way on a named store plays a copy: a read-only fixture keeps every
/// name, length, time and byte, and the play did stand on it.
#[test]
fn a_way_never_writes_into_a_fixture() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().expect("root");
    let fixture = root.path().join("fixture");
    grow_into(GROWN_SMALL.0, GROWN_SMALL.1, &fixture).expect("grows");
    let mode = |p: &Path, m: u32| {
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).expect("chmod");
    };
    for entry in std::fs::read_dir(&fixture).expect("fixture").flatten() {
        mode(&entry.path(), 0o444);
    }
    mode(&fixture, 0o555);
    let before = listing(&fixture);
    STORES_ROOT.with(|r| *r.borrow_mut() = Some(root.path().to_path_buf()));
    let text = TINY_WAY.replacen("store fresh", "store lived:fixture", 1);
    let way = parse_way("t", &text).expect("parses");
    let played = play(&way, None, None);
    STORES_ROOT.with(|r| *r.borrow_mut() = None);
    let played = played.expect("plays on a read-only fixture");
    let dir = played.walk.maps.dir().expect("the maps").to_path_buf();
    assert_ne!(dir, fixture, "the play stood on the fixture itself");
    let copied = std::fs::read_dir(&dir).expect("the copy").flatten().count();
    assert!(
        copied >= before.len(),
        "the play did not stand on the store"
    );
    drop(played);
    let after = listing(&fixture);
    mode(&fixture, 0o755);
    assert_eq!(before, after, "the play changed the fixture");
}

/// A committed way plays on the small grown store in every test run.
#[test]
fn a_way_plays_on_the_small_grown_store() {
    let text = TINY_WAY.replacen("store fresh", "store grown-small", 1);
    let way = parse_way("tiny-grown", &text).expect("parses");
    let played = play(&way, None, None).expect("plays");
    assert!(!played.walk.frames.is_empty(), "no frame");
    assert!(
        !played.walk.maps.headers().is_empty(),
        "the play stood on no region"
    );
}

/// Set in the child [`a_test_run_leaves_no_grown_store_behind`] starts:
/// the child grows a store and ends.
const GROWN_CHILD: &str = "LOQUAX_GROWN_STORE_CHILD";

/// The child's half of [`a_test_run_leaves_no_grown_store_behind`]: a
/// grown store built through [`grown_store`], as a way on it builds it,
/// and the same store again while it is held.
/// Without [`GROWN_CHILD`] it returns at once.
#[test]
fn a_grown_store_in_a_child() {
    if std::env::var_os(GROWN_CHILD).is_none() {
        return;
    }
    let store = grown_store(GROWN_SMALL.0, 0).expect("grows");
    let again = grown_store(GROWN_SMALL.0, 0).expect("held");
    assert_eq!(again.path(), store.path(), "a held store was built twice");
    assert!(
        store.path().exists(),
        "no store at {}",
        store.path().display()
    );
}

/// A test process that built a grown store leaves no directory behind
/// once it ends: the child above runs alone with its own
/// `TMPDIR`, which is empty again after it.
#[test]
fn a_test_run_leaves_no_grown_store_behind() {
    let tmp = tempfile::tempdir().expect("the child's TMPDIR");
    let me = std::env::current_exe().expect("the test binary");
    let out = std::process::Command::new(me)
        .args(["--exact", "gui::ux_way::a_grown_store_in_a_child"])
        .env(GROWN_CHILD, "1")
        .env("TMPDIR", tmp.path())
        .output()
        .expect("the child runs");
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "the child failed: {said}");
    assert!(said.contains("1 passed"), "the child ran no test: {said}");
    let left: Vec<_> = std::fs::read_dir(tmp.path())
        .expect("the child's TMPDIR")
        .flatten()
        .map(|e| e.path())
        .collect();
    assert!(left.is_empty(), "the test run left {left:?}");
}
