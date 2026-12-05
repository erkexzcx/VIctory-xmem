//! Streamed geometry copied once to the card (`VICTORY_GEOMETRY_ON_CARD=1`;
//! off without it, and then nothing here is placed or runs).
//!
//! **Why.** The title's streaming heap (`XMemAllocatePhysicalPages`, 6.2 GB
//! on Series X) stays in the PC's memory, because the title's own threads
//! read it all the time (the whole pool started on the card ran at 1-2 fps).
//! The card reads its vertex, index, meshlet and instance data in place over
//! the bus at every draw. Those buffers are final once placed: the loader
//! writes them, the title's CPU code never again. So each is copied once into
//! memory of ours on the card and the card is pointed at the copy, while the
//! title's CPU keeps its own bytes.
//!
//! **What the title does** (game_scarlett_master.exe 1.0.2.1, image
//! offsets, BLAKE3 b99f876b74d4a77f...; the title-side facts were first
//! found by the GPL-3.0 "larp" fork of VIctory, whose streamed "pieces" this
//! re-implements for unified memory). A buffer object
//! (`rage_gpu_buffer`): +0 its vtable, +8 the count (dword), +0xC the
//! stride (low 12 bits), +0xE the bind (1 vertex, 2 index, 4 constant, 0x80
//! unordered access), +0x18 the memory the CPU uses, +0x20 the resource
//! object, +0x38 the GPU address (for bind & 4 a constant-view record).
//! `gbuf_create_resource(buf, init)` (+0x6dc20) is the one writer of +0x18
//! and +0x38 for the buffers it makes and those placed in a streamed
//! resource: +0x38 is the memory moved from the pager's CPU window A
//! (+0x9e1dac0, size +0x9e1dac8) to its GPU window B (+0x9e1dad0). The GPU
//! reads +0x38 (views, the resource object's address); thirteen places
//! load +0x18 and give it to the root view setters, which move it from A to
//! B themselves.
//!
//! **What is done.** Detours (each prologue compared byte for byte, all or
//! none placed):
//! - after `gbuf_create_resource` returns true for memory it was given
//!   (`init+0x10`), lying in a pager window, for an object of the class of
//!   buffers placed in a streamed resource (vtable +0x61e0350) whose bind
//!   has no constant (4) or unordered-access (0x80) bit: `count x stride`
//!   bytes are copied from +0x18 into a copy here and +0x38 is the copy's
//!   address. +0x18 and the resource object stay as they were;
//! - the thirteen loads of +0x18 for the root view setters read +0x38
//!   instead (the same 4-5 bytes with 0x18 made 0x38: what the setters get
//!   is then the window-B address for every other buffer, which they leave
//!   as it is, and the copy for a copied one). `VICTORY_GEOMETRY_ON_CARD=views`
//!   leaves them alone (only views made from +0x38 read copies);
//! - `gbuf_uav_alias_slot_create_q` (+0x6eb570, an unordered-access buffer
//!   over another's memory): while it runs, a copied source's +0x18 names
//!   the copy, so what programs write through the alias is in the copy the
//!   draws read;
//! - the copy ends: `gbuf_release` (+0x4fafdb0, from every buffer class's
//!   destructor and for an object the title makes again) for its object;
//!   `xmem_stream_free_single_chunk_q` (+0x4f8eb60, a physical chunk) and
//!   `xmem_resource_map_release_q` (+0x4f8ea40, a map's physical chunks)
//!   for every copy whose bytes lie in what the pager takes back (objects
//!   whose headers are file data in a chunk are never released); a new
//!   creation of the same object. Its space is used again after
//!   [`REST_FRAMES`] frames and [`REST`]: lists recorded before may still
//!   read it. The space stays mapped whatever happens, so a late read gives
//!   other geometry, never a fault;
//! - `tex_lock` (+0x5121690) counts the locks of copied buffers (a write
//!   through one would not reach the copy: none is expected).
//!
//! **The copies** lie in memory of ours on the card (`crate::um::own_card`),
//! title addresses like any other: the card reads them where they are
//! (`crate::shadow` windows over them), the CPU writes them once through the
//! card's window. [`REGION`] bytes at a time, made as needed up to
//! `VICTORY_GEOMETRY_ON_CARD_MB` (default [`CAP_MB`]) and within the card's
//! room for title memory (`crate::um`: what the CPU reaches of the card's
//! memory less what is kept for the host), which they count against; never
//! given back. A copy is on [`UNIT`] bytes, placed first fit.
//!
//! The `stats: geometry on card` line, once a second: copies made and their
//! megabytes, copies alive and their megabytes, the regions' megabytes,
//! copies ended, buffers refused for want of room and for size, aliases
//! pointed at a copy, locks of copied buffers.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_RESERVE, PAGE_EXECUTE_READWRITE, VirtualAlloc, VirtualProtect,
};

