//! Diagnostics: whether the card sees at each lazily bound page of title
//! memory what the processor sees there. A page of a pool is one buffer of
//! the driver's; the processor reads it through its pool's window, the
//! card through the mirror of title addresses. The two are the same memory,
//! so a page they disagree on, and go on disagreeing on while neither
//! changes, is a page the card is shown wrongly: its draws read something
//! else there (zeros, another page, an old one).
//!
//! Off with `VICTORY_AUDIT_VIEWS=0`.

use super::*;

/// Pages looked at a round, and rounds a second (at most).
const ROUND: usize = 512;
const ROUND_MS: u64 = 250;
/// Pages one copy of the card's reads (consecutive in the pool too).
const RUN: usize = 16;
/// Mismatches told in full; the rest are counted.
const TOLD: u64 = 64;

pub(super) fn start() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::AcqRel)
        || std::env::var_os("VICTORY_AUDIT_VIEWS").is_some_and(|v| v == "0")
    {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("view audit".into())
        .spawn(run);
}

#[derive(Default)]
struct Counts {
    pages: u64,
    same: u64,
    unread: u64,
    moving: u64,
    differ: u64,
    card_zero: u64,
    cpu_zero: u64,
    title_pages: u64,
    title_same: u64,
    title_moving: u64,
    title_differ: u64,
}

