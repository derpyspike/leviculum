//! The globe hides its far side and stands on its own ground (1762).
//!
//! Lew's phone test of the globe build (2026-11-12) found the back of the
//! world drawn through the front, the space around the sphere painted in
//! the sea's colour, and, in the handover to Mercator over the southern
//! Indian Ocean, the sea filled as land. The 1710 goldens all faced the
//! front, so none of this showed. These tests hold the mechanism, not a
//! picture: a ring wholly behind the horizon adds no pixel, a ring across
//! it is cut there, what lies off the sphere is ground and not sea, and
//! the view of the second screenshot keeps its sea blue.

use embedded_graphics::pixelcolor::raw::{RawData, RawU16};
use embedded_graphics::pixelcolor::Rgb565;
use leviculum_map::blend::Blend;
use leviculum_map::mercator::{project, LatLon, World as Point};
use leviculum_map::outline::{self, World};
use leviculum_mapfill::frame::Frame;
use leviculum_mapfill::style::{MapTheme, Style};

const THEME: MapTheme = Style::SCREEN.theme;

/// A colour as the frame holds it: Rgb565, big-endian.
fn raw(c: Rgb565) -> u16 {
    RawU16::from(c).into_inner().to_be()
}

fn land() -> u16 {
    raw(THEME.palette().background)
}

fn sea() -> u16 {
    raw(outline::water(THEME))
}

/// The world view of `world` through `blend`, Rgb565 without smoothing,
/// so a pixel is one colour exactly.
fn picture(world: &World, blend: &Blend) -> Vec<u16> {
    let (w, h) = blend.size();
    let mut fb = vec![0u16; (w * h) as usize];
    let mut frame = Frame::new(&mut fb, w, h).expect("frame");
    let Ok(_) = outline::draw_world_view(
        world,
        blend,
        leviculum_map::draw::Ink::Colour,
        THEME,
        &mut frame,
    );
    fb
}

/// A longitude past 180° is taken round the world, so a test ring's
/// edge from 160° to 200° crosses the antimeridian, not the front.
fn at(lat: f64, lon: f64) -> Point {
    let lon = if lon > 180.0 { lon - 360.0 } else { lon };
    project(LatLon::from_degrees(lat, lon))
}

/// The pixel `p` lands on, when it lands in the frame.
fn pixel(fb: &[u16], blend: &Blend, p: Point) -> Option<u16> {
    let (w, h) = blend.size();
    let (x, y) = blend.to_screen(p);
    if x < 0.0 || y < 0.0 || x >= f64::from(w) || y >= f64::from(h) {
        return None;
    }
    Some(fb[(y as usize) * (w as usize) + x as usize])
}

/// A one-ring table of 16-bit coordinates: the polygon through
/// `corners` (latitude, longitude), each edge cut into `steps` pieces so
/// the ring bends with the projection as the coasts do.
fn one_ring(corners: &[(f64, f64)], steps: u32) -> Vec<u8> {
    const BITS: u32 = 16;
    let mut pts: Vec<(u32, u32)> = Vec::new();
    for (i, &(la, lo)) in corners.iter().enumerate() {
        let (lb, ob) = corners[(i + 1) % corners.len()];
        for s in 0..steps {
            let f = f64::from(s) / f64::from(steps);
            let p = at(la + (lb - la) * f, lo + (ob - lo) * f);
            pts.push((p.x >> (32 - BITS), p.y >> (32 - BITS)));
        }
    }
    let varint = |out: &mut Vec<u8>, mut v: u32| loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        match v {
            0 => {
                out.push(b);
                break;
            }
            _ => out.push(b | 0x80),
        }
    };
    // Deltas zigzagged, BITS + 1 bits each, least significant first.
    let width = BITS + 1;
    let mut bits: Vec<bool> = Vec::new();
    for pair in pts.windows(2) {
        for (a, b) in [(pair[0].0, pair[1].0), (pair[0].1, pair[1].1)] {
            let d = i64::from(b) - i64::from(a);
            assert!(
                d.abs() < 1 << (BITS - 1),
                "a step too long for the test table"
            );
            let z = ((d << 1) ^ (d >> 63)) as u32;
            for i in 0..width {
                bits.push(z >> i & 1 == 1);
            }
        }
    }
    let mut deltas = vec![0u8; bits.len().div_ceil(8)];
    for (i, b) in bits.iter().enumerate() {
        if *b {
            deltas[i / 8] |= 1 << (i % 8);
        }
    }
    let (x0, y0) = pts[0];
    let west = pts.iter().map(|p| p.0).min().unwrap_or(0);
    let east = pts.iter().map(|p| p.0).max().unwrap_or(0);
    let north = pts.iter().map(|p| p.1).min().unwrap_or(0);
    let south = pts.iter().map(|p| p.1).max().unwrap_or(0);
    let mut t = b"LWO2".to_vec();
    t.push(BITS as u8);
    varint(&mut t, 1);
    varint(&mut t, (pts.len() as u32) << 1);
    varint(&mut t, deltas.len() as u32);
    for v in [x0, y0, x0 - west, y0 - north, east - x0, south - y0] {
        varint(&mut t, v);
    }
    t.push(width as u8);
    t.extend_from_slice(&deltas);
    t
}

