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
fn rotl64_bi(e: u32, o: u32, r: u32) -> (u32, u32) {
    if r % 2 == 0 {
        // todo & 1
        (e.rotate_left(r >> 1), o.rotate_left(r >> 1))
    } else {
        (o.rotate_left((r + 1) >> 1), e.rotate_left(r >> 1))
    }
}

// Rotate a bit-interleaved 64-bit lane left by `r` bits.
// Even/odd halves and rotations of odd amounts cause swaps.
#[inline(always)]
fn rotl64(w: u32, r: u32, eo: usize) -> u32 {
    if r & 1 == 0 {
        // Rotate is even -> odd stays odd, even stays even
        w.rotate_left(r >> 1)
    } else {
        // Rotate is odd
        if eo == 0 {
            // eo == 0 means even half, which becomes odd after odd rotation
            w.rotate_left(r >> 1)
        } else {
            // eo == 1 means odd half, which becomes even after odd rotation
            w.rotate_left((r + 1) >> 1)
        }
    }
}

// The 'S' constant used to calculate T(x,y) = (x + (S+3)*y, x + S*y) % 5 (see
// long comment in the permute_unrolled function).
// With S = 2, the matrix M = [[1, 5], [1, 2]] (mod 5) = [[1, 0], [1, 2]] (mod 5).
// Then M^4 = [[1, 0], [15, 16]] (mod 5) = I (mod 5), so after 4 rounds every
// lane is back in its own slot. LANES[1..4] are M, M^2, M^3.
// Note that we can't use S=1, as with odd Rho offsets the output's even
// half is computed from the input's odd half and stored in the input's
// word. So the slot's halves swap. With S = 2 these swaps also cancel after 4
// rounds. Which is why we choose S = 2.
const S: usize = 2;

// The table corresponds to Algorithm 3 of FIPS-202. The implementation doesn't perform
// the Pi step at runtime (rotation of lanes), but it uses this precomputed table instead
// in order to implement in-place processing.
// To do that we need to be able to answer the question: "Which lane of A does the output
// lane A'[x,y] come from?". That is we need to know the source lane in A for each output
// lane in A'.
//
// To compute it we use the inverse of the PI mapping. Looking at algorithm 3 from FIPS-202
// we know that A'[x,y,z] = A[(x+3y)%5, x, z]. We can then define X = (x+3y) % 5 and Y = x,
// the table (array) can be computed using X and Y as the coordinates of the source lane
// in A: PI_SRC[y][x] = X + 5*Y = (x+3y)%5 + 5*x.
//
// We precompute this table at compile time to avoid calculating % 5 at runtime. The
// resulting table is shown below:
//
//    [0, 6, 12, 18, 24], // y=0
//    [3, 9, 10, 16, 22], // y=1
//    [1, 7, 13, 19, 20], // y=2
//    [4, 5, 11, 17, 23], // y=3
//    [2, 8, 14, 15, 21], // y=4
//
// So, when algorithm needs A'[x,y] then it looks at PI_SRC[y][x], which gives the location
// of the lane in A table that it needs.
const PI_SRC: [[usize; 5]; 5] = pi_tables();

// Stores physical location of lanes at the beginning of each round. This implementation
// doesn't perform the Pi step at runtime, but instead relies on this precomputed table
// according to mapping defined by T(x, y). This transformation has order 4 (i.e.,
// T^4(x,y) = (x,y) for all x,y - applying it 4 times gives the identity mapping). Hence,
// we need 4 arrays that store those locations in 4 different cases.
const LANES: [[usize; 25]; 4] = lane_tables();

// For each physical slot, the table stores a flag indicating whether its even and
// odd halves are currently swapped relative to their nominal channel. Note that in
// this bit-interleaved implementation each line is split into two channels - one
// stores even and the other stores odd halves (0,2,4,... for even and 1,3,5,...
// for odd).
// Every round, processing a lane whose RHO rotation amount is odd swaps that lane's
// even and odd. The flag accumulates (XORs) this parity across rounds 0..r-1, for
// whichever lane occupies that slot at the time.
const SWAPPED: [[usize; 25]; 4] = swap_tables();

