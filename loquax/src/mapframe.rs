//! The map on a pixel screen frame by frame (1134, 1135, 1144): what the
//! phone's map screen and the window share between the view a frontend
//! keeps and the RGBA it shows.
//!
//! A frontend keeps an [`ExactView`], the zoom between the steps a pinch
//! or a wheel leaves, held to one world and the regions' zooms by
//! [`hold`], and asks [`Frames::frame`] for it with the pins and whether
//! the view is moving ([`Ask`]). The frame is drawn with margins past the
//! screen, so a pan reveals drawn map while the next frame is drawn. The
//! map comes from [`TileCache`]: the tiles of the step nearest the zoom,
//! scaled to it, and while the view moves the step the last frame was
//! composed from as long as the zoom is within a step of it, with at most
//! the machine's frame budget of missing tiles drawn
//! ([`crate::budget::Budgets::frame_tiles`], rule 6), the rest shown from
//! cached steps and owed ([`Shot::missing`]: ask again).
//!
//! The names are placed at rest, over the frame after the pins, and kept
//! as sprites; a pan at the zoom at rest draws them where the view moved
//! them ([`moved`]), so they never leave the picture. A frame that zooms
//! places them anew, as a frame at rest at its zoom would (1225): the
//! ladder of its zoom, the anchors and the lines of its own geometry, the
//! text at its screen size, the rule's collisions; into a frame the
//! frontend scales ([`Ask::scaled_while_moving`]) each at the inverse of
//! that scale ([`Sprite::scaled`]), so it shows at the size a frame at
//! rest gives it. The names it looks up are kept for a while: those of a
//! wider view at its step, until the zoom leaves the step or the view
//! leaves them ([`PlaceCost::looked_up`]). A name that enters fades in
//! over [`FADE_MS`] and one that leaves fades out where the map moves it,
//! by the frontend's clock ([`Ask::now_ms`]); while one fades the frame
//! says so ([`Shot::fading`]: ask again), and a frame at rest asked again
//! keeps its placement. The pins are
//! placed in every frame, and drawn in unless the frontend sets them
//! itself ([`Ask::draw_pins`]).
//!
//! A frame at rest that owes no tile leaves the view to prefetch (1135):
//! [`Frames::prefetch`] then draws one batch of [`tiles::plan`]'s tiles a
//! call, one a worker, ordered by the pan's direction ([`Motion`], fed by
//! [`Frames::pan`] and [`Frames::zoom`]), up to the plan's budget. Any
//! frame drops the plan; the next frame at rest makes a new one.
//!
//! The cache drops its tiles when the maps directory's epoch or the style
//! changes (the theme, the screen's density), so a frontend needs no
//! invalidation of its own.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use leviculum_map::labels::{LabelKind, Rect, ViewLabel, SUBPIXEL};
use leviculum_map::ladder::{Ladder, Layers, Pass};
use leviculum_map::viewport::{ExactView, Viewport, MILLI};
use leviculum_mapfill::style::{MapTheme, Style};

use crate::mapnames::{self, Mask, Mip, PlacedName, Sprite, Typesetter, MIP_BELOW};
use crate::picture::{Maps, Painter};
use crate::screenmap::{self, Placed};
use crate::tiles::{self, Frame as TileFrame, Motion, Plan, Stats, TileCache};
use crate::ui::map::MapPin;
// The gesture maths every frontend shares, the terminal's too, which
// carries no `screenmap` (audit of 1818, condition 8).
pub use crate::mapgesture::{blends, drag, drag_about, ground_under, turns, zoom_about};

/// One frame asked of [`Frames::frame`].
#[derive(Clone, Copy)]
pub struct Ask<'a> {
    /// The screen's view, held ([`hold`]).
    pub view: ExactView,
    /// Pixels drawn past the screen on the left and right, and on the top
    /// and bottom.
    pub margin: (u32, u32),
    /// A finger or a pointer moves the view: the names are kept, the
    /// tiles drawn a few a frame.
    pub moving: bool,
    pub style: Style,
    /// Screen pixels a logical one.
    pub scale: f32,
    pub pins: &'a [MapPin],
    /// The tracks, drawn over the names and under the pins (1385).
    pub tracks: &'a [crate::ui::tracks::Track],
    /// The radar where the view has no region data (1386): the ground
    /// drawn blank with its rings, no names; the tracks and the pins as
    /// ever ([`crate::ui::radar`]).
    pub radar: Option<&'a crate::ui::radar::Radar>,
    pub selected: Option<[u8; 16]>,
    /// The zooms the regions allow, the floor the screen's width sets
    /// first: how far a prefetch goes out and in.
    pub zooms: (u8, u8),
    /// Draw the pins into the picture; a frontend that sets them itself
    /// over it asks without.
    pub draw_pins: bool,
    /// The width of a pin's label as the frontend sets it, when it sets
    /// them itself; the map's own typesetter's otherwise.
    pub measure: Option<fn(&str, f32) -> u32>,
    /// The frontend's clock in milliseconds, which the names fade in and
    /// out by ([`FADE_MS`], 1205); `None` for a still picture, a test or a
    /// measuring tool, where a name shows or goes at once.
    pub now_ms: Option<u64>,
    /// The frontend scales a frame on screen to the view it keeps, with a
    /// filter (the phone's Canvas, the window's image): a frame while a
    /// pinch or a wheel zooms (moving, at a zoom other than the last frame
    /// at rest's) is then drawn at its tile step one to one
    /// ([`Shot::shows`]), the tiles copied and not resampled, and the
    /// frontend scales it the rest of the way (1155). A pan at the zoom
    /// at rest stays drawn at it, its names as sharp as at rest.
    pub scaled_while_moving: bool,
    /// The time zone view at this instant, in seconds since the epoch
    /// (1684): the zones' borders over the composed frame and each zone's
    /// clock in place of the names; `None` for the map as ever.
    pub time_zones: Option<i64>,
}

/// A frame drawn.
pub struct Shot {
    /// RGBA rows, `view`'s size.
    pub rgba: Vec<u8>,
    /// The frame drawn: the screen's view, the margins around it, the
    /// same centre, on a whole pixel at a whole step.
    pub view: ExactView,
    /// The screen's view the frame shows, before its margins: the view
    /// asked, or while it zooms with [`Ask::scaled_while_moving`] the
    /// view at the tile step, the screen's size in the step's pixels,
    /// about the same centre. What a frontend places the frame by.
    pub shows: ExactView,
    /// The zoom step its tiles are.
    pub tile_zoom: u8,
    /// The step nearest the view's zoom: the data's zoom.
    pub rest_zoom: u8,
    /// Tiles it needed and did not draw, and one more while a frame at
    /// rest still adds passes (1422): ask again.
    pub missing: usize,
    /// Tiles drawn while a region in them was still arriving (1291): ask
    /// again as the region gains tiles.
    pub filling: usize,
    /// A name is fading in or out ([`FADE_MS`]): ask again.
    pub fading: bool,
    /// The credit of the regions drawn, the outline's when none.
    pub attribution: String,
    /// The maps directory's epoch it was drawn at.
    pub epoch: u64,
    /// The rung of the frame budget a moving frame runs at (1422,
    /// [`Ladder`]), for a frontend's own passes to follow.
    pub rung: u8,
    /// The passes this frame ran: all of them unless it moved at a lower
    /// rung, or it is a frame at rest that still adds passes, which then
    /// counts in [`missing`](Self::missing) as one owed.
    pub layers: Layers,
}

impl Shot {
    /// The frame `framed` with its pixels.
    pub fn of(rgba: Vec<u8>, framed: Framed) -> Self {
        Self {
            rgba,
            view: framed.view,
            shows: framed.shows,
            tile_zoom: framed.tile_zoom,
            rest_zoom: framed.rest_zoom,
            missing: framed.missing,
            filling: framed.filling,
            fading: framed.fading,
            attribution: framed.attribution,
            epoch: framed.epoch,
            rung: framed.rung,
            layers: framed.layers,
        }
    }

    /// Its pixels and the rest.
    pub fn split(self) -> (Vec<u8>, Framed) {
        let framed = Framed {
            view: self.view,
            shows: self.shows,
            tile_zoom: self.tile_zoom,
            rest_zoom: self.rest_zoom,
            missing: self.missing,
            filling: self.filling,
            fading: self.fading,
            attribution: self.attribution,
            epoch: self.epoch,
            rung: self.rung,
            layers: self.layers,
        };
        (self.rgba, framed)
    }
}

/// A frame drawn into a frontend's own pixels ([`Frames::frame_into`]):
/// a [`Shot`] without its buffer.
#[derive(Clone, Debug)]
pub struct Framed {
    pub view: ExactView,
    pub shows: ExactView,
    pub tile_zoom: u8,
    pub rest_zoom: u8,
    pub missing: usize,
    pub filling: usize,
    pub fading: bool,
    pub attribution: String,
    pub epoch: u64,
    pub rung: u8,
    pub layers: Layers,
}

/// Where [`Frames`] composes a frame: a buffer of its own, handed out
/// with the [`Shot`], or a frontend's.
enum Target<'a> {
    Own(&'a mut Vec<u8>),
    Into(&'a mut [u8]),
}

/// The size of the frame drawn for `ask`: the screen's view and the
/// margins on both sides. What a frontend sizes the pixels it hands
/// [`Frames::frame_into`] by.
pub fn frame_size(ask: &Ask<'_>) -> (u32, u32) {
    let (sw, sh) = ask.view.size();
    let (mx, my) = ask.margin;
    (
        sw.saturating_add(mx.saturating_mul(2)),
        sh.saturating_add(my.saturating_mul(2)),
    )
}

/// One prefetch call's work.
#[derive(Clone, Copy, Debug, Default)]
pub struct Prefetched {
    /// Tiles drawn.
    pub drawn: usize,
    /// More is to draw.
    pub more: bool,
    /// The frame at rest the plan was made for, on the call that made it:
    /// what a frontend asks the autoload past.
    pub planned: Option<TileFrame>,
}

/// The frames of one maps directory, kept from frame to frame: the tile
/// cache, the painter the names are looked up in, the typesetter, the
/// names the last frame at rest placed, the motion, the prefetch's plan.
pub struct Frames {
    /// The tile cache's bytes, the tiles a moving frame draws and those a
    /// view at rest prefetches (rule 6, [`crate::budget`]).
    budgets: crate::budget::Budgets,
    painter: Painter,
    type_: Typesetter,
    /// The map without names and pins, in tiles (1134).
    tiles: TileCache,
    /// The zoom step the last frame was composed from.
    last_zoom: Option<u8>,
    /// The names the last placement set, as sprites.
    names: Vec<Sprite>,
    /// The frame view the last draw's sprites were offset against
    /// ([`Frames::drawn_names`]): the screen itself unless the frontend
    /// scales the frame.
    last_drawn: Option<ExactView>,
    /// The frame the sprites are drawn in.
    names_view: Option<ExactView>,
    /// The same names as placed, at screen size.
    set: Vec<PlacedName>,
    /// The frame they were placed in: the screen's view and its margins.
    set_view: Option<ExactView>,
    /// The names a frame that zooms looked up last, kept for the next.
    found: Option<Found>,
    /// The screen's view and margins of the last frame.
    last_view: Option<ExactView>,
    /// The zoom of the last frame at rest, in thousandths: a frame that
    /// moves at another is a zooming one, drawn at its step when the
    /// frontend scales it ([`Ask::scaled_while_moving`]).
    rested: Option<u32>,
    /// The pan's velocity and the last zoom's way (1135).
    motion: Motion,
    /// The last frame, when it was at rest and owed no tile, with the
    /// zooms the regions allow.
    rest: Option<(TileFrame, (u8, u8))>,
    /// What the prefetch draws for that frame, made on its first call.
    plan: Option<Plan>,
    /// The pins the last frame placed, in its pixels.
    placed: Vec<Placed>,
    /// How each name of `names` fades.
    fades: Vec<Fade>,
    /// Names an earlier placement set and the last one did not, fading
    /// out.
    leaving: Vec<Leaving>,
    /// The frame at rest the names were placed for, kept while they fade.
    rest_key: Option<RestKey>,
    /// A name of the last frame was fading in or out.
    fading: bool,
    /// The names the last frame drew, by their index in `names`, each
    /// moved by whole pixels from where it was placed, and the leaving
    /// ones by their index in `leaving`.
    drawn_names: Vec<Carried>,
    drawn_leaving: Vec<Carried>,
    /// The clock of a frontend that keeps none ([`Frames::clock_ms`]).
    origin: Instant,
    /// What the last frame that zoomed spent placing its names.
    cost: PlaceCost,
    /// No names placed nor drawn: a measuring tool's ground.
    names_off: bool,
    /// The [`Mip`] of each name shown, by its mask, which it holds.
    mips: HashMap<usize, (Arc<Mask>, Arc<Mip>)>,
    /// The frame budget (1422): the rung moving frames run at, from the
    /// passes' measured times.
    ladder: Ladder,
    /// The passes the frames at rest since the last moving one ran, and
    /// those of them skipped for memory, at the view they ran at.
    rest_done: Layers,
    rest_skipped: Layers,
    rest_view: Option<ExactView>,
    /// The bytes the passes with buffers of their own may take, beside
    /// what the system has free: a measuring tool's low memory.
    heap_limit: Option<usize>,
    /// Each pass the last frame ran and its microseconds.
    trace: Vec<(Pass, u32)>,
}

/// What a frame that zooms spends placing its names (1225): a measuring
/// tool's row.
#[derive(Clone, Copy, Debug, Default)]
pub struct PlaceCost {
    /// The names looked up near the frame, and those it placed.
    pub labels: usize,
    pub names: usize,
    /// The names were looked up in the map for this frame, not kept from
    /// an earlier one.
    pub looked_up: bool,
    /// Looked up, or taken from those kept, in nanoseconds.
    pub labels_ns: u64,
    /// Placed by the rule, with their masks and halos, in nanoseconds.
    pub place_ns: u64,
    /// Their sprites sampled, in nanoseconds.
    pub sprites_ns: u64,
}

/// The names of a view at a step, wider than a frame, kept while a pinch
/// stays at the step (1225): looking them up reads the region file, and
/// a frame of the phone at z13 asks a thousand.
struct Found {
    epoch: u64,
    /// The view they were looked up in.
    wide: Viewport,
    labels: Vec<ViewLabel>,
    /// Each one's box in `wide`'s sub-pixels: its anchor, or its line's.
    reach: Vec<[i64; 4]>,
}

/// How much wider each way the view [`Found`] keeps is than the one a
/// frame looks its names up in. A pinch through a step grows that one
/// twofold, from 0.71 of the frame to 1.41, so this looks them up about
/// twice a step.
const FOUND_WIDER: f64 = 1.6;

/// How long a name takes to fade in or out, in milliseconds (1205).
pub const FADE_MS: u64 = 150;

/// How a name fades (1205): the alpha out of 255 it had at `since_ms`,
/// and whether it is fading in, towards 255, or out, towards nothing,
/// over [`FADE_MS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Fade {
    from: u8,
    since_ms: u64,
    shown: bool,
}

impl Fade {
    /// Shown, whole.
    const SHOWN: Fade = Fade {
        from: 255,
        since_ms: 0,
        shown: true,
    };

    /// Fading in from nothing at `at` milliseconds.
    fn new_from_nothing(at: u64) -> Self {
        Fade {
            from: 0,
            since_ms: at,
            shown: true,
        }
    }

    /// Its alpha at `now`; without a clock, where it is going.
    fn alpha(&self, now: Option<u64>) -> u8 {
        let Some(now) = now else {
            return if self.shown { 255 } else { 0 };
        };
        let step = (now.saturating_sub(self.since_ms) * 255 / FADE_MS).min(255) as u8;
        match self.shown {
            true => self.from.saturating_add(step),
            false => self.from.saturating_sub(step),
        }
    }

    /// Fade in, or out, from the alpha it has at `now`.
    fn turn(&mut self, shown: bool, now: Option<u64>) {
        if self.shown == shown {
            return;
        }
        let from = self.alpha(now);
        *self = Fade {
            from,
            since_ms: now.unwrap_or(0),
            shown,
        };
    }

    /// Whether it is where it was going at `now`.
    fn settled(&self, now: Option<u64>) -> bool {
        self.alpha(now) == if self.shown { 255 } else { 0 }
    }
}

/// A name the last placement no longer set, fading out where the map
/// moves it, at its screen size.
struct Leaving {
    name: PlacedName,
    /// The frame it was placed in.
    set_view: ExactView,
    sprite: Sprite,
    /// The frame its sprite is drawn in, and the zoom of the screen's
    /// view it was drawn for.
    view: ExactView,
    screen: u32,
    fade: Fade,
}

/// A frame at rest's names were placed for: the frame, the density, the
/// pins' boxes, the maps' epoch.
#[derive(PartialEq)]
struct RestKey {
    view: ExactView,
    scale: u32,
    taken: Vec<Rect>,
    epoch: u64,
    /// The minute the time zone view's clocks show, which places them
    /// anew as it turns (1684).
    clock: Option<i64>,
}

/// A carried name in a frame: which, moved by how many whole pixels,
/// whether the frame keeps it, and the alpha it is drawn at.
#[derive(Clone, Copy, Debug)]
struct Carried {
    i: usize,
    by: (i64, i64),
    keep: bool,
    alpha: u8,
}