fn land_only(table: &[u8]) -> World<'_> {
    World {
        land: table,
        lakes: &[],
        rivers: &[],
        ice: &[],
        shelves: &[],
        borders: &[],
        disputed: &[],
    }
}

/// The test table reads back as one ring.
#[test]
fn the_test_table_reads_back() {
    let t = one_ring(
        &[(10.0, 10.0), (10.0, 20.0), (-10.0, 20.0), (-10.0, 10.0)],
        4,
    );
    let rings: Vec<_> = outline::rings(&t).collect();
    assert_eq!(rings.len(), 1);
    let pts: Vec<_> = rings[0].points().collect();
    assert_eq!(pts.len(), 16);
    let first = at(10.0, 10.0);
    assert_eq!(pts[0], (first.x >> 16, first.y >> 16));
    let p8 = at(-10.0, 20.0);
    assert_eq!(pts[8], (p8.x >> 16, p8.y >> 16));
}

/// A ring wholly on the far side draws nothing: at the world (`t = 0`)
/// and in the handover. Before 1762 its points were pushed onto the
/// limb, so a ring round the antipode filled the whole disk, and in the
/// handover the Mercator term spread them across the screen.
#[test]
fn a_ring_behind_the_horizon_draws_nothing() {
    // Round the antipode of 0 N 20 W, and a smaller one off to its side.
    let tables = [
        one_ring(
            &[(15.0, 135.0), (15.0, 179.0), (-15.0, 179.0), (-15.0, 135.0)],
            16,
        ),
        one_ring(
            &[(30.0, 100.0), (30.0, 120.0), (10.0, 120.0), (10.0, 100.0)],
            8,
        ),
    ];
    for (i, table) in tables.iter().enumerate() {
        for zoom in [1.0, 2.0, 3.0, 3.5, 4.5] {
            let blend = Blend::new(at(0.0, -20.0), zoom, 480, 320);
            let fb = picture(&land_only(table), &blend);
            let n = fb.iter().filter(|&&p| p == land()).count();
            assert_eq!(
                n, 0,
                "ring {i} at z{zoom}: {n} land pixels from behind the horizon"
            );
        }
    }
}

/// A ring across the horizon keeps its near part, cut at the limb: the
/// near inside is land, the near outside sea, nothing of it beyond the
/// limb at `t = 0`.
#[test]
fn a_ring_across_the_horizon_is_cut_at_the_limb() {
    let table = one_ring(
        &[(20.0, 70.0), (20.0, 130.0), (-20.0, 130.0), (-20.0, 70.0)],
        16,
    );
    for zoom in [1.0, 2.0, 3.0, 3.5] {
        let blend = Blend::new(at(0.0, 0.0), zoom, 480, 320);
        let fb = picture(&land_only(&table), &blend);
        for (lat, lon, want) in [(0.0, 80.0, true), (10.0, 85.0, true), (0.0, 60.0, false)] {
            if let Some(p) = pixel(&fb, &blend, at(lat, lon)) {
                assert_eq!(
                    p == land(),
                    want,
                    "z{zoom} {lat}/{lon}: land {}",
                    p == land()
                );
            }
        }
        if blend.t() == 0.0 {
            let (w, h) = blend.size();
            let (cx, cy) = (f64::from(w) / 2.0, f64::from(h) / 2.0);
            let r = 256.0 * zoom.exp2() / std::f64::consts::TAU;
            for y in 0..h {
                for x in 0..w {
                    let d = (f64::from(x) + 0.5 - cx).hypot(f64::from(y) + 0.5 - cy);
                    if d > r + 1.5 {
                        let p = fb[(y * w + x) as usize];
                        assert_ne!(p, land(), "z{zoom} land beyond the limb at ({x}, {y})");
                    }
                }
            }
        }
    }
}

