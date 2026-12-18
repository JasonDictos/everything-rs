//! ffind-bench: measures the on-disk database with real-world names, no root needed.
//!
//!   ffind-bench <workdir> <root>...
//!
//! Walks the given trees (readdir, as the current user), builds a database with
//! synthetic inode numbers in exactly the format `ffind` uses, then times
//! writing, opening (mmap), searching, change-log append and replay, and compaction.

use ffind::glob::Pattern;
use ffind::index::{self, assemble, Base, DbFiles, Delta, Kid, Kids, Meta, OvDir, Scope, Snapshot, View, ROOT_INO};
use ffind::out::{self, ft, OutOpts};
use std::collections::HashSet;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::Instant;

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1e3
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("usage: ffind-bench <workdir> <root>...");
        std::process::exit(2);
    }
    let work = PathBuf::from(&args[0]);
    std::fs::create_dir_all(&work).unwrap();
    let roots: Vec<PathBuf> = args[1..].iter().map(PathBuf::from).collect();

    // 1. Walk real trees into (dir meta, children) with synthetic inode numbers.
    let t = Instant::now();
    let mut next_ino = ROOT_INO + 1;
    let mut dirs: Vec<(Meta, Vec<Kid>)> = Vec::new();
    let meta = |ino| Meta { ino, gen: 0, mtime: 0, ctime: 0 };
    let mut root_kids = Vec::new();
    let mut stack: Vec<(PathBuf, u32)> = Vec::new();
    for r in &roots {
        let ino = next_ino;
        next_ino += 1;
        let name = if r.as_os_str() == "/" { "rootfs".into() } else { r.file_name().unwrap().as_bytes().to_vec() };
        root_kids.push(Kid { ino, ftype: ft::DIR, tag: 0, name: name.into() });
        stack.push((r.clone(), ino));
    }
    dirs.push((meta(ROOT_INO), root_kids));
    let skip: HashSet<&str> = ["/proc", "/sys", "/dev", "/run", "/tmp", "/snap", "/SsdArray", "/PlatterArray"].into();
    while let Some((p, ino)) = stack.pop() {
        let mut kids = Vec::new();
        if let Ok(rd) = std::fs::read_dir(&p) {
            for e in rd.flatten() {
                let t = e.file_type().map(ft::from_std).unwrap_or(ft::UNKNOWN);
                let cino = next_ino;
                next_ino += 1;
                if t == ft::DIR {
                    let cp = e.path();
                    if !skip.contains(cp.to_str().unwrap_or("")) {
                        stack.push((cp, cino));
                    }
                }
                let n = e.file_name();
                if n.len() <= 255 {
                    kids.push(Kid { ino: cino, ftype: t, tag: 0, name: n.as_bytes().into() });
                }
            }
        }
        dirs.push((meta(ino), kids));
    }
    let walk_ms = ms(t);
    let t = Instant::now();
    let items: Vec<(Meta, Kids)> = dirs.iter().map(|(m, k)| (*m, Kids::Ov(k))).collect();
    let arrays = assemble(items);
    let asm_ms = ms(t);
    let files = DbFiles::new(&work, "bench");
    let st = index::State::default();
    let t = Instant::now();
    let gen = index::new_gen();
    Base::write(&files.base, &arrays, [7; 16], gen, &st).unwrap();
    index::new_log(&files.log, gen).unwrap();
    let write_ms = ms(t);
    let size = std::fs::metadata(&files.base).unwrap().len();
    println!(
        "corpus      {} dirs, {} entries, {:.1} MiB of names (walk {:.0} ms)",
        arrays.dirs.len(),
        arrays.ino.len(),
        arrays.names.len() as f64 / 1048576.0,
        walk_ms
    );
    println!("base file   {:.1} MiB  (assemble {:.0} ms, write {:.0} ms)", size as f64 / 1048576.0, asm_ms, write_ms);
    drop(dirs);

    let threads = ext4::par::default_threads();
    let view = View { point: Vec::new(), root: ROOT_INO, hidden: HashSet::new(), check_access: false };
    let search = |snap: &Snapshot, pat: &str, icase: bool, threads: usize| -> (u64, f64) {
        let (sink, w) = out::start(OutOpts { count_only: true, term: b'\n', ..Default::default() });
        let p = Pattern::new(Some(pat), icase, false);
        let t = Instant::now();
        snap.search(&view, Scope::All, &p, &sink, threads);
        let el = ms(t);
        let n = sink.matched.load(std::sync::atomic::Ordering::Relaxed);
        sink.close();
        w.finish();
        (n, el)
    };

    // 2. Open: mmap + log replay.
    let t = Instant::now();
    let snap = Snapshot::open(&files, &[7; 16]).unwrap();
    println!("open        {:.3} ms  (mmap base + replay empty log)", ms(t));
    println!();
    println!("search (whole corpus, {threads} threads; 1 thread)");
    for (pat, ic) in [
        ("passwd", false),
        ("*.h", false),
        ("*.PDF", true),
        ("include/**/ssl.h", false),
        ("zzz_no_such_name", false),
        ("a", false),
    ] {
        let _ = search(&snap, pat, ic, threads); // warm the page cache
        let (n, el) = search(&snap, pat, ic, threads);
        let (_, el1) = search(&snap, pat, ic, 1);
        println!("  {:<24} {:>9} matches  {:>7.1} ms   {:>7.1} ms", format!("{}{pat}", if ic { "-a " } else { "" }), n, el, el1);
    }

    // 3. Change log: simulate catch-ups that touched N directories each.
    println!();
    println!("change log (each record = N directories re-read with their full child lists)");
    let base = &snap.base;
    let pick: Vec<usize> = (0..base.dirs().len()).step_by((base.dirs().len() / 20000).max(1)).collect();
    let mut total_dirs = 0;
    for (round, n) in [(1, 10usize), (2, 1000), (3, 10000)] {
        let mut d = Delta { st: index::State { updated_at: round, ..Default::default() }, ..Default::default() };
        for &i in pick.iter().take(n) {
            let r = base.dirs()[i];
            let kids = base
                .children(i)
                .map(|e| Kid { ino: base.ino()[e], ftype: base.ftype()[e], tag: 0, name: base.name(e).into() })
                .collect();
            d.dirs.push(OvDir { meta: Meta { ino: r.ino, gen: 0, mtime: round, ctime: 0 }, kids });
        }
        total_dirs += d.dirs.len();
        let bytes = snap.encode_delta(&d);
        let t = Instant::now();
        let len = index::append_log(&files.log, gen, &bytes).unwrap();
        let app = ms(t);
        let t = Instant::now();
        let s2 = Snapshot::open(&files, &[7; 16]).unwrap();
        let open = ms(t);
        let (_, el) = search(&s2, "*.h", false, threads);
        println!(
            "  +{:>5} dirs: record {:>8} B, append {:.2} ms | reopen with {} overlay dirs: {:.1} ms, search *.h {:.1} ms (log {} KiB)",
            n,
            bytes.len(),
            app,
            s2.overlay_dirs(),
            open,
            el,
            len / 1024
        );
    }
    let s2 = Snapshot::open(&files, &[7; 16]).unwrap();
    let t = Instant::now();
    let a = s2.compact();
    let c1 = ms(t);
    let t = Instant::now();
    let g2 = index::new_gen();
    Base::write(&files.base, &a, [7; 16], g2, &s2.st).unwrap();
    index::new_log(&files.log, g2).unwrap();
    println!("compaction  {:.0} ms assemble + {:.0} ms write ({} overlay dirs folded)", c1, ms(t), total_dirs.min(s2.overlay_dirs()));
}
