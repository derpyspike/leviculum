//! Stage 0b (order 1990): the flight recorder — the window's last minute
//! as a way the walk can play.
//!
//! While the map pane is shown, the window keeps the last
//! [`WINDOW_MS`] in memory: every input in the way format's records
//! (`docs/src/developer/ux-walk.md`), per presented frame the view shown
//! and its draw time, the loader's `MAPLOAD` lines, and since the ring's
//! start the window size, scale, theme and start view — so the ring is a
//! complete way. On a trigger the ring is dumped into
//! `<state dir>/flight/<utc-stamp>/` and the dump replays headless with
//! `just ux-walk --play <dump>/session.uxt --store <maps dir>`.
//!
//! Triggers: the key (`F9`, "that was bad", `loquax::keys`'s map row),
//! and automatically, each at most once per [`TRIGGER_EVERY_MS`]: an
//! input that waited longer than [`INPUT_WAIT_MS`] for its frame, and a
//! gap between presented frames longer than [`FRAME_GAP_MS`] while the
//! pointer moves. The watchdog of order 1983 joins as a trigger here
//! when it lands: it calls [`Flight::trip`] with its own reason word —
//! that is the seam, nothing else is needed.
//!
//! Privacy: a dump holds the places looked at (the way, the frames, the
//! pictures) and the map store's listing — never a region's contents —
//! and it stays in the state directory; nothing leaves the machine.
//!
//! Memory is bounded ([`MEMORY_BOUND`] for a ring, [`GLOBAL_BOUND`] for
//! the process-wide log rings), and the per-frame cost is measured by
//! `a_frame_note_is_cheap`: the note itself is a push on a bounded
//! ring, and a picture is taken at most once per [`PIC_EVERY_MS`], so
//! the cost cannot show in `frame_p95`.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use leviculum_map::mercator::{unproject, World};

/// How much session the ring keeps, in milliseconds.
pub const WINDOW_MS: u64 = 60_000;
/// The most input records the ring keeps (a 125 Hz mouse dragging for
/// the whole minute sends 7500 moves).
pub const INPUT_CAP: usize = 8_192;
/// The most frame notes the ring keeps (60 a second for the minute is
/// 3600).
pub const FRAME_CAP: usize = 8_192;
/// The most loader lines the ring keeps, and a kept line's bytes.
pub const LOAD_CAP: usize = 512;
pub const LOAD_LINE_CAP: usize = 256;
/// The last lines the app logged, kept for `log.txt`, and a kept
/// line's bytes.
pub const LOG_CAP: usize = 500;
pub const LOG_LINE_CAP: usize = 512;
/// A timed picture at most this often, and how many are kept: enough
/// that "one second before the trigger" is always within half a step.
pub const PIC_EVERY_MS: u64 = 500;
pub const PIC_KEEP: usize = 4;
/// A kept picture's longest side, pixels.
pub const PIC_SIDE: u32 = 280;
/// An input that waited longer than this for its frame trips a dump.
pub const INPUT_WAIT_MS: u64 = 250;
/// A gap between presented frames longer than this, while the pointer
/// moves, trips a dump.
pub const FRAME_GAP_MS: u64 = 500;
/// Two moves this close are one unbroken motion of the pointer.
pub const MOVE_CHAIN_MS: u64 = 200;
/// An automatic trigger fires at most once in this span, per reason.
pub const TRIGGER_EVERY_MS: u64 = 30_000;
/// Old dumps are pruned to this many.
pub const KEEP_DUMPS: usize = 20;
/// An input line longer than this is not a way record the window
/// writes; the ring refuses it rather than dump a broken way.
pub const INPUT_LINE_CAP: usize = 96;

/// The ring's memory bound, bytes, tested by `the_ring_memory_is_bounded`:
/// inputs ([`INPUT_CAP`] × [`INPUT_LINE_CAP`] and a `VecDeque` slot),
/// frame notes ([`FRAME_CAP`] × `size_of::<FrameNote>()`), and the
/// pictures ([`PIC_KEEP`] + 1 at [`PIC_SIDE`]² × 4).
pub const MEMORY_BOUND: usize = 4 << 20;

/// The process-wide rings' bound, bytes ([`log_line`]):
/// [`LOG_CAP`] × [`LOG_LINE_CAP`] + [`LOAD_CAP`] × [`LOAD_LINE_CAP`],
/// and a partial line of at most [`LOG_LINE_CAP`].
pub const GLOBAL_BOUND: usize = LOG_CAP * LOG_LINE_CAP + LOAD_CAP * LOAD_LINE_CAP + LOG_LINE_CAP;

