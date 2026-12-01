//! The walk's moving scenes stay over map data (LV-1009, orders 2238 and
//! 2240): for every judged step of every scene in [`OVER_DATA`] on every
//! screen the walk draws for, the boxes of the fixture regions drawn at
//! the step's data zoom cover at least `map_content`'s share of the
//! screen ([`CONTENT_MIN_PCT`]). Judged by the regions' boxes on the
//! screen, never by a tile slot: an overzoomed tile's slot covers the
//! frame while its data lies off it (2238).
//!
//! A ground pack is not data on its own: the renderer lays ground only
//! inside a region's pass (`loquax/src/picture.rs`, the `grounds`
//! sampler of `region_into`), so a ground block counts only where it
//! overlaps a region box drawn at the same step (audit of 2239,
//! finding 2), and it never makes a step pass.
//!
//! The steps are the frames the walk draws (`examples/render_walk.rs`,
//! `over_data`), each at the zoom its data is looked up at
//! (`loquax/src/mapframe.rs`, `draw`):
//!
//! - a drag moves the centre its pixels a frame at the start's zoom;
//! - a pinch falls a quarter step a frame to the screen's world floor
//!   ([`world_floor_milli`], the last step clamped to it), then rises
//!   by quarter steps from there until it reaches the start's zoom, so
//!   its way in lies off the way out's lattice and it rests above the
//!   start (12.159 on 1224x2197). The ground under the focus stays.
//! - a moving flat frame of a pinch is composed at the step it kept
//!   from the last frame while that is within one zoom, else at its
//!   rounded zoom, and never above the floor of its zoom;
//! - a frame under the world blend (`t` below one) is drawn at its exact
//!   zoom and its regions at that zoom rounded;
//! - the frame at rest at its zoom rounded.
//!
//! [`the_pinch_frames_follow_the_walk`] pins this against the walk's
//! summary of 2026-12-01 on 1224x2197.
//!
//! Not judged, and printed per scene and screen: a step whose data zoom
//! is below z10, the shallowest zoom any fixture region is drawn at,
//! holds no region anywhere and a ground pack draws nothing without one,
//! so the world's outline is the frame (the pinches from about z9.5 down
//! and back up to about z9.9); and a pinch frame whose view lies below
//! z10 while it draws the regions at z10, where Merzouga's box covers
//! less than the share on a large screen (the tablet at z9.5).
//!
//! Under the blend the screen's ground is not Mercator's box; the test
//! takes Mercator's at the exact zoom. For the pinches this does not
//! decide whether a region meets the screen: the ground under the focus
//! lies inside the Merzouga box ([`thumb_focus_lies_in_the_merzouga_box`])
//! and stays under the focus.

use std::path::PathBuf;

use leviculum_map::blend::{world_floor_milli, Blend};
use leviculum_map::elevation::{PackIndex, PackKind};
use leviculum_map::mercator::{project, LatLon, World};
use loquax_android::render_walk::CONTENT_MIN_PCT;
use loquax_android::walk_scenes::{
    ladder_zooms, region_boxes, rung_left_out, rung_share, union_share, Motion, RegionBox, Scene,
    Size, CENTRES, GROUND, OVER_DATA, RUNG_MIN_PCT, SIZES,
};

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../leviculum-map/fixtures")
}

/// Every region the walk's homes hold, each drawn from its shallowest
/// zoom on (an overzoomed region still draws).
fn regions() -> Vec<RegionBox> {
    region_boxes(&fixtures()).expect("the fixture regions")
}

/// Every ground pack block the walk's homes hold, from the pack's block
/// zoom on.
fn ground_blocks() -> Vec<RegionBox> {
    let mut out = Vec::new();
    for name in GROUND {
        let bytes = std::fs::read(fixtures().join(name)).expect("the fixture ground pack");
        let index = PackIndex::of_kind(PackKind::Ground, &bytes).expect("a ground pack");
        let bz = index.block_zoom();
        let side = f64::from(1u32 << (32 - u32::from(bz)));
        for (x, y) in index.tiles(bz) {
            out.push(RegionBox {
                name: format!("{name} {x}/{y}"),
                west: f64::from(x) * side,
                north: f64::from(y) * side,
                east: f64::from(x + 1) * side,
                south: f64::from(y + 1) * side,
                from_zoom: bz,
            });
        }
    }
    out
}

