//! Internal `Permute` backend: for 32-bit keccak on the bit-interleaved
//! state.
//!
//! Each 64-bit lane is kept as a pair of 32-bit halves: the even-indexed
//! bits of the lane packed into one `u32`, the odd-indexed bits packed
//! into the other (see [`crate::conv_into_bi`]/[`crate::conv_from_bi`]).
//! This lets every step of the round function run with only 32-bit
//! operations, which avoids emulating 64-bit rotates. This module
//! computes the same permutation, following the same lane layout,
//! rotation offsets and round constants, but is plain
//! portable Rust rather than hand-written Cortex-M assembly.

use crate::consts::{RHO, ROUNDS};
use crate::Permute;
use crate::{conv_from_bi, conv_into_bi};
use core::convert::TryInto;
use core::iter::Iterator;
use unroll::unroll_for_loops;

#[cfg(all(target_arch = "arm", not(feature = "no_asm")))]
use crate::keccak_permute_armv8m::epcc_keccak_permute_asm;

// Round constants split into their even-bit and odd-bit halves (so that
// `RC[r].even` combined with `RC[r].odd` the way [`crate::conv_from_bi`]
// combines a lane's halves equals `crate::permutation_64::RC[r]`).
#[derive(Clone, Copy)]
struct RcT {
    even: u32,
    odd: u32,
}

const RC: [RcT; ROUNDS] = [
    RcT { even: 0x0000_0001, odd: 0x0000_0000 },
    RcT { even: 0x0000_0000, odd: 0x0000_0089 },
    RcT { even: 0x0000_0000, odd: 0x8000_008b },
    RcT { even: 0x0000_0000, odd: 0x8000_8080 },
    RcT { even: 0x0000_0001, odd: 0x0000_008b },
    RcT { even: 0x0000_0001, odd: 0x0000_8000 },
    RcT { even: 0x0000_0001, odd: 0x8000_8088 },
    RcT { even: 0x0000_0001, odd: 0x8000_0082 },
    RcT { even: 0x0000_0000, odd: 0x0000_000b },
    RcT { even: 0x0000_0000, odd: 0x0000_000a },
    RcT { even: 0x0000_0001, odd: 0x0000_8082 },
    RcT { even: 0x0000_0000, odd: 0x0000_8003 },
    RcT { even: 0x0000_0001, odd: 0x0000_808b },
    RcT { even: 0x0000_0001, odd: 0x8000_000b },
    RcT { even: 0x0000_0001, odd: 0x8000_008a },
    RcT { even: 0x0000_0001, odd: 0x8000_0081 },
    RcT { even: 0x0000_0000, odd: 0x8000_0081 },
    RcT { even: 0x0000_0000, odd: 0x8000_0008 },
    RcT { even: 0x0000_0000, odd: 0x0000_0083 },
    RcT { even: 0x0000_0000, odd: 0x8000_8003 },
    RcT { even: 0x0000_0001, odd: 0x8000_8088 },
    RcT { even: 0x0000_0000, odd: 0x8000_0088 },
    RcT { even: 0x0000_0001, odd: 0x0000_8000 },
    RcT { even: 0x0000_0000, odd: 0x8000_8082 },
];

/// Rotate a bit-interleaved 64-bit lane left by `r` bits.
/// Even/odd halves and rotations of odd amounts cause swaps.
#[inline(always)]
#[allow(dead_code)] // Used in documentation examples
fn rotl64_bi(e: u32, o: u32, r: u32) -> (u32, u32) {
    if r % 2 == 0 {
        // todo & 1
        (e.rotate_left(r >> 1), o.rotate_left(r >> 1))
    } else {
        (o.rotate_left((r + 1) >> 1), e.rotate_left(r >> 1))
    }
}

/// Rotate a bit-interleaved 64-bit lane left by `r` bits.
/// Even/odd halves and rotations of odd amounts cause swaps.
#[inline(always)]
#[allow(dead_code)] // Used in documentation examples
fn rotl64(w: u32, r: u32, eo: usize) -> u32 {
    if r & 1 == 0 {
        // Rotate is even -> odd stays odd, even stays even
        w.rotate_left(r >> 1)
    } else {
        // Rotate is odd -> odd becomes even, even becomes odd
        if eo == 0 {
            w.rotate_left(r >> 1)
        } else {
            w.rotate_left((r + 1) >> 1)
        }
    }
}

