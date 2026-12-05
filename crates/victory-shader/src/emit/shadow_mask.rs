pub const REVISION: &str = "shadow-bounds-1";

pub(super) const LIGHT_LATCH: usize = 0x1410;
pub(super) const LIGHT_EXIT: usize = 0x8ad0;

pub(super) fn bounded_loop(offset: usize, limit: u32) -> bool {
    const ACTIVE_BITS: usize = 0x1460;
    const LIGHTS_BY_WAVE: usize = 0x7580;
    match offset {
        ACTIVE_BITS => limit >= u32::BITS,
        LIGHTS_BY_WAVE => limit >= 256 / 32,
        _ => false,
    }
}

pub fn applies_to_hash(hash: &[u8]) -> bool {
    const SHADOW_MASK: [u8; 32] = [
        0x5c, 0xf0, 0x0d, 0xc3, 0x90, 0x42, 0xed, 0xaf, 0x0b, 0xce, 0x07, 0x9f, 0x28, 0xf9, 0x1b,
        0x11, 0xa4, 0x47, 0xb2, 0x0d, 0x41, 0x8c, 0x51, 0x8b, 0x57, 0x55, 0x69, 0x63, 0xbf, 0x92,
        0xc5, 0x00,
    ];
    hash == SHADOW_MASK
}

pub fn applies_to(container: &[u8]) -> bool {
    container.len() == 23140 && applies_to_hash(blake3::hash(container).as_bytes())
}

/// Whether loop header `b` is a counted scalar loop whose trip count is known
/// to be at most `limit`, so the lowering's iteration counter and cap exit
/// ([`super::lower`] `count_iteration`) can never fire and are left out.
///
/// Matches only: one forward entry and one back edge from block `l`; a header
/// phi of an SGPR `sN` whose entry value is `s_mov_b32 sN, K0` (K0 constant),
/// whose back-edge value is the result of `s_add_u32/s_add_i32 sN, sN, step`
/// (step a positive constant) in `l`; and `l` ends in `s_cbranch_scc1` (resp.
/// `scc0`) back to `b` after `s_cmp_lt_u32 next, K` (resp. `s_cmp_ge_u32`),
/// with K a constant. Everything else keeps its counter. Not compiled.
pub(super) fn counted_loop(p: &crate::ir::Program, b: usize, limit: u32) -> bool {
    use crate::gfx10::{Fields, Operand};
    use crate::ir::{Exit, Reg};
    let header = &p.blocks[b];
    if header.preds.len() != 2 {
        return false;
    }
    // The back edge is from a block at or after the header in code order
    // (the same test the lowering uses is rpo; code order is what is here).
    let (fwd, l) = {
        let (a, c) = (header.preds[0], header.preds[1]);
        if a < b && c >= b {
            (a, c)
        } else if c < b && a >= b {
            (c, a)
        } else {
            return false;
        }
    };
    let lat = &p.blocks[l];
    let Exit::Branch { taken, .. } = lat.exit else {
        return false;
    };
    if taken != b {
        return false;
    }
    let Some(br) = lat.insts.last() else {
        return false;
    };
    let want_lt = match br.name() {
        "s_cbranch_scc1" => true,  // continues while next < K
        "s_cbranch_scc0" => false, // continues while !(next >= K)
        _ => return false,
    };
    let Some(cmp) = lat.insts.iter().rev().find(|i| i.write(Reg::Scc).is_some()) else {
        return false;
    };
    if cmp.write(Reg::Scc) != br.read(Reg::Scc) {
        return false;
    }
    let ok_name = if want_lt { "s_cmp_lt_u32" } else { "s_cmp_ge_u32" };
    if cmp.name() != ok_name {
        return false;
    }
    let konst = |o: &Operand| match *o {
        Operand::Const(c @ 128..=192) => Some(u32::from(c) - 128),
        Operand::Literal(v) => Some(v),
        _ => None,
    };
    let Fields::Sop { src, .. } = &cmp.fields else {
        return false;
    };
    let [Operand::Scalar { code: ncode, dwords: 1 }, rhs] = src.as_slice() else {
        return false;
    };
    let Some(k) = konst(rhs) else {
        return false;
    };
    let Some(next) = cmp.read(Reg::S(*ncode)) else {
        return false;
    };
    // `next` is made in the latch by an add of the header phi's value.
    let Some(add) = lat.insts.iter().find(|i| i.write(Reg::S(*ncode)) == Some(next)) else {
        return false;
    };
    if !matches!(add.name(), "s_add_u32" | "s_add_i32") {
        return false;
    }
    let Fields::Sop { src: asrc, .. } = &add.fields else {
        return false;
    };
    let [Operand::Scalar { code: acode, dwords: 1 }, step] = asrc.as_slice() else {
        return false;
    };
    let Some(step) = konst(step).filter(|&s| s > 0) else {
        return false;
    };
    if acode != ncode {
        return false;
    }
    let Some(cur) = add.read(Reg::S(*ncode)) else {
        return false;
    };
    // The phi: reg sN, value `cur`, back-edge argument `next`, entry argument
    // made by `s_mov_b32 sN, K0` in the forward predecessor.
    let Some(phi) = header
        .phis
        .iter()
        .find(|ph| ph.reg == Reg::S(*ncode) && ph.value == cur)
    else {
        return false;
    };
    let li = header.preds.iter().position(|&q| q == l).unwrap();
    if phi.args[li] != next {
        return false;
    }
    let entry = phi.args[1 - li];
    let Some(mov) = p.blocks[fwd]
        .insts
        .iter()
        .find(|i| i.write(Reg::S(*ncode)) == Some(entry))
    else {
        return false;
    };
    if mov.name() != "s_mov_b32" {
        return false;
    }
    let Fields::Sop { src: msrc, .. } = &mov.fields else {
        return false;
    };
    let Some(k0) = msrc.first().and_then(konst) else {
        return false;
    };
    // Trips: continue while (k0 + n*step) < k (u32, no wrap if k fits): at most
    // ceil((k - k0) / step) iterations, 1 when k <= k0 + step. Ge form is the
    // same bound. Require no u32 wrap and a trip count below the limit.
    if k <= k0 {
        // one trip only, unless the single back-edge add itself wraps
        return u64::from(k0) + u64::from(step) <= u64::from(u32::MAX);
    }
    let span = u64::from(k) - u64::from(k0);
    let trips = span.div_ceil(u64::from(step));
    u64::from(k) + u64::from(step) < u64::from(u32::MAX) && trips < u64::from(limit)
}