// Follows section 3.2.3 of FIPS-202 for the calculation of the PI_SRC table.
const fn pi_tables() -> [[usize; 5]; 5] {
    let mut t = [[0usize; 5]; 5];
    let mut y = 0;
    while y < 5 {
        let mut x = 0;
        while x < 5 {
            t[y][x] = ((x + 3 * y) % 5) + (5 * x);
            x += 1;
        }
        y += 1;
    }
    t
}

// Computes the new coordinates of a lane after applying the rotation mapping T(x, y).
// T(x,y) says that output lane (x,y) reads from location T(x, y).
const fn T(x: usize, y: usize) -> (usize, usize) {
    ((x + (S + 3) * y) % 5, (x + S * y) % 5)
}

// Convert 2D coordinates (x, y) to a flat index in the 5x5 array.
const fn xy2idx(x: usize, y: usize) -> usize {
    x + 5 * y
}

// Instead of calculating the lane positions at runtime for the Pi step, we store them in
// LANES[] array. The table is built using the rotation mapping T(x, y).
const fn lane_tables() -> [[usize; 25]; 4] {
    let mut t = [[0usize; 25]; 4];
    let mut i = 0;

    // generation-0: It is just the identity mapping
    while i < 25 {
        t[0][i] = i;
        i += 1;
    }

    // generation-1 to -3: Compute lane location table using T(x, y). Same table
    // is used for all generations 1-3.
    let mut loc = [0usize; 25];
    let mut y = 0;
    while y < 5 {
        let mut x = 0;
        while x < 5 {
            let (sx, sy) = T(x, y);
            loc[xy2idx(x, y)] = xy2idx(sx, sy);
            x += 1;
        }
        y += 1;
    }

    let mut r = 0;
    while r < 3 {
        let mut y = 0;
        while y < 5 {
            let mut x = 0;
            while x < 5 {
                // Applies T(x, y) to get the index of physical location of the
                // lane (x,y) in a generation-X. Note that for generation-1 the
                // T(x,y) is applied once, for generation-2 it is applied twice
                // (T(T(x,y))), and so on until we get identity.
                let idx = xy2idx(x, y);
                let t_rot = loc[idx];
                t[r + 1][idx] = t[r][t_rot];
                x += 1;
            }
            y += 1;
        }
        r += 1;
    }
    t
}

// Creates swap tables for the lane positions after applying the RHO step.
const fn swap_tables() -> [[usize; 25]; 4] {
    let mut t = [[0usize; 25]; 4];
    let mut r = 0;
    while r < 3 {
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

// Index into `state` of channel `c` (0 = even, 1 = odd) of logical lane `i`
// at the start of round `R` (for R=0,1,2 or 3).
#[inline(always)]
const fn word<const R: usize>(i: usize, c: usize) -> usize {
    let slot = LANES[R][i];
    2 * slot + (SWAPPED[R][slot] ^ c)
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

/// A round is computed one half-row at a time: the 5 words of one channel
/// (even or odd) of one output row. Each half-row is written back into the
/// same 5 words it read, so no second buffer is needed and only 5 rotated
/// values are live at once - few enough to stay in Cortex-M registers.
/// Gathering both channels of a row first (10 live values plus the 10 D
/// values) does not fit and spills.
///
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
            let idx = xy2idx(x, y);
            e ^= state[word::<R>(idx, 0)];
            o ^= state[word::<R>(idx, 1)];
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
            // In a first loop we read values from the input lanes PI_SRC[y][0..4]
            // do computation on them, mix, and write back to the state array at
            // possitions PI_SRC[y][0..5]. This is the "in-place" processing of the
            // Keccak permutation for the Chi step.

            // Rho+Pi: output channel `c` of lane `i` comes from input channel
            // `c` if RHO[i] is even, from the other channel if it is odd.
            let mut b = [0u32; 5];
            for x in 0..5 {
                let i = PI_SRC[y][x];
                let in_c = c ^ (RHO[i] & 1) as usize;
                let d = if in_c == 0 { de[i % 5] } else { do_[i % 5] };
                b[x] = rotl64(state[word::<R>(i, in_c)] ^ d, RHO[i], in_c);
            }

            // Chi: A[x] XOR (NOT A[x+1] AND A[x+2]). Output x is written over
            // the word this half-row read for input lane PI_SRC[y][(x + S*y) % 5].
            for x in 0..5 {
                let x_plus_1 = if x == 4 { 0 } else { x + 1 };
                let x_plus_2 = if x >= 3 { x - 3 } else { x + 2 };
                let j = PI_SRC[y][(x + S * y) % 5];
                let in_c = c ^ (RHO[j] & 1) as usize;
                // A[x,y,z] XOR (NOT A[(x+1) % 5,y,z] AND A[(x+2) % 5,y,z])
                state[word::<R>(j, in_c)] = b[x] ^ (!b[x_plus_1] & b[x_plus_2]);
            }
        }
    }

    // Iota: lane (0, 0) is always in slot 0, unswapped (checked above).
    state[0] ^= rc_e;
    state[1] ^= rc_o;
}

