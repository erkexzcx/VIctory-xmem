//! The console's audio DSP (`chad.dll`): streams that convolve blocks of
//! float samples with an impulse response (reverb), or run other block
//! transforms, on a coprocessor.
//!
//! A title connects once with a memory block for the DSP, activates
//! streams, and submits one command per block (gains, an input and an
//! output buffer). Activation hands back a status block whose second word is
//! the ticket of the last completed command and whose fourth is its result;
//! the title checks it one block later and treats a late command as an
//! overrun. Commands complete when submitted here.
//!
//! The transforms themselves are not computed: the hardware takes impulse
//! responses already in its own partitioned frequency-domain layout, which
//! is not known. Convolutions with a speaker filter, like the phone speaker
//! that carries callers' voices (nearly all of the response's energy in its
//! first ~64 ms), pass their input through louder; every other output is
//! silence, so reverb returns are dry.
// shortcut: no convolution or block transform; speaker filters pass
// through, the rest are zeros. Needs the coprocessor's impulse response and
// spectrum layouts to do better.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::Mutex;

use super::xasync::E_INVALIDARG;
use super::xgameruntime::{HRESULT, S_OK};
use crate::{HleModule, hle_export};

const E_POINTER: HRESULT = 0x8000_4003_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;

const CONVOLUTION: u32 = 1;
/// Option bits that need a stereo stream, and one convolution refuses.
const STEREO_OPTIONS: u32 = 2 | 8;
const NOT_FOR_CONVOLUTION: u32 = 4;
const PASS_GAIN: f32 = 5.0;

/// Share of a response's energy in its first [`EARLY_BLOCKS`] blocks at or
/// above which its convolution passes the input through (see [`passes`]).
const PASS_EARLY_SHARE: f32 = 0.98;
/// Blocks of the coprocessor's layout: 2048 floats each (one 1024-frame
/// partition); 3 of them are about 64 ms.
const BLOCK_FLOATS: usize = 2048;
const EARLY_BLOCKS: usize = 3;
/// First word of the trailing block that is not a partition.
const FOOTER_MAGIC: u32 = 0xFFFF_ACE1;
/// The most floats of a response that are read: the title's largest has
/// 243712 (119 blocks).
const MAX_IR_FLOATS: u32 = 0x8_0000;

/// The share of a response's energy in its first [`EARLY_BLOCKS`] blocks,
/// the trailing footer block left out. Each block holds the spectrum of one
/// partition, so its energy is that partition's (Parseval), whatever the
/// bin order. `None` when there is nothing to measure or it is not finite.
/// Only whole blocks count: a response shorter than one block, or a lone
/// footer, gives `None` (no pass). [`response_of`] gives only whole blocks.
fn early_share(response: &[f32]) -> Option<f32> {
    let mut blocks = response.len() / BLOCK_FLOATS;
    if blocks > 0 && response[(blocks - 1) * BLOCK_FLOATS].to_bits() == FOOTER_MAGIC {
        blocks -= 1;
    }
    let energy = |b: usize| -> f64 {
        response[b * BLOCK_FLOATS..(b + 1) * BLOCK_FLOATS]
            .iter()
            .map(|&v| f64::from(v) * f64::from(v))
            .sum()
    };
    let total: f64 = (0..blocks).map(energy).sum();
    let early: f64 = (0..blocks.min(EARLY_BLOCKS)).map(energy).sum();
    (total.is_finite() && total > 0.0).then(|| (early / total) as f32)
}

/// Whether a stream's commands pass their input through louder instead of
/// giving silence. The transforms are not computed (see the module notes):
/// a speaker filter (a phone caller's voice), whose response is over within
/// a few blocks, is near enough to its input; a room's reverb is not, and
/// passed it would come back as a second, louder copy of the dry sound (an
/// echo on speech indoors). Of the title's 227 responses, 41 have at least
/// 98% of their energy in the first three blocks and the rest under 95%.
fn passes(kind: u32, response: &[f32]) -> (bool, Option<f32>) {
    if kind != CONVOLUTION {
        return (false, None);
    }
    let share = early_share(response);
    (share.is_some_and(|s| s >= PASS_EARLY_SHARE), share)
}

