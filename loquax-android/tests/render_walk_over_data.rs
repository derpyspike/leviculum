//! The walk's moving scenes stay over map data (LV-1009, order 2238): for
//! every step of every scene in [`OVER_DATA`] on every screen the walk
//! draws for, a region or ground pack of the walk's homes holds data at
//! the step's zoom under part of the screen. Judged by the data's box on
//! the screen, never by a tile slot: an overzoomed tile's slot covers the
//! frame while its data lies off it (2238).
//!
//! The steps are the scene's geometry, which the walk's frames follow
//! (2238's probe: `pan-seam` at 1224x2197 moved 40 px a frame at z13):
//! a drag moves the centre its pixels a frame at the start's zoom; a
//! pinch keeps the ground under its focus while the zoom falls a quarter
//! step a frame and rises again by the same zooms. Below the shallowest
//! zoom any fixture holds (the ground packs' z9) no home has data
//! anywhere and the world's outline is what a frame draws; those steps
//! are not judged.

use std::path::PathBuf;

use leviculum_map::elevation::{PackIndex, PackKind};
use leviculum_map::mercator::{project, LatLon};
use leviculum_map::region::Region;
use loquax_android::walk_scenes::{Motion, Scene, Size, DESERT, GROUND, OVER_DATA, REGIONS, SIZES};

/// A piece of data: its box in world units (west, north, east, south)
/// and the shallowest zoom it is drawn at.
#[derive(Debug)]
struct Data {
    west: f64,
    north: f64,
    east: f64,
    south: f64,
    from_zoom: u8,
}

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../leviculum-map/fixtures")
}

/// The data every walk home holds: each region's box from its zooms on
/// (an overzoomed region still draws), each ground pack block's box from
/// the pack's block zoom on.
fn homes_data() -> Vec<Data> {
    let mut out = Vec::new();
    for name in REGIONS.iter().chain(DESERT.iter()) {
        let file = std::fs::File::open(fixtures().join(name)).expect("the fixture region");
        let region = Region::open(file).expect("a region");
        let h = *region.header();
        let nw = project(LatLon {
            lat_e7: h.bounds.north,
            lon_e7: h.bounds.west,
        });
        let se = project(LatLon {
            lat_e7: h.bounds.south,
            lon_e7: h.bounds.east,
        });
        out.push(Data {
            west: f64::from(nw.x),
            north: f64::from(nw.y),
            east: f64::from(se.x),
            south: f64::from(se.y),
            from_zoom: h.min_zoom,
        });
    }
    for name in GROUND {
        let bytes = std::fs::read(fixtures().join(name)).expect("the fixture ground pack");
        let index = PackIndex::of_kind(PackKind::Ground, &bytes).expect("a ground pack");
        let bz = index.block_zoom();
        let side = f64::from(1u32 << (32 - u32::from(bz)));
        for (x, y) in index.tiles(bz) {
            out.push(Data {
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

/// The tile zoom a frame at `zoom_milli` looks its data up at.
fn tile_zoom(zoom_milli: u32) -> u8 {
    u8::try_from((zoom_milli + 500) / 1000).expect("a zoom")
}

/// One step of a scene: its label, centre in world units and zoom.
struct Step {
    label: String,
    x: f64,
    y: f64,
    zoom_milli: u32,
}

/// The steps of `scene` on `size` whose tile zoom is `floor` or deeper,
/// the rest frame last.
fn steps(scene: &Scene, size: Size, floor: u8) -> Vec<Step> {
    let at = project(LatLon::from_degrees(scene.centre.lat, scene.centre.lon));
    let (x0, y0) = (f64::from(at.x), f64::from(at.y));
    let z0 = scene.zoom_milli;
    let mut out = Vec::new();
    match scene.motion {
        Motion::Pan(px) => {
            let u = unit(z0);
            for i in 0..scene.steps {
                let moved = f64::from(px) * (i as f64 + 1.0) * u;
                out.push(Step {
                    label: format!("f{i:03}"),
                    x: x0 + moved,
                    y: y0,
                    zoom_milli: z0,
                });
            }
            let last = f64::from(px) * scene.steps as f64 * u;
            out.push(Step {
                label: "rest".to_string(),
                x: x0 + last,
                y: y0,
                zoom_milli: z0,
            });
        }
        Motion::PinchOutIn { thumb } => {
            let (cx, cy) = (f64::from(size.w) / 2.0, f64::from(size.h) / 2.0);
            let (fx, fy) = match thumb {
                true => (f64::from(size.w / 3), f64::from(size.h / 3)),
                false => (cx, cy),
            };
            // The ground under the focus at the start; it stays there.
            let (gx, gy) = (x0 + (fx - cx) * unit(z0), y0 + (fy - cy) * unit(z0));
            let mut zoom = z0;
            let mut i = 0;
            while zoom >= 250 && tile_zoom(zoom - 250) >= floor && i < scene.steps {
                zoom -= 250;
                out.push(Step {
                    label: format!("f{i:03} (and its twin pinching in)"),
                    x: gx - (fx - cx) * unit(zoom),
                    y: gy - (fy - cy) * unit(zoom),
                    zoom_milli: zoom,
                });
                i += 1;
            }
            out.push(Step {
                label: "rest".to_string(),
                x: x0,
                y: y0,
                zoom_milli: z0,
            });
        }
    }
    out
}

#[test]
fn the_moving_scenes_stay_over_the_homes_data() {
    let data = homes_data();
    let floor = data.iter().map(|d| d.from_zoom).min().expect("some data");
    assert_eq!(floor, 9, "the shallowest zoom a fixture holds: {data:?}");
    let mut bare = Vec::new();
    let mut judged = 0;
    for scene in &OVER_DATA {
        for size in SIZES {
            for step in steps(scene, size, floor) {
                let z = tile_zoom(step.zoom_milli);
                if z < floor {
                    continue;
                }
                judged += 1;
                let u = unit(step.zoom_milli);
                let (hw, hh) = (f64::from(size.w) / 2.0 * u, f64::from(size.h) / 2.0 * u);
                let (west, east) = (step.x - hw, step.x + hw);
                let (north, south) = (step.y - hh, step.y + hh);
                let under = data.iter().any(|d| {
                    z >= d.from_zoom
                        && d.west < east
                        && d.east > west
                        && d.north < south
                        && d.south > north
                });
                if !under {
                    bare.push(format!(
                        "{}-{} {} z{:.2}",
                        scene.name,
                        size.name,
                        step.label,
                        f64::from(step.zoom_milli) / 1000.0
                    ));
                }
            }
        }
    }
    assert!(judged > 0, "no step judged");
    assert!(
        bare.is_empty(),
        "{} of {judged} steps have no data under the screen:\n{}",
        bare.len(),
        bare.join("\n")
    );
}