/// Pi (Algorithm 3 of FIPS-202): output lane A'[x,y] comes from input lane
/// A[PI_SRC[y][x]], with PI_SRC[y][x] = (x + 3y) % 5 + 5x. Precomputed so
/// the unrolled rounds never evaluate `% 5` at runtime.
const PI_SRC: [[usize; 5]; 5] = [
    [0, 6, 12, 18, 24], // y=0
    [3, 9, 10, 16, 22], // y=1
    [1, 7, 13, 19, 20], // y=2
    [4, 5, 11, 17, 23], // y=3
    [2, 8, 14, 15, 21], // y=4
];

// In-place state layout (the scheme of XKCP's KeccakP-1600-inplace32BI.c).
//
// A round is computed one half-row at a time: the 5 words of one channel
// (even or odd) of one output row. Each half-row is written back into the
// same 5 words it read, so no second buffer is needed and only 5 rotated
// values are live at once - few enough to stay in Cortex-M registers.
// Gathering both channels of a row first (10 live values plus the 10 D
// values) does not fit and spills.
//
// Writing results where their inputs came from means two things move from
// round to round, and both are tracked statically in the tables below:
//
// 1. Lane position. Output x of row y is stored in the slot of input lane
//    PI_SRC[y][x'], with x' = (x + S*y) % 5. Before the round that slot held
//    the input of output (x', y), which by Pi is lane ((x' + 3y) % 5, x').
//    Substituting x':
//      first:  x' + 3y = x + (S+3)*y
//      second: x'      = x + S*y
//    so each round logical lane (x, y) moves to
//      T(x, y) = M * (x, y) (mod 5),  M = [[1, S+3], [1, S]].
//    For S = 2, M = [[1, 5], [1, 2]] = [[1, 0], [1, 2]] (mod 5): x never
//    changes, so lanes stay in their column and only the row moves. And
//    M^4 = [[1, 0], [15, 16]] = I (mod 5), so after 4 rounds every lane is
//    back in its own slot. LANES[1..4] are M, M^2, M^3.
// 2. Which word holds the even half. With an odd Rho offset the output's
//    even half is computed from the input's odd half and stored in that
//    input's word, so the slot's halves swap. With S = 2 these swaps also
//    cancel after 4 rounds. (With S = 1 the lanes return but 16 slots are
//    still swapped, so S = 1 cannot be looped every 4 rounds.)
const S: usize = 2;

/// `LANES[r][i]`: slot holding logical lane `i` at the start of round `r % 4`.
const LANES: [[usize; 25]; 5] = lane_tables();

/// `SWAPPED[r][slot]`: 1 if that slot keeps its even half in word 1 (and the
/// odd half in word 0) at the start of round `r % 4`.
const SWAPPED: [[usize; 25]; 5] = swap_tables();

const fn lane_tables() -> [[usize; 25]; 5] {
    let mut t = [[0usize; 25]; 5];
    let mut i = 0;
    while i < 25 {
        t[0][i] = i;
        i += 1;
    }
    let mut r = 0;
    while r < 4 {
        let mut y = 0;
        while y < 5 {
            let mut x = 0;
            while x < 5 {
                t[r + 1][x + 5 * y] = t[r][PI_SRC[y][(x + S * y) % 5]];
                x += 1;
            }
            y += 1;
        }
        r += 1;
    }
    t
}

const fn swap_tables() -> [[usize; 25]; 5] {
    let mut t = [[0usize; 25]; 5];
    let mut r = 0;
    while r < 4 {
        t[r + 1] = t[r];
        let mut j = 0;
        while j < 25 {
            // Lane j's half-rows write over the words they read in its slot.
            t[r + 1][LANES[r][j]] ^= (RHO[j] & 1) as usize;
            j += 1;
        }
        r += 1;
    }
    t
}

