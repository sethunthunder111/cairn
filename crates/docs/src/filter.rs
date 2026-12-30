//! Fills the filter that `filter.ts` keeps: which names may exist, in a few bits each.

const BITS: usize = 16;
/// Room for this many names at least.
const LEAST: usize = 1 << 15;

/// 0 for text that isn't plain ASCII, because JavaScript would see other numbers.
pub fn hash(parts: &[&[u8]]) -> u32 {
    let mut h = 0x811c_9dc5u32;
    for &c in parts.iter().copied().flatten() {
        if c > 127 {
            return 0;
        }
        h = (h ^ c as u32).wrapping_mul(0x0100_0193);
    }
    h.max(1)
}

fn bits(h: u32) -> u32 {
    let m = (h ^ h >> 15).wrapping_mul(0x85eb_ca6b);
    1 << (m >> 27) | 1 << (m >> 22 & 31) | 1 << (m >> 17 & 31) | 1 << (m >> 12 & 31)
}

/// The words, with room for as many names again, and how many more fit.
pub fn fill(hashes: &[u32]) -> (Vec<u32>, usize) {
    let names = (hashes.len() * 2).max(LEAST).next_power_of_two();
    let mut words = vec![0; names * BITS / 32];
    for &h in hashes.iter().filter(|h| **h != 0) {
        let at = h as usize & (words.len() - 1);
        words[at] |= bits(h);
    }
    (words, names - hashes.len())
}

#[cfg(test)]
mod tests {
    #[test]
    fn hashes_like_the_other_side() {
        let h = super::hash(&[b"players/", b"a"]);
        assert_eq!((h, super::bits(h)), (0x374f58c9, 0x609000));
        assert_eq!(super::hash(&["තේ".as_bytes()]), 0);
    }
}