/// World units a screen pixel spans at `zoom_milli`.
fn unit(zoom_milli: u32) -> f64 {
    (24.0 - f64::from(zoom_milli) / 1000.0).exp2()
}

/// `zoom_milli` rounded to a whole zoom, as `Viewport::tile_zoom` takes it.
fn rounded(zoom_milli: u32) -> u8 {
    u8::try_from((zoom_milli + 500) / 1000).expect("a zoom")
}

/// `zoom_milli` floored to a whole zoom.
fn floored(zoom_milli: u32) -> u8 {
    u8::try_from(zoom_milli / 1000).expect("a zoom")
}

/// One frame of a scene as the walk draws it.
#[derive(Debug)]
struct Step {
    label: String,
    /// The view's centre in world units and its exact zoom.
    x: f64,
    y: f64,
    zoom_milli: u32,
    /// The zoom the frame's regions are looked up at.
    data_zoom: u8,
    /// The zoom the walk's summary writes for the frame: the tile step of
    /// a moving flat frame, the exact zoom otherwise.
    shown_milli: u32,
}

/// The frames of `scene` on `size`, the rest frame last.
fn steps(scene: &Scene, size: Size) -> Vec<Step> {
    let at = project(LatLon::from_degrees(scene.centre.lat, scene.centre.lon));
    let (x0, y0) = (f64::from(at.x), f64::from(at.y));
    let z0 = scene.zoom_milli;
    let mut out = Vec::new();
    match scene.motion {
        Motion::Pan(px) => {
            // Not zooming: the frame keeps the step it rests at.
            let u = unit(z0);
            let dz = rounded(z0);
            for i in 0..=scene.steps {
                let moved = f64::from(px) * (i.min(scene.steps - 1) as f64 + 1.0) * u;
                out.push(Step {
                    label: match i == scene.steps {
                        true => "rest".to_string(),
                        false => format!("f{i:03}"),
                    },
                    x: x0 + moved,
                    y: y0,
                    zoom_milli: z0,
                    data_zoom: dz,
                    shown_milli: z0,
                });
            }
        }
        Motion::PinchOutIn { thumb } => {
            let (cx, cy) = (f64::from(size.w) / 2.0, f64::from(size.h) / 2.0);
            let (fx, fy) = match thumb {
                true => (f64::from(size.w / 3), f64::from(size.h / 3)),
                false => (cx, cy),
            };
            // The ground under the focus at the start; it stays there.
            let (gx, gy) = (x0 + (fx - cx) * unit(z0), y0 + (fy - cy) * unit(z0));
            let floor = world_floor_milli(size.w, size.h);
            let centre = |zoom: u32| (gx - (fx - cx) * unit(zoom), gy - (fy - cy) * unit(zoom));
            // The settled start was drawn at its rounded zoom.
            let mut last = rounded(z0);
            let mut zoom = z0;
            let mut out_leg = true;
            for i in 0..scene.steps {
                if out_leg && zoom <= floor {
                    out_leg = false;
                }
                if !out_leg && zoom >= z0 {
                    break;
                }
                zoom = match out_leg {
                    true => zoom.saturating_sub(250).max(floor),
                    false => zoom + 250,
                };
                let (x, y) = centre(zoom);
                let kept = (f64::from(zoom) / 1000.0 - f64::from(last)).abs() <= 1.0;
                let step = if kept { last } else { rounded(zoom) };
                let curved = Blend::new(
                    World {
                        x: x.clamp(0.0, f64::from(u32::MAX)) as u32,
                        y: y.clamp(0.0, f64::from(u32::MAX)) as u32,
                    },
                    f64::from(zoom) / 1000.0,
                    size.w,
                    size.h,
                )
                .t() < 1.0;
                let (data_zoom, shown_milli) = match curved {
                    true => {
                        last = step;
                        (rounded(zoom), zoom)
                    }
                    false => {
                        last = step.min(floored(zoom));
                        (last, u32::from(last) * 1000)
                    }
                };
                out.push(Step {
                    label: format!("f{i:03}"),
                    x,
                    y,
                    zoom_milli: zoom,
                    data_zoom,
                    shown_milli,
                });
            }
            let (x, y) = centre(zoom);
            out.push(Step {
                label: "rest".to_string(),
                x,
                y,
                zoom_milli: zoom,
                data_zoom: rounded(zoom),
                shown_milli: zoom,
            });
        }
    }
    out
}