/// `r` moved by `(dx, dy)` pixels.
fn shifted(r: &Rect, (dx, dy): (i64, i64)) -> Rect {
    let by = |v: i64| i32::try_from(v).unwrap_or(0);
    Rect {
        x0: r.x0 + by(dx),
        y0: r.y0 + by(dy),
        x1: r.x1 + by(dx),
        y1: r.y1 + by(dy),
    }
}

/// A name a frame drew ([`Frames::drawn_names`]): where, in the frame's
/// pixels, and what it is.
#[derive(Clone, Debug, PartialEq)]
pub struct DrawnName {
    pub text: String,
    pub kind: LabelKind,
    pub min_zoom: u8,
    /// Its middle in the screen's view with its margins, where a frame at
    /// rest there places names, and its angle.
    pub at: (f64, f64),
    pub angle: f64,
    /// The boxes it was placed by, moved with it, in the frame's pixels.
    pub boxes: Vec<Rect>,
    /// The alpha it was drawn at, out of 255.
    pub alpha: u8,
    /// The frame kept it: shown, or fading in; else fading out.
    pub shown: bool,
}

impl Frames {
    /// The frames over `maps`, within the budgets of the machine this
    /// runs on ([`crate::budget::here`], rule 6).
    pub fn new(maps: Maps) -> Self {
        Self::with_budgets(maps, crate::budget::here())
    }

    /// The frames over `maps` within `budgets`: a measuring tool's or a
    /// test's machine, the same on every host.
    pub fn with_budgets(maps: Maps, budgets: crate::budget::Budgets) -> Self {
        let mut painter = Painter::new(maps.clone());
        // The frames draw whole views: their world views blend into
        // the globe (1710, 1809), in the picture (the cache
        // draws a blended frame whole) and in the names the painter
        // anchors; the cache's own tile painters stay Mercator-linear.
        painter.set_world_blend(true);
        let mut tiles = TileCache::new(maps, budgets.tile_cache_bytes);
        tiles.set_world_blend(true);
        Self {
            budgets,
            painter,
            type_: Typesetter::new(),
            tiles,
            last_zoom: None,
            names: Vec::new(),
            last_drawn: None,
            names_view: None,
            set: Vec::new(),
            set_view: None,
            found: None,
            last_view: None,
            rested: None,
            motion: Motion::default(),
            rest: None,
            plan: None,
            placed: Vec::new(),
            fades: Vec::new(),
            leaving: Vec::new(),
            rest_key: None,
            fading: false,
            drawn_names: Vec::new(),
            drawn_leaving: Vec::new(),
            origin: Instant::now(),
            cost: PlaceCost::default(),
            names_off: false,
            mips: HashMap::new(),
            ladder: Ladder::new(),
            rest_done: Layers::NONE,
            rest_skipped: Layers::NONE,
            rest_view: None,
            heap_limit: None,
            trace: Vec::new(),
        }
    }

    /// The painter the names are looked up in: the regions a fit counts.
    pub fn painter(&self) -> &Painter {
        &self.painter
    }

    /// Read the regions again when the directory changed; whether it did.
    pub fn refresh(&mut self) -> bool {
        self.painter.refresh()
    }

    /// The view was panned by `(dx, dy)` screen pixels at `now_ms`.
    pub fn pan(&mut self, dx: f64, dy: f64, now_ms: u64) {
        self.motion.pan(dx, dy, now_ms);
    }

    /// The view was zoomed by `by_milli` thousandths of a step.
    pub fn zoom(&mut self, by_milli: i64) {
        self.motion.zoom(by_milli);
    }

    /// A frame was asked at `now_ms`, before it is drawn: the first since
    /// the last pan freezes the heading the prefetch plans by (1189).
    pub fn asked(&mut self, now_ms: u64) {
        self.motion.asked(now_ms);
    }

    /// The way the view last moved, screen pixels a second, while it
    /// still moves: what the autoload orders the cells next to the screen
    /// by (1292).
    pub fn heading(&self, now_ms: u64) -> Option<(f64, f64)> {
        self.motion.heading(now_ms)
    }

    /// The motion a frontend kept itself, where a pan cannot wait for
    /// the frame being drawn (the window's worker holds the frames).
    pub fn set_motion(&mut self, motion: Motion) {
        self.motion = motion;
    }

    /// Whether the view's data is still on its way, which the frontend
    /// knows from its loads: a held picture then stays on the bare ground
    /// (order 1995, [`TileCache::set_awaiting`]).
    pub fn set_awaiting(&mut self, on: bool) {
        self.tiles.set_awaiting(on);
    }

    /// One frame for `ask`.
    pub fn frame(&mut self, ask: &Ask<'_>) -> Shot {
        let mut rgba = Vec::new();
        let framed = self.draw(ask, Target::Own(&mut rgba));
        Shot::of(rgba, framed)
    }

    /// One frame for `ask` composed into `rgba`, pixels a frontend owns
    /// and shows (the phone's Bitmap, 1155), [`frame_size`] RGBA rows; it
    /// may hold anything, an earlier frame or garbage. The same bytes as
    /// [`frame`](Self::frame)'s, without a buffer of the frame's own or a
    /// copy out of it. None, and nothing drawn, when `rgba` has another
    /// size.
    pub fn frame_into(&mut self, ask: &Ask<'_>, rgba: &mut [u8]) -> Option<Framed> {
        let (w, h) = frame_size(ask);
        if rgba.len() != w as usize * h as usize * 4 {
            return None;
        }
        Some(self.draw(ask, Target::Into(rgba)))
    }

    /// One frame for `ask` into `target`.
    fn draw(&mut self, ask: &Ask<'_>, target: Target<'_>) -> Framed {
        let started = Instant::now();
        self.rest = None;
        self.plan = None;
        self.painter.refresh();
        self.trace.clear();
        let layers = self.layers(ask);
        let view = ask.view;
        // The frame and its margins blend at the screen's `t` (1796).
        self.tiles.set_screen(Some(view.size()));
        let rest_zoom = view.tile_zoom();
        // At a whole step the frame's centre sits on a whole pixel of it:
        // the tiles are that step's pixels shown one to one, so the pins
        // and the names land on the map as a view drawn whole puts them.
        // Not held to one world itself, so a margin past the world's edge
        // stays empty rather than moving the view.
        let (sw, sh) = view.size();
        // While the view moves the frame keeps the step it was composed
        // from as long as the zoom is within a step of it, the tiles
        // scaled, and draws a few missing tiles a frame.
        let kept = self
            .last_zoom
            .filter(|&z| ask.moving && (view.zoom() - f64::from(z)).abs() <= 1.0);
        let mut tile_zoom = kept.unwrap_or(rest_zoom);
        // A frontend that scales the frame itself gets it at the step,
        // the tiles copied whole: a pinch's frame then costs a pan's, not
        // a resample of the whole frame (the render study of 2026-10-30).
        // Never a step above the view's zoom, so the frontend scales the
        // frame up, by two at most, and it covers at least the screen and
        // the margins asked.
        let zooming = ask.moving && self.rested != Some(view.zoom_milli());
        // A world view the blend holds (1710) is drawn whole at the
        // exact zoom every frame: pinning it to a step and scaling would
        // jump `t` at each step change, the hard break the blend is
        // there to avoid.
        let curved = self.tiles.world_blend(&view).is_some();
        let shows = match zooming && ask.scaled_while_moving && !curved {
            true => {
                let below = u8::try_from(view.zoom_milli() / MILLI).unwrap_or(u8::MAX);
                tile_zoom = tile_zoom.min(below);
                ExactView::new(view.centre, u32::from(tile_zoom) * MILLI, sw, sh)
            }
            false => view,
        };
        let mut drawn = shows.on_whole_pixel();
        let (fw, fh) = frame_size(ask);
        drawn.resize(fw, fh);
        // The blend the frame is composed and placed by, when it holds.
        let wblend = self.tiles.world_blend(&drawn);
        // Scaled up by the frontend, the step's frame shows only its middle,
        // the screen and the margins over the scale (1163): the tiles
        // outside it held are copied, the others not drawn nor owed.
        let shown = (shows.zoom_milli() != view.zoom_milli()).then(|| {
            let s = view.scale_at(tile_zoom).max(1.0);
            let span = |n: u32| {
                let half = f64::from(n) / 2.0;
                let reach = (half / s).ceil() + 1.0;
                let from = (half - reach).floor().max(0.0) as u32;
                let to = ((half + reach).ceil() as u32).min(n);
                (from, to)
            };
            let ((x0, x1), (y0, y1)) = (span(fw), span(fh));
            [x0, y0, x1, y1]
        });
        let asked = TileFrame {
            view: drawn,
            zoom: tile_zoom,
            style: ask.style,
            scale: ask.scale,
            render_limit: ask.moving.then_some(self.budgets.frame_tiles),
            fallback: self.last_zoom,
            moving: ask.moving,
            asked: shown,
            // At rest a tile is drawn smoothed at once; while moving only
            // at a rung that smooths, the others drafts (1422).
            smooth: !ask.moving || layers.has(Pass::Smooth),
            resmooth: layers.has(Pass::Smooth),
        };
        // The frontend's pixels are the frame's size (`frame_into`).
        let (rgba, (attribution, missing)) = match target {
            Target::Own(own) => {
                let composed = self.tiles.compose(&asked);
                *own = composed.rgba;
                (own.as_mut_slice(), (composed.attribution, composed.missing))
            }
            Target::Into(into) => {
                let composed = self.tiles.compose_into(&asked, into, false);
                (into, composed.unwrap_or_default())
            }
        };
        self.last_zoom = Some(tile_zoom);
        let refining = ask.now_ms.is_some() && !ask.moving && self.rest_done != Layers::ALL;
        if !ask.moving && missing == 0 && !refining {
            self.rest = Some((asked, ask.zooms));
        }
        let mut at = self.passed(Pass::Ground, started);
        let (w, h) = drawn.size();
        let (scale, theme) = (ask.scale, ask.style.theme);
        let type_ = &mut self.type_;
        let placed = match ask.measure {
            Some(measure) => screenmap::place_exact(
                ask.pins,
                &drawn,
                wblend.as_ref(),
                ask.selected,
                scale,
                measure,
            ),
            None => screenmap::place_exact(
                ask.pins,
                &drawn,
                wblend.as_ref(),
                ask.selected,
                scale,
                |t, s| type_.width(t, s),
            ),
        };
        let now = ask.now_ms;
        // No region here: the radar's blank ground and rings instead of
        // the outline and its names (1386).
        if let Some(radar) = ask.radar.filter(|_| layers.has(Pass::Radar)) {
            let per_px = crate::ui::radar::metres_per_unit(radar.centre) * drawn.unit();
            screenmap::draw_radar(
                rgba,
                w,
                h,
                radar,
                |p| drawn.to_screen(p),
                per_px,
                scale,
                theme,
                &mut self.type_,
            );
            at = self.passed(Pass::Radar, at);
        }
        let names_off = self.names_off_for(ask);
        // The time zone view (1684): its borders over the composed ground,
        // under the names, which are then the zones' clocks.
        self.painter.set_time_zones(ask.time_zones);
        if ask.time_zones.is_some() && ask.radar.is_none() {
            screenmap::draw_time_zones(rgba, w, h, &drawn, wblend.as_ref(), scale, theme);
        }
        // The screen's view and its margins: where a frame at rest at this
        // zoom places its names, and the frame drawn unless the frontend
        // scales it.
        let mut exact = view.on_whole_pixel();
        exact.resize(fw, fh);
        // Placed anew only where the rung or the view at rest has them;
        // otherwise the names ride along as the sprites they were. A
        // gesture that holds the last frame's view places them whatever
        // its rung (the audit of 2111): at the lowest rung a pinch that
        // stopped at a new zoom kept the old zoom's names, and its first
        // frame at rest drew those where a host at the full rung drew the
        // pinch's own. It costs one frame: placed at this zoom, they ride.
        let place = layers.has(Pass::Labels) || (ask.moving && self.last_view == Some(exact));
        if !names_off && !ask.moving && place {
            // At rest the names are placed anew over the frame, at the
            // exact scale, after the pins, and kept in world terms; asked
            // again while they fade, the same frame keeps them.
            let taken = screenmap::taken(&placed, scale);
            let key = RestKey {
                view: drawn,
                scale: scale.to_bits(),
                taken,
                epoch: self.painter.epoch(),
                clock: ask.time_zones.map(|t| t.div_euclid(60)),
            };
            if !(self.fading && self.rest_key.as_ref() == Some(&key)) {
                let base = drawn.at_zoom(rest_zoom);
                // Anchored with the frame's own `t` (the screen's,
                // `blend_of`), not the painter's frame-size `t` (the
                // audit of 1982): the carried names invert through the
                // frame's blend, so a label placed under another warp
                // than its picture stepped sideways when the mouse let
                // go — 9 px at z10 on the 1440p pane after a 300 px
                // drag, a finger's width deeper in the window.
                let t = wblend.as_ref().map_or(1.0, |b| b.t());
                let labels = self.painter.labels_blended(&base, Some(t), true);
                let (bw, bh) = base.size();
                let s = drawn.scale_at(rest_zoom);
                let sub = SUBPIXEL as f64;
                let px = |v: (i64, i64)| {
                    (
                        (v.0 as f64 / sub - f64::from(bw) / 2.0) * s + f64::from(w) / 2.0,
                        (v.1 as f64 / sub - f64::from(bh) / 2.0) * s + f64::from(h) / 2.0,
                    )
                };
                let pane = pane_in((w, h), view.size());
                let names = mapnames::place_in_pane(
                    w,
                    h,
                    pane,
                    &labels,
                    px,
                    &key.taken,
                    scale,
                    &mut self.type_,
                );
                let sprites = self.sprites_of(&names);
                self.carry_over(names, sprites, (drawn, drawn), now);
                self.rest_key = Some(key);
            }
            self.rested = Some(view.zoom_milli());
        } else if !names_off && ask.moving && place {
            // A frame that moves at another zoom than its names were
            // placed at, or into a frame of another step, places them
            // anew (1225); a pan at their zoom moves them.
            let set_at = self.set_view.map(|v| v.zoom_milli());
            let drawn_at = self.names_view.map(|v| v.zoom_milli());
            if set_at != Some(exact.zoom_milli()) || drawn_at != Some(drawn.zoom_milli()) {
                self.place_zooming(ask, (&exact, &drawn), rest_zoom, now);
                self.rest_key = None;
            }
        } else if !names_off && !ask.moving {
            // A frame at rest whose names pass waits (the budget held it
            // back, 1422): names placed at another zoom are another
            // view's, a jump's street names over Europe (2050). They
            // leave as on a host that placed anew, through `leaving`, and
            // the frame draws the same names on any host; a pan at their
            // zoom keeps riding them.
            let set_at = self.set_view.map(|v| v.zoom_milli());
            let drawn_at = self.names_view.map(|v| v.zoom_milli());
            if set_at != Some(exact.zoom_milli()) {
                if let Some(views) = self.set_view.zip(self.names_view) {
                    self.carry_over(Vec::new(), Vec::new(), views, now);
                    self.rest_key = None;
                }
            } else if drawn_at != Some(drawn.zoom_milli()) {
                // A pinch's names (audit of 2050): placed for this zoom,
                // drawn into the step's frame the frontend scaled. They
                // stay, as a host that places anew keeps them, drawn
                // again at this zoom: a ride moves a sprite, it does not
                // scale it.
                if let Some(set_view) = self.set_view {
                    self.names = self.sprites_of(&self.set);
                    self.names_view = Some(set_view);
                    self.rest_key = None;
                }
            }
        }
        self.last_view = Some(exact);
        self.last_drawn = Some(drawn);
        self.drawn_names.clear();
        self.drawn_leaving.clear();
        if ask.radar.is_some() {
            self.leaving.clear();
        }
        // On a curved frame a flat ride-along slides a name off the
        // sphere (1799, Lew 13:5x): each carried name's ground, found
        // through the blend it was placed under, is projected through
        // the frame's own blend every frame; a ground behind the limb
        // or off the world drops its name for the frame. The flat
        // translation stays only where both frames are Mercator, where
        // it is exact.
        let from_blend = self
            .names_view
            .and_then(|from| self.tiles.world_blend(&from));
        let curved = wblend.is_some() || from_blend.is_some();
        if let Some(from) = self.names_view.filter(|_| ask.radar.is_none()) {
            for (i, name) in self.names.iter().enumerate() {
                let alpha = self.fades[i].alpha(now);
                if alpha == 0 {
                    continue;
                }
                let (x, y) = match curved {
                    false => moved(&from, &drawn, name.centre),
                    true => {
                        let ground = match &from_blend {
                            Some(b) => b.to_world(name.centre.0, name.centre.1),
                            None => Some(from.to_world(name.centre.0, name.centre.1)),
                        };
                        let Some(ground) = ground else {
                            continue;
                        };
                        match &wblend {
                            Some(b) if !b.facing(ground) => continue,
                            Some(b) => b.to_screen(ground),
                            None => drawn.to_screen(ground),
                        }
                    }
                };
                // On the pure sphere a carried name whose box the turn
                // pushes over the limb goes for the frame (1799): its
                // anchor still faces, but part of the name would stand
                // in space.
                if let Some(b) = wblend.as_ref().filter(|b| b.t() <= 0.0) {
                    let (bw, bh) = b.size();
                    let (cx, cy) = (f64::from(bw) / 2.0, f64::from(bh) / 2.0);
                    let r = b.radius() - 1.0;
                    let (dx, dy) = (x - name.centre.0, y - name.centre.1);
                    let out = name.boxes.iter().any(|bx| {
                        [bx.x0, bx.x1].iter().any(|&px| {
                            [bx.y0, bx.y1].iter().any(|&py| {
                                (f64::from(px) + dx - cx).hypot(f64::from(py) + dy - cy) > r
                            })
                        })
                    });
                    if out {
                        continue;
                    }
                }
                let by = ((x - name.centre.0).round(), (y - name.centre.1).round());
                self.drawn_names.push(Carried {
                    i,
                    by: (by.0 as i64, by.1 as i64),
                    keep: true,
                    alpha,
                });
            }
        }
        // The names the last placement no longer set, fading out where
        // the map moves them, under the others: a pan moves each sprite by
        // whole pixels, a zoom samples it again at its screen size. On a
        // curved frame they are not drawn (1799): their flat ride would
        // slide them off the sphere, so a name a turn stops placing just
        // goes.
        self.leaving.retain(|l| l.fade.alpha(now) > 0);
        if curved {
            self.leaving.clear();
        }
        let k = drawn.scale_at(0) / exact.scale_at(0);
        for (j, l) in self.leaving.iter_mut().enumerate() {
            let by =
                match l.view.zoom_milli() == drawn.zoom_milli() && l.screen == exact.zoom_milli() {
                    true => {
                        let (x, y) = moved(&l.view, &drawn, l.sprite.centre);
                        let by = (
                            (x - l.sprite.centre.0).round(),
                            (y - l.sprite.centre.1).round(),
                        );
                        (by.0 as i64, by.1 as i64)
                    }
                    false => {
                        let at = moved(&l.set_view, &exact, l.name.centre);
                        l.sprite = Sprite::scaled(&l.name, moved(&exact, &drawn, at), k, None);
                        l.view = drawn;
                        l.screen = exact.zoom_milli();
                        (0, 0)
                    }
                };
            let alpha = l.fade.alpha(now);
            l.sprite.draw_faded(rgba, w, h, theme, by, alpha);
            self.drawn_leaving.push(Carried {
                i: j,
                by,
                keep: false,
                alpha,
            });
        }
        for c in &self.drawn_names {
            self.names[c.i].draw_faded(rgba, w, h, theme, c.by, c.alpha);
        }
        // A name fading in from nothing is not drawn yet, but fades.
        self.fading = !self.leaving.is_empty() || self.fades.iter().any(|fade| !fade.settled(now));
        // Names that only rode along are no measure of placing them.
        at = match !names_off && place {
            true => self.passed(Pass::Labels, at),
            false => Instant::now(),
        };
        if layers.has(Pass::Tracks) && !ask.tracks.is_empty() {
            screenmap::draw_tracks(
                rgba,
                w,
                h,
                ask.tracks,
                |p| match &wblend {
                    Some(b) => b.to_screen(p),
                    None => drawn.to_screen(p),
                },
                scale,
                theme,
                &mut self.type_,
            );
            at = self.passed(Pass::Tracks, at);
        }
        if ask.draw_pins && layers.has(Pass::Pins) {
            screenmap::draw_pins(
                rgba,
                w,
                h,
                &placed,
                ask.tracks,
                scale,
                theme,
                &mut self.type_,
            );
            self.passed(Pass::Pins, at);
        }
        self.placed = placed;
        if ask.now_ms.is_some() && ask.moving {
            self.ladder.motion_frame(micros(started));
        }
        Framed {
            view: drawn,
            shows,
            tile_zoom,
            rest_zoom,
            missing: missing + usize::from(refining),
            filling: self.tiles.filling(),
            fading: self.fading,
            attribution,
            epoch: self.painter.epoch(),
            rung: self.ladder.rung(),
            layers,
        }
    }