/// The way header the ring was started with: what the dump's way says
/// before its first record.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Head {
    /// The map pane in physical pixels.
    pub size: (u32, u32),
    pub scale: f32,
    pub dark: bool,
    pub autoload: bool,
    /// The start view.
    pub centre: World,
    pub zoom_milli: u32,
}

impl Head {
    /// The way's header lines. The store is `outside`: the lived store
    /// is not a named recipe, so a replay names the dumped map
    /// directory with `--store`.
    fn lines(&self) -> String {
        let deg = unproject(self.centre);
        format!(
            "uxt 1\nwindow {}x{}\nscale {}\nview {} {} z{}\nstore outside\nsource local\ntheme {}\nautoload {}\n",
            self.size.0,
            self.size.1,
            self.scale,
            f64::from(deg.lat_e7) / 1e7,
            f64::from(deg.lon_e7) / 1e7,
            self.zoom_milli,
            if self.dark { "dark" } else { "light" },
            if self.autoload { "on" } else { "off" },
        )
    }
}

/// One presented frame: when, the view it showed, and its measured
/// draw time.
#[derive(Clone, Copy, Debug)]
struct FrameNote {
    t: u64,
    centre: World,
    zoom_milli: u32,
    size: (u32, u32),
    draw_ms: f64,
}

/// A kept picture: a presented frame shrunk to [`PIC_SIDE`].
#[derive(Clone, Debug)]
pub struct Pic {
    pub t: u64,
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

/// The ring. All times are the window's clock in milliseconds
/// (`App::now_ms`), absolute; the dump subtracts the ring's start.
pub struct Flight {
    head: Head,
    /// The way's zero: the ring's start, advanced when the window
    /// trims (then [`Head`]'s view follows the last trimmed frame).
    t0: u64,
    inputs: VecDeque<(u64, String)>,
    frames: VecDeque<FrameNote>,
    /// The timed pictures, one per [`PIC_EVERY_MS`], newest last.
    pics: VecDeque<Pic>,
    /// The last frame presented at rest (nothing moving, nothing owed).
    rest: Option<Pic>,
    /// The newest input still waiting for a presented frame.
    waiting: Option<u64>,
    /// An unbroken motion of the pointer: when it began, and its last
    /// move.
    moving: Option<(u64, u64)>,
    /// The newest presented frame.
    presented: Option<u64>,
    /// When each automatic reason last fired.
    fired: Vec<(&'static str, u64)>,
    /// A trigger waiting to be dumped ([`Flight::due`]).
    due: Option<&'static str>,
}

impl Flight {
    /// A ring over `head`, starting now.
    pub fn start(head: Head, now: u64) -> Self {
        Self {
            head,
            t0: now,
            inputs: VecDeque::new(),
            frames: VecDeque::new(),
            pics: VecDeque::new(),
            rest: None,
            waiting: None,
            moving: None,
            presented: None,
            fired: Vec::new(),
            due: None,
        }
    }

    pub fn head(&self) -> &Head {
        &self.head
    }

    /// The ring starts over on `head`, keeping the trigger throttles:
    /// the window calls this when something the way format cannot say
    /// happened (the theme turned, the scale changed, the view jumped
    /// by a path that is no record).
    pub fn restart(&mut self, head: Head, now: u64) {
        let fired = std::mem::take(&mut self.fired);
        *self = Self::start(head, now);
        self.fired = fired;
    }

    /// An input, as its way record line says it (`ux_way`'s
    /// grammar: `press <x> <y>`, `move <x> <y>`, `release`,
    /// `wheel <milli> <x> <y>`, `key <name>`, `resize <w>x<h>`).
    pub fn input(&mut self, now: u64, line: String) {
        if line.len() > INPUT_LINE_CAP {
            return;
        }
        // The trigger of (b): the input before this one still waits.
        if let Some(waited) = self.waiting {
            if now.saturating_sub(waited) > INPUT_WAIT_MS {
                self.trip("input_wait", now);
            }
        }
        self.waiting.get_or_insert(now);
        if line.starts_with("move") {
            self.moving = Some(match self.moving {
                Some((began, last)) if now.saturating_sub(last) <= MOVE_CHAIN_MS => (began, now),
                _ => (now, now),
            });
        }
        self.inputs.push_back((now, line));
        self.trim(now);
    }

    /// The other trigger of (b), asked by the window when a pointer
    /// move arrived while a frame is outstanding (the worker draws, or
    /// one is owed): the pointer moves in one unbroken motion and no
    /// frame was presented for longer than [`FRAME_GAP_MS`] within it.
    /// A move with the screen content current never comes here, so a
    /// slow drag inside the frame's margins trips nothing.
    pub fn move_gap(&mut self, now: u64) {
        let Some((began, last)) = self.moving else {
            return;
        };
        if now.saturating_sub(last) > MOVE_CHAIN_MS {
            return;
        }
        let since = began.max(self.presented.unwrap_or(began));
        if now.saturating_sub(since) > FRAME_GAP_MS {
            self.trip("frame_gap", now);
        }
    }

