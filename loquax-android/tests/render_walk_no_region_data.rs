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

fn content(shown: &MapShown, maps: &Path) -> Verdict {
    content_in(shown, maps, PAPER)
}

/// The screen of `shown` painted `colour` whole.
fn filled(shown: &MapShown, colour: [u8; 3]) -> Screen {
    Screen {
        w: shown.w,
        h: shown.h,
        rgba: colour
            .iter()
            .copied()
            .chain([255])
            .cycle()
            .take(shown.w as usize * shown.h as usize * 4)
            .collect(),
        zoom_milli: shown.zoom_milli,
    }
}

/// The [`MAP_CONTENT`] verdict of `shown` painted `colour` whole.
fn content_in(shown: &MapShown, maps: &Path, colour: [u8; 3]) -> Verdict {
    let screen = filled(shown, colour);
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
/// zoom only coasts are drawn, none in the middle of Germany. The frame is
/// the bare land's paper, the colour the renderer draws there; the note
/// names the reason, the three regions looked in and the bare ground.
#[test]
fn a_blank_frame_over_keys_with_no_region_data_passes_map_content() {
    let home = maps();
    let v = content(&shown(51.0, 10.0, 11, (900, 560)), home.path());
    assert!(v.pass, "{v:?}");
    assert!(
        v.note.contains(NO_REGION_DATA),
        "the reason is named: {v:?}"
    );
    assert!(
        v.note.contains("none of 3 regions"),
        "the regions looked in are counted: {v:?}"
    );
    assert!(v.note.contains("the bare land"), "{v:?}");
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
    assert!(
        outline_in(&view(51.0, 10.0, 6)),
        "a line of the outline (a ring table's edge answers first) crosses Germany at z6"
    );
    assert!(
        !outline_in(&view(51.0, 10.0, 11)),
        "the middle of Germany at z11"
    );
    assert!(
        outline_in(&view(35.95, -5.6, 12)),
        "the coasts of the Strait of Gibraltar at z12"
    );
}

/// The outline's water in the light table, as the screen shows it.
fn water() -> [u8; 3] {
    leviculum_mapfill::frame::rgb888(leviculum_map::outline::water(
        leviculum_mapfill::style::MapTheme::Light,
    ))
}

/// The outline's ice in the light table, as the screen shows it.
fn ice() -> [u8; 3] {
    leviculum_mapfill::frame::rgb888(leviculum_map::outline::ice(
        leviculum_mapfill::style::MapTheme::Light,
    ))
}

/// Over empty ground a frame of a colour no bare ground has is a fault
/// (audit of 2224, finding 1): an all-black frame at the germany z11 view
/// fails, where its paper twin above passes with the reason.
#[test]
fn a_black_frame_over_empty_ground_fails_map_content() {
    let home = maps();
    let v = content_in(&shown(51.0, 10.0, 11, (900, 560)), home.path(), [0, 0, 0]);
    assert!(!v.pass, "an all-black frame is no bare ground: {v:?}");
}

/// In the open Atlantic at z11 the bare ground is the sea: a frame of
/// the outline's water passes with the reason, a frame of paper (the
/// land's colour) fails.
#[test]
fn over_the_open_sea_only_water_is_bare_ground() {
    let home = maps();
    let at = shown(40.0, -40.0, 11, (900, 560));
    let v = content_in(&at, home.path(), water());
    assert!(v.pass, "{v:?}");
    assert!(v.note.contains("the bare sea"), "{v:?}");
    let v = content_in(&at, home.path(), PAPER);
    assert!(!v.pass, "paper is no sea: {v:?}");
    assert!(!v.note.contains(NO_REGION_DATA), "{v:?}");
}

/// Antarctica at the walk's south-pole centre (85 S; shallower than z10
/// the land ring's edge at the projection's limit crosses the view): at
/// the outline's deepest zoom, z10, it draws the ice over the land, so the bare ground is the
/// ice colour; past it the land alone is drawn, so it is the land's paper.
#[test]
fn at_the_south_pole_the_bare_ground_is_ice_then_land() {
    let home = maps();
    let shallow = shown(-85.0, 0.0, 10, (900, 560));
    let v = content_in(&shallow, home.path(), ice());
    assert!(v.pass, "ice at z10: {v:?}");
    assert!(v.note.contains("the bare ice"), "{v:?}");
    assert!(
        !content_in(&shallow, home.path(), PAPER).pass,
        "paper at z10"
    );
    let deep = shown(-85.0, 0.0, 12, (900, 560));
    let v = content_in(&deep, home.path(), PAPER);
    assert!(v.pass, "paper at z12: {v:?}");
    assert!(v.note.contains("the bare land"), "{v:?}");
    assert!(!content_in(&deep, home.path(), ice()).pass, "ice at z12");
}

/// The Egypt-Libya border at 25 E is the only outline line in these
/// views (audit of 2224, finding 4): the border table alone answers, at
/// z8 and z10; a degree west of it nothing crosses the view, and past
/// the outline's deepest zoom no border is drawn.
#[test]
fn a_border_alone_is_an_outline_line() {
    use leviculum_map::viewport::Viewport;
    use loquax_android::render_walk::outline_in;
    let view = |lon: f64, zoom: u8| {
        Viewport::new(project(LatLon::from_degrees(27.0, lon)), zoom, 900, 560)
    };
    assert!(outline_in(&view(25.0, 8)), "the border in view at z8");
    assert!(outline_in(&view(25.0, 10)), "the border in view at z10");
    assert!(!outline_in(&view(24.0, 10)), "a degree west at z10");
    assert!(!outline_in(&view(25.0, 11)), "no border is drawn past z10");
}

/// A maps directory holding `mitte.lmr` cut at `cut(region, view)` bytes,
/// as a download still arriving leaves it, beside the Florence fixture.
fn arriving(
    at: &MapShown,
    cut: impl Fn(
        &leviculum_map::region::Region<std::fs::File>,
        &leviculum_map::viewport::Viewport,
    ) -> u64,
) -> tempfile::TempDir {
    use leviculum_map::region::Region;
    let dir = tempfile::tempdir().expect("a temporary directory");
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../leviculum-map/fixtures");
    std::fs::copy(fixtures.join("firenze.lmr"), dir.path().join("firenze.lmr"))
        .expect("the fixture region");
    let whole = fixtures.join("berlin/mitte.lmr");
    let region = Region::open(std::fs::File::open(&whole).expect("mitte")).expect("mitte opens");
    let view = Ground::of(dir.path(), at).expect("a flat frame").view;
    let len = cut(&region, &view);
    let to = dir.path().join("berlin-mitte.lmr");
    std::fs::copy(&whole, &to).expect("copy mitte");
    std::fs::OpenOptions::new()
        .write(true)
        .open(&to)
        .and_then(|f| f.set_len(len))
        .expect("cut mitte");
    dir
}

/// Where the blobs of the view's tiles at the region's zooms start, and
/// where those of their parents one zoom up end.
fn blob_spans(
    region: &leviculum_map::region::Region<std::fs::File>,
    view: &leviculum_map::viewport::Viewport,
) -> (u64, u64, u64) {
    use leviculum_map::region::Slot;
    let (mut first, mut parent_first, mut parent_end) = (u64::MAX, u64::MAX, 0);
    for t in view.tiles(region.zooms()) {
        if let Slot::Here(e) = region.find_slot(t.id).expect("a slot") {
            first = first.min(e.offset);
        }
        let up = leviculum_map::region::TileId {
            z: t.id.z - 1,
            x: t.id.x >> 1,
            y: t.id.y >> 1,
        };
        if let Slot::Here(e) = region.find_slot(up).expect("a slot") {
            parent_first = parent_first.min(e.offset);
            parent_end = parent_end.max(e.offset + u64::from(e.len));
        }
    }
    (first, parent_first, parent_end)
}

/// Berlin Mitte at z13 while `mitte.lmr` arrives and none of the view's
/// tiles, nor a coarser one, is there yet: its slots are Pending, the
/// renderer owes them, so a blank frame is no bare ground (audit of
/// 2224, finding 5). The note counts both regions looked in otherwise.
#[test]
fn a_blank_frame_over_an_arriving_region_fails_map_content() {
    use leviculum_map::region::{Region, Slot};
    let at = shown(52.5175, 13.395, 13, (900, 560));
    let home = arriving(&at, |region, view| {
        let (first, parent_first, _) = blob_spans(region, view);
        first.min(parent_first)
    });
    let cut = Region::open(std::fs::File::open(home.path().join("berlin-mitte.lmr")).expect("cut"))
        .expect("an arriving region opens");
    let view = Ground::of(home.path(), &at).expect("a flat frame").view;
    let tiles = view.tiles(cut.zooms());
    assert!(!tiles.is_empty());
    for t in &tiles {
        let slot = cut.find_slot(t.id).expect("a slot");
        assert!(matches!(slot, Slot::Pending | Slot::Empty), "{slot:?}");
        assert!(cut.stand_in(t.id).expect("a stand-in").is_none());
    }
    assert!(tiles
        .iter()
        .any(|t| matches!(cut.find_slot(t.id), Ok(Slot::Pending))));
    let v = content(&at, home.path());
    assert!(!v.pass, "{v:?}");
    assert!(!v.note.contains(NO_REGION_DATA), "{v:?}");
}

/// Berlin Mitte at z13 while `mitte.lmr` arrives with its z12 tiles in and
/// the view's z13 ones not: the coarser tiles stand in, so a blank frame
/// fails.
#[test]
fn a_blank_frame_over_a_coarser_stand_in_fails_map_content() {
    use leviculum_map::region::Region;
    let at = shown(52.5175, 13.395, 13, (900, 560));
    let home = arriving(&at, |region, view| {
        let (first, _, parent_end) = blob_spans(region, view);
        assert!(parent_end <= first, "coarse tiles are written first");
        first
    });
    let cut = Region::open(std::fs::File::open(home.path().join("berlin-mitte.lmr")).expect("cut"))
        .expect("an arriving region opens");
    let view = Ground::of(home.path(), &at).expect("a flat frame").view;
    assert!(view
        .tiles(cut.zooms())
        .iter()
        .any(|t| cut.stand_in(t.id).expect("a stand-in").is_some()));
    let v = content(&at, home.path());
    assert!(!v.pass, "{v:?}");
    assert!(!v.note.contains(NO_REGION_DATA), "{v:?}");
}

/// The bani ground pack alone, no region: where its block lies under the
/// view the renderer lays ground there, so a blank frame over it is no
/// bare ground (audit of 2224, finding 7); a view off the pack keeps the
/// reason.
#[test]
fn a_blank_frame_over_a_ground_pack_fails_map_content() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../leviculum-map/fixtures");
    let pack = "ground-bani-z9.lmg";
    let bytes = std::fs::read(fixtures.join(pack)).expect("the ground pack");
    std::fs::write(dir.path().join(pack), &bytes).expect("copy the pack");
    let (directory, _) = leviculum_map::elevation::Directory::parse_prefix_of(
        leviculum_map::elevation::PackKind::Ground,
        &bytes,
    )
    .expect("the pack's directory");
    let [w, s, e, n] = directory.bounds().map(|v| f64::from(v) / 1e7);
    let on = content(
        &shown((s + n) / 2.0, (w + e) / 2.0, 11, (900, 560)),
        dir.path(),
    );
    assert!(!on.pass, "{on:?}");
    assert!(!on.note.contains(NO_REGION_DATA), "{on:?}");
    let off = content(&shown(51.0, 10.0, 11, (900, 560)), dir.path());
    assert!(off.pass, "{off:?}");
    assert!(off.note.contains("none of 0 regions"), "{off:?}");
}