/// The copies' memory is made in regions of this size.
const REGION: usize = 128 << 20;
/// A copy's alignment and unit.
const UNIT: usize = 256;
/// The biggest buffer copied.
const BIGGEST: usize = 32 << 20;
/// The regions' megabytes at most, unless asked otherwise.
const CAP_MB: usize = 1024;
/// An ended copy's space is used again after so many frames begun and so
/// long, whichever is later.
const REST_FRAMES: u64 = 4;
const REST: Duration = Duration::from_millis(500);

/// The pager's windows and the placed buffers' vtable (image offsets).
const WINDOW_A: usize = 0x9e1_dac0;
const WINDOW_SIZE: usize = 0x9e1_dac8;
const WINDOW_B: usize = 0x9e1_dad0;
const PLACED_VTABLE: usize = 0x61e_0350;

/// A title function detoured: where, and its first whole instructions
/// (14 bytes or more, none RIP-relative or a branch), moved to its
/// trampoline.
struct Hook {
    name: &'static str,
    rva: usize,
    prologue: &'static [u8],
}

const CREATE: usize = 0;
const ALIAS: usize = 1;
const RELEASE: usize = 2;
const CHUNK: usize = 3;
const MAP: usize = 4;
const LOCK: usize = 5;

const HOOKS: [Hook; 6] = [
    Hook {
        name: "gbuf_create_resource",
        rva: 0x6_dc20,
        // push r15, r14, rsi, rdi, rbp, rbx; sub rsp, 0x98
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81, 0xec, 0x98, 0x00, 0x00,
            0x00,
        ],
    },
    Hook {
        name: "gbuf_uav_alias_slot_create_q",
        rva: 0x6e_b570,
        // push r14, rsi, rdi, rbx; sub rsp, 0x78; vxorps xmm0, xmm0, xmm0;
        // mov rdi, rdx
        prologue: &[
            0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x78, 0xc5, 0xf8, 0x57, 0xc0, 0x48,
            0x89, 0xd7,
        ],
    },
    Hook {
        name: "gbuf_release",
        rva: 0x4fa_fdb0,
        // push rsi; sub rsp, 0x40; mov rax, [rcx+0x20]; mov rsi, rcx;
        // mov [rsp+0x20], rax
        prologue: &[
            0x56, 0x48, 0x83, 0xec, 0x40, 0x48, 0x8b, 0x41, 0x20, 0x48, 0x89, 0xce, 0x48, 0x89,
            0x44, 0x24, 0x20,
        ],
    },
    Hook {
        name: "xmem_stream_free_single_chunk_q",
        rva: 0x4f8_eb60,
        // sub rsp, 0x98; mov r9d, r8d; lea rax, [rsp+0x28]
        prologue: &[
            0x48, 0x81, 0xec, 0x98, 0x00, 0x00, 0x00, 0x45, 0x89, 0xc1, 0x48, 0x8d, 0x44, 0x24,
            0x28,
        ],
    },
    Hook {
        name: "xmem_resource_map_release_q",
        rva: 0x4f8_ea40,
        // push r15, r14, rsi, rdi, rbx; sub rsp, 0x20; mov rdi, rcx
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xcf,
        ],
    },
    Hook {
        name: "tex_lock",
        rva: 0x512_1690,
        // push r15, r14, r13, r12, rsi, rdi, rbp, rbx; sub rsp, 0x6f8
        prologue: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x81,
            0xec, 0xf8, 0x06, 0x00, 0x00,
        ],
    },
];

