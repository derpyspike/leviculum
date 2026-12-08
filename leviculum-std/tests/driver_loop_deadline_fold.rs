//! The std driver never sleeps past the core's next deadline, whichever
//! branch of its event loop called the core last (LV-1448).
//!
//! LV-1440 found one branch (the peer-up arm) that called the core and threw
//! the deadline of its output away, so the work the core asked for waited
//! for the timer's next tick, up to a second. The audit of that fix found
//! five more branches with the same hole. The fix is one fold, at the head
//! of `run_event_loop`'s `loop`, that reads `NodeCore::next_deadline()`
//! under the lock the head takes anyway and pulls `next_poll` to it. Every
//! branch, present or future, passes through it before the loop sleeps
//! again, so none has to remember to fold anything.
//!
//! The behavioural tests in `driver/mod.rs` (`*_paced_*_leaves_at_the_core_
//! deadline`) can only cover the branches that exist today. This guard reads
//! the loop's source and fails when the one fold is gone or a second way to
//! sleep appears beside the guarded one:
//!
//! 1. the head of the loop, between `loop {` and its `tokio::select!`, folds
//!    `next_deadline()` into `next_poll` through `fold_core_deadline`;
//! 2. `fold_core_deadline` is called nowhere else in the loop, so the head is
//!    the one place and no arm grows a private copy that could drift;
//! 3. the loop sleeps on `next_poll` exactly once, and every other sleep in
//!    it waits on an instant named in [`OTHER_WAKES`], none of which is
//!    derived from a core deadline. A new sleep fails here until someone
//!    decides which kind it is.

use std::fs;
use std::path::Path;

/// The sleeps in the loop that are not the core's timer, with what they
/// wait for. `t` is the binding of the `match <wake> { Some(t) => ... }`
/// shape the optional arms share; its wake is checked separately.
const OTHER_WAKES: &[(&str, &str)] = &[
    (
        "retry_wake_instant",
        "the earliest retry-queue head's interface slot (driver state)",
    ),
    (
        "autoconnect_wake",
        "the auto-connect reconcile interval (driver state)",
    ),
    (
        "discovery_announce_wake",
        "the interface-discovery announcer's job interval (driver state)",
    ),
];

/// The periodic storage flush timer, a driver interval.
const FLUSH_WAKE: &str = "next_flush";

fn driver_source() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/driver/mod.rs");
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The code of `src` with every `//` comment removed, line structure kept.
fn strip_comments(src: &str) -> String {
    src.lines()
        .map(|line| match line.find("//") {
            Some(at) => &line[..at],
            None => line,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The body of `run_event_loop`, comments stripped.
fn event_loop_body(src: &str) -> String {
    let start = src
        .find("\nasync fn run_event_loop(")
        .expect("run_event_loop is defined at the top level of driver/mod.rs");
    let len = src[start + 1..]
        .find("\n}\n")
        .expect("run_event_loop's body ends with a closing brace in column 0");
    strip_comments(&src[start..start + 1 + len])
}

/// The loop's head: from `loop {` to the loop's `tokio::select!`.
fn loop_head(body: &str) -> (&str, usize) {
    let loop_at = body
        .find("\n    loop {\n")
        .expect("run_event_loop has its `loop {` at one level of indent");
    let select_at = loop_at
        + body[loop_at..]
            .find("tokio::select!")
            .expect("the loop has a tokio::select!");
    (&body[loop_at..select_at], select_at)
}

#[test]
fn the_loop_head_folds_the_cores_deadline() {
    let src = driver_source();
    let body = event_loop_body(&src);
    let (head, _) = loop_head(&body);
    let fold = head.find("fold_core_deadline(").unwrap_or_else(|| {
        panic!(
            "the head of run_event_loop's loop does not call fold_core_deadline: \
             a branch that calls the core outside the timer would sleep past \
             the core's deadline (LV-1448). Head:\n{head}"
        )
    });
    let call = &head[fold..];
    let call = &call[..call.find(';').unwrap_or(call.len())];
    assert!(
        call.contains("&mut next_poll") && call.contains(".next_deadline()"),
        "the head's fold must fold the core's next_deadline() into next_poll, \
         found: {call}"
    );
}

#[test]
fn the_fold_lives_in_the_loop_head_alone() {
    let src = driver_source();
    let body = event_loop_body(&src);
    let (_, select_at) = loop_head(&body);
    let total = body.matches("fold_core_deadline(").count();
    let in_head = body[..select_at].matches("fold_core_deadline(").count();
    assert_eq!(
        (total, in_head),
        (1, 1),
        "fold_core_deadline must be called once in run_event_loop, in the \
         loop's head; an arm with a fold of its own is a second place that \
         can drift from the first"
    );
}

#[test]
fn the_loop_sleeps_on_the_cores_timer_in_one_place() {
    let src = driver_source();
    let body = event_loop_body(&src);
    let (_, select_at) = loop_head(&body);

    assert!(
        !body.contains("time::sleep("),
        "run_event_loop must not sleep for a duration: every wait is an arm \
         of its select on a named instant"
    );

    let mut on_next_poll = 0;
    let mut on_flush = 0;
    let mut on_other = Vec::new();
    for (at, _) in body.match_indices("sleep_until(") {
        let arg = &body[at + "sleep_until(".len()..];
        let arg = &arg[..arg.find(')').expect("sleep_until call closes")];
        match arg.trim() {
            "next_poll" => {
                assert!(at > select_at, "the timer arm sleeps inside the select");
                on_next_poll += 1;
            }
            FLUSH_WAKE => on_flush += 1,
            "t" => {
                let before = &body[..at];
                let m = before.rfind("match ").expect("`t` is bound by a match");
                let wake = before[m + "match ".len()..]
                    .split_whitespace()
                    .next()
                    .expect("match has a scrutinee");
                assert!(
                    OTHER_WAKES.iter().any(|(name, _)| *name == wake),
                    "run_event_loop sleeps on `{wake}`, which is neither \
                     next_poll nor a driver wake listed in OTHER_WAKES; if it \
                     is derived from a core deadline it must go through \
                     next_poll and the head's fold instead"
                );
                on_other.push(wake.to_string());
            }
            other => panic!(
                "run_event_loop sleeps until `{other}`, which is neither \
                 next_poll nor a listed driver wake; if it is derived from a \
                 core deadline it must go through next_poll and the head's \
                 fold instead"
            ),
        }
    }
    assert_eq!(on_next_poll, 1, "one timer arm sleeps on next_poll");
    assert_eq!(on_flush, 1, "one flush arm sleeps on {FLUSH_WAKE}");
    on_other.sort();
    let mut listed: Vec<String> = OTHER_WAKES.iter().map(|(n, _)| n.to_string()).collect();
    listed.sort();
    assert_eq!(
        on_other, listed,
        "every listed driver wake is slept on once, and nothing else"
    );
}
