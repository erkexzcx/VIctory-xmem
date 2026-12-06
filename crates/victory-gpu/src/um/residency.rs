use super::*;
use std::sync::atomic::AtomicU8;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

const TICK: Duration = Duration::from_millis(200);
const COLD: u8 = 150;
const NEVER: u64 = 600;
const BUSY: usize = 512;
const WHOLE: usize = 64 << 20;
const READ: usize = 4096;
const PROBATION: u8 = 10;
const WARM: u8 = 2;
const STALE: u8 = 16;
const RESERVE: u64 = 768 << 20;
const LOW: u64 = 384 << 20;
const RUN: usize = 16;
/// Default of [`wave`]: a pass every second tick (400 ms). Every fifth
/// (one a second) left hot pages waiting up to a second for their move.
const WAVE: u64 = 2;
/// Default of [`most`]: 512 pages (32 MiB) a pass, some 80 MiB/s with
/// [`WAVE`]. 128 pages a pass, one pass a second, moved 8 MiB/s against the
/// 4 GB of the card the title may hold: minutes to follow a scene cut.
const MOST: usize = 512;
/// Pages that go down in a wave for a touch of the title's or a read of ours
/// ([`note_cpu_access`]): a wave holds `lazy::moving` while its pages move (36
/// to 150 us each in run play-1201), and the title's first touches of its
/// pages wait for it.
const DOWN_MOST: usize = 512;

/// Ticks between passes that move pages: `VICTORY_PAGE_PASS_MS` (rounded to
/// whole ticks, 200 ms to 5 s), else [`WAVE`].
fn wave() -> u64 {
    static ON: OnceLock<u64> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_PAGE_PASS_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(WAVE, |ms| (ms / TICK.as_millis() as u64).clamp(1, 25))
    })
}

/// Pages a pass moves at most, up and down for room together:
/// `VICTORY_PAGE_MOVE_MB` (1 to 1024 MiB), else [`MOST`]. A pass's moves
/// reach the card at the kick that ends it, so more of them make that kick
/// take longer.
fn most() -> usize {
    static ON: OnceLock<usize> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("VICTORY_PAGE_MOVE_MB")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(MOST, |mb| ((mb.clamp(1, 1024) << 20) / K64 as u64) as usize)
    })
}
const RETIRES: usize = 48;
const VIEWS: usize = 4;
const MOST_POOLS: usize = 255;

/// `VICTORY_RESIDENCY_STICKY=1` (off unless asked): stop the page
/// ping-pong. On the downtown route of #554, 121k pages went up a run and
/// 100k (82%) came back down because the processor touched them, 27% of those
/// within two seconds, none for room; nearly all of them went up never
/// touched by the processor, so the per-page strikes and probation, which
/// only begin after a first bounce, never stopped the first round trip.
/// With the switch:
/// - a pool that is not write-combined, whose recent promotions number
///   [`STICKY_FLOOR`] or more and came back for a touch half the time or
///   more, is gated: only its [`STICKY_PROBE`] hottest candidates go up a
///   pass (so its share stays known), until the share falls under a
///   quarter. Recent promotions and touch-backs are halved every
///   [`STICKY_DECAY_MS`]. Warm promotions are gated as well as the seen ones;
/// - a page that a touch brought down waits [`STICKY_COOL_MS`] of wall time
///   before it goes up again;
/// - at most [`STICKY_DOWN_MOST`] pages go down for a touch a pass (was
///   [`DOWN_MOST`]); the rest stay marked, and on the card, for the next.
fn sticky() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::switch::on("VICTORY_RESIDENCY_STICKY");
        if on {
            tracing::info!(
                down_most = STICKY_DOWN_MOST,
                cool_ms = STICKY_COOL_MS,
                decay_ms = STICKY_DECAY_MS,
                probe = STICKY_PROBE,
                "page residency: pools whose promoted pages the processor touches back are gated (VICTORY_RESIDENCY_STICKY=1)"
            );
        }
        on
    })
}

/// [`sticky`] turned off for now by the capture folder (diagnostics builds,
/// `crate::capture::live_switch`).
static STICKY_OFF: AtomicBool = AtomicBool::new(false);

/// [`sticky`]'s gate, cool-down and cap, each turned off for now by its
/// file in the capture folder (diagnostics builds): `sticky-gate-off`,
/// `sticky-cool-off`, `sticky-cap-off`.
fn sticky_parts(sticky: bool) -> (bool, bool, bool) {
    #[cfg(feature = "diagnostics")]
    {
        static WAS: [AtomicBool; 3] = [const { AtomicBool::new(false) }; 3];
        let mut on = [sticky; 3];
        for (k, name) in ["sticky-gate-off", "sticky-cool-off", "sticky-cap-off"]
            .into_iter()
            .enumerate()
        {
            let off = crate::capture::live_switch(name);
            if WAS[k].swap(off, Ordering::Relaxed) != off {
                tracing::info!(off, "page residency: {name} turned by the capture folder");
            }
            on[k] = sticky && !off;
        }
        (on[0], on[1], on[2])
    }
    #[cfg(not(feature = "diagnostics"))]
    (sticky, sticky, sticky)
}

/// [`sticky`]: touch-demotions a pass.
const STICKY_DOWN_MOST: usize = 64;
/// [`sticky`]: a page a touch brought down stays down so long.
const STICKY_COOL_MS: u64 = 10_000;
/// [`sticky`]: a pool's recent promotions and touch-backs are halved so often.
const STICKY_DECAY_MS: u64 = 2_000;
/// [`sticky`]: pages a gated pool still sends up a pass, its hottest.
const STICKY_PROBE: usize = 16;
/// [`sticky`]: a pool's recent promotions before its touch-back share counts.
const STICKY_FLOOR: u64 = 64;

/// [`sticky`]'s gate for a pool with `ups` recent promotions and `backs`
/// recent touch-backs, `gated` before: on at half, off under a quarter.
fn gate_for(gated: bool, ups: u64, backs: u64) -> bool {
    if ups < STICKY_FLOOR {
        // Too few to tell: as it was (a gated pool sends only its probes).
        return gated;
    }
    if gated {
        backs.saturating_mul(4) >= ups
    } else {
        backs.saturating_mul(2) >= ups
    }
}

/// `VICTORY_KICK_SPLIT=<pages>` (unset or 0: off): the moves of a pass go to
/// the card in kicks of at most so many pages. Each chunk is prepared,
/// placed under `lazy::moving` and kicked (the kick waits for its moves)
/// before the next, so no kick validates more than that while it holds the
/// VM's root reservation (57-145 us a page measured), which the title's
/// submissions and every CPU fault on a mapping of the card's wait behind.
/// Without it a pass is one kick.
fn kick_split() -> usize {
    static PAGES: OnceLock<usize> = OnceLock::new();
    #[cfg(feature = "diagnostics")]
    {
        static OFF: crate::capture::Live = crate::capture::Live::new(
            "kick-split-off",
            "page residency: VICTORY_KICK_SPLIT turned off",
        );
        if OFF.on() {
            return 0;
        }
    }
    *PAGES.get_or_init(|| {
        let pages = std::env::var("VICTORY_KICK_SPLIT")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map_or(0, |n| n.min(16384) as usize);
        if pages != 0 {
            tracing::info!(
                pages,
                "page residency: a pass's moves are kicked in chunks (VICTORY_KICK_SPLIT)"
            );
        }
        pages
    })
}

/// [`kick_split`]: consecutive chunks of runs of `pages` pages each, each
/// chunk at most `most` pages (a run larger than that is a chunk alone);
/// `most` 0: one chunk.
fn chunks(pages: &[usize], most: usize) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    if pages.is_empty() {
        return out;
    }
    if most == 0 {
        out.push(0..pages.len());
        return out;
    }
    let (mut start, mut sum) = (0, 0);
    for (k, &n) in pages.iter().enumerate() {
        if k > start && sum + n > most {
            out.push(start..k);
            (start, sum) = (k, 0);
        }
        sum += n;
    }
    out.push(start..pages.len());
    out
}

/// [`sticky`] and [`kick_split`] counts for [`line`], since the start.
static TOUCH_BACKS: AtomicU64 = AtomicU64::new(0);
static REPROMOTED: AtomicU64 = AtomicU64::new(0);
static REPROMOTED_QUICK: AtomicU64 = AtomicU64::new(0);
static STICKY_CAPPED: AtomicU64 = AtomicU64::new(0);
static COOLED: AtomicU64 = AtomicU64::new(0);
static GATED: AtomicU64 = AtomicU64::new(0);
static PROBES: AtomicU64 = AtomicU64::new(0);
static KICKS: AtomicU64 = AtomicU64::new(0);
static KICK_PAGES: AtomicU64 = AtomicU64::new(0);
static KICK_MOST: AtomicU64 = AtomicU64::new(0);
static KICK_US_MOST: AtomicU64 = AtomicU64::new(0);