/// A load of +0x18 given to a root view setter, made a load of +0x38.
struct Load {
    rva: usize,
    old: &'static [u8],
}

const LOADS: [Load; 13] = [
    Load {
        rva: 0x3_3ef9,
        old: &[0x48, 0x8b, 0x50, 0x18],
    },
    Load {
        rva: 0x3_433e,
        old: &[0x49, 0x8b, 0x51, 0x18],
    },
    Load {
        rva: 0x9d_3995,
        old: &[0x48, 0x8b, 0x50, 0x18],
    },
    Load {
        rva: 0xef_5f6f,
        old: &[0x48, 0x8b, 0x50, 0x18],
    },
    Load {
        rva: 0x142_01c5,
        old: &[0x48, 0x8b, 0x56, 0x18],
    },
    Load {
        rva: 0x39d_b069,
        old: &[0x49, 0x8b, 0x57, 0x18],
    },
    Load {
        rva: 0x39d_b2f6,
        old: &[0x48, 0x8b, 0x57, 0x18],
    },
    Load {
        rva: 0x3a0_0efc,
        old: &[0x48, 0x8b, 0x50, 0x18],
    },
    Load {
        rva: 0x43c_5937,
        old: &[0x49, 0x8b, 0x54, 0x24, 0x18],
    },
    Load {
        rva: 0x4b9_5c27,
        old: &[0x48, 0x8b, 0x57, 0x18],
    },
    Load {
        rva: 0x4e9_6cbb,
        old: &[0x48, 0x8b, 0x50, 0x18],
    },
    Load {
        rva: 0x4f8_01c6,
        old: &[0x48, 0x8b, 0x50, 0x18],
    },
    Load {
        rva: 0x325_a33b,
        old: &[0x48, 0x8b, 0x50, 0x18],
    },
];

static BASE: AtomicUsize = AtomicUsize::new(0);
static ON: AtomicBool = AtomicBool::new(false);
static CAP: AtomicUsize = AtomicUsize::new(CAP_MB << 20);
static TRAMPOLINES: [AtomicUsize; 6] = [const { AtomicUsize::new(0) }; 6];
/// Copies alive: the release paths look no further while there are none.
static ALIVE: AtomicUsize = AtomicUsize::new(0);

/// Since the start: copies made, their bytes, copies ended, refused for
/// room, refused for size, aliases pointed at a copy, locks of copied
/// buffers, objects made again over a live copy.
static STATS: [AtomicU64; 9] = [const { AtomicU64::new(0) }; 9];
/// The bytes of the buffers refused for room (what a bigger cap would hold).
const NO_ROOM_BYTES: usize = 8;
const MADE: usize = 0;
const MADE_BYTES: usize = 1;
const ENDED: usize = 2;
const NO_ROOM: usize = 3;
const TOO_BIG: usize = 4;
const ALIASED: usize = 5;
const LOCKED: usize = 6;
const MADE_AGAIN: usize = 7;

struct Region {
    at: usize,
    /// Free units: first unit -> units, apart.
    free: BTreeMap<u32, u32>,
    /// No free run is longer than this (an upper bound: exact after a
    /// search that failed, raised by every give).
    largest: u32,
}

impl Region {
    /// `n` units first fit, or `None` (cheaply when `n` exceeds `largest`).
    fn take(&mut self, n: u32) -> Option<u32> {
        if n > self.largest {
            return None;
        }
        let got = take(&mut self.free, n);
        if got.is_none() {
            self.largest = self.free.values().copied().max().unwrap_or(0);
        }
        got
    }

    fn give(&mut self, first: u32, n: u32) {
        let run = give(&mut self.free, first, n);
        self.largest = self.largest.max(run);
    }
}

struct Held {
    region: u32,
    first: u32,
    units: u32,
    /// Where the system bytes lie: the offset in the pager's windows, and
    /// their length.
    offset: usize,
    len: usize,
}

impl Held {
    fn address(&self, regions: &[Region]) -> usize {
        regions[self.region as usize].at + self.first as usize * UNIT
    }
}