// `permute_unrolled` repeats rounds 0..3, which is only valid if both the lane
// positions and the half swaps are back to the identity after 4 rounds. Iota
// also assumes lane (0, 0) is always in slot 0 with its even half in word 0.
const _: () = {
    let mut i = 0;
    while i < 25 {
        assert!(LANES[4][i] == i);
        assert!(SWAPPED[4][i] == 0);
        i += 1;
    }
    let mut r = 0;
    while r < 4 {
        assert!(LANES[r][0] == 0 && SWAPPED[r][0] == 0);
        r += 1;
    }
};

/// Index into `state` of channel `c` (0 = even, 1 = odd) of logical lane `i`
/// at the start of round `r`.
const fn word_at(r: usize, i: usize, c: usize) -> usize {
    let slot = LANES[r][i];
    2 * slot + (SWAPPED[r][slot] ^ c)
}

/// [`word_at`] with the round as a const generic, so it folds to a constant.
#[inline(always)]
const fn word<const R: usize>(i: usize, c: usize) -> usize {
    word_at(R, i, c)
}

/// 32-bit rotation that Rho applies to input channel `in_c` of logical lane
/// `i` (same rule as [`rotl64`]).
const fn rho32(i: usize, in_c: usize) -> u32 {
    let r = RHO[i];
    if r & 1 == 0 || in_c == 0 {
        r >> 1
    } else {
        (r + 1) >> 1
    }
}

// Lazy rotation (as in the hand-written assembly by Huang/Adomnicai).
//
// Chi computes b0 ^ (!b1 & b2) with bk = rotl(vk, rk). ARM folds a rotation
// into the second operand of `eor`/`bic` for free, but `bic Rd, Rn, Rm, ror`
// only rotates Rm, so one of b1/b2 would need a separate `mov Rd, Rm, ror`
// (~48 per round). Instead the output is stored rotated right by r2:
//
//     rotr(out, r2) = rotl(v0, r0 - r2) ^ (!rotl(v1, r1 - r2) & v2)
//
// which needs no extra instruction. The "pending" rotation r2 is undone where
// the word is next read, again for free: `eor C, C, s, ror #p` in Theta and
// `eor v, d, s, ror #p` before Rho. Because it is undone at read time (not
// carried into the next round's rotations), what a round leaves pending only
// depends on that round, so the pattern repeats every 4 rounds like the lane
// layout does.
//
// Which rounds store lazily is set by [`LAZY_ROUND`]:
//  (a) rounds 0-2 lazy, round 3 normal: round 3 pays the ~48 `mov ror`, but
//      nothing is pending at the start of round 0, so no conversion is needed.
//  (b) all rounds lazy: `permute_unrolled` rotates the state into the lazy
//      form once before the 24 rounds and back once after (~100 rotations).
// With (a), PEND[0] is all zeros and `enter_lazy`/`leave_lazy` compile away.

/// Whether round `r` (0..=3) stores its Chi outputs lazily. Option (b).
const LAZY_ROUND: [bool; 4] = [true, true, true, true];

/// PEND[r][w]: pending left rotation of physical word `w` at the start of
/// round `r` (in the steady state; PEND[0] is what round 3 leaves behind).
/// The true value of the word is `state[w].rotate_left(PEND[r][w])`.
const PEND: [[u32; 50]; 4] = pend_tables();

const fn pend_tables() -> [[u32; 50]; 4] {
    let mut t = [[0u32; 50]; 4];
    let mut r = 0;
    while r < 4 {
        if !LAZY_ROUND[r] {
            // Stored normally: nothing pending at the start of round r + 1.
            r += 1;
            continue;
        }
        let mut y = 0;
        while y < 5 {
            let mut c = 0;
            while c < 2 {
                let mut x = 0;
                while x < 5 {
                    // Same output slot and b2 input as in `keccak_round`.
                    let j = PI_SRC[y][(x + S * y) % 5];
                    let jc = c ^ (RHO[j] & 1) as usize;
                    let i2 = PI_SRC[y][(x + 2) % 5];
                    let ic2 = c ^ (RHO[i2] & 1) as usize;
                    t[(r + 1) % 4][word_at(r, j, jc)] = rho32(i2, ic2);
                    x += 1;
                }
                c += 1;
            }
            y += 1;
        }
        r += 1;
    }
    t
}

