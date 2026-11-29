//! The render walk's map half (1801): the phone's map drawn headless
//! through the facade's own call ([`loquax_android::map::render_into`])
//! into a Bitmap sized as `MapView.java` sizes it, over a zoom ladder at
//! fixed centres and frame sizes and through five gestures, every frame
//! checked by the rules of [`loquax_android::render_walk`].
//!
//! ```sh
//! cargo run --release -p loquax-android --example render_walk \
//!     -- --out DIR --variant NAME \
//!     [--quick | --selftest] [--inject FAULT]
//! ```
//!
//! Writes `DIR/rows-NAME.tsv` (one row a rule a frame or gesture),
//! `DIR/thumb/*.png` (every frame, at most 480 pixels high) and
//! `DIR/full/*.png` (a frame some rule failed on, whole).
//! `scripts/render-walk.py` runs it for the globe, the only world view
//! since 1809 (`--variant globe`), and makes the contact sheet; `just
//! render-walk` runs that.
//!
//! `--inject FAULT` puts one fault into every frame or gesture, the
//! positive controls of the rules: `oversized-bitmap` (a Bitmap half again
//! the frame on each side, the 1796 fault), `blank-half` (the screen's
//! lower half undrawn), `stray-label` (a name across the right edge, on
//! the buttons, over another, of zoom 20), `error-text` (a notice),
//! `slow-frame` (20 ms more each moving frame), `heap-kept` (384 MB held
//! past a gesture's end), `view-lost` (a rotation that moves the view)
//! and `stray-view` (a view written with no input: the second frame
//! asked again at rest answers a zoom half a step out, 1819).
//!
//! `RENDER_WALK_NAMES=<image>` prints the names of that picture with their
//! boxes, in the frame's pixels: a label verdict checked by eye.

use std::alloc::{GlobalAlloc, Layout, System};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use leviculum_map::blend::Blend;
use leviculum_map::labels::Rect;
use leviculum_map::mercator::World;
use leviculum_map::mercator::{project, LatLon};
use leviculum_map::viewport::{ExactView, MILLI};
use leviculum_mapfill::style::MapTheme;
use loquax::mapframe::DrawnName;
use loquax::when::WallTime;
use loquax_android::map;
use loquax_android::render_walk::{
    bare_paper, disk_fit, frame_rules, globe_disk_centred, globe_disk_fixed, java_margin,
    map_content, sequence_rules, view_only_by_input, zoom_keeps_the_place, EmptyScene, FrameFacts,
    JavaBitmap, PaperMask, Played, Screen, Verdict, BARE_MAX_PCT, BARE_PAPER, MAP_CONTENT,
    REST_HOLD_MS, SENTINEL,
};
use loquax_android::schema::{MapRequest, MapShown};

/// The blend the facade drew the view through: what the walk's gesture
/// rules project grounds with (order 1818). The zoom is the EXACT one
/// the driver holds, as `MapView.java` holds it: a moving frame's
/// `shown.zoom_milli` is its tile step's, not the view's.
fn blend_of(x: u32, y: u32, zoom_milli: u32, w: u32, h: u32) -> Blend {
    Blend::new(
        World { x, y },
        f64::from(zoom_milli) / f64::from(MILLI),
        w,
        h,
    )
}

/// The heap as the process holds it: live bytes and the most since the
/// last reset, the "native heap" of a gesture.
struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call is the system allocator's with the same layout; the
// counters are only counted.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            let now = LIVE.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: as above.
        unsafe { System.dealloc(ptr, layout) };
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new: usize) -> *mut u8 {
        // SAFETY: as above.
        let p = unsafe { System.realloc(ptr, layout, new) };
        if !p.is_null() {
            let now = match new >= layout.size() {
                true => {
                    LIVE.fetch_add(new - layout.size(), Ordering::Relaxed) + new - layout.size()
                }
                false => {
                    LIVE.fetch_sub(layout.size() - new, Ordering::Relaxed) - (layout.size() - new)
                }
            };
            PEAK.fetch_max(now, Ordering::Relaxed);
        }
        p
    }
}

#[global_allocator]
static HEAP: Counting = Counting;

fn live() -> usize {
    LIVE.load(Ordering::Relaxed)
}

fn reset_peak() {
    PEAK.store(live(), Ordering::Relaxed);
}

/// A screen the walk draws for: Lew's phone, a tall phone, a tablet, the
/// window, and Lew's phone turned.
#[derive(Clone, Copy)]
struct Size {
    name: &'static str,
    w: u32,
    h: u32,
    density_milli: u32,
}

const SIZES: [Size; 5] = [
    Size {
        name: "1224x2197",
        w: 1224,
        h: 2197,
        density_milli: 2750,
    },
    Size {
        name: "1080x2400",
        w: 1080,
        h: 2400,
        density_milli: 2625,
    },
    Size {
        name: "1600x2560",
        w: 1600,
        h: 2560,
        density_milli: 2000,
    },
    Size {
        name: "900x560",
        w: 900,
        h: 560,
        density_milli: 1000,
    },
    Size {
        name: "2197x1224",
        w: 2197,
        h: 1224,
        density_milli: 2750,
    },
];

/// A fixed centre of the ladder.
#[derive(Clone, Copy)]
struct Centre {
    name: &'static str,
    lat: f64,
    lon: f64,
}

const CENTRES: [Centre; 10] = [
    Centre {
        name: "germany",
        lat: 51.0,
        lon: 10.0,
    },
    Centre {
        name: "morocco",
        lat: 31.0,
        lon: -5.0,
    },
    Centre {
        name: "north-pole",
        lat: 85.0,
        lon: 0.0,
    },
    Centre {
        name: "south-pole",
        lat: -85.0,
        lon: 0.0,
    },
    Centre {
        name: "antimeridian",
        lat: -17.0,
        lon: 179.99,
    },
    // Where the walk's maps directory holds regions: street level drawn
    // from data, not the radar.
    Centre {
        name: "berlin",
        lat: 52.52,
        lon: 13.405,
    },
    Centre {
        name: "florence",
        lat: 43.7752,
        lon: 11.266,
    },
    // The desert relief (1741, its audit 1851): regions and height packs
    // over Erg Chebbi and Erg Chegaga, each centre the packs' z10 tile.
    Centre {
        name: "erg-chebbi",
        lat: 31.2034,
        lon: -4.0430,
    },
    Centre {
        name: "erg-chegaga",
        lat: 29.9930,
        lon: -6.1523,
    },
    // The Bani escarpment (1868, the audit of 1863): the middle of the
    // `bani-z11.lmh` block, its region `morocco/bani.lmr` over it.
    Centre {
        name: "bani",
        lat: 29.7643,
        lon: -6.7676,
    },
];

/// The regions every walk home holds (`leviculum-map/fixtures`).
const REGIONS: [&str; 4] = [
    "firenze.lmr",
    "berlin/wide.lmr",
    "berlin/mitte.lmr",
    "frankfurt/roemer.lmr",
];

/// The desert regions every walk home holds, under the names the autoload
/// gives them ([`loquax::mapload::auto_name`]): regions on disk, whose
/// height packs the loader brings (1868).
const DESERT: [&str; 3] = [
    "morocco/merzouga.lmr",
    "morocco/chegaga.lmr",
    "morocco/bani.lmr",
];

/// The height packs a local range server holds beside its catalogue, one
/// block each under the desert regions: what the loader fetches into every
/// home ([`fetch_heights`]), never copied there (the audit of 1863).
const PACKS: [&str; 3] = ["erg-chebbi-z10.lmh", "erg-chegaga-z10.lmh", "bani-z11.lmh"];

/// The ground packs every walk home holds (1743): one z9 block each under
/// the desert centres, cut from the Morocco pilot box. No loader brings
/// ground packs yet, so they are copied in, as a hand-installed pack is.
const GROUND: [&str; 3] = [
    "ground-chebbi-z9.lmg",
    "ground-chegaga-z9.lmg",
    "ground-bani-z9.lmg",
];

const HZ: f64 = 60.0;