    /// The screen's content is current without a new frame: whatever
    /// input was waiting is served, so it must not count towards the
    /// input-wait trigger.
    pub fn served(&mut self) {
        self.waiting = None;
    }

    /// A presented frame: the view it shows and its draw time.
    pub fn frame(
        &mut self,
        now: u64,
        centre: World,
        zoom_milli: u32,
        size: (u32, u32),
        draw_ms: f64,
    ) {
        if let Some(waited) = self.waiting.take() {
            if now.saturating_sub(waited) > INPUT_WAIT_MS {
                self.trip("input_wait", now);
            }
        }
        self.presented = Some(now);
        self.frames.push_back(FrameNote {
            t: now,
            centre,
            zoom_milli,
            size,
            draw_ms,
        });
        self.trim(now);
    }

    /// Whether [`Flight::picture`] would keep a picture now: asked
    /// before the frame's pixels are copied, so a frame outside the
    /// cadence costs nothing.
    pub fn pic_due(&self, now: u64, at_rest: bool) -> bool {
        let timed = self
            .pics
            .back()
            .is_none_or(|p| now.saturating_sub(p.t) >= PIC_EVERY_MS);
        let rest = at_rest
            && self
                .rest
                .as_ref()
                .is_none_or(|p| now.saturating_sub(p.t) >= PIC_EVERY_MS);
        timed || rest
    }

    /// A presented frame's pixels, shrunk and kept: the timed ring on
    /// its cadence, and the last rest frame when `at_rest`.
    pub fn picture(&mut self, now: u64, rgba: &[u8], w: u32, h: u32, at_rest: bool) {
        if !self.pic_due(now, at_rest) {
            return;
        }
        let (small, sw, sh) = sample(rgba, w, h);
        let pic = Pic {
            t: now,
            w: sw,
            h: sh,
            rgba: small,
        };
        if at_rest {
            self.rest = Some(pic.clone());
        }
        if self
            .pics
            .back()
            .is_none_or(|p| now.saturating_sub(p.t) >= PIC_EVERY_MS)
        {
            self.pics.push_back(pic);
            while self.pics.len() > PIC_KEEP {
                self.pics.pop_front();
            }
        }
    }

    /// A trigger: sets the dump due, throttled per reason — the key
    /// (`"key"`, and the watchdog of order 1983 once it lands) always
    /// fires, an automatic reason at most once per
    /// [`TRIGGER_EVERY_MS`].
    pub fn trip(&mut self, reason: &'static str, now: u64) {
        let automatic = matches!(reason, "input_wait" | "frame_gap");
        if automatic {
            if let Some((_, at)) = self.fired.iter().find(|(r, _)| *r == reason) {
                if now.saturating_sub(*at) < TRIGGER_EVERY_MS {
                    return;
                }
            }
        }
        match self.fired.iter_mut().find(|(r, _)| *r == reason) {
            Some((_, at)) => *at = now,
            None => self.fired.push((reason, now)),
        }
        self.due.get_or_insert(reason);
    }

    /// The trigger waiting to be dumped, taken.
    pub fn due(&mut self) -> Option<&'static str> {
        self.due.take()
    }

    /// The picture nearest to one second before `now`, for the dump.
    pub fn second_before(&self, now: u64) -> Option<&Pic> {
        self.pics
            .iter()
            .rev()
            .find(|p| now.saturating_sub(p.t) >= 1000)
            .or_else(|| self.pics.front())
    }

    /// The last rest frame's picture.
    pub fn rest_pic(&self) -> Option<&Pic> {
        self.rest.as_ref()
    }

    /// Everything older than [`WINDOW_MS`] (or over a cap) leaves, and
    /// the head follows: the way's zero moves to the horizon and the
    /// start view, pane size included, becomes the last trimmed
    /// frame's — so the trimmed ring is still a complete way.
    fn trim(&mut self, now: u64) {
        let horizon = now.saturating_sub(WINDOW_MS);
        let over_inputs = |inputs: &VecDeque<(u64, String)>| inputs.len() > INPUT_CAP;
        while self
            .inputs
            .front()
            .is_some_and(|(t, _)| *t < horizon || over_inputs(&self.inputs))
        {
            self.inputs.pop_front();
        }
        let mut moved = None;
        while self
            .frames
            .front()
            .is_some_and(|f| f.t < horizon || self.frames.len() > FRAME_CAP)
        {
            moved = self.frames.pop_front();
        }
        if let Some(f) = moved {
            self.t0 = self.t0.max(f.t);
            self.head.centre = f.centre;
            self.head.zoom_milli = f.zoom_milli;
            self.head.size = f.size;
        }
        while self.pics.front().is_some_and(|p| p.t < horizon) {
            self.pics.pop_front();
        }
        if self.rest.as_ref().is_some_and(|p| p.t < horizon) {
            self.rest = None;
        }
    }