/// What lies under `step` on `size`: the regions drawn there that meet
/// the screen, the ground blocks that overlap the screen AND one of those
/// regions, and the largest share of the screen one drawn region's box
/// covers.
fn under<'a>(
    step: &Step,
    size: Size,
    regions: &'a [RegionBox],
    ground: &'a [RegionBox],
) -> (Vec<&'a RegionBox>, Vec<&'a RegionBox>, f64) {
    let u = unit(step.zoom_milli);
    let (hw, hh) = (f64::from(size.w) / 2.0 * u, f64::from(size.h) / 2.0 * u);
    let (west, east) = (step.x - hw, step.x + hw);
    let (north, south) = (step.y - hh, step.y + hh);
    let drawn: Vec<&RegionBox> = regions
        .iter()
        .filter(|d| step.data_zoom >= d.from_zoom && d.meets(west, north, east, south))
        .collect();
    let grounds = ground
        .iter()
        .filter(|g| {
            step.data_zoom >= g.from_zoom
                && g.meets(west, north, east, south)
                && drawn
                    .iter()
                    .any(|d| g.meets(d.west, d.north, d.east, d.south))
        })
        .collect();
    let share = union_share(&drawn, west, north, east, south);
    (drawn, grounds, share)
}

/// A step is judged when a fixture region can be drawn at its data zoom,
/// and then the drawn regions' boxes must cover at least [`CONTENT_MIN_PCT`]
/// of the screen, the share of its blocks `map_content` asks to hold
/// something: a box clipping a corner draws less (the old Bani start's
/// last frames on 900x560, where `bani.lmr` had left and only a corner
/// of `chegaga.lmr` came in, under 0.7 % of the screen, and the walk
/// failed them, scripts/walk-known-failures.tsv). One
/// exception, listed and not judged: a pinch frame whose view lies below
/// the regions' shallowest zoom and draws them at its zoom rounded up,
/// where the region is smaller than that share of a large screen (the
/// tablet at z9.5); no fixture region is large enough there.
#[test]
fn the_moving_scenes_stay_over_the_homes_data() {
    let regions = regions();
    let ground = ground_blocks();
    let floor = regions
        .iter()
        .map(|d| d.from_zoom)
        .min()
        .expect("some region");
    assert_eq!(
        floor, 10,
        "the shallowest zoom a fixture region is drawn at: {regions:?}"
    );
    let mut bare = Vec::new();
    let mut judged = 0;
    for scene in &OVER_DATA {
        for size in SIZES {
            let mut seen = Vec::new();
            let mut skipped = Vec::new();
            let mut small = Vec::new();
            for step in steps(scene, size) {
                let z = f64::from(step.zoom_milli) / 1000.0;
                if step.data_zoom < floor {
                    skipped.push(format!("{} z{z:.3}", step.label));
                    continue;
                }
                let (drawn, grounds, share) = under(&step, size, &regions, &ground);
                let pct = share * 100.0;
                let pinch = matches!(scene.motion, Motion::PinchOutIn { .. });
                if pct < CONTENT_MIN_PCT
                    && pinch
                    && step.zoom_milli < u32::from(floor) * 1000
                    && !drawn.is_empty()
                {
                    small.push(format!("{} z{z:.3} {pct:.2}%", step.label));
                    continue;
                }
                judged += 1;
                if pct < CONTENT_MIN_PCT {
                    bare.push(format!(
                        "{}-{} {} z{z:.3}: {pct:.3}% of the screen",
                        scene.name, size.name, step.label
                    ));
                }
                seen.push(format!(
                    "{} z{z:.3}@{} {} {pct:.1}%{}",
                    step.label,
                    step.data_zoom,
                    drawn
                        .iter()
                        .map(|d| d.name.as_str())
                        .collect::<Vec<_>>()
                        .join("+"),
                    match grounds.len() {
                        0 => String::new(),
                        n => format!(" ground{n}"),
                    }
                ));
            }
            let list = |v: &[String]| match v.is_empty() {
                true => "none".to_string(),
                false => v.join(", "),
            };
            println!("JUDGED {} {}: {}", scene.name, size.name, list(&seen));
            println!(
                "NOT-JUDGED {} {} (data zoom below z{floor}, no region anywhere): {}",
                scene.name,
                size.name,
                list(&skipped)
            );
            println!(
                "NOT-JUDGED {} {} (view below z{floor}, region under {CONTENT_MIN_PCT}% of the screen): {}",
                scene.name,
                size.name,
                list(&small)
            );
        }
    }
    assert!(judged > 0, "no step judged");
    assert!(
        bare.is_empty(),
        "{} of {judged} steps have no region box over {CONTENT_MIN_PCT}% of the screen:\n{}",
        bare.len(),
        bare.join("\n")
    );
}