/// The views whose scene really is one colour (LV-1009): a frame whose
/// image name holds the first word passes `map_content` with the second
/// as its reason, and only while its one colour is the table's water.
const EMPTY_SCENES: [(&str, &str); 1] = [(
    "-north-pole-",
    "the Arctic Ocean at 85 N, open sea with no feature in view",
)];

/// The light table's paper as the screen shows it (RGB 565 widened):
/// what [`PaperMask`] calls bare.
fn paper() -> [u8; 3] {
    leviculum_mapfill::frame::rgb888(leviculum_mapfill::style::LIGHT.background)
}
const NOW: WallTime = WallTime {
    unix_secs: 1_790_000_000,
    offset_secs: 0,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fault {
    OversizedBitmap,
    BlankHalf,
    StrayLabel,
    ErrorText,
    SlowFrame,
    HeapKept,
    ViewLost,
    /// The screen's picture of a moving frame shifted three pixels: the
    /// wobble the `globe_disk_fixed` rule must catch (order 1818).
    DiskShift,
    /// The view's centre pushed five pixels while a zoom crosses the
    /// handover: the jump `zoom_keeps_the_place` must catch (order 1818).
    ZoomDrift,
    /// Every moving frame's lower half painted bare paper: the emptied
    /// frame `bare_paper` must catch (order 1853).
    BareFrame,
    /// Every frame, moving or at rest, painted bare paper whole: the
    /// blank view whose rest frame is blank too, which `bare_paper`
    /// passes and `map_content` must catch (LV-1009).
    BlankFrame,
    /// A view written with no input (1819): the second frame asked again
    /// at rest with the same view answers a zoom half a step out, as the
    /// desktop's minute beat and a landed region did; the stray view
    /// rides along, as Java feeds it back. `view_only_by_input` must
    /// catch it.
    StrayView,
}

impl Fault {
    fn of(word: &str) -> Option<Self> {
        Some(match word {
            "oversized-bitmap" => Self::OversizedBitmap,
            "blank-half" => Self::BlankHalf,
            "stray-label" => Self::StrayLabel,
            "error-text" => Self::ErrorText,
            "slow-frame" => Self::SlowFrame,
            "heap-kept" => Self::HeapKept,
            "view-lost" => Self::ViewLost,
            "disk-shift" => Self::DiskShift,
            "zoom-drift" => Self::ZoomDrift,
            "bare-frame" => Self::BareFrame,
            "blank-frame" => Self::BlankFrame,
            "stray-view" => Self::StrayView,
            _ => return None,
        })
    }
}

/// The walk's state: where it writes, and Java's side of the last frame.
struct Walk {
    out: PathBuf,
    variant: String,
    rows: std::fs::File,
    fault: Option<Fault>,
    homes: PathBuf,
    failed: usize,
}

/// Java's view of one map screen: whether the last frame turned, the
/// screen it shows, the Bitmap it reuses.
struct Java {
    dir: String,
    size: Size,
    turns: bool,
    screen: Screen,
    bitmap: JavaBitmap,
    /// The last view asked at rest and how often in a row (1819): what
    /// the `stray-view` fault counts.
    rest_asked: Option<((u32, u32, u32), u32)>,
}

/// One drawn frame: what the library said, its time, its names.
struct Drawn {
    shown: MapShown,
    ms: f64,
    names: Vec<DrawnName>,
    /// A settled frame's views, one per frame its settle asked (1819):
    /// the first the view asked, the rest asked again with no input.
    views: Vec<(u32, u32, u32)>,
    /// The held clock the settle ran over, milliseconds.
    held_ms: u64,
}

/// The view a frame answered: its centre and its zoom in thousandths.
fn view_of(shown: &MapShown) -> (u32, u32, u32) {
    (shown.x, shown.y, shown.zoom_milli)
}

impl Java {
    fn new(dir: &Path, size: Size) -> Self {
        Self {
            dir: dir.display().to_string(),
            size,
            turns: false,
            screen: Screen::default(),
            bitmap: JavaBitmap::new(0, 0),
            rest_asked: None,
        }
    }

    /// The request Java makes: its screen, its margins, `moving`, the
    /// view of the last frame.
    fn ask(&self, moving: bool) -> MapRequest {
        let s = self.size;
        MapRequest {
            dir: self.dir.clone(),
            w: s.w,
            h: s.h,
            density_milli: s.density_milli,
            margin_x: java_margin(s.w, self.turns),
            margin_y: java_margin(s.h, self.turns),
            moving,
            about_x: (s.w / 2) as i32,
            about_y: (s.h / 2) as i32,
            ..MapRequest::default()
        }
    }

    /// `ask` drawn as `MapView` draws it: into a Bitmap of the frame Java
    /// expects, the screen kept or, on a failure, the last scaled.
    fn draw(&mut self, ask: &MapRequest, fault: Option<Fault>) -> Drawn {
        let (bw, bh) = (ask.w + 2 * ask.margin_x, ask.h + 2 * ask.margin_y);
        let (bw, bh) = match fault {
            Some(Fault::OversizedBitmap) => (bw * 3 / 2, bh * 3 / 2),
            _ => (bw, bh),
        };
        if self.bitmap.size != (bw, bh) {
            self.bitmap = JavaBitmap::new(bw, bh);
        } else {
            self.bitmap.clear();
        }
        let t = Instant::now();
        if fault == Some(Fault::SlowFrame) && ask.moving {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let mut shown = map::render_into(ask, Some(Vec::new()), NOW, &mut self.bitmap);
        let ms = t.elapsed().as_secs_f64() * 1e3;
        let asked = ask.zoom_milli.unwrap_or(self.screen.zoom_milli);
        self.screen = match shown.ok {
            true => Screen::landed(
                &self.bitmap.rgba,
                shown.w,
                (shown.margin_x, shown.margin_y),
                (ask.w, ask.h),
                shown.zoom_milli,
            ),
            false => self.screen.failed((ask.w, ask.h), asked),
        };
        if shown.ok {
            self.turns = shown.turns;
        }
        let mut names = map::drawn_names(Path::new(&self.dir)).unwrap_or_default();
        // A frame asked at rest with a view and no gesture: the same view
        // again in a row is what `stray-view` writes over.
        let still = !ask.moving
            && ask.pan_x == 0
            && ask.pan_y == 0
            && ask.zoom_by == 0
            && ask.zoom_by_milli == 0
            && ask.at_lat_e6.is_none();
        let asked_view = match (ask.x, ask.y, ask.zoom_milli) {
            (Some(x), Some(y), Some(z)) if still => Some((x, y, z)),
            _ => None,
        };
        self.rest_asked = asked_view.map(|v| match self.rest_asked {
            Some((last, n)) if last == v => (v, n + 1),
            _ => (v, 1),
        });
        match fault {
            Some(Fault::BlankHalf) => {
                let half = self.screen.rgba.len() / 2;
                for px in self.screen.rgba[half..].chunks_exact_mut(4) {
                    px.copy_from_slice(&SENTINEL);
                }
            }
            Some(Fault::ErrorText) => shown.notice = Some("injected notice".to_string()),
            Some(Fault::BareFrame) if ask.moving => {
                let paper = paper();
                let half = self.screen.rgba.len() / 8 * 4;
                for px in self.screen.rgba[half..].chunks_exact_mut(4) {
                    px.copy_from_slice(&[paper[0], paper[1], paper[2], 255]);
                }
            }
            Some(Fault::BlankFrame) => {
                let paper = paper();
                for px in self.screen.rgba.chunks_exact_mut(4) {
                    px.copy_from_slice(&[paper[0], paper[1], paper[2], 255]);
                }
            }
            Some(Fault::StrayLabel) => names.extend(stray(&shown, ask)),
            // The wobble: every moving frame's picture three pixels to
            // the right of where the frame drew it; the rest frame, the
            // disk rule's reference, stays put.
            Some(Fault::DiskShift) if ask.moving => {
                let w = self.screen.w as usize * 4;
                for row in self.screen.rgba.chunks_exact_mut(w) {
                    row.rotate_right(3 * 4);
                }
            }
            // The jump: once a zoom stands in the handover, the view's
            // centre is pushed five pixels; Java feeds the drifted view
            // back, as a real drift would ride along.
            Some(Fault::ZoomDrift) if (ask.zoom_by_milli != 0 || ask.zoom_by != 0) && shown.ok => {
                let t = blend_of(shown.x, shown.y, shown.zoom_milli, ask.w, ask.h).t();
                if t > 0.0 && t < 1.0 {
                    let unit = (24.0 - f64::from(shown.zoom_milli) / f64::from(MILLI)).exp2();
                    shown.x = shown.x.wrapping_add((5.0 * unit) as u32);
                }
            }
            Some(Fault::StrayView) if shown.ok && self.rest_asked.is_some_and(|(_, n)| n == 2) => {
                shown.zoom_milli = shown.zoom_milli.saturating_sub(MILLI / 2);
            }
            _ => {}
        }
        Drawn {
            shown,
            ms,
            names,
            views: Vec::new(),
            held_ms: 0,
        }
    }

    /// The view the last frame showed, asked again at rest until its
    /// fades and tiles are done, on a held clock: what a person sees once
    /// the screen is still.
    fn settle(&mut self, mut ask: MapRequest, fault: Option<Fault>) -> Drawn {
        let dir = PathBuf::from(&self.dir);
        let mut clock = 10_000u64;
        map::tune_clock(&dir, Some(clock));
        let mut drawn = self.draw(&ask, fault);
        let mut views = vec![view_of(&drawn.shown)];
        for _ in 0..40 {
            if !drawn.shown.ok || !drawn.shown.pending {
                break;
            }
            clock += 100;
            map::tune_clock(&dir, Some(clock));
            ask = MapRequest {
                x: Some(drawn.shown.x),
                y: Some(drawn.shown.y),
                zoom_milli: Some(drawn.shown.zoom_milli),
                at_lat_e6: None,
                at_lon_e6: None,
                at_zoom_milli: None,
                margin_x: java_margin(ask.w, self.turns),
                margin_y: java_margin(ask.h, self.turns),
                // A frame landed at rest: Java's leftover gesture is
                // reset (`MapView.place`), so the ask again carries no
                // pan and no zoom. Repeating the first ask's made the
                // view creep on every frame of a pinch's settle, which
                // `view_only_by_input` (1819) showed.
                pan_x: 0,
                pan_y: 0,
                pan_x_milli: 0,
                pan_y_milli: 0,
                pan_about: false,
                zoom_by: 0,
                zoom_by_milli: 0,
                ..ask
            };
            drawn = self.draw(&ask, fault);
            if drawn.shown.ok {
                views.push(view_of(&drawn.shown));
            }
        }
        map::tune_clock(&dir, None);
        drawn.views = views;
        drawn.held_ms = clock - 10_000;
        drawn
    }

    /// The view `last` showed, asked again at rest as Java asks it, the
    /// answer fed back, for [`REST_HOLD_MS`] of held clock, a frame every
    /// ten seconds (1819): no input, so every frame must show it. The
    /// views the frames showed.
    fn hold(&mut self, last: &MapShown, fault: Option<Fault>) -> Vec<(u32, u32, u32)> {
        let dir = PathBuf::from(&self.dir);
        let mut clock = 500_000u64;
        let mut shown = last.clone();
        let mut views = Vec::new();
        while clock < 500_000 + REST_HOLD_MS {
            clock += 10_000;
            map::tune_clock(&dir, Some(clock));
            let ask = MapRequest {
                x: Some(shown.x),
                y: Some(shown.y),
                zoom_milli: Some(shown.zoom_milli),
                ..self.ask(false)
            };
            let drawn = self.draw(&ask, fault);
            if drawn.shown.ok {
                views.push(view_of(&drawn.shown));
                shown = drawn.shown;
            }
        }
        map::tune_clock(&dir, None);
        views
    }
}

/// Four names that break every label rule: across the right edge, on the
/// friends button, over each other, of zoom 20.
fn stray(shown: &MapShown, ask: &MapRequest) -> Vec<DrawnName> {
    let (mx, my) = (shown.margin_x as i32, shown.margin_y as i32);
    let (w, h) = (ask.w as i32, ask.h as i32);
    let d = ask.density_milli as i32 / 1000;
    let at = |x0: i32, y0: i32, x1: i32, y1: i32| Rect {
        x0: x0 + mx,
        y0: y0 + my,
        x1: x1 + mx,
        y1: y1 + my,
    };
    let name = |text: &str, r: Rect| DrawnName {
        text: text.to_string(),
        kind: leviculum_map::labels::LabelKind::City,
        min_zoom: 20,
        at: (0.0, 0.0),
        angle: 0.0,
        boxes: vec![r],
        alpha: 255,
        shown: true,
    };
    vec![
        name("injected edge", at(w - 40, h / 3, w + 40, h / 3 + 20)),
        name(
            "injected button",
            at(w - 60 * d, h - 50 * d, w - 30 * d, h - 30 * d),
        ),
        name("injected pile", at(w / 4, h / 4, w / 4 + 80, h / 4 + 20)),
        name(
            "injected pile too",
            at(w / 4 + 10, h / 4 + 5, w / 4 + 90, h / 4 + 25),
        ),
    ]
}

/// Bring the height packs of the desert regions in `maps` as the device
/// does (1868, the audit of 1863): a local range server holds [`PACKS`]
/// and their catalogue, and the shell's loader with
/// [`loquax::mapload::Loader::with_heights`] finds the regions on disk and
/// fetches the blocks under them. Every pack must land; the first home
/// says what came.
fn fetch_heights(maps: &Path, fixtures: &Path) {
    use leviculum_mapcut::heights::Catalogue;
    use loquax::mapload::{Loader, Source, Step};
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let mut catalogue = Catalogue::default();
    let mut files = Vec::new();
    for pack in PACKS {
        let bytes =
            std::fs::read(fixtures.join(pack)).unwrap_or_else(|e| die(&format!("{pack}: {e}")));
        if let Err(e) = catalogue.add_pack(pack, &bytes) {
            die(&format!("{pack}: {e}"));
        }
        files.push((pack.to_string(), bytes));
    }
    files.push(("heights.tsv".to_string(), catalogue.write().into_bytes()));
    let serve = leviculum_mapcut::serve::Serve::start(files)
        .unwrap_or_else(|e| die(&format!("the heights server: {e}")));
    let started = Instant::now();
    let mut loader = Loader::new(
        loquax::picture::Maps::new(Some(maps.to_path_buf())),
        Source::Url(serve.url("no-map.pmtiles")),
        1 << 30,
    )
    .with_heights(serve.url("heights.tsv"));
    // The view's decision, as the autoload makes it: the regions on disk
    // want their packs from here on.
    loader.schedule(Vec::new(), Vec::new(), 0);
    let mut landed: Vec<String> = Vec::new();
    loop {
        for step in loader.poll(0) {
            if let Step::Heights { landed: l, .. } = step {
                match l {
                    Ok(l) => landed.extend(l.packs),
                    Err(e) => die(&format!("a height fetch failed: {e}")),
                }
            }
        }
        if !loader.busy() {
            break;
        }
        if started.elapsed().as_secs() > 60 {
            die("the height packs did not land in 60 s");
        }
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
    landed.sort();
    if landed.len() != PACKS.len() {
        die(&format!(
            "{} packs landed, {} served: {landed:?}",
            landed.len(),
            PACKS.len()
        ));
    }
    if !SAID.swap(true, Ordering::Relaxed) {
        println!(
            "render_walk: heights through the loader: {landed:?}, {} bytes in {} ms",
            serve.sent(),
            started.elapsed().as_millis()
        );
    }
}

impl Walk {
    /// A fresh app home: the regions, no autoload.
    fn home(&self, name: &str) -> PathBuf {
        let home = self.homes.join(name);
        let _ = std::fs::remove_dir_all(&home);
        let maps = home.join("maps");
        if let Err(e) = std::fs::create_dir_all(&maps) {
            die(&format!("{}: {e}", maps.display()));
        }
        let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../leviculum-map/fixtures");
        for region in REGIONS {
            let to = maps.join(region.replace('/', "-"));
            if let Err(e) = std::fs::copy(fixtures.join(region), &to) {
                die(&format!("{region}: {e}"));
            }
        }
        for region in DESERT {
            let header = std::fs::File::open(fixtures.join(region))
                .map_err(|e| e.to_string())
                .and_then(|f| {
                    leviculum_map::region::Region::open(f)
                        .map(|r| *r.header())
                        .map_err(|e| format!("{e:?}"))
                })
                .unwrap_or_else(|e| die(&format!("{region}: {e}")));
            let name =
                loquax::mapload::auto_name(&header.bounds, (header.min_zoom, header.max_zoom));
            if let Err(e) = std::fs::copy(fixtures.join(region), maps.join(name)) {
                die(&format!("{region}: {e}"));
            }
        }
        fetch_heights(&maps, &fixtures);
        for pack in GROUND {
            if let Err(e) = std::fs::copy(fixtures.join(pack), maps.join(pack)) {
                die(&format!("{pack}: {e}"));
            }
        }
        if let Err(e) = std::fs::write(
            home.join(loquax::config::CONFIG_FILE),
            "map_autoload = off\n",
        ) {
            die(&format!("config: {e}"));
        }
        home
    }

    /// One TSV row a verdict, `at` its kind, sequence, size, centre, zoom
    /// and image.
    fn rows(&mut self, at: [&str; 6], verdicts: &[Verdict]) {
        let [kind, sequence, size, centre, zoom, image] = at;
        let mut text = String::new();
        let clean = |s: &str| s.replace(['\t', '\n'], " ");
        for v in verdicts {
            if !v.pass {
                self.failed += 1;
            }
            let _ = writeln!(
                text,
                "{}\t{kind}\t{sequence}\t{size}\t{centre}\t{zoom}\t{image}\t{}\t{:.3}\t{:.3}\t{}\t{}",
                self.variant,
                v.rule,
                v.value,
                v.limit,
                if v.pass { "pass" } else { "FAIL" },
                clean(&v.note)
            );
        }
        if let Err(e) = self.rows.write_all(text.as_bytes()) {
            die(&format!("rows: {e}"));
        }
    }

    /// The frame rules of `drawn` on `java`'s screen, the thumbnail, and
    /// the whole screen when a rule failed; the image's name.
    fn judge(&mut self, java: &Java, drawn: &Drawn, settled: bool, image: &str) -> Vec<Verdict> {
        let table = match drawn.shown.dark {
            true => MapTheme::Dark,
            false => MapTheme::Light,
        };
        if std::env::var("RENDER_WALK_NAMES").as_deref() == Ok(image) {
            for n in &drawn.names {
                eprintln!(
                    "NAME {:?} alpha={} shown={} boxes={:?} margin={},{}",
                    n.text, n.alpha, n.shown, n.boxes, drawn.shown.margin_x, drawn.shown.margin_y
                );
            }
        }
        let mut verdicts = frame_rules(&FrameFacts {
            shown: &drawn.shown,
            screen: &java.screen,
            view: (java.size.w, java.size.h),
            density: java.size.density_milli as f32 / 1000.0,
            names: &drawn.names,
            settled,
            space: leviculum_mapfill::frame::rgb888(leviculum_map::outline::space(table)),
        });
        if let Some((_, why)) = EMPTY_SCENES.iter().find(|(at, _)| image.contains(at)) {
            let scene = EmptyScene {
                colour: leviculum_mapfill::frame::rgb888(
                    table.palette().area(leviculum_mapfill::style::Class::Water),
                ),
                why,
            };
            let excused = map_content(
                &java.screen,
                &drawn.names,
                (drawn.shown.margin_x, drawn.shown.margin_y),
                Some(&scene),
            );
            for v in verdicts.iter_mut().filter(|v| v.rule == MAP_CONTENT) {
                *v = excused.clone();
            }
        }
        // A settle asked its view again with no input (1819): every
        // frame of it shows the view it started at.
        if settled && drawn.views.len() > 1 {
            verdicts.push(view_only_by_input(
                drawn.views[0],
                &drawn.views[1..],
                drawn.held_ms,
            ));
        }
        write_png(
            &self.out.join("thumb").join(format!("{image}.png")),
            &java.screen,
            480,
        );
        if verdicts.iter().any(|v| !v.pass) {
            write_png(
                &self.out.join("full").join(format!("{image}.png")),
                &java.screen,
                u32::MAX,
            );
        }
        verdicts
    }

    /// The zoom ladder at `centre` on `size`: from the world at its
    /// smallest to the deepest zoom, each zoom settled and judged.
    fn ladder(&mut self, size: Size, centre: Centre, quick: bool) {
        let home = self.home(&format!("ladder-{}-{}", size.name, centre.name));
        map::hold_rung(&home, Some(0));
        let mut java = Java::new(&home, size);
        let at = project(LatLon::from_degrees(centre.lat, centre.lon));
        let first = MapRequest {
            x: Some(at.x),
            y: Some(at.y),
            zoom_milli: Some(0),
            ..java.ask(false)
        };
        let probe = java.draw(&first, None);
        let (floor, top) = match probe.shown.ok {
            true => (
                probe.shown.min_zoom_milli,
                u32::from(probe.shown.max_zoom) * MILLI,
            ),
            false => (2 * MILLI, 16 * MILLI),
        };
        let mut zooms = vec![floor];
        let mut z = floor.div_ceil(MILLI) * MILLI;
        if z == floor {
            z += MILLI;
        }
        while z <= top {
            zooms.push(z);
            z += MILLI;
        }
        if quick {
            zooms.retain(|&z| z == floor || [4, 6, 8, 10, 12, 14, 16].contains(&(z / MILLI)));
        }
        for zoom in zooms {
            let ask = MapRequest {
                x: Some(at.x),
                y: Some(at.y),
                zoom_milli: Some(zoom),
                ..java.ask(false)
            };
            let drawn = java.settle(ask, self.fault);
            let image = format!(
                "{}-ladder-{}-{}-z{:05}",
                self.variant, size.name, centre.name, zoom
            );
            let verdicts = self.judge(&java, &drawn, true, &image);
            let words = format!("{:.3}", f64::from(zoom) / f64::from(MILLI));
            self.rows(
                ["frame", "ladder", size.name, centre.name, &words, &image],
                &verdicts,
            );
        }
        map::tune_tiles(&home, None, true);
    }

    /// The 1799 item 0 proof: the zoom strip from the farthest view to
    /// street level, every half zoom step, on the phone frame, `t`
    /// printed per image — pins and labels judged as every ladder frame
    /// is. The pictures are the proof; the rules ride along.
    fn strip(&mut self, size: Size, centre: Centre) {
        let home = self.home(&format!("strip-{}-{}", size.name, centre.name));
        map::hold_rung(&home, Some(0));
        let mut java = Java::new(&home, size);
        let at = project(LatLon::from_degrees(centre.lat, centre.lon));
        let first = MapRequest {
            x: Some(at.x),
            y: Some(at.y),
            zoom_milli: Some(0),
            ..java.ask(false)
        };
        let probe = java.draw(&first, None);
        let (floor, top) = match probe.shown.ok {
            true => (
                probe.shown.min_zoom_milli,
                u32::from(probe.shown.max_zoom) * MILLI,
            ),
            false => (2 * MILLI, 16 * MILLI),
        };
        let mut zooms = vec![floor];
        let mut z = floor.div_ceil(MILLI / 2) * (MILLI / 2);
        if z == floor {
            z += MILLI / 2;
        }
        while z <= top {
            zooms.push(z);
            z += MILLI / 2;
        }
        let mut times: Vec<f64> = Vec::new();
        for zoom in zooms {
            let ask = MapRequest {
                x: Some(at.x),
                y: Some(at.y),
                zoom_milli: Some(zoom),
                ..java.ask(false)
            };
            let drawn = java.settle(ask, self.fault);
            times.push(drawn.ms);
            // Where the frame's time went, pass by pass (order 1818):
            // the strip is the measuring tool for the handover's cost.
            let trace = map::frame_trace(&home);
            let spent: String = trace
                .iter()
                .map(|(p, us)| format!("{p:?} {:.1}", f64::from(*us) / 1e3))
                .collect::<Vec<_>>()
                .join(", ");
            println!(
                "strip-frame {} {} z{:.3} {:.1} ms: {spent}",
                size.name,
                centre.name,
                f64::from(zoom) / f64::from(MILLI),
                drawn.ms
            );
            let image = format!(
                "{}-strip-{}-{}-z{:05}",
                self.variant, size.name, centre.name, zoom
            );
            let verdicts = self.judge(&java, &drawn, true, &image);
            let t = leviculum_map::blend::Blend::new(
                at,
                f64::from(zoom) / f64::from(MILLI),
                size.w,
                size.h,
            )
            .t();
            let words = format!("{:.3} t={t:.3}", f64::from(zoom) / f64::from(MILLI));
            self.rows(
                ["frame", "strip", size.name, centre.name, &words, &image],
                &verdicts,
            );
        }
        times.sort_by(f64::total_cmp);
        let q = |p: f64| times[(((times.len() - 1) as f64) * p) as usize];
        println!(
            "strip {} {}: {} frames, p50 {:.1} ms, p95 {:.1} ms, worst {:.1} ms",
            size.name,
            centre.name,
            times.len(),
            q(0.5),
            q(0.95),
            times[times.len() - 1]
        );
        map::tune_tiles(&home, None, true);
    }

    /// A gesture: `steps` moving frames from the settled view `start`,
    /// each asked by `step` from the last frame, then a frame at rest.
    /// Every frame judged; the frame times and the heap judged at the end.
    /// `while_drawn` is the share of a drag frame's move the finger makes
    /// while that frame renders, as on the device, where the finger does
    /// not wait for the library (order 1883): it reaches the mirror after
    /// the draw and before `place`, so the frame lands with a drag it did
    /// not absorb.
    #[allow(clippy::too_many_arguments)]
    fn gesture(
        &mut self,
        name: &str,
        size: Size,
        centre: Centre,
        zoom_milli: u32,
        steps: usize,
        while_drawn: f64,
        step: &dyn Fn(usize, &MapShown, MapRequest) -> Option<MapRequest>,
    ) {
        let home = self.home(&format!("gesture-{name}-{}", size.name));
        self.gesture_in(
            home,
            name,
            size,
            centre,
            zoom_milli,
            steps,
            while_drawn,
            step,
        );
    }

    /// [`gesture`](Self::gesture) in a home prepared by the caller.
    #[allow(clippy::too_many_arguments)]
    fn gesture_in(
        &mut self,
        home: PathBuf,
        name: &str,
        size: Size,
        centre: Centre,
        zoom_milli: u32,
        steps: usize,
        while_drawn: f64,
        step: &dyn Fn(usize, &MapShown, MapRequest) -> Option<MapRequest>,
    ) {
        let mut java = Java::new(&home, size);
        let at = project(LatLon::from_degrees(centre.lat, centre.lon));
        let start = MapRequest {
            x: Some(at.x),
            y: Some(at.y),
            zoom_milli: Some(zoom_milli),
            ..java.ask(false)
        };
        let mut last = java.settle(start, self.fault).shown;
        // The device's gesture arithmetic (order 1833): MapView.java
        // accumulates the events between frames and encodes them as one
        // pan-and-zoom-about-the-focus request; the walk drives exactly
        // that arithmetic through its mirror, not the library entries
        // the device never calls — which is how the walk stayed green
        // (0 of 670) while the APK lost Morocco by 300 km.
        let mut mirror = loquax_android::gesture::Gesture::new(size.w, size.h);
        mirror.place(&last, false, false, false);
        reset_peak();
        let heap_start = live();
        let mut held: Vec<u8> = Vec::new();
        if self.fault == Some(Fault::HeapKept) {
            held = vec![1u8; 384 << 20];
        }
        let mut played = Played {
            hz: HZ,
            heap_start,
            ..Played::default()
        };
        // The gesture's frames run on a held clock, 16 ms a frame, so
        // two runs give identical frames (order 1818); the frame TIMES
        // stay the wall clock's, measured around the draw itself.
        let dir = PathBuf::from(&java.dir);
        let mut clock = 50_000u64;
        // The space colour the disk is fitted against, and the disk the
        // gesture's frames are held to: the reference frame at the same
        // zoom (order 1818, the wobble item).
        let space =
            leviculum_mapfill::frame::rgb888(leviculum_map::outline::space(MapTheme::Light));
        let mut disk_ref: Option<(u32, (f64, f64, f64))> = None;
        if last.ok && last.turns {
            disk_ref = disk_fit(&java.screen, space).map(|fit| (last.zoom_milli, fit));
        }
        // The ground under the pinch focus at the gesture's start, once
        // a step zooms (order 1818, the Morocco-to-Spain jump).
        let mut ground: Option<(World, f64, f64)> = None;
        // The exact zoom, held by the driver as MapView.java holds it
        // (1134): a moving frame's answer carries its tile step's zoom
        // (1155), and feeding that back snapped the pinch to whole
        // steps and judged the step view instead of the screen's.
        let mut exact_zoom = last.zoom_milli;
        // The frames with enough bare paper to fail `bare_paper`: their
        // view and mask, judged against the same view at rest once the
        // gesture's times and heap are taken.
        let mut suspects: Vec<(String, MapShown, PaperMask)> = Vec::new();
        for i in 0..steps {
            let base = MapRequest {
                x: Some(last.x),
                y: Some(last.y),
                zoom_milli: Some(exact_zoom),
                ..java.ask(true)
            };
            let Some(intent) = step(i, &last, base) else {
                break;
            };
            let by = i64::from(intent.zoom_by) * i64::from(MILLI) + i64::from(intent.zoom_by_milli);
            if by != 0 && ground.is_none() {
                // The ground under the fingers as the gesture maths picks
                // it: the raw inverse answers thousandths of a pixel away,
                // which the pinch magnifies into the judgement.
                let (fx, fy) = (f64::from(intent.about_x), f64::from(intent.about_y));
                ground = loquax::mapframe::ground_under(
                    &ExactView::new(
                        World {
                            x: last.x,
                            y: last.y,
                        },
                        exact_zoom,
                        size.w,
                        size.h,
                    ),
                    fx,
                    fy,
                )
                .map(|g| (g, fx, fy));
            }
            // The share of this frame's drag the finger makes while the
            // frame renders: none for a zoom or a jump.
            let pan = (intent.pan_x, intent.pan_y);
            let late = match by == 0 && intent.at_lat_e6.is_none() {
                true => while_drawn,
                false => 0.0,
            };
            let ask = match intent.at_lat_e6.is_some() {
                // A tap or the search recentres without fingers: the
                // request goes as the view asks it.
                true => intent,
                false => {
                    if by != 0 {
                        #[allow(clippy::cast_precision_loss)]
                        mirror.on_scale(
                            2f64.powf(by as f64 / 1000.0),
                            f64::from(intent.about_x),
                            f64::from(intent.about_y),
                        );
                    }
                    if intent.pan_x != 0 || intent.pan_y != 0 {
                        // A drag grabs the middle of the screen.
                        mirror.on_scroll(
                            f64::from(intent.pan_x) * (1.0 - late),
                            f64::from(intent.pan_y) * (1.0 - late),
                            f64::from(size.w) / 2.0,
                            f64::from(size.h) / 2.0,
                        );
                    }
                    MapRequest {
                        dir: java.dir.clone(),
                        density_milli: size.density_milli,
                        ..mirror.ask()
                    }
                }
            };
            clock += 16;
            map::tune_clock(&dir, Some(clock));
            let drawn = java.draw(&ask, self.fault);
            played.frame_ms.push(drawn.ms);
            let image = format!("{}-{name}-{}-f{i:03}", self.variant, size.name);
            let mut verdicts = self.judge(&java, &drawn, false, &image);
            if drawn.shown.ok && !drawn.shown.dark {
                let mask = PaperMask::of(&java.screen, paper());
                match mask.share_pct() > BARE_MAX_PCT {
                    true => {
                        write_png(
                            &self.out.join("full").join(format!("{image}.png")),
                            &java.screen,
                            u32::MAX,
                        );
                        suspects.push((image.clone(), drawn.shown.clone(), mask));
                    }
                    // Less paper than the limit: no rest frame can make
                    // more of it bare.
                    false => verdicts.push(Verdict {
                        rule: BARE_PAPER,
                        value: mask.share_pct(),
                        limit: BARE_MAX_PCT,
                        pass: true,
                        note: "paper share, the bound".to_string(),
                    }),
                }
            }
            if drawn.shown.ok {
                let lo = i64::from(drawn.shown.min_zoom_milli);
                let hi = i64::from(drawn.shown.max_zoom) * i64::from(MILLI);
                exact_zoom = (i64::from(exact_zoom) + by).clamp(lo, hi.max(lo)) as u32;
            }
            if late > 0.0 && pan != (0, 0) {
                // The rest of the move, made while the frame rendered.
                mirror.on_scroll(
                    f64::from(pan.0) * late,
                    f64::from(pan.1) * late,
                    f64::from(size.w) / 2.0,
                    f64::from(size.h) / 2.0,
                );
            }
            if drawn.shown.ok {
                mirror.place(
                    &drawn.shown,
                    ask.moving,
                    loquax_android::gesture::jumps(&ask),
                    false,
                );
            }
            if drawn.shown.ok && drawn.shown.turns {
                if let Some(fit) = disk_fit(&java.screen, space) {
                    // Where Java SHOWS the disk until the next frame: the
                    // frame under the leftover transform (MapView.onDraw,
                    // shownX). The frame's own disk held while the shown
                    // one slid with the finger (order 1883).
                    let (cx, cy) = mirror.drawn(fit.0, fit.1);
                    let rx = mirror.drawn(fit.0 + fit.2, fit.1).0;
                    let fit = (cx, cy, rx - cx);
                    let centred = by != 0
                        && ask.about_x == (size.w / 2) as i32
                        && ask.about_y == (size.h / 2) as i32;
                    match disk_ref {
                        Some((z, reference)) if z == drawn.shown.zoom_milli => {
                            verdicts.push(globe_disk_fixed(fit, reference));
                        }
                        // A centred pinch scales the disk about its
                        // centre: the centre holds to the rest frame's,
                        // the radius is free (audit of 1818, cond. 12).
                        Some((_, reference)) if centred => {
                            verdicts.push(globe_disk_centred(fit, reference));
                        }
                        _ => disk_ref = Some((drawn.shown.zoom_milli, fit)),
                    }
                }
            }
            if let (Some((g, fx, fy)), true) = (ground, drawn.shown.ok) {
                // Where the ground is drawn on the SCREEN: the frame's
                // own projection, then the leftover transform Java shows
                // the frame under until the next one lands.
                let (px, py) = blend_of(
                    drawn.shown.x,
                    drawn.shown.y,
                    drawn.shown.zoom_milli,
                    size.w,
                    size.h,
                )
                .to_screen(g);
                let (sx, sy) = mirror.drawn(px, py);
                let off = (sx - fx).hypot(sy - fy);
                verdicts.push(zoom_keeps_the_place(
                    off,
                    format!("focus ({fx:.0}, {fy:.0}), the ground now at ({sx:.1}, {sy:.1})"),
                ));
            }
            let zoom = format!(
                "{:.3}",
                f64::from(drawn.shown.zoom_milli) / f64::from(MILLI)
            );
            self.rows(
                ["frame", name, size.name, centre.name, &zoom, &image],
                &verdicts,
            );
            if drawn.shown.ok {
                last = drawn.shown;
            }
        }
        map::tune_clock(&dir, None);
        let rest = MapRequest {
            dir: java.dir.clone(),
            density_milli: size.density_milli,
            moving: false,
            ..mirror.ask()
        };
        let rest_jumps = loquax_android::gesture::jumps(&rest);
        let drawn = java.settle(rest, self.fault);
        if drawn.shown.ok {
            mirror.place(&drawn.shown, false, rest_jumps, false);
        }
        let image = format!("{}-{name}-{}-rest", self.variant, size.name);
        let mut verdicts = self.judge(&java, &drawn, true, &image);
        // The gesture's rest held two minutes of clock with no input
        // (1819): the view it left stays bit for bit.
        if drawn.shown.ok {
            let held = java.hold(&drawn.shown, self.fault);
            verdicts.push(view_only_by_input(
                view_of(&drawn.shown),
                &held,
                REST_HOLD_MS,
            ));
        }
        // A zoom gesture that comes back to its starting zoom comes back
        // to its starting view: the place it left is in the middle again
        // (order 1818, "zooming in and out again returns to the same
        // view").
        if let (Some(_), true) = (ground, drawn.shown.ok) {
            if drawn.shown.zoom_milli == zoom_milli {
                let b = blend_of(
                    drawn.shown.x,
                    drawn.shown.y,
                    drawn.shown.zoom_milli,
                    size.w,
                    size.h,
                );
                let (px, py) = b.to_screen(at);
                let (cx, cy) = (f64::from(size.w) / 2.0, f64::from(size.h) / 2.0);
                let off = (px - cx).hypot(py - cy);
                verdicts.push(zoom_keeps_the_place(
                    off,
                    format!("out and in again: the start centre is {off:.1} px off the middle"),
                ));
            }
        }
        let zoom = format!(
            "{:.3}",
            f64::from(drawn.shown.zoom_milli) / f64::from(MILLI)
        );
        self.rows(
            ["frame", name, size.name, centre.name, &zoom, &image],
            &verdicts,
        );
        played.heap_peak = PEAK.load(Ordering::Relaxed);
        played.heap_end = live();
        std::hint::black_box(&held);
        drop(held);
        let verdicts = sequence_rules(&played);
        self.rows(
            ["sequence", name, size.name, centre.name, "", &image],
            &verdicts,
        );
        // Each suspect frame's view settled at rest, its paper against
        // the frame's: after the times and the heap, so the settles warm
        // nothing the gesture measured.
        for (image, shown, mask) in suspects {
            let ask = MapRequest {
                x: Some(shown.x),
                y: Some(shown.y),
                zoom_milli: Some(shown.zoom_milli),
                ..java.ask(false)
            };
            let rest = java.settle(ask, None);
            let verdict = match rest.shown.ok {
                true => bare_paper(
                    &mask,
                    &PaperMask::of_rest(
                        &java.screen,
                        paper(),
                        &rest.names,
                        (rest.shown.margin_x, rest.shown.margin_y),
                    ),
                ),
                false => Verdict {
                    rule: BARE_PAPER,
                    value: 100.0,
                    limit: BARE_MAX_PCT,
                    pass: false,
                    note: "the rest frame of this view failed".to_string(),
                },
            };
            write_png(
                &self.out.join("thumb").join(format!("{image}-at-rest.png")),
                &java.screen,
                480,
            );
            let zoom = format!("{:.3}", f64::from(shown.zoom_milli) / f64::from(MILLI));
            self.rows(
                ["frame", name, size.name, centre.name, &zoom, &image],
                &[verdict],
            );
        }
        map::tune_tiles(&home, None, true);
    }

    /// The phone turned to landscape and back at rest: the view and its
    /// zoom where they were (the library's half of walk finding 10).
    fn rotation(&mut self, size: Size, centre: Centre) {
        let home = self.home(&format!("gesture-rotate-{}", size.name));
        let mut java = Java::new(&home, size);
        let at = project(LatLon::from_degrees(centre.lat, centre.lon));
        let start = MapRequest {
            x: Some(at.x),
            y: Some(at.y),
            zoom_milli: Some(9 * MILLI),
            ..java.ask(false)
        };
        reset_peak();
        let heap_start = live();
        let mut played = Played {
            hz: HZ,
            heap_start,
            ..Played::default()
        };
        let before = java.settle(start, self.fault).shown;
        let turned = Size {
            name: "turned",
            w: size.h,
            h: size.w,
            ..size
        };
        let mut shown = before.clone();
        for (i, s) in [turned, size].into_iter().enumerate() {
            java.size = s;
            let ask = MapRequest {
                x: Some(shown.x),
                y: Some(shown.y),
                zoom_milli: Some(shown.zoom_milli),
                ..java.ask(false)
            };
            let drawn = java.settle(ask, self.fault);
            played.frame_ms.push(drawn.ms);
            let image = format!("{}-rotate-{}-{i}", self.variant, size.name);
            let verdicts = self.judge(&java, &drawn, true, &image);
            let zoom = format!(
                "{:.3}",
                f64::from(drawn.shown.zoom_milli) / f64::from(MILLI)
            );
            self.rows(
                ["frame", "rotate", s.name, centre.name, &zoom, &image],
                &verdicts,
            );
            if drawn.shown.ok {
                shown = drawn.shown;
            }
        }
        // The rotation recreates the Activity on a phone (walk finding
        // 10, 1819): a MapView made anew asks its first frame without a
        // view; the library shows the one the user left, and holds it two
        // minutes with no input.
        let mut fresh = Java::new(&home, size);
        let drawn = fresh.settle(fresh.ask(false), self.fault);
        played.frame_ms.push(drawn.ms);
        let image = format!("{}-rotate-{}-anew", self.variant, size.name);
        let mut verdicts = self.judge(&fresh, &drawn, true, &image);
        if drawn.shown.ok {
            let mut views = vec![view_of(&drawn.shown)];
            views.extend(fresh.hold(&drawn.shown, self.fault));
            verdicts.push(view_only_by_input(view_of(&shown), &views, REST_HOLD_MS));
        }
        let zoom = format!(
            "{:.3}",
            f64::from(drawn.shown.zoom_milli) / f64::from(MILLI)
        );
        self.rows(
            ["frame", "rotate", size.name, centre.name, &zoom, &image],
            &verdicts,
        );
        if self.fault == Some(Fault::ViewLost) {
            shown.x = shown.x.wrapping_add(1 << 20);
        }
        // How far the centre moved, in screen pixels at the zoom before.
        let unit = (32.0 - f64::from(before.zoom_milli) / f64::from(MILLI) - 8.0).exp2();
        let dx = (f64::from(shown.x) - f64::from(before.x)) / unit;
        let dy = (f64::from(shown.y) - f64::from(before.y)) / unit;
        played.moved_px = Some((dx * dx + dy * dy).sqrt());
        played.zoom_moved_milli = Some(shown.zoom_milli.abs_diff(before.zoom_milli));
        played.heap_peak = PEAK.load(Ordering::Relaxed);
        played.heap_end = live();
        let verdicts = sequence_rules(&played);
        let image = format!("{}-rotate-{}-1", self.variant, size.name);
        self.rows(
            ["sequence", "rotate", size.name, centre.name, "", &image],
            &verdicts,
        );
        map::tune_tiles(&home, None, true);
    }

    /// The gestures on `size`.
    fn gestures(&mut self, size: Size) {
        let [germany, _, _, _, _, berlin, _, erg, _, bani] = CENTRES;
        // Over the relief (order 1853): Erg Chebbi's packs and region,
        // each gesture in a fresh home, so the relief store starts cold.
        // Across the relief tiles' seams at z12, 40 px a frame east, 24
        // frames; then pinched from z12 to z14 and back, a quarter step
        // a frame, about the screen's middle.
        self.gesture(
            "erg-pan-seam",
            size,
            erg,
            12 * MILLI,
            24,
            0.0,
            &|_, _, ask| Some(MapRequest { pan_x: 40, ..ask }),
        );
        self.gesture("erg-pinch-12-14", size, erg, 12 * MILLI, 16, 0.0, &{
            let inward = std::cell::Cell::new(true);
            move |_, _: &MapShown, ask| {
                let zoom = ask.zoom_milli.unwrap_or(12 * MILLI);
                if inward.get() && zoom >= 14 * MILLI {
                    inward.set(false);
                }
                if !inward.get() && zoom <= 12 * MILLI {
                    return None;
                }
                let by = if inward.get() { 250 } else { -250 };
                Some(MapRequest {
                    zoom_by_milli: by,
                    ..ask
                })
            }
        });
        // Over the Bani escarpment's relief (1868): its region on disk,
        // its pack brought by the loader; across the seams at z12 as
        // over the erg.
        self.gesture(
            "bani-pan-seam",
            size,
            bani,
            12 * MILLI,
            24,
            0.0,
            &|_, _, ask| Some(MapRequest { pan_x: 40, ..ask }),
        );
        // Across tile seams at z13 over Berlin's region: 40 px a frame
        // east, 24 frames, three seams.
        self.gesture(
            "pan-seam",
            size,
            berlin,
            13 * MILLI,
            24,
            0.0,
            &|_, _, ask| Some(MapRequest { pan_x: 40, ..ask }),
        );
        // Pinched out from z12 to the world at its smallest, a quarter
        // step a frame, then back in to z12.
        self.gesture("pinch-out-in", size, germany, 12 * MILLI, 120, 0.0, &{
            let out = std::cell::Cell::new(true);
            move |_, last: &MapShown, ask| {
                let zoom = ask.zoom_milli.unwrap_or(12 * MILLI);
                if out.get() && zoom <= last.min_zoom_milli {
                    out.set(false);
                }
                if !out.get() && zoom >= 12 * MILLI {
                    return None;
                }
                let by = if out.get() { -250 } else { 250 };
                Some(MapRequest {
                    zoom_by_milli: by,
                    ..ask
                })
            }
        });
        // The same pinch about a thumb's off-centre focus (order 1818):
        // the ground under the focus must stay under it through the
        // whole handover, where the Mercator rule lost Morocco to Spain.
        let (tx, ty) = ((size.w / 3) as i32, (size.h / 3) as i32);
        self.gesture("pinch-at-thumb", size, germany, 12 * MILLI, 120, 0.0, &{
            let out = std::cell::Cell::new(true);
            move |_, last: &MapShown, ask| {
                let zoom = ask.zoom_milli.unwrap_or(12 * MILLI);
                if out.get() && zoom <= last.min_zoom_milli {
                    out.set(false);
                }
                if !out.get() && zoom >= 12 * MILLI {
                    return None;
                }
                let by = if out.get() { -250 } else { 250 };
                Some(MapRequest {
                    zoom_by_milli: by,
                    about_x: tx,
                    about_y: ty,
                    ..ask
                })
            }
        });
        // The world dragged toward the north pole, then around: 40 px a
        // frame, 30 frames each way. The globe turns.
        self.gesture(
            "drag-pole-around",
            size,
            germany,
            3 * MILLI,
            60,
            0.0,
            &|i, _, ask| {
                Some(match i < 30 {
                    true => MapRequest { pan_y: -40, ..ask },
                    false => MapRequest { pan_x: 40, ..ask },
                })
            },
        );
        // The phone's drag path at the zoom floor (order 1883, Lew on APK
        // 254c3f3aa: the earth slid off the picture's centre while a
        // finger turned it, and snapped back when it lifted): the drags
        // of the device smoke's globe-turns-in-place, 30 px a frame, half
        // of each frame's move made while the frame renders. The disk
        // Java shows must not move (globe_disk_fixed).
        self.gesture(
            "drag-globe-floor",
            size,
            germany,
            0,
            80,
            0.5,
            &|i, _, ask| {
                let (x, y) = match i / 20 {
                    0 => (30, 0),
                    1 => (0, -30),
                    2 => (21, 21),
                    _ => (0, 30),
                };
                Some(MapRequest {
                    pan_x: x,
                    pan_y: y,
                    ..ask
                })
            },
        );
        // A jump from the street to Europe, as a tap on a position or the
        // search asks it: the street's names must not stay.
        let jump = LatLon::from_degrees(50.0, 10.0);
        self.gesture(
            "jump-street-to-z5",
            size,
            berlin,
            16 * MILLI,
            1,
            0.0,
            &move |_, _, ask| {
                Some(MapRequest {
                    at_lat_e6: Some(jump.lat_e7 / 10),
                    at_lon_e6: Some(jump.lon_e7 / 10),
                    at_zoom_milli: Some(5 * MILLI),
                    moving: false,
                    ..ask
                })
            },
        );
        self.rotation(size, germany);
        self.partial(size);
    }

    /// Regions still arriving over a complete one (audit of 1836, finding
    /// 3, order 1910), over Oltrarno, whose fixture archive holds z14 and
    /// z15: a region still arriving has its z14 round written and owes
    /// its z15 tiles, as a paused or arriving load leaves its file. The
    /// files are named so that the arriving one draws on top where the
    /// ranks tie. Three homes, each panned 8 px a frame east for 24
    /// frames at z15: a complete z14-15 region under an arriving z14-15
    /// one (the same max zoom), a complete z14 region under an arriving
    /// z14-15 one (a differing max zoom, the arriving one on top by its
    /// rank), and the control, the complete z14-15 region alone.
    fn partial(&mut self, size: Size) {
        let oltrarno = Centre {
            name: "oltrarno",
            lat: 43.7475,
            lon: 11.272,
        };
        let pan: &dyn Fn(usize, &MapShown, MapRequest) -> Option<MapRequest> =
            &|_, _, ask| Some(MapRequest { pan_x: 8, ..ask });
        for (name, complete, arriving) in [
            ("partial-same-z15-pan", 14..=15, true),
            ("partial-deeper-z15-pan", 14..=14, true),
            ("complete-z15-pan", 14..=15, false),
        ] {
            let home = self.home(&format!("gesture-{name}-{}", size.name));
            let maps = home.join("maps");
            oltrarno_region(&maps.join("oltrarno-a-complete.lmr"), complete, usize::MAX);
            if arriving {
                oltrarno_region(&maps.join("oltrarno-b-arriving.lmr"), 14..=15, 1);
            }
            self.gesture_in(home, name, size, oltrarno, 15 * MILLI, 24, 0.0, pan);
        }
    }
}

/// Cut the oltrarno fixture's box at `zooms` into `path`, `rounds` of its
/// rounds written: all for a complete region, fewer for one still
/// arriving or paused (1836).
fn oltrarno_region(path: &Path, zooms: core::ops::RangeInclusive<u8>, rounds: usize) {
    use leviculum_mapcut::load::{plan, Loading, Want};
    use leviculum_mapcut::pmtiles::Archive;
    let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../leviculum-mapcut/fixtures/oltrarno.pmtiles");
    let archive = Archive::open(&source).unwrap_or_else(|e| die(&format!("oltrarno: {e}")));
    let want = Want {
        bounds: leviculum_map::region::Bounds {
            west: 112_615_000,
            south: 437_405_000,
            east: 112_825_000,
            north: 437_545_000,
        },
        zooms,
        floor: 0,
        cap: 64 << 20,
        profile: leviculum_map::profile::CUT_2,
        locale: None,
        buildings: false,
        pois: false,
    };
    let planned = plan(&archive, &want).unwrap_or_else(|e| die(&format!("plan: {e}")));
    let out = std::fs::File::create(path).unwrap_or_else(|e| die(&format!("{e}")));
    let mut loading = Loading::begin(&archive, &want, planned, "render-walk", 1, out)
        .unwrap_or_else(|e| die(&format!("begin: {e}")));
    for _ in 0..rounds {
        match loading.step() {
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(e) => die(&format!("round: {e}")),
        }
    }
    if !loading.rounds_left() {
        if let Err(e) = loading.finish() {
            die(&format!("finish: {e}"));
        }
    }
}

/// `screen` as a PNG at most `max_h` pixels high (a whole-pixel step
/// down), the undrawn pixels magenta.
fn write_png(path: &Path, screen: &Screen, max_h: u32) {
    if screen.w == 0 || screen.h == 0 {
        return;
    }
    let step = screen.h.div_ceil(max_h).max(1);
    let (w, h) = (screen.w / step, screen.h / step);
    let mut rgb = Vec::with_capacity(w as usize * h as usize * 3);
    for y in 0..h {
        for x in 0..w {
            let i = ((y * step) as usize * screen.w as usize + (x * step) as usize) * 4;
            match screen.rgba.get(i..i + 4) {
                Some(px) if px == SENTINEL => rgb.extend_from_slice(&[255, 0, 255]),
                Some(px) => rgb.extend_from_slice(&px[..3]),
                None => rgb.extend_from_slice(&[255, 0, 255]),
            }
        }
    }
    let written = (|| -> Result<(), String> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
        let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), w, h);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(&rgb).map_err(|e| e.to_string())
    })();
    if let Err(e) = written {
        die(&format!("{}: {e}", path.display()));
    }
}

