//! Keccak constants shared by both `Permute` backends
//! ([`crate::keccak_32`], [`crate::keccak_64`]).

// Number of rounds in the Keccak-f[1600] permutation.
pub(crate) const ROUNDS: usize = 24;

// Round constants for the Keccak-f[1600] permutation. It implements algorithm
// 3.2.2. as in the FIPS PUB 202 specification. The resulting table is:
//    0,  1, 62, 28, 27,
//   36, 44,  6, 55, 20,
//    3, 10, 43, 25, 39,
//   41, 45, 15, 21,  8,
//   18,  2, 61, 56, 14,

pub(crate) const RHO: [u32; 25] = rho();

const fn rho() -> [u32; 25] {
    // In keccak-f1600 lanes are 64-bit long
    const W: u32 = 64;
    // Result array holding the rotation offsets for each lane.
    let mut r = [0u32; 25];

    // Initial coordinates for the rotation offsets computation.
    let mut co = (1u32, 0u32);

    r[0] = 0;

    let mut t: u32 = 0;
    while t < 24 {
        // Compute the rotation offset for the current lane.
        let idx = (co.0 + 5 * co.1) as usize;
        r[idx] = (((t + 1) * (t + 2) / 2) % W);

        // Update the coordinates for the next lane.
        co = (co.1, (2 * co.0 + 3 * co.1) % 5);

        t += 1;
    }
    r
}

// SHA3 domain separation constant for padding.
pub(crate) const SHA3_DOMAIN: u8 = 0x06;
// SHAKE domain separation constant for padding.
const SHAKE_DOMAIN: u8 = 0x1F;

// Largest rate among SHA3-224/256/384/512, used to size the internal
// block buffer.
pub(crate) const MAX_RATE: usize = 144;
