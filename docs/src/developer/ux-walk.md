# The ux walk: a way is a file

Stage 0a of the map's measuring instrument (order 1989). A **way** is
one recorded or scripted user session — the inputs with their times,
the window, the store, the network — as a text file with the extension
`.uxt`, kept under `loquax/tests/ways/`. The collection is the way
book. The **player** (`just ux-walk --play <way>`) drives a way on the
window's real path: the same `App`, scheduler, loader and painter the
window runs, headless, against a local range server. The **recorder**
is `Walk::way()`: every input helper tapes the record it applies, so a
coded session is dumped once and edited as text from then on. Parser,
player and recorder live in `loquax/tests/support/ux_way.rs`; the walk
they drive is the load walk's (`load_walk.rs`, order 1811).

A session Lew runs on his desktop becomes a file, a fuzzer can write
one, and every bug report becomes a way first.

## The file

One record per line. Blank lines and lines starting with `#` are
ignored. The first line is the version, then the header, then the
timed records. Example:

```text
uxt 1
window 1800x1320
scale 1
view 52.4715 13.3 z10000
store patchwork-16
source local
theme light
autoload off

0 rest settled-z10 1500 free
1599 press 900 660
1599 move 860 660
1615 move 820 660
1931 release
3448 wheel 1000 900 660
3692 rest z11 1500 free
```

### The header

