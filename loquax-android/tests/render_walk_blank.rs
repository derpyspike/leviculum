//! `map_content` on frames the render walk drew (LV-1009): a frame whose
//! map is one colour fails, whatever the same view shows at rest.
//!
//! The fixtures are the walk's own full-size pictures, byte for byte the
//! screens it judged (`write_png` writes every pixel at full size):
//!
//! - `globe-pinch-at-thumb-1224x2197-f058`: bare paper and the name
//!   "Deutschland" (audits of 2168 and 2184, 2026-11-28/29);
//! - `globe-pinch-out-in-1600x2560-f003`: bare paper, nothing else
//!   (LV-1009, full walk of 2026-11-26);
//! - `globe-pinch-out-in-1080x2400-f054`: bare paper, the name
//!   "Deutschland" and a scrap of border in a corner: as empty to a
//!   person, the case the limit is drawn above;
//! - `window-wheel-in-1800x1320-rest`: a sparse frame of the walks that
//!   shows a map, a country border and a river across the whole screen
//!   and the corner of Berlin's patch, fully drawn (the wheel-in's rest:
//!   `view_covered` 0.000 in the walk of 2026-11-29): the good frame the
//!   limit must let through, at 3.3 %. Until the audit of 2207 this was
//!   the glide's first frame f000, whose scaled view lay inside the
//!   screen (`load_walk.rs`, the wheel exemption of 1441), so its lines
//!   stopped at y 158 and y 1160: not a drawn view.
//!
//! None of these passed through a rule before: `bare_paper` compares with
//! the rest frame, and those rest frames were blank too.

use std::path::PathBuf;

use leviculum_map::labels::{LabelKind, Rect};
use loquax::mapframe::DrawnName;
use loquax_android::render_walk::{frame_rules, FrameFacts, Screen, Verdict};
use loquax_android::schema::MapShown;

/// The rule's name, as the walk's summary writes it.
const MAP_CONTENT: &str = "map_content";

fn frame(name: &str) -> Screen {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/render-walk")
        .join(format!("{name}.png"));
    let file = std::fs::File::open(&path).expect("the fixture");
    let mut reader = png::Decoder::new(std::io::BufReader::new(file))
        .read_info()
        .expect("a png");
    let mut buf = vec![0; reader.output_buffer_size().expect("a size")];
    let info = reader.next_frame(&mut buf).expect("a frame");
    // The globe's frames are written RGB, the window's RGBA.
    let step = match info.color_type {
        png::ColorType::Rgb => 3,
        png::ColorType::Rgba => 4,
        other => panic!("{name}: {other:?}"),
    };
    let rgba = buf[..info.buffer_size()]
        .chunks_exact(step)
        .flat_map(|px| [px[0], px[1], px[2], 255])
        .collect();
    Screen {
        w: info.width,
        h: info.height,
        rgba,
        zoom_milli: 6000,
    }
}

/// The name the frame shows, its box measured on the picture (the
/// bounding box of its ink), in frame pixels with no margin.
fn deutschland((x0, y0, x1, y1): (i32, i32, i32, i32)) -> DrawnName {
    DrawnName {
        text: "Deutschland".to_string(),
        kind: LabelKind::Country,
        min_zoom: 3,
        at: (0.0, 0.0),
        angle: 0.0,
        boxes: vec![Rect { x0, y0, x1, y1 }],
        alpha: 255,
        shown: true,
    }
}

fn content(screen: &Screen, names: &[DrawnName]) -> Verdict {
    let shown = MapShown {
        ok: true,
        w: screen.w,
        h: screen.h,
        zoom: 6,
        zoom_milli: 6000,
        turns: false,
        ..MapShown::default()
    };
    let verdicts = frame_rules(&FrameFacts {
        shown: &shown,
        screen,
        view: (screen.w, screen.h),
        density: 2.75,
        names,
        settled: false,
        space: [41, 52, 66],
        scene: None,
        ground: None,
    });
    let found = verdicts.iter().find(|v| v.rule == MAP_CONTENT).cloned();
    found.unwrap_or_else(|| panic!("no {MAP_CONTENT} verdict among {verdicts:?}"))
}

#[test]
fn a_blank_frame_with_one_name_fails_map_content() {
    let screen = frame("globe-pinch-at-thumb-1224x2197-f058");
    let v = content(&screen, &[deutschland((244, 991, 444, 1025))]);
    assert!(!v.pass, "{v:?}");
    assert_eq!(v.value, 0.0, "the name is all it shows: {v:?}");
}

#[test]
fn a_bare_paper_frame_fails_map_content() {
    let v = content(&frame("globe-pinch-out-in-1600x2560-f003"), &[]);
    assert!(!v.pass, "{v:?}");
    assert_eq!(v.value, 0.0, "{v:?}");
}

#[test]
fn a_scrap_of_border_in_a_corner_is_not_a_map() {
    let screen = frame("globe-pinch-out-in-1080x2400-f054");
    let v = content(&screen, &[deutschland((338, 1190, 592, 1233))]);
    assert!(!v.pass, "{v:?}");
    assert!(v.value > 0.0, "the scrap is content, too little: {v:?}");
}

#[test]
fn borders_across_the_screen_pass_map_content() {
    let v = content(&frame("window-wheel-in-1800x1320-rest"), &[]);
    assert!(v.pass, "{v:?}");
}
