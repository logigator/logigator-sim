//! Wide-gate input reductions. The change-driven worklist is sparse and does **not** vectorize —
//! the algorithmic wins (incremental `driver_count`, SoA bitsets, monomorphized dispatch) are what
//! move the needle. This module is one localized gate optimization: instead of a per-input branchy
//! iterator (`inputs.iter().all(..)` etc.), **gather** a gate's input bits into 64-bit words and
//! **reduce** each word with a single bit-op —
//!
//! - `AND` of N inputs: every gathered bit set ⟺ each word equals its all-ones mask,
//! - `OR`  of N inputs: any gathered bit set ⟺ some word is non-zero,
//! - `XOR` of N inputs: odd number of set bits ⟺ the summed `count_ones` is odd.
//!
//! The cost is the gather, not the reduce; the reduce is already one instruction per 64 inputs.
//! Vectorizing the gather via `vpgatherdd` only pays for gates with hundreds of inputs, which do
//! not occur in practice.
//!
//! The gather reads `link_state` without bounds checks, so every reduction is `unsafe`: each link
//! id in `inputs`, with the negate bit masked off, must be below `ls.bits()`. A gate's
//! [`TickCtx::inputs`](crate::components::TickCtx::inputs) slice always is (a board invariant).

use crate::bitset::BitSet;
use crate::board::{LINK_ID_MASK, LINK_NEG_BIT};

/// Gather up to 64 *effective* (negation-applied) input bits starting at `inputs[base]` into a word:
/// bit `i` is link `inputs[base + i]`'s value XOR the pin's negate flag, which rides the top bit of
/// the same packed input-CSR word. Returns the word and how many bits it holds (`< 64` only for the
/// final partial chunk); bits above the count are zero, which lets `OR`/`XOR` ignore the count and
/// `AND` mask by it. A no-negation board has clear top bits, so this is the plain value gather and
/// the `^0` identity holds.
///
/// # Safety
///
/// As for every reduction (see the module docs).
#[inline]
unsafe fn gather_eff(inputs: &[u32], ls: &BitSet, base: usize) -> (u64, u32) {
    let n = (inputs.len() - base).min(64);
    let mut w = 0u64;
    for i in 0..n {
        let raw = inputs[base + i];
        // The negate flag rides the same word as the link id, so it is folded in per pin — no
        // separate negate-bitset load alongside the (already scattered) value gather.
        // SAFETY: the masked id is below `ls.bits()` (the caller's contract).
        let bit = unsafe { ls.get_unchecked(raw & LINK_ID_MASK) } ^ (raw & LINK_NEG_BIT != 0);
        w |= (bit as u64) << i;
    }
    (w, n as u32)
}

/// `AND` of every input link's effective (negation-applied) value (vacuously `true` for no inputs).
/// Short-circuits on the first chunk that isn't all-ones.
///
/// # Safety
///
/// Every masked link id in `inputs` is below `ls.bits()`.
#[inline]
pub(crate) unsafe fn and_inputs(inputs: &[u32], ls: &BitSet) -> bool {
    let mut base = 0;
    while base < inputs.len() {
        // SAFETY: the caller's contract.
        let (w, n) = unsafe { gather_eff(inputs, ls, base) };
        // `n == 64` ⇒ full word (avoid the `1 << 64` overflow); else low mask.
        let mask = if n == 64 { u64::MAX } else { (1u64 << n) - 1 };
        if w != mask {
            return false;
        }
        base += 64;
    }
    true
}

/// `OR` of every input link's effective value (vacuously `false`). Short-circuits on the first set
/// bit.
///
/// # Safety
///
/// Every masked link id in `inputs` is below `ls.bits()`.
#[inline]
pub(crate) unsafe fn or_inputs(inputs: &[u32], ls: &BitSet) -> bool {
    let mut base = 0;
    while base < inputs.len() {
        // SAFETY: the caller's contract.
        if unsafe { gather_eff(inputs, ls, base) }.0 != 0 {
            return true;
        }
        base += 64;
    }
    false
}