/// A page of `paged` on the card was touched (by the title or by a read of
/// ours) for the first time since it came there: a touch-back if it was
/// promoted, not opened on the card.
fn touched_back(paged: &Paged, index: usize) {
    if paged.promoted[index].load(Ordering::Relaxed) != 0 {
        paged.recent_backs.fetch_add(1, Ordering::Relaxed);
        TOUCH_BACKS.fetch_add(1, Ordering::Relaxed);
    }
}

const ON_CARD: u8 = 1;
const RETIRED: u8 = 2;
const CROWDED: u8 = 4;
const TOUCHED: u8 = 8;
const STRIKES: u8 = 0xf0;
/// Strikes after which a page stays in the PC's memory: the processor (the
/// title, or our reads of it) took it down this many times, each time after
/// its probation. Its probation doubled each time but stopped at 51 s, and
/// such pages went up and down for as long as the game ran: session
/// play-1202-2047 took 39,412 down for a touch (11,327 within two seconds of
/// going up) and read 2.2 GB of title memory on the card at about 100 MB/s, in
/// 5 s windows of 20-30 ms a frame.
const SETTLED: u8 = 4;

const UP: usize = 0;
const DOWN_COLD: usize = 1;
const DOWN_ROOM: usize = 2;
const DOWN_TOUCHED: usize = 3;
const RETIRINGS: usize = 4;
const STRUCK: usize = 5;
const MOVE_MICROS: usize = 6;
const WAITING: usize = 7;
const HEATED: usize = 8;
const NOT_PLACED: usize = 9;
const HELD_BACK: usize = 10;
const FREE_MB: usize = 11;
const UP_SEEN: usize = 12;
const QUICK_RETURN: usize = 13;
const PASS_MICROS: usize = 14;
const DECAYED: usize = 15;
const QUICK_MS: u64 = 2_000;

static PRESENT_US: AtomicU64 = AtomicU64::new(0);

// What follows down to `Bucket` is for the log alone (`Paged::note`): nothing
// that moves pages reads it.
/// The bits of a page's note that say how it came to the card.
const ORIGIN: u8 = 3;
/// The pool was opened on the card with the page in it.
const OPENED: u8 = 0;
/// It went up never touched by the processor at the title's address.
const UNTOUCHED: u8 = 1;
/// It went up after the processor's mapping was taken away and watched.
const WATCHED: u8 = 2;
/// It went back up in a pool the title maps write-combined.
const COMBINED: u8 = 3;
/// Something marked the page as read by the card ([`heat`]) since it came
/// to the card.
const HEATED_UP: u8 = 4;

/// Pages that came to the card, by origin (`OPENED` to `COMBINED`).
static UP_FROM: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// Of them, those a touch of the processor's brought back down.
static BACK_FROM: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// Pages marked as read by the card in the last tick, and the ticks so far
/// (their sum is `COUNTS[HEATED]`).
static LAST_HEATED: AtomicU64 = AtomicU64::new(0);
static TICKS: AtomicU64 = AtomicU64::new(0);

/// How a page that goes up now came to: `flags` are its flags before the
/// move, `combined` whether the title maps its pool write-combined.
fn origin_of(combined: bool, flags: u8) -> u8 {
    if combined {
        COMBINED
    } else if flags & RETIRED != 0 {
        WATCHED
    } else {
        UNTOUCHED
    }
}

/// What is known of the card's reads of a page on the card.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Bucket {
    /// Marked as read by the card since it came to the card.
    Heated = 0,
    /// Never marked, but the card was pointed at one of its addresses
    /// (`lazy::want`), or it is shown at more addresses than are kept
    /// (`CROWDED`) and so may have been.
    Pointed = 1,
    /// Shown at a title address, never marked and never pointed at.
    Neither = 2,
    /// Shown at no title address.
    Nowhere = 3,
}

/// The bucket of a page with `flags` and `note`; `mapped`: it is shown at a
/// title address, `wanted`: the card was pointed at one of them. `None` for
/// a page in the PC's memory.
fn bucket(flags: u8, note: u8, mapped: bool, wanted: bool) -> Option<Bucket> {
    if flags & ON_CARD == 0 {
        None
    } else if note & HEATED_UP != 0 {
        Some(Bucket::Heated)
    } else if wanted || flags & CROWDED != 0 {
        Some(Bucket::Pointed)
    } else if mapped {
        Some(Bucket::Neither)
    } else {
        Some(Bucket::Nowhere)
    }
}

fn bucket_of(paged: &Paged, index: usize) -> Option<Bucket> {
    let (mut mapped, mut wanted) = (false, false);
    for view in paged.views_of(index) {
        mapped = true;
        wanted |= lazy::wanted_at(view);
    }
    bucket(
        paged.flags[index].load(Ordering::Relaxed),
        paged.note[index].load(Ordering::Relaxed),
        mapped,
        wanted,
    )
}

pub(crate) fn adaptive() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::switch::on("VICTORY_PAGE_ADAPTIVE"))
}

pub(crate) fn present_interval(interval: Duration) {
    let us = interval.as_micros() as u64;
    // Long gaps also include paused or occluded windows.
    if us < 250_000 {
        PRESENT_US.fetch_max(us, Ordering::Relaxed);
    }
}

fn next_budget(pages: usize, maximum: usize, move_us: u64, interval_us: u64) -> usize {
    let minimum = RUN.min(maximum);
    if move_us > 2_000 || move_us > 500 && interval_us > 50_000 {
        (pages / 2).max(minimum)
    } else if move_us < 1_000 && (1..=40_000).contains(&interval_us) {
        (pages + (pages / 8).max(1)).min(maximum)
    } else {
        pages
    }
}

struct Paged {
    window: usize,
    bytes: u64,
    opened: u64,
    combined: AtomicBool,
    age: Box<[AtomicU8]>,
    hits: Box<[AtomicU8]>,
    flags: Box<[AtomicU8]>,
    quiet: Box<[AtomicU8]>,
    promoted: Box<[AtomicU64]>,
    views: Box<[AtomicU32]>,
    /// For the log alone: `ORIGIN` and `HEATED_UP`.
    note: Box<[AtomicU8]>,
    /// When a touch last brought the page down (`host::now_ms`), 0 never or
    /// since it went up again ([`sticky`]).
    down_at: Box<[AtomicU64]>,
    /// Promotions and touch-backs of late ([`touched_back`]), halved every
    /// [`STICKY_DECAY_MS`]; counted whether or not [`sticky`] is on.
    recent_ups: AtomicU64,
    recent_backs: AtomicU64,
    /// [`gate_for`]'s state, and since when (`host::now_ms`, 0 not gated).
    gated: AtomicBool,
    gated_since: AtomicU64,
    /// Pages our own reads went through ([`read_through`]): texture refreshes
    /// and copies of buffers read them again later, and a read of one on the
    /// card goes at the bus's ~100 MB/s. They stay off the moves of `seen`
    /// pages.
    ours: Box<[AtomicBool]>,
}

impl Paged {
    fn pages(&self) -> usize {
        self.flags.len()
    }

    fn page_bytes(&self, index: usize) -> u64 {
        (self.bytes - (index * K64) as u64).min(K64 as u64)
    }

    fn views_of(&self, index: usize) -> impl Iterator<Item = usize> + '_ {
        self.views[index * VIEWS..(index + 1) * VIEWS]
            .iter()
            .map(|v| v.load(Ordering::Acquire) as usize)
            .filter(|&v| v != 0)
            .map(|v| v << 16)
    }
}

static POOLS: RwLock<Vec<Option<Arc<Paged>>>> = RwLock::new(Vec::new());
static HEAT: [AtomicU64; PAGES / 64] = [const { AtomicU64::new(0) }; PAGES / 64];
static FORWARD: [AtomicU32; PAGES] = [const { AtomicU32::new(0) }; PAGES];
static COUNTS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
static ACTIVE: AtomicBool = AtomicBool::new(false);
static SAMPLING: AtomicBool = AtomicBool::new(false);
static SEEN: [AtomicU64; 1 << 13] = [const { AtomicU64::new(0) }; 1 << 13];
static ROUND: AtomicU64 = AtomicU64::new(0);
static BUSY_TICKS: AtomicU64 = AtomicU64::new(0);

fn count(what: usize, n: u64) {
    COUNTS[what].fetch_add(n, Ordering::Relaxed);
}

fn pool(id: usize) -> Option<Arc<Paged>> {
    POOLS
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
        .cloned()
        .flatten()
}

fn forward(page: usize) -> Option<(usize, usize)> {
    match FORWARD.get(page)?.load(Ordering::Acquire) {
        0 => None,
        word => Some(((word >> 24) as usize - 1, (word & 0xff_ffff) as usize)),
    }
}

/// Diagnostics: the pool and index of the page of title memory at `at`, its
/// flags (`ON_CARD` 1, `RETIRED` 2, `CROWDED` 4, `TOUCHED` 8, strikes in
/// the high four bits) and its age.
#[cfg(feature = "diagnostics")]
pub(crate) fn page_state(at: usize) -> Option<(usize, usize, u8, u8)> {
    let (id, index) = forward(at >> 16)?;
    let paged = pool(id).filter(|p| index < p.pages())?;
    Some((
        id,
        index,
        paged.flags[index].load(Ordering::Relaxed),
        paged.age[index].load(Ordering::Relaxed),
    ))
}