/// The sphere stands on ground that is not sea: off the limb no pixel
/// has the sea's colour, on it the sea is sea.
#[test]
fn the_globe_stands_on_ground_not_on_sea() {
    for (lat, lon) in [(50.0, 10.0), (-40.0, 75.0), (0.0, -150.0)] {
        let blend = Blend::new(at(lat, lon), 1.0, 480, 320);
        let fb = picture(&outline::WORLD, &blend);
        for (x, y) in [
            (0u32, 0u32),
            (479, 0),
            (0, 319),
            (479, 319),
            (5, 160),
            (474, 160),
        ] {
            let p = fb[(y * 480 + x) as usize];
            assert_ne!(p, sea(), "{lat}/{lon}: ({x}, {y}) off the globe is sea");
        }
    }
    // Mid-Atlantic, facing.
    let blend = Blend::new(at(20.0, -30.0), 1.0, 480, 320);
    let fb = picture(&outline::WORLD, &blend);
    assert_eq!(pixel(&fb, &blend, at(25.0, -40.0)), Some(sea()));
}

/// Lew's second screenshot (2026-11-12 22:21): from the globe over the
/// southern Indian Ocean, centre about 40 S 75 E, in the handover. The
/// sea between Africa and Australia was filled in the land's colour with
/// lens-shaped slivers, and a wedge spanned from Kerguelen to Antarctica.
/// Sea points stay sea, land points land, at every zoom of the handover,
/// at the phone's portrait size and at 480 x 320.
#[test]
fn the_southern_indian_ocean_stays_sea_through_the_handover() {
    let sea_points = [
        (-42.0, 75.0),
        (-30.0, 85.0),
        (-45.0, 95.0),
        (-25.0, 65.0),
        (-50.0, 110.0),
        (-35.0, 100.0),
        (-20.0, 90.0),
        (-58.0, 70.0),
        (-60.0, 90.0),
        (-62.0, 40.0),
    ];
    let land_points = [(-25.0, 25.0), (-25.0, 135.0), (-20.0, 46.5)];
    let mut bad = Vec::new();
    for (w, h) in [(1224u32, 2100u32), (480, 320)] {
        for zoom in [1.0, 2.0, 2.5, 3.0, 3.5, 4.0, 4.5] {
            let blend = Blend::new(at(-40.0, 75.0), zoom, w, h);
            let fb = picture(&outline::WORLD, &blend);
            for &(lat, lon) in &sea_points {
                if !blend.facing(at(lat, lon)) {
                    continue;
                }
                if let Some(p) = pixel(&fb, &blend, at(lat, lon)) {
                    if p != sea() {
                        bad.push(format!("{w}x{h} z{zoom} sea {lat}/{lon}"));
                    }
                }
            }
            for &(lat, lon) in &land_points {
                if !blend.facing(at(lat, lon)) {
                    continue;
                }
                if let Some(p) = pixel(&fb, &blend, at(lat, lon)) {
                    if p != land() {
                        bad.push(format!("{w}x{h} z{zoom} land {lat}/{lon}"));
                    }
                }
            }
        }
    }
    assert!(bad.is_empty(), "wrong fills:\n{}", bad.join("\n"));
}