#[derive(Default)]
struct State {
    regions: Vec<Region>,
    /// By buffer object.
    by_object: HashMap<usize, Held>,
    /// (window offset, object) -> end offset.
    by_offset: BTreeMap<(usize, usize), usize>,
    /// The longest system range alive (bounds the search by range).
    longest: usize,
    /// Ended copies' space: (frame, when, region, first unit, units).
    resting: VecDeque<(u64, Instant, u32, u32, u32)>,
    /// No more regions can be made (the cap, or the card's room).
    full: bool,
    live_bytes: u64,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// # Safety
/// `at` is readable for `T`.
unsafe fn get<T: Copy>(at: usize) -> T {
    unsafe { (at as *const T).read_unaligned() }
}

/// # Safety
/// `at` is writable for `T`.
unsafe fn put<T>(at: usize, value: T) {
    unsafe { (at as *mut T).write_unaligned(value) }
}

/// The pager's windows now: A's base, their size, B's base.
fn windows() -> (usize, usize, usize) {
    let base = BASE.load(Relaxed);
    // SAFETY: globals of the title's image (checked inside it at apply).
    unsafe {
        (
            get(base + WINDOW_A),
            get(base + WINDOW_SIZE),
            get(base + WINDOW_B),
        )
    }
}

/// `at`'s offset in the pager's windows, if it lies in one.
fn window_offset(at: usize) -> Option<usize> {
    let (a, size, b) = windows();
    if size == 0 {
        return None;
    }
    if at.wrapping_sub(a) < size {
        Some(at - a)
    } else if at.wrapping_sub(b) < size {
        Some(at - b)
    } else {
        None
    }
}

/// Frees `n` units at `first`, joined with free neighbours; the run's length.
fn give(free: &mut BTreeMap<u32, u32>, first: u32, n: u32) -> u32 {
    let (mut first, mut n) = (first, n);
    if let Some((&before, &len)) = free.range(..first).next_back()
        && before + len == first
    {
        free.remove(&before);
        first = before;
        n += len;
    }
    if let Some(&after) = free.get(&(first + n)) {
        free.remove(&(first + n));
        n += after;
    }
    free.insert(first, n);
    n
}

fn take(free: &mut BTreeMap<u32, u32>, n: u32) -> Option<u32> {
    let (&first, &len) = free.iter().find(|(_, len)| **len >= n)?;
    free.remove(&first);
    if len > n {
        free.insert(first + n, len - n);
    }
    Some(first)
}

impl State {
    /// What rested long enough is free again.
    fn settle(&mut self) {
        let frame = crate::frame::current();
        while let Some(&(f, when, region, first, units)) = self.resting.front() {
            if frame < f + REST_FRAMES || when.elapsed() < REST {
                break;
            }
            self.resting.pop_front();
            if let Some(r) = self.regions.get_mut(region as usize) {
                r.give(first, units);
            }
        }
    }

    /// Space for `units`: (region, first unit), making a region if need be.
    fn room(&mut self, units: u32) -> Option<(u32, u32)> {
        for (i, r) in self.regions.iter_mut().enumerate() {
            if let Some(first) = r.take(units) {
                return Some((i as u32, first));
            }
        }
        if self.full {
            return None;
        }
        if (self.regions.len() + 1) * REGION > CAP.load(Relaxed) {
            self.full = true;
            tracing::info!(
                mb = self.regions.len() * REGION >> 20,
                "geometry on card: the copies' regions reached VICTORY_GEOMETRY_ON_CARD_MB; buffers that find no room stay read in place"
            );
            return None;
        }
        let Some(at) = crate::um::own_card(REGION) else {
            self.full = true;
            tracing::info!(
                mb = self.regions.len() * REGION >> 20,
                "geometry on card: the card's room for title memory is taken; buffers that find no room stay read in place"
            );
            return None;
        };
        // (Not `units`: that is what was asked. Shadowing it here made every
        // new region's first copy take the whole region.)
        let whole = (REGION / UNIT) as u32;
        let mut free = BTreeMap::new();
        free.insert(0, whole);
        self.regions.push(Region {
            at,
            free,
            largest: whole,
        });
        tracing::info!(
            at = format_args!("{at:#x}"),
            regions = self.regions.len(),
            "geometry on card: a region of {} MB for copies",
            REGION >> 20
        );
        let i = self.regions.len() as u32 - 1;
        self.regions[i as usize].take(units).map(|first| (i, first))
    }