pub(super) fn takes(id: usize, bytes: u64) -> bool {
    id < MOST_POOLS && bytes.div_ceil(K64 as u64) <= 0xff_ffff
}

pub(super) fn opened(id: usize, window: usize, bytes: u64, card: bool, combined: bool) {
    let pages = bytes.div_ceil(K64 as u64) as usize;
    let bytes_of = |n: usize| {
        (0..n)
            .map(|_| AtomicU8::new(0))
            .collect::<Box<[AtomicU8]>>()
    };
    let paged = Arc::new(Paged {
        window,
        bytes,
        opened: BUSY_TICKS.load(Ordering::Relaxed),
        combined: AtomicBool::new(combined),
        age: (0..pages).map(|_| AtomicU8::new(u8::MAX)).collect(),
        hits: bytes_of(pages),
        flags: (0..pages)
            .map(|_| AtomicU8::new(if card { ON_CARD } else { 0 }))
            .collect(),
        quiet: bytes_of(pages),
        promoted: (0..pages).map(|_| AtomicU64::new(0)).collect(),
        views: (0..pages * VIEWS).map(|_| AtomicU32::new(0)).collect(),
        note: bytes_of(pages),
        down_at: (0..pages).map(|_| AtomicU64::new(0)).collect(),
        recent_ups: AtomicU64::new(0),
        recent_backs: AtomicU64::new(0),
        gated: AtomicBool::new(false),
        gated_since: AtomicU64::new(0),
        ours: (0..pages).map(|_| AtomicBool::new(false)).collect(),
    });
    if card {
        UP_FROM[OPENED as usize].fetch_add(pages as u64, Ordering::Relaxed);
    }
    let mut pools = POOLS.write().unwrap_or_else(|e| e.into_inner());
    if pools.len() <= id {
        pools.resize(id + 1, None);
    }
    pools[id] = Some(paged);
    drop(pools);
    if !ACTIVE.swap(true, Ordering::AcqRel) {
        #[cfg(feature = "diagnostics")]
        super::audit::start();
        let spawned = std::thread::Builder::new()
            .name("page residency".into())
            .spawn(govern);
        if spawned.is_err() {
            ACTIVE.store(false, Ordering::Release);
        }
    }
}

pub(super) fn closed(id: usize) -> Option<u64> {
    let paged = POOLS
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .get_mut(id)
        .and_then(Option::take)?;
    Some(
        (0..paged.pages())
            .filter(|&index| paged.flags[index].load(Ordering::Acquire) & ON_CARD != 0)
            .map(|index| paged.page_bytes(index))
            .sum(),
    )
}

pub(super) fn combined(id: usize) {
    if let Some(paged) = pool(id) {
        paged.combined.store(true, Ordering::Release);
    }
}

pub(super) fn shown(id: usize, offset: u64, len: usize, at: usize) {
    let Some(paged) = pool(id) else {
        return;
    };
    let first = (offset / K64 as u64) as usize;
    for k in 0..len.div_ceil(K64) {
        let (index, page) = (first + k, (at >> 16) + k);
        if index >= paged.pages() || page >= PAGES {
            break;
        }
        FORWARD[page].store(((id as u32 + 1) << 24) | index as u32, Ordering::Release);
        let slots = &paged.views[index * VIEWS..(index + 1) * VIEWS];
        let placed = slots.iter().any(|slot| {
            let held = slot.load(Ordering::Acquire);
            held == page as u32
                || (held == 0
                    && slot
                        .compare_exchange(0, page as u32, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok())
        });
        if !placed {
            paged.flags[index].fetch_or(CROWDED, Ordering::AcqRel);
        }
        if paged.flags[index].load(Ordering::Acquire) & ON_CARD != 0 {
            mark_vram(page << 16, K64, true);
        }
    }
}

pub(super) fn hidden(id: usize, offset: u64, len: usize, at: usize) {
    let paged = pool(id);
    let first = (offset / K64 as u64) as usize;
    for k in 0..len.div_ceil(K64) {
        let (index, page) = (first + k, (at >> 16) + k);
        if page >= PAGES {
            break;
        }
        let word = ((id as u32 + 1) << 24) | index as u32;
        let _ = FORWARD[page].compare_exchange(word, 0, Ordering::AcqRel, Ordering::Acquire);
        let Some(paged) = paged.as_ref().filter(|p| index < p.pages()) else {
            continue;
        };
        for slot in &paged.views[index * VIEWS..(index + 1) * VIEWS] {
            let _ = slot.compare_exchange(page as u32, 0, Ordering::AcqRel, Ordering::Acquire);
        }
    }
    mark_vram(at, len, false);
}

pub(crate) fn heat(at: usize, len: usize) {
    if len == 0 || len >= WHOLE || at >= SPACE.1 || !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let (first, last) = (at >> 16, (at.saturating_add(len).min(SPACE.1) - 1) >> 16);
    for word in first / 64..=last / 64 {
        let low = if word == first / 64 { first % 64 } else { 0 };
        let high = if word == last / 64 { last % 64 } else { 63 };
        let mask = (u64::MAX << low) & (u64::MAX >> (63 - high));
        if HEAT[word].load(Ordering::Relaxed) & mask != mask {
            HEAT[word].fetch_or(mask, Ordering::Relaxed);
        }
    }
}

pub fn window_on_card(at: usize, len: usize) -> bool {
    let pools = POOLS.read().unwrap_or_else(|e| e.into_inner());
    pools
        .iter()
        .flatten()
        .find(|p| at >= p.window && at - p.window < p.bytes as usize)
        .is_some_and(|p| {
            let first = (at - p.window) / K64;
            let last = ((at - p.window + len.max(1) - 1) / K64).min(p.pages() - 1);
            (first..=last).any(|index| p.flags[index].load(Ordering::Relaxed) & ON_CARD != 0)
        })
}

pub(crate) fn sampling() -> bool {
    SAMPLING.load(Ordering::Relaxed)
}

pub(crate) fn fresh(key: u64) -> bool {
    let hash = (key ^ ROUND.load(Ordering::Relaxed)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let (word, bit) = (
        (hash >> 40) as usize & (SEEN.len() - 1),
        1u64 << (hash >> 58),
    );
    SEEN[word].load(Ordering::Relaxed) & bit == 0
        && SEEN[word].fetch_or(bit, Ordering::Relaxed) & bit == 0
}

fn placed(paged: &Paged, index: usize, card: bool) {
    let was = if card {
        paged.flags[index].fetch_or(ON_CARD, Ordering::AcqRel)
    } else {
        paged.flags[index].fetch_and(!ON_CARD, Ordering::AcqRel)
    };
    if (was & ON_CARD != 0) == card {
        return;
    }
    let bytes = paged.page_bytes(index);
    if card {
        LIVE_VRAM.fetch_add(bytes, Ordering::Relaxed);
        STATS[1].fetch_add(bytes, Ordering::Relaxed);
        STATS[0].fetch_sub(bytes, Ordering::Relaxed);
    } else {
        LIVE_VRAM.fetch_sub(bytes, Ordering::Relaxed);
        STATS[0].fetch_add(bytes, Ordering::Relaxed);
        STATS[1].fetch_sub(bytes, Ordering::Relaxed);
    }
    for view in paged.views_of(index) {
        mark_vram(view, K64, card);
    }
}

/// Sends the moves placed so far (`pages` of them) to the card and waits for
/// them.
fn kick(pages: u64) {
    if let Some(um) = get() {
        let started = Instant::now();
        um.place(0, 0, 0, false, false);
        let us = started.elapsed().as_micros() as u64;
        count(MOVE_MICROS, us);
        KICKS.fetch_add(1, Ordering::Relaxed);
        KICK_PAGES.fetch_add(pages, Ordering::Relaxed);
        KICK_MOST.fetch_max(pages, Ordering::Relaxed);
        KICK_US_MOST.fetch_max(us, Ordering::Relaxed);
    }
}

fn place(paged: &Paged, first: usize, n: usize, card: bool, later: bool) -> bool {
    let Some(um) = get() else {
        return false;
    };
    let len = (n * K64).min((paged.bytes - (first * K64) as u64) as usize);
    let started = Instant::now();
    let moved = um.place(paged.window, (first * K64) as u64, len, card, later);
    count(MOVE_MICROS, started.elapsed().as_micros() as u64);
    if !moved {
        count(NOT_PLACED, n as u64);
        return false;
    }
    for index in first..first + n {
        placed(paged, index, card);
    }
    true
}

pub(super) fn touched(at: usize) {
    let Some((id, index)) = forward(at >> 16) else {
        return;
    };
    let Some(paged) = pool(id).filter(|p| index < p.pages()) else {
        return;
    };
    if paged.combined.load(Ordering::Relaxed) {
        return;
    }
    let flags = paged.flags[index].load(Ordering::Acquire);
    if flags & (ON_CARD | RETIRED) == 0 {
        return;
    }
    if flags & ON_CARD != 0 {
        if paged.flags[index].fetch_or(TOUCHED, Ordering::AcqRel) & TOUCHED == 0 {
            touched_back(&paged, index);
        }
        return;
    }
    strike(&paged, index);
}

/// Our own reads of title memory (texture refreshes, copies of buffers, by
/// title address): each page of the card's that they read goes down at the
/// next wave, and stays down a while ([`strike`]), as a page the title
/// touched does. The processor reads the card's memory at about 100 MB/s at
/// best, the PC's at over 10 GB/s (`crate::safecopy::calibrate`): run
/// play-1201 read 13.4 GB of title memory on the card in eight minutes, and
/// its frames whose texture refreshes read 50-140 MB took one to three
/// seconds.
/// Pools the title maps write-combined too: the title does not read them,
/// we do. Texture readbacks also request this after writing through VRAM.
pub(crate) fn note_cpu_access(at: usize, len: usize) {
    if len < READ || !ACTIVE.load(Ordering::Relaxed) || at >= SPACE.1 {
        return;
    }
    let end = at.saturating_add(len).min(SPACE.1);
    let mut held: Option<(usize, Arc<Paged>)> = None;
    for page in at >> 16..end.div_ceil(K64) {
        let Some((id, index)) = forward(page) else {
            continue;
        };
        if held.as_ref().is_none_or(|(of, _)| *of != id) {
            held = pool(id).map(|paged| (id, paged));
        }
        let Some((_, paged)) = held.as_ref().filter(|(_, p)| index < p.pages()) else {
            continue;
        };
        if !paged.ours[index].load(Ordering::Relaxed) {
            paged.ours[index].store(true, Ordering::Relaxed);
        }
        if paged.flags[index].load(Ordering::Relaxed) & (ON_CARD | TOUCHED) == ON_CARD
            && paged.flags[index].fetch_or(TOUCHED, Ordering::AcqRel) & TOUCHED == 0
        {
            touched_back(paged, index);
        }
    }
}

/// When each page was last streamed into (`crate::host::now_ms`, plus one so
/// that 0 is never). The processor reads a streamed texture right after it
/// lands (its first refresh), and from then on its pages are ours
/// ([`read_through`]); streamed buffers that only the card reads are not.
/// So the seen moves leave a page streamed into in the last [`fresh_for`]
/// alone, and a streamed page on the card goes down at the next wave.
static STREAMED: [AtomicU32; PAGES] = [const { AtomicU32::new(0) }; PAGES];

/// How long a streamed page stays off the seen moves:
/// `VICTORY_PAGES_STREAM_FRESH` in ms, 0 for never; 5 s unset.
fn fresh_for() -> u64 {
    static MS: OnceLock<u64> = OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("VICTORY_PAGES_STREAM_FRESH")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(5_000)
    })
}