fn die(why: &str) -> ! {
    eprintln!("render_walk: {why}");
    std::process::exit(2);
}

/// Whether `--partial` was given: the partial-region gestures only.
fn args_partial() -> bool {
    std::env::args().any(|a| a == "--partial")
}

fn main() {
    let mut out = None;
    let mut variant = None;
    let mut quick = false;
    let mut selftest = false;
    let mut fault = None;
    let mut strip = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--out" => out = args.next().map(PathBuf::from),
            "--variant" => variant = args.next(),
            "--quick" => quick = true,
            "--strip" => strip = true,
            "--partial" => {}
            "--selftest" => selftest = true,
            "--inject" => {
                let word = args.next().unwrap_or_default();
                fault = Some(Fault::of(&word).unwrap_or_else(|| die(&format!("no fault {word}"))));
            }
            other => die(&format!("unknown argument {other}")),
        }
    }
    let (Some(out), Some(variant)) = (out, variant) else {
        die("usage: render_walk --out DIR --variant NAME [--quick | --selftest] [--inject FAULT]");
    };
    let homes = out.join("homes").join(&variant);
    if let Err(e) = std::fs::create_dir_all(&homes) {
        die(&format!("{}: {e}", homes.display()));
    }
    let rows = std::fs::File::create(out.join(format!("rows-{variant}.tsv")))
        .unwrap_or_else(|e| die(&format!("rows: {e}")));
    let mut walk = Walk {
        out: out.clone(),
        variant,
        rows,
        fault,
        homes,
        failed: 0,
    };
    let started = Instant::now();
    let [phone, _, _, window, _] = SIZES;
    let [germany, _, north, _, _, berlin, _, _, _, _] = CENTRES;
    if strip {
        // The 1799 item 0 proof strip: Germany and the Sahara on the
        // phone frame, every half zoom.
        let sahara = Centre {
            name: "sahara",
            lat: 25.0,
            lon: 5.0,
        };
        walk.strip(phone, germany);
        walk.strip(phone, sahara);
    } else if selftest {
        // The positive controls' small walk: one screen, the quick
        // ladder over Berlin's data, and every gesture.
        walk.ladder(phone, berlin, true);
        walk.gestures(phone);
    } else if args_partial() {
        // The partial-region gestures alone (order 1910): their frame
        // times before and after a change, at the phone's and the
        // window's frame.
        walk.partial(phone);
        walk.partial(window);
    } else if quick {
        for size in [phone, window] {
            for centre in [germany, north, berlin] {
                walk.ladder(size, centre, true);
            }
        }
        walk.gestures(phone);
    } else {
        for size in SIZES {
            for centre in CENTRES {
                walk.ladder(size, centre, false);
            }
            walk.gestures(size);
        }
    }
    let _ = std::fs::remove_dir_all(&walk.homes);
    println!(
        "render_walk: {} {} failed verdicts in {:.0} s",
        walk.variant,
        walk.failed,
        started.elapsed().as_secs_f64()
    );
}
