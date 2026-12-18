//! CRC32C (Castagnoli) exactly as ext4 uses it: the kernel's `crc32c(seed, buf, len)`
//! with **no** pre/post inversion. ext4 seeds with `!0` itself where needed.

const POLY: u32 = 0x82F6_3B78; // reflected Castagnoli

const fn make_tables() -> [[u32; 256]; 8] {
    let mut t = [[0u32; 256]; 8];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut s = 1;
    while s < 8 {
        let mut i = 0;
        while i < 256 {
            let prev = t[s - 1][i];
            t[s][i] = (prev >> 8) ^ t[0][(prev & 0xff) as usize];
            i += 1;
        }
        s += 1;
    }
    t
}

static TABLES: [[u32; 256]; 8] = make_tables();

/// Raw CRC32C update (slice-by-8). `crc32c(!0, b"123456789") ^ !0 == 0xE3069283`.
pub fn crc32c(mut crc: u32, mut data: &[u8]) -> u32 {
    let t = &TABLES;
    while data.len() >= 8 {
        let lo = crc ^ u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let hi = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        crc = t[7][(lo & 0xff) as usize]
            ^ t[6][((lo >> 8) & 0xff) as usize]
            ^ t[5][((lo >> 16) & 0xff) as usize]
            ^ t[4][(lo >> 24) as usize]
            ^ t[3][(hi & 0xff) as usize]
            ^ t[2][((hi >> 8) & 0xff) as usize]
            ^ t[1][((hi >> 16) & 0xff) as usize]
            ^ t[0][(hi >> 24) as usize];
        data = &data[8..];
    }
    for &b in data {
        crc = t[0][((crc ^ b as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn check_value() {
        assert_eq!(crc32c(!0, b"123456789") ^ !0, 0xE306_9283);
    }
    #[test]
    fn split_equals_whole() {
        let d: Vec<u8> = (0..1000u32).map(|i| (i * 7 + 3) as u8).collect();
        let whole = crc32c(!0, &d);
        let split = crc32c(crc32c(!0, &d[..333]), &d[333..]);
        assert_eq!(whole, split);
    }
}