/// The same with a height pack: relief is laid where its block lies.
#[test]
fn a_blank_frame_over_a_height_pack_fails_map_content() {
    let dir = tempfile::tempdir().expect("a temporary directory");
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../leviculum-map/fixtures");
    let pack = "bani-z11.lmh";
    let bytes = std::fs::read(fixtures.join(pack)).expect("the height pack");
    std::fs::write(dir.path().join(pack), &bytes).expect("copy the pack");
    let (directory, _) =
        leviculum_map::elevation::Directory::parse_prefix(&bytes).expect("the pack's directory");
    let [w, s, e, n] = directory.bounds().map(|v| f64::from(v) / 1e7);
    let on = content(
        &shown((s + n) / 2.0, (w + e) / 2.0, 11, (900, 560)),
        dir.path(),
    );
    assert!(!on.pass, "{on:?}");
    assert!(!on.note.contains(NO_REGION_DATA), "{on:?}");
}

/// Lake Michigan's middle: up to the outline's deepest zoom the lake is
/// filled with water over the land, so its bare ground is the water; past
/// it the outline draws the land alone and the lake is land. (A frame
/// there never reaches the colour check: the lake's centre line, drawn
/// with the rivers, crosses every such view.)
#[test]
fn on_a_lake_the_bare_ground_is_water_up_to_z10() {
    use leviculum_map::viewport::Viewport;
    use leviculum_mapfill::style::MapTheme;
    use loquax_android::render_walk::bare_ground;
    let view = |zoom: u8| Viewport::new(project(LatLon::from_degrees(44.0, -87.0)), zoom, 900, 560);
    assert_eq!(bare_ground(&view(10), MapTheme::Light), ("lake", water()));
    assert_eq!(bare_ground(&view(11), MapTheme::Light), ("land", PAPER));
}

/// In the dark table the bare land is the dark table's background, so the
/// light table's paper fails there.
#[test]
fn the_dark_table_has_its_own_bare_land() {
    let home = maps();
    let at = MapShown {
        dark: true,
        ..shown(51.0, 10.0, 11, (900, 560))
    };
    let dark = leviculum_mapfill::frame::rgb888(
        leviculum_mapfill::style::MapTheme::Dark
            .palette()
            .background,
    );
    assert_ne!(dark, PAPER);
    let v = content_in(&at, home.path(), dark);
    assert!(v.pass, "{v:?}");
    assert!(v.note.contains("the bare land"), "{v:?}");
    assert!(
        !content_in(&at, home.path(), PAPER).pass,
        "paper in the dark"
    );
}
