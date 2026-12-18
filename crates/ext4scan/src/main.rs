//! ext4scan: proof of concept for raw ext4 namespace enumeration.
//!
//!   ext4scan <device|image> [--no-verify] [--dump] [--dump-ino] [--find <substr>] [--bad-dirs]
//!
//! Without flags it prints a summary of what it read. `--dump` writes one
//! `type<TAB>size<TAB>mtime<TAB>path` line per name (for oracle diffs against `find`).

use ext4::fs::feat;
use ext4::scan::{self, Options, PathIndex};
use ext4::Fs;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

fn usage() -> ExitCode {
    eprintln!(
        "usage: ext4scan <device|image> [--no-verify] [--dump] [--dump-ino] [--find <substr>] [--bad-dirs]"
    );
    ExitCode::from(2)
}

fn human(n: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1024.0 && u + 1 < units.len() {
        v /= 1024.0;
        u += 1;
    }
    format!("{v:.1} {}", units[u])
}

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut dev: Option<PathBuf> = None;
    let mut opt = Options::default();
    let (mut dump, mut dump_ino, mut show_bad, mut journal) = (false, false, false, false);
    let mut find: Option<String> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--no-verify" => opt.verify = false,
            "--dump" => dump = true,
            "--dump-ino" => dump_ino = true,
            "--bad-dirs" => show_bad = true,
            "--journal" => journal = true,
            "--find" => match args.next() {
                Some(s) => find = Some(s),
                None => return usage(),
            },
            "-h" | "--help" => return usage(),
            s if dev.is_none() && !s.starts_with("--") => dev = Some(PathBuf::from(s)),
            _ => return usage(),
        }
    }
    let Some(dev) = dev else { return usage() };

    let t0 = Instant::now();
    let fs = match Fs::open(&dev) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("ext4scan: {}: {e}", dev.display());
            if let ext4::Error::Io(io) = &e {
                if io.kind() == std::io::ErrorKind::PermissionDenied {
                    eprintln!("hint: reading a block device needs root or the 'disk' group");
                }
            }
            return ExitCode::FAILURE;
        }
    };
    if journal {
        match ext4::journal::Journal::open(&fs) {
            Ok(Some(j)) => {
                println!(
                    "journal: maxlen={} first={} last={} incompat=0x{:x} fast_commit={}",
                    j.maxlen, j.first, j.last, j.incompat, j.fast_commit
                );
                match j.state(&fs) {
                    Ok(s) => println!("jsb: sequence={} start={} head={}", s.sequence, s.start, s.head),
                    Err(e) => println!("jsb: {e}"),
                }
                match j.head(&fs) {
                    Ok(h) => println!("head: pos={} seq={}", h.pos, h.seq),
                    Err(e) => println!("head: {e}"),
                }
                if let Ok(s) = j.state(&fs) {
                    if s.start != 0 {
                        let from = ext4::journal::Cursor { pos: s.start, seq: s.sequence };
                        match j.walk(&fs, from) {
                            Ok(w) => println!("walk from tail: {w:?}"),
                            Err(e) => println!("walk: {e}"),
                        }
                    }
                }
            }
            Ok(None) => println!("journal: none"),
            Err(e) => println!("journal: error: {e}"),
        }
        return ExitCode::SUCCESS;
    }
    let res = match scan::scan(&fs, opt) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("ext4scan: scan failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    let total = t0.elapsed();

    let pidx = PathIndex::new(&res);
    if dump || dump_ino {
        let out = std::io::stdout().lock();
        let mut w = BufWriter::with_capacity(1 << 20, out);
        let mut dpath = Vec::new();
        let mut cache_dir = u32::MAX;
        let mut cache_ok = false;
        let mut sorted: Vec<&scan::DirEntry> = res.entries.iter().collect();
        sorted.sort_unstable_by_key(|e| e.parent);
        for e in sorted {
            if e.parent != cache_dir {
                cache_dir = e.parent;
                cache_ok = pidx.dir_path(&res, e.parent, &mut dpath);
            }
            if !cache_ok {
                continue;
            }
            let ind = res.inodes.get(&e.ino);
            if dump_ino {
                let _ = write!(w, "{}\t", e.ino);
            } else {
                let (t, size, mtime) = match ind {
                    Some(i) => (i.file_type_char(), i.size, i.mtime),
                    None => ('!', 0, 0), // dangling entry: inode not allocated
                };
                let _ = write!(w, "{t}\t{size}\t{mtime}\t");
            }
            if !dpath.is_empty() {
                let _ = w.write_all(&dpath);
                let _ = w.write_all(b"/");
            }
            let _ = w.write_all(&e.name);
            let _ = w.write_all(b"\n");
        }
        let _ = w.flush();
        return ExitCode::SUCCESS;
    }

    let sb = &fs.sb;
    let st = &res.stats;
    println!("device        {}", dev.display());
    println!(
        "volume        uuid={} label={:?} state={}",
        sb.uuid_string(),
        sb.volume_name,
        if sb.state & 1 != 0 { "clean" } else { "not-clean (mounted or needs fsck)" }
    );
    println!(
        "geometry      {} blocks x {} B = {}, {} groups, {} inodes ({} B each), flex_bg 2^{}",
        sb.blocks_count,
        sb.block_size,
        human(sb.blocks_count * sb.block_size as u64),
        st.groups,
        sb.inodes_count,
        sb.inode_size,
        sb.log_groups_per_flex
    );
    println!(
        "features      {}",
        feat::names(sb.feature_compat, sb.feature_incompat, sb.feature_ro_compat).join(" ")
    );
    println!(
        "superblock    mtime={} wtime={} kbytes_written={} csum={}",
        sb.mtime,
        sb.wtime,
        sb.kbytes_written,
        match sb.sb_checksum_ok {
            None => "n/a",
            Some(true) => "ok",
            Some(false) => "BAD",
        }
    );
    println!();
    println!(
        "pass 1 inodes {:>10.1} ms  scanned {} slots, {} in use ({} groups skipped as INODE_UNINIT)",
        st.pass1.as_secs_f64() * 1e3,
        st.inodes_scanned,
        st.inodes_in_use,
        st.groups_inode_uninit
    );
    println!(
        "pass 2 dirs   {:>10.1} ms  {} dir blocks, {} extent-index blocks, {} indirect blocks",
        st.pass2.as_secs_f64() * 1e3,
        st.dir_blocks,
        st.map.0,
        st.map.2
    );
    println!(
        "total         {:>10.1} ms  {} reads, {} read  ->  {:.0} names/s",
        total.as_secs_f64() * 1e3,
        st.reads,
        human(st.bytes_read),
        st.entries as f64 / total.as_secs_f64()
    );
    println!();
    println!(
        "objects       {} dirs, {} files, {} symlinks, {} other",
        st.dirs, st.files, st.symlinks, st.other
    );
    println!(
        "dir kinds     {} htree, {} inline, {} encrypted, {} casefold",
        st.htree_dirs, st.inline_dirs, st.encrypted_dirs, st.casefold_dirs
    );
    println!(
        "names         {} entries (hardlinks counted per name), {} '..' mismatches",
        st.entries, st.dotdot_mismatch
    );
    if opt.verify && sb.has_csum() {
        let c = &st.dir_block_csum;
        println!(
            "checksums     inodes bad={}  dir blocks ok={} bad={} htree-node={} no-tail={}  extent blocks bad={}",
            st.inode_csum_bad, c[1], c[2], c[3], c[4], st.map.1
        );
    } else {
        println!("checksums     not verified");
    }
    println!(
        "errors        {} dir map errors, {} dir parse errors, {} dirs need getdents fallback",
        st.dir_map_errors,
        st.dir_parse_errors,
        res.bad_dirs.len()
    );
    if show_bad {
        let mut p = Vec::new();
        for &d in &res.bad_dirs {
            let path = if pidx.dir_path(&res, d, &mut p) {
                format!("/{}", String::from_utf8_lossy(&p))
            } else {
                "<unreachable>".into()
            };
            println!("  bad dir ino {d}: {path}");
        }
    }

    if let Some(needle) = find {
        // A taste of the Everything-style search: brute-force scan over every name.
        let t = Instant::now();
        let n = needle.to_lowercase().into_bytes();
        let mut hits: Vec<&scan::DirEntry> = Vec::new();
        let mut count = 0usize;
        for e in &res.entries {
            if e.name.len() >= n.len()
                && e.name.windows(n.len()).any(|w| w.eq_ignore_ascii_case(&n))
            {
                count += 1;
                if hits.len() < 20 {
                    hits.push(e);
                }
            }
        }
        let el = t.elapsed();
        println!();
        println!(
            "find {:?}: {} matches in {:.2} ms (naive scan, single thread)",
            needle,
            count,
            el.as_secs_f64() * 1e3
        );
        let mut p = Vec::new();
        for e in hits {
            if pidx.dir_path(&res, e.parent, &mut p) {
                let sep = if p.is_empty() { "" } else { "/" };
                println!("  /{}{sep}{}", String::from_utf8_lossy(&p), String::from_utf8_lossy(&e.name));
            }
        }
    }
    ExitCode::SUCCESS
}