    /// The ring as a way: the header, the records (times from the
    /// ring's zero), and — as `#` comments the parser skips — the
    /// presented frames and the loader's lines (`loads`, as
    /// [`loads_since`] gives them).
    pub fn way_text(&self, loads: &[(u64, String)]) -> String {
        let mut out = self.head.lines();
        out.push('\n');
        for (t, line) in &self.inputs {
            out.push_str(&format!("{} {line}\n", t.saturating_sub(self.t0)));
        }
        out.push_str(&format!(
            "\n# ring bytes={} bound={} log_bound={}\n",
            self.bytes(),
            MEMORY_BOUND,
            GLOBAL_BOUND
        ));
        out.push_str(&format!("# frames: {} presented\n", self.frames.len()));
        for f in &self.frames {
            out.push_str(&format!(
                "# frame {} {} {} z{} {}x{} draw_ms={:.1}\n",
                f.t.saturating_sub(self.t0),
                f.centre.x,
                f.centre.y,
                f.zoom_milli,
                f.size.0,
                f.size.1,
                f.draw_ms
            ));
        }
        for (t, line) in loads {
            if *t >= self.t0 {
                out.push_str(&format!("# load {} {line}\n", t.saturating_sub(self.t0)));
            }
        }
        out
    }

    /// What the ring holds, in bytes: the test of [`MEMORY_BOUND`].
    pub fn bytes(&self) -> usize {
        let strings: usize = self
            .inputs
            .iter()
            .map(|(_, l)| l.capacity() + std::mem::size_of::<(u64, String)>())
            .sum();
        let frames = self.frames.len() * std::mem::size_of::<FrameNote>();
        let pics: usize = self
            .pics
            .iter()
            .chain(self.rest.as_ref())
            .map(|p| p.rgba.capacity() + std::mem::size_of::<Pic>())
            .sum();
        strings + frames + pics
    }
}

/// `rgba` of `w` × `h` decimated (every k-th pixel) so the longer side
/// is at most [`PIC_SIDE`] pixels: the ring's pictures are taken on the
/// window's thread between frames, so they read one pixel per output
/// pixel, not the whole frame — measured against `input_never_waits`
/// when the averaging [`shrink`] here cost a 340 ms wheel step in a
/// debug walk.
pub fn sample(rgba: &[u8], w: u32, h: u32) -> (Vec<u8>, u32, u32) {
    let k = w.max(h).div_ceil(PIC_SIDE).max(1);
    let (sw, sh) = ((w / k).max(1), (h / k).max(1));
    let mut out = Vec::with_capacity((sw * sh * 4) as usize);
    for sy in 0..sh {
        for sx in 0..sw {
            let i = (((sy * k) * w + sx * k) * 4) as usize;
            out.extend_from_slice(&rgba[i..i + 4]);
        }
    }
    (out, sw, sh)
}

/// `rgba` of `w` × `h` averaged down so the longer side is at most
/// [`PIC_SIDE`] pixels. The strip of the ux walk shrinks through this
/// too (`load_walk`), and the dump's trigger picture: one shrinker, not
/// two.
pub fn shrink(rgba: &[u8], w: u32, h: u32) -> (Vec<u8>, u32, u32) {
    let k = w.max(h).div_ceil(PIC_SIDE).max(1);
    let (sw, sh) = ((w / k).max(1), (h / k).max(1));
    let mut out = Vec::with_capacity((sw * sh * 4) as usize);
    for sy in 0..sh {
        for sx in 0..sw {
            let mut sum = [0u64; 4];
            for y in sy * k..(sy + 1) * k {
                for x in sx * k..(sx + 1) * k {
                    let i = ((y * w + x) * 4) as usize;
                    for (c, s) in sum.iter_mut().enumerate() {
                        *s += u64::from(rgba[i + c]);
                    }
                }
            }
            let n = u64::from(k * k);
            out.extend(sum.iter().map(|s| (s / n) as u8));
        }
    }
    (out, sw, sh)
}

/// The process-wide rings: the last [`LOG_CAP`] lines the app logged
/// (for `log.txt`), and the `MAPLOAD` lines with the instant they
/// arrived (for the ring). Fed by the subscriber's tee
/// ([`log_bytes`], installed in `shell::start`); a partial write is
/// buffered until its newline.
struct LogRings {
    partial: String,
    lines: VecDeque<String>,
    loads: VecDeque<(Instant, String)>,
}

static LOGS: Mutex<Option<LogRings>> = Mutex::new(None);

fn with_logs<T>(f: impl FnOnce(&mut LogRings) -> T) -> T {
    let mut guard = LOGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let rings = guard.get_or_insert_with(|| LogRings {
        partial: String::new(),
        lines: VecDeque::new(),
        loads: VecDeque::new(),
    });
    f(rings)
}

/// A line kept whole up to `cap` bytes, cut on a char boundary with a
/// mark when longer.
fn clip(line: &str, cap: usize) -> String {
    if line.len() <= cap {
        return line.to_string();
    }
    let mut end = cap.saturating_sub(1);
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &line[..end])
}