/// Every pinch frame's zooms, in the walk summary's `zoom` column's terms,
/// for the comparison with a walk's summary.tsv: `ZOOMS scene size label
/// exact shown data`.
#[test]
fn the_pinch_frames_follow_the_walk() {
    let scene = OVER_DATA
        .iter()
        .find(|s| s.name == "pinch-out-in")
        .expect("the scene");
    for size in SIZES {
        let steps = steps(scene, size);
        for s in &steps {
            println!(
                "ZOOMS {} {} {} {:.3} {:.3} {}",
                scene.name,
                size.name,
                s.label,
                f64::from(s.zoom_milli) / 1000.0,
                f64::from(s.shown_milli) / 1000.0,
                s.data_zoom
            );
        }
        let floor = world_floor_milli(size.w, size.h);
        let deepest_out = steps.iter().map(|s| s.zoom_milli).min().expect("a step");
        assert_eq!(
            deepest_out, floor,
            "{}: the pinch reaches the world floor",
            size.name
        );
        let rest = steps.last().expect("the rest frame");
        assert!(
            rest.zoom_milli >= scene.zoom_milli,
            "{}: it rests at or above the start",
            size.name
        );
        assert!(
            rest.zoom_milli < scene.zoom_milli + 250,
            "{}: within one quarter step",
            size.name
        );
        assert_eq!(
            (rest.zoom_milli - floor) % 250,
            0,
            "{}: the way in's lattice",
            size.name
        );
        // A moving flat frame is never composed above its zoom.
        for s in &steps {
            assert!(
                u32::from(s.data_zoom) * 1000 <= s.zoom_milli + 500,
                "{} {}: data zoom {} above the view's {}",
                size.name,
                s.label,
                s.data_zoom,
                s.zoom_milli
            );
        }
    }
    // The walk's summary.tsv on 1224x2197 (the quick walk of order 2239):
    // the floor 3.909, the way in from 4.159, 9.909 drawn at z9, the rest
    // at 12.159.
    let phone = steps(scene, SIZES[0]);
    let at = |label: &str| phone.iter().find(|s| s.label == label).expect("the frame");
    assert_eq!(at("f032").zoom_milli, 3_909);
    assert_eq!(at("f033").zoom_milli, 4_159);
    assert_eq!(
        (at("f056").zoom_milli, at("f056").shown_milli),
        (9_909, 9_000)
    );
    assert_eq!(at("f065").shown_milli, 12_000);
    assert_eq!(at("rest").zoom_milli, 12_159);
    assert_eq!(phone.len(), 67, "66 moving frames and the rest");
}

/// The ground under the thumb's focus (a third in from the top left) at
/// the pinch's start, z12, lies in the Merzouga box on every screen, and
/// so does the middle's: the pinch keeps that ground under its focus, so
/// the box is on every frame's screen (walk_scenes.rs, `ERG_CHEBBI`).
#[test]
fn thumb_focus_lies_in_the_merzouga_box() {
    let regions = regions();
    let merzouga = regions
        .iter()
        .find(|d| d.name == "morocco/merzouga.lmr")
        .expect("the Merzouga region");
    for name in ["pinch-at-thumb", "pinch-out-in"] {
        let scene = OVER_DATA
            .iter()
            .find(|s| s.name == name)
            .expect("the scene");
        assert_eq!(scene.zoom_milli, 12_000);
        let at = project(LatLon::from_degrees(scene.centre.lat, scene.centre.lon));
        let u = unit(scene.zoom_milli);
        for size in SIZES {
            let (fx, fy) = match scene.motion {
                Motion::PinchOutIn { thumb: true } => (size.w / 3, size.h / 3),
                _ => (size.w / 2, size.h / 2),
            };
            let gx = f64::from(at.x) + (f64::from(fx) - f64::from(size.w) / 2.0) * u;
            let gy = f64::from(at.y) + (f64::from(fy) - f64::from(size.h) / 2.0) * u;
            assert!(
                merzouga.holds(gx, gy),
                "{name} {}: the focus ({fx}, {fy}) is off the Merzouga box",
                size.name
            );
        }
    }
}