/// The response a description names, empty when it names none or one that
/// is not whole blocks or is larger than [`MAX_IR_FLOATS`]: the size comes
/// from the title's description, so it bounds the read. Activation does not
/// refuse such a response (it never did): it only does not pass.
fn response_of(desc: &StreamDesc) -> &[f32] {
    let (ir, ir_floats) = (desc.ir, desc.ir_floats);
    if ir.is_null()
        || ir_floats == 0
        || ir_floats > MAX_IR_FLOATS
        || ir_floats as usize % BLOCK_FLOATS != 0
    {
        &[]
    } else {
        // SAFETY: the title's description names `ir_floats` floats at `ir`,
        // read during activation as the hardware would.
        unsafe { std::slice::from_raw_parts(ir, ir_floats as usize) }
    }
}

/// Logs each stream shape the first time it is activated, at info level, so a
/// play log shows which impulse responses the title uses and which pass.
fn note_shape(desc: &StreamDesc, passes: bool, early_share: Option<f32>) {
    static SEEN: Mutex<Vec<(u32, u32, u32, u32, u32)>> = Mutex::new(Vec::new());
    let (kind, options, frames, channels, ir_floats) = (
        desc.kind,
        desc.options,
        desc.frames,
        desc.channels,
        desc.ir_floats,
    );
    let key = (kind, options, frames, channels, ir_floats);
    {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        if seen.contains(&key) || seen.len() >= 256 {
            return;
        }
        seen.push(key);
    }
    tracing::info!(
        kind,
        options,
        frames,
        channels,
        ir_floats,
        passes,
        early_share = early_share.unwrap_or(f32::NAN),
        "audio DSP stream shape first activated"
    );
}

pub(crate) struct Dsp {
    max_streams: u32,
    active: Mutex<u32>,
}

/// What activation describes.
#[repr(C, packed)]
pub(crate) struct StreamDesc {
    kind: u32,
    options: u32,
    frames: u32,
    channels: u32,
    ir_floats: u32,
    ir: *const f32,
}

/// The status block a stream's owner polls.
#[repr(C)]
pub(crate) struct Status {
    submitted: u32,
    completed: u32,
    reserved: u32,
    result: HRESULT,
}

pub(crate) struct Stream {
    dsp: *mut Dsp,
    frames: u32,
    channels: u32,
    passes: bool,
    status: Box<Status>,
}

/// One block of work.
#[repr(C)]
pub(crate) struct Command {
    gains: [f32; 2],
    input: *const f32,
    output: *mut f32,
    reserved: u64,
}

pub(crate) extern "system" fn XDspConnectWithMaximumStreamLimit(
    base: *mut c_void,
    base_length: u32,
    ir_seconds: u32,
    max_streams: u32,
    max_channels: u32,
    out: *mut *mut Dsp,
) -> HRESULT {
    if base.is_null()
        || !(0x1_0000..=0x1F40_0000).contains(&base_length)
        || ir_seconds > 0x80
        || max_streams > 0x100
        || max_channels > 2
    {
        return E_INVALIDARG;
    }
    if out.is_null() {
        return E_POINTER;
    }
    tracing::info!(
        base_length,
        ir_seconds,
        max_streams,
        max_channels,
        "audio DSP connected"
    );
    let dsp = Box::new(Dsp {
        max_streams,
        active: Mutex::new(0),
    });
    // SAFETY: checked non-null.
    unsafe { out.write(Box::into_raw(dsp)) };
    S_OK
}