/// One rendered line into the rings.
pub fn log_line(line: &str) {
    with_logs(|rings| {
        rings.lines.push_back(clip(line, LOG_LINE_CAP));
        while rings.lines.len() > LOG_CAP {
            rings.lines.pop_front();
        }
        if let Some(at) = line.find("MAPLOAD") {
            rings
                .loads
                .push_back((Instant::now(), clip(&line[at..], LOAD_LINE_CAP)));
            while rings.loads.len() > LOAD_CAP {
                rings.loads.pop_front();
            }
        }
    });
}

/// The subscriber's tee (`install_global_subscriber_to_file_teed`):
/// the fmt layer's bytes, split into lines; a partial line waits for
/// its newline.
pub fn log_bytes(bytes: &[u8]) {
    let text = String::from_utf8_lossy(bytes);
    with_logs(|rings| {
        rings.partial.push_str(&text);
        if rings.partial.len() > LOG_LINE_CAP * 4 && !rings.partial.contains('\n') {
            rings.partial.truncate(LOG_LINE_CAP);
            rings.partial.push('\n');
        }
    });
    loop {
        let line = with_logs(|rings| {
            let at = rings.partial.find('\n')?;
            let line: String = rings.partial.drain(..=at).collect();
            Some(line.trim_end().to_string())
        });
        match line {
            Some(line) => log_line(&line),
            None => break,
        }
    }
}

/// The last lines the app logged, oldest first.
pub fn log_tail() -> Vec<String> {
    with_logs(|rings| rings.lines.iter().cloned().collect())
}

/// The `MAPLOAD` lines as (ms since `origin`, line), oldest first;
/// lines from before `origin` are not this ring's.
pub fn loads_since(origin: Instant) -> Vec<(u64, String)> {
    with_logs(|rings| {
        rings
            .loads
            .iter()
            .filter_map(|(at, line)| {
                let ms = at.checked_duration_since(origin)?.as_millis();
                Some((u64::try_from(ms).unwrap_or(u64::MAX), line.clone()))
            })
            .collect()
    })
}

/// Everything a dump writes, gathered on the window's thread; the
/// writing itself ([`write`]) runs wherever the caller likes.
pub struct Dump {
    pub reason: &'static str,
    /// `session.uxt`.
    pub way: String,
    /// `store.tsv`.
    pub store: String,
    /// `log.txt`'s lines.
    pub log: Vec<String>,
    /// The three pictures: `(file name, picture)`.
    pub pics: Vec<(&'static str, Pic)>,
}

/// `<unix_secs>.<subsec_ms>` as the dump directory's UTC stamp,
/// `20261123T154210.123Z`: sortable, so pruning by name is pruning by
/// age.
pub fn stamp(unix_secs: i64, subsec_ms: u32) -> String {
    let c = loquax::when::WallTime {
        unix_secs,
        offset_secs: 0,
    }
    .civil();
    format!(
        "{:04}{:02}{:02}T{:02}{:02}{:02}.{:03}Z",
        c.year, c.month, c.day, c.hour, c.minute, c.second, subsec_ms
    )
}

/// Write `dump` under `base/<stamp>/` and prune old dumps to
/// [`KEEP_DUMPS`]. The path written is returned.
pub fn write(dump: &Dump, base: &Path, unix_secs: i64, subsec_ms: u32) -> io::Result<PathBuf> {
    let mut dir = base.join(stamp(unix_secs, subsec_ms));
    let mut n = 1;
    while dir.exists() {
        n += 1;
        dir = base.join(format!("{}-{n}", stamp(unix_secs, subsec_ms)));
    }
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("session.uxt"), &dump.way)?;
    std::fs::write(dir.join("store.tsv"), &dump.store)?;
    let mut log = dump.log.join("\n");
    log.push('\n');
    std::fs::write(dir.join("log.txt"), log)?;
    for (name, pic) in &dump.pics {
        image::save_buffer(
            dir.join(name),
            &pic.rgba,
            pic.w,
            pic.h,
            image::ExtendedColorType::Rgba8,
        )
        .map_err(io::Error::other)?;
    }
    prune(base)?;
    Ok(dir)
}

