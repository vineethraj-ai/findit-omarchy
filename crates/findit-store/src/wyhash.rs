//! WyHash matching `std.hash.Wyhash.hash(seed, input)` in Zig 0.14.1 (`lib/std/hash/wyhash.zig`).

const P0: u64 = 0xa076_1d64_78bd_642f;
const P1: u64 = 0xe703_7ed1_a0b4_28db;
const P2: u64 = 0x8ebc_6af0_9c88_c6e3;
const P3: u64 = 0x5899_65cc_7537_4cc3;

#[inline]
fn mum(a: &mut u64, b: &mut u64) {
    let x = u128::from(*a).wrapping_mul(u128::from(*b));
    *a = x as u64;
    *b = (x >> 64) as u64;
}

#[inline]
fn mix(mut a: u64, mut b: u64) -> u64 {
    mum(&mut a, &mut b);
    a ^ b
}

#[inline]
fn read64(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

#[inline]
fn read32(b: &[u8]) -> u64 {
    u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

#[inline]
fn read24(b: &[u8]) -> u64 {
    (u64::from(b[0]) << 16) | (u64::from(b[b.len() >> 1]) << 8) | u64::from(b[b.len() - 1])
}

/// Computes `std.hash.Wyhash.hash(seed, input)` identically to Zig 0.14.1.
pub fn wyhash(seed0: u64, input: &[u8]) -> u64 {
    let mut s0 = seed0 ^ mix(seed0 ^ P0, P1);
    let mut a: u64;
    let mut b: u64;
    let len = input.len();
    if len <= 16 {
        if len >= 4 {
            let end = len - 4;
            let quarter = (len >> 3) << 2;
            a = (read32(input) << 32) | read32(&input[quarter..]);
            b = (read32(&input[end..]) << 32) | read32(&input[end - quarter..]);
        } else if len > 0 {
            a = read24(input);
            b = 0;
        } else {
            a = 0;
            b = 0;
        }
    } else {
        let mut i = 0usize;
        if len >= 48 {
            let mut s1 = s0;
            let mut s2 = s0;
            while i + 48 < len {
                s0 = mix(read64(&input[i..]) ^ P1, read64(&input[i + 8..]) ^ s0);
                s1 = mix(read64(&input[i + 16..]) ^ P2, read64(&input[i + 24..]) ^ s1);
                s2 = mix(read64(&input[i + 32..]) ^ P3, read64(&input[i + 40..]) ^ s2);
                i += 48;
            }
            s0 ^= s1 ^ s2;
        }
        let rem = &input[i..];
        let mut j = 0usize;
        while j + 16 < rem.len() {
            s0 = mix(read64(&rem[j..]) ^ P1, read64(&rem[j + 8..]) ^ s0);
            j += 16;
        }
        a = read64(&input[len - 16..]);
        b = read64(&input[len - 8..]);
    }
    a ^= P1;
    b ^= s0;
    mum(&mut a, &mut b);
    mix(a ^ P0 ^ (len as u64), b ^ P1)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Persisted-format constraint (plan §2.3, CP2 review S2): `frecency.db` stores
    /// `path_hash = Wyhash(0, path)` computed by Zig 0.14.1 `std.hash.Wyhash`. These are
    /// the upstream test vectors from `lib/std/hash/wyhash.zig`; if this test ever needs
    /// changing, every existing `frecency.db` becomes unreadable. Never swap the hash.
    #[test]
    fn zig_0_14_1_std_wyhash_test_vectors_are_a_persisted_format_constant() {
        let vectors: &[(u64, u64, &[u8])] = &[
            (0, 0x0409_638e_e2bd_e459, b""),
            (1, 0xa841_2d09_1b5f_e0a9, b"a"),
            (2, 0x32dd_92e4_b291_5153, b"abc"),
            (3, 0x8619_1240_89a3_a16b, b"message digest"),
            (4, 0x7a43_afb6_1d7f_5f40, b"abcdefghijklmnopqrstuvwxyz"),
            (
                5,
                0xff42_329b_90e5_0d58,
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
            ),
            (
                6,
                0xc39c_ab13_b115_aad3,
                b"12345678901234567890123456789012345678901234567890123456789012345678901234567890",
            ),
        ];
        for &(seed, expected, input) in vectors {
            assert_eq!(expected, wyhash(seed, input));
        }
    }

    /// `frecency.db` stores `path_hash = Wyhash(0x6672_6563 /* "frec" */, path)`
    /// (`frecency.zig:pathHash`). Pin a value printed by Zig 0.14.1
    /// (`engine/zig.sh run` of `std.hash.Wyhash.hash(0x6672_6563, "/tmp/findit/notes.txt")`).
    #[test]
    fn frecency_path_hash_matches_zig_engine_output() {
        assert_eq!(
            8_201_606_759_497_990_362u64,
            crate::frecency::path_hash(b"/tmp/findit/notes.txt")
        );
    }
}