/// `XOR` of every input link's effective value: `true` iff an odd number of effective inputs are
/// powered. Sums each chunk's popcount; only the low bit matters.
///
/// # Safety
///
/// Every masked link id in `inputs` is below `ls.bits()`.
#[inline]
pub(crate) unsafe fn xor_inputs(inputs: &[u32], ls: &BitSet) -> bool {
    let mut ones = 0u64;
    let mut base = 0;
    while base < inputs.len() {
        // SAFETY: the caller's contract.
        ones += unsafe { gather_eff(inputs, ls, base) }.0.count_ones() as u64;
        base += 64;
    }
    ones & 1 == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    // Checked wrappers: assert the safety contract, then reduce.
    fn in_range(inputs: &[u32], ls: &BitSet) {
        assert!(inputs.iter().all(|&raw| raw & LINK_ID_MASK < ls.bits()));
    }
    fn and_inputs(inputs: &[u32], ls: &BitSet) -> bool {
        in_range(inputs, ls);
        unsafe { super::and_inputs(inputs, ls) }
    }
    fn or_inputs(inputs: &[u32], ls: &BitSet) -> bool {
        in_range(inputs, ls);
        unsafe { super::or_inputs(inputs, ls) }
    }
    fn xor_inputs(inputs: &[u32], ls: &BitSet) -> bool {
        in_range(inputs, ls);
        unsafe { super::xor_inputs(inputs, ls) }
    }

    fn oracle_and(inputs: &[u32], ls: &BitSet) -> bool {
        inputs.iter().all(|&l| ls.get(l))
    }
    fn oracle_or(inputs: &[u32], ls: &BitSet) -> bool {
        inputs.iter().any(|&l| ls.get(l))
    }
    fn oracle_xor(inputs: &[u32], ls: &BitSet) -> bool {
        inputs.iter().filter(|&&l| ls.get(l)).count() & 1 == 1
    }

    fn seeded_bitset(bits: u32, seed: u64) -> BitSet {
        let bs = BitSet::new(bits);
        let mut x = seed;
        for i in 0..bits {
            x = crate::scratch::splitmix64(x);
            if x & 1 == 1 {
                bs.set(i, true);
            }
        }
        bs
    }

    #[test]
    fn reductions_match_oracle_across_fanin_and_chunk_boundaries() {
        // Cover the AND-mask trap and every chunk edge: 0, 1, just-under/at/over 64, 128±1, wide.
        let fanins = [
            0usize, 1, 2, 3, 7, 31, 63, 64, 65, 100, 127, 128, 129, 256, 257, 1000,
        ];
        for &n in &fanins {
            let bits = (n as u32).max(1);
            for seed in [1u64, 0xDEAD_BEEF, 0x5555_5555_AAAA_AAAA, u64::MAX] {
                let ls = seeded_bitset(bits, seed);
                let inputs: Vec<u32> = (0..n as u32).collect(); // clear top bits = no negation
                assert_eq!(
                    and_inputs(&inputs, &ls),
                    oracle_and(&inputs, &ls),
                    "AND n={n} seed={seed}"
                );
                assert_eq!(
                    or_inputs(&inputs, &ls),
                    oracle_or(&inputs, &ls),
                    "OR n={n} seed={seed}"
                );
                assert_eq!(
                    xor_inputs(&inputs, &ls),
                    oracle_xor(&inputs, &ls),
                    "XOR n={n} seed={seed}"
                );
            }
        }
    }

    #[test]
    fn all_set_and_all_clear_edges() {
        // All-ones: AND true, OR true, XOR = parity of N. All-zero: AND false (N>0), OR false, XOR false.
        for &n in &[1usize, 63, 64, 65, 128] {
            let inputs: Vec<u32> = (0..n as u32).collect();

            let all = BitSet::new(n as u32);
            for i in 0..n as u32 {
                all.set(i, true);
            }
            assert!(and_inputs(&inputs, &all), "all-set AND n={n}");
            assert!(or_inputs(&inputs, &all), "all-set OR n={n}");
            assert_eq!(xor_inputs(&inputs, &all), n % 2 == 1, "all-set XOR n={n}");

            let none = BitSet::new(n as u32);
            assert!(!and_inputs(&inputs, &none), "all-clear AND n={n}");
            assert!(!or_inputs(&inputs, &none), "all-clear OR n={n}");
            assert!(!xor_inputs(&inputs, &none), "all-clear XOR n={n}");
        }
    }

    /// One input decides the gate from any position. Random inputs settle a wide AND or OR within its
    /// first chunk, so only this reaches the later ones.
    #[test]
    fn one_input_decides_from_any_position() {
        for &n in &[1u32, 2, 63, 64, 65, 128, 129, 200] {
            let inputs: Vec<u32> = (0..n).collect();
            for odd in 0..n {
                let (one_low, one_high) = (BitSet::new(n), BitSet::new(n));
                for i in 0..n {
                    one_low.set(i, i != odd);
                    one_high.set(i, i == odd);
                }
                assert!(!and_inputs(&inputs, &one_low), "AND n={n}, input {odd} low");
                assert!(or_inputs(&inputs, &one_high), "OR n={n}, input {odd} high");
                assert!(
                    xor_inputs(&inputs, &one_high),
                    "XOR n={n}, input {odd} high"
                );
            }
        }
    }

    #[test]
    fn empty_inputs_are_vacuous() {
        let ls = BitSet::new(1);
        assert!(and_inputs(&[], &ls), "AND of nothing is vacuously true");
        assert!(!or_inputs(&[], &ls), "OR of nothing is false");
        assert!(!xor_inputs(&[], &ls), "XOR of nothing is false");
    }

    #[test]
    fn repeated_and_scattered_links() {
        // Inputs may repeat a link and need not be contiguous/sorted — the gather indexes each.
        let ls = BitSet::new(10);
        ls.set(3, true);
        ls.set(7, true);
        let inputs = [3u32, 3, 7, 3]; // all powered → AND true, XOR parity of 4 = even = false
        assert!(and_inputs(&inputs, &ls));
        assert!(or_inputs(&inputs, &ls));
        assert!(!xor_inputs(&inputs, &ls));
        let mixed = [3u32, 0, 7]; // link 0 low → AND false, OR true, XOR parity of 2 = false
        assert!(!and_inputs(&mixed, &ls));
        assert!(or_inputs(&mixed, &ls));
        assert!(!xor_inputs(&mixed, &ls));
    }

    /// Negation rides the top bit of each packed input word; the gather folds it in per pin. Stress
    /// mixed negate patterns across the chunk boundaries against a per-pin scalar oracle
    /// (`value XOR negate`), including fan-ins straddling 64/128.
    #[test]
    fn negation_via_packed_top_bit() {
        for &n in &[1usize, 2, 4, 8, 10, 33, 63, 64, 65, 100, 129] {
            let bits = (n as u32).max(1);
            for seed in [1u64, 0xA5A5_1234_5678_9ABC, u64::MAX, 0x0F0F_F0F0_1357_2468] {
                let ls = seeded_bitset(bits, seed);
                // An independent per-pin negate pattern.
                let mut neg = vec![false; n];
                let mut x = seed ^ 0x9999_9999_9999_9999;
                for b in neg.iter_mut() {
                    x = crate::scratch::splitmix64(x);
                    *b = x & 1 == 1;
                }
                // Pin i reads link i, with the top bit set iff that pin is negated.
                let inputs: Vec<u32> = (0..n as u32)
                    .map(|i| if neg[i as usize] { i | LINK_NEG_BIT } else { i })
                    .collect();
                let eff = |i: usize| ls.get(i as u32) ^ neg[i];
                let oand = (0..n).all(eff);
                let oor = (0..n).any(eff);
                let oxor = (0..n).filter(|&i| eff(i)).count() & 1 == 1;
                assert_eq!(and_inputs(&inputs, &ls), oand, "AND n={n} seed={seed}");
                assert_eq!(or_inputs(&inputs, &ls), oor, "OR n={n} seed={seed}");
                assert_eq!(xor_inputs(&inputs, &ls), oxor, "XOR n={n} seed={seed}");
            }
        }
    }
}