/// The newest [`KEEP_DUMPS`] dump directories stay; older ones go.
fn prune(base: &Path) -> io::Result<()> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(base)?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect();
    dirs.sort();
    for old in dirs.iter().rev().skip(KEEP_DUMPS) {
        std::fs::remove_dir_all(old)?;
    }
    Ok(())
}

/// `store.tsv`: the map directory's listing — name, size, mtime, and
/// for each region its header's bounds and zooms; never file contents.
pub fn store_tsv(maps: &loquax::picture::Maps) -> String {
    let mut out = String::from("name\tbytes\tmtime_unix\twest\tsouth\teast\tnorth\tzooms\n");
    let Some(dir) = maps.dir() else {
        return out;
    };
    let (installed, _) = maps.load();
    let mut entries: Vec<(String, u64, i64)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let meta = e.metadata().ok()?;
            let mtime = meta
                .modified()
                .ok()
                .and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
            Some((
                e.file_name().to_string_lossy().into_owned(),
                meta.len(),
                mtime,
            ))
        })
        .collect();
    entries.sort();
    for (name, bytes, mtime) in entries {
        match installed.iter().find(|i| i.name == name) {
            Some(region) => {
                let b = region.header.bounds;
                out.push_str(&format!(
                    "{name}\t{bytes}\t{mtime}\t{}\t{}\t{}\t{}\t{}-{}\n",
                    b.west,
                    b.south,
                    b.east,
                    b.north,
                    region.header.min_zoom,
                    region.header.max_zoom
                ));
            }
            None => out.push_str(&format!("{name}\t{bytes}\t{mtime}\t\t\t\t\t\n")),
        }
    }
    out
}

