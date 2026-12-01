//! The render walk's screens, homes and moving scenes (LV-1009): what
//! `examples/render_walk.rs` draws through, held here so a test can judge
//! the table without drawing it (`tests/render_walk_over_data.rs`).

/// A screen the walk draws for: Lew's phone, a tall phone, a tablet, the
/// window, and Lew's phone turned.
#[derive(Clone, Copy, Debug)]
pub struct Size {
    pub name: &'static str,
    pub w: u32,
    pub h: u32,
    pub density_milli: u32,
}

/// Every screen the full walk draws for; the quick walk draws the first.
pub const SIZES: [Size; 5] = [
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

/// A place the walk looks at.
#[derive(Clone, Copy, Debug)]
pub struct Centre {
    pub name: &'static str,
    pub lat: f64,
    pub lon: f64,
}

/// The regions every walk home holds (`leviculum-map/fixtures`).
pub const REGIONS: [&str; 4] = [
    "firenze.lmr",
    "berlin/wide.lmr",
    "berlin/mitte.lmr",
    "frankfurt/roemer.lmr",
];

/// The desert regions every walk home holds, under the names the autoload
/// gives them (`loquax::mapload::auto_name`): regions on disk, whose
/// height packs the loader brings (1868).
pub const DESERT: [&str; 3] = [
    "morocco/merzouga.lmr",
    "morocco/chegaga.lmr",
    "morocco/bani.lmr",
];

/// The ground packs every walk home holds (1743): one z9 block each under
/// the desert centres, cut from the Morocco pilot box. No loader brings
/// ground packs yet, so they are copied in, as a hand-installed pack is.
pub const GROUND: [&str; 3] = [
    "ground-chebbi-z9.lmg",
    "ground-chegaga-z9.lmg",
    "ground-bani-z9.lmg",
];

/// What the fingers do each frame of a [`Scene`].
#[derive(Clone, Copy, Debug)]
pub enum Motion {
    /// A drag of this many screen pixels a frame, the view moving east.
    Pan(i32),
    /// A pinch out a quarter step a frame to the world at its smallest,
    /// then back in to the start's zoom: about the screen's middle, or,
    /// `thumb`, about the point a third of the screen in from the top
    /// left (order 1818).
    PinchOutIn { thumb: bool },
}

/// A gesture of the walk: its name, where and at which zoom it starts,
/// how many frames it may take, and what the fingers do.
#[derive(Clone, Copy, Debug)]
pub struct Scene {
    pub name: &'static str,
    pub centre: Centre,
    pub zoom_milli: u32,
    pub steps: usize,
    pub motion: Motion,
}

/// West of Berlin's regions by 500 screen pixels at z13: the middle of
/// `berlin/wide.lmr` (13.37 to 13.45 E, 466 px wide there) lies 500 px
/// east, so a drag of 24 frames of 40 px carries its box across the
/// screen, from 460 px right of the middle to 460 px left (order 2238:
/// from Berlin's centre the drag left the box after 17 frames).
const BERLIN_WEST: Centre = Centre {
    name: "berlin-west",
    lat: 52.52,
    lon: 13.3242,
};

/// West of `morocco/bani.lmr` by 500 screen pixels at z12: the region's
/// middle (6.7676 W, its box 512 px wide there) lies 500 px east, so the
/// drag carries the box across the screen as over Berlin.
const BANI_WEST: Centre = Centre {
    name: "bani-west",
    lat: 29.7643,
    lon: -6.9393,
};

/// Erg Chebbi, the middle of `morocco/merzouga.lmr` (zooms 10 to 14):
/// at z12 the ground under the middle and under the thumb's focus, a
/// third in from the top left, lies in that region's box on every
/// screen, and a pinch keeps it under its focus (order 2238: over
/// Germany no region was under the pinch).
const ERG_CHEBBI: Centre = Centre {
    name: "erg-chebbi",
    lat: 31.2034,
    lon: -4.0430,
};

/// The gestures whose frames must stay over the homes' regions while
/// they move (LV-1009, orders 2238 and 2240). What
/// `tests/render_walk_over_data.rs` checks, from this table and the
/// fixtures' boxes without drawing: at every frame whose data zoom
/// reaches z10, the shallowest any fixture region is drawn at, the
/// boxes of the regions drawn there cover at least `map_content`'s share
/// of the screen. A ground pack counts for nothing on its own, as the
/// renderer lays ground only inside a region's pass. Not checked: the
/// pinches' frames below z10, where no region is drawn anywhere and the
/// world's outline is the frame, and on the tablet the two at about
/// z9.5 where Merzouga's box covers less than that share. A blank
/// moving frame among the checked ones is the renderer's fault, not the
/// scene's; among the others the scene does not decide it.
pub const OVER_DATA: [Scene; 4] = [
    // Over the Bani escarpment's relief (1868): its region on disk, its
    // pack brought by the loader; across the seams at z12, 40 px a
    // frame east, 24 frames, the region crossing the screen.
    Scene {
        name: "bani-pan-seam",
        centre: BANI_WEST,
        zoom_milli: 12_000,
        steps: 24,
        motion: Motion::Pan(40),
    },
    // Across tile seams at z13 over Berlin's region: 40 px a frame east,
    // 24 frames, three seams, the region crossing the screen.
    Scene {
        name: "pan-seam",
        centre: BERLIN_WEST,
        zoom_milli: 13_000,
        steps: 24,
        motion: Motion::Pan(40),
    },
    // Pinched out from z12 over Erg Chebbi to the world at its smallest,
    // a quarter step a frame, then back in to z12.
    Scene {
        name: "pinch-out-in",
        centre: ERG_CHEBBI,
        zoom_milli: 12_000,
        steps: 120,
        motion: Motion::PinchOutIn { thumb: false },
    },
    // The same pinch about a thumb's off-centre focus (order 1818): the
    // ground under the focus must stay under it through the whole
    // handover, where the Mercator rule lost Morocco to Spain.
    Scene {
        name: "pinch-at-thumb",
        centre: ERG_CHEBBI,
        zoom_milli: 12_000,
        steps: 120,
        motion: Motion::PinchOutIn { thumb: true },
    },
];