/// `[at, at + len)` was just streamed into (`crate::watch::stream_completed`).
pub(crate) fn streamed(at: usize, len: usize) {
    if len == 0
        || !seen_moves()
        || fresh_for() == 0
        || !ACTIVE.load(Ordering::Relaxed)
        || at >= SPACE.1
    {
        return;
    }
    let end = at.saturating_add(len).min(SPACE.1);
    let now = (crate::host::now_ms() + 1) as u32;
    let mut held: Option<(usize, Arc<Paged>)> = None;
    for page in at >> 16..end.div_ceil(K64) {
        if page >= PAGES {
            break;
        }
        STREAMED[page].store(now, Ordering::Relaxed);
        let Some((id, index)) = forward(page) else {
            continue;
        };
        if held.as_ref().is_none_or(|(of, _)| *of != id) {
            held = pool(id).map(|paged| (id, paged));
        }
        let Some((_, paged)) = held.as_ref().filter(|(_, p)| index < p.pages()) else {
            continue;
        };
        if paged.flags[index].load(Ordering::Relaxed) & (ON_CARD | TOUCHED) == ON_CARD {
            paged.flags[index].fetch_or(TOUCHED, Ordering::AcqRel);
        }
    }
}

fn streamed_lately(paged: &Paged, index: usize, now_ms: u64) -> bool {
    let page = (paged.window + index * K64) >> 16;
    page < PAGES && {
        let at = u64::from(STREAMED[page].load(Ordering::Relaxed));
        at != 0 && now_ms.saturating_sub(at) < fresh_for()
    }
}

pub(crate) fn watched(at: usize) -> bool {
    forward(at >> 16).is_some_and(|(id, index)| {
        pool(id).is_some_and(|paged| {
            index < paged.pages()
                && !paged.combined.load(Ordering::Relaxed)
                && paged.flags[index].load(Ordering::Relaxed) & (ON_CARD | RETIRED) != 0
        })
    })
}

fn strike(paged: &Paged, index: usize) {
    let flags = paged.flags[index].load(Ordering::Acquire);
    let strikes = ((flags & STRIKES) >> 4).saturating_add(1).min(15);
    paged.flags[index].store(
        (flags & !(RETIRED | TOUCHED | STRIKES)) | strikes << 4,
        Ordering::Release,
    );
    paged.quiet[index].store(
        (u32::from(PROBATION) << strikes.min(5)).min(255) as u8,
        Ordering::Release,
    );
    count(STRUCK, 1);
}

struct Move {
    id: usize,
    index: usize,
    weight: u8,
}

fn runs(mut moves: Vec<Move>, most: usize) -> Vec<(usize, usize, usize)> {
    if most == 0 {
        return Vec::new();
    }
    if moves.len() > most {
        moves.sort_unstable_by(|a, b| b.weight.cmp(&a.weight));
        moves.truncate(most);
    }
    moves.sort_unstable_by_key(|m| (m.id, m.index));
    let mut runs: Vec<(usize, usize, usize)> = Vec::new();
    for m in moves {
        match runs.last_mut() {
            Some((id, first, n)) if *id == m.id && *first + *n == m.index && *n < RUN => *n += 1,
            _ => runs.push((m.id, m.index, 1)),
        }
    }
    runs
}

fn govern() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    let mut ticks = 0u64;
    let mut budget = most();
    loop {
        std::thread::sleep(TICK);
        ticks += 1;
        tick(ticks, &mut budget);
    }
}

