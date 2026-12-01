//! The render walk's screens, homes and moving scenes (LV-1009): what
//! `examples/render_walk.rs` draws through, held here so a test can judge
//! the table without drawing it (`tests/render_walk_over_data.rs`).

use std::path::Path;

use leviculum_map::mercator::{project, LatLon};
use leviculum_map::region::Region;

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

/// The places the walk's ladders look at, the full walk all of them.
pub const CENTRES: [Centre; 10] = [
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

/// A fixture region's box in world units and the shallowest zoom it is
/// drawn at.
#[derive(Clone, Debug)]
pub struct RegionBox {
    pub name: String,
    pub west: f64,
    pub north: f64,
    pub east: f64,
    pub south: f64,
    pub from_zoom: u8,
}

impl RegionBox {
    /// Whether the box overlaps the rectangle `west`..`east`, `north`..`south`.
    pub fn meets(&self, west: f64, north: f64, east: f64, south: f64) -> bool {
        self.west < east && self.east > west && self.north < south && self.south > north
    }

    /// Whether the box holds the world point (`x`, `y`) inside its edges.
    pub fn holds(&self, x: f64, y: f64) -> bool {
        self.west < x && x < self.east && self.north < y && y < self.south
    }
}

/// The boxes of every region a walk home holds ([`REGIONS`], [`DESERT`]),
/// read from the fixtures directory `fixtures`.
pub fn region_boxes(fixtures: &Path) -> Result<Vec<RegionBox>, String> {
    let mut out = Vec::new();
    for name in REGIONS.iter().chain(DESERT.iter()) {
        let path = fixtures.join(name);
        let file = std::fs::File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let region = Region::open(file).map_err(|e| format!("{}: {e:?}", path.display()))?;
        let h = *region.header();
        let nw = project(LatLon {
            lat_e7: h.bounds.north,
            lon_e7: h.bounds.west,
        });
        let se = project(LatLon {
            lat_e7: h.bounds.south,
            lon_e7: h.bounds.east,
        });
        out.push(RegionBox {
            name: (*name).to_string(),
            west: f64::from(nw.x),
            north: f64::from(nw.y),
            east: f64::from(se.x),
            south: f64::from(se.y),
            from_zoom: h.min_zoom,
        });
    }
    Ok(out)
}

/// The share of the box `west`..`east`, `north`..`south` that the union
/// of `boxes` covers, exact: the boxes' edges cut the screen into cells,
/// each wholly in a box or out of all.
pub fn union_share(boxes: &[&RegionBox], west: f64, north: f64, east: f64, south: f64) -> f64 {
    let mut xs = vec![west, east];
    let mut ys = vec![north, south];
    for d in boxes {
        xs.extend([d.west.clamp(west, east), d.east.clamp(west, east)]);
        ys.extend([d.north.clamp(north, south), d.south.clamp(north, south)]);
    }
    xs.sort_by(f64::total_cmp);
    ys.sort_by(f64::total_cmp);
    let mut area = 0.0;
    for x in xs.windows(2) {
        for y in ys.windows(2) {
            let (mx, my) = ((x[0] + x[1]) / 2.0, (y[0] + y[1]) / 2.0);
            if boxes.iter().any(|d| d.holds(mx, my)) {
                area += (x[1] - x[0]) * (y[1] - y[0]);
            }
        }
    }
    area / ((east - west) * (south - north))
}

/// Per cent of the screen the region boxes in view cover at most on a
/// rung in [`LEFT_OUT`] (order 2241): twice `map_content`'s share. It no
/// longer decides which rungs are walked, the pinned list does (order
/// 2253); it is the check on that list, and a listed rung whose boxes grow
/// past it has fixture now and comes off the list.
pub const RUNG_MIN_PCT: f64 = 2.0;

/// The ladder rungs the walk leaves out, `size place zoom`: exactly the 27
/// that failed `map_content` before order 2249 for want of fixture, their
/// region a speck on the screen (LV-1009). A rung whose region boxes cover
/// under [`RUNG_MIN_PCT`] but that drew enough content anyway (the
/// florence z10 rungs up to 17.8 per cent, order 2253) is not listed and
/// is walked.
pub const LEFT_OUT: [&str; 27] = [
    "1224x2197 berlin 10",
    "1224x2197 berlin 11",
    "1224x2197 florence 11",
    "1224x2197 florence 12",
    "1224x2197 florence 13",
    "1224x2197 florence 14",
    "1080x2400 berlin 10",
    "1080x2400 berlin 11",
    "1080x2400 florence 11",
    "1080x2400 florence 12",
    "1080x2400 florence 13",
    "1080x2400 florence 14",
    "1600x2560 berlin 10",
    "1600x2560 berlin 11",
    "1600x2560 florence 11",
    "1600x2560 florence 12",
    "1600x2560 florence 13",
    "1600x2560 florence 14",
    "900x560 berlin 10",
    "900x560 florence 10",
    "900x560 florence 11",
    "900x560 florence 12",
    "2197x1224 berlin 11",
    "2197x1224 florence 11",
    "2197x1224 florence 12",
    "2197x1224 florence 13",
    "2197x1224 florence 14",
];

/// The zooms of a ladder from the world at its smallest, `floor`, to
/// `top`: the floor and every whole zoom above it; the quick walk keeps
/// the floor and z4, z6 and so on to z16.
pub fn ladder_zooms(floor: u32, top: u32, quick: bool) -> Vec<u32> {
    let mut zooms = vec![floor];
    let mut z = floor.div_ceil(1000) * 1000;
    if z == floor {
        z += 1000;
    }
    while z <= top {
        zooms.push(z);
        z += 1000;
    }
    if quick {
        zooms.retain(|&z| z == floor || [4, 6, 8, 10, 12, 14, 16].contains(&(z / 1000)));
    }
    zooms
}

/// The per cent of `size`'s screen (the view, not the frame's margins)
/// at `centre` and `zoom_milli` that the boxes meeting it cover, or `None`
/// when none meets it. A region whose box meets the screen holds tiles in
/// view at its own zooms, as `render_walk::Ground` counts them, drawn at
/// the rung's zoom or not.
pub fn rung_share(size: Size, centre: Centre, zoom_milli: u32, boxes: &[RegionBox]) -> Option<f64> {
    let at = project(LatLon::from_degrees(centre.lat, centre.lon));
    let unit = (24.0 - f64::from(zoom_milli) / 1000.0).exp2();
    let (hw, hh) = (
        f64::from(size.w) / 2.0 * unit,
        f64::from(size.h) / 2.0 * unit,
    );
    let (west, east) = (f64::from(at.x) - hw, f64::from(at.x) + hw);
    let (north, south) = (f64::from(at.y) - hh, f64::from(at.y) + hh);
    let seen: Vec<&RegionBox> = boxes
        .iter()
        .filter(|d| d.meets(west, north, east, south))
        .collect();
    match seen.is_empty() {
        true => None,
        false => Some(union_share(&seen, west, north, east, south) * 100.0),
    }
}

/// The share by which the walk leaves the ladder rung at `zoom_milli` out
/// (LV-1009, orders 2241 and 2253), or `None` when it walks it: a whole
/// zoom rung named in [`LEFT_OUT`] is left out, any other is walked. The
/// share is what its boxes in view ([`rung_share`]) cover, 0 when none
/// meets the screen.
pub fn rung_left_out(
    size: Size,
    centre: Centre,
    zoom_milli: u32,
    boxes: &[RegionBox],
) -> Option<f64> {
    if !zoom_milli.is_multiple_of(1000) {
        return None;
    }
    let rung = format!("{} {} {}", size.name, centre.name, zoom_milli / 1000);
    if !LEFT_OUT.contains(&rung.as_str()) {
        return None;
    }
    Some(rung_share(size, centre, zoom_milli, boxes).unwrap_or(0.0))
}
