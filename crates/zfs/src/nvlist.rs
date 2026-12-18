//! XDR-encoded nvlists, as found in vdev labels.

use crate::{fmt_err, Result};

#[derive(Debug, Clone)]
pub enum Value {
    U64(u64),
    Str(String),
    List(NvList),
    Lists(Vec<NvList>),
    Other,
}

#[derive(Debug, Clone, Default)]
pub struct NvList(pub Vec<(String, Value)>);

impl NvList {
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.0.iter().find(|(n, _)| n == name).map(|(_, v)| v)
    }
    pub fn u64(&self, name: &str) -> Option<u64> {
        match self.get(name)? {
            Value::U64(v) => Some(*v),
            _ => None,
        }
    }
    pub fn str(&self, name: &str) -> Option<&str> {
        match self.get(name)? {
            Value::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn list(&self, name: &str) -> Option<&NvList> {
        match self.get(name)? {
            Value::List(l) => Some(l),
            _ => None,
        }
    }
    pub fn lists(&self, name: &str) -> &[NvList] {
        match self.get(name) {
            Some(Value::Lists(l)) => l,
            _ => &[],
        }
    }
}

struct Rd<'a> {
    b: &'a [u8],
    p: usize,
}

impl Rd<'_> {
    fn u32(&mut self) -> Result<u32> {
        let s = self.b.get(self.p..self.p + 4).ok_or_else(|| crate::Error::Format("nvlist truncated".into()))?;
        self.p += 4;
        Ok(u32::from_be_bytes(s.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok((self.u32()? as u64) << 32 | self.u32()? as u64)
    }
    fn string(&mut self) -> Result<String> {
        let n = self.u32()? as usize;
        let s = self.b.get(self.p..self.p + n).ok_or_else(|| crate::Error::Format("nvlist string truncated".into()))?;
        self.p += n.div_ceil(4) * 4;
        Ok(String::from_utf8_lossy(s).into_owned())
    }
    /// One nvlist body: version, flags, then pairs up to the zero terminator.
    fn list(&mut self, depth: u32) -> Result<NvList> {
        if depth > 16 {
            return fmt_err("nvlist nested too deeply");
        }
        self.u32()?; // version
        self.u32()?; // flags
        let mut out = NvList::default();
        loop {
            let start = self.p;
            let enc = self.u32()? as usize;
            let dec = self.u32()?;
            if enc == 0 && dec == 0 {
                return Ok(out);
            }
            let name = self.string()?;
            let ty = self.u32()?;
            let n = self.u32()? as usize;
            let v = match ty {
                8 if n == 1 => Value::U64(self.u64()?),
                9 => Value::Str(self.string()?),
                19 => Value::List(self.list(depth + 1)?),
                20 => {
                    let mut v = Vec::with_capacity(n.min(1024));
                    for _ in 0..n {
                        v.push(self.list(depth + 1)?);
                    }
                    Value::Lists(v)
                }
                _ => Value::Other,
            };
            // Nested lists carry no usable size; everything else is skipped by it.
            if !matches!(ty, 19 | 20) {
                self.p = start + enc;
            }
            out.0.push((name, v));
        }
    }
}

/// Parses a packed nvlist (4-byte encoding header, then XDR).
pub fn parse(b: &[u8]) -> Result<NvList> {
    if b.len() < 12 || b[0] != 1 {
        return fmt_err("not an XDR nvlist");
    }
    Rd { b, p: 4 }.list(0)
}