    /// The passes `ask` runs (1422): every one for a frame without a
    /// clock (a still picture, a test, a measuring tool); a moving frame
    /// those of the ladder's rung; a frame at rest those it has run since
    /// the view came to rest and the next that fit one budget (all of
    /// them under a held rung), less those skipped for memory. A gesture starts at the first
    /// moving frame and ends at the first frame at rest.
    fn layers(&mut self, ask: &Ask<'_>) -> Layers {
        if ask.now_ms.is_none() {
            return Layers::ALL;
        }
        if ask.moving {
            self.ladder.gesture_start();
            self.rest_done = Layers::NONE;
            self.rest_skipped = Layers::NONE;
            self.rest_view = None;
            return self.ladder.motion_layers();
        }
        self.ladder.gesture_end();
        if self.rest_view != Some(ask.view) {
            self.rest_done = Layers::NONE;
            self.rest_skipped = Layers::NONE;
            self.rest_view = Some(ask.view);
        }
        let (fw, fh) = frame_size(ask);
        let names = match self.sprite_bytes() {
            0 => fw as usize * fh as usize,
            n => n,
        };
        let free = self.free_bytes();
        let bytes = |p| match p {
            Pass::Labels => names,
            _ => 0,
        };
        // Names on screen placed at another zoom than this frame's are
        // placed anew on it whatever the budget (LV-1011): a pinch at the
        // lowest rung placed none while it moved, and a first frame at
        // rest that ran the ground only drew the old zoom's names at the
        // old size where a quick host drew the new zoom's. The set and
        // sizes of the names must not depend on the host; how far each
        // has faded in may.
        let stale = !self.names_off_for(ask)
            && self
                .set_view
                .is_some_and(|v| v.zoom_milli() != ask.view.zoom_milli());
        let through = stale.then_some(Pass::Labels);
        // A held rung is a measuring tool's or a test's: its frame at
        // rest is the full one at once.
        let (run, skipped) = match self.ladder.held() {
            Some(_) => self.ladder.rest_all(free, bytes),
            None => self.ladder.rest_plan(self.rest_done, free, bytes, through),
        };
        self.rest_done = run;
        self.rest_skipped = self.rest_skipped.union(skipped);
        run.without(self.rest_skipped)
    }

    /// `pass` ran from `from` to now: timed, traced and told the ladder.
    /// Now, for the next pass.
    fn passed(&mut self, pass: Pass, from: Instant) -> Instant {
        let now = Instant::now();
        let us = u32::try_from(now.duration_since(from).as_micros()).unwrap_or(u32::MAX);
        self.ladder.observe(pass, us);
        self.trace.push((pass, us));
        now
    }

    /// The bytes free for a pass's own buffer: what the system says is
    /// available, within the limit a measuring tool set less the tiles
    /// held.
    pub fn free_bytes(&self) -> usize {
        let system = available_bytes().unwrap_or(usize::MAX);
        match self.heap_limit {
            Some(limit) => system.min(limit.saturating_sub(self.tiles.bytes())),
            None => system,
        }
    }

    /// The frame budget's planner.
    pub fn ladder(&self) -> &Ladder {
        &self.ladder
    }

    /// Hold moving frames at `rung`, and run every pass in each frame at
    /// rest, or with `None` let the times pick both again.
    pub fn hold_rung(&mut self, rung: Option<u8>) {
        self.ladder.hold(rung);
    }

    /// The passes the last frame ran, each with its microseconds.
    pub fn trace(&self) -> &[(Pass, u32)] {
        &self.trace
    }

    /// The passes the view at rest skipped for memory.
    pub fn rest_skipped(&self) -> Layers {
        self.rest_skipped
    }

    /// Limit the bytes the passes with buffers of their own may take,
    /// the tiles held counted against it: a measuring tool's low memory.
    pub fn set_heap_limit(&mut self, bytes: Option<usize>) {
        self.heap_limit = bytes;
    }

    /// The sprites of `names`, placed in the frame they are drawn in.
    fn sprites_of(&self, names: &[PlacedName]) -> Vec<Sprite> {
        #[cfg(test)]
        if self.type_.unkept {
            return names.iter().map(Sprite::of_whole_reach).collect();
        }
        Sprite::of_all(names, self.tiles.workers())
    }

    /// Place the names of a frame that moves at another zoom anew, as a
    /// frame at rest at its zoom places them (1225): in `exact`, the
    /// screen's view with its margins, after the pins, from the names
    /// [`Found`] keeps near it at `step`; drawn into `drawn`, the frame
    /// composed, each at the scale between the two.
    fn place_zooming(
        &mut self,
        ask: &Ask<'_>,
        (exact, drawn): (&ExactView, &ExactView),
        step: u8,
        now: Option<u64>,
    ) {
        let started = Instant::now();
        let (fw, fh) = exact.size();
        let scale = ask.scale;
        let blend = self.tiles.world_blend(exact);
        let taken = match ask.pins.is_empty() {
            true => Vec::new(),
            false => {
                let type_ = &mut self.type_;
                let pins = match ask.measure {
                    Some(measure) => screenmap::place_exact(
                        ask.pins,
                        exact,
                        blend.as_ref(),
                        ask.selected,
                        scale,
                        measure,
                    ),
                    None => screenmap::place_exact(
                        ask.pins,
                        exact,
                        blend.as_ref(),
                        ask.selected,
                        scale,
                        |t, s| type_.width(t, s),
                    ),
                };
                screenmap::taken(&pins, scale)
            }
        };
        let base = exact.at_zoom(step);
        let looked_up = self.find(&base);
        let Some(found) = self.found.as_ref() else {
            return;
        };
        // The frame's middle and the view a frame at rest looks its names
        // up in, in the kept view's sub-pixels: the same offsets from the
        // middle as a frame at rest's own lookup gives.
        let c = found.wide.to_screen_sub(exact.centre);
        let (bw, bh) = base.size();
        let half = (i64::from(bw) * SUBPIXEL / 2, i64::from(bh) * SUBPIXEL / 2);
        let area = [c.0 - half.0, c.1 - half.1, c.0 + half.0, c.1 + half.1];
        let near: Vec<&ViewLabel> = found
            .labels
            .iter()
            .zip(&found.reach)
            .filter(|(_, r)| {
                r[0] <= area[2] && r[2] >= area[0] && r[1] <= area[3] && r[3] >= area[1]
            })
            .map(|(l, _)| l)
            .collect();
        let s = exact.scale_at(step);
        let sub = SUBPIXEL as f64;
        let (mx, my) = (f64::from(fw) / 2.0, f64::from(fh) / 2.0);
        let px = |v: (i64, i64)| {
            (
                (v.0 - c.0) as f64 / sub * s + mx,
                (v.1 - c.1) as f64 / sub * s + my,
            )
        };
        let labels = near.len();
        let labels_ns = nanos(started);
        let started = Instant::now();
        let pane = pane_in((fw, fh), ask.view.size());
        let names = mapnames::place_in_pane(fw, fh, pane, near, px, &taken, scale, &mut self.type_);
        let place_ns = nanos(started);
        let started = Instant::now();
        let sprites = match exact == drawn {
            true => self.sprites_of(&names),
            false => {
                let k = drawn.scale_at(0) / exact.scale_at(0);
                let mips = self.mips_of(&names, k);
                let made: Vec<(&PlacedName, Option<&Mip>)> = names
                    .iter()
                    .zip(mips.iter().map(Option::as_deref))
                    .collect();
                Sprite::all_of(&made, self.tiles.workers(), |&(n, mip)| {
                    Sprite::scaled(n, moved(exact, drawn, n.centre), k, mip)
                })
            }
        };
        self.cost = PlaceCost {
            labels,
            names: names.len(),
            looked_up,
            labels_ns,
            place_ns,
            sprites_ns: nanos(started),
        };
        self.carry_over(names, sprites, (*exact, *drawn), now);
    }

    /// The [`Mip`] of each of `names` when they are drawn at `k` below
    /// [`MIP_BELOW`]: those kept by their mask, the others made; the
    /// names before them no more kept.
    fn mips_of(&mut self, names: &[PlacedName], k: f64) -> Vec<Option<Arc<Mip>>> {
        if k >= MIP_BELOW {
            return vec![None; names.len()];
        }
        let mut was = std::mem::take(&mut self.mips);
        names
            .iter()
            .map(|n| {
                let key = Arc::as_ptr(&n.mask) as usize;
                let kept = match was.remove(&key).or_else(|| self.mips.remove(&key)) {
                    Some(kept) => kept,
                    None => (n.mask.clone(), Arc::new(Mip::of(n))),
                };
                let mip = kept.1.clone();
                self.mips.insert(key, kept);
                Some(mip)
            })
            .collect()
    }

    /// Keep the names of a view wider than `base` at its step ([`Found`]):
    /// looked up anew when none are kept at that step, the maps changed,
    /// or `base` reaches past them. Whether they were.
    fn find(&mut self, base: &Viewport) -> bool {
        let epoch = self.painter.epoch();
        let (bw, bh) = base.size();
        let (bw, bh) = (i64::from(bw) * SUBPIXEL, i64::from(bh) * SUBPIXEL);
        let fits = self.found.as_ref().is_some_and(|f| {
            let (ww, wh) = f.wide.size();
            let (ww, wh) = (i64::from(ww) * SUBPIXEL, i64::from(wh) * SUBPIXEL);
            let c = f.wide.to_screen_sub(base.centre);
            f.epoch == epoch
                && f.wide.zoom() == base.zoom()
                && c.0 - bw / 2 >= 0
                && c.1 - bh / 2 >= 0
                && c.0 + bw / 2 <= ww
                && c.1 + bh / 2 <= wh
        });
        if fits {
            return false;
        }
        let side = |n: u32| (f64::from(n) * FOUND_WIDER).ceil() as u32;
        let mut wide = *base;
        let (w, h) = base.size();
        wide.resize(side(w), side(h));
        let labels = self.painter.labels(&wide, true);
        let reach = labels.iter().map(reach_of).collect();
        self.found = Some(Found {
            epoch,
            wide,
            labels,
            reach,
        });
        true
    }

    /// Take `set`, the names a placement set in the frame `set_view`, and
    /// their `sprites` in the frame `view`, from the names before them
    /// (1205): one shown before (by its text and kind), or fading out, keeps
    /// its alpha and fades in from there, a new one fades in from nothing,
    /// and one shown before and placed no more fades out where the map
    /// moves it. Without a clock, or with no names before, they show at
    /// once.
    fn carry_over(
        &mut self,
        set: Vec<PlacedName>,
        sprites: Vec<Sprite>,
        (set_view, view): (ExactView, ExactView),
        now: Option<u64>,
    ) {
        let was = self.set_view.zip(self.names_view);
        self.set_view = Some(set_view);
        self.names_view = Some(view);
        let (Some(at), Some((was_set, was_view))) = (now, was) else {
            self.fades = vec![Fade::SHOWN; sprites.len()];
            self.names = sprites;
            self.set = set;
            self.leaving.clear();
            return;
        };
        /// Where a name shown before is: shown, or fading out.
        enum Before {
            Shown(usize),
            Leaving(usize),
        }
        let mut taken = vec![false; self.names.len()];
        let mut back = vec![false; self.leaving.len()];
        let fades: Vec<Fade> = {
            let mut before: HashMap<(&str, LabelKind), Vec<Before>> = HashMap::new();
            for (k, l) in self.leaving.iter().enumerate().rev() {
                if l.fade.alpha(now) > 0 {
                    let key = (l.name.text.as_str(), l.name.kind);
                    before.entry(key).or_default().push(Before::Leaving(k));
                }
            }
            // Pushed last, a name shown is taken before one leaving.
            for (j, name) in self.names.iter().enumerate().rev() {
                if self.fades[j].alpha(now) > 0 {
                    let key = (name.text.as_str(), name.kind);
                    before.entry(key).or_default().push(Before::Shown(j));
                }
            }
            sprites
                .iter()
                .map(|s| {
                    match before
                        .get_mut(&(s.text.as_str(), s.kind))
                        .and_then(Vec::pop)
                    {
                        Some(Before::Shown(j)) => {
                            taken[j] = true;
                            self.fades[j]
                        }
                        Some(Before::Leaving(k)) => {
                            back[k] = true;
                            let mut fade = self.leaving[k].fade;
                            fade.turn(true, now);
                            fade
                        }
                        None => Fade::new_from_nothing(at),
                    }
                })
                .collect()
        };
        let mut k = 0;
        self.leaving.retain(|_| {
            k += 1;
            !back[k - 1]
        });
        let old = std::mem::replace(&mut self.names, sprites);
        let old_set = std::mem::replace(&mut self.set, set);
        let gone = old.into_iter().zip(old_set).zip(self.fades.drain(..));
        for (((sprite, name), mut fade), taken) in gone.zip(taken) {
            if !taken && fade.alpha(now) > 0 {
                fade.turn(false, now);
                self.leaving.push(Leaving {
                    name,
                    set_view: was_set,
                    sprite,
                    view: was_view,
                    screen: was_set.zoom_milli(),
                    fade,
                });
            }
        }
        self.fades = fades;
    }

    /// Hand a shot's buffer back once it is shown (1154): the next frame
    /// is composed into it, so its pages stay mapped and a frame of the
    /// same size allocates nothing.
    pub fn recycle(&mut self, rgba: Vec<u8>) {
        self.tiles.recycle(rgba);
    }

    /// Drop the names' sizes, masks and halos kept: a measuring tool's
    /// first frame at rest.
    pub fn forget_names(&mut self) {
        self.type_.forget();
    }

    /// The names' masks and halos kept, and their bytes.
    pub fn names_kept(&self) -> (usize, usize) {
        self.type_.kept()
    }

    /// The bytes the names of the last frame at rest hold as sprites.
    pub fn sprite_bytes(&self) -> usize {
        self.names.iter().map(Sprite::bytes).sum()
    }

    /// Draw the names of the last frame at rest again into `rgba`, `w` by
    /// `h` pixels, where they were placed: a measuring tool's sprite draw.
    pub fn draw_names(&self, rgba: &mut [u8], w: u32, h: u32, theme: MapTheme) {
        for name in &self.names {
            name.draw(rgba, w, h, theme, 0, 0);
        }
    }

