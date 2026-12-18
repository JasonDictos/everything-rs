//! Datasets: from the pool's meta object set (MOS) to a filesystem's object set.

use crate::bp::Bp;
use crate::dnode::{ot, Dnode, Objset};
use crate::pool::Pool;
use crate::{fmt_err, le64, zap, Error, Result};

pub struct Dataset {
    pub name: String,
    /// Object number of the dataset in the MOS.
    pub obj: u64,
    pub guid: u64,
    pub os: Objset,
    /// The ZPL root directory's object number.
    pub root: u64,
    /// Birth txg of the dataset's root block: the last txg that changed anything in it.
    pub birth: u64,
    /// Txg of the newest snapshot (0 if none).
    pub prev_snap_txg: u64,
    /// The head's deadlist object. A rollback or `receive -F` swaps in a new one.
    pub deadlist_obj: u64,
}

fn bonus_u64(d: &Dnode, off: usize) -> Result<u64> {
    let b = d.bonus();
    if b.len() < off + 8 {
        return fmt_err("bonus buffer too small");
    }
    Ok(le64(b, off))
}

impl Dataset {
    /// Opens `pool/child/...` as of the pool's current uberblock.
    pub fn open(pool: &Pool, name: &str) -> Result<Dataset> {
        let mos = Objset::read(pool, &pool.ub.rootbp)?;
        let dir = mos.object(pool, 1)?;
        let mut dd_obj = zap::lookup(pool, &dir, "root_dataset")?
            .ok_or_else(|| Error::Format("MOS has no root_dataset".into()))?;
        let mut parts = name.split('/');
        if parts.next() != Some(pool.name.as_str()) {
            return fmt_err(format!("dataset '{name}' is not in pool '{}'", pool.name));
        }
        for part in parts {
            let dd = mos.object(pool, dd_obj)?;
            let child_zap = bonus_u64(&dd, 32)?;
            let kids = mos.object(pool, child_zap)?;
            dd_obj = zap::lookup(pool, &kids, part)?.ok_or_else(|| Error::Format(format!("no dataset '{part}' in '{name}'")))?;
        }
        let dd = mos.object(pool, dd_obj)?;
        if dd.obj_type() != ot::DSL_DIR && dd.bonus_type() != ot::DSL_DIR {
            return fmt_err("dataset directory has an unexpected type");
        }
        let ds_obj = bonus_u64(&dd, 8)?;
        let ds = mos.object(pool, ds_obj)?;
        let b = ds.bonus();
        if b.len() < 128 + 128 {
            return fmt_err("dataset bonus too small");
        }
        let guid = le64(b, 112);
        let ds_bp = Bp::from(&b[128..]);
        let os = Objset::read(pool, &ds_bp)?;
        let master = os.object(pool, 1)?;
        if master.obj_type() != ot::MASTER_NODE {
            return Err(Error::Unsupported(format!("'{name}' is not a filesystem dataset")));
        }
        let root = zap::lookup(pool, &master, "ROOT")?.ok_or_else(|| Error::Format("no ROOT in the master node".into()))?;
        Ok(Dataset { name: name.into(), obj: ds_obj, guid, os, root, birth: ds_bp.birth(), prev_snap_txg: le64(b, 16), deadlist_obj: le64(b, 64) })
    }
}
