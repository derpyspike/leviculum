//! `map_content` over the store at hand (LV-1009, order 2223's mechanism):
//! the walk's homes carry only the fixture regions, so at germany,
//! south-pole, morocco and the antimeridian, z9 and deeper, none of the
//! tile keys a frame asks for holds region data and the renderer rightly
//! draws only the world's outline, often nothing but paper. Such a frame
//! passes with the named reason `no-region-data`; a one-colour frame over
//! keys that DO hold region data still fails, and so does one where the
//! outline itself draws a line in view.

use std::path::{Path, PathBuf};

use leviculum_map::mercator::{project, LatLon};
use loquax_android::render_walk::{frame_rules, FrameFacts, Ground, Screen, Verdict};
use loquax_android::schema::MapShown;

const MAP_CONTENT: &str = "map_content";
const PAPER: [u8; 3] = [247, 243, 239];
const SPACE: [u8; 3] = [41, 52, 66];
const NO_REGION_DATA: &str = "no-region-data";

/// A walk home's maps directory holding the fixture regions the walk's
/// homes hold over Berlin and Florence.
fn maps() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../leviculum-map/fixtures");
    for region in ["firenze.lmr", "berlin/wide.lmr", "berlin/mitte.lmr"] {
        std::fs::copy(
            fixtures.join(region),
            dir.path().join(region.replace('/', "-")),
        )
        .expect("the fixture region");
    }
    dir
}

/// A flat frame at rest of `w` x `h` at `lat`, `lon` and `zoom`.
fn shown(lat: f64, lon: f64, zoom: u8, (w, h): (u32, u32)) -> MapShown {
    let at = project(LatLon::from_degrees(lat, lon));
    MapShown {
        ok: true,
        w,
        h,
        x: at.x,
        y: at.y,
        zoom,
        zoom_milli: u32::from(zoom) * 1000,
        tile_zoom: zoom,
        turns: false,
        ..MapShown::default()
    }
}

/// The screen of `shown` painted bare paper whole.
fn blank(shown: &MapShown) -> Screen {
    Screen {
        w: shown.w,
        h: shown.h,
        rgba: PAPER
            .iter()
            .copied()
            .chain([255])
            .cycle()
            .take(shown.w as usize * shown.h as usize * 4)
            .collect(),
        zoom_milli: shown.zoom_milli,
    }
}

fn content(shown: &MapShown, maps: &Path) -> Verdict {
    let screen = blank(shown);
    let verdicts = frame_rules(&FrameFacts {
        shown,
        screen: &screen,
        view: (shown.w, shown.h),
        density: 2.75,
        names: &[],
        settled: true,
        space: SPACE,
        scene: None,
        ground: Ground::of(maps, shown),
    });
    let found = verdicts.iter().find(|v| v.rule == MAP_CONTENT).cloned();
    found.unwrap_or_else(|| panic!("no {MAP_CONTENT} verdict among {verdicts:?}"))
}

/// The walk's germany ladder at z11 (order 2223's probe: 55 tile keys
/// asked, none present): no region there, and past the outline's deepest
/// zoom only coasts are drawn, none in the middle of Germany.
#[test]
fn a_blank_frame_over_keys_with_no_region_data_passes_map_content() {
    let home = maps();
    let v = content(&shown(51.0, 10.0, 11, (900, 560)), home.path());
    assert!(v.pass, "{v:?}");
    assert!(
        v.note.contains(NO_REGION_DATA),
        "the reason is named: {v:?}"
    );
}

/// Berlin Mitte at z13: `berlin/mitte.lmr` holds z12..z14 there, so a
/// blank frame is the defect the rule exists for.
#[test]
fn a_blank_frame_over_keys_holding_region_data_fails_map_content() {
    let home = maps();
    let v = content(&shown(52.5175, 13.395, 13, (900, 560)), home.path());
    assert!(!v.pass, "{v:?}");
    assert!(!v.note.contains(NO_REGION_DATA), "{v:?}");
}

/// Germany at z6: no region tile there either, but the outline draws
/// the country's borders and rivers across the view, so a blank frame
/// is still a renderer that drew nothing.
#[test]
fn a_blank_frame_where_the_outline_draws_lines_fails_map_content() {
    let home = maps();
    let v = content(&shown(51.0, 10.0, 6, (900, 560)), home.path());
    assert!(!v.pass, "{v:?}");
    assert!(!v.note.contains(NO_REGION_DATA), "{v:?}");
}

/// A turning globe's picture is not the flat view the keys are looked
/// up in: no store answer is taken for it.
#[test]
fn a_turning_globe_frame_is_given_no_ground() {
    let home = maps();
    let globe = MapShown {
        turns: true,
        ..shown(51.0, 10.0, 11, (900, 560))
    };
    assert!(Ground::of(home.path(), &globe).is_none());
}

/// The outline's own answer under the two Germany frames above, and over
/// the coast at Kiel at z12, past the outline's deepest zoom, where the
/// land alone is still drawn.
#[test]
fn the_outline_is_in_view_where_it_draws_a_line() {
    use leviculum_map::viewport::Viewport;
    use loquax_android::render_walk::outline_in;
    let view = |lat: f64, lon: f64, zoom: u8| {
        Viewport::new(project(LatLon::from_degrees(lat, lon)), zoom, 900, 560)
    };
    assert!(outline_in(&view(51.0, 10.0, 6)), "borders and rivers at z6");
    assert!(
        !outline_in(&view(51.0, 10.0, 11)),
        "the middle of Germany at z11"
    );
    assert!(
        outline_in(&view(35.95, -5.6, 12)),
        "the coasts of the Strait of Gibraltar at z12"
    );
}