    /// Whether the last frame was at rest and owed nothing: a prefetch
    /// has something to draw around.
    pub fn at_rest(&self) -> bool {
        self.rest.is_some()
    }

    /// One batch of the prefetch around the last frame at rest (1135):
    /// on the first call the plan, ordered by the pan's direction when
    /// the frame was asked ([`asked`](Self::asked)), at `now_ms` when no
    /// frame was; then a tile a worker.
    pub fn prefetch(&mut self, now_ms: u64) -> Prefetched {
        let Some((frame, zooms)) = self.rest else {
            return Prefetched::default();
        };
        let mut planned = None;
        if self.plan.is_none() {
            let heading = self.motion.rest_heading(now_ms);
            let mut plan = tiles::plan(&frame, heading, self.motion.zoomed_out, zooms);
            plan.budget = plan.budget.min(self.budgets.prefetch_tiles);
            self.plan = Some(plan);
            planned = Some(frame);
        }
        let workers = self.tiles.workers();
        let (drawn, more) = match self.plan.as_mut() {
            Some(plan) => (self.tiles.prefetch(plan, workers), !plan.done()),
            None => (0, false),
        };
        Prefetched {
            drawn,
            more,
            planned,
        }
    }

    /// The pins the last frame placed, in its pixels, margins included.
    pub fn placed(&self) -> &[Placed] {
        &self.placed
    }

    /// The names the last frame at rest placed, as text.
    pub fn names(&self) -> Vec<String> {
        self.names.iter().map(|n| n.text.clone()).collect()
    }

    /// The names the last frame drew, in the order drawn, where it drew
    /// them.
    pub fn drawn_names(&self) -> Vec<DrawnName> {
        let Some(screen) = self.last_view else {
            return Vec::new();
        };
        let leaving = self.drawn_leaving.iter().map(|c| {
            let l = &self.leaving[c.i];
            (&l.sprite, &l.name, &l.set_view, c)
        });
        let names = self.drawn_names.iter().filter_map(|c| {
            let set_view = self.set_view.as_ref()?;
            Some((&self.names[c.i], &self.set[c.i], set_view, c))
        });
        leaving
            .chain(names)
            .map(|(sprite, name, set_view, c)| DrawnName {
                text: sprite.text.clone(),
                kind: sprite.kind,
                min_zoom: sprite.min_zoom,
                // Where the frame drew it: its placed middle plus the
                // frame's own offset where the frame is the screen (a
                // curved frame always is, and its offset is the blend's,
                // 1799); the flat scaled frame reports in the screen's
                // pixels as before.
                at: match self.last_drawn == Some(screen) {
                    true => (name.centre.0 + c.by.0 as f64, name.centre.1 + c.by.1 as f64),
                    false => moved(set_view, &screen, name.centre),
                },
                angle: name.angle,
                boxes: sprite.boxes.iter().map(|b| shifted(b, c.by)).collect(),
                alpha: c.alpha,
                shown: c.keep,
            })
            .collect()
    }

    /// Milliseconds since these frames were made: the clock of a frontend
    /// that keeps none of its own ([`Ask::now_ms`]).
    pub fn clock_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// Place and draw no names, or again: a measuring tool's ground.
    pub fn set_names_off(&mut self, off: bool) {
        self.names_off = off;
    }

    /// `ask` places and draws no names: a measuring tool's ground, or
    /// the radar, which shows no names. The drawing and the rest plan
    /// both ask this, so names set at another zoom owe the names pass
    /// nothing where no name is drawn (audit of 2117).
    fn names_off_for(&self, ask: &Ask<'_>) -> bool {
        self.names_off || ask.radar.is_some()
    }

    /// What the last frame that placed its names while it moved spent.
    pub fn place_cost(&self) -> PlaceCost {
        self.cost
    }

    /// What the tile cache did.
    pub fn tile_stats(&self) -> Stats {
        self.tiles.stats
    }

    /// Keep no curved memo (order 1943): the phone's facade turns it
    /// off, since a world frame there may not allocate a frame of its
    /// own (1797, `map_heap`'s law).
    pub fn set_curved_memo(&mut self, on: bool) {
        self.tiles.set_curved_memo(on);
    }

    /// The tile cache's tiles and bytes.
    pub fn tile_memory(&self) -> (usize, usize) {
        (self.tiles.len(), self.tiles.bytes())
    }

    /// The threads the cache draws on.
    pub fn workers(&self) -> usize {
        self.tiles.workers()
    }

    /// Draw the tiles on `n` threads at most: a measuring tool's one-core
    /// row.
    pub fn set_workers(&mut self, n: usize) {
        self.tiles.set_workers(n);
    }

    /// Drop every tile: a measuring tool's cold frame.
    pub fn clear_tiles(&mut self) {
        self.tiles.clear();
    }
}

/// A name's reach in the sub-pixels of the view it was looked up in: its
/// anchor's, or its line's.
fn reach_of(l: &ViewLabel) -> [i64; 4] {
    let mut r = [l.anchor.0, l.anchor.1, l.anchor.0, l.anchor.1];
    for &(x, y) in l.line.iter().flatten() {
        r = [r[0].min(x), r[1].min(y), r[2].max(x), r[3].max(y)];
    }
    r
}

/// Microseconds since `started`.
fn micros(started: Instant) -> u32 {
    u32::try_from(started.elapsed().as_micros()).unwrap_or(u32::MAX)
}

/// The memory the system has available, from `/proc/meminfo`; `None`
/// where it does not say.
fn available_bytes() -> Option<usize> {
    let info = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kib: usize = info
        .lines()
        .find_map(|l| l.strip_prefix("MemAvailable:"))?
        .trim()
        .trim_end_matches("kB")
        .trim()
        .parse()
        .ok()?;
    Some(kib.saturating_mul(1024))
}