pub(crate) extern "system" fn XDspDisconnect(dsp: *mut Dsp) -> HRESULT {
    if dsp.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspConnectWithMaximumStreamLimit`; disconnected
    // once, after its streams.
    drop(unsafe { Box::from_raw(dsp) });
    S_OK
}

fn valid(desc: &StreamDesc) -> bool {
    let (kind, options, frames, channels) = (desc.kind, desc.options, desc.frames, desc.channels);
    let shape = if kind == CONVOLUTION {
        (1..=2).contains(&channels)
            && matches!(frames, 0x200 | 0x400)
            && options & NOT_FOR_CONVOLUTION == 0
    } else {
        channels == 1 && matches!(frames, 0x200 | 0x400 | 0x800)
    };
    shape && (options & STEREO_OPTIONS == 0 || channels == 2)
}

pub(crate) extern "system" fn XDspActivate(
    dsp: *mut Dsp,
    desc: *const StreamDesc,
    status: *mut *const Status,
    stream: *mut *mut Stream,
) -> HRESULT {
    if status.is_null() || stream.is_null() {
        return E_POINTER;
    }
    if dsp.is_null() || desc.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null; the title passes its description.
    let desc = unsafe { &*desc };
    if !valid(desc) {
        return E_INVALIDARG;
    }
    let (kind, options, frames, channels, ir_floats) = (
        desc.kind,
        desc.options,
        desc.frames,
        desc.channels,
        desc.ir_floats,
    );
    let (passes, share) = passes(kind, response_of(desc));
    note_shape(desc, passes, share);
    tracing::debug!(
        kind,
        options,
        frames,
        channels,
        ir_floats,
        passes,
        "audio DSP stream activated"
    );
    {
        // SAFETY: a connection from `XDspConnectWithMaximumStreamLimit`.
        let dsp = unsafe { &*dsp };
        let mut active = dsp.active.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= dsp.max_streams {
            return E_OUTOFMEMORY;
        }
        *active += 1;
    }
    let new = Box::new(Stream {
        dsp,
        frames,
        channels,
        passes,
        status: Box::new(Status {
            submitted: 0,
            completed: 0,
            reserved: 0,
            result: S_OK,
        }),
    });
    // SAFETY: checked non-null.
    unsafe {
        status.write(&*new.status);
        stream.write(Box::into_raw(new));
    }
    S_OK
}

pub(crate) extern "system" fn XDspDeactivate(stream: *mut Stream) -> HRESULT {
    if stream.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: made by `XDspActivate`; deactivated once.
    let stream = unsafe { Box::from_raw(stream) };
    // SAFETY: the connection outlives its streams.
    let dsp = unsafe { &*stream.dsp };
    *dsp.active.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
    S_OK
}

/// Completes the command at once: a short convolution passes its input
/// through louder, any other output block is silence.
pub(crate) extern "system" fn XDspSubmitCommand(
    stream: *mut Stream,
    command: *const Command,
    ticket: *mut u32,
) -> HRESULT {
    if stream.is_null() || command.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: a stream from `XDspActivate`, the title's command.
    let (stream, command) = unsafe { (&mut *stream, &*command) };
    if !command.output.is_null() {
        let samples = (stream.frames * stream.channels) as usize;
        if stream.passes && !command.input.is_null() {
            unsafe {
                std::ptr::copy(command.input, command.output, samples);
                for sample in std::slice::from_raw_parts_mut(command.output, samples) {
                    *sample = (*sample * PASS_GAIN).clamp(-1.0, 1.0);
                }
            }
        } else {
            // SAFETY: the title's output buffer holds one block of the stream.
            unsafe { std::ptr::write_bytes(command.output, 0, samples) };
        }
    }
    let status = &mut *stream.status;
    let next = status.submitted.wrapping_add(1);
    // SAFETY: the status block is read by title code on other threads.
    unsafe {
        std::ptr::write_volatile(&mut status.submitted, next);
        std::ptr::write_volatile(&mut status.result, S_OK);
        std::ptr::write_volatile(&mut status.completed, next);
    }
    if !ticket.is_null() {
        // SAFETY: optional out parameter.
        unsafe { ticket.write(next) };
    }
    S_OK
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dsp",
        dlls: &["chad.dll"],
        exports: vec![
            hle_export!(XDspConnectWithMaximumStreamLimit),
            hle_export!(XDspDisconnect),
            hle_export!(XDspActivate),
            hle_export!(XDspDeactivate),
            hle_export!(XDspSubmitCommand),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speaker_filters_pass_and_rooms_do_not() {
        let mut speaker = vec![0f32; 20 * BLOCK_FLOATS];
        speaker[..BLOCK_FLOATS].fill(1.0);
        speaker[3 * BLOCK_FLOATS..4 * BLOCK_FLOATS].fill(0.001);
        speaker[19 * BLOCK_FLOATS] = f32::from_bits(FOOTER_MAGIC);
        let (pass, share) = passes(CONVOLUTION, &speaker);
        assert!(pass && share.unwrap() > 0.99, "{share:?}");

        // A room: energy halving block by block over 20 blocks.
        let mut room = vec![0f32; 21 * BLOCK_FLOATS];
        for b in 0..20 {
            room[b * BLOCK_FLOATS..(b + 1) * BLOCK_FLOATS].fill(0.5f32.powf(b as f32 / 4.0));
        }
        room[20 * BLOCK_FLOATS] = f32::from_bits(FOOTER_MAGIC);
        let (pass, share) = passes(CONVOLUTION, &room);
        assert!(!pass && share.unwrap() < 0.9, "{share:?}");

        // Nothing to measure, or not a convolution: no pass.
        assert!(!passes(CONVOLUTION, &[]).0);
        assert!(!passes(2, &speaker).0);
    }

    #[test]
    fn a_response_is_read_only_within_its_bounds() {
        let ir = vec![1f32; BLOCK_FLOATS];
        let desc = |ir_floats| StreamDesc {
            kind: CONVOLUTION,
            options: 0,
            frames: 0x400,
            channels: 1,
            ir_floats,
            ir: ir.as_ptr(),
        };
        assert_eq!(response_of(&desc(BLOCK_FLOATS as u32)).len(), BLOCK_FLOATS);
        // Past the bound, or not whole blocks: nothing is read.
        assert!(response_of(&desc(u32::MAX)).is_empty());
        assert!(response_of(&desc(MAX_IR_FLOATS + BLOCK_FLOATS as u32)).is_empty());
        assert!(response_of(&desc(BLOCK_FLOATS as u32 - 1)).is_empty());
    }

    #[test]
    fn convolution_stream_as_the_title_drives_it() {
        let mut base = vec![0u8; 0x10_0000];
        let mut dsp = std::ptr::null_mut();
        assert_eq!(
            XDspConnectWithMaximumStreamLimit(
                base.as_mut_ptr().cast(),
                0x10_0000,
                24,
                0x80,
                1,
                &mut dsp
            ),
            S_OK
        );
        // One block whose energy is all early: a speaker filter, which passes.
        let ir = vec![0.25f32; 0x800];
        // Stereo convolution with option 2, as the title asks for.
        let desc = StreamDesc {
            kind: CONVOLUTION,
            options: 2,
            frames: 0x400,
            channels: 2,
            ir_floats: 0x800,
            ir: ir.as_ptr(),
        };
        let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
        assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
        let mut output = vec![1f32; 0x800];
        let input = vec![0.5f32; 0x800];
        let command = Command {
            gains: [1.0, 1.0],
            input: input.as_ptr(),
            output: output.as_mut_ptr(),
            reserved: 0,
        };
        let mut ticket = 0;
        assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
        // SAFETY: the stream's status block.
        let (completed, result) = unsafe { ((*status).completed, (*status).result) };
        assert_eq!((completed, result), (ticket, S_OK));
        assert!(output.iter().all(|&s| s == 1.0));
        assert_eq!(XDspDeactivate(stream), S_OK);

        // Mono streams refuse stereo options; transforms are mono only.
        let bad = StreamDesc {
            channels: 1,
            ..desc
        };
        assert_eq!(
            XDspActivate(dsp, &bad, &mut status, &mut stream),
            E_INVALIDARG
        );
        let transform = StreamDesc {
            kind: 2,
            options: 0,
            channels: 1,
            ir_floats: 0,
            ir: std::ptr::null(),
            ..desc
        };
        assert_eq!(
            XDspActivate(dsp, &transform, &mut status, &mut stream),
            S_OK
        );
        assert_eq!(XDspDeactivate(stream), S_OK);
        assert_eq!(XDspDisconnect(dsp), S_OK);
    }
}
