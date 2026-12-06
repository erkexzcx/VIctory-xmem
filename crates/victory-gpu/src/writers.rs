//! Diagnostics: by 64 KiB page of title memory, the frame in which each of
//! our writers last wrote it or changed what it shows, so that a texture
//! found changed after its upload (`crate::draw`) can be told apart: changed
//! by one of ours (and which), by the title's CPU (the write watch saw it and
//! none of ours wrote it), or by neither (the card, or memory the watch does
//! not cover).

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// Who changed title memory.
#[derive(Clone, Copy)]
pub(crate) enum Who {
    /// A title buffer copy done in title memory (`crate::host::copy_mapped`).
    Copy,
    /// A DirectStorage request completed.
    Storage,
    /// The kernel writes it (a file read).
    Kernel,
    /// Pages bound, unbound or made real (`crate::um::lazy`).
    Bind,
    Unbind,
    Reveal,
    /// The runtime mapped or unmapped it, or a view of physical pages there.
    Map,
    /// A texture to buffer copy landed.
    ReadBack,
    /// Shader writes to physical pages landed (`crate::inplace`).
    Gpu,
    /// What the card wrote of it (`crate::watch::card_wrote`).
    Card,
}

const KINDS: usize = 10;
const NAMES: [&str; KINDS] = [
    "copy", "storage", "kernel", "bind", "unbind", "reveal", "map", "readback", "gpu", "card",
];
const PAGE: usize = 64 << 10;

/// Per page, one past the frame each writer last changed it (0: never).
static BOOK: Mutex<Option<HashMap<usize, [u64; KINDS]>>> = Mutex::new(None);

/// The write watch's asking number when each of the last frames was first
/// seen here, by frame modulo the ring's length.
const RING: usize = 1024;
static ASKED_AT: [(AtomicU64, AtomicU64); RING] =
    [const { (AtomicU64::new(0), AtomicU64::new(0)) }; RING];

fn seen(frame: u64) {
    let (at, asked) = &ASKED_AT[frame as usize % RING];
    if at.load(Ordering::Relaxed) != frame + 1 {
        asked.store(crate::watch::asked_so_far(), Ordering::Relaxed);
        at.store(frame + 1, Ordering::Relaxed);
    }
}

/// The asking number when `frame` began, if the ring still has it.
fn asked_when(frame: u64) -> Option<u64> {
    let (at, asked) = &ASKED_AT[frame as usize % RING];
    (at.load(Ordering::Relaxed) == frame + 1).then(|| asked.load(Ordering::Relaxed))
}

pub(crate) fn note(at: usize, len: usize, who: Who) {
    if len == 0 {
        return;
    }
    let frame = crate::frame::current();
    seen(frame);
    let mut book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
    let book = book.get_or_insert_with(HashMap::new);
    for page in at / PAGE..at.saturating_add(len).div_ceil(PAGE) {
        book.entry(page).or_insert([0; KINDS])[who as usize] = frame + 1;
    }
}

/// What changed `[at, at + len)` from frame `since` on: each writer of ours
/// with the frames after `since` it last did, and `cpu` if the write watch
/// found pages written after `since` began (ours note it too: `cpu` alone
/// is the title's), `cpu?` if the watch has nothing to say of the memory.
pub(crate) fn since(at: usize, len: usize, since: u64) -> String {
    seen(crate::frame::current());
    let mut out: Vec<String> = Vec::new();
    {
        let book = BOOK.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(book) = book.as_ref() {
            let mut last = [0u64; KINDS];
            for page in at / PAGE..at.saturating_add(len).div_ceil(PAGE) {
                if let Some(frames) = book.get(&page) {
                    for (k, &f) in frames.iter().enumerate() {
                        last[k] = last[k].max(f);
                    }
                }
            }
            for (k, &f) in last.iter().enumerate() {
                if f > since {
                    out.push(format!("{}@+{}", NAMES[k], f - 1 - since));
                }
            }
        }
    }
    match crate::watch::writes(at, at.saturating_add(len), false) {
        Some((_, pages)) => {
            // `cpu`: found written by an asking after the upload's frame;
            // `cpu0`: by one in that frame (the upload's own may be it).
            let newest = pages.iter().map(|&(_, version)| version).max().unwrap_or(0);
            match (asked_when(since), asked_when(since + 1)) {
                (_, Some(after)) if newest > after => out.push("cpu".into()),
                (Some(at), _) if newest > at => out.push("cpu0".into()),
                _ => {}
            }
        }
        None => out.push("cpu?".into()),
    }
    if out.is_empty() {
        "none".into()
    } else {
        out.join(",")
    }
}