fn tick(ticks: u64, budget: &mut usize) {
    #[cfg(feature = "diagnostics")]
    {
        static HELD: AtomicBool = AtomicBool::new(false);
        let held = crate::capture::residency_held();
        if HELD.swap(held, Ordering::Relaxed) != held {
            tracing::info!(held, "page residency: passes held by the capture folder's hold-residency file");
        }
        if held {
            return;
        }
        let off = crate::capture::live_switch("sticky-off");
        if STICKY_OFF.swap(off, Ordering::Relaxed) != off {
            tracing::info!(off, "page residency: the sticky policy turned off by the capture folder's sticky-off file");
        }
    }
    let pools = POOLS.read().unwrap_or_else(|e| e.into_inner()).clone();
    let active = || {
        pools
            .iter()
            .enumerate()
            .filter_map(|(id, p)| Some((id, p.as_ref()?)))
    };
    SAMPLING.store(ticks.is_multiple_of(2), Ordering::Relaxed);
    if ticks.is_multiple_of(2) {
        ROUND.fetch_add(0x632b_e59b_d9b4_e019, Ordering::Relaxed);
        for word in &SEEN {
            word.store(0, Ordering::Relaxed);
        }
    }
    let by_id = |id: usize| pools.get(id).and_then(Option::as_ref);
    let mut warm: Vec<(&Arc<Paged>, usize)> = Vec::new();
    for (w, word) in HEAT.iter().enumerate() {
        if word.load(Ordering::Relaxed) == 0 {
            continue;
        }
        let mut bits = word.swap(0, Ordering::Relaxed);
        while bits != 0 {
            let page = w * 64 + bits.trailing_zeros() as usize;
            bits &= bits - 1;
            let Some((id, index)) = forward(page) else {
                continue;
            };
            if let Some(paged) = by_id(id).filter(|p| index < p.pages()) {
                warm.push((paged, index));
            }
        }
    }
    let heated = warm.len() as u64;
    let busy = warm.len() >= BUSY;
    if busy {
        let busy_ticks = BUSY_TICKS.fetch_add(1, Ordering::Relaxed) + 1;
        for (_, paged) in active() {
            for age in paged.age.iter() {
                let a = age.load(Ordering::Relaxed);
                if a < u8::MAX - 1 {
                    age.store(a + 1, Ordering::Relaxed);
                }
            }
            if busy_ticks.is_multiple_of(32) {
                for hits in paged.hits.iter() {
                    let h = hits.load(Ordering::Relaxed);
                    if h != 0 {
                        hits.store(h / 2, Ordering::Relaxed);
                    }
                }
            }
        }
    }
    for (paged, index) in warm {
        paged.age[index].store(0, Ordering::Relaxed);
        let h = paged.hits[index].load(Ordering::Relaxed);
        paged.hits[index].store(h.saturating_add(1), Ordering::Relaxed);
        if paged.note[index].load(Ordering::Relaxed) & HEATED_UP == 0 {
            paged.note[index].fetch_or(HEATED_UP, Ordering::Relaxed);
        }
    }
    count(HEATED, heated);
    LAST_HEATED.store(heated, Ordering::Relaxed);
    TICKS.fetch_add(1, Ordering::Relaxed);
    let Some(um) = get() else {
        return;
    };
    let Some((_, room)) = um.vram else {
        return;
    };
    let Some((total, used)) = um.usage() else {
        return;
    };
    let free = total.saturating_sub(used);
    COUNTS[FREE_MB].store(free >> 20, Ordering::Relaxed);
    let live = LIVE_VRAM.load(Ordering::Relaxed);
    let (mut up, mut cold, mut on_card): (Vec<Move>, Vec<Move>, Vec<Move>) = Default::default();
    let mut reached: Vec<Move> = Vec::new();
    // On the card, not heated for STALE busy ticks (~3 s) and hit at most
    // once: they make room for hotter pages before they turn COLD (30 s).
    let mut stale: Vec<Move> = Vec::new();
    // Below the heat: pages the card has asked for by address (`lazy::want`,
    // descriptors, records, mirrors, ranges of 64 MiB and more that `heat`
    // leaves out) and the CPU never touched; they go up after the warm ones.
    let mut seen: Vec<Move> = Vec::new();
    let pressed = free < LOW || live > room;
    let pass = ticks.is_multiple_of(wave());
    let want_seen = pass && !pressed && moves() && seen_moves();
    let mut retires = RETIRES;
    let sticky = sticky() && !STICKY_OFF.load(Ordering::Relaxed);
    let (gate_on, cool_on, cap_on) = sticky_parts(sticky);
    let now_ms = crate::host::now_ms() + 1;
    let sticky_decay = ticks.is_multiple_of((STICKY_DECAY_MS / TICK.as_millis() as u64).max(1));
    let mut probes: Vec<Move> = Vec::new();
    for (id, paged) in active() {
        let combined = paged.combined.load(Ordering::Relaxed);
        if sticky_decay {
            for recent in [&paged.recent_ups, &paged.recent_backs] {
                let n = recent.load(Ordering::Relaxed);
                if n != 0 {
                    recent.store(n / 2, Ordering::Relaxed);
                }
            }
        }
        // [`sticky`]'s gate: only the pool's probes go up.
        let gated = gate_on && !combined && {
            let was = paged.gated.load(Ordering::Relaxed);
            let now = gate_for(
                was,
                paged.recent_ups.load(Ordering::Relaxed),
                paged.recent_backs.load(Ordering::Relaxed),
            );
            if now != was {
                paged.gated.store(now, Ordering::Relaxed);
                paged
                    .gated_since
                    .store(if now { now_ms } else { 0 }, Ordering::Relaxed);
            }
            now
        };
        let mut pool_probes: Vec<Move> = Vec::new();
        let settled = BUSY_TICKS
            .load(Ordering::Relaxed)
            .saturating_sub(paged.opened)
            >= NEVER;
        for index in 0..paged.pages() {
            let flags = paged.flags[index].load(Ordering::Relaxed);
            let age = paged.age[index].load(Ordering::Relaxed);
            if flags & ON_CARD != 0 {
                if !pass {
                    continue;
                }
                let m = Move {
                    id,
                    index,
                    weight: age,
                };
                // (In a write-combined pool only our reads say TOUCHED.)
                if flags & TOUCHED != 0 || (!combined && touched_by_processor(paged, index)) {
                    reached.push(m);
                } else if age >= COLD && age != u8::MAX || age == u8::MAX && settled {
                    cold.push(m);
                } else if pressed {
                    on_card.push(m);
                } else if swap()
                    && age >= STALE
                    && age != u8::MAX
                    && paged.hits[index].load(Ordering::Relaxed) <= 1
                {
                    stale.push(m);
                }
                continue;
            }
            let hits = paged.hits[index].load(Ordering::Relaxed);
            if age > 1 || hits < WARM {
                if flags & RETIRED != 0 && age >= COLD {
                    paged.flags[index].fetch_and(!RETIRED, Ordering::AcqRel);
                }
                if want_seen
                    && !combined
                    && seen.len() < *budget
                    && flags & (CROWDED | RETIRED | STRIKES) == 0
                    && paged.quiet[index].load(Ordering::Relaxed) == 0
                    && !paged.ours[index].load(Ordering::Relaxed)
                    && !streamed_lately(paged, index, now_ms)
                    && seen_untouched(paged, index)
                {
                    if gated {
                        GATED.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    seen.push(Move {
                        id,
                        index,
                        weight: 0,
                    });
                }
                continue;
            }
            if !combined {
                if flags & CROWDED != 0 || paged.views_of(index).next().is_none() {
                    continue;
                }
                let quiet = paged.quiet[index].load(Ordering::Relaxed);
                let real = touched_by_processor(paged, index);
                if flags & RETIRED != 0 && real {
                    strike(paged, index);
                    continue;
                }
                if (flags & STRIKES) >> 4 >= SETTLED {
                    // Strikes never decayed: a page the CPU filled once at
                    // load stayed in RAM for the whole run however long the
                    // card read it afterwards. A settled page the card
                    // keeps reading (it is hot here) and the CPU has not
                    // touched since it went down gets one strike back after
                    // its probation; a new touch strikes it again.
                    if decay() && !real {
                        if quiet != 0 {
                            paged.quiet[index].store(quiet - 1, Ordering::Relaxed);
                            continue;
                        }
                        paged.flags[index].store(
                            (flags & !STRIKES) | (SETTLED - 1) << 4,
                            Ordering::Release,
                        );
                        count(DECAYED, 1);
                    } else {
                        continue;
                    }
                }
                let quiet = paged.quiet[index].load(Ordering::Relaxed);
                if quiet != 0 {
                    paged.quiet[index].store(quiet - 1, Ordering::Relaxed);
                    continue;
                }
                if real {
                    if retires != 0 && flags & STRIKES != STRIKES && moves() {
                        retires -= 1;
                        let views: Vec<usize> = paged.views_of(index).collect();
                        if views.iter().all(|&view| {
                            lazy::state(view) != lazy::Kind::Real || crate::watch::retire(view)
                        }) {
                            paged.flags[index].fetch_or(RETIRED, Ordering::AcqRel);
                            paged.quiet[index].store(PROBATION, Ordering::Relaxed);
                            count(RETIRINGS, 1);
                        }
                    }
                    continue;
                }
            } else {
                // A page of a write-combined pool our reads brought down
                // waits out its strikes before it goes up again.
                if (flags & STRIKES) >> 4 >= SETTLED {
                    continue;
                }
                let quiet = paged.quiet[index].load(Ordering::Relaxed);
                if quiet != 0 {
                    paged.quiet[index].store(quiet - 1, Ordering::Relaxed);
                    continue;
                }
            }
            // [`sticky`]: a page a touch brought down waits out its
            // cool-down (wall time; its probation counts candidate ticks).
            if cool_on {
                let down = paged.down_at[index].load(Ordering::Relaxed);
                if down != 0 && now_ms.saturating_sub(down) < STICKY_COOL_MS {
                    if pass {
                        COOLED.fetch_add(1, Ordering::Relaxed);
                    }
                    continue;
                }
            }
            if pass {
                let m = Move {
                    id,
                    index,
                    weight: hits,
                };
                if gated {
                    pool_probes.push(m);
                } else {
                    up.push(m);
                }
            }
        }
        if !pool_probes.is_empty() {
            // A gated pool's hottest go up as probes.
            pool_probes.sort_unstable_by_key(|m| std::cmp::Reverse(m.weight));
            let over = pool_probes.len().saturating_sub(STICKY_PROBE);
            GATED.fetch_add(over as u64, Ordering::Relaxed);
            pool_probes.truncate(STICKY_PROBE);
            PROBES.fetch_add(pool_probes.len() as u64, Ordering::Relaxed);
            probes.append(&mut pool_probes);
        }
    }
    up.append(&mut probes);
    if !pass {
        return;
    }
    let mut remaining = *budget;
    let mut plan: Vec<(Vec<(usize, usize, usize)>, bool, usize)> = Vec::new();
    let mut planned =
        |moves: Vec<Move>, most: usize, card: bool, what: usize, budget: &mut usize| {
            let runs = runs(moves, most.min(*budget));
            let pages: usize = runs.iter().map(|run| run.2).sum();
            *budget = budget.saturating_sub(pages);
            plan.push((runs, card, what));
            pages as u64
        };
    let mut freed = 0;
    if !reached.is_empty() {
        let mut all = usize::MAX;
        // [`sticky`]: at most `STICKY_DOWN_MOST` a pass, the oldest first;
        // the rest stay marked (and on the card) for the next.
        let most = if cap_on { STICKY_DOWN_MOST } else { DOWN_MOST };
        let touched = reached.len() as u64;
        let pages = planned(reached, most, false, DOWN_TOUCHED, &mut all);
        if cap_on {
            STICKY_CAPPED.fetch_add(touched.saturating_sub(pages), Ordering::Relaxed);
        }
        freed += pages * K64 as u64;
    }
    if pressed && moves() {
        let need = LOW.saturating_sub(free).max(live.saturating_sub(room));
        let most = (need.div_ceil(K64 as u64) as usize).max(RUN);
        cold.append(&mut on_card);
        freed += planned(
            std::mem::take(&mut cold),
            most,
            false,
            DOWN_ROOM,
            &mut remaining,
        ) * K64 as u64;
    }
    count(WAITING, up.len() as u64);
    if !pressed && moves() {
        let live = LIVE_VRAM.load(Ordering::Relaxed);
        let space = room
            .saturating_sub(live)
            .min((free + freed).saturating_sub(RESERVE));
        let mut most = (space / K64 as u64) as usize;
        let lacking = up.len().min(remaining).saturating_sub(most);
        if lacking != 0 {
            most += planned(
                std::mem::take(&mut cold),
                lacking,
                false,
                DOWN_COLD,
                &mut remaining,
            ) as usize;
        }
        let strong = up.iter().filter(|m| m.weight >= 4).count();
        let still = strong.min(remaining).saturating_sub(most);
        if still != 0 && !stale.is_empty() {
            most += planned(stale, still, false, DOWN_COLD, &mut remaining) as usize;
        }
        COUNTS[HELD_BACK].store(up.len().saturating_sub(most) as u64, Ordering::Relaxed);
        let warm = planned(up, most, true, UP, &mut remaining) as usize;
        let left = most.saturating_sub(warm);
        if !seen.is_empty() && left != 0 && remaining != 0 {
            planned(seen, left, true, UP_SEEN, &mut remaining);
        }
    }
    let started = Instant::now();
    let moving_before = COUNTS[MOVE_MICROS].load(Ordering::Relaxed);
    let quick_before = COUNTS[QUICK_RETURN].load(Ordering::Relaxed);
    let prepare = |runs: &[(usize, usize, usize, bool, usize)]| {
        for &(id, first, n, card, _) in runs {
            let Some(paged) = by_id(id) else {
                continue;
            };
            for index in first..first + n {
                let views: Vec<usize> = paged
                    .views_of(index)
                    .filter(|&view| lazy::state(view) == lazy::Kind::Real)
                    .collect();
                if !views.is_empty()
                    && views.iter().all(|&view| crate::watch::retire(view))
                    && !card
                {
                    paged.flags[index].fetch_or(RETIRED, Ordering::AcqRel);
                    paged.quiet[index].store(PROBATION, Ordering::Relaxed);
                }
                for view in paged.views_of(index) {
                    lazy::moves(view);
                }
            }
        }
    };
    let place_run =
        |paged: &Paged, first: usize, n: usize, card: bool, what: usize, pass_ms: u64| {
            if !place(paged, first, n, card, true) {
                return (0, 0);
            }
            count(what, n as u64);
            for index in first..first + n {
                if card {
                    paged.promoted[index].store(pass_ms, Ordering::Relaxed);
                    let origin = origin_of(
                        paged.combined.load(Ordering::Relaxed),
                        paged.flags[index].load(Ordering::Relaxed),
                    );
                    paged.note[index].store(origin, Ordering::Relaxed);
                    UP_FROM[origin as usize].fetch_add(1, Ordering::Relaxed);
                    // Up again after a touch brought it down: a re-promotion.
                    let down = paged.down_at[index].swap(0, Ordering::Relaxed);
                    if down != 0 {
                        REPROMOTED.fetch_add(1, Ordering::Relaxed);
                        if pass_ms.saturating_sub(down) <= QUICK_MS {
                            REPROMOTED_QUICK.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                } else {
                    returned(paged, index, pass_ms, what == DOWN_TOUCHED);
                    if what == DOWN_TOUCHED {
                        strike(paged, index);
                        paged.down_at[index].store(pass_ms, Ordering::Relaxed);
                    }
                }
            }
            if card {
                paged.recent_ups.fetch_add(n as u64, Ordering::Relaxed);
            }
            let mut extra = 0u64;
            if card && !paged.combined.load(Ordering::Relaxed) {
                for index in first..first + n {
                    paged.flags[index].fetch_and(!RETIRED, Ordering::AcqRel);
                    if !touched_by_processor(paged, index) {
                        continue;
                    }
                    // Touched while it went up: a touch-back at once.
                    paged.recent_backs.fetch_add(1, Ordering::Relaxed);
                    TOUCH_BACKS.fetch_add(1, Ordering::Relaxed);
                    if place(paged, index, 1, false, true) {
                        count(DOWN_TOUCHED, 1);
                        returned(paged, index, pass_ms, true);
                        strike(paged, index);
                        paged.down_at[index].store(pass_ms, Ordering::Relaxed);
                        extra += 1;
                    }
                }
            }
            (n as u64, extra)
        };
    let flat: Vec<(usize, usize, usize, bool, usize)> = plan
        .iter()
        .flat_map(|(runs, card, what)| {
            runs.iter()
                .map(move |&(id, first, n)| (id, first, n, *card, *what))
        })
        .collect();
    let sizes: Vec<usize> = flat.iter().map(|run| run.2).collect();
    // Without VICTORY_KICK_SPLIT one chunk: all prepared, then all placed
    // under the guard, then one kick.
    let split = kick_split();
    let parts = chunks(&sizes, split);
    let last = parts.len().saturating_sub(1);
    let mut moved = 0u64;
    let mut unkicked = 0u64;
    let mut pass_ms = 0;
    for (k, part) in parts.into_iter().enumerate() {
        let runs = &flat[part];
        prepare(runs);
        if k == 0 {
            pass_ms = crate::host::now_ms() + 1;
        }
        let moving = lazy::moving();
        for &(id, first, n, card, what) in runs {
            let Some(paged) = by_id(id) else {
                continue;
            };
            let (placed, extra) = place_run(paged, first, n, card, what, pass_ms);
            moved += placed;
            unkicked += placed + extra;
        }
        // Every placement of the chunk is told and every view it retired is
        // marked: the guard goes before the kick. The kick is where the
        // kernel moves the pages (and waits up to a second for that): under
        // the guard, every title thread that touched a page for the first
        // time meanwhile (`lazy::materialize`), any page, waited for the
        // whole move. Now only a thread that touches a page being moved
        // waits, in the kernel.
        drop(moving);
        if unkicked != 0 && (split != 0 || k == last) {
            kick(unkicked);
            unkicked = 0;
            if k != last {
                // Between two kicks: a submission that waited for the VM's
                // root reservation behind one gets it before the next.
                std::thread::yield_now();
            }
        }
    }
    let pass_us = started.elapsed().as_micros() as u64;
    COUNTS[PASS_MICROS].store(pass_us, Ordering::Relaxed);
    let move_us = COUNTS[MOVE_MICROS].load(Ordering::Relaxed) - moving_before;
    let quick_returns = COUNTS[QUICK_RETURN].load(Ordering::Relaxed) - quick_before;
    let interval_us = PRESENT_US.swap(0, Ordering::Relaxed);
    tracing::debug!(
        moved,
        pass_us,
        move_us,
        quick_returns,
        interval_us,
        pages = *budget,
        "page residency pass"
    );
    if adaptive() {
        *budget = next_budget(*budget, most(), move_us, interval_us);
    }
}

fn returned(paged: &Paged, index: usize, now_ms: u64, touched: bool) {
    let at = paged.promoted[index].swap(0, Ordering::Relaxed);
    if touched && at != 0 && now_ms - at <= QUICK_MS {
        count(QUICK_RETURN, 1);
    }
    if touched {
        let origin = paged.note[index].load(Ordering::Relaxed) & ORIGIN;
        BACK_FROM[origin as usize].fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn movement_budget_keeps_priority_before_joining_adjacent_pages() {
        let moves = || {
            vec![
                Move {
                    id: 2,
                    index: 4,
                    weight: 5,
                },
                Move {
                    id: 0,
                    index: 1,
                    weight: 3,
                },
                Move {
                    id: 0,
                    index: 2,
                    weight: 4,
                },
                Move {
                    id: 0,
                    index: 0,
                    weight: 1,
                },
            ]
        };
        assert!(runs(moves(), 0).is_empty());
        assert_eq!(runs(moves(), 3), [(0, 1, 2), (2, 4, 1)]);
        assert_eq!(runs(moves(), 4), [(0, 0, 3), (2, 4, 1)]);
    }

    #[test]
    fn kick_split_chunks_runs_up_to_its_pages() {
        assert!(chunks(&[], 64).is_empty());
        // Off: one chunk, one kick, as before.
        assert_eq!(chunks(&[16, 16, 16], 0), vec![0..3]);
        assert_eq!(chunks(&[16; 5], 32), vec![0..2, 2..4, 4..5]);
        assert_eq!(chunks(&[16; 5], 64), vec![0..4, 4..5]);
        assert_eq!(chunks(&[5, 5, 5], 10), vec![0..2, 2..3]);
        // A run larger than a chunk is a chunk alone.
        assert_eq!(chunks(&[1, 40, 1], 32), vec![0..1, 1..2, 2..3]);
        // Every run lands in exactly one chunk, in order.
        let sizes = [3, 16, 16, 1, 9, 16, 2, 16, 16, 16, 7];
        for most in [1, 8, 16, 17, 32, 64, 1000] {
            let parts = chunks(&sizes, most);
            assert_eq!(parts.first().unwrap().start, 0);
            assert_eq!(parts.last().unwrap().end, sizes.len());
            for pair in parts.windows(2) {
                assert_eq!(pair[0].end, pair[1].start);
            }
            for part in parts {
                let pages: usize = sizes[part.clone()].iter().sum();
                assert!(pages <= most || part.len() == 1, "{most}: {part:?}");
            }
        }
    }

    #[test]
    fn the_sticky_gate_closes_at_half_and_opens_under_a_quarter() {
        // Too few promotions of late: as it was.
        assert!(!gate_for(false, STICKY_FLOOR - 1, STICKY_FLOOR));
        assert!(gate_for(true, 0, 0));
        assert!(gate_for(false, 100, 50));
        assert!(!gate_for(false, 100, 49));
        // Once gated it stays so down to a quarter.
        assert!(gate_for(true, 100, 25));
        assert!(!gate_for(true, 100, 24));
        // The downtown route: 121k promotions, 100k back for a touch.
        assert!(gate_for(false, 121_000, 100_000));
    }

    #[test]
    fn limits_expensive_passes_and_recovers_gradually() {
        assert_eq!(next_budget(512, 512, 600, 55_000), 256);
        assert_eq!(next_budget(16, 512, 3_000, 20_000), RUN);
        assert_eq!(next_budget(256, 512, 500, 33_000), 288);
        assert_eq!(next_budget(512, 512, 500, 33_000), 512);
        assert_eq!(next_budget(256, 512, 500, 0), 256);
    }

    #[test]
    fn a_page_on_the_card_falls_in_one_bucket() {
        // In the PC's memory: in none, whatever else is known of it.
        assert_eq!(bucket(0, HEATED_UP, true, true), None);
        assert_eq!(bucket(TOUCHED | CROWDED, 0, true, true), None);
        // A mark of the card's reads wins over all the rest.
        assert_eq!(bucket(ON_CARD, HEATED_UP | WATCHED, false, false), Some(Bucket::Heated));
        assert_eq!(bucket(ON_CARD | CROWDED, HEATED_UP, true, true), Some(Bucket::Heated));
        // The origin alone is no mark.
        assert_eq!(bucket(ON_CARD, COMBINED, true, false), Some(Bucket::Neither));
        assert_eq!(bucket(ON_CARD, 0, true, true), Some(Bucket::Pointed));
        // More addresses than are kept: one of the others may be wanted.
        assert_eq!(bucket(ON_CARD | CROWDED, 0, true, false), Some(Bucket::Pointed));
        assert_eq!(bucket(ON_CARD | TOUCHED, 0, true, false), Some(Bucket::Neither));
        assert_eq!(bucket(ON_CARD, 0, false, false), Some(Bucket::Nowhere));
    }

    #[test]
    fn a_page_going_up_is_told_by_its_pool_and_its_watch() {
        assert_eq!(origin_of(false, 0), UNTOUCHED);
        assert_eq!(origin_of(false, CROWDED | STRIKES), UNTOUCHED);
        assert_eq!(origin_of(false, RETIRED), WATCHED);
        assert_eq!(origin_of(false, RETIRED | 0x10), WATCHED);
        assert_eq!(origin_of(true, RETIRED), COMBINED);
        assert_eq!(origin_of(true, 0), COMBINED);
        // The note keeps the origin apart from the mark of the card's reads.
        for origin in [OPENED, UNTOUCHED, WATCHED, COMBINED] {
            assert_eq!((origin | HEATED_UP) & ORIGIN, origin);
        }
    }
}

fn touched_by_processor(paged: &Paged, index: usize) -> bool {
    paged
        .views_of(index)
        .any(|view| lazy::state(view) != lazy::Kind::Pending)
}

fn seen_untouched(paged: &Paged, index: usize) -> bool {
    let mut any_seen = false;
    for view in paged.views_of(index) {
        match lazy::untouched_seen(view) {
            Some(seen) => any_seen |= seen,
            None => return false,
        }
    }
    any_seen
}

/// `VICTORY_STRIKE_DECAY=1`: settled pages the CPU leaves alone win a strike
/// back (see `tick`). Unmeasured.
fn decay() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_STRIKE_DECAY").is_some_and(|v| v == "1"))
}

/// `VICTORY_PAGE_SWAP=1`: when the card room is full, pages hit 4 times or
/// more displace on-card pages idle for 3 s, not only the 30 s cold ones.
/// Unmeasured.
fn swap() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PAGE_SWAP").is_some_and(|v| v == "1"))
}

fn moves() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PAGES").is_none_or(|v| v != "0"))
}

/// Whether pages the card was shown and the title never touched go up as
/// well, after the warm ones (`VICTORY_PAGES_SEEN=1`). Off unless asked:
/// "shown" takes in whole stretches from what the card reads by address to
/// the end of its span (`lazy::want_onward`, up to 1 GiB), far more than the
/// card reads. Run play-1201 (RX 7900 XTX) took 46,000 of them up, 2.9 GB at
/// 8 MB/s for as long as it ran, while the processor read 13.4 GB of title
/// memory on the card through the BAR ([`note_cpu_access`]) and the budget left
/// to the textures' host copies shrank from 20.4 to 17.6 GB. What they gave
/// where measured: 41.1 to 41.4 fps (RX 9070).
fn seen_moves() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_PAGES_SEEN").is_some_and(|v| v == "1"))
}