/// The draw's stall, milliseconds, for the whole-loop control: a sleep
/// in `super::draw` under this switch, per thread so parallel tests
/// cannot see each other's. Read from `LOQUAX_DRAW_STALL_MS` once, so
/// `just ux-walk --play` can replay a stalled dump with the same
/// switch.
#[cfg(test)]
pub(crate) fn draw_stall_ms() -> u64 {
    STALL.with(|s| s.get()).unwrap_or_else(|| {
        static ENV: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
        *ENV.get_or_init(|| {
            std::env::var("LOQUAX_DRAW_STALL_MS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0)
        })
    })
}

/// A stall for this thread's draws alone, so parallel tests cannot see
/// each other's; `None` falls back to the environment's switch.
#[cfg(test)]
pub(crate) fn set_draw_stall_ms(ms: Option<u64>) {
    STALL.with(|s| s.set(ms));
}

#[cfg(test)]
thread_local! {
    static STALL: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head() -> Head {
        Head {
            size: (480, 360),
            scale: 1.0,
            dark: false,
            autoload: false,
            centre: World {
                x: 0x8000_0000,
                y: 0x8000_0000,
            },
            zoom_milli: 13_000,
        }
    }

    /// Deliverable 1: the ring's memory stays under its stated bound,
    /// driven far past the window and the caps with the longest lines
    /// and the largest pictures the ring accepts.
    #[test]
    fn the_ring_memory_is_bounded() {
        let mut flight = Flight::start(head(), 0);
        let long = "move ".to_string() + &"9".repeat(INPUT_LINE_CAP - 6);
        let frame = vec![0u8; (PIC_SIDE * 4 * PIC_SIDE * 4 * 4) as usize];
        for t in 0..100_000u64 {
            flight.input(t, long.clone());
            flight.frame(t, World { x: 1, y: 2 }, 13_000, (480, 360), 1.0);
            if t % 1000 == 0 {
                flight.picture(t, &frame, PIC_SIDE * 4, PIC_SIDE * 4, t % 2000 == 0);
            }
        }
        assert!(
            flight.bytes() <= MEMORY_BOUND,
            "the ring holds {} bytes, over the stated {} bound",
            flight.bytes(),
            MEMORY_BOUND
        );
        assert!(flight.inputs.len() <= INPUT_CAP);
        assert!(flight.frames.len() <= FRAME_CAP);
        assert!(flight.pics.len() <= PIC_KEEP);
    }

    /// The ring keeps only the window, and the trimmed ring is still a
    /// complete way: the head's view follows the last trimmed frame.
    #[test]
    fn the_ring_keeps_the_window_and_the_head_follows() {
        let mut flight = Flight::start(head(), 0);
        flight.input(1_000, "press 10 10".into());
        flight.frame(1_016, World { x: 7, y: 9 }, 14_000, (640, 480), 1.0);
        flight.input(80_000, "release".into());
        flight.frame(80_016, World { x: 8, y: 9 }, 14_000, (640, 480), 1.0);
        assert_eq!(flight.inputs.len(), 1, "the old input left");
        assert_eq!(flight.head.centre, World { x: 7, y: 9 });
        assert_eq!(flight.head.zoom_milli, 14_000);
        assert_eq!(flight.head.size, (640, 480));
        assert_eq!(flight.t0, 1_016);
        let way = flight.way_text(&[]);
        assert!(
            way.contains("window 640x480") && way.contains("z14000"),
            "the head is not the trimmed view:\n{way}"
        );
        assert!(way.contains(&format!("{} release", 80_000 - 1_016)));
    }

    /// The way text parses as a way (through the committed parser) and
    /// carries the frames and loads as comments.
    #[test]
    fn the_ring_dumps_a_way_that_parses() {
        let mut flight = Flight::start(head(), 100);
        flight.input(200, "press 240 180".into());
        flight.input(216, "move 230 180".into());
        flight.input(232, "release".into());
        flight.frame(248, World { x: 5, y: 6 }, 13_000, (480, 360), 0.7);
        let way = flight.way_text(&[(300, "MAPLOAD start box=x".into())]);
        let parsed = super::super::ux_way::parse_way("flight", &way).expect("the dump parses");
        assert_eq!(parsed.head.store, "outside");
        assert_eq!(parsed.records.len(), 3);
        assert_eq!(parsed.records[0].0, 100);
        assert!(way.contains("# frame 148 5 6 z13000 480x360 draw_ms=0.7"));
        assert!(way.contains("# load 200 MAPLOAD start box=x"));
    }

    /// Deliverable 3's automatic triggers, with their positive and
    /// negative controls: an input that waited past the bound fires, a
    /// prompt frame does not; a frame gap while the pointer moves
    /// fires, the same gap with the pointer still does not; a reason
    /// fires at most once in its window; the key always fires.
    #[test]
    fn the_automatic_triggers_fire_and_throttle() {
        // input_wait, positive: the frame comes late.
        let mut f = Flight::start(head(), 0);
        f.input(100, "press 1 1".into());
        f.frame(400, World { x: 1, y: 1 }, 13_000, (480, 360), 1.0);
        assert_eq!(f.due(), Some("input_wait"));
        // negative: within the bound.
        let mut f = Flight::start(head(), 0);
        f.input(100, "press 1 1".into());
        f.frame(300, World { x: 1, y: 1 }, 13_000, (480, 360), 1.0);
        assert_eq!(f.due(), None);
        // frame_gap, positive: moves chained over the gap while a frame
        // is outstanding, none presented.
        let mut f = Flight::start(head(), 0);
        f.frame(0, World { x: 1, y: 1 }, 13_000, (480, 360), 1.0);
        let mut t = 10;
        while t < 700 {
            t += 100;
            f.input(t, format!("move {t} 1"));
            f.served();
            f.move_gap(t);
        }
        assert_eq!(f.due(), Some("frame_gap"));
        // negative: the pointer rested between (the chain broke), the
        // same frames and the same outstanding draw.
        let mut f = Flight::start(head(), 0);
        f.frame(0, World { x: 1, y: 1 }, 13_000, (480, 360), 1.0);
        f.input(10, "move 1 1".into());
        f.served();
        f.input(610, "move 2 1".into());
        f.served();
        f.move_gap(610);
        assert_eq!(f.due(), None);
        // negative: the same chain with every frame current (the window
        // never asks move_gap) trips nothing, and a served input does
        // not count towards input_wait.
        let mut f = Flight::start(head(), 0);
        f.input(10, "press 1 1".into());
        f.served();
        let mut t = 10;
        while t < 700 {
            t += 100;
            f.input(t, format!("move {t} 1"));
            f.served();
        }
        f.frame(800, World { x: 1, y: 1 }, 13_000, (480, 360), 1.0);
        assert_eq!(f.due(), None);
        // The throttle: the same reason within 30 s fires once.
        let mut f = Flight::start(head(), 0);
        f.input(100, "press 1 1".into());
        f.frame(400, World { x: 1, y: 1 }, 13_000, (480, 360), 1.0);
        assert_eq!(f.due(), Some("input_wait"));
        f.input(1_000, "press 1 1".into());
        f.frame(1_400, World { x: 1, y: 1 }, 13_000, (480, 360), 1.0);
        assert_eq!(f.due(), None, "throttled");
        f.input(40_000, "press 1 1".into());
        f.frame(40_400, World { x: 1, y: 1 }, 13_000, (480, 360), 1.0);
        assert_eq!(f.due(), Some("input_wait"), "the window passed");
        // The key is never throttled.
        f.trip("key", 40_401);
        assert_eq!(f.due(), Some("key"));
        f.trip("key", 40_402);
        assert_eq!(f.due(), Some("key"));
    }

    /// Deliverable 1's cost: a frame note is a push on a bounded ring.
    /// Measured here and printed for the report; the assertion is
    /// generous so a loaded runner cannot redden it, the cadence
    /// assertion is exact: pictures are taken at most once per
    /// [`PIC_EVERY_MS`], so the shrink cannot land in `frame_p95`.
    #[test]
    fn a_frame_note_is_cheap() {
        let mut flight = Flight::start(head(), 0);
        let mut worst = std::time::Duration::ZERO;
        let mut total = std::time::Duration::ZERO;
        let n = 10_000u64;
        for t in 0..n {
            let began = Instant::now();
            flight.frame(t * 16, World { x: 1, y: 2 }, 13_000, (1120, 700), 1.0);
            let took = began.elapsed();
            worst = worst.max(took);
            total += took;
        }
        eprintln!(
            "flight frame note: mean {:?}, worst {:?} over {n} frames",
            total / u32::try_from(n).unwrap_or(1),
            worst
        );
        assert!(
            total / u32::try_from(n).unwrap_or(1) < std::time::Duration::from_micros(100),
            "a frame note costs {:?} on average",
            total / u32::try_from(n).unwrap_or(1)
        );
        // The cadence: over 10 s of frames every 16 ms, at most one
        // picture per PIC_EVERY_MS is even considered.
        let mut flight = Flight::start(head(), 0);
        let frame = vec![128u8; 1120 * 700 * 4];
        let mut taken = 0;
        for t in (0..10_000u64).step_by(16) {
            if flight.pic_due(t, false) {
                flight.picture(t, &frame, 1120, 700, false);
                taken += 1;
            }
        }
        assert!(
            taken <= (10_000 / PIC_EVERY_MS + 1) as usize,
            "{taken} pictures over 10 s"
        );
    }

    /// The dump writes its files and prunes to the newest
    /// [`KEEP_DUMPS`].
    #[test]
    fn a_dump_writes_and_prunes() {
        let dir = tempfile::tempdir().expect("a directory");
        let pic = Pic {
            t: 0,
            w: 2,
            h: 2,
            rgba: vec![255; 16],
        };
        for n in 0..(KEEP_DUMPS as i64 + 5) {
            let dump = Dump {
                reason: "key",
                way: "uxt 1\n".into(),
                store: "name\n".into(),
                log: vec!["a line".into()],
                pics: vec![("trigger.png", pic.clone())],
            };
            let at = write(&dump, dir.path(), 1_700_000_000 + n, 0).expect("written");
            assert!(at.join("session.uxt").is_file());
            assert!(at.join("store.tsv").is_file());
            assert!(at.join("log.txt").is_file());
            assert!(at.join("trigger.png").is_file());
        }
        let kept = std::fs::read_dir(dir.path()).expect("read").count();
        assert_eq!(kept, KEEP_DUMPS, "pruned to the newest {KEEP_DUMPS}");
        // Two dumps in the same second get distinct directories.
        let dump = Dump {
            reason: "key",
            way: String::new(),
            store: String::new(),
            log: Vec::new(),
            pics: Vec::new(),
        };
        let a = write(&dump, dir.path(), 1_800_000_000, 1).expect("written");
        let b = write(&dump, dir.path(), 1_800_000_000, 1).expect("written");
        assert_ne!(a, b);
    }

    /// The stamp is UTC and sortable.
    #[test]
    fn the_stamp_is_utc() {
        assert_eq!(stamp(0, 7), "19700101T000000.007Z");
        assert_eq!(stamp(1_764_000_000, 123), "20251124T160000.123Z");
    }

    /// The log rings: the tee splits lines, keeps the tail, and the
    /// MAPLOAD lines are timed; both bounded.
    #[test]
    fn the_log_rings_keep_the_tail_and_the_loads() {
        let origin = Instant::now();
        log_bytes(b"2026-11-23T10:00:00Z INFO loquax::shell: MAPLOAD start box=1\npartial");
        log_bytes(b" line end\n");
        let tail = log_tail();
        assert!(tail.iter().any(|l| l.contains("MAPLOAD start box=1")));
        assert!(tail.iter().any(|l| l == "partial line end"));
        let loads = loads_since(origin);
        assert!(
            loads.iter().any(|(_, l)| l == "MAPLOAD start box=1"),
            "the load line is kept from MAPLOAD on: {loads:?}"
        );
        for _ in 0..(LOG_CAP + LOAD_CAP + 10) {
            log_line("INFO x: MAPLOAD done box=2");
        }
        with_logs(|rings| {
            assert!(rings.lines.len() <= LOG_CAP);
            assert!(rings.loads.len() <= LOAD_CAP);
        });
    }
}