fn run() {
    while crate::host::made_host().is_none() {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    std::thread::sleep(std::time::Duration::from_secs(20));
    tracing::info!("view audit: comparing what the card and the processor see at each bound page");
    let first = SPACE.0 >> 16;
    let mut page = first;
    let mut cpu = vec![0u8; RUN * K64];
    let mut card = vec![0u8; RUN * K64];
    let mut again_cpu = vec![0u8; K64];
    let mut again_card = vec![0u8; K64];
    let mut title = vec![0u8; K64];
    let mut again_title = vec![0u8; K64];
    let mut counts = Counts::default();
    let mut told = std::collections::HashSet::new();
    let mut sweeps = 0u64;
    let mut last_line = crate::clock::Instant::now();
    loop {
        let began = crate::clock::Instant::now();
        let mut looked = 0;
        while looked < ROUND {
            let Some((at_page, n)) = lazy::next_bound(page, RUN) else {
                page = first;
                sweeps += 1;
                break;
            };
            page = at_page + n;
            looked += n;
            let at = at_page << 16;
            let len = n * K64;
            if !mirrored_at(at as u64, len as u64) {
                counts.unread += n as u64;
                continue;
            }
            if !crate::pull::read_by_card(at, card.as_mut_ptr(), len) {
                counts.unread += n as u64;
                continue;
            }
            for k in 0..n {
                let page_at = at + k * K64;
                counts.pages += 1;
                let Some(window) = lazy::linear(page_at, K64) else {
                    counts.unread += 1;
                    continue;
                };
                let seen = &mut cpu[k * K64..(k + 1) * K64];
                // SAFETY: a pool's window, mapped for as long as the pool
                // lives; a fault fails the read.
                if !unsafe { crate::safecopy::read_wc(seen.as_mut_ptr(), window as *const u8, K64) } {
                    counts.unread += 1;
                    continue;
                }
                // The title's own view of a page it touched (`REAL`) is the
                // same memory as the window, unless the title's address came
                // loose from the pool's page: then what the title writes
                // there, the card never sees.
                if lazy::bits(page_at) & 2 != 0 {
                    counts.title_pages += 1;
                    // SAFETY: a page the title touched, mapped at its address;
                    // a fault fails the read.
                    if unsafe {
                        crate::safecopy::copy_direct(title.as_mut_ptr(), page_at as *const u8, K64)
                    } {
                        if title[..] == seen[..] {
                            counts.title_same += 1;
                        } else {
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            let read_again = lazy::bits(page_at) & 2 != 0
                                && unsafe {
                                    crate::safecopy::copy_direct(
                                        again_title.as_mut_ptr(),
                                        page_at as *const u8,
                                        K64,
                                    )
                                }
                                && lazy::linear(page_at, K64).is_some_and(|window| unsafe {
                                    crate::safecopy::read_wc(
                                        again_cpu.as_mut_ptr(),
                                        window as *const u8,
                                        K64,
                                    )
                                });
                            if !read_again
                                || again_title[..] != title[..]
                                || again_cpu[..] != seen[..]
                                || again_title == again_cpu
                            {
                                counts.title_moving += 1;
                            } else {
                                counts.title_differ += 1;
                                if counts.title_differ <= TOLD && told.insert(page_at | 1) {
                                    let differing = again_title
                                        .iter()
                                        .zip(again_cpu.iter())
                                        .filter(|(a, b)| a != b)
                                        .count();
                                    tracing::warn!(
                                        at = format_args!("{page_at:#x}"),
                                        lazy_bits = format_args!("{:#x}", lazy::bits(page_at)),
                                        pool_index_flags_age = ?residency::page_state(page_at),
                                        resident = resident(page_at, K64),
                                        differing,
                                        title_zero = again_title.iter().all(|&b| b == 0),
                                        window_zero = again_cpu.iter().all(|&b| b == 0),
                                        sweeps,
                                        "view audit: the title's address shows other bytes than its pool's page, and goes on doing so"
                                    );
                                }
                            }
                        }
                    }
                }
                let shown = &card[k * K64..(k + 1) * K64];
                if seen[..] == shown[..] {
                    counts.same += 1;
                    continue;
                }
                // Again a moment later, both: memory being written by either
                // side is not what is looked for.
                std::thread::sleep(std::time::Duration::from_millis(20));
                let Some(window) = lazy::linear(page_at, K64) else {
                    counts.unread += 1;
                    continue;
                };
                let read_again = unsafe {
                    crate::safecopy::read_wc(again_cpu.as_mut_ptr(), window as *const u8, K64)
                } && crate::pull::read_by_card(page_at, again_card.as_mut_ptr(), K64);
                if !read_again {
                    counts.unread += 1;
                    continue;
                }
                if again_cpu[..] != seen[..] || again_card[..] != shown[..] || again_cpu == again_card {
                    counts.moving += 1;
                    continue;
                }
                counts.differ += 1;
                let card_zero = again_card.iter().all(|&b| b == 0);
                let cpu_zero = again_cpu.iter().all(|&b| b == 0);
                counts.card_zero += u64::from(card_zero);
                counts.cpu_zero += u64::from(cpu_zero);
                if counts.differ > TOLD || !told.insert(page_at) {
                    continue;
                }
                let differing = again_cpu
                    .iter()
                    .zip(again_card.iter())
                    .filter(|(a, b)| a != b)
                    .count();
                let first_differing = again_cpu
                    .iter()
                    .zip(again_card.iter())
                    .position(|(a, b)| a != b)
                    .unwrap_or(0);
                // Is what the card shows another page's of the same pool?
                let state = residency::page_state(page_at);
                tracing::warn!(
                    at = format_args!("{page_at:#x}"),
                    lazy_bits = format_args!("{:#x}", lazy::bits(page_at)),
                    pool_index_flags_age = ?state,
                    resident = resident(page_at, K64),
                    touches_card = touches_card(page_at, K64),
                    wanted = lazy::wanted_at(page_at),
                    differing,
                    first_differing,
                    card_zero,
                    cpu_zero,
                    sweeps,
                    "view audit: the card sees other bytes than the processor at a bound page, and goes on doing so"
                );
            }
        }
        if last_line.elapsed() >= std::time::Duration::from_secs(30) {
            last_line = crate::clock::Instant::now();
            tracing::info!(
                pages = counts.pages,
                same = counts.same,
                unread = counts.unread,
                moving = counts.moving,
                differ = counts.differ,
                card_zero = counts.card_zero,
                cpu_zero = counts.cpu_zero,
                title_pages = counts.title_pages,
                title_same = counts.title_same,
                title_moving = counts.title_moving,
                title_differ = counts.title_differ,
                sweeps,
                "view audit"
            );
        }
        let spent = began.elapsed().as_millis() as u64;
        if spent < ROUND_MS {
            std::thread::sleep(std::time::Duration::from_millis(ROUND_MS - spent));
        }
    }
}
