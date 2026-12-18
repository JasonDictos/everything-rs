//! zfsscan: read a ZFS dataset's namespace straight from the pool's devices.
//!
//!   zfsscan [--dev PATH]... [--dump] [--since TXG] [-j N] DATASET
//!
//! Without --dev the system's block devices are searched for the pool's labels.
//! --dump prints every path (for comparing against find); --since lists only the
//! directories whose entries changed after that txg.

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::time::Instant;
use zfs::dsl::Dataset;
use zfs::pool::Pool;
use zfs::scan;

fn main() {
    let mut devs: Vec<PathBuf> = Vec::new();
    let (mut dump, mut since, mut threads, mut name) = (false, None::<u64>, zfs::default_threads(), None);
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--dev" => devs.push(it.next().expect("--dev PATH").into()),
            "--dump" => dump = true,
            "--since" => since = Some(it.next().and_then(|v| v.parse().ok()).expect("--since TXG")),
            "-j" => threads = it.next().and_then(|v| v.parse().ok()).expect("-j N"),
            _ => name = Some(a),
        }
    }
    let Some(name) = name else {
        eprintln!("usage: zfsscan [--dev PATH]... [--dump] [--since TXG] [-j N] DATASET");
        std::process::exit(2);
    };
    if let Err(e) = run(&name, &devs, dump, since, threads) {
        eprintln!("zfsscan: {e}");
        std::process::exit(1);
    }
}

fn run(name: &str, devs: &[PathBuf], dump: bool, since: Option<u64>, threads: usize) -> zfs::Result<()> {
    let t0 = Instant::now();
    let pool_name = name.split('/').next().unwrap();
    let pool = if devs.is_empty() { Pool::open(pool_name)? } else { Pool::open_devices(pool_name, devs)? };
    let t_pool = t0.elapsed();
    let ds = Dataset::open(&pool, name)?;
    eprintln!(
        "pool {} guid {:#x}: {} top-level vdevs, {} devices, txg {} (opened in {:.1} ms)",
        pool.name,
        pool.guid,
        pool.tops.len(),
        pool.device_paths().len(),
        pool.ub.txg,
        t_pool.as_secs_f64() * 1e3
    );
    eprintln!(
        "dataset {} obj {} guid {:#x}: root dir object {}, birth txg {}, newest snapshot txg {}, deadlist obj {}",
        ds.name, ds.obj, ds.guid, ds.root, ds.birth, ds.prev_snap_txg, ds.deadlist_obj
    );

    let t1 = Instant::now();
    let ch = scan::changed_dirs(&pool, &ds.os, since.unwrap_or(0), threads)?;
    let t_scan = t1.elapsed();
    let t2 = Instant::now();
    let list = scan::read_dirs(&pool, &ch.dirs, threads);
    let t_read = t2.elapsed();
    let st = &pool.stats;
    use std::sync::atomic::Ordering::Relaxed;
    eprintln!(
        "{} dnode blocks -> {} directories in {:.1} ms; {} entries read in {:.1} ms",
        ch.dnode_blocks,
        ch.dirs.len(),
        t_scan.as_secs_f64() * 1e3,
        list.obj.len(),
        t_read.as_secs_f64() * 1e3
    );
    eprintln!(
        "I/O: {} reads, {:.1} MiB; stale blocks {} (dnode) + {} (dirs); unsupported dirs {}; raidz reconstructions {}; unverified {}",
        st.reads.load(Relaxed),
        st.bytes.load(Relaxed) as f64 / 1048576.0,
        ch.stale_blocks,
        list.stale.len(),
        list.unsupported.len(),
        st.reconstructed.load(Relaxed),
        st.unverified.load(Relaxed)
    );
    for (i, why) in list.unsupported.iter().take(5) {
        eprintln!("  unsupported: object {}: {why}", ch.dirs[*i].obj);
    }

    let out = std::io::stdout().lock();
    let mut out = std::io::BufWriter::with_capacity(1 << 20, out);
    if since.is_some() {
        for (i, d) in ch.dirs.iter().enumerate() {
            let _ = writeln!(out, "changed dir object {} ({} entries, born txg {})", d.obj, list.start[i + 1] - list.start[i], d.dn.data_birth());
        }
        let _ = writeln!(out, "{} non-directory objects in rewritten blocks, {} freed ranges", ch.not_dirs.len(), ch.freed.len());
        return Ok(());
    }
    if !dump {
        return Ok(());
    }
    // Depth-first from the root, the same listing `find -mindepth 1` gives.
    let index: HashMap<u64, usize> = ch.dirs.iter().enumerate().map(|(i, d)| (d.obj, i)).collect();
    let mut stack: Vec<(usize, Vec<u8>)> = index.get(&ds.root).map(|&i| (i, Vec::new())).into_iter().collect();
    while let Some((i, path)) = stack.pop() {
        for e in list.start[i] as usize..list.start[i + 1] as usize {
            let mut p = path.clone();
            p.push(b'/');
            p.extend_from_slice(list.name(e));
            let _ = out.write_all(&p[1..]);
            let _ = out.write_all(b"\n");
            if list.dtype[e] == 4 {
                if let Some(&c) = index.get(&list.obj[e]) {
                    stack.push((c, p));
                }
            }
        }
    }
    Ok(())
}