| key | meaning |
|-----|---------|
| `uxt 1` | the format version, always the first line |
| `window <w>x<h>` | the map pane in physical pixels, at any `scale`; each side 1 to 8192 |
| `scale <f>` | screen pixels a logical one, 0.25 to 8 (optional, default 1) |
| `view <lat> <lon> z<milli> [rot <deg>]` | the start view: centre in degrees, zoom in thousandths of a step; `rot` is reserved for the globe's turn and must be 0 until a view carries one |
| `store <name>` | the store by NAME, never a path: `fresh` (empty over the two-area archive), `patchwork-<n>` (n overlapping mixed-span cuts), `ladder-<n>` (n wide cuts of the tiered archive), n from 1 to 64; `grown-small` or `grown-<seed>-<minutes>` (a seeded wander's store, 1 to 240 minutes); `lived:<name>` (a directory under `LOQUAX_UX_STORES`) |
| `stores <word>…` | the stores of this way's matrix (optional, default `default`): `own` (the `store` line), `empty` (`fresh`), `default` (`fresh`, `grown-small`, every store present under `LOQUAX_UX_STORES`), or a store name |
| `source local` \| `source throttle <kB/s> <latency_ms>` | the range server at full speed, or throttled |
| `theme light\|dark` | optional, default light |
| `autoload on\|off` | optional, default on |

`window`, `view`, `store` and `source` are required, each at most
once.

### The records

Each record is `<t> <kind> <args…>`, `t` in milliseconds from the
way's start, non-decreasing. The way's start is the instant the store
stands: a builder's cut costs whatever the host makes of it and never
the timeline.

| record | meaning |
|--------|---------|
| `press <x> <y>` / `move <x> <y>` / `release` | the pointer; a drag is press, moves, release |
| `wheel <milli> <x> <y>` | a wheel notch: thousandths of a zoom step and the pointer's position |
| `key <name>` | a map key, any other name refused: `zoom-in`, `zoom-out`, `left`, `right`, `up`, `down`, `fit` |
| `resize <w>x<h>` | the pane resized |
| `rest <label> [<bound_ms> [fill\|free]]` | the walk pauses until the map is at rest and takes its picture; without a bound the fill bound is derived and a fill expected; a bound alone means `fill`, which holds the rest to it, and `free` only takes the picture. The label is a file-name part: letters, digits, `-`, `_`, `.`, not starting with a dot |
| `jump <lat> <lon> <zoom>` | the view jumped, as "show where I am" moves it |
| `settle <zoom> <steps>` | the settle measurement: the longest of the next `steps` steps is kept as that zoom's settle draw |
| `drain <bound_ms>` | step until the loader is idle, at most this long |
| `net down [<bytes>]` / `net up` | the link breaks mid-answer, after that many more bytes (default now) / comes back (every fault ends, the recovery clock starts) |
| `source fault 503` / `source fault stall <bytes>` | the source answers 503 / stalls after that many more bytes |
| `recover` | hands off until the view fills or the recovery bound passes |

### How the format stays readable when it grows

An unknown header key or record kind is an **error with its line
number**, never skipped: a way that says more than its player knows
refuses to half-play. A new key therefore comes together with the
player that knows it, and a change that breaks old players bumps the
version line — explicitly, never silently. Times only grow; a record
that goes back in time is refused. Every number is bounded and every
name checked when the file is parsed, so a hostile value is refused with
its line number instead of reaching the player.

## The player

`ux_way::play` feeds each record once the walk's own clock reaches the
record's time. That clock is virtual: it advances 16 ms a step and never
otherwise, the player waits for the loader's threads before it reads
them, a throttled source is charged to a modelled link, and the frame
budget's ladder is held at its full rung. A way therefore presents the
same frames on a loaded host as on an idle one. A record whose time has
passed, because a rest before it ran long, lands late and is named by
the `input_on_time` rule. Playing writes, under `--out` (default
`target/ux-walk`):

- `frames.tsv` — one line per presented frame: `t_ms`, the view the
  frame shows (during a glide the view it was drawn for), `draw_ms`,
  and what it drew: `tiles` rendered, `memo` rides, `whole` curved
  draws, the tiles it still owes, and its strip image. `draw_ms` is
  measured; every other column is byte-identical between two plays.
- `inputs.tsv` — each input with its scheduled time, the time it was
  applied, and the first presented frame that shows another view than
  the one before it. The frame is empty for an input with no visible
  effect, such as a press or `net down`.
- `full/` — the rest pictures, as the load walk writes them, and
  `trace-<way>.tsv`, the per-frame trace.
- `frames/` — EVERY presented frame as a small numbered image
  (`f00000.png` …, at most 280 px wide): the film strip's food.
  Measured cost: 0.73 MB a minute on the patchwork way, over 7.6 s of
  session. Extrapolated, not measured: a motion-heavy way at 60
  presented frames a second would cost about 8 MB a minute. The strip
  is written outside the step's timing, and stops at 64 MB a way (`STRIP_CAP_BYTES`);
  `strip.txt` says what it wrote and whether it capped.
- the verdict rows, judged by the load walk's rules and the
  known-failures ratchet (order 1994).

`--store <dir>` plays the way over a private copy of a lived-in store
(a map directory as real use leaves it) instead of cutting the header's
named recipe; the given directory is only read. `--out` is emptied, so
it must be empty or an earlier walk's output (marked `.ux-walk-out`),
and it may not equal or contain the store or the way. `--store` belongs
to `--play` alone: given with no mode, with `--grow` or with
`--selftest` it is refused with exit 2 rather than ignored (order 2094).

The command fails when no test ran, when the play stopped before its
completion marker, and when it wrote no verdict rows.

## Equivalence: what "the same walk" means

Two runs are the same walk when they applied the same inputs at the
same times, presented the same frames (how many, each frame's view, its
tiles, memo rides and whole draws), reached the same rests — label,
view, filled, the picture's exact pixels — and have the same rule
results (`ux_way::equivalent`). A drag whose moves were coalesced fails
it, even with the same rests.

The committed ways are held to it against their own recording
(`a_played_way_matches_its_recording`): a way is played, the tape is
dumped through `Walk::way` and parsed, and that recording must play as
the same walk, while a recording that lost an input must not.

## The selftest

`just ux-walk --selftest` (the same tests run in every
`cargo test --features gui`):

- a malformed way is refused with its line number (every damage class:
  wrong version, unknown key or store, time backwards, missing header,
  non-numbers, and each number out of its range), and the well-formed
  control parses;
- a way round-trips through its text, and a played way through its
  recording;
- a way played twice writes the same `frames.tsv`, and a shifted time,
  a coalesced drag and a late input are each detected;
- a store is left untouched, a resize between rests writes its outputs,
  and the strip is not charged to the step.

The command requires exactly the number of tests `ux_way.rs` declares.

`just ux-walk-cli-selftest` checks the command line and the matrix's
judgement without cargo (`scripts/ux_walk_cli_selftest.py`, order 2094):
a fake run writes chosen cells and rows, and `--store` outside `--play`,
a cell with missing rows, a filter that selects nothing, an `--out`
over the stores and the ratchet's completeness are each decided.

## Recording a session

Every `Walk` tapes its inputs. To dump a load-walk session as a way:

```sh
LOQUAX_UX_WALK_DUMP="<set>:<file>" cargo test --release -p loquax \
  --features gui --bins --target "$(rustc -vV | sed -n 's/^host: //p')" \
  gui::ux_way::dump_a_way -- --nocapture
```

A walk whose ground the format cannot say (no named store, a cache cap,
prefilled regions) is refused rather than dumped.

## Lived-in stores and the matrix

Stage 0c (order 1991). `just ux-walk` with no mode plays every way of
the book on each store its `stores` line declares and writes one
directory a cell, `cells.tsv` and `summary.tsv`. A store under
`LOQUAX_UX_STORES` runs at 2560x1377 and 3840x2097, both at scale 1;
any other store runs at the way's own window. Pointer coordinates are
not rescaled. `--only-way A,B` and `--only-store S,T` narrow the run;
a name in either that selects no cell fails the run and is named. A run
with neither filter is a complete run for the known-failures ratchet, so
a listed failure it no longer walks fails it. The matrix fails a played
cell that wrote no verdict rows or another number than `cells.tsv`
counts, and it refuses (exit 2, nothing removed) an `--out` that equals,
holds or lies inside `LOQUAX_UX_STORES`. A lived store that holds no
`.lmr` region is refused with its `lived:<name>` (order 2094).

A way never writes into a fixture: the player copies the store into its
scratch directory, read-only files included. A declared store that is
absent **fails the run with its name**, after the cells that could play
have played, and the summary counts the stores run. Plain `cargo test`
plays no matrix and needs no external directory.

`just ux-walk --grow <seed> --minutes <n> --out <dir>` plays a seeded
wander (pans, zoom ladders, jumps between five places) through the real
loader over a throttled local source and leaves its regions in `<dir>`,
which must be empty or absent. One seed and length give the same names,
bytes and file times. A grown store has the **shape** of a lived-in one
(overlapping regions, mixed spans, low zooms) but not its **weight**:
its tiles are one repeated fixture tile, so 20 minutes leave about 1 MB
where a real store of 170 regions holds 580 MB. A bug that depends on
bytes or real geometry needs a store under `LOQUAX_UX_STORES`.
