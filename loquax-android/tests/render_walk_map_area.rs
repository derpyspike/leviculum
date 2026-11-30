//! `map_content` measures the map, not the screen (audit of 2207):
//! space around a globe disk is neither the one colour nor a block of
//! content, a name sets aside only its own box, the one colour is the
//! most common one, and the walk's named empty scenes are chosen by the
//! library, not by the walk binary.

use leviculum_map::labels::{LabelKind, Rect};
use loquax::mapframe::DrawnName;
use loquax_android::render_walk::{empty_scene, map_content, Screen};

const SPACE: [u8; 3] = [41, 52, 66];
const PAPER: [u8; 3] = [247, 243, 239];
const INK: [u8; 3] = [120, 100, 140];
const WATER: [u8; 3] = [165, 207, 231];

fn rgba(c: [u8; 3]) -> [u8; 4] {
    [c[0], c[1], c[2], 255]
}

/// A 300 x 400 frame of `at(x, y)`.
fn frame(at: impl Fn(usize, usize) -> [u8; 3]) -> Screen {
    let (w, h) = (300usize, 400usize);
    let mut px = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        for x in 0..w {
            px.extend_from_slice(&rgba(at(x, y)));
        }
    }
    Screen {
        w: w as u32,
        h: h as u32,
        rgba: px,
        zoom_milli: 4000,
    }
}

/// Space outside a disk of radius 140 at the middle, paper inside it,
/// and with `lines` a vertical ink line every 16 px inside it.
fn disk(lines: bool) -> Screen {
    frame(|x, y| {
        let (dx, dy) = (x as f64 - 150.0, y as f64 - 200.0);
        match (dx * dx + dy * dy <= 140.0 * 140.0, lines && x % 16 == 0) {
            (false, _) => SPACE,
            (true, true) => INK,
            (true, false) => PAPER,
        }
    })
}

fn name(boxed: Rect, alpha: u8) -> DrawnName {
    DrawnName {
        text: "X".to_string(),
        kind: LabelKind::Country,
        min_zoom: 3,
        at: (0.0, 0.0),
        angle: 0.0,
        boxes: vec![boxed],
        alpha,
        shown: true,
    }
}

#[test]
fn a_blank_globe_disk_on_space_fails_map_content() {
    let v = map_content(&disk(false), &[], (0, 0), Some(SPACE), None, None);
    assert!(!v.pass, "a bare-paper disk on space is a blank map: {v:?}");
    assert_eq!(v.value, 0.0, "{v:?}");
    assert!(v.note.contains("rgb(247, 243, 239)"), "{v:?}");
}

#[test]
fn a_globe_disk_with_content_on_space_passes_map_content() {
    let v = map_content(&disk(true), &[], (0, 0), Some(SPACE), None, None);
    assert!(v.pass, "{v:?}");
    // The disk's blocks hold a line each; the space blocks do not count.
    assert!(v.value > 90.0, "{v:?}");
}

#[test]
fn a_small_blank_globe_disk_on_space_fails_map_content() {
    // Radius 80: space outnumbers paper, so were space counted, it would
    // be the one colour and the whole bare disk content.
    let small = frame(|x, y| {
        let (dx, dy) = (x as f64 - 150.0, y as f64 - 200.0);
        match dx * dx + dy * dy <= 80.0 * 80.0 {
            true => PAPER,
            false => SPACE,
        }
    });
    let v = map_content(&small, &[], (0, 0), Some(SPACE), None, None);
    assert!(!v.pass, "a small bare disk on space is a blank map: {v:?}");
    assert!(v.note.contains("rgb(247, 243, 239)"), "{v:?}");
}

#[test]
fn a_frame_of_space_alone_fails_map_content() {
    let v = map_content(&frame(|_, _| SPACE), &[], (0, 0), Some(SPACE), None, None);
    assert!(!v.pass, "space and no globe is no map: {v:?}");
    assert_eq!(v.value, 0.0, "{v:?}");
    assert!(v.note.contains("space and no globe"), "{v:?}");
}

#[test]
fn a_name_sets_aside_only_its_own_box() {
    // Ink above and left of the name's box, every 16 px in the top
    // 96 rows: none of it lies inside the box (x 100..200, y 200..210).
    let screen = frame(|x, y| match y < 96 && x % 16 == 0 {
        true => [10, 20, 30],
        false => PAPER,
    });
    let boxed = Rect {
        x0: 100,
        y0: 200,
        x1: 200,
        y1: 210,
    };
    let with = map_content(&screen, &[name(boxed, 255)], (0, 0), None, None, None);
    let without = map_content(&screen, &[], (0, 0), None, None, None);
    assert!(without.value > 20.0, "{without:?}");
    assert_eq!(
        with.value, without.value,
        "the name hid content outside its box: {with:?}"
    );
}

