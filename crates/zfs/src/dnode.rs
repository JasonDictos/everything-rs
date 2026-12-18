//! Dnodes (`dnode_phys_t`) and the block trees hanging off them.

use crate::bp::{self, Bp};
use crate::pool::Pool;
use crate::{fmt_err, le16, le64, Error, Result};

pub const SLOT: usize = 512;

pub mod ot {
    pub const NONE: u8 = 0;
    pub const DSL_DIR: u8 = 12;
    pub const DSL_DATASET: u8 = 16;
    pub const DIRECTORY: u8 = 20;
    pub const MASTER_NODE: u8 = 21;
}

/// An owned copy of one dnode (one or more 512-byte slots).
#[derive(Clone)]
pub struct Dnode(pub Vec<u8>);

impl Dnode {
    pub fn from(raw: &[u8]) -> Result<Dnode> {
        if raw.len() < SLOT {
            return fmt_err("dnode truncated");
        }
        let d = Dnode(raw.to_vec());
        if d.nblkptr() == 0 || d.nblkptr() > 3 || 64 + d.nblkptr() * bp::SIZE > d.0.len() {
            return fmt_err("dnode with a bad block pointer count");
        }
        Ok(d)
    }
    pub fn obj_type(&self) -> u8 {
        self.0[0]
    }
    pub fn indblkshift(&self) -> u32 {
        self.0[1] as u32
    }
    pub fn nlevels(&self) -> u32 {
        self.0[2] as u32
    }
    pub fn nblkptr(&self) -> usize {
        self.0[3] as usize
    }
    pub fn bonus_type(&self) -> u8 {
        self.0[4]
    }
    pub fn block_size(&self) -> usize {
        (le16(&self.0, 8) as usize) << 9
    }
    pub fn bonus_len(&self) -> usize {
        le16(&self.0, 10) as usize
    }
    pub fn max_blkid(&self) -> u64 {
        le64(&self.0, 16)
    }
    pub fn bp(&self, i: usize) -> Bp {
        Bp::from(&self.0[64 + i * bp::SIZE..])
    }
    pub fn bonus(&self) -> &[u8] {
        let s = 64 + self.nblkptr() * bp::SIZE;
        &self.0[s..(s + self.bonus_len()).min(self.0.len())]
    }
    /// Newest birth txg among the top-level block pointers: when the object's data
    /// last changed.
    pub fn data_birth(&self) -> u64 {
        (0..self.nblkptr()).map(|i| self.bp(i).birth()).max().unwrap_or(0)
    }

    fn epbs(&self) -> Result<u32> {
        let s = self.indblkshift();
        if !(10..=17).contains(&s) {
            return fmt_err("dnode with a bad indirect block shift");
        }
        Ok(s - 7)
    }

    /// Collects the level-0 block pointers born after `min_txg`, and the block ranges
    /// that became holes after `min_txg`. Unchanged subtrees are never read.
    pub fn changed_blocks(&self, pool: &Pool, min_txg: u64) -> Result<(Vec<(u64, Bp)>, Vec<(u64, u64)>)> {
        let mut out = Vec::new();
        let mut holes = Vec::new();
        if self.nlevels() == 0 {
            return Ok((out, holes));
        }
        let epbs = self.epbs()?;
        for i in 0..self.nblkptr() {
            visit(pool, &self.bp(i), self.nlevels() - 1, i as u64, epbs, min_txg, &mut out, &mut holes)?;
        }
        Ok((out, holes))
    }

    /// Reads one data block by block id.
    pub fn read_block(&self, pool: &Pool, blkid: u64) -> Result<Vec<u8>> {
        let epbs = self.epbs()?;
        let levels = self.nlevels();
        if levels == 0 {
            return Ok(vec![0; self.block_size()]);
        }
        let top = blkid >> (epbs * (levels - 1));
        if top >= self.nblkptr() as u64 {
            return Ok(vec![0; self.block_size()]);
        }
        let mut bp = self.bp(top as usize);
        for level in (0..levels - 1).rev() {
            if bp.is_hole() {
                return Ok(vec![0; self.block_size()]);
            }
            let ind = pool.read_bp(&bp)?;
            let idx = ((blkid >> (epbs * level)) & ((1 << epbs) - 1)) as usize;
            if (idx + 1) * bp::SIZE > ind.len() {
                return fmt_err("indirect block too small");
            }
            bp = Bp::from(&ind[idx * bp::SIZE..]);
        }
        if bp.is_hole() {
            return Ok(vec![0; self.block_size()]);
        }
        pool.read_bp(&bp)
    }
}

#[allow(clippy::too_many_arguments)]
fn visit(
    pool: &Pool,
    bp: &Bp,
    level: u32,
    id: u64,
    epbs: u32,
    min_txg: u64,
    out: &mut Vec<(u64, Bp)>,
    holes: &mut Vec<(u64, u64)>,
) -> Result<()> {
    if bp.birth() <= min_txg {
        return Ok(());
    }
    if bp.is_hole() {
        let span = 1u64 << (epbs * level);
        holes.push((id * span, (id + 1) * span));
        return Ok(());
    }
    if level == 0 {
        out.push((id, *bp));
        return Ok(());
    }
    let ind = pool.read_bp(bp)?;
    for (j, c) in ind.chunks_exact(bp::SIZE).enumerate() {
        visit(pool, &Bp::from(c), level - 1, id << epbs | j as u64, epbs, min_txg, out, holes)?;
    }
    Ok(())
}

/// An object set: a meta-dnode whose data is an array of dnodes.
#[derive(Clone)]
pub struct Objset {
    pub meta: Dnode,
}

impl Objset {
    pub fn read(pool: &Pool, bp: &Bp) -> Result<Objset> {
        if bp.is_hole() {
            return fmt_err("object set pointer is a hole");
        }
        let raw = pool.read_bp(bp)?;
        Ok(Objset { meta: Dnode::from(&raw[..SLOT.min(raw.len())])? })
    }

    pub fn object(&self, pool: &Pool, obj: u64) -> Result<Dnode> {
        let bs = self.meta.block_size();
        if bs < SLOT {
            return fmt_err("meta-dnode with a bad block size");
        }
        let per = (bs / SLOT) as u64;
        let blk = self.meta.read_block(pool, obj / per)?;
        let off = (obj % per) as usize * SLOT;
        let extra = blk[off + 12] as usize;
        let end = (off + (extra + 1) * SLOT).min(blk.len());
        let d = Dnode::from(&blk[off..end])?;
        if d.obj_type() == ot::NONE {
            return Err(Error::Format(format!("object {obj} is not allocated")));
        }
        Ok(d)
    }
}