#[cfg(feature = "keccak32-unrolled")]
fn permute_unrolled(state: &mut [u32; 50]) {
    for i in 0..(ROUNDS / 4) {
        // This code uses efficient in-place processing. This allows us to perform
        // the Keccak permutation efficiently without extra memory for storing the
        // result in each round.
        //
        // In-place processing requires careful handling of lane positions and
        // rotations. Namely, we notice that after each round, the logical lanes are
        // permuted according to a fixed transformation, and after four rounds, they
        // return to their original positions.
        //
        // Next we prove that indeed we get identity after four rounds. In the Chi
        // step, the implementation reads a row of 5 lanes with location PI_SRC[y][0..5]
        // does computation and writes the results back to those 5 slots. The
        // implementation must use only those 5 slots and it has (5!)=120 possibilities
        // to choose for the order of writing back the results. We want to choose
        // an order, so that implementation avoids bookkeeping complexity and it repeats
        // every round or few of them.
        // We restrict the choice (from 120 possibilities) to the simplest nontrivial
        // family, that is "shift by a constant amount 'k'" (x+k)%5 and then let this
        // linear transformation depend on the row as k=S*y (one global parameter S,
        // scaling with row 'y'). NOTE: this choice is not derived from keccak spec,
        // but it is purely this implementation choice.
        //
        // Now we need to look at Pi step - it says that output lane (a,y) reads from
        // input lane ((a + 3*y) % 5, a). Plugging a = (x+S*y) % 5 into Pi, we read
        // from T(x,y) = (x + (S+3)*y, x + S*y) % 5, compute result and write to (x, y).
        //
        // Now, we prove that after four rounds, this transformation returns to the
        // identity. Lets represent this transformation as a matrix multiplication
        // modulo 5:
        //   T(x, y) =  M * (x, y),  where M = [[1, s+3], [1, s]]
        // After four rounds, M is multiplied 4 times. It is easy to note that
        // M^4 = I (mod 5). That is, after 4 rounds the lanes return to their original
        // positions. We call those four distinct transformations T, T^2, T^3, and T^4,
        // a generation-X (where generation-0 is an identity).
        //
        // This implementation uses S=2. Other values of S, namely S={1,4,8} at periods
        // (4,8,24) also give an identity. BUT S=1 doesn't work with bit-interleaving
        // and S=4 and 8 would generate larger binary as more code gets unrolled.
        keccak_round::<0>(state, RC[4 * i + 0].even, RC[4 * i + 0].odd);
        keccak_round::<1>(state, RC[4 * i + 1].even, RC[4 * i + 1].odd);
        keccak_round::<2>(state, RC[4 * i + 2].even, RC[4 * i + 2].odd);
        keccak_round::<3>(state, RC[4 * i + 3].even, RC[4 * i + 3].odd);
    }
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