pub(super) fn line() -> Option<String> {
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let n: Vec<u64> = COUNTS.iter().map(|c| c.load(Ordering::Relaxed)).collect();
    let up = UP_FROM.each_ref().map(|c| c.load(Ordering::Relaxed));
    let back = BACK_FROM.each_ref().map(|c| c.load(Ordering::Relaxed));
    let ticks = TICKS.load(Ordering::Relaxed);
    let pools = POOLS.read().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    let (mut pages, mut card) = (0usize, 0usize);
    for (id, paged) in pools.iter().enumerate() {
        let Some(paged) = paged else {
            continue;
        };
        let on = paged
            .flags
            .iter()
            .filter(|f| f.load(Ordering::Relaxed) & ON_CARD != 0)
            .count();
        let warm = paged
            .age
            .iter()
            .filter(|a| a.load(Ordering::Relaxed) < COLD)
            .count();
        let struck = paged
            .flags
            .iter()
            .filter(|f| f.load(Ordering::Relaxed) & STRIKES != 0)
            .count();
        let (mut w_crowd, mut w_settled, mut w_quiet, mut w_noview) = (0usize, 0, 0, 0);
        for i in 0..paged.pages() {
            let f = paged.flags[i].load(Ordering::Relaxed);
            if f & ON_CARD != 0 || paged.age[i].load(Ordering::Relaxed) >= COLD {
                continue;
            }
            if f & CROWDED != 0 {
                w_crowd += 1;
            } else if paged.views_of(i).next().is_none() {
                w_noview += 1;
            } else if (f & STRIKES) >> 4 >= SETTLED {
                w_settled += 1;
            } else if paged.quiet[i].load(Ordering::Relaxed) != 0 {
                w_quiet += 1;
            }
        }
        if paged.pages() >= 64 {
            tracing::info!(id, w_crowd, w_noview, w_settled, w_quiet, "warm pages left in RAM");
        }
        pages += paged.pages();
        card += on;
        if paged.pages() >= 64 {
            use std::fmt::Write;
            let _ = write!(
                text,
                " {id}{}:{}/{}/{}/{}",
                if paged.combined.load(Ordering::Relaxed) {
                    "w"
                } else {
                    ""
                },
                on * K64 >> 20,
                warm * K64 >> 20,
                struck * K64 >> 20,
                paged.bytes >> 20
            );
        }
    }
    let mut line = format!(
        "page residency: {} MB of {} MB of paged title memory on the card, card room for the title {} MB, {} MB of the card free; since the start {} pages moved up ({} of them seen by the card, never touched by the CPU), {} down cold, {} down for room, {} down when the processor touched them ({} within two seconds of promotion), {} taken from the processor to watch, {} touched while watched or up, {} not moved by the driver, {:.1} s moving; of the pages that came to the card {} were in pools opened there, {} went up never touched by the processor, {} after the processor's mapping was taken and watched and {} back up in write-combined pools, and a touch of the processor's or a read of ours brought down {}, {}, {} and {} of them; the card's reads marked {} pages in the last tick, {:.0} a tick over {} ticks ({} of them busy); last pass {} us; {} pages wait for room; {} strikes decayed; pools (MB on the card/read by the card lately/touched by the processor/all):{text}",
        card * K64 >> 20,
        pages * K64 >> 20,
        get().and_then(|um| um.vram).map_or(0, |v| v.1 >> 20),
        n[FREE_MB],
        n[UP] + n[UP_SEEN],
        n[UP_SEEN],
        n[DOWN_COLD],
        n[DOWN_ROOM],
        n[DOWN_TOUCHED],
        n[QUICK_RETURN],
        n[RETIRINGS],
        n[STRUCK],
        n[NOT_PLACED],
        n[MOVE_MICROS] as f64 / 1e6,
        up[OPENED as usize],
        up[UNTOUCHED as usize],
        up[WATCHED as usize],
        up[COMBINED as usize],
        back[OPENED as usize],
        back[UNTOUCHED as usize],
        back[WATCHED as usize],
        back[COMBINED as usize],
        LAST_HEATED.load(Ordering::Relaxed),
        n[HEATED] as f64 / ticks.max(1) as f64,
        ticks,
        BUSY_TICKS.load(Ordering::Relaxed),
        n[PASS_MICROS],
        n[HELD_BACK],
        n[DECAYED],
    );
    line.push_str(&sticky_text(&pools));
    Some(line)
}