/// The nanoseconds since `started`.
fn nanos(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

/// The screen's `screen` pixels in the middle of a frame of `frame`,
/// whose margins lie around them ([`frame_size`]): where a name placed
/// into the frame is seen, and so must not cross the edge (order 2064).
fn pane_in(frame: (u32, u32), screen: (u32, u32)) -> Rect {
    let side = |f: u32, s: u32| {
        let f = i32::try_from(f).unwrap_or(i32::MAX);
        let s = i32::try_from(s).unwrap_or(i32::MAX).min(f);
        let from = (f - s) / 2;
        (from, from + s)
    };
    let ((x0, x1), (y0, y1)) = (side(frame.0, screen.0), side(frame.1, screen.1));
    Rect { x0, y0, x1, y1 }
}

/// The shallowest zoom in thousandths a `width` x `height` view may
/// show: the larger of `floor` (a whole zoom: the regions' shallowest,
/// the one-world floor) and the globe's
/// [`world_floor_milli`](leviculum_map::blend::world_floor_milli), so at
/// the floor the globe's disk is the view's shorter side across (1796).
pub fn floor_milli(width: u32, height: u32, floor: u8) -> u32 {
    leviculum_map::blend::world_floor_milli(width, height).max(u32::from(floor) * MILLI)
}

/// `view` as every frontend shows it: one world at most, the zoom between
/// `floor` and `ceiling` (the regions' deepest, never above the floor's
/// clamp) about the centre. A view the globe turns ([`turns`]) keeps its
/// centre's latitude (1762): `one_world` pins a world view on a screen
/// taller than Mercator's world to its middle row, which on the phone in
/// portrait kept the globe from ever turning north or south. The flat
/// map keeps the rule. The zoom is never shallower than [`floor_milli`]:
/// the world at its smallest fills the view (1796).
pub fn hold(view: ExactView, floor: u8, ceiling: u8) -> ExactView {
    let (w, h) = view.size();
    let floor = floor_milli(w, h, floor);
    let ceiling = u32::from(ceiling) * MILLI;
    let mut v = view.one_world();
    let z = v.zoom_milli().clamp(floor, ceiling.max(floor));
    let (cx, cy) = (f64::from(v.size().0) / 2.0, f64::from(v.size().1) / 2.0);
    v.zoom_about(z, cx, cy);
    let mut held = v.one_world();
    if turns(&held).is_some() {
        held.centre.y = view.centre.y;
    }
    held
}

/// Where the point `c` of the frame `rest` is in the frame `now`: the
/// pan and the zoom between them. A pan of whole pixels at the same zoom
/// moves it by whole pixels, so a name drawn again is the same pixels.
pub fn moved(rest: &ExactView, now: &ExactView, c: (f64, f64)) -> (f64, f64) {
    let k = now.scale_at(0) / rest.scale_at(0);
    let (rw, rh) = rest.size();
    let (nw, nh) = now.size();
    let (cx, cy) = now.to_screen(rest.centre);
    let (mut dx, mut dy) = (cx - f64::from(nw) / 2.0, cy - f64::from(nh) / 2.0);
    if rest.zoom_milli() == now.zoom_milli() {
        let whole = |v: f64| match (v - v.round()).abs() < 1e-3 {
            true => v.round(),
            false => v,
        };
        (dx, dy) = (whole(dx), whole(dy));
    }
    (
        (c.0 - f64::from(rw) / 2.0) * k + f64::from(nw) / 2.0 + dx,
        (c.1 - f64::from(rh) / 2.0) * k + f64::from(nh) / 2.0 + dy,
    )
}

/// Where the frame `drawn` lands on the screen's view `screen`, which
/// may have moved since it was asked for: its top left corner in the
/// screen's pixels, and how many screen pixels one of its pixels is. A
/// frontend shows the last frame there until the next one lands. At the
/// zooms a drag turns the globe ([`turns`]) the frame is never translated (1799, the
/// wobble P0): a drag is a rotation about the disk's fixed centre, so
/// the frame on screen stays placed centre on centre — scaled about it
/// while a zoom glides — until the frame drawn for the turned view
/// replaces it. Translating it by the centres' Mercator offset, the
/// flat map's placement, moved the disk with the pointer and snapped it
/// back on the next frame.
pub fn onto(drawn: &ExactView, screen: &ExactView) -> (f64, f64, f64) {
    let k = screen.scale_at(0) / drawn.scale_at(0);
    if turns(drawn).is_some() || turns(screen).is_some() {
        let (w, h) = drawn.size();
        let (sw, sh) = screen.size();
        return (
            (f64::from(sw) - f64::from(w) * k) / 2.0,
            (f64::from(sh) - f64::from(h) * k) / 2.0,
            k,
        );
    }
    let (cx, cy) = screen.to_screen(drawn.centre);
    let (w, h) = drawn.size();
    (cx - f64::from(w) / 2.0 * k, cy - f64::from(h) / 2.0 * k, k)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapgesture::held_refined;
    use leviculum_map::mercator::{project, LatLon};
    use leviculum_mapfill::style::{MapTheme, Style};
    use std::path::PathBuf;

    /// A globe view is held at the zoom bounds but not pinned to the
    /// equator (1762): `one_world` pins a world view on a screen taller
    /// than Mercator's world to its middle row, so on the phone in
    /// portrait the globe could never turn north or south.
    #[test]
    fn the_hold_lets_a_globe_turn_north() {
        let at = project(LatLon::from_degrees(60.0, 10.0));
        let view = ExactView::new(at, 2300, 1224, 2100);
        let globe = hold(view, 0, 18);
        assert_eq!(globe.centre, at, "the globe stays turned to 60 N");
        // The control: `one_world` alone pins the same view to the
        // middle row, which is what the hold must not do on the globe.
        assert_eq!(view.one_world().centre.y, 1 << 31, "one_world pins");
        // From the Mercator end on the view is held as the flat map.
        let deep = ExactView::new(at, 6000, 1224, 2100);
        assert_eq!(hold(deep, 0, 18), deep.one_world());
    }

    /// The world at its smallest fills the view (1796): held from any zoom
    /// out, the globe's disk is the shorter side across (the width in
    /// portrait, to two pixels) and drawn as the globe itself, `t` zero.
    /// Phones of
    /// 360 x 800 dp at four densities, both orientations, and the window;
    /// one more step out holds to the same view.
    #[test]
    fn the_hold_keeps_the_smallest_world_as_wide_as_the_view() {
        use leviculum_map::blend::Blend;
        let at = project(LatLon::from_degrees(43.77, 11.26));
        let mut screens = vec![(1224, 2197), (2197, 1224), (1280, 800), (990, 2200)];
        for density in [1000u32, 2000, 2750, 3000] {
            let (w, h) = (360 * density / 1000, 800 * density / 1000);
            screens.push((w, h));
            screens.push((h, w));
        }
        for (w, h) in screens {
            let held = hold(ExactView::new(at, 0, w, h), 0, 18);
            let blend = Blend::new(held.centre, held.zoom(), w, h);
            let across = 2.0 * blend.radius();
            let side = f64::from(w.min(h));
            assert_eq!(blend.t(), 0.0, "{w}x{h}: the globe itself");
            assert!(across >= side - 0.5, "{w}x{h}: disk {across:.1}");
            if w < h {
                assert!(across <= side + 2.0, "{w}x{h}: disk {across:.1}");
            }
            let further = ExactView::new(held.centre, held.zoom_milli() - 1000, w, h);
            assert_eq!(
                hold(further, 0, 18),
                held,
                "{w}x{h}: a step further out changes nothing"
            );
        }
    }

    /// Lew on his phone, APK 057b65e0 (order 1818, P0): "Zooming closer,
    /// somewhere below country level, the position jumps: suddenly I am
    /// maybe 1000 km away. I wanted to zoom in on Morocco and was in
    /// Spain." `ExactView::zoom_about` keeps the MERCATOR point of the
    /// focus, which in a blended frame is not the point drawn there, and
    /// a continuous pinch drifted a little every step. [`zoom_about`]
    /// holds the GEOGRAPHIC point of the blend instead: a pinch ladder
    /// from the world floor to z12 and back, centred and off-centre, on
    /// the phone's frame, keeps the ground under the focus within 2 px
    /// in every frame; a centred
    /// zoom leaves the centre's ground on the middle pixel; and zooming
    /// back out returns to the view it started from.
    #[test]
    fn a_zoom_through_the_handover_keeps_the_place_under_the_focus() {
        use leviculum_map::blend::Blend;
        let (w, h) = (1224u32, 2197u32);
        let places = [
            (32.0, -6.0),   // Morocco, as on Lew's phone
            (51.0, 10.0),   // Germany
            (0.0, 0.0),     // the equator
            (-60.0, 0.0),   // 60 S
            (10.0, 179.95), // near the antimeridian
        ];
        for (lat, lon) in places {
            for focus in [(f64::from(w) / 2.0, f64::from(h) / 2.0), (500.0, 980.0)] {
                let at = project(LatLon::from_degrees(lat, lon));
                let start = floor_milli(w, h, 0).max(2_000);
                let mut view = ExactView::new(at, start, w, h);
                let b0 = Blend::new(view.centre, view.zoom(), w, h);
                let held = b0.to_world(focus.0, focus.1).expect("on the world");
                // The anchor refined to the grid's floor, and
                // measured against the pixel it is DRAWN at (an
                // exact forward projection): the inverse's
                // thirty-second of a pixel, taken as a ground
                // anchor at the world floor, is itself magnified
                // by the ladder's whole scale into a false
                // two-pixel "drift" at z12.
                let held = held_refined(&b0, focus.0, focus.1, held);
                let p0 = b0.to_screen(held);
                let centred = focus.0 == f64::from(w) / 2.0;
                let mut zooms: Vec<u32> = (1..)
                    .map(|i| start + i * 55)
                    .take_while(|&z| z < 12_000)
                    .chain([12_000])
                    .collect();
                let back: Vec<u32> = zooms.iter().rev().skip(1).copied().collect();
                zooms.extend(back);
                zooms.push(start);
                for z in zooms {
                    zoom_about(&mut view, z, focus.0, focus.1);
                    let b = Blend::new(view.centre, view.zoom(), w, h);
                    let (px, py) = b.to_screen(held);
                    let off = libm::hypot(px - p0.0, py - p0.1);
                    let cap = if centred { 0.1 } else { 2.0 };
                    if std::env::var("DRIFT_PROBE").is_ok() {
                        eprintln!("DRIFT {lat},{lon} {focus:?} z{z} off={off:.4}");
                        continue;
                    }
                    assert!(
                        off <= cap,
                        "{lat},{lon} focus {focus:?} z{z}: \
                         the ground under the focus moved {off:.2} px"
                    );
                }
                assert_eq!(view.zoom_milli(), start, "back where it began");
                let b = Blend::new(view.centre, view.zoom(), w, h);
                let (cx, cy) = b.to_screen(at);
                let dist = libm::hypot(cx - f64::from(w) / 2.0, cy - f64::from(h) / 2.0);
                assert!(
                    dist <= 2.0,
                    "{lat},{lon} focus {focus:?}: \
                     out again, the start centre is {dist:.2} px off the middle"
                );
            }
        }
    }

    /// A drag on a globe view turns it by the arcball amount and on the
    /// flat map pans, both in [`ExactView::pan`]'s sense (1762).
    #[test]
    fn a_drag_turns_a_globe_and_pans_the_flat_map() {
        use leviculum_map::blend::Blend;
        let at = project(LatLon::from_degrees(0.0, 0.0));
        let mut view = ExactView::new(at, 2000, 1224, 2100);
        let r = Blend::new(at, 2.0, 1224, 2100).radius();
        drag(&mut view, 0, -(r * 1.2) as i32);
        let lat = f64::from(leviculum_map::mercator::unproject(view.centre).lat_e7) * 1e-7;
        // 1.2 rad of arc north: 68.75 degrees, where a Mercator pan of the
        // same pixels reaches 56.9.
        assert!((lat - 68.75).abs() < 0.2, "turned to {lat}");
        let mut flat = ExactView::new(at, 12_000, 1224, 2100);
        let mut panned = flat;
        drag(&mut flat, 30, -40);
        panned.pan(30, -40);
        assert_eq!(flat, panned);
    }

    /// 1799 (Lew, 13:5x): while the globe turned, the carried names
    /// slid flat off the sphere — a screen translation of the last
    /// frame's positions — and only the lift placed them again. Every
    /// moving frame of a curved view re-projects each carried name's
    /// anchor through the frame's own blend: a drawn name sits within
    /// two pixels of the current projection of its ground.
    #[test]
    fn a_moving_curved_frames_names_sit_on_their_ground() {
        use leviculum_map::blend::Blend;
        let centre = project(LatLon::from_degrees(30.0, 10.0));
        let (w, h) = (1000u32, 700u32);
        let zoom = floor_milli(w, h, 0);
        let view = ExactView::new(centre, zoom, w, h);
        let mut frames = florence();
        frames.frame(&ask(view, false, 1.0, MapTheme::Light));
        let rest = frames.drawn_names();
        assert!(rest.len() > 5, "{} names at rest", rest.len());
        // The frame carries the ask's margins and blends at the
        // screen's own t: names report in the frame's pixels.
        let (fw, fh) = (w + 2 * (w / 4), h + 2 * (h / 4));
        let framed = |v: &ExactView| {
            let t = Blend::new(v.centre, v.zoom(), w, h).t();
            Blend::with_t(v.centre, v.zoom(), fw, fh, t)
        };
        let before = framed(&view);
        let mut moved_view = view;
        drag(&mut moved_view, 300, 100);
        frames.frame(&ask(moved_view, true, 1.0, MapTheme::Light));
        let shown = frames.drawn_names();
        let now = framed(&moved_view);
        let mut held = 0usize;
        let mut judged = 0usize;
        for name in shown.iter().filter(|n| n.shown && n.alpha > 0) {
            let was = rest.iter().find(|r| r.text == name.text);
            let Some(was) = was else {
                continue;
            };
            let Some(ground) = before.to_world(was.at.0, was.at.1) else {
                continue;
            };
            judged += 1;
            let (x, y) = now.to_screen(ground);
            let off = (name.at.0 - x).hypot(name.at.1 - y);
            if off < 2.0 {
                held += 1;
            } else {
                println!("{}: off by {off:.1} px", name.text);
            }
        }
        assert!(judged > 5, "only {judged} names judged");
        assert_eq!(
            judged - held,
            0,
            "{} of {judged} names off their ground",
            judged - held
        );
    }

    /// Audit of 1818 condition 7 (order 1841 item 4): a pinch that
    /// crosses the handover's edge on a reduced rung carries its names
    /// without placing them anew, and each must stay on its ground. The
    /// 1818 pass measured a carried name 40 px off its ground there
    /// (rest t = 0.59, the moving frame flat). Both directions: from a
    /// blended rest frame into a flat moving one, and back. The ground
    /// is the rest frame's own inverse (its blend, or Mercator at
    /// `t = 1`); the place is the moving screen's.
    #[test]
    fn a_carried_name_crosses_the_handovers_edge_on_its_ground() {
        use leviculum_map::blend::Blend;
        let centre = project(LatLon::from_degrees(46.0, 9.0));
        let (w, h) = (1000u32, 700u32);
        let t_of = |z: u32| Blend::new(centre, f64::from(z) / 1000.0, w, h).t();
        let flat = (2000..14_000)
            .step_by(50)
            .find(|&z| t_of(z) >= 1.0)
            .expect("a flat zoom");
        let band = (2000..flat)
            .step_by(50)
            .rev()
            .find(|&z| (0.4..=0.7).contains(&t_of(z)))
            .expect("a blended zoom");
        // With a clock, as every frontend asks: without one a frame
        // runs every pass and places its names anew, and nothing rides.
        let bare = |view: ExactView, moving: bool, now: u64| Ask {
            margin: (0, 0),
            now_ms: Some(now),
            ..ask(view, moving, 1.0, MapTheme::Light)
        };
        let ground_of = |v: &ExactView, at: (f64, f64)| {
            let (w, h) = v.size();
            let b = Blend::new(v.centre, v.zoom(), w, h);
            match b.t() < 1.0 {
                true => b.to_world(at.0, at.1),
                false => Some(v.to_world(at.0, at.1)),
            }
        };
        let place_of = |v: &ExactView, g| {
            let (w, h) = v.size();
            let b = Blend::new(v.centre, v.zoom(), w, h);
            match b.t() < 1.0 {
                true => b.to_screen(g),
                false => v.to_screen(g),
            }
        };
        // From the blend into the flat map just past the edge and further,
        // both at a fraction (the frame is drawn at its tile step and
        // scaled to the screen); and from the flat map into the blend.
        for (from, to) in [(band, flat), (band, flat + 370), (flat, band)] {
            let rest_view = ExactView::new(centre, from, w, h);
            let mut frames = florence();
            frames.frame(&bare(rest_view, false, 0));
            let rest = frames.drawn_names();
            assert!(!rest.is_empty(), "z{from}: no names at rest");
            // The minimal rung: a moving frame places no names anew.
            frames.hold_rung(Some(2));
            let moved_view = ExactView::new(centre, to, w, h);
            frames.frame(&bare(moved_view, true, 16));
            assert_eq!(
                frames.set_view.map(|v| v.zoom_milli()),
                Some(from),
                "the moving frame placed no name anew: they ride"
            );
            let mut judged = 0usize;
            for name in frames.drawn_names() {
                if !name.shown || name.alpha == 0 {
                    continue;
                }
                let Some(was) = rest.iter().find(|r| r.text == name.text) else {
                    continue;
                };
                let Some(ground) = ground_of(&rest_view, was.at) else {
                    continue;
                };
                judged += 1;
                let (x, y) = place_of(&moved_view, ground);
                let off = (name.at.0 - x).hypot(name.at.1 - y);
                assert!(
                    off <= 1.0,
                    "z{from} (t {:.2}) to z{to} (t {:.2}): {} is {off:.2} px off its ground",
                    t_of(from),
                    t_of(to),
                    name.text
                );
            }
            assert!(
                judged >= 1,
                "z{from} to z{to}: only {judged} carried names judged"
            );
        }
    }

    /// Audit of 1818 condition 6: a name carried from a rest frame on
    /// the sphere (`t <= 0`) into a moving frame in the handover band
    /// (`0 < t < 1`) whose centre has turned far enough that the name's
    /// ground went behind the limb is not drawn. In the band the limb-box
    /// drop does not run (it is the pure sphere's), so the facing guard
    /// is the only one: without it the blend's place of a far-side
    /// ground, the sphere's mirror of it mixed with Mercator's, put the
    /// name on the near side. The control: such a ground occurs, and
    /// names whose ground still faces are drawn on it.
    #[test]
    fn a_carried_name_whose_ground_turned_behind_the_limb_in_the_band_is_not_drawn() {
        use leviculum_map::blend::Blend;
        let (w, h) = (1000u32, 700u32);
        let at = project(LatLon::from_degrees(20.0, 10.0));
        let rest_view = ExactView::new(at, floor_milli(w, h, 0), w, h);
        let t_of = |v: &ExactView| Blend::new(v.centre, v.zoom(), w, h).t();
        assert!(t_of(&rest_view) <= 0.0, "the rest frame is the sphere");
        let bare = |view: ExactView, moving: bool, now: u64| Ask {
            margin: (0, 0),
            now_ms: Some(now),
            ..ask(view, moving, 1.0, MapTheme::Light)
        };
        let mut frames = florence();
        frames.frame(&bare(rest_view, false, 0));
        let rest = frames.drawn_names();
        assert!(rest.len() > 5, "{} names at rest", rest.len());
        let rest_blend = Blend::new(rest_view.centre, rest_view.zoom(), w, h);
        frames.hold_rung(Some(2));
        let (mut behind, mut judged) = (0usize, 0usize);
        for (step, lon) in [(1u64, 70.0), (2, 95.0), (3, 120.0)] {
            let turned = project(LatLon::from_degrees(20.0, 10.0 + lon));
            let band = (rest_view.zoom_milli()..12_000)
                .step_by(50)
                .map(|z| ExactView::new(turned, z, w, h))
                .find(|v| (0.2..0.5).contains(&t_of(v)))
                .expect("a zoom in the band");
            frames.frame(&bare(band, true, 16 * step));
            assert_eq!(
                frames.set_view.map(|v| v.zoom_milli()),
                Some(rest_view.zoom_milli()),
                "the names ride"
            );
            let b = Blend::new(band.centre, band.zoom(), w, h);
            let shown = frames.drawn_names();
            for was in &rest {
                let Some(ground) = rest_blend.to_world(was.at.0, was.at.1) else {
                    continue;
                };
                let name = shown
                    .iter()
                    .find(|n| n.shown && n.alpha > 0 && n.text == was.text);
                if !b.facing(ground) {
                    behind += 1;
                    assert!(
                        name.is_none(),
                        "{lon}° east, t {:.2}: {} drawn at {:?} with its ground behind the limb",
                        b.t(),
                        was.text,
                        name.map(|n| n.at)
                    );
                    continue;
                }
                if let Some(name) = name {
                    let (x, y) = b.to_screen(ground);
                    let off = (name.at.0 - x).hypot(name.at.1 - y);
                    assert!(off <= 1.0, "{}: {off:.2} px off its ground", was.text);
                    judged += 1;
                }
            }
        }
        assert!(behind > 3, "only {behind} grounds went behind the limb");
        assert!(judged > 0, "no facing name judged");
    }

    /// Order 1818 condition 1, on the globe: a drag at the
    /// globe minimum on the phone's frame, 24 steps, and after every
    /// step each shown name sits within a pixel of its ground projected
    /// through that frame's blend, its ground faces the viewer, and
    /// every corner of its boxes is inside the disk. The drag is long
    /// enough that rest names' grounds go behind the limb, so the
    /// far-side and limb-box drops both run: the control asserts a
    /// non-facing ground occurs, and that no name is drawn for one.
    #[test]
    fn a_globe_drag_keeps_every_name_on_its_ground_and_inside_the_disk() {
        use leviculum_map::blend::Blend;
        let (w, h) = (1224u32, 2197u32);
        let centre = project(LatLon::from_degrees(32.0, -6.0));
        let zoom = floor_milli(w, h, 0);
        let mut view = ExactView::new(centre, zoom, w, h);
        // A globe the fingers turn is asked with no margins, as the
        // phone asks it (map.rs, 1796).
        let bare = |view: ExactView, moving: bool| Ask {
            margin: (0, 0),
            ..ask(view, moving, 1.0, MapTheme::Light)
        };
        let mut frames = florence();
        frames.frame(&bare(view, false));
        let rest = frames.drawn_names();
        assert!(rest.len() > 5, "{} names at rest", rest.len());
        let rest_blend = Blend::new(view.centre, view.zoom(), w, h);
        let grounds: HashMap<String, _> = rest
            .iter()
            .filter_map(|n| Some((n.text.clone(), rest_blend.to_world(n.at.0, n.at.1)?)))
            .collect();
        let mut judged = 0usize;
        let mut gone_behind = 0usize;
        for step in 0..24 {
            drag(&mut view, 37, -23);
            frames.frame(&bare(view, true));
            let b = Blend::new(view.centre, view.zoom(), w, h);
            let (cx, cy) = (f64::from(w) / 2.0, f64::from(h) / 2.0);
            let r = b.radius();
            let shown = frames.drawn_names();
            for (text, &ground) in &grounds {
                let name = shown
                    .iter()
                    .find(|n| n.shown && n.alpha > 0 && &n.text == text);
                if !b.facing(ground) {
                    gone_behind += 1;
                    assert!(
                        name.is_none(),
                        "step {step}: {text} shown with its ground behind the limb"
                    );
                    continue;
                }
                let Some(name) = name else {
                    continue;
                };
                judged += 1;
                let (x, y) = b.to_screen(ground);
                let off = (name.at.0 - x).hypot(name.at.1 - y);
                assert!(
                    off <= 1.0,
                    "step {step}: {text} is {off:.2} px off its ground"
                );
                for bx in &name.boxes {
                    for px in [bx.x0, bx.x1] {
                        for py in [bx.y0, bx.y1] {
                            let out = (f64::from(px) - cx).hypot(f64::from(py) - cy);
                            assert!(
                                out <= r + 0.5,
                                "step {step}: {text} has a corner {out:.1} px from \
                                 the centre, the disk ends at {r:.1}"
                            );
                        }
                    }
                }
            }
        }
        assert!(judged > 60, "only {judged} names judged over the drag");
        assert!(
            gone_behind > 0,
            "the drag never pushed a rest name's ground behind the limb"
        );
    }

    /// The frames over the committed Florence region, which carries its
    /// names.
    fn florence() -> Frames {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../leviculum-map/fixtures");
        Frames::new(crate::picture::Maps::new(Some(dir)))
    }

    /// The frames as they were before 1154: every name shaped and
    /// rasterised anew, its halo widened over the whole disc, its sprite
    /// sampled over its whole reach, every frame composed into a fresh
    /// buffer pixel by pixel.
    fn reference() -> Frames {
        let mut frames = florence();
        frames.tiles.reference = true;
        frames.type_.unkept = true;
        frames
    }

    fn ask(view: ExactView, moving: bool, scale: f32, theme: MapTheme) -> Ask<'static> {
        Ask {
            view,
            margin: (view.size().0 / 4, view.size().1 / 4),
            moving,
            style: Style { theme, ..Style::PC },
            scale,
            pins: &[],
            selected: None,
            zooms: (10, 17),
            draw_pins: true,
            tracks: &[],
            radar: None,
            measure: None,
            now_ms: None,
            scaled_while_moving: false,
            time_zones: None,
        }
    }

    /// 1684: the time zone view strokes the zones' borders over the world
    /// view in their own violet, which the map without it never has, and
    /// its names are then the zones' clocks, `HH:MM` each, Paris's among
    /// them at its offset; the next minute places them anew.
    #[test]
    fn the_time_zone_view_draws_the_zones_and_their_clocks() {
        let centre = project(LatLon::from_degrees(30.0, 10.0));
        let view = ExactView::new(centre, 2 * MILLI, 1000, 700);
        let violet = crate::zoneclock::line_rgb(MapTheme::Light);
        let near = |rgba: &[u8]| {
            rgba.chunks_exact(4)
                .filter(|p| {
                    let d = |a: u8, b: u8| i32::from(a).abs_diff(i32::from(b));
                    d(p[0], violet[0]) < 24 && d(p[1], violet[1]) < 24 && d(p[2], violet[2]) < 24
                })
                .count()
        };
        let mut frames = florence();
        let plain = frames.frame(&ask(view, false, 1.0, MapTheme::Light));
        let plain_names = frames.names();
        // 2026-07-01T12:00:00Z.
        let noon = 1_782_907_200;
        let zones = frames.frame(&Ask {
            time_zones: Some(noon),
            ..ask(view, false, 1.0, MapTheme::Light)
        });
        let clocks = frames.names();
        assert!(near(&plain.rgba) < 50, "{}", near(&plain.rgba));
        assert!(near(&zones.rgba) > 2000, "{}", near(&zones.rgba));
        assert!(plain_names.iter().all(|n| !is_clock(n)), "{plain_names:?}");
        assert!(clocks.len() > 5, "{clocks:?}");
        assert!(clocks.iter().all(|n| is_clock(n)), "{clocks:?}");
        assert!(clocks.iter().any(|n| n == "14:00"), "{clocks:?}");
        let later = frames.frame(&Ask {
            time_zones: Some(noon + 60),
            ..ask(view, false, 1.0, MapTheme::Light)
        });
        assert!(near(&later.rgba) > 2000);
        assert!(frames.names().iter().any(|n| n == "14:01"));
    }

    /// The time zone view on the globe (order 1809): it needs the whole
    /// world at once, and the globe shows one hemisphere. Turned to
    /// Europe at the globe's floor, the zones there carry their clocks
    /// (Paris 14:00 and India 17:30 at noon UTC) and Hawaii's UTC-10
    /// (02:00), behind the limb, carries none; turned to the Pacific,
    /// Hawaii's clock is there and India's is gone. (14:00 is no witness
    /// there: the ocean zones run from pole to pole, and UTC+2's polar
    /// end faces the Pacific view.) Nothing turns the view by itself; a
    /// drag shows the other side.
    #[test]
    fn the_time_zone_view_shows_the_hemisphere_the_globe_is_turned_to() {
        let (w, h) = (1000u32, 700u32);
        let zoom = floor_milli(w, h, 0);
        // 2026-07-01T12:00:00Z.
        let noon = 1_782_907_200;
        let clocks_at = |lat: f64, lon: f64| {
            let view = ExactView::new(project(LatLon::from_degrees(lat, lon)), zoom, w, h);
            assert!(turns(&view).is_some(), "{lat},{lon}: the globe");
            let mut frames = florence();
            frames.frame(&Ask {
                time_zones: Some(noon),
                ..ask(view, false, 1.0, MapTheme::Light)
            });
            frames.names()
        };
        let europe = clocks_at(45.0, 10.0);
        assert!(europe.iter().any(|n| n == "14:00"), "{europe:?}");
        assert!(europe.iter().any(|n| n == "17:30"), "{europe:?}");
        assert!(!europe.iter().any(|n| n == "02:00"), "{europe:?}");
        let pacific = clocks_at(20.0, -160.0);
        assert!(pacific.iter().any(|n| n == "02:00"), "{pacific:?}");
        assert!(!pacific.iter().any(|n| n == "17:30"), "{pacific:?}");
    }

    fn is_clock(name: &str) -> bool {
        let b = name.as_bytes();
        b.len() == 5
            && b[2] == b':'
            && b.iter()
                .enumerate()
                .all(|(i, c)| i == 2 || c.is_ascii_digit())
    }

    /// 1154: the names pipeline (kept sizes, masks and halos, the halo
    /// widened by spans, the sprite's boxed loop on worker threads) and
    /// the compose fast path (the buffer reused, whole rows copied at a
    /// whole step, the lane bilinear between steps) give the frames of
    /// the path before them byte for byte: at rest at a whole step and
    /// between steps, panned while moving, through a pinch and back, at
    /// two densities and in both themes, every buffer handed back dirty.
    #[test]
    fn the_fast_paths_give_the_frames_of_the_old_ones() {
        let centre = project(LatLon::from_degrees(43.7731, 11.2560));
        for (scale, theme) in [(1.0, MapTheme::Light), (2.75, MapTheme::Dark)] {
            // Both on the same workers and the same machine's frame
            // budget (`budget::Budgets::frame_tiles`): a side left on the
            // host's count owes others where it has few cores (1167).
            let mut old = reference();
            old.set_workers(4);
            let mut new = florence();
            new.set_workers(4);
            let mut view = ExactView::new(centre, 15 * MILLI, 900, 700);
            let mut steps: Vec<(ExactView, bool)> = vec![(view, false)];
            for i in 0..4 {
                view.pan(if i % 2 == 0 { 40 } else { -17 }, 23);
                steps.push((view, true));
            }
            steps.push((view, false));
            for z in [15_300, 15_700, 16_000] {
                let mut v = view;
                v.zoom_about(z, 450.0, 350.0);
                steps.push((v, true));
                steps.push((v, false));
            }
            steps.push((view, false));
            let mut names = 0;
            for (i, &(v, moving)) in steps.iter().enumerate() {
                let a = ask(v, moving, scale, theme);
                let want = old.frame(&a);
                let got = new.frame(&a);
                assert_eq!(got.missing, want.missing, "step {i}");
                assert!(
                    got.rgba == want.rgba,
                    "step {i} at scale {scale}: the frame differs"
                );
                assert_eq!(new.names(), old.names(), "step {i}");
                names = names.max(new.names().len());
                // Hand the buffer back poisoned: the next frame must not
                // show what it held.
                let mut spent = got.rgba;
                spent.fill(0x5a);
                new.recycle(spent);
            }
            eprintln!("scale {scale}: up to {names} names a frame");
            assert!(names > 2, "the frames placed names ({names})");
            let (kept, bytes) = new.names_kept();
            assert!(
                kept > 0 && bytes <= mapnames::MASK_BYTES_KEPT,
                "{kept} {bytes}"
            );
        }
    }

    /// 1155: a frontend that scales the frame itself gets a pinch's frame
    /// at the tile step one to one: the bytes of the frame a pan at that
    /// step gives, the names where it puts them. Out below the step kept,
    /// the step below. A pan at the zoom at rest is drawn at that zoom,
    /// as without the switch.
    #[test]
    fn a_pinch_frame_is_its_step_one_to_one() {
        let centre = project(LatLon::from_degrees(43.7731, 11.2560));
        let theme = MapTheme::Light;
        let at = |z: u32| {
            let mut v = ExactView::new(centre, 15 * MILLI, 900, 700);
            v.zoom_about(z, 450.0, 350.0);
            v
        };
        let scaled = |view: ExactView| Ask {
            scaled_while_moving: true,
            time_zones: None,
            ..ask(view, true, 2.75, theme)
        };
        let mut pinch = florence();
        pinch.frame(&ask(at(15_000), false, 2.75, theme));
        let got = pinch.frame(&scaled(at(15_400)));
        assert_eq!((got.tile_zoom, got.shows.zoom_milli()), (15, 15_000));
        assert_eq!(got.shows.centre, at(15_400).centre);
        assert_eq!(got.shows.size(), (900, 700));
        assert_eq!(got.view.size(), (900 + 2 * 225, 700 + 2 * 175));
        // The ground, byte for byte; the names are placed for the
        // pinch's zoom since 1225, so the pixels under them are left out.
        let pinch_names = pinch.drawn_names();
        let mut pan = florence();
        pan.frame(&ask(at(15_000), false, 2.75, theme));
        let want = pan.frame(&ask(at(15_000), true, 2.75, theme));
        let (w, _) = got.view.size();
        let under: Vec<Rect> = pinch_names
            .iter()
            .chain(&pan.drawn_names())
            .flat_map(|n| n.boxes.iter().map(|b| b.grown(16)))
            .collect();
        assert!(!under.is_empty(), "names drawn");
        let differ = got
            .rgba
            .chunks_exact(4)
            .zip(want.rgba.chunks_exact(4))
            .enumerate()
            .filter(|(i, (a, b))| {
                let (x, y) = ((i % w as usize) as i32, (i / w as usize) as i32);
                let named = under
                    .iter()
                    .any(|r| (r.x0..r.x1).contains(&x) && (r.y0..r.y1).contains(&y));
                a != b && !named
            })
            .count();
        assert_eq!(differ, 0, "the step's frame, byte for byte");
        let out = pinch.frame(&scaled(at(14_600)));
        assert_eq!((out.tile_zoom, out.shows.zoom_milli()), (14, 14_000));
        // At rest between steps, then a pan there: drawn at that zoom.
        let mut rest = florence();
        let mut plain = florence();
        rest.frame(&ask(at(15_400), false, 2.75, theme));
        plain.frame(&ask(at(15_400), false, 2.75, theme));
        let mut moved = at(15_400);
        moved.pan(31, -12);
        let got = rest.frame(&scaled(moved));
        let want = plain.frame(&ask(moved, true, 2.75, theme));
        assert_eq!(got.shows, moved);
        assert!(
            got.rgba == want.rgba,
            "a pan at the zoom at rest is as before"
        );
    }

    /// One frame of a pinch: its zoom, the names drawn, the pairs of
    /// them whose boxes overlap, those the ladder of its zoom does not
    /// show, and the names a frame at rest of its view places.
    #[derive(Debug)]
    struct PinchFrame {
        zoom_milli: u32,
        drawn: usize,
        overlapping: usize,
        below: usize,
        budget: usize,
    }

    /// The overlapping pairs of `names`: two of them whose boxes cover
    /// a pixel both.
    fn overlapping(names: &[DrawnName]) -> usize {
        let mut pairs = 0;
        for (i, a) in names.iter().enumerate() {
            for b in &names[i + 1..] {
                let meet = a
                    .boxes
                    .iter()
                    .any(|p| b.boxes.iter().any(|q| p.overlaps(q)));
                pairs += usize::from(meet);
            }
        }
        pairs
    }

    /// A pinch out from z15 to z12 over twenty frames on the Florence
    /// fixture, the phone's way (the frame at the step, scaled by the
    /// frontend), after a frame at rest at z15: each frame's names.
    fn pinch_out() -> Vec<PinchFrame> {
        const SCALE: f32 = 1.0;
        let centre = project(LatLon::from_degrees(43.7757, 11.2603));
        let theme = MapTheme::Light;
        let rest = ExactView::new(centre, 15 * MILLI, 1280, 960);
        let mut frames = florence();
        frames.frame(&ask(rest, false, SCALE, theme));
        assert!(frames.names().len() > 5, "{:?}", frames.names());
        let mut out = Vec::new();
        for i in 1..=20u32 {
            let mut view = rest;
            view.zoom_about(15_000 - 150 * i, 640.0, 480.0);
            frames.frame(&Ask {
                scaled_while_moving: true,
                time_zones: None,
                ..ask(view, true, SCALE, theme)
            });
            let drawn = frames.drawn_names();
            let band = view.tile_zoom();
            let budget = match drawn.is_empty() {
                true => 0,
                false => {
                    let mut fresh = florence();
                    fresh.frame(&ask(view, false, SCALE, theme));
                    fresh.names().len()
                }
            };
            out.push(PinchFrame {
                zoom_milli: view.zoom_milli(),
                drawn: drawn.len(),
                overlapping: overlapping(&drawn),
                below: drawn.iter().filter(|n| n.min_zoom > band).count(),
                budget,
            });
        }
        for f in &out {
            eprintln!("{f:?}");
        }
        out
    }

    /// 1205: a pinch out draws no carpet: in every frame no name the
    /// ladder of the frame's zoom does not show, no two names whose
    /// boxes overlap, and no more names than a frame at rest of its view
    /// places. Before, every frame drew all eight names of the frame at
    /// rest, nine pairs of them overlapping from z14.85, twenty from
    /// z13.95 and twenty-eight from z12.9, seven below the ladder from
    /// z14.4 and all eight from z13.35, against six to none at rest.
    #[test]
    fn a_pinch_out_draws_no_carpet() {
        let frames = pinch_out();
        let below: Vec<_> = frames.iter().filter(|f| f.below > 0).collect();
        assert!(below.is_empty(), "names below the ladder: {below:?}");
        let overlapping: Vec<_> = frames.iter().filter(|f| f.overlapping > 0).collect();
        assert!(overlapping.is_empty(), "names overlap: {overlapping:?}");
        let over: Vec<_> = frames.iter().filter(|f| f.drawn > f.budget).collect();
        assert!(over.is_empty(), "more names than at rest: {over:?}");
        assert!(frames[0].drawn > 1, "the first frame keeps names");
        assert_eq!(frames.last().map(|f| f.zoom_milli), Some(12_000));
    }

    /// The frames over the Berlin fixture, names from z10 to z14.
    fn berlin() -> Frames {
        let dir =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../leviculum-map/fixtures/berlin");
        Frames::new(crate::picture::Maps::new(Some(dir)))
    }

    /// The names a frame at rest at `view` places, as drawn.
    fn at_rest(frames: fn() -> Frames, view: ExactView, scale: f32) -> Vec<DrawnName> {
        let mut fresh = frames();
        fresh.frame(&ask(view, false, scale, MapTheme::Light));
        fresh.drawn_names()
    }

    /// 1225: a pinch out from z14 to z10 in eight steps, the phone's way,
    /// never clears the names: every frame shows the names a frame at
    /// rest at its zoom places, each within a pixel of where that frame
    /// puts it. Before, from z13 on none (1205's step limit), and the
    /// frames that kept some carried them from z14.
    #[test]
    fn a_pinch_out_from_z14_to_z10_thins_the_names_and_never_clears_them() {
        let centre = project(LatLon::from_degrees(52.5175, 13.3950));
        let rest = ExactView::new(centre, 14 * MILLI, 1280, 960);
        let mut frames = berlin();
        frames.frame(&ask(rest, false, 1.0, MapTheme::Light));
        let mut counts = Vec::new();
        for i in 1..=8u32 {
            let mut view = rest;
            view.zoom_about(14_000 - 500 * i, 640.0, 480.0);
            frames.frame(&Ask {
                scaled_while_moving: true,
                time_zones: None,
                ..ask(view, true, 1.0, MapTheme::Light)
            });
            let shown: Vec<DrawnName> = frames
                .drawn_names()
                .into_iter()
                .filter(|n| n.shown)
                .collect();
            let want = at_rest(berlin, view, 1.0);
            let z = view.zoom_milli();
            assert!(!want.is_empty(), "z{z}: the frame at rest places names");
            assert!(!shown.is_empty(), "z{z}: no name, at rest {}", want.len());
            for n in &shown {
                let near = want.iter().find(|m| {
                    m.text == n.text
                        && m.kind == n.kind
                        && (m.at.0 - n.at.0).abs() <= 1.0
                        && (m.at.1 - n.at.1).abs() <= 1.0
                });
                assert!(
                    near.is_some(),
                    "z{z}: {} at {:?}, at rest {want:?}",
                    n.text,
                    n.at
                );
            }
            let names = |v: &[DrawnName]| {
                let mut t: Vec<String> = v.iter().map(|n| n.text.clone()).collect();
                t.sort();
                t
            };
            assert_eq!(
                names(&shown),
                names(&want),
                "z{z}: the names of the frame at rest"
            );
            counts.push((z, shown.len()));
        }
        eprintln!("{counts:?}");
        assert_eq!(counts.last().map(|c| c.0), Some(10_000));
    }

    /// 1225: a street's name in a pinch's frame is laid along the street
    /// as the frame's own zoom draws it: its middle and its angle where a
    /// frame at rest at that zoom lays it, and its glyphs drawn into the
    /// step's frame at the inverse of the frontend's scale, so on screen
    /// they are as long as at rest; carried, they were the step's.
    #[test]
    fn a_street_name_follows_its_street_through_a_pinch() {
        let centre = project(LatLon::from_degrees(43.7731, 11.2560));
        let theme = MapTheme::Light;
        let rest = ExactView::new(centre, 15 * MILLI, 900, 700);
        let mut frames = florence();
        frames.frame(&ask(rest, false, 2.75, theme));
        let mut streets = 0;
        for z in [15_250, 15_600, 15_900] {
            let mut view = rest;
            view.zoom_about(z, 450.0, 350.0);
            let got = frames.frame(&Ask {
                scaled_while_moving: true,
                time_zones: None,
                ..ask(view, true, 2.75, theme)
            });
            let k = got.view.scale_at(0) / view.scale_at(0);
            assert!(k < 0.96, "z{z}: drawn at the step ({k})");
            let want = at_rest(florence, view, 2.75);
            let span = |n: &DrawnName| {
                let x0 = n.boxes.iter().map(|b| b.x0).min().unwrap_or(0);
                let x1 = n.boxes.iter().map(|b| b.x1).max().unwrap_or(0);
                let y0 = n.boxes.iter().map(|b| b.y0).min().unwrap_or(0);
                let y1 = n.boxes.iter().map(|b| b.y1).max().unwrap_or(0);
                f64::from(x1 - x0).hypot(f64::from(y1 - y0))
            };
            for n in frames.drawn_names().iter().filter(|n| n.kind.is_line()) {
                let Some(m) = want.iter().find(|m| m.text == n.text && m.kind == n.kind) else {
                    panic!("z{z}: {} is not at rest", n.text);
                };
                assert!(
                    (m.at.0 - n.at.0).abs() <= 1.0 && (m.at.1 - n.at.1).abs() <= 1.0,
                    "z{z}: {} at {:?}, at rest {:?}",
                    n.text,
                    n.at,
                    m.at
                );
                assert!((m.angle - n.angle).abs() < 1e-9, "z{z}: {}", n.text);
                // Its run on screen, the frame scaled by 1 / k, against
                // the run at rest: within the boxes' rounding.
                let (on_screen, at_rest) = (span(n) / k, span(m));
                assert!(
                    (on_screen - at_rest).abs() <= 4.0 / k,
                    "z{z}: {} {on_screen} against {at_rest}",
                    n.text
                );
                streets += 1;
            }
        }
        assert!(streets > 2, "street names laid ({streets})");
    }

    /// 1163: a pinch's frame at the step below covers more than the
    /// frontend shows of it scaled; the tiles outside the screen and the
    /// margins are not owed. After a frame at rest at z14.3 the step's
    /// frame owes nothing a pinch in, where it owed the tiles past them.
    #[test]
    fn a_pinch_owes_only_the_tiles_it_shows() {
        let centre = project(LatLon::from_degrees(43.7731, 11.2560));
        let theme = MapTheme::Light;
        let at = |z: u32| {
            let mut v = ExactView::new(centre, 15 * MILLI, 900, 700);
            v.zoom_about(z, 450.0, 350.0);
            v
        };
        let mut pinch = florence();
        pinch.set_workers(1);
        pinch.frame(&ask(at(14_300), false, 2.75, theme));
        let got = pinch.frame(&Ask {
            scaled_while_moving: true,
            time_zones: None,
            ..ask(at(14_600), true, 2.75, theme)
        });
        assert_eq!(got.tile_zoom, 14);
        assert_eq!(got.missing, 0);
        assert!(got.rgba.chunks_exact(4).all(|p| p[3] == 0xff));
    }

    /// 1422: a frame at rest on a device whose passes are slow adds them
    /// back as the budget holds them, owing one more frame until the
    /// picture is full; a pass whose buffer the memory cannot hold is
    /// skipped and the picture still ends full; a moving frame runs the
    /// held rung's passes; a frame without a clock runs every one. The
    /// costs are set, not measured, so the host's speed decides nothing.
    #[test]
    fn a_frame_at_rest_adds_the_passes_its_budget_holds() {
        use leviculum_map::ladder::BUDGET_US;
        let centre = project(LatLon::from_degrees(43.7731, 11.2560));
        let view = ExactView::new(centre, 15 * MILLI, 480, 320);
        let at = |now: Option<u64>, moving: bool, view: ExactView| Ask {
            now_ms: now,
            ..ask(view, moving, 1.0, MapTheme::Light)
        };

        let mut frames = florence();
        // A slow device: the ground and the names a budget each.
        frames.ladder.observe(Pass::Ground, BUDGET_US);
        frames.ladder.observe(Pass::Labels, BUDGET_US);
        let first = frames.frame(&at(Some(0), false, view));
        assert!(first.layers.has(Pass::Ground) && first.layers.has(Pass::Pins));
        assert!(!first.layers.has(Pass::Labels), "the names wait a frame");
        assert!(first.missing >= 1, "owing the names, it asks again");
        let second = frames.frame(&at(Some(16), false, view));
        assert!(second.layers.has(Pass::Labels));
        assert!(second.missing >= 1, "the smoothing, owed");
        let third = frames.frame(&at(Some(32), false, view));
        assert_eq!(third.layers, Layers::ALL);
        assert_eq!(third.missing, 0, "full");
        assert_eq!(
            frames.tile_stats().smoothed,
            0,
            "drawn smoothed at rest at once"
        );

        // Too little memory for the names' sprites: skipped, not owed.
        let mut frames = florence();
        frames.set_heap_limit(Some(0));
        let low = frames.frame(&at(Some(0), false, view));
        assert!(!low.layers.has(Pass::Labels));
        assert_eq!(frames.rest_skipped(), Layers::NONE.with(Pass::Labels));
        assert_eq!(low.missing, 0, "full without them");
        frames.set_heap_limit(None);

        // Moving at the minimal rung the names ride, at the full one
        // they are placed.
        let mut frames = florence();
        let _ = frames.frame(&at(Some(0), false, view));
        frames.hold_rung(Some(2));
        let mut moved = view;
        moved.pan(40, 0);
        frames.clear_tiles();
        let before = frames.tile_stats().rendered;
        let minimal = frames.frame(&at(Some(16), true, moved));
        assert_eq!((minimal.rung, minimal.layers), (2, Layers::of_rung(2)));
        // The tiles it drew are drafts: the frame at rest draws them
        // again smoothed, and the picture differs at the edges only.
        let drafted = frames.tile_stats().rendered - before;
        assert!(drafted > 0);
        let rest = frames.frame(&at(Some(32), false, moved));
        assert_eq!(rest.missing, 0);
        assert_eq!(frames.tile_stats().smoothed, drafted, "every draft again");
        assert_ne!(minimal.rgba, rest.rgba, "smoothed edges");
        frames.hold_rung(None);
        assert_eq!(frames.frame(&at(None, true, moved)).layers, Layers::ALL);
    }

    /// Order 2048: the first frame at rest after a jump from the street to
    /// z5 must draw the same names whatever the host measured its passes
    /// at. It does not: that frame is a new view at rest, so `layers` asks
    /// `Ladder::rest_plan`, which adds passes while their measured
    /// wall-clock averages fit one budget. On a host where the ground and
    /// the names together pass `BUDGET_US` the names wait a frame, and the
    /// street's names ride along onto Europe (the walk's `label_overlap`
    /// on `globe-jump-street-to-z5-*-f000`); on a quick host they are
    /// placed anew and fade in from nothing, and the frame shows none. The
    /// costs are set here, not measured, as in the 1422 test above; the
    /// render walk measures them, so its f000 depends on the host's load.
    #[test]
    fn the_first_frame_after_a_jump_draws_the_same_names_on_any_host() {
        use leviculum_map::ladder::BUDGET_US;
        let (w, h) = (1224u32, 2197u32);
        let street = ExactView::new(
            project(LatLon::from_degrees(43.7731, 11.2560)),
            16 * MILLI,
            w,
            h,
        );
        let europe = ExactView::new(project(LatLon::from_degrees(50.0, 10.0)), 5 * MILLI, w, h);
        let at = |now: u64, view: ExactView| Ask {
            now_ms: Some(now),
            ..ask(view, false, 1.0, MapTheme::Light)
        };
        // The names the jump's first frame draws, after the street view
        // came to rest and its names faded in, on a host whose ground and
        // names each cost `us`.
        let first_after_jump = |us: u32| {
            let mut frames = florence();
            let mut now = 0u64;
            for _ in 0..40 {
                frames.frame(&at(now, street));
                now += 1_000;
            }
            assert!(
                frames.drawn_names().iter().any(|n| n.alpha > 0),
                "the street view shows names before the jump"
            );
            for _ in 0..200 {
                frames.ladder.observe(Pass::Ground, us);
                frames.ladder.observe(Pass::Labels, us);
            }
            frames.frame(&at(now + 16, europe));
            // Only what is drawn: the ladder may run other passes on
            // another host (`ladder.rs`, rule 6), the picture may not
            // differ.
            let drawn: Vec<(String, u8)> = frames
                .drawn_names()
                .into_iter()
                .filter(|n| n.alpha > 0)
                .map(|n| (n.text, n.alpha))
                .collect();
            drawn
        };
        let quick = first_after_jump(0);
        let slow = first_after_jump(BUDGET_US);
        assert_eq!(
            slow, quick,
            "the jump's first frame draws other names on a slow host (left) than on a quick \
             one (right)"
        );
    }

    /// Order 2050, the control of the test above: a small pan at rest is
    /// no jump. On a slow host the frame after it defers the names pass
    /// too, and the names placed for the view a few pixels away keep being
    /// drawn, whole, where the map moved them. Kept, not leaving (audit of
    /// 2050): a name that starts to fade out is still drawn whole on its
    /// first frame, so the test reads `DrawnName::shown` as well.
    #[test]
    fn a_small_pan_at_rest_keeps_its_names_while_the_names_pass_waits() {
        use leviculum_map::ladder::BUDGET_US;
        let (w, h) = (1224u32, 2197u32);
        let street = ExactView::new(
            project(LatLon::from_degrees(43.7731, 11.2560)),
            16 * MILLI,
            w,
            h,
        );
        let at = |now: u64, view: ExactView| Ask {
            now_ms: Some(now),
            ..ask(view, false, 1.0, MapTheme::Light)
        };
        let mut frames = florence();
        let mut now = 0u64;
        for _ in 0..40 {
            frames.frame(&at(now, street));
            now += 1_000;
        }
        let whole = |frames: &Frames| -> Vec<String> {
            frames
                .drawn_names()
                .into_iter()
                .filter(|n| n.alpha == 255 && n.shown)
                .map(|n| n.text)
                .collect()
        };
        let before = whole(&frames);
        assert!(!before.is_empty(), "the street view shows names");
        for _ in 0..200 {
            frames.ladder.observe(Pass::Ground, BUDGET_US);
            frames.ladder.observe(Pass::Labels, BUDGET_US);
        }
        let mut panned = street;
        panned.pan(12, 0);
        let shot = frames.frame(&at(now + 16, panned));
        assert!(
            !shot.layers.has(Pass::Labels),
            "the control needs a frame whose names pass waits"
        );
        let leaving: Vec<String> = frames
            .drawn_names()
            .into_iter()
            .filter(|n| n.alpha > 0 && !n.shown)
            .map(|n| n.text)
            .collect();
        assert!(
            leaving.is_empty(),
            "a pan at rest sends no name away: {leaving:?}"
        );
        let after = whole(&frames);
        assert!(
            !after.is_empty() && after.iter().all(|t| before.contains(t)),
            "the pan's frame draws the names it had, whole: before {before:?}, after {after:?}"
        );
    }

    /// Audit of 2050, the second clause at rest: a pinch with a frontend
    /// that scales the frame (`scaled_while_moving`) draws the step's frame
    /// and places its names there (`place_zooming`), so they were drawn at
    /// another zoom than the frame at rest draws, though placed for the
    /// zoom the view comes to rest at. On a host whose ground and names
    /// each cost `BUDGET_US` the first frame at rest defers the names pass,
    /// the second runs it. Both frames must show what a quick host shows,
    /// which places at once: the pinch's names, whole, on the first frame
    /// at rest, and on the second the names placed at rest, those the pinch
    /// had kept whole. No name blinks out at the end of a pinch.
    #[test]
    fn a_pinch_that_comes_to_rest_draws_the_same_names_on_any_host() {
        use leviculum_map::ladder::{Ladder, BUDGET_US};
        let (w, h) = (1224u32, 2197u32);
        let start = ExactView::new(
            project(LatLon::from_degrees(43.7731, 11.2560)),
            15 * MILLI,
            w,
            h,
        );
        let pinched = |z: u32| {
            let mut v = start;
            v.zoom_about(z, f64::from(w) / 2.0, f64::from(h) / 2.0);
            v
        };
        let at = |now: u64, view: ExactView, moving: bool| Ask {
            now_ms: Some(now),
            scaled_while_moving: true,
            ..ask(view, moving, 1.0, MapTheme::Light)
        };
        // Text, alpha and the size of each box: a name drawn at the
        // step's scale on the frame at rest is the wrong size.
        type Seen = (String, u8, Vec<(i32, i32)>);
        let drawn = |frames: &Frames| -> Vec<Seen> {
            let mut drawn: Vec<Seen> = frames
                .drawn_names()
                .into_iter()
                .filter(|n| n.alpha > 0)
                .map(|n| {
                    let sizes = n.boxes.iter().map(|b| (b.x1 - b.x0, b.y1 - b.y0)).collect();
                    (n.text, n.alpha, sizes)
                })
                .collect();
            drawn.sort();
            drawn
        };
        // The two frames at rest after the pinch, on a host whose ground
        // and names each cost `us`.
        let at_rest = |us: u32| {
            let mut frames = florence();
            let mut now = 0u64;
            for _ in 0..40 {
                frames.frame(&at(now, start, false));
                now += 1_000;
            }
            // The rung the pinch's moving frames run at is held, the same
            // for both hosts: left to the ladder it comes from the frame
            // times this machine's clock measures (`motion_frame`), and a
            // loaded run that drops one host's pinch to the lowest rung,
            // which places no names, changed what that host drew on its
            // first frame at rest (the audit of 2111).
            frames.hold_rung(Some(0));
            for z in [15_100, 15_200, 15_300, 15_400] {
                frames.frame(&at(now, pinched(z), true));
                now += 16;
            }
            // The pinch holds still until its names faded in.
            for _ in 0..40 {
                let shot = frames.frame(&at(now, pinched(15_400), true));
                assert_eq!(shot.shows.zoom_milli(), 15_000, "the pinch draws the step");
                now += 1_000;
            }
            frames.hold_rung(None);
            let pinch = drawn(&frames);
            assert!(!pinch.is_empty(), "the pinch draws names");
            // The host's inputs are the pinch's rung, held above, and its
            // costs, set here, every pass's, on a ladder that measured
            // nothing: the passes between the ground and the
            // names cost nothing here. Topping up only the ground and the
            // names left the others at what this machine's clock had
            // measured, and the ground's average settles up to 7 us under
            // `BUDGET_US`: a pins pass measured at 8 us did not fit the
            // first frame at rest and the second ran only the pins, not
            // the names (red once in a loaded workspace run, 2026-11-26).
            // The fresh ladder also forgets the gesture, so the first frame
            // at rest ends none: what it plans reads no rung and no gesture
            // (`rest_plan`), only these costs.
            frames.ladder = Ladder::default();
            for pass in Pass::ALL {
                let cost = match pass {
                    Pass::Ground | Pass::Labels => us,
                    _ => 0,
                };
                frames.ladder.observe(pass, cost);
            }
            let first = frames.frame(&at(now + 16, pinched(15_400), false));
            assert_eq!(first.shows.zoom_milli(), 15_400, "at rest, the exact zoom");
            let first_names = drawn(&frames);
            let second = frames.frame(&at(now + 32, pinched(15_400), false));
            assert!(second.layers.has(Pass::Labels), "the second frame places");
            (
                pinch,
                first.layers.has(Pass::Labels),
                first_names,
                drawn(&frames),
            )
        };
        let (pinch, placed, quick_first, quick_second) = at_rest(0);
        assert!(placed, "a quick host places on the first frame at rest");
        let (_, waited, slow_first, slow_second) = at_rest(BUDGET_US);
        assert!(
            !waited,
            "a slow host's first frame at rest defers its names"
        );
        let texts = |names: &[Seen]| -> Vec<(String, u8)> {
            names.iter().map(|(t, a, _)| (t.clone(), *a)).collect()
        };
        let pinch_texts = texts(&pinch);
        assert!(
            texts(&quick_first).iter().all(|n| pinch_texts.contains(n)),
            "the quick host's first frame at rest: the pinch's names, whole: \
             {quick_first:?} of {pinch:?}"
        );
        assert_eq!(
            slow_first, quick_first,
            "first frame at rest: slow (left), quick (right)"
        );
        assert_eq!(
            slow_second, quick_second,
            "second frame at rest: slow (left), quick (right)"
        );
    }

    /// Audit of 2050: a jump between two flat views, the street at z16 to
    /// the town at z12, draws the same names on its first frame on any
    /// host, as the jump onto the curved z5 does above. It pins behaviour
    /// that is right since order 2050, so it is green without order 2052's
    /// change. It comes from the audit test
    /// `audit_2050_a_flat_jump_draws_the_same_names_on_any_host`.
    #[test]
    fn a_flat_jump_draws_the_same_names_on_any_host() {
        use leviculum_map::ladder::BUDGET_US;
        let (w, h) = (1224u32, 2197u32);
        let centre = project(LatLon::from_degrees(43.7731, 11.2560));
        let street = ExactView::new(centre, 16 * MILLI, w, h);
        let town = ExactView::new(centre, 12 * MILLI, w, h);
        let at = |now: u64, view: ExactView| Ask {
            now_ms: Some(now),
            ..ask(view, false, 1.0, MapTheme::Light)
        };
        let first_after_jump = |us: u32| {
            let mut frames = florence();
            let mut now = 0u64;
            for _ in 0..40 {
                frames.frame(&at(now, street));
                now += 1_000;
            }
            assert!(
                frames.drawn_names().iter().any(|n| n.alpha > 0),
                "the street view shows names before the jump"
            );
            assert!(
                frames.tiles.world_blend(&town).is_none(),
                "the jump's target is flat"
            );
            for _ in 0..200 {
                frames.ladder.observe(Pass::Ground, us);
                frames.ladder.observe(Pass::Labels, us);
            }
            frames.frame(&at(now + 16, town));
            let mut drawn: Vec<(String, u8)> = frames
                .drawn_names()
                .into_iter()
                .filter(|n| n.alpha > 0)
                .map(|n| (n.text, n.alpha))
                .collect();
            drawn.sort();
            drawn
        };
        let quick = first_after_jump(0);
        let slow = first_after_jump(BUDGET_US);
        assert_eq!(
            slow, quick,
            "a flat jump's first frame: slow (left), quick (right)"
        );
    }

    /// A drag in a blended view keeps the DRAWN ground under the finger
    /// (audit of 1818, condition 2): the finger-less `drag` panned a
    /// blend in Mercator pixels, which the blend bends, so the ground slid
    /// against the finger (9.7 px at 32 N 6 W z3.5, measured on Equal
    /// Earth before 1809 dropped it). The auditors' test, with one change:
    /// it drives `drag_about`, the entry that knows the finger, where the
    /// auditors' text drove the finger-less `drag`. As written it cannot pass: a blended picture moves
    /// rigidly under NO recentring — the centre that holds the middle's
    /// ground and the centre that holds this test's finger exactly lie
    /// 13.5 px apart at 32 N z3.5 `t = 0.1` (measured 2026-11-14;
    /// Mercator pan 8.8/9.7 px off at the finger, middle-held recentring
    /// 9.0, `turned` 9.5) — so only the entry the real drags call, the
    /// one with the pointer, can keep this bound.
    #[test]
    fn a_drag_in_the_blend_keeps_the_place_under_the_finger() {
        use leviculum_map::blend::Blend;
        let (w, h) = (1224u32, 2197u32);
        let mut judged = 0usize;
        for (lat, lon) in [(32.0, -6.0), (51.0, 10.0), (-60.0, 0.0)] {
            let at = project(LatLon::from_degrees(lat, lon));
            for zm in (2_000u32..=12_000).step_by(250) {
                let mut view = ExactView::new(at, zm, w, h);
                let b0 = Blend::new(view.centre, view.zoom(), w, h);
                if !(b0.t() > 0.0 && b0.t() < 1.0) {
                    continue;
                }
                // A finger off the centre moves (+20, +12); the content
                // follows it, which is a pan of (-20, -12) in pan's sense.
                let (fx, fy) = (400.0f64, 700.0f64);
                let (mx, my) = (20i32, 12i32);
                let Some(ground) = b0.to_world(fx, fy) else {
                    continue;
                };
                drag_about(
                    &mut view,
                    f64::from(-mx),
                    f64::from(-my),
                    fx + f64::from(mx),
                    fy + f64::from(my),
                );
                let b1 = Blend::new(view.centre, view.zoom(), w, h);
                let (px, py) = b1.to_screen(ground);
                let off = (px - (fx + f64::from(mx))).hypot(py - (fy + f64::from(my)));
                assert!(
                    off <= 2.0,
                    "{lat},{lon} z{zm} t={:.2}: the ground under the finger is {off:.1} px from it",
                    b0.t()
                );
                judged += 1;
            }
        }
        assert!(judged > 10, "only {judged} blended views judged");
    }

    /// The pane inside the frame's margins, in frame pixels, for an
    /// [`ask`] of `view`.
    fn pane_of(view: &ExactView) -> Rect {
        pane_in(
            frame_size(&ask(*view, false, 1.0, MapTheme::Light)),
            view.size(),
        )
    }

    /// Order 2064: a frame at rest places a name wholly inside the pane
    /// or wholly in the margins around it, never across the pane's edge.
    /// The placer held a name only inside the frame with its margins, so
    /// a name whose spot lay on the edge was cut by it on the screen —
    /// "Antiatlas" at bani z10 on both phone sizes once the names
    /// anchored on their flat picture (451100636), Berlin's quarters and
    /// Florence's streets at z14 to z19 on every size (the walk's
    /// `label_inside_view`). The control: names do lie inside the pane.
    #[test]
    fn a_name_at_rest_never_crosses_the_panes_edge() {
        let mut inside = 0usize;
        let mut crossing: Vec<String> = Vec::new();
        for (w, h) in [(1000u32, 700u32), (612, 1098)] {
            for (lat, lon) in [(43.7700, 11.2550), (43.7790, 11.2410), (43.7650, 11.2700)] {
                let at = project(LatLon::from_degrees(lat, lon));
                for zm in (12_000u32..=17_000).step_by(1_000) {
                    let view = ExactView::new(at, zm, w, h);
                    let pane = pane_of(&view);
                    let mut frames = florence();
                    frames.frame(&ask(view, false, 1.0, MapTheme::Light));
                    for name in frames.drawn_names() {
                        if !name.shown || name.alpha == 0 {
                            continue;
                        }
                        let meets = name.boxes.iter().any(|b| {
                            b.x0 < pane.x1 && b.x1 > pane.x0 && b.y0 < pane.y1 && b.y1 > pane.y0
                        });
                        let within = name.boxes.iter().all(|b| {
                            b.x0 >= pane.x0 && b.y0 >= pane.y0 && b.x1 <= pane.x1 && b.y1 <= pane.y1
                        });
                        match (meets, within) {
                            (true, true) => inside += 1,
                            (true, false) => {
                                crossing.push(format!("{w}x{h} {lat},{lon} z{zm}: {}", name.text))
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        assert!(inside > 50, "only {inside} names inside the pane");
        assert!(
            crossing.is_empty(),
            "{} names cross the pane's edge:\n{}",
            crossing.len(),
            crossing.join("\n")
        );
    }

    /// Order 2064 step 4, the audit of 1982: a frame at rest anchors its
    /// names with the `t` its picture is drawn with, the screen's
    /// (`blend_of`), not the frame-with-margins' own. At z10 on the
    /// phone's 1224 x 2197 the screen's `t` is one, so the picture is
    /// flat, while the frame's own `t` (1836 x 3295) is about 0.92: names
    /// anchored with the frame's `t` stand beside their flat ground, and
    /// stepped sideways when the mouse let go (`mapframe.rs`, the rest
    /// placement's `labels_blended`). Every point name whose two anchors
    /// lie apart sits on its flat one, the picture's.
    #[test]
    fn a_rest_frame_anchors_its_names_with_its_pictures_t() {
        use leviculum_map::blend::Blend;
        let (w, h) = (1224u32, 2197u32);
        let (fw, fh) = (w + 2 * (w / 4), h + 2 * (h / 4));
        let mut judged = 0usize;
        for (lat, lon) in [
            (43.77, 11.255),
            (52.52, 13.40),
            (29.7643, -6.7676),
            (48.0, 2.0),
        ] {
            let at = project(LatLon::from_degrees(lat, lon));
            let view = ExactView::new(at, 10_000, w, h);
            assert!(
                Blend::new(view.centre, view.zoom(), w, h).t() >= 1.0,
                "the screen's t is flat"
            );
            assert!(
                Blend::new(view.centre, view.zoom(), fw, fh).t() < 0.95,
                "the frame's own t is curved"
            );
            let mut frames = florence();
            frames.frame(&ask(view, false, 1.0, MapTheme::Light));
            let mut drawn = view.on_whole_pixel();
            drawn.resize(fw, fh);
            let rest_zoom = view.tile_zoom();
            let base = drawn.at_zoom(rest_zoom);
            let (bw, bh) = base.size();
            let s = drawn.scale_at(rest_zoom);
            let sub = SUBPIXEL as f64;
            let px = |v: (i64, i64)| {
                (
                    (v.0 as f64 / sub - f64::from(bw) / 2.0) * s + f64::from(fw) / 2.0,
                    (v.1 as f64 / sub - f64::from(bh) / 2.0) * s + f64::from(fh) / 2.0,
                )
            };
            let flat = frames.painter.labels_blended(&base, Some(1.0), true);
            let own = frames.painter.labels(&base, true);
            let one = |ls: &[ViewLabel], name: &DrawnName| {
                let mut same = ls
                    .iter()
                    .filter(|l| l.text == name.text && l.kind == name.kind);
                match (same.next(), same.next()) {
                    (Some(l), None) => Some(px(l.anchor)),
                    _ => None,
                }
            };
            for name in frames.drawn_names() {
                if name.kind.is_line() || !name.shown {
                    continue;
                }
                let (Some(f), Some(o)) = (one(&flat, &name), one(&own, &name)) else {
                    continue;
                };
                if (f.0 - o.0).hypot(f.1 - o.1) <= 8.0 {
                    continue;
                }
                let off = (name.at.0 - f.0).hypot(name.at.1 - f.1);
                assert!(
                    off <= 4.0,
                    "{lat},{lon}: {} sits {off:.2} px off its flat anchor, the picture's \
                     (the frame's own t puts it at ({:.1}, {:.1}))",
                    name.text,
                    o.0,
                    o.1
                );
                judged += 1;
            }
        }
        assert!(
            judged >= 3,
            "only {judged} names whose anchors lie apart judged"
        );
    }

    /// Audit of 2064: a moving frame that places its names anew
    /// (`place_zooming`) holds them wholly inside the pane or wholly in
    /// the margins, as a frame at rest does.
    #[test]
    fn zooming_placement_never_crosses_the_panes_edge() {
        let mut inside = 0usize;
        let mut crossing: Vec<String> = Vec::new();
        for (w, h) in [(1000u32, 700u32), (612, 1098)] {
            for (lat, lon) in [(43.7700, 11.2550), (43.7790, 11.2410), (43.7650, 11.2700)] {
                let at = project(LatLon::from_degrees(lat, lon));
                for zm in (12_500u32..=17_500).step_by(1_000) {
                    let view = ExactView::new(at, zm, w, h);
                    let (vw, vh) = view.size();
                    let (mx, my) = (vw / 4, vh / 4);
                    let pane = Rect {
                        x0: mx as i32,
                        y0: my as i32,
                        x1: (mx + vw) as i32,
                        y1: (my + vh) as i32,
                    };
                    let mut frames = florence();
                    frames.frame(&ask(view, true, 1.0, MapTheme::Light));
                    for name in frames.drawn_names() {
                        if !name.shown || name.alpha == 0 {
                            continue;
                        }
                        let meets = name.boxes.iter().any(|b| {
                            b.x0 < pane.x1 && b.x1 > pane.x0 && b.y0 < pane.y1 && b.y1 > pane.y0
                        });
                        let within = name.boxes.iter().all(|b| {
                            b.x0 >= pane.x0 && b.y0 >= pane.y0 && b.x1 <= pane.x1 && b.y1 <= pane.y1
                        });
                        match (meets, within) {
                            (true, true) => inside += 1,
                            (true, false) => {
                                crossing.push(format!("{w}x{h} {lat},{lon} z{zm}: {}", name.text))
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        assert!(
            inside > 10,
            "only {inside} names inside the pane while zooming"
        );
        assert!(
            crossing.is_empty(),
            "{} names cross the pane's edge while zooming:\n{}",
            crossing.len(),
            crossing.join("\n")
        );
    }

    /// Audit of 2111: the rung that the pinch's moving frames run at
    /// comes from the real clock (`motion_frame` in
    /// `loquax/src/mapframe.rs#Frames::draw`). On a
    /// slow host it may be the lowest rung, on a quick host the full one.
    /// The two frames at rest after the pinch must draw the same names
    /// whatever rung the pinch ran at. The pinch holds its last view
    /// before it ends, as the pinch test above does; a gesture that holds
    /// its view places its names at any rung. Red before that rule: at
    /// rung 2 the first frame at rest drew 8 of the old zoom's names at
    /// 16x16 boxes against the quick host's 15 at 15x15.
    #[test]
    fn audit_2111_the_pinch_rung_decides_nothing_at_rest() {
        use leviculum_map::ladder::{Ladder, BUDGET_US};
        let (w, h) = (1224u32, 2197u32);
        let start = ExactView::new(
            project(LatLon::from_degrees(43.7731, 11.2560)),
            15 * MILLI,
            w,
            h,
        );
        let pinched = |z: u32| {
            let mut v = start;
            v.zoom_about(z, f64::from(w) / 2.0, f64::from(h) / 2.0);
            v
        };
        let at = |now: u64, view: ExactView, moving: bool| Ask {
            now_ms: Some(now),
            scaled_while_moving: true,
            ..ask(view, moving, 1.0, MapTheme::Light)
        };
        type Seen = (String, u8, Vec<(i32, i32)>);
        let drawn = |frames: &Frames| -> Vec<Seen> {
            let mut drawn: Vec<Seen> = frames
                .drawn_names()
                .into_iter()
                .filter(|n| n.alpha > 0)
                .map(|n| {
                    let sizes = n.boxes.iter().map(|b| (b.x1 - b.x0, b.y1 - b.y0)).collect();
                    (n.text, n.alpha, sizes)
                })
                .collect();
            drawn.sort();
            drawn
        };
        let at_rest = |rung: u8, us: u32| {
            let mut frames = florence();
            let mut now = 0u64;
            for _ in 0..40 {
                frames.frame(&at(now, start, false));
                now += 1_000;
            }
            frames.hold_rung(Some(rung));
            for z in [15_100, 15_200, 15_300, 15_400] {
                frames.frame(&at(now, pinched(z), true));
                now += 16;
            }
            for _ in 0..40 {
                frames.frame(&at(now, pinched(15_400), true));
                now += 1_000;
            }
            frames.ladder = Ladder::default();
            for pass in Pass::ALL {
                let cost = match pass {
                    Pass::Ground | Pass::Labels => us,
                    _ => 0,
                };
                frames.ladder.observe(pass, cost);
            }
            frames.frame(&at(now + 16, pinched(15_400), false));
            let first = drawn(&frames);
            frames.frame(&at(now + 32, pinched(15_400), false));
            let second = drawn(&frames);
            (first, second)
        };
        let (quick_first, quick_second) = at_rest(0, 0);
        assert!(!quick_second.is_empty(), "the view at rest shows names");
        for rung in [0u8, 1, 2] {
            let (slow_first, slow_second) = at_rest(rung, BUDGET_US);
            assert_eq!(
                slow_first, quick_first,
                "first frame at rest after a pinch at rung {rung}: slow (left), quick (right)"
            );
            assert_eq!(
                slow_second, quick_second,
                "second frame at rest after a pinch at rung {rung}: slow (left), quick (right)"
            );
        }
    }

    /// Audit of 2113: 45c684818 places names at any rung only when a
    /// moving frame repeats the last view. A pinch released straight
    /// from motion has no such frame. Its first two frames at rest must
    /// still draw the same names at the same box sizes whatever rung the
    /// pinch ran at (LV-1011): names on screen placed at another zoom
    /// than the frame's make the rest plan run the names pass.
    ///
    /// The fade alpha is not compared, not even whether it is above 0:
    /// it is exempt from "the rung decides nothing at rest". A name a
    /// fast host placed during the motion is further into its fade than
    /// the same name a slow host placed only at rest; which names are
    /// drawn, and at what size, must match on every host, how far each
    /// has faded in need not.
    #[test]
    fn audit_2113_a_pinch_released_from_motion_rests_alike_at_any_rung() {
        use leviculum_map::ladder::{Ladder, BUDGET_US};
        let (w, h) = (1224u32, 2197u32);
        let start = ExactView::new(
            project(LatLon::from_degrees(43.7731, 11.2560)),
            15 * MILLI,
            w,
            h,
        );
        let pinched = |z: u32| {
            let mut v = start;
            v.zoom_about(z, f64::from(w) / 2.0, f64::from(h) / 2.0);
            v
        };
        let at = |now: u64, view: ExactView, moving: bool| Ask {
            now_ms: Some(now),
            scaled_while_moving: true,
            ..ask(view, moving, 1.0, MapTheme::Light)
        };
        type Seen = (String, Vec<(i32, i32)>);
        // The names the frame holds, placed and leaving, at any alpha:
        // the frame skips a name at 0, and one a slow host places at
        // rest starts its fade there where a quick host's is part way in.
        let drawn = |frames: &Frames| -> Vec<Seen> {
            let sizes = |s: &mapnames::Sprite| -> Seen {
                let sizes = s.boxes.iter().map(|b| (b.x1 - b.x0, b.y1 - b.y0)).collect();
                (s.text.clone(), sizes)
            };
            let mut drawn: Vec<Seen> = frames
                .names
                .iter()
                .chain(frames.leaving.iter().map(|l| &l.sprite))
                .map(sizes)
                .collect();
            drawn.sort();
            drawn
        };
        let at_rest = |rung: u8| {
            let mut frames = florence();
            let mut now = 0u64;
            for _ in 0..40 {
                frames.frame(&at(now, start, false));
                now += 1_000;
            }
            frames.hold_rung(Some(rung));
            // Every moving frame a new zoom: no frame repeats the last view.
            for z in [15_100, 15_200, 15_300, 15_400] {
                frames.frame(&at(now, pinched(z), true));
                now += 16;
            }
            frames.ladder = Ladder::default();
            for pass in Pass::ALL {
                let cost = match pass {
                    Pass::Ground | Pass::Labels => BUDGET_US,
                    _ => 0,
                };
                frames.ladder.observe(pass, cost);
            }
            frames.frame(&at(now + 16, pinched(15_400), false));
            let first = drawn(&frames);
            // What the first frame at rest placed: the zoom it placed at
            // and the names, for the positive control below.
            let set_at = frames.set_view.map(|v| v.zoom_milli());
            let placed: Vec<String> = frames.names.iter().map(|s| s.text.clone()).collect();
            frames.frame(&at(now + 32, pinched(15_400), false));
            let second = drawn(&frames);
            (first, second, set_at, placed)
        };
        let (full_first, full_second, _, _) = at_rest(0);
        let (low_first, low_second, low_set_at, low_placed) = at_rest(2);
        // Positive control (audit of 2117): equal lists prove nothing if
        // both are empty or both the old zoom's. The first frame at rest
        // at rung 2 holds names, placed at the frame's zoom, among them
        // one only the new zoom shows.
        assert!(
            !low_placed.is_empty(),
            "the first frame at rest at rung 2 holds no name"
        );
        assert_eq!(
            low_set_at,
            Some(15_400),
            "the first frame at rest at rung 2 holds names placed at another zoom"
        );
        assert!(
            low_placed.iter().any(|t| t == "Via Fiesolana"),
            "the first frame at rest at rung 2 lacks the new zoom's \"Via Fiesolana\": {low_placed:?}"
        );
        assert_eq!(
            low_first, full_first,
            "first frame at rest after a pinch released from motion: rung 2 (left), rung 0 (right)"
        );
        assert_eq!(
            low_second, full_second,
            "second frame at rest after a pinch released from motion: rung 2 (left), rung 0 (right)"
        );
    }

    /// Audit of 2117: with the radar shown no name is placed nor drawn,
    /// so names set at another zoom before the radar came up are no
    /// reason to run the rest plan through the names pass. The first
    /// frame at rest after a pinch under the radar keeps to the budget:
    /// with the ground, the buildings and the names a full budget each,
    /// it runs the ground and not the buildings or the names.
    #[test]
    fn audit_2117_the_radar_owes_no_names_at_rest() {
        use leviculum_map::ladder::{Ladder, BUDGET_US};
        let (w, h) = (1224u32, 2197u32);
        let start = ExactView::new(
            project(LatLon::from_degrees(43.7731, 11.2560)),
            15 * MILLI,
            w,
            h,
        );
        let pinched = |z: u32| {
            let mut v = start;
            v.zoom_about(z, f64::from(w) / 2.0, f64::from(h) / 2.0);
            v
        };
        let radar = crate::ui::radar::Radar {
            centre: project(LatLon::from_degrees(43.7731, 11.2560)),
            on: None,
            step_m: 100,
            rings: vec![100, 200, 300],
            lang: crate::ui::strings::Lang::En,
        };
        let at = |now: u64, view: ExactView, moving: bool, radar| Ask {
            now_ms: Some(now),
            scaled_while_moving: true,
            radar,
            ..ask(view, moving, 1.0, MapTheme::Light)
        };
        let mut frames = florence();
        let mut now = 0u64;
        // Names set at zoom 15 while no radar shows.
        for _ in 0..40 {
            frames.frame(&at(now, start, false, None));
            now += 1_000;
        }
        assert_eq!(
            frames.set_view.map(|v| v.zoom_milli()),
            Some(15 * MILLI),
            "the names were set at the start's zoom"
        );
        // The radar comes up and the view is pinched to another zoom.
        for z in [15_100, 15_200, 15_300, 15_400] {
            frames.frame(&at(now, pinched(z), true, Some(&radar)));
            now += 16;
        }
        frames.ladder = Ladder::default();
        for pass in Pass::ALL {
            let cost = match pass {
                Pass::Ground | Pass::Buildings | Pass::Labels => BUDGET_US,
                _ => 0,
            };
            frames.ladder.observe(pass, cost);
        }
        let first = frames.frame(&at(now + 16, pinched(15_400), false, Some(&radar)));
        assert!(first.layers.has(Pass::Ground), "the ground runs");
        assert!(
            !first.layers.has(Pass::Buildings) && !first.layers.has(Pass::Labels),
            "the first frame at rest under the radar ran over the budget: {:?}",
            first.layers
        );
    }
}