    /// `object`'s copy ends; its space rests.
    fn end(&mut self, object: usize) -> bool {
        let Some(copy) = self.by_object.remove(&object) else {
            return false;
        };
        self.by_offset.remove(&(copy.offset, object));
        self.resting.push_back((
            crate::frame::current(),
            Instant::now(),
            copy.region,
            copy.first,
            copy.units,
        ));
        self.live_bytes -= copy.len as u64;
        ALIVE.fetch_sub(1, Relaxed);
        STATS[ENDED].fetch_add(1, Relaxed);
        true
    }

    /// The copies whose system bytes meet window offsets `[a, b)` end.
    fn end_meeting(&mut self, a: usize, b: usize) {
        let from = a.saturating_sub(self.longest);
        let hit: Vec<usize> = self
            .by_offset
            .range((from, 0)..(b, 0))
            .filter(|(_, end)| **end > a)
            .map(|(&(_, object), _)| object)
            .collect();
        for object in hit {
            self.end(object);
        }
    }
}

/// After `gbuf_create_resource` made `buf` over memory it was given.
///
/// # Safety
/// `buf` is the live buffer object the title passed.
unsafe fn created(buf: usize) {
    // SAFETY: by the contract, throughout.
    let (vtable, bind, len, memory, gpu) = unsafe {
        (
            get::<usize>(buf),
            get::<u16>(buf + 0xe),
            get::<u32>(buf + 8) as usize * (get::<u16>(buf + 0xc) & 0xfff) as usize,
            get::<usize>(buf + 0x18),
            get::<usize>(buf + 0x38),
        )
    };
    if vtable != BASE.load(Relaxed) + PLACED_VTABLE || bind & 0x84 != 0 || len == 0 {
        return;
    }
    let Some(offset) = window_offset(memory) else {
        return;
    };
    // The title gave the card the memory's window-B address.
    let (_, _, b) = windows();
    if gpu != b + offset {
        return;
    }
    if len > BIGGEST {
        STATS[TOO_BIG].fetch_add(1, Relaxed);
        return;
    }
    let units = len.div_ceil(UNIT) as u32;
    let copy = {
        let mut guard = state();
        let s = guard.get_or_insert_with(State::default);
        s.settle();
        if s.end(buf) {
            STATS[MADE_AGAIN].fetch_add(1, Relaxed);
        }
        let Some((region, first)) = s.room(units) else {
            STATS[NO_ROOM].fetch_add(1, Relaxed);
            STATS[NO_ROOM_BYTES].fetch_add(len as u64, Relaxed);
            return;
        };
        let held = Held {
            region,
            first,
            units,
            offset,
            len,
        };
        let at = held.address(&s.regions);
        s.by_offset.insert((offset, buf), offset + len);
        s.longest = s.longest.max(len);
        s.live_bytes += len as u64;
        s.by_object.insert(buf, held);
        ALIVE.fetch_add(1, Relaxed);
        at
    };
    // SAFETY: the title's bytes at +0x18 (its CPU reads them there), `len`
    // long; the copy's space is ours and as long.
    unsafe {
        std::ptr::copy_nonoverlapping(memory as *const u8, copy as *mut u8, len);
        put::<usize>(buf + 0x38, copy);
    }
    STATS[MADE].fetch_add(1, Relaxed);
    STATS[MADE_BYTES].fetch_add(len as u64, Relaxed);
}

/// `object`'s copy, if it has one.
fn copy_of(object: usize) -> Option<usize> {
    if ALIVE.load(Relaxed) == 0 {
        return None;
    }
    let guard = state();
    let s = guard.as_ref()?;
    s.by_object.get(&object).map(|c| c.address(&s.regions))
}

fn trampoline(i: usize) -> usize {
    TRAMPOLINES[i].load(Relaxed)
}

extern "system" fn create(buf: usize, init: usize) -> u64 {
    // SAFETY: the original function's first instructions and the rest of it.
    let original: extern "system" fn(usize, usize) -> u64 =
        unsafe { std::mem::transmute(trampoline(CREATE)) };
    // SAFETY: the initial data the title passed, if any.
    let given = init != 0 && unsafe { get::<u64>(init + 0x10) } != 0;
    let ok = original(buf, init);
    if ok & 0xff != 0 && given {
        // SAFETY: the object the title passed, made.
        unsafe { created(buf) };
    }
    ok
}

extern "system" fn alias(slot: usize, key: u64, source: usize) -> u64 {
    // SAFETY: as above.
    let original: extern "system" fn(usize, u64, usize) -> u64 =
        unsafe { std::mem::transmute(trampoline(ALIAS)) };
    // SAFETY: the source the title passed: +0x10 its buffer object or null.
    let buffer = unsafe { get::<usize>(source + 0x10) };
    let Some(copy) = (buffer != 0).then(|| copy_of(buffer)).flatten() else {
        return original(slot, key, source);
    };
    STATS[ALIASED].fetch_add(1, Relaxed);
    // SAFETY: the live buffer object; its memory names the copy for the call.
    unsafe {
        let memory = get::<usize>(buffer + 0x18);
        put::<usize>(buffer + 0x18, copy);
        let made = original(slot, key, source);
        put::<usize>(buffer + 0x18, memory);
        made
    }
}

extern "system" fn release(buf: usize) -> u64 {
    // SAFETY: as above.
    let original: extern "system" fn(usize) -> u64 =
        unsafe { std::mem::transmute(trampoline(RELEASE)) };
    if ALIVE.load(Relaxed) != 0
        && let Some(s) = state().as_mut()
    {
        s.end(buf);
    }
    original(buf)
}

/// Copies whose bytes meet `[at, at + len)` end (the pager takes it back).
fn taken_back(at: usize, len: usize) {
    if ALIVE.load(Relaxed) == 0 || len == 0 {
        return;
    }
    let Some(offset) = window_offset(at) else {
        return;
    };
    if let Some(s) = state().as_mut() {
        s.end_meeting(offset, offset + len);
    }
}

extern "system" fn chunk_freed(address: usize, size: usize, physical: u64) -> u64 {
    // SAFETY: as above.
    let original: extern "system" fn(usize, usize, u64) -> u64 =
        unsafe { std::mem::transmute(trampoline(CHUNK)) };
    if physical & 0xff != 0 {
        taken_back(address, size);
    }
    original(address, size, physical)
}

extern "system" fn map_released(manager: usize, map: usize) -> u64 {
    // SAFETY: as above.
    let original: extern "system" fn(usize, usize) -> u64 =
        unsafe { std::mem::transmute(trampoline(MAP)) };
    if ALIVE.load(Relaxed) != 0 && map != 0 {
        // SAFETY: the map the title passed: byte +0 its virtual chunks,
        // +1 its physical ones, chunks of 24 bytes {source, destination,
        // size} from +16, the physical after the virtual.
        unsafe {
            let (virtual_, physical) = (get::<u8>(map) as usize, get::<u8>(map + 1) as usize);
            for i in virtual_..virtual_ + physical {
                let chunk = map + 16 + 24 * i;
                taken_back(get::<usize>(chunk + 8), get::<usize>(chunk + 16));
            }
        }
    }
    original(manager, map)
}

extern "system" fn lock(lock: usize) -> u64 {
    // SAFETY: as above.
    let original: extern "system" fn(usize) -> u64 =
        unsafe { std::mem::transmute(trampoline(LOCK)) };
    if ALIVE.load(Relaxed) != 0 {
        // SAFETY: the lock the title passed: +0x30 its resource.
        let resource = unsafe { get::<usize>(lock + 0x30) };
        if copy_of(resource).is_some() {
            STATS[LOCKED].fetch_add(1, Relaxed);
        }
    }
    original(lock)
}

fn jump(to: usize) -> [u8; 14] {
    let mut j = [0xff, 0x25, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    j[6..].copy_from_slice(&(to as u64).to_le_bytes());
    j
}

/// Writes `bytes` over title code at `at`.
///
/// # Safety
/// `at` is code of the image, `bytes.len()` long, which no thread runs.
unsafe fn write_code(at: usize, bytes: &[u8]) -> bool {
    let mut old = 0;
    // SAFETY: by the contract.
    unsafe {
        if VirtualProtect(
            at as *const _,
            bytes.len(),
            PAGE_EXECUTE_READWRITE,
            &mut old,
        ) == 0
        {
            return false;
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len());
        VirtualProtect(at as *const _, bytes.len(), old, &mut old);
    }
    true
}

/// `VICTORY_GEOMETRY_ON_CARD`: `1` (copies, root views read them too) or
/// `views` (copies, root view loads left alone); anything else is off.
fn asked() -> Option<bool> {
    match std::env::var("VICTORY_GEOMETRY_ON_CARD").ok()?.trim() {
        "1" | "on" => Some(true),
        "views" => Some(false),
        _ => None,
    }
}

/// Places the detours and load changes when `VICTORY_GEOMETRY_ON_CARD` asks,
/// all or none (said which).
///
/// # Safety
/// The image of `size` bytes at `base` stays mapped and no thread runs its
/// code yet.
pub unsafe fn apply_asked(base: usize, size: usize) {
    let Some(loads) = asked() else {
        return;
    };
    if let Some(mb) = std::env::var("VICTORY_GEOMETRY_ON_CARD_MB")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        CAP.store(mb.max(REGION >> 20) << 20, Relaxed);
    }
    // SAFETY: inside the image (checked by each caller of `bytes`).
    let bytes =
        |rva: usize, n: usize| unsafe { std::slice::from_raw_parts((base + rva) as *const u8, n) };
    let fits = |rva: usize, n: usize| rva.checked_add(n).is_some_and(|end| end <= size);
    if ![WINDOW_A, WINDOW_SIZE, WINDOW_B, PLACED_VTABLE]
        .iter()
        .all(|&rva| fits(rva, 8))
    {
        tracing::warn!("geometry on card: the image is too small for this build's offsets; off");
        return;
    }
    if let Some(h) = HOOKS.iter().find(|h| {
        h.prologue.len() < 14
            || !fits(h.rva, h.prologue.len())
            || bytes(h.rva, h.prologue.len()) != h.prologue
    }) {
        tracing::warn!(
            site = format_args!("{:#x}", h.rva),
            name = h.name,
            "geometry on card: not the code expected (another build?); off"
        );
        return;
    }
    if loads
        && let Some(l) = LOADS
            .iter()
            .find(|l| !fits(l.rva, l.old.len()) || bytes(l.rva, l.old.len()) != l.old)
    {
        tracing::warn!(
            site = format_args!("{:#x}", l.rva),
            "geometry on card: a root view load is not the code expected (another build?); off"
        );
        return;
    }
    // Trampolines: each hook's prologue, then a jump back after it.
    // SAFETY: fresh memory of ours.
    let page = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            4096,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_EXECUTE_READWRITE,
        )
    } as usize;
    if page == 0 {
        tracing::warn!("geometry on card: no memory for trampolines; off");
        return;
    }
    for (i, h) in HOOKS.iter().enumerate() {
        let t = page + i * 64;
        // SAFETY: 64 bytes of our page each; a prologue is at most 19 bytes.
        unsafe {
            std::ptr::copy_nonoverlapping(h.prologue.as_ptr(), t as *mut u8, h.prologue.len());
            let back = jump(base + h.rva + h.prologue.len());
            std::ptr::copy_nonoverlapping(
                back.as_ptr(),
                (t + h.prologue.len()) as *mut u8,
                back.len(),
            );
        }
        TRAMPOLINES[i].store(t, Relaxed);
    }
    BASE.store(base, Relaxed);
    ON.store(true, Relaxed);
    let targets: [usize; 6] = [
        create as extern "system" fn(usize, usize) -> u64 as usize,
        alias as extern "system" fn(usize, u64, usize) -> u64 as usize,
        release as extern "system" fn(usize) -> u64 as usize,
        chunk_freed as extern "system" fn(usize, usize, u64) -> u64 as usize,
        map_released as extern "system" fn(usize, usize) -> u64 as usize,
        lock as extern "system" fn(usize) -> u64 as usize,
    ];
    for (h, &to) in HOOKS.iter().zip(&targets) {
        let mut patch = h.prologue.to_vec();
        patch.fill(0x90);
        patch[..14].copy_from_slice(&jump(to));
        // SAFETY: compared above; nothing runs yet.
        if !unsafe { write_code(base + h.rva, &patch) } {
            // A half-placed set would end copies nobody tracks: stop here.
            panic!(
                "geometry on card: {} at {:#x} could not be written after it was compared",
                h.name, h.rva
            );
        }
    }
    if loads {
        for l in &LOADS {
            let mut new = l.old.to_vec();
            if let Some(last) = new.last_mut() {
                *last = 0x38;
            }
            // SAFETY: as above.
            if !unsafe { write_code(base + l.rva, &new) } {
                panic!(
                    "geometry on card: the load at {:#x} could not be written after it was compared",
                    l.rva
                );
            }
        }
    }
    tracing::info!(
        root_view_loads = loads,
        cap_mb = CAP.load(Relaxed) >> 20,
        "geometry on card (VICTORY_GEOMETRY_ON_CARD): streamed buffers placed from now on are read from copies on the card"
    );
}