/// [`line`]'s tail while [`sticky`] or [`kick_split`] is on, else empty:
/// the counts since the start.
fn sticky_text(pools: &[Option<Arc<Paged>>]) -> String {
    use std::fmt::Write;
    let split = kick_split();
    if !sticky() && split == 0 {
        return String::new();
    }
    let mut gated = String::new();
    for (id, p) in pools.iter().enumerate() {
        let Some(p) = p else {
            continue;
        };
        let since = p.gated_since.load(Ordering::Relaxed);
        if since != 0 {
            let _ = write!(
                gated,
                " {id} for {:.0} s ({}/{})",
                crate::host::now_ms().saturating_sub(since) as f64 / 1000.0,
                p.recent_backs.load(Ordering::Relaxed),
                p.recent_ups.load(Ordering::Relaxed),
            );
        }
    }
    if gated.is_empty() {
        gated.push_str(" none");
    }
    let kicks = KICKS.load(Ordering::Relaxed);
    format!(
        "; sticky {}: {} touches of promoted pages on the card, {} promoted again after a touch brought them down ({} of them within two seconds), {} page-passes left on the card by the cap of {} a pass, {} page-passes cooling, {} page-passes gated, {} probes; gated pools (recent touch-backs/promotions):{gated}; kick split {}: {} kicks of {:.1} pages on average, most pages in one kick {}, longest kick {} us",
        if sticky() { "on" } else { "off" },
        TOUCH_BACKS.load(Ordering::Relaxed),
        REPROMOTED.load(Ordering::Relaxed),
        REPROMOTED_QUICK.load(Ordering::Relaxed),
        STICKY_CAPPED.load(Ordering::Relaxed),
        STICKY_DOWN_MOST,
        COOLED.load(Ordering::Relaxed),
        GATED.load(Ordering::Relaxed),
        PROBES.load(Ordering::Relaxed),
        if split == 0 {
            "off".to_string()
        } else {
            format!("{split} pages")
        },
        kicks,
        KICK_PAGES.load(Ordering::Relaxed) as f64 / kicks.max(1) as f64,
        KICK_MOST.load(Ordering::Relaxed),
        KICK_US_MOST.load(Ordering::Relaxed),
    )
}