/// Round constants pre-rotated for Iota on lazily stored words: Iota acts
/// after Chi, on lane (0, 0) in words 0/1 (see the assert above), which hold
/// the value rotated right by the pending rotation of the next round.
#[cfg_attr(not(feature = "keccak32-unrolled"), allow(dead_code))]
const RC_LAZY: [RcT; ROUNDS] = rc_lazy_table();

#[cfg_attr(not(feature = "keccak32-unrolled"), allow(dead_code))]
const fn rc_lazy_table() -> [RcT; ROUNDS] {
    let mut t = [RcT { even: 0, odd: 0 }; ROUNDS];
    let mut k = 0;
    while k < ROUNDS {
        let next = (k % 4 + 1) % 4;
        t[k] = RcT {
            even: RC[k].even.rotate_right(PEND[next][0]),
            odd: RC[k].odd.rotate_right(PEND[next][1]),
        };
        k += 1;
    }
    t
}

/// True value of channel `c` of logical lane `i` at the start of round `R`.
#[inline(always)]
fn rd<const R: usize>(state: &[u32; 50], i: usize, c: usize) -> u32 {
    let w = word::<R>(i, c);
    state[w].rotate_left(PEND[R][w])
}

/// Compute D[x] = C[x-1] XOR rotl(C[x+1], 1) for all x in 0..5 (Theta step)
/// this is put in seprate function, so that we can apply "unroll_for_loops" attribute
/// This allows the compiler to eliminate the 'if' statement in
/// theta_d_bi.
/// Returns (d_even, d_odd).
#[unroll_for_loops]
#[inline(always)]
fn compute_d_unrolled(
    dst_e: &mut [u32; 5],
    dst_o: &mut [u32; 5],
    src_e: &[u32; 5],
    src_o: &[u32; 5],
) {
    for x in 0..5 {
        // C[(x-1) % 5]
        let x_minus_1 = if x == 0 { 4 } else { x - 1 };
        // C[(x+1) % 5] rotated left by 1
        let x_plus_1 = if x == 4 { 0 } else { x + 1 };
        let (re, ro) = rotl64_bi(src_e[x_plus_1], src_o[x_plus_1], 1);
        // D[x] = C[x-1] XOR rotl(C[x+1], 1)
        (dst_e[x], dst_o[x]) = (src_e[x_minus_1] ^ re, src_o[x_minus_1] ^ ro);
    }
}

