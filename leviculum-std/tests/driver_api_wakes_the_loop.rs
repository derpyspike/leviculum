//! A public `ReticulumNode` method that changes the core wakes the event
//! loop, or a deadline it pulls earlier waits for the timer's next tick
//! (LV-1482).
//!
//! The loop folds the core's next deadline once per turn, at its head
//! (LV-1448, `driver_loop_deadline_fold.rs`). A change made through the node
//! API outside the loop reaches that head only when something wakes the
//! loop: an output through `dispatch_committed`, or
//! `ActionTx::wake`. `set_link_keepalive` did neither, so a keepalive pulled
//! 200 ms ahead went out about a second later
//! (`set_link_keepalive_pulling_a_deadline_earlier_is_served_at_it` in
//! `src/driver/mod.rs`).
//!
//! This guard reads every `impl ReticulumNode` block of `src/driver/mod.rs`.
//! A `pub` method that takes the core lock, calls a method leviculum-core
//! declares on `&mut self`, and neither goes through `dispatch_committed`
//! nor calls `action_dispatch_tx.wake()` is red, unless it stands in
//! [`NO_DEADLINE`] with the reason it cannot pull a core deadline earlier.
//! What the deadline reads is `NodeCore::next_deadline`
//! (`leviculum-core/src/node/mod.rs`): `Transport::next_deadline`,
//! `link_next_deadline` and the management announce time.
//!
//! # What the guard sees
//!
//! The shapes in which a public method of `src/driver/mod.rs` reaches the
//! core lock (a census of every `self.inner` in the impl blocks,
//! 2026-12-09), and what the guard does with each:
//!
//! 1. The lock on `self.inner` in the method's own body
//!    (`self.inner.lock_recover()`, on one line or broken over lines): seen.
//! 2. The lock through a local bound to the mutex without locking it
//!    (`let core = Arc::clone(&self.inner);`, `let core = &self.inner;`,
//!    then `core.lock_recover()`): seen. `start` is the one method that
//!    does this today.
//! 3. The lock in another method of the impl, private or public, that the
//!    method calls on `self`, at any depth: seen. The callee's core calls
//!    count for the caller, unless the callee or the caller wakes the loop.
//! 4. The core's `Arc` handed out of the impl: to another type
//!    (`LinkHandle::new`, `PacketSender::new`), to a free function
//!    (`shutdown_flush`, `shared_instance_first_hop_timeout_ms`) or to a
//!    spawned task (`run_event_loop`, `run_path_self_repair`, the RPC
//!    server), and the `pub(crate) fn inner()` accessor: NOT seen. The guard
//!    reads only the impl blocks; what that code does with the lock is its
//!    own. Today the handles and the sender wake the loop through the
//!    `ActionTx` they are given, the free functions read or run at
//!    shutdown, and the tasks are the loop or run beside it on their own
//!    timers. A probe in `a_new_unwoken_mutator_is_caught` holds this limit
//!    true.
//!
//! Also outside what it judges: `pub(crate)` methods (crate-internal API,
//! though they are followed as callees), a method whose body anywhere calls
//! `dispatch_committed` (taken as woken as a whole), and a change made by
//! field assignment or by a core method that takes `&mut` core as an
//! argument instead of `&mut self`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Methods that take the core lock and change state without waking the
/// loop, each with why no deadline `NodeCore::next_deadline` reads can move
/// earlier through it.
const NO_DEADLINE: &[(&str, &str)] = &[
    (
        "start",
        "registers interfaces, their settings and the discovery destination \
         (itself, through initialize_interfaces and \
         build_discovery_announce_wiring) before it spawns the event loop; \
         the loop's first head fold reads whatever deadline they left",
    ),
    (
        "interface_stats",
        "the frequency read pops decayed samples from the per-interface \
         announce and path-request time deques; next_deadline reads none of \
         them",
    ),
    (
        "register_destination",
        "adds a local destination and loads its ratchets; no destination, \
         ratchet or the management announce time is read by next_deadline",
    ),
    (
        "unregister_destination",
        "removes a local destination; a removal can only drop a deadline, \
         and destinations hold none next_deadline reads",
    ),
    (
        "set_announce_control",
        "swaps the announce policy; next_mgmt_announce_ms is left as it is",
    ),
    (
        "remember_identity",
        "stores an identity; no identity entry is read by next_deadline",
    ),
    (
        "remove_path",
        "drops one path; the earliest path expiry over fewer paths is never \
         earlier",
    ),
    (
        "drop_all_paths_via",
        "drops paths; the earliest path expiry over fewer paths is never \
         earlier",
    ),
    (
        "set_interface_announce_cap",
        "changes the cap share only; the queue and its allowed_at_ms, the \
         one deadline a cap contributes, carry over unchanged",
    ),
    (
        "register_request_handler",
        "adds a served path; handlers hold no deadline (pending_requests are \
         the requester's)",
    ),
    (
        "deregister_request_handler",
        "removes a served path; handlers hold no deadline",
    ),
    (
        "set_resource_strategy",
        "sets how a future advertisement is answered; the link's resource \
         deadlines are untouched",
    ),
];