/// A second line after [`line`]: the pages on the card by what is known of
/// the card's reads of them ([`Bucket`]), in all and for each pool of 4 MiB
/// and more.
pub(super) fn reads_line() -> Option<String> {
    use std::fmt::Write;
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let pools = POOLS.read().unwrap_or_else(|e| e.into_inner());
    let mut text = String::new();
    let mut all = [0usize; 4];
    for (id, paged) in pools.iter().enumerate() {
        let Some(paged) = paged else {
            continue;
        };
        let mut n = [0usize; 4];
        for index in 0..paged.pages() {
            if let Some(bucket) = bucket_of(paged, index) {
                n[bucket as usize] += 1;
            }
        }
        for (sum, n) in all.iter_mut().zip(n) {
            *sum += n;
        }
        if paged.pages() >= 64 {
            let _ = write!(
                text,
                " {id}{}:{}/{}/{}/{}",
                if paged.combined.load(Ordering::Relaxed) {
                    "w"
                } else {
                    ""
                },
                (n[0] * K64) >> 20,
                (n[1] * K64) >> 20,
                (n[2] * K64) >> 20,
                (n[3] * K64) >> 20,
            );
        }
    }
    Some(format!(
        "page residency, the card's reads of the pages on the card: {} MB marked as read since they came there, {} MB never marked but pointed at by address, {} MB shown at a title address and neither, {} MB shown at no title address; pools (the same four, MB):{text}",
        (all[0] * K64) >> 20,
        (all[1] * K64) >> 20,
        (all[2] * K64) >> 20,
        (all[3] * K64) >> 20,
    ))
}

/// For the log: the title memory of the textures the host writes
/// (`textures`: address and bytes of each, from
/// `crate::resource::host_written_memory`), each 64 KiB page once: how much
/// of it is on the card, how much of that lies under no title buffer, and
/// how much of that again nothing marked as read and nothing pointed the
/// card at ([`Bucket::Neither`]).
///
/// Locks: [`POOLS`] to copy the table, let go before the pages are walked;
/// then, a page at a time and alone, the title buffers' table for reading
/// (`crate::shadow::in_buffer`, `small_buffer_in`).
#[cfg(all(windows, feature = "diagnostics"))]
pub(super) fn behind_line(textures: &[(usize, usize)]) -> Option<String> {
    use std::fmt::Write;
    if !ACTIVE.load(Ordering::Relaxed) {
        return None;
    }
    let pools: Vec<Option<Arc<Paged>>> = POOLS.read().unwrap_or_else(|e| e.into_inner()).clone();
    let mut seen = vec![0u64; PAGES / 64];
    // Pages of each pool: on the card, of them under no buffer, of those
    // neither marked nor pointed at.
    let mut by_pool = vec![[0usize; 3]; pools.len()];
    let (mut bytes, mut merged, mut outside, mut heated) = (0u64, 0usize, 0usize, 0usize);
    let mut pool_pages = std::collections::HashSet::new();
    let mut shared = 0usize;
    for &(at, len) in textures {
        bytes += len as u64;
        for page in super::pages(at, len) {
            let bit = 1u64 << (page % 64);
            if seen[page / 64] & bit != 0 {
                continue;
            }
            seen[page / 64] |= bit;
            merged += 1;
            let found = forward(page).and_then(|(id, index)| {
                let paged = pools.get(id)?.as_ref()?;
                (index < paged.pages()).then_some((id, paged, index))
            });
            let Some((id, paged, index)) = found else {
                outside += 1;
                continue;
            };
            // A pool's page shown at several title addresses is one page of
            // memory (the first run counted 2,588 MB in a pool of 710 MB).
            if !pool_pages.insert((id, index)) {
                shared += 1;
                continue;
            }
            let Some(bucket) = bucket_of(paged, index) else {
                continue;
            };
            by_pool[id][0] += 1;
            if bucket == Bucket::Heated {
                heated += 1;
            }
            // A buffer of more than a page that lies over some of this one
            // holds its first byte or its last; a smaller one is looked for.
            let start = (page << 16) as u64;
            let under = crate::shadow::in_buffer(start, 1).is_some()
                || crate::shadow::in_buffer(start + K64 as u64 - 1, 1).is_some()
                || crate::shadow::small_buffer_in(start, K64 as u64, K64 as u64);
            if !under {
                by_pool[id][1] += 1;
                if bucket == Bucket::Neither {
                    by_pool[id][2] += 1;
                }
            }
        }
    }
    let mut text = String::new();
    let mut all = [0usize; 3];
    for (id, n) in by_pool.iter().enumerate() {
        for (sum, n) in all.iter_mut().zip(n) {
            *sum += n;
        }
        if n[0] * K64 >> 20 != 0 {
            let combined = pools[id]
                .as_ref()
                .is_some_and(|p| p.combined.load(Ordering::Relaxed));
            let _ = write!(
                text,
                " {id}{}:{}/{}/{}",
                if combined { "w" } else { "" },
                n[0] * K64 >> 20,
                n[1] * K64 >> 20,
                n[2] * K64 >> 20,
            );
        }
    }
    Some(format!(
        "title memory behind host-written textures: {} textures, {} MB of title memory in {} MB of pages ({} MB of them outside the paged pools, not looked at; {} MB of them the same pool page shown at another address, counted once), on the card {} MB (pages merged), {} MB of that marked as read by the card, of them under no title buffer {} MB, of those never marked as read and never pointed at by address {} MB (windows and records have no lookup by address: a page the card reads through one counts as pointed at); pools (MB on the card/under no buffer/of those never marked nor pointed at):{text}",
        textures.len(),
        bytes >> 20,
        merged * K64 >> 20,
        outside * K64 >> 20,
        shared * K64 >> 20,
        all[0] * K64 >> 20,
        heated * K64 >> 20,
        all[1] * K64 >> 20,
        all[2] * K64 >> 20,
    ))
}
