//! Block pointers (`blkptr_t`, 128 bytes).

use crate::le64;

pub const SIZE: usize = 128;

#[derive(Clone, Copy)]
pub struct Bp(pub [u8; SIZE]);

#[derive(Clone, Copy, Debug)]
pub struct Dva {
    pub vdev: u32,
    pub offset: u64,
    pub asize: u64,
    pub gang: bool,
}

impl Bp {
    pub fn from(b: &[u8]) -> Bp {
        Bp(b[..SIZE].try_into().unwrap())
    }
    #[inline]
    fn w(&self, i: usize) -> u64 {
        le64(&self.0, i * 8)
    }
    #[inline]
    pub fn embedded(&self) -> bool {
        self.w(6) >> 39 & 1 != 0
    }
    pub fn encrypted(&self) -> bool {
        self.w(6) >> 61 & 1 != 0
    }
    pub fn little_endian(&self) -> bool {
        self.w(6) >> 63 != 0
    }
    pub fn lsize(&self) -> usize {
        let p = self.w(6);
        if self.embedded() {
            (p & 0x1ff_ffff) as usize + 1
        } else {
            ((p & 0xffff) as usize + 1) << 9
        }
    }
    pub fn psize(&self) -> usize {
        let p = self.w(6);
        if self.embedded() {
            (p >> 25 & 0x7f) as usize + 1
        } else {
            ((p >> 16 & 0xffff) as usize + 1) << 9
        }
    }
    pub fn compression(&self) -> u8 {
        (self.w(6) >> 32 & 0x7f) as u8
    }
    pub fn checksum(&self) -> u8 {
        (self.w(6) >> 40 & 0xff) as u8
    }
    pub fn obj_type(&self) -> u8 {
        (self.w(6) >> 48 & 0xff) as u8
    }
    pub fn level(&self) -> u8 {
        (self.w(6) >> 56 & 0x1f) as u8
    }
    /// The txg in which this block (or hole) was logically written.
    #[inline]
    pub fn birth(&self) -> u64 {
        self.w(10)
    }
    #[inline]
    pub fn is_hole(&self) -> bool {
        !self.embedded() && self.w(0) == 0 && self.w(1) == 0
    }
    pub fn dva(&self, i: usize) -> Option<Dva> {
        let (a, b) = (self.w(i * 2), self.w(i * 2 + 1));
        if a == 0 && b == 0 {
            return None;
        }
        Some(Dva {
            vdev: (a >> 32 & 0xff_ffff) as u32,
            asize: (a & 0xff_ffff) << 9,
            offset: (b & !(1 << 63)) << 9,
            gang: b >> 63 != 0,
        })
    }
    pub fn cksum(&self) -> [u64; 4] {
        [self.w(12), self.w(13), self.w(14), self.w(15)]
    }
    /// Payload of an embedded block pointer (still compressed).
    pub fn embedded_payload(&self) -> Vec<u8> {
        let mut v = Vec::with_capacity(112);
        v.extend_from_slice(&self.0[0..48]);
        v.extend_from_slice(&self.0[56..80]);
        v.extend_from_slice(&self.0[88..128]);
        v.truncate(self.psize());
        v
    }
}