/// A method of an `impl ReticulumNode` block.
struct Method {
    name: String,
    /// Declared `pub` (not `pub(crate)`): the methods the guard judges.
    public: bool,
    body: String,
}

fn std_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The code of `src` with every `//` comment removed, line structure kept.
/// A `//` inside a string literal (a URL, a format string) is code, and a
/// string may run over lines.
fn strip_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    let mut chars = src.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                '\\' => out.extend(chars.next()),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                in_string = true;
                out.push(c);
            }
            // A char literal of a quote or a backslash opens no string.
            '\'' if matches!(chars.peek(), Some('"') | Some('\\')) => {
                out.push(c);
                out.extend(chars.next_if_eq(&'\\'));
                out.extend(chars.next());
            }
            '/' if chars.peek() == Some(&'/') => while chars.next_if(|c| *c != '\n').is_some() {},
            _ => out.push(c),
        }
    }
    out
}

/// The name a method signature line declares, when `line` is one: four
/// spaces, an optional visibility, optional `async`/`const`, then `fn`.
fn method_signature(line: &str) -> Option<(String, bool)> {
    let mut rest = line.strip_prefix("    ")?;
    let mut public = false;
    if let Some(r) = rest.strip_prefix("pub ") {
        public = true;
        rest = r;
    } else if rest.starts_with("pub(") {
        rest = &rest[rest.find(") ")? + 2..];
    }
    for qualifier in ["const ", "async "] {
        rest = rest.strip_prefix(qualifier).unwrap_or(rest);
    }
    let rest = rest.strip_prefix("fn ")?;
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    (!name.is_empty()).then_some((name, public))
}

/// Every method of every top-level `impl ReticulumNode` block, whatever its
/// visibility. rustfmt puts a method's signature at four spaces and its
/// closing brace alone at four spaces, and the block's closing brace in
/// column 0.
fn methods(src: &str) -> Vec<Method> {
    let src = strip_comments(src);
    let mut methods = Vec::new();
    let mut in_impl = false;
    let mut current: Option<Method> = None;
    for line in src.lines() {
        if !in_impl {
            in_impl = line == "impl ReticulumNode {";
            continue;
        }
        if line == "}" {
            in_impl = false;
            continue;
        }
        if let Some(method) = current.as_mut() {
            method.body.push_str(line);
            method.body.push('\n');
            if line == "    }" {
                methods.extend(current.take());
            }
            continue;
        }
        if let Some((name, public)) = method_signature(line) {
            let method = Method {
                name,
                public,
                body: format!("{line}\n"),
            };
            if line.ends_with('}') {
                methods.push(method);
            } else {
                current = Some(method);
            }
        }
    }
    methods
}

/// Every name leviculum-core declares as a method on `&mut self`.
fn core_mut_methods() -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut stack = vec![std_root().join("../leviculum-core/src")];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                collect_mut_methods(&read(&path), &mut names);
            }
        }
    }
    names
}