/// Near the south pole Antarctica is whole: across the meridian the
/// projection is cut on (the view's far meridian, which near a pole is
/// on the near side) it is neither torn nor cancelled by a second copy,
/// and the sea north of it stays sea.
#[test]
fn near_the_pole_antarctica_is_whole() {
    let mut bad = Vec::new();
    for zoom in [1.0, 2.0, 2.5, 3.0] {
        let blend = Blend::new(at(-70.0, 0.0), zoom, 480, 320);
        let fb = picture(&outline::WORLD, &blend);
        for (lat, lon) in [
            (-80.0, 180.0),
            (-80.0, 170.0),
            (-80.0, -170.0),
            (-82.0, 90.0),
            (-75.0, 0.0),
            (-88.0, 0.0),
            (-87.0, 120.0),
        ] {
            if let Some(p) = pixel(&fb, &blend, at(lat, lon)) {
                if p == sea() {
                    bad.push(format!("z{zoom} {lat}/{lon} is sea"));
                }
            }
        }
        for (lat, lon) in [(-60.0, 0.0), (-55.0, -30.0)] {
            if let Some(p) = pixel(&fb, &blend, at(lat, lon)) {
                if p != sea() {
                    bad.push(format!("z{zoom} {lat}/{lon} is not sea"));
                }
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// A ring across the meridian the projection is cut on (the far side of
/// the view, 170 W here, on the near side past the pole) is filled once: before
/// 1762 the drawer added a second copy a turn over, which on the
/// periodic globe lay exactly on the first and the even-odd fill
/// cancelled both.
#[test]
fn a_ring_across_the_far_meridian_is_filled_once() {
    let table = one_ring(
        &[
            (-74.0, -178.0),
            (-74.0, -160.0),
            (-80.0, -160.0),
            (-80.0, -178.0),
        ],
        16,
    );
    for zoom in [1.0, 2.0, 3.0] {
        let blend = Blend::new(at(-70.0, 10.0), zoom, 480, 320);
        let fb = picture(&land_only(&table), &blend);
        for (lat, lon) in [(-77.0, -175.0), (-77.0, -170.0), (-77.0, -165.0)] {
            if let Some(p) = pixel(&fb, &blend, at(lat, lon)) {
                assert_eq!(p, land(), "z{zoom} {lat}/{lon} not land");
            }
        }
    }
}

/// A world view names what a world map names (1762): Lew's globe on the
/// phone showed Lagos, Chengdu, Bangkok and Casey Station in large type,
/// and in the handover over the southern Indian Ocean Mirny, Casey,
/// Dumont-d'Urville, McMurdo and Esperanza. While the blend holds, only
/// countries and seas are named, and from the middle of the handover on
/// the largest cities as well; never a town, a village or a station.
#[test]
fn a_world_view_names_countries_and_seas_not_stations() {
    use leviculum_map::labels::LabelKind;
    let mut bad = Vec::new();
    for (lat, lon) in [(10.0, 20.0), (-40.0, 75.0), (-70.0, 100.0), (50.0, 10.0)] {
        for zoom in [1.0, 2.0, 2.5, 3.0, 3.5, 4.0, 4.5] {
            let blend = Blend::new(at(lat, lon), zoom, 1224, 2100);
            if blend.t() >= 1.0 {
                continue;
            }
            let mut out = Vec::new();
            outline::names_view(outline::NAMES_50M, &blend, &mut out);
            for l in &out {
                let ok = match l.kind {
                    LabelKind::Country | LabelKind::Sea => true,
                    LabelKind::City => blend.t() >= 0.5,
                    _ => false,
                };
                if !ok {
                    bad.push(format!(
                        "{lat}/{lon} z{zoom} t{:.2}: {:?} {}",
                        blend.t(),
                        l.kind,
                        l.text
                    ));
                }
            }
        }
    }
    bad.dedup();
    assert!(
        bad.is_empty(),
        "{} names below the world view's cut, the first:\n{}",
        bad.len(),
        bad.iter().take(20).cloned().collect::<Vec<_>>().join("\n")
    );
}

/// A drag turns the globe (1762): the centre moves along the great
/// circle the drag points, by the drag's length over the globe's radius
/// at the centre (the grabbed middle follows the finger), north stays
/// up, and the latitude stops at Mercator's edge instead of flipping
/// over the pole. Before 1762 a drag was a Mercator pan, whose latitude
/// step grows with the Mercator stretch, and the view's own hold pinned
/// a world view's centre to the equator.
#[test]
fn a_drag_turns_the_globe_by_the_arcball_amount() {
    use leviculum_map::mercator::unproject;
    let deg = |p: Point| {
        let l = unproject(p);
        (f64::from(l.lat_e7) * 1e-7, f64::from(l.lon_e7) * 1e-7)
    };
    for (lat, lon) in [(0.0, 0.0), (40.0, 10.0), (-30.0, 150.0)] {
        let blend = Blend::new(at(lat, lon), 2.0, 1224, 2100);
        assert_eq!(blend.t(), 0.0);
        let r = blend.radius();
        // Straight up the screen by 0.8 of the radius: north by 0.8 rad.
        let up = blend.turned(0.0, -0.8 * r);
        let (la, lo) = deg(up);
        let want = (lat + 0.8f64.to_degrees()).min(85.05);
        assert!((la - want).abs() < 0.01, "{lat}/{lon} up: {la} want {want}");
        assert!((lo - lon).abs() < 1e-6, "{lat}/{lon} up: lon {lo}");
        // East along the equator from 0/0 by half the radius.
        if lat == 0.0 {
            let (la, lo) = deg(blend.turned(0.5 * r, 0.0));
            assert!(la.abs() < 1e-6 && (lo - 0.5f64.to_degrees()).abs() < 1e-6);
        }
        // The drag's length is the arc, any direction.
        let p = blend.turned(0.3 * r, 0.4 * r);
        let (la2, lo2) = deg(p);
        let (a, b) = (lat.to_radians(), la2.to_radians());
        let dl = (lo2 - lon).to_radians();
        let arc = (a.sin() * b.sin() + a.cos() * b.cos() * dl.cos())
            .clamp(-1.0, 1.0)
            .acos();
        assert!((arc - 0.5).abs() < 1e-6, "{lat}/{lon}: arc {arc}");
        // The turned view's centre is the screen's middle.
        let next = Blend::new(p, 2.0, 1224, 2100);
        let (x, y) = next.to_screen(p);
        assert!((x - 612.0).abs() < 1e-6 && (y - 1050.0).abs() < 1e-6);
    }
    // Over the pole it stops at Mercator's edge, north still up.
    let blend = Blend::new(at(70.0, 10.0), 2.0, 1224, 2100);
    let (la, lo) = deg(blend.turned(0.0, -blend.radius()));
    assert!(
        (la - 85.05).abs() < 0.01 && (lo - 10.0).abs() < 1e-6,
        "{la}/{lo}"
    );
}

/// 1799 item 0 (after 1762 point 7): the projection is a pure sphere as
/// long as any part of the limb is inside the view or within a margin of
/// it. The blend toward Mercator starts only once the limb is well
/// outside the view on all sides AND the short side shows about a
/// country (all of Germany, ~900 km, is still the sphere or the very
/// start of the blend), and close to the ground the view is Mercator
/// exactly. Start and end follow the limb and the visible ground, never
/// bare zoom numbers: the same rule must hold at every frame size.
#[test]
fn the_sphere_holds_while_the_limb_is_near_the_view() {
    let centre = at(55.0, 20.0);
    // Phone portrait and landscape, a desktop window, the M9's frame.
    for (w, h) in [(1224u32, 2197u32), (2197, 1224), (1860, 1024), (320, 240)] {
        let half_diag = f64::from(w).hypot(f64::from(h)) / 2.0;
        let short = f64::from(w.min(h));
        let mut blending = false;
        let mut z = 0.0;
        while z < 14.0 {
            let b = Blend::new(centre, z, w, h);
            // The pure sphere's limb radius at this zoom, pixels.
            let r0 = 256.0 * z.exp2() / core::f64::consts::TAU;
            // Ground across the short side on the pure sphere, km.
            let ground = 2.0 * (short / (2.0 * r0)).min(1.0).asin() * 6371.0;
            if r0 <= 1.5 * half_diag {
                assert_eq!(b.t(), 0.0, "{w}x{h} z{z}: limb near the view, t > 0");
            }
            if ground > 950.0 {
                assert_eq!(b.t(), 0.0, "{w}x{h} z{z}: {ground:.0} km across, t > 0");
            }
            if ground < 150.0 {
                assert_eq!(b.t(), 1.0, "{w}x{h} z{z}: {ground:.0} km across, t < 1");
            }
            blending |= b.t() > 0.0 && b.t() < 1.0;
            z += 0.125;
        }
        assert!(blending, "{w}x{h}: the handover never happens");
    }
}

/// Lew's screenshot of 2026-11-13 (`2026-11-13-globe-polar-tile.png`,
/// order 1799): above the north pole a straight-edged quad of sea colour
/// stuck out of the globe's round limb — Mercator's polar cap, blended
/// in while the limb was still on the screen. At a view like the
/// screenshot's (centre 55 N 20 E, the disk wider than the screen)
/// nothing may be drawn outside the globe's disk but the space ground,
/// at the south pole as at the north.
#[test]
fn nothing_sticks_out_of_the_disk_while_the_limb_is_in_view() {
    for lat in [55.0, -55.0] {
        // The phone's map pane; the disk wider than the screen, its top
        // and bottom inside the view as in the picture.
        let (w, h) = (1224u32, 2197u32);
        let blend = Blend::new(at(lat, 20.0), 4.28, w, h);
        let fb = picture(&outline::WORLD, &blend);
        let space = raw(outline::space(THEME));
        let r = blend.radius();
        let (cx, cy) = (f64::from(w) / 2.0, f64::from(h) / 2.0);
        let mut out = 0usize;
        for y in 0..h {
            for x in 0..w {
                let d = (f64::from(x) + 0.5 - cx).hypot(f64::from(y) + 0.5 - cy);
                if d > r + 2.0 && fb[(y * w + x) as usize] != space {
                    out += 1;
                }
            }
        }
        assert_eq!(out, 0, "{lat} N: {out} pixels drawn outside the disk");
    }
}

/// Order 2058, Lew's whole earth on his store of 2026-11-24: a jagged area
/// ring near the horizon is cut to its near part, never filled round the
/// disk. The ring is a forest edge in Mozambique (about 33 E, 19 S), ring
/// 164 of tile z4 9/8 in `auto-0_0_1799999999_850511288-z1-4.lmr`, its
/// points as the region painter grounds them, seen from 60 N 90 E at the
/// globe's floor: 10 of its 79 points face the eye and it crosses the
/// horizon several times. `globe_ring` joins each exit to the next entry
/// by a limb arc in the ring's one overall sense; where an entry lies
/// behind its exit in that sense the arc goes nearly all the way round,
/// and the path came out twice the disk's area. Filled non-zero, as a
/// region's areas are, that paints the forest's colour over the whole
/// globe: the land drawn first vanished under it in the walk's picture.
/// The ring spans about 3 by 4 degrees, so its near part is a sliver:
/// every ring out of the cut stays under a hundredth of the disk.
#[test]
#[ignore = "order 2058: red until the fix order; run with --ignored"]
fn a_jagged_ring_at_the_horizon_is_not_filled_round_the_disk() {
    const JAGGED: [(u32, u32); 79] = [
        (2535456768, 2403377536),
        (2539126784, 2403377536),
        (2544893952, 2399183232),
        (2544369664, 2397610368),
        (2541748224, 2400231808),
        (2537553920, 2398658944),
        (2537553920, 2400756096),
        (2535981056, 2401804672),
        (2534408192, 2397086080),
        (2535456768, 2390794624),
        (2537553920, 2388173184),
        (2537029632, 2377163136),
        (2539651072, 2373493120),
        (2539126784, 2371920256),
        (2537029632, 2372444544),
        (2537029632, 2370347392),
        (2539651072, 2369823104),
        (2538602496, 2367201664),
        (2542272512, 2360910208),
        (2543845376, 2360385920),
        (2543321088, 2376638848),
        (2538602496, 2378211712),
        (2540699648, 2378736000),
        (2541223936, 2382406016),
        (2542796800, 2379260288),
        (2543845376, 2379784576),
        (2544893952, 2382930304),
        (2546991104, 2380308864),
        (2548563968, 2382406016),
        (2548563968, 2379784576),
        (2551185408, 2380833152),
        (2550661120, 2376114560),
        (2546466816, 2374541696),
        (2545942528, 2372444544),
        (2551185408, 2371920256),
        (2554331136, 2375065984),
        (2555379712, 2374017408),
        (2555904000, 2372968832),
        (2552758272, 2370347392),
        (2553282560, 2368250240),
        (2555379712, 2368250240),
        (2552758272, 2364055936),
        (2554331136, 2362483072),
        (2559049728, 2361434496),
        (2561671168, 2364580224),
        (2564292608, 2362483072),
        (2564816896, 2366677376),
        (2561671168, 2369823104),
        (2563768320, 2369298816),
        (2564292608, 2371920256),
        (2566389760, 2365628800),
        (2572681216, 2366153088),
        (2574254080, 2368250240),
        (2572681216, 2374541696),
        (2567962624, 2381357440),
        (2562719744, 2382406016),
        (2556952576, 2378736000),
        (2552233984, 2381357440),
        (2555379712, 2384503168),
        (2554855424, 2388697472),
        (2557476864, 2389746048),
        (2554331136, 2392367488),
        (2554331136, 2394464640),
        (2556428288, 2394988928),
        (2556428288, 2397610368),
        (2552233984, 2400756096),
        (2551185408, 2405474688),
        (2548039680, 2405474688),
        (2548563968, 2408620416),
        (2541748224, 2410193280),
        (2538078208, 2407571840),
        (2539651072, 2413863296),
        (2534932480, 2414911872),
        (2533359616, 2412290432),
        (2536505344, 2411766144),
        (2537553920, 2409668992),
        (2535981056, 2408620416),
        (2538078208, 2407047552),
        (2537553920, 2404426112),
    ];
    let blend = Blend::new(at(60.0, 90.0), 3.888, 1206, 1206);
    let ring: Vec<Point> = JAGGED.iter().map(|&(x, y)| Point { x, y }).collect();
    let facing = ring.iter().filter(|&&p| blend.facing(p)).count();
    assert!(
        facing > 0 && facing < ring.len(),
        "the ring crosses the horizon"
    );
    let mut out = Vec::new();
    blend.globe_ring(&ring, &mut out);
    // The disk in sub-pixels squared: sixteen to the pixel each way.
    let disk = std::f64::consts::PI * blend.radius() * blend.radius() * 256.0;
    for (k, r) in out.iter().enumerate() {
        let twice: f64 = r
            .iter()
            .zip(r.iter().cycle().skip(1))
            .map(|(a, b)| a.0 as f64 * b.1 as f64 - b.0 as f64 * a.1 as f64)
            .sum();
        let share = (twice / 2.0).abs() / disk;
        assert!(
            share < 0.01,
            "ring {k} of {} out of the cut covers {share:.3} of the disk",
            out.len()
        );
    }
}

/// Order 2058, Lew's whole earth on his store of 2026-11-24: orange
/// roads over Europe, China and Mexico at world zoom. The cut keeps the
/// source's highways and major roads in its zoom 3 and 4 tiles, and the
/// region painter strokes a tile at the look of its own zoom
/// (`draw.rs`, `ink.look(zoom, ..)`), whose widths come from
/// [`line_widths`]: up to zoom 8 a major and a secondary road are a
/// pixel wide, so the zoom 4 tiles the globe's floor reads (3.888 on
/// his 1206 pixel wide window, read on the zoom 4 grid) draw every road
/// they carry. The flat map at zoom 3 draws them too. At the zooms the
/// globe's floor rounds to, no road is stroked.
#[test]
#[ignore = "order 2058: red until the fix order; run with --ignored"]
fn the_world_zooms_stroke_no_road() {
    use leviculum_map::profile::line_widths;
    for z in 0..=4u8 {
        let [_, path, minor, secondary, major, _] = line_widths(z);
        assert_eq!(
            [path, minor, secondary, major],
            [0; 4],
            "zoom {z} strokes roads (path, minor, secondary, major)"
        );
    }
}