/// One Keccak round on the in-place layout as it stands at the start of
/// round `R` (0..=3, see [`LANES`] and [`SWAPPED`]). `R` is a const generic so
/// that, after unrolling, every `word::<R>(..)` is a constant state offset.
#[inline(always)]
#[unroll_for_loops]
#[cfg_attr(not(feature = "keccak32-unrolled"), allow(dead_code))]
fn keccak_round<const R: usize>(state: &mut [u32; 50], rc_e: u32, rc_o: u32) {
    // Theta: C[x] = XOR of column x, per channel.
    let mut ce = [0u32; 5];
    let mut co = [0u32; 5];
    for x in 0..5 {
        let mut e = 0u32;
        let mut o = 0u32;
        for y in 0..5 {
            e ^= rd::<R>(state, x + 5 * y, 0);
            o ^= rd::<R>(state, x + 5 * y, 1);
        }
        ce[x] = e;
        co[x] = o;
    }

    // D[x] = C[x-1] XOR rotl(C[x+1], 1)
    let mut de = [0u32; 5];
    let mut do_ = [0u32; 5];
    compute_d_unrolled(&mut de, &mut do_, &ce, &co);

    // Theta (apply D) + Rho + Pi + Chi, one half-row (channel `c` of output
    // row `y`) at a time.
    for y in 0..5 {
        for c in 0..2 {
            // Rho+Pi: output channel `c` of lane `i` comes from input channel
            // `c` if RHO[i] is even, from the other channel if it is odd.
            // v[x] is the Theta output, not yet rotated by Rho; rot[x] is
            // the Rho rotation still to apply to it.
            let mut v = [0u32; 5];
            let mut rot = [0u32; 5];
            for x in 0..5 {
                let i = PI_SRC[y][x];
                let in_c = c ^ (RHO[i] & 1) as usize;
                let d = if in_c == 0 { de[i % 5] } else { do_[i % 5] };
                v[x] = rd::<R>(state, i, in_c) ^ d;
                rot[x] = rho32(i, in_c);
            }

            // Chi: A[x] XOR (NOT A[x+1] AND A[x+2]). In a lazy round it is
            // stored rotated right by A[x+2]'s Rho rotation (see [`PEND`]),
            // otherwise unrotated. Output x is written over the word this
            // half-row read for input lane PI_SRC[y][(x + S*y) % 5].
            for x in 0..5 {
                let x1 = if x == 4 { 0 } else { x + 1 };
                let x2 = if x >= 3 { x - 3 } else { x + 2 };
                let j = PI_SRC[y][(x + S * y) % 5];
                let in_c = c ^ (RHO[j] & 1) as usize;
                let lazy = if LAZY_ROUND[R] { rot[x2] } else { 0 };
                let b0 = v[x].rotate_left(rot[x].wrapping_sub(lazy) & 31);
                let b1 = v[x1].rotate_left(rot[x1].wrapping_sub(lazy) & 31);
                let b2 = v[x2].rotate_left(rot[x2].wrapping_sub(lazy) & 31);
                state[word::<R>(j, in_c)] = b0 ^ (!b1 & b2);
            }
        }
    }

    // Iota: lane (0, 0) is always in slot 0, unswapped (checked above).
    // `rc_e`/`rc_o` come from RC_LAZY, already rotated to match.
    state[0] ^= rc_e;
    state[1] ^= rc_o;
}

/// Rotate every word right by `PEND[0]`: canonical state -> lazy form.
#[inline(always)]
#[unroll_for_loops]
#[cfg_attr(not(feature = "keccak32-unrolled"), allow(dead_code))]
fn enter_lazy(state: &mut [u32; 50]) {
    for w in 0..50 {
        state[w] = state[w].rotate_right(PEND[0][w]);
    }
}

/// Inverse of [`enter_lazy`].
#[inline(always)]
#[unroll_for_loops]
#[cfg_attr(not(feature = "keccak32-unrolled"), allow(dead_code))]
fn leave_lazy(state: &mut [u32; 50]) {
    for w in 0..50 {
        state[w] = state[w].rotate_left(PEND[0][w]);
    }
}

#[cfg(feature = "keccak32-unrolled")]
fn permute_unrolled(state: &mut [u32; 50]) {
    enter_lazy(state);
    for i in 0..(ROUNDS / 4) {
        // Four rounds per iteration: each round leaves lanes in different slots
        // (and some halves swapped), and only after 4 rounds is the layout back
        // to the canonical one. See [`S`] for the derivation.
        keccak_round::<0>(state, RC_LAZY[4 * i + 0].even, RC_LAZY[4 * i + 0].odd);
        keccak_round::<1>(state, RC_LAZY[4 * i + 1].even, RC_LAZY[4 * i + 1].odd);
        keccak_round::<2>(state, RC_LAZY[4 * i + 2].even, RC_LAZY[4 * i + 2].odd);
        keccak_round::<3>(state, RC_LAZY[4 * i + 3].even, RC_LAZY[4 * i + 3].odd);
    }
    leave_lazy(state);
}