/// The ladder rungs the walk leaves out (LV-1009, order 2241): at a whole
/// zoom from the shallowest any fixture region is drawn at, the boxes of
/// the regions that meet the screen cover under [`RUNG_MIN_PCT`] of it, so
/// the region holds tiles in view while its drawing cannot reach
/// `map_content`'s share and the rung tests nothing. `size centre zoom`.
/// A rung leaves this list only with this list, so none vanishes unseen.
const LEFT_OUT: &[&str] = &[
    "1224x2197 morocco 10",
    "1224x2197 berlin 10",
    "1224x2197 berlin 11",
    "1224x2197 berlin 12",
    "1224x2197 florence 10",
    "1224x2197 florence 11",
    "1224x2197 florence 12",
    "1224x2197 florence 13",
    "1224x2197 florence 14",
    "1080x2400 berlin 10",
    "1080x2400 berlin 11",
    "1080x2400 berlin 12",
    "1080x2400 florence 10",
    "1080x2400 florence 11",
    "1080x2400 florence 12",
    "1080x2400 florence 13",
    "1080x2400 florence 14",
    "1600x2560 berlin 10",
    "1600x2560 berlin 11",
    "1600x2560 berlin 12",
    "1600x2560 florence 10",
    "1600x2560 florence 11",
    "1600x2560 florence 12",
    "1600x2560 florence 13",
    "1600x2560 florence 14",
    "1600x2560 erg-chebbi 10",
    "900x560 berlin 10",
    "900x560 florence 10",
    "900x560 florence 11",
    "900x560 florence 12",
    "900x560 florence 13",
    "2197x1224 berlin 10",
    "2197x1224 berlin 11",
    "2197x1224 berlin 12",
    "2197x1224 florence 10",
    "2197x1224 florence 11",
    "2197x1224 florence 12",
    "2197x1224 florence 13",
    "2197x1224 florence 14",
];

/// The walk's ladders on every screen, every rung `ladder_zooms` gives
/// from the screen's world floor to z20, judged by `rung_left_out` from
/// the fixtures' boxes alone: the rungs it leaves out are exactly
/// [`LEFT_OUT`], each with a box in view under [`RUNG_MIN_PCT`]; a rung
/// with no box in view stays, as does one whose boxes cover more.
#[test]
fn the_ladders_leave_out_exactly_the_pinned_rungs() {
    let boxes = regions();
    let mut left = Vec::new();
    let mut stays_bare = 0;
    for size in SIZES {
        let zooms = ladder_zooms(world_floor_milli(size.w, size.h), 20_000, false);
        for centre in CENTRES {
            for &zoom in &zooms {
                let share = rung_share(size, centre, zoom, &boxes);
                match rung_left_out(size, centre, zoom, &boxes) {
                    Some(pct) => {
                        assert!(pct < RUNG_MIN_PCT, "{pct} over the floor");
                        assert_eq!(share, Some(pct), "the share it leaves out by");
                        left.push(format!("{} {} {}", size.name, centre.name, zoom / 1000));
                    }
                    None => {
                        if share.is_none() {
                            stays_bare += 1;
                        }
                        // The rungs below the regions' floor, and the
                        // ones whose boxes cover enough, stay.
                        if let Some(pct) = share {
                            assert!(
                                pct >= RUNG_MIN_PCT || zoom < 10_000,
                                "{} {} {zoom}: {pct}% stays",
                                size.name,
                                centre.name
                            );
                        }
                    }
                }
            }
        }
    }
    for line in &left {
        println!("LEFT_OUT {line}");
    }
    assert!(stays_bare > 0, "a rung with no region in view stays");
    assert_eq!(left, LEFT_OUT, "the left-out rungs moved: pin them anew");
}

/// The quick walk's ladders leave out only rungs the full walk leaves
/// out: its zooms are a subset of the full ladder's.
#[test]
fn the_quick_ladder_is_a_subset_of_the_full_one() {
    for size in SIZES {
        let floor = world_floor_milli(size.w, size.h);
        let full = ladder_zooms(floor, 20_000, false);
        let quick = ladder_zooms(floor, 20_000, true);
        assert_eq!(quick.first(), Some(&floor));
        assert!(quick.iter().all(|z| full.contains(z)), "{}", size.name);
        assert!(quick.contains(&10_000) && !quick.contains(&11_000));
    }
}
