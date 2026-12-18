//! Decompressors for the block compression types ZFS metadata uses.

use crate::{fmt_err, Error, Result};

pub const OFF: u8 = 2;
pub const LZJB: u8 = 3;
pub const EMPTY: u8 = 4;
pub const ZLE: u8 = 14;
pub const LZ4: u8 = 15;
pub const ZSTD: u8 = 16;

pub fn decompress(comp: u8, src: &[u8], lsize: usize) -> Result<Vec<u8>> {
    match comp {
        OFF => {
            let mut v = src.to_vec();
            v.resize(lsize, 0);
            Ok(v)
        }
        EMPTY => Ok(vec![0; lsize]),
        LZ4 => {
            if src.len() < 4 {
                return fmt_err("lz4 block too short");
            }
            let n = u32::from_be_bytes(src[..4].try_into().unwrap()) as usize;
            if n + 4 > src.len() {
                return fmt_err("lz4 length exceeds block");
            }
            lz4(&src[4..4 + n], lsize)
        }
        LZJB => lzjb(src, lsize),
        ZLE => zle(src, lsize),
        5..=13 => Err(Error::Unsupported("gzip-compressed block".into())),
        ZSTD => Err(Error::Unsupported("zstd-compressed block".into())),
        c => Err(Error::Unsupported(format!("compression type {c}"))),
    }
}

fn lz4(src: &[u8], lsize: usize) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(lsize);
    let mut i = 0usize;
    let bad = || Error::Format("corrupt lz4 stream".into());
    while i < src.len() {
        let tok = src[i];
        i += 1;
        let mut lit = (tok >> 4) as usize;
        if lit == 15 {
            loop {
                let b = *src.get(i).ok_or_else(bad)?;
                i += 1;
                lit += b as usize;
                if b != 255 {
                    break;
                }
            }
        }
        let lits = src.get(i..i + lit).ok_or_else(bad)?;
        if out.len() + lit > lsize {
            return Err(bad());
        }
        out.extend_from_slice(lits);
        i += lit;
        if i >= src.len() {
            break;
        }
        let off = u16::from_le_bytes([src[i], *src.get(i + 1).ok_or_else(bad)?]) as usize;
        i += 2;
        let mut mlen = (tok & 15) as usize + 4;
        if tok & 15 == 15 {
            loop {
                let b = *src.get(i).ok_or_else(bad)?;
                i += 1;
                mlen += b as usize;
                if b != 255 {
                    break;
                }
            }
        }
        if off == 0 || off > out.len() || out.len() + mlen > lsize {
            return Err(bad());
        }
        let start = out.len() - off;
        if off >= mlen {
            out.extend_from_within(start..start + mlen);
        } else {
            for k in 0..mlen {
                let b = out[start + k];
                out.push(b);
            }
        }
    }
    out.resize(lsize, 0);
    Ok(out)
}

fn lzjb(src: &[u8], lsize: usize) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(lsize);
    let (mut i, mut map, mut mask) = (0usize, 0u8, 0u16);
    let bad = || Error::Format("corrupt lzjb stream".into());
    while out.len() < lsize {
        mask <<= 1;
        if mask == 0 || mask == 256 {
            mask = 1;
            map = *src.get(i).ok_or_else(bad)?;
            i += 1;
        }
        if map as u16 & mask != 0 {
            let (a, b) = (*src.get(i).ok_or_else(bad)? as usize, *src.get(i + 1).ok_or_else(bad)? as usize);
            i += 2;
            let mlen = (a >> 2) + 3;
            let off = ((a << 8) | b) & 0x3ff;
            if off == 0 || off > out.len() {
                return Err(bad());
            }
            let start = out.len() - off;
            for k in 0..mlen {
                if out.len() >= lsize {
                    break;
                }
                let v = out[start + k];
                out.push(v);
            }
        } else {
            out.push(*src.get(i).ok_or_else(bad)?);
            i += 1;
        }
    }
    Ok(out)
}

fn zle(src: &[u8], lsize: usize) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(lsize);
    let mut i = 0usize;
    while i < src.len() && out.len() < lsize {
        let len = 1 + src[i] as usize;
        i += 1;
        if len <= 64 {
            let s = src.get(i..i + len).ok_or_else(|| Error::Format("corrupt zle stream".into()))?;
            out.extend_from_slice(s);
            i += len;
        } else {
            out.resize(out.len() + (len - 64), 0);
        }
    }
    out.resize(lsize, 0);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    /// Compressed blocks come off disk: any input must give an error or exactly
    /// `lsize` bytes, never a panic or a larger allocation.
    #[test]
    fn random_compressed_blocks_never_panic() {
        let mut s = 0x5eed_00c1u64;
        let mut next = || {
            s ^= s >> 12;
            s ^= s << 25;
            s ^= s >> 27;
            s.wrapping_mul(0x2545_F491_4F6C_DD1D)
        };
        for round in 0..30_000 {
            let n = 1 + (next() as usize % 2048);
            let mut src: Vec<u8> = (0..n).map(|_| next() as u8).collect();
            if round % 2 == 0 && n >= 4 {
                // A believable lz4 length prefix.
                src[..4].copy_from_slice(&((next() as u32) % (n as u32)).to_be_bytes());
            }
            let lsize = 512 * (1 + next() as usize % 256);
            for comp in [OFF, LZJB, EMPTY, ZLE, LZ4, ZSTD, 7, 99] {
                if let Ok(out) = decompress(comp, &src, lsize) {
                    assert_eq!(out.len(), lsize, "compression {comp}");
                }
            }
        }
    }

    #[test]
    fn lz4_roundtrip_known() {
        // "aaaaaaaaaaaaaaaaaaaa" (20 x 'a'): token 0x1f? literal 1, match 19 => 15+4, ext 0
        let src = [0x1f, b'a', 0x01, 0x00, 0x00];
        assert_eq!(lz4(&src, 20).unwrap(), vec![b'a'; 20]);
    }
}
