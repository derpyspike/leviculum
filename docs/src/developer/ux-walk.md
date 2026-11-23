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
| `window <w>x<h>` | the map pane in pixels |
| `scale <f>` | screen pixels a logical one (optional, default 1) |
| `view <lat> <lon> z<milli> [rot <deg>]` | the start view: centre in degrees, zoom in thousandths of a step; `rot` is reserved for the globe's turn and must be 0 until a view carries one |
| `store <name>` | the store by NAME, never a path: `fresh` (empty over the two-area archive), `patchwork-<n>` (n overlapping mixed-span cuts), `ladder-<n>` (n wide cuts of the tiered archive) |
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
| `key <name>` | a map key: `zoom-in`, `zoom-out`, `left`, `right`, `up`, `down`, `fit` |
| `resize <w>x<h>` | the pane resized |
| `rest <label> [<bound_ms> fill\|free]` | the walk pauses until the map is at rest and takes its picture; without a bound the fill bound is derived and a fill expected; `fill` holds the rest to the bound, `free` only takes the picture |
| `jump <lat> <lon> <zoom>` | the view jumped, as "show where I am" moves it |
| `settle <zoom> <steps>` | the settle measurement: the longest of the next `steps` steps is kept as that zoom's settle draw |
| `drain <bound_ms>` | step until the loader is idle, at most this long |
| `net down` / `net up` | the link breaks mid-answer / comes back (every fault ends, the recovery clock starts) |
| `source fault 503` / `source fault stall <bytes>` | the source answers 503 / stalls after that many more bytes |
| `recover` | hands off until the view fills or the recovery bound passes |

### How the format stays readable when it grows

An unknown header key or record kind is an **error with its line
number**, never skipped: a way that says more than its player knows
refuses to half-play. A new key therefore comes together with the
player that knows it, and a change that breaks old players bumps the
version line — explicitly, never silently. Times only grow; a record
that goes back in time is refused.

## The player

`Walk::play` feeds each record once the walk's own clock reaches the
record's time. Times are the INPUT's times: on a loaded host a record
lands late, never early and never reordered, so a way runs the same
walk there. Playing writes, under `--out` (default `target/ux-walk`):

- `frames.tsv` — one line per presented frame: `t_ms`, the view the
  frame shows (during a glide the view it was drawn for), `draw_ms`,
  and what it drew: `tiles` rendered, `memo` rides, `whole` curved
  draws, the tiles it still owes, and its strip image.
- `inputs.tsv` — each input with its time and the presented frame
  that first reflected it.
- `full/` — the rest pictures, as the load walk writes them, and
  `trace-<way>.tsv`, the per-frame trace.
- `frames/` — EVERY presented frame as a small numbered image
  (`f00000.png` …, at most 280 px wide): the film strip's food.
  Measured cost: about 0.8 MB a minute of session on the patchwork
  way; a motion-heavy way at 60 presented frames a second costs about
  8 MB a minute. The strip stops at 64 MB a way (`STRIP_CAP_BYTES`);
  `strip.txt` says what it wrote and whether it capped.
- the verdict rows, judged by the load walk's rules and the
  known-failures ratchet (order 1994).

`--store <dir>` plays the way over a lived-in store (a map directory
as real use leaves it) instead of cutting the header's named recipe;
the header still says what the way expects.

## Equivalence: what "the same walk" means

Two runs are the same walk when they have the same inputs at the same
tape times, the same rests — label, view, filled, the picture's exact
pixels — and the same rule results (`ux_way::equivalent`). This is
what the recorder/player round trip is held to: the committed
`patchwork` and `settle-ladder` ways were proven against their coded
sessions this way before the coded twins were deleted (order 1989),
and `run_set`'s quick and full sets have played the files since.

The per-frame trace is deliberately NOT part of identity: `frames.tsv`
carries wall-clock draw times, and which step a glide frame samples or
whether two moves coalesce into one draw is the real-time path's
business. Those columns are measurement. A player with a virtual clock
could pin them too; that is a later order's concern.

## The selftest

`just ux-walk --selftest` (the same tests run in every
`cargo test --features gui`):

- a malformed way is refused with its line number (every damage class:
  wrong version, unknown key, unknown record, time backwards, missing
  header, a word that is not a number), and the well-formed control
  parses;
- a way round-trips through its text;
- a way played twice gives the same walk, and a way with a shifted
  input time fails the equivalence — the positive control that the
  comparison sees time.

## Recording a session

Every `Walk` tapes its inputs. To dump a load-walk session as a way:

```sh
LOQUAX_UX_WALK_DUMP="<set>:<file>" cargo test --release -p loquax \
  --features gui --bins --target "$(rustc -vV | sed -n 's/^host: //p')" \
  gui::ux_way::dump_a_way -- --nocapture
```

and to prove a way against a session set
(`LOQUAX_UX_WALK_MATCH="<set>:<file>"`, test
`a_played_way_matches_its_session`). This is also what the flight
recorder (the next order) writes.