/// Apply the Keccak-f\[1600\] permutation to the bit-interleaved `state`
/// (24 rounds of Theta, Rho, Pi, Chi, Iota).
#[cfg(not(feature = "keccak32-unrolled"))]
fn permute_small(state: &mut [u32; 50]) {
    for round in 0..ROUNDS {
        // Theta
        let mut ce = [0u32; 5];
        let mut co = [0u32; 5];
        for x in 0..5 {
            let mut e = 0u32;
            let mut o = 0u32;
            for y in 0..5 {
                let i = x + 5 * y;
                e ^= state[2 * i];
                o ^= state[2 * i + 1];
            }
            ce[x] = e;
            co[x] = o;
        }

        // D[x] = C[x - 1] xor rotl64(C[x + 1], 1); rotl64(_, 1) is odd, so
        // it swaps the even/odd halves (see rotl64_bi below).
        let mut de = [0u32; 5];
        let mut do_ = [0u32; 5];
        for x in 0..5 {
            let (re, ro) = rotl64_bi(ce[(x + 1) % 5], co[(x + 1) % 5], 1);
            de[x] = ce[(x + 4) % 5] ^ re;
            do_[x] = co[(x + 4) % 5] ^ ro;
        }
        for y in 0..5 {
            for x in 0..5 {
                let i = x + 5 * y;
                state[2 * i] ^= de[x];
                state[2 * i + 1] ^= do_[x];
            }
        }

        // Rho + Pi
        let mut be = [0u32; 25];
        let mut bo = [0u32; 25];
        for y in 0..5 {
            for x in 0..5 {
                let i = x + 5 * y;
                let (ne, no) =
                    rotl64_bi(state[2 * i], state[2 * i + 1], RHO[i]);
                let new_x = y;
                let new_y = (2 * x + 3 * y) % 5;
                let j = new_x + 5 * new_y;
                be[j] = ne;
                bo[j] = no;
            }
        }

        // Chi
        for y in 0..5 {
            for x in 0..5 {
                let i = x + 5 * y;
                let i1 = (x + 1) % 5 + 5 * y;
                let i2 = (x + 2) % 5 + 5 * y;
                state[2 * i] = be[i] ^ (!be[i1] & be[i2]);
                state[2 * i + 1] = bo[i] ^ (!bo[i1] & bo[i2]);
            }
        }

        // Iota
        state[0] ^= RC[round].even;
        state[1] ^= RC[round].odd;
    }
}

impl Permute for [u32; 50] {
    fn permute(&mut self) {
        cfg_if::cfg_if! {
            if #[cfg(all(target_arch = "arm", not(feature = "no_asm")))] {
                unsafe {
                    epcc_keccak_permute_asm(self.as_mut_ptr());
                }
            } else if #[cfg(feature = "keccak32-unrolled")] {
                permute_unrolled(self);
            } else {
                permute_small(self);
            }
        }
    }

    fn absorb_block(&mut self, input: &[u8]) {
        for (i, chunk) in input.chunks_exact(8).enumerate() {
            let lo_bytes: [u8; 4] = chunk[..4].try_into().unwrap();
            let hi_bytes: [u8; 4] = chunk[4..].try_into().unwrap();
            let lo = u32::from_le_bytes(lo_bytes);
            let hi = u32::from_le_bytes(hi_bytes);
            let (e, o) = conv_into_bi(lo, hi);
            self[2 * i + 0] ^= e;
            self[2 * i + 1] ^= o;
        }
    }

    fn squeeze_block(&mut self, output: &mut [u8]) {
        for (i, chunk) in output.chunks_exact_mut(8).enumerate() {
            let (lo, hi) = conv_from_bi(self[2 * i], self[2 * i + 1]);
            chunk[..4].copy_from_slice(&lo.to_le_bytes());
            chunk[4..].copy_from_slice(&hi.to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rotl64_bi_even() {
        // Even rotation should rotate each half independently
        let (e, o) = rotl64_bi(0x1234_5678, 0x9abc_def0, 4);
        assert_eq!(e, 0x1234_5678u32.rotate_left(2));
        assert_eq!(o, 0x9abc_def0u32.rotate_left(2));
    }

    #[test]
    fn test_rotl64_bi_odd() {
        // Odd rotation should swap halves
        let (e, o) = rotl64_bi(0x1234_5678, 0x9abc_def0, 1);
        // After odd rotation, halves swap
        assert_eq!(e, 0x9abc_def0u32.rotate_left(1));
        assert_eq!(o, 0x1234_5678u32.rotate_left(0));
    }
}
