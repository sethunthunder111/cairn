//! CRC-32C, with the processor's own instruction where there is one.

const fn tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 == 1 {
                0x82F6_3B78 ^ (c >> 1)
            } else {
                c >> 1
            };
            bit += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut n = 1;
    while n < 8 {
        let mut i = 0;
        while i < 256 {
            let c = t[n - 1][i];
            t[n][i] = (c >> 8) ^ t[0][(c & 0xFF) as usize];
            i += 1;
        }
        n += 1;
    }
    t
}

static T: [[u32; 256]; 8] = tables();

pub fn crc32(data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("sse4.2") {
        // SAFETY: the processor was just checked for the instruction.
        return unsafe { x86(data) };
    }
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("crc") {
        // SAFETY: the processor was just checked for the instruction.
        return unsafe { arm(data) };
    }
    software(data)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
fn x86(data: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};
    let (chunks, rest) = data.as_chunks::<8>();
    let c = chunks.iter().fold(u32::MAX as u64, |c, b| {
        _mm_crc32_u64(c, u64::from_le_bytes(*b))
    });
    !rest.iter().fold(c as u32, |c, &b| _mm_crc32_u8(c, b))
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
fn arm(data: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32cb, __crc32cd};
    let (chunks, rest) = data.as_chunks::<8>();
    let c = chunks
        .iter()
        .fold(u32::MAX, |c, b| __crc32cd(c, u64::from_le_bytes(*b)));
    !rest.iter().fold(c, |c, &b| __crc32cb(c, b))
}

fn software(data: &[u8]) -> u32 {
    let mut c = !0u32;
    let (chunks, rest) = data.as_chunks::<8>();
    for b in chunks {
        let lo = c ^ u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        c = T[7][(lo & 0xFF) as usize]
            ^ T[6][((lo >> 8) & 0xFF) as usize]
            ^ T[5][((lo >> 16) & 0xFF) as usize]
            ^ T[4][(lo >> 24) as usize]
            ^ T[3][b[4] as usize]
            ^ T[2][b[5] as usize]
            ^ T[1][b[6] as usize]
            ^ T[0][b[7] as usize];
    }
    for &b in rest {
        c = (c >> 8) ^ T[0][((c ^ b as u32) & 0xFF) as usize];
    }
    !c
}

#[cfg(test)]
mod tests {
    use super::{crc32, software};

    #[test]
    fn known_values() {
        for crc in [crc32, software] {
            assert_eq!(crc(b""), 0);
            assert_eq!(crc(b"123456789"), 0xE306_9283);
            assert_eq!(crc(&[0; 32]), 0x8A91_36AA);
        }
    }

    /// Files have to open on a machine without the instruction.
    #[test]
    fn hardware_and_software_agree() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i * 31 % 251) as u8).collect();
        for from in 0..9 {
            for to in from..data.len() {
                assert_eq!(crc32(&data[from..to]), software(&data[from..to]));
            }
        }
    }
}