/// The `stats: geometry on card` line (since the start; alive now).
pub(crate) fn line() {
    if !ON.load(Relaxed) {
        return;
    }
    let (regions, live_bytes, resting, free_units, largest_units) =
        state().as_ref().map_or((0, 0, 0, 0u64, 0u32), |s| {
            let free = s
                .regions
                .iter()
                .flat_map(|r| r.free.values())
                .map(|&n| u64::from(n))
                .sum();
            let largest = s
                .regions
                .iter()
                .flat_map(|r| r.free.values())
                .copied()
                .max()
                .unwrap_or(0);
            (
                s.regions.len(),
                s.live_bytes,
                s.resting.len(),
                free,
                largest,
            )
        });
    let s = |i: usize| STATS[i].load(Relaxed);
    tracing::info!(
        target: "stats",
        copied = s(MADE),
        copied_mb = s(MADE_BYTES) >> 20,
        alive = ALIVE.load(Relaxed),
        alive_mb = live_bytes >> 20,
        regions_mb = regions * REGION >> 20,
        ended = s(ENDED),
        resting,
        free_mb = free_units * UNIT as u64 >> 20,
        largest_free_kb = u64::from(largest_units) * UNIT as u64 >> 10,
        refused_room = s(NO_ROOM),
        refused_room_mb = s(NO_ROOM_BYTES) >> 20,
        refused_size = s(TOO_BIG),
        made_again = s(MADE_AGAIN),
        aliased = s(ALIASED),
        locked = s(LOCKED),
        "geometry on card"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_units_join_and_split() {
        let mut free = BTreeMap::new();
        free.insert(0, 100);
        assert_eq!(take(&mut free, 10), Some(0));
        assert_eq!(take(&mut free, 20), Some(10));
        give(&mut free, 0, 10);
        assert_eq!(take(&mut free, 15), Some(30));
        give(&mut free, 10, 20);
        // 0..30 joined again, 45.. free.
        assert_eq!(free.get(&0), Some(&30));
        give(&mut free, 30, 15);
        assert_eq!(free.len(), 1);
        assert_eq!(free.get(&0), Some(&100));
    }

    /// A new region's first copy takes what it asks, not the region (the
    /// bug of a10f27c: 8 copies filled 8 regions), and later ones fit beside.
    #[test]
    fn a_region_holds_many_copies() {
        let whole = (REGION / UNIT) as u32;
        let mut free = BTreeMap::new();
        free.insert(0, whole);
        let mut r = Region {
            at: 0,
            free,
            largest: whole,
        };
        assert_eq!(r.take(4), Some(0));
        assert_eq!(r.take(4), Some(4));
        assert_eq!(r.take(whole), None);
        assert_eq!(r.largest, whole - 8);
        r.give(0, 4);
        assert_eq!(r.take(whole - 8), Some(8));
        assert_eq!(r.take(5), None);
        assert_eq!(r.largest, 4);
        assert_eq!(r.take(4), Some(0));
    }

    #[test]
    fn prologues_are_long_enough() {
        assert!(
            HOOKS
                .iter()
                .all(|h| h.prologue.len() >= 14 && h.prologue.len() <= 50)
        );
        assert!(LOADS.iter().all(|l| l.old.last() == Some(&0x18)));
    }
}