/// The names of `fn NAME(&mut self` and `fn NAME<..>(&mut self` in `src`,
/// the signature possibly broken over lines.
fn collect_mut_methods(src: &str, names: &mut BTreeSet<String>) {
    let flat: String = src.split_whitespace().collect::<Vec<_>>().join(" ");
    for (at, _) in flat.match_indices("fn ") {
        let rest = &flat[at + 3..];
        let name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            continue;
        }
        let mut after = &rest[name.len()..];
        if after.starts_with('<') {
            let mut depth = 0usize;
            let mut end = 0;
            for (i, c) in after.char_indices() {
                match c {
                    '<' => depth += 1,
                    '>' => {
                        depth -= 1;
                        if depth == 0 {
                            end = i + 1;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            after = &after[end..];
        }
        let after = after.trim_start();
        if after.starts_with("(&mut self") || after.starts_with("( &mut self") {
            names.insert(name);
        }
    }
}

fn is_ident(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// The identifier at the start of `s`.
fn ident(s: &str) -> &str {
    &s[..s.find(|c: char| !is_ident(c)).unwrap_or(s.len())]
}

/// The method names `flat` calls (`.name(`), each with whether every call
/// of it is on `self` (`self.name(`).
fn calls(flat: &str) -> BTreeMap<String, bool> {
    let mut out: BTreeMap<String, bool> = BTreeMap::new();
    for (at, _) in flat.match_indices('.') {
        let name = ident(&flat[at + 1..]);
        if name.is_empty() || !flat[at + 1 + name.len()..].starts_with('(') {
            continue;
        }
        let on_self = flat[..at].ends_with("self")
            && !flat[..at - 4].ends_with(|c: char| is_ident(c) || c == '.');
        let all_self = out.entry(name.to_string()).or_insert(true);
        *all_self &= on_self;
    }
    out
}

/// The locals a method body binds to the core's mutex: `let NAME =
/// <expression naming self.inner>;` where the expression does not lock it
/// (`Arc::clone(&self.inner)`, `&self.inner`, `self.inner.clone()`).
fn core_aliases(body: &str) -> Vec<String> {
    let spaced = body.split_whitespace().collect::<Vec<_>>().join(" ");
    spaced
        .match_indices("let ")
        .filter_map(|(at, _)| {
            let rest = &spaced[at + 4..];
            let rest = rest.strip_prefix("mut ").unwrap_or(rest);
            let name = ident(rest);
            let rhs = rest[name.len()..].trim_start().strip_prefix('=')?;
            let rhs = &rhs[..rhs.find(';').unwrap_or(rhs.len())];
            let names_core = rhs
                .match_indices("self.inner")
                .any(|(i, _)| !rhs[i + "self.inner".len()..].starts_with(|c: char| is_ident(c)));
            (!name.is_empty() && names_core && !rhs.contains("lock_recover"))
                .then(|| name.to_string())
        })
        .collect()
}

/// Whether `flat` (a body without whitespace) locks the core: on
/// `self.inner` itself or on a local bound to it.
fn locks_core(flat: &str, aliases: &[String]) -> bool {
    flat.contains("self.inner.lock_recover()")
        || aliases.iter().any(|alias| {
            flat.match_indices(&format!("{alias}.lock_recover()"))
                .any(|(at, _)| !flat[..at].ends_with(|c: char| is_ident(c) || c == '.'))
        })
}

/// The core `&mut self` methods `name` reaches through the lock without
/// waking the loop: its own, while it locks the core, and those of every
/// method of the impl it calls on `self` that does not wake either. Empty
/// when it wakes the loop (`dispatch_committed` or `ActionTx::wake`).
fn unwoken_reach(
    name: &str,
    all: &BTreeMap<String, &Method>,
    core_mut: &BTreeSet<String>,
    seen: &mut BTreeSet<String>,
) -> BTreeSet<String> {
    let mut reach = BTreeSet::new();
    let Some(method) = all.get(name) else {
        return reach;
    };
    if !seen.insert(name.to_string()) {
        return reach;
    }
    let flat: String = method.body.split_whitespace().collect();
    if flat.contains("dispatch_committed(") || flat.contains("self.action_dispatch_tx.wake()") {
        return reach;
    }
    let calls = calls(&flat);
    if locks_core(&flat, &core_aliases(&method.body)) {
        reach.extend(
            calls
                .iter()
                .filter(|(called, all_self)| !**all_self && core_mut.contains(*called))
                .map(|(called, _)| called.clone()),
        );
    }
    for (called, _) in calls.iter().filter(|(called, _)| all.contains_key(*called)) {
        if flat.contains(&format!("self.{called}(")) {
            reach.extend(unwoken_reach(called, all, core_mut, seen));
        }
    }
    reach
}

/// The public methods of `src` that take the core lock, change the core and
/// do not wake the loop, with the core `&mut self` methods each one calls,
/// itself or through the impl's own methods.
fn unwoken_mutators(src: &str, core_mut: &BTreeSet<String>) -> Vec<(String, Vec<String>)> {
    let methods = methods(src);
    let all: BTreeMap<String, &Method> = methods.iter().map(|m| (m.name.clone(), m)).collect();
    methods
        .iter()
        .filter(|m| m.public)
        .filter_map(|m| {
            let reach = unwoken_reach(&m.name, &all, core_mut, &mut BTreeSet::new());
            (!reach.is_empty()).then(|| (m.name.clone(), reach.into_iter().collect()))
        })
        .collect()
}

fn driver_source() -> String {
    read(&std_root().join("src/driver/mod.rs"))
}

#[test]
fn every_core_mutating_method_wakes_the_loop_or_is_listed() {
    let core_mut = core_mut_methods();
    let src = driver_source();
    let parsed = methods(&src);
    for (name, public) in [("set_link_keepalive", true), ("request_path_paced", false)] {
        assert!(
            parsed.iter().any(|m| m.name == name && m.public == public),
            "the parse of the impl blocks finds {name} (pub: {public})"
        );
    }
    let found = unwoken_mutators(&src, &core_mut);
    println!("UNWOKEN_MUTATORS {found:?}");
    let unlisted: Vec<&(String, Vec<String>)> = found
        .iter()
        .filter(|(name, _)| !NO_DEADLINE.iter().any(|(n, _)| n == name))
        .collect();
    assert!(
        unlisted.is_empty(),
        "these public ReticulumNode methods take the core lock and change the \
         core (the core methods they call are named) without \
         dispatch_committed or action_dispatch_tx.wake(): {unlisted:?}. A \
         change that can pull a deadline NodeCore::next_deadline reads earlier \
         must wake the loop; one that cannot goes into NO_DEADLINE with why"
    );

    let stale: Vec<&str> = NO_DEADLINE
        .iter()
        .map(|(n, _)| *n)
        .filter(|n| !found.iter().any(|(name, _)| name == n))
        .collect();
    assert!(
        stale.is_empty(),
        "NO_DEADLINE names methods that no longer take the lock and change \
         the core unwoken: {stale:?}; drop them from the list"
    );
}

/// A `//` inside a string literal, even one that runs over lines, is not a
/// comment; one after the string is.
#[test]
fn strip_comments_keeps_a_slash_pair_inside_a_string() {
    let src = "let a = \"http://x\"; // gone\nlet b = \"over \\\n  // kept\"; let c = '\"'; // gone too\n";
    assert_eq!(
        strip_comments(src),
        "let a = \"http://x\"; \nlet b = \"over \\\n  // kept\"; let c = '\"'; \n"
    );
}

/// A probe method body that pulls a link's keepalive earlier through a
/// lock taken as `lock`, without waking the loop.
fn mutate_through(lock: &str) -> String {
    format!(
        "        if let Some(link) = {lock}.lock_recover().link_mut(link_id) {{\n            link.set_keepalive_override(Some(5));\n        }}\n"
    )
}

/// `src` with one more `impl ReticulumNode` block holding `methods`.
fn with_probe(src: &str, methods: &str) -> String {
    format!("{src}\nimpl ReticulumNode {{\n{methods}}}\n")
}

/// Whether `unwoken_mutators` reports the method `name` in `src`.
fn reported(src: &str, core_mut: &BTreeSet<String>, name: &str) -> bool {
    unwoken_mutators(src, core_mut)
        .iter()
        .any(|(found, _)| found == name)
}

/// A probe's methods, given the line that wakes the loop (or none).
type Probe<'a> = Box<dyn Fn(&str) -> String + 'a>;

const WAKE: &str = "        self.action_dispatch_tx.wake();\n";

/// The guard catches a method it has never seen, in each shape in which a
/// public method of `src/driver/mod.rs` takes the core lock today (the
/// module doc names them): a probe appended to a copy of the driver's
/// source is reported, and the same probe that wakes the loop is not. The
/// shape the guard cannot follow is probed too, and asserted unseen, so the
/// module doc's limit stays true.
#[test]
fn a_new_unwoken_mutator_is_caught() {
    let core_mut = core_mut_methods();
    assert!(
        core_mut.contains("set_keepalive_override"),
        "the core scan finds Link::set_keepalive_override"
    );
    let src = driver_source();
    let sig = "    pub fn probe_set_keepalive(&self, link_id: &LinkId) {\n";
    let helper_sig = "    fn probe_helper(&self, link_id: &LinkId) {\n";

    // Each recognised shape, unwoken and woken: the body that locks, and the
    // public method that reaches it.
    let shapes: Vec<(&str, Probe<'_>)> = vec![
        (
            "the lock on self.inner in the method",
            Box::new(|wake| format!("{sig}{}{wake}    }}\n", mutate_through("self.inner"))),
        ),
        (
            "the lock through a local Arc::clone of self.inner",
            Box::new(|wake| {
                format!(
                    "{sig}        let core = Arc::clone(&self.inner);\n{}{wake}    }}\n",
                    mutate_through("core")
                )
            }),
        ),
        (
            "the lock through a local reference to self.inner",
            Box::new(|wake| {
                format!(
                    "{sig}        let core = &self.inner;\n{}{wake}    }}\n",
                    mutate_through("core")
                )
            }),
        ),
        (
            "the lock in a private helper method",
            Box::new(|wake| {
                format!(
                    "{sig}        self.probe_helper(link_id);\n{wake}    }}\n\n{helper_sig}{}    }}\n",
                    mutate_through("self.inner")
                )
            }),
        ),
        (
            "the lock two private helpers deep",
            Box::new(|wake| {
                format!(
                    "{sig}        self.probe_outer(link_id);\n{wake}    }}\n\n    fn probe_outer(&self, link_id: &LinkId) {{\n        self.probe_helper(link_id);\n    }}\n\n{helper_sig}{}    }}\n",
                    mutate_through("self.inner")
                )
            }),
        ),
    ];
    for (shape, probe) in &shapes {
        assert!(
            reported(
                &with_probe(&src, &probe("")),
                &core_mut,
                "probe_set_keepalive"
            ),
            "the unwoken probe is reported: {shape}"
        );
        assert!(
            !reported(
                &with_probe(&src, &probe(WAKE)),
                &core_mut,
                "probe_set_keepalive"
            ),
            "the probe that wakes the loop is not reported: {shape}"
        );
    }

    // A helper that wakes the loop itself covers its caller.
    let woken_helper = format!(
        "{sig}        self.probe_helper(link_id);\n    }}\n\n{helper_sig}{}{WAKE}    }}\n",
        mutate_through("self.inner")
    );
    assert!(
        !reported(
            &with_probe(&src, &woken_helper),
            &core_mut,
            "probe_set_keepalive"
        ),
        "a helper that wakes the loop covers the method that calls it"
    );

    // The limit: the core's Arc handed to a free function. The guard does
    // not follow it; the module doc says so.
    let free_fn = format!(
        "{sig}        probe_free(&self.inner, link_id);\n    }}\n}}\n\nfn probe_free(inner: &Arc<Mutex<StdNodeCore>>, link_id: &LinkId) {{\n{}",
        mutate_through("inner")
    );
    assert!(
        !reported(
            &with_probe(&src, &free_fn),
            &core_mut,
            "probe_set_keepalive"
        ),
        "the core handed to a free function is reported now: the module doc's \
         limit no longer holds, say what the guard sees"
    );
}