#[test]
fn a_name_on_a_later_row_sets_aside_only_its_own_rows() {
    // Ink only on the box's own rows 300..310, left of the box that
    // starts at x 150: the box's row start is y * w + x0, so a start
    // before it swallows this ink, and no other row holds any.
    let screen = frame(
        |x, y| match (300..310).contains(&y) && x < 150 && x % 16 == 0 {
            true => [10, 20, 30],
            false => PAPER,
        },
    );
    let boxed = Rect {
        x0: 150,
        y0: 300,
        x1: 300,
        y1: 310,
    };
    let with = map_content(&screen, &[name(boxed, 255)], (0, 0), None, None, None);
    let without = map_content(&screen, &[], (0, 0), None, None, None);
    assert!(without.value > 0.0, "{without:?}");
    assert_eq!(
        with.value, without.value,
        "the name hid content left of its box: {with:?}"
    );
}

#[test]
fn an_invisible_name_sets_nothing_aside() {
    let screen = frame(|x, _| match x % 16 == 0 {
        true => [10, 20, 30],
        false => PAPER,
    });
    let everywhere = Rect {
        x0: 0,
        y0: 0,
        x1: 300,
        y1: 400,
    };
    let v = map_content(&screen, &[name(everywhere, 0)], (0, 0), None, None, None);
    assert!(
        v.pass && v.value > 50.0,
        "an alpha-0 name hid the map: {v:?}"
    );
}

#[test]
fn the_one_colour_is_the_most_common_not_the_brightest() {
    let screen = frame(
        |x, y| match (100..132).contains(&x) && (100..132).contains(&y) {
            true => PAPER,
            false => SPACE,
        },
    );
    let v = map_content(&screen, &[], (0, 0), None, None, None);
    assert!(v.note.contains("rgb(41, 52, 66)"), "{v:?}");
}

#[test]
fn a_north_pole_frame_in_water_passes_with_the_scenes_reason() {
    let image = "globe-north-pole-1224x2197-z03000";
    let scene = empty_scene(image, WATER).expect("the north pole is an empty scene");
    assert_eq!(scene.colour, WATER);
    let v = map_content(
        &frame(|_, _| WATER),
        &[],
        (0, 0),
        Some(SPACE),
        Some(&scene),
        None,
    );
    assert!(v.pass, "{v:?}");
    assert!(
        v.note.contains(scene.why) && v.note.contains("Arctic"),
        "{v:?}"
    );
}

#[test]
fn a_north_pole_frame_of_bare_paper_fails() {
    let image = "globe-north-pole-1224x2197-z03000";
    let scene = empty_scene(image, WATER).expect("the north pole is an empty scene");
    let v = map_content(
        &frame(|_, _| PAPER),
        &[],
        (0, 0),
        Some(SPACE),
        Some(&scene),
        None,
    );
    assert!(!v.pass, "a blank of paper at the pole still fails: {v:?}");
}

#[test]
fn a_frame_not_named_for_a_scene_gets_no_exception() {
    assert!(empty_scene("globe-ladder-1224x2197-germany-z10000", WATER).is_none());
    assert!(empty_scene("globe-north-pole", WATER).is_none());
    assert!(empty_scene("globe-northpole-z3", WATER).is_none());
}

#[test]
fn a_scene_frame_at_the_limit_passes_as_a_map_not_as_the_scene() {
    // 160 x 160 is 100 blocks; one ink pixel holds one: exactly the
    // limit, which is a map's verdict, not the empty scene's.
    let (w, h) = (160usize, 160usize);
    let mut px = Vec::with_capacity(w * h * 4);
    for i in 0..w * h {
        px.extend_from_slice(&rgba(if i == 0 { INK } else { WATER }));
    }
    let screen = Screen {
        w: w as u32,
        h: h as u32,
        rgba: px,
        zoom_milli: 3000,
    };
    let scene = empty_scene("globe-north-pole-160x160-z03000", WATER).expect("a scene");
    let v = map_content(&screen, &[], (0, 0), Some(SPACE), Some(&scene), None);
    assert_eq!(v.value, 1.0, "{v:?}");
    assert!(v.pass && v.note.contains("blocks beside"), "{v:?}");
}
