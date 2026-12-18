//! The QML-facing object: runs `ffind` for each query and hands the results to the UI.

#[cxx_qt::bridge]
pub mod qobject {
    unsafe extern "C++" {
        include!("cxx-qt-lib/qstring.h");
        type QString = cxx_qt_lib::QString;
        include!("cxx-qt-lib/qstringlist.h");
        type QStringList = cxx_qt_lib::QStringList;

        include!("app.h");
        #[rust_name = "run_app"]
        unsafe fn ffindTrayRun(qml_url: *const c_char) -> i32;
        #[rust_name = "copy_text"]
        unsafe fn ffindTrayCopy(utf8: *const c_char);
    }

    extern "RustQt" {
        #[qobject]
        #[qml_element]
        #[qproperty(QStringList, results)]
        #[qproperty(QString, status)]
        #[qproperty(bool, busy)]
        type Finder = super::FinderRust;

        /// Starts a search; an older one still running is abandoned.
        /// `kind` is "", "f" (files) or "d" (folders).
        #[qinvokable]
        fn search(self: Pin<&mut Finder>, query: &QString, match_case: bool, kind: &QString);

        /// Opens a file or folder with its default application.
        #[qinvokable]
        fn open(self: &Finder, path: &QString);

        /// Shows the item selected in the file manager.
        #[qinvokable]
        fn reveal(self: &Finder, path: &QString);

        #[qinvokable]
        fn copy(self: &Finder, path: &QString);

        /// An environment variable ("" if unset).
        #[qinvokable]
        fn env(self: &Finder, name: &QString) -> QString;

        /// True if the app was started with `--hidden`.
        #[qinvokable]
        #[cxx_name = "startHidden"]
        fn start_hidden(self: &Finder) -> bool;

        /// Starts listening for "show yourself" requests from later launches.
        #[qinvokable]
        fn listen(self: Pin<&mut Finder>);

        /// Another launch of the app asked for the window.
        #[qsignal]
        #[cxx_name = "toggleRequested"]
        fn toggle_requested(self: Pin<&mut Finder>);
    }

    impl cxx_qt::Threading for Finder {}
}

use core::pin::Pin;
use cxx_qt::{CxxQtType, Threading};
use cxx_qt_lib::{QString, QStringList};
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// Most results shown for one query.
pub const LIMIT: usize = 500;
/// How many matches to fetch before ranking them: more than we show, so the best
/// ones aren't cut off just because the search found others first.
pub const FETCH: usize = 20_000;

#[derive(Default)]
pub struct FinderRust {
    results: QStringList,
    status: QString,
    busy: bool,
    /// Bumped by every search, so a slow old search can tell it has been replaced.
    generation: Arc<AtomicU64>,
    running: Arc<Mutex<Option<Child>>>,
    listening: bool,
}

/// One `ffind -l` line: `t SIZE(6) MTIME(16) PATH`.
pub fn parse_long_line(line: &str) -> Option<(char, &str, &str, &str)> {
    let b = line.as_bytes();
    if b.len() < 27 || b[1] != b' ' || b[8] != b' ' || b[25] != b' ' {
        return None;
    }
    Some((b[0] as char, line.get(2..8)?.trim(), line.get(9..25)?.trim(), line.get(26..)?))
}

/// Sort key that puts the results a person most likely wants first: the name is
/// exactly the query, then starts with it, then merely contains it; within each, the
/// user's own files before system ones, visible before hidden or cache paths, and
/// shallow before deep.
pub fn rank(path: &str, query: &str, home: &str) -> (u8, u8, u8, usize, String) {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    let q = query.rsplit('/').next().unwrap_or(query).to_lowercase();
    let plain = !q.contains(['*', '?', '[']);
    let how = if !plain {
        0
    } else if name == q {
        0
    } else if name.starts_with(&q) {
        1
    } else {
        2
    };
    let mine = if !home.is_empty() && path.starts_with(home) && path.as_bytes().get(home.len()) == Some(&b'/') { 0 } else { 1 };
    let buried = path.contains("/.") || path.contains("/node_modules/") || path.contains("/target/") || path.contains("/overlay2/");
    (how, mine, buried as u8, path.matches('/').count(), path.to_lowercase())
}

pub fn ffind_args(query: &str, match_case: bool, kind: &str) -> Vec<String> {
    // --no-sync: a search per keystroke must not force a filesystem commit each time.
    let mut a = vec!["-l".to_string(), "-n".into(), FETCH.to_string(), "-q".into(), "--no-sync".into()];
    if !match_case {
        a.push("-a".into());
    }
    if kind == "f" || kind == "d" {
        a.push("-t".into());
        a.push(kind.into());
    }
    // After "--" nothing is an option: a query like "-x" is searched for, not obeyed.
    a.push("--".into());
    // On the command line a plain name is the whole file name, as with `find -name`.
    // A search box that narrows as you type wants "contains" instead.
    let plain = !query.contains(['*', '?', '[', '/']);
    a.push(if plain { format!("*{query}*") } else { query.to_string() });
    a
}

fn ffind_program() -> String {
    std::env::var("FFIND_BIN").unwrap_or_else(|_| "ffind".into())
}

impl qobject::Finder {
    pub fn search(mut self: Pin<&mut Self>, query: &QString, match_case: bool, kind: &QString) {
        let query = query.to_string();
        let query = query.trim().to_string();
        let generation = self.rust().generation.clone();
        let mine = generation.fetch_add(1, Ordering::SeqCst) + 1;
        let running = self.rust().running.clone();
        if let Some(mut old) = running.lock().unwrap().take() {
            let _ = old.kill();
            let _ = old.wait();
        }
        if query.is_empty() {
            self.as_mut().set_results(QStringList::default());
            self.as_mut().set_status(QString::from("Type to search every file name on this computer"));
            self.as_mut().set_busy(false);
            return;
        }
        self.as_mut().set_busy(true);
        let args = ffind_args(&query, match_case, &kind.to_string());
        let qt = self.qt_thread();
        std::thread::spawn(move || {
            let t = Instant::now();
            let spawned = Command::new(ffind_program()).args(&args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
            let (rows, status) = match spawned {
                Err(e) => (Vec::new(), format!("Could not run ffind: {e}")),
                Ok(mut child) => {
                    let (out, err) = (child.stdout.take(), child.stderr.take());
                    *running.lock().unwrap() = Some(child);
                    let mut text = Vec::new();
                    if let Some(mut o) = out {
                        let _ = o.read_to_end(&mut text);
                    }
                    let mut errs = String::new();
                    if let Some(mut e) = err {
                        let _ = e.read_to_string(&mut errs);
                    }
                    if let Some(mut c) = running.lock().unwrap().take() {
                        let _ = c.wait();
                    }
                    let text = String::from_utf8_lossy(&text);
                    let home = std::env::var("HOME").unwrap_or_default();
                    let mut found: Vec<(char, &str, &str, &str)> = text.lines().filter_map(parse_long_line).collect();
                    let total = found.len();
                    found.sort_by_cached_key(|r| rank(r.3, &query, &home));
                    found.truncate(LIMIT);
                    let rows: Vec<String> = found.iter().map(|(t, size, mtime, path)| format!("{t}\t{size}\t{mtime}\t{path}")).collect();
                    let ms = t.elapsed().as_secs_f64() * 1e3;
                    let status = match total {
                        0 if !errs.trim().is_empty() => errs.trim().lines().next().unwrap_or("").to_string(),
                        0 => format!("No matches ({ms:.0} ms)"),
                        n if n >= FETCH => format!("Best {LIMIT} of more than {FETCH} matches ({ms:.0} ms): type more to narrow it down"),
                        n if n > LIMIT => format!("Best {LIMIT} of {n} matches ({ms:.0} ms)"),
                        1 => format!("1 match ({ms:.0} ms)"),
                        n => format!("{n} matches ({ms:.0} ms)"),
                    };
                    (rows, status)
                }
            };
            // A newer search has started: its results win.
            if generation.load(Ordering::SeqCst) != mine {
                return;
            }
            let _ = qt.queue(move |mut obj| {
                if obj.rust().generation.load(Ordering::SeqCst) != mine {
                    return;
                }
                let mut list = QStringList::default();
                for r in &rows {
                    list.append(QString::from(r.as_str()));
                }
                obj.as_mut().set_results(list);
                obj.as_mut().set_status(QString::from(status.as_str()));
                obj.as_mut().set_busy(false);
            });
        });
    }

    pub fn open(&self, path: &QString) {
        let _ = Command::new("xdg-open").arg(path.to_string()).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    }

    pub fn reveal(&self, path: &QString) {
        let path = path.to_string();
        // The freedesktop file-manager interface selects the item (Dolphin, Nautilus, ...).
        let uri = format!("file://{}", percent_encode(&path));
        let shown = Command::new("dbus-send")
            .args([
                "--session",
                "--print-reply",
                "--dest=org.freedesktop.FileManager1",
                "/org/freedesktop/FileManager1",
                "org.freedesktop.FileManager1.ShowItems",
                &format!("array:string:{uri}"),
                "string:",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !shown {
            let dir = std::path::Path::new(&path).parent().map(|p| p.to_path_buf()).unwrap_or_else(|| "/".into());
            let _ = Command::new("xdg-open").arg(dir).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
        }
    }

    pub fn copy(&self, path: &QString) {
        if let Ok(c) = std::ffi::CString::new(path.to_string()) {
            // SAFETY: a valid NUL-terminated string that outlives the call.
            unsafe { qobject::copy_text(c.as_ptr()) };
        }
    }

    pub fn start_hidden(&self) -> bool {
        std::env::args().any(|a| a == "--hidden")
    }

    pub fn env(&self, name: &QString) -> QString {
        QString::from(std::env::var(name.to_string()).unwrap_or_default().as_str())
    }

    pub fn listen(mut self: Pin<&mut Self>) {
        if self.rust().listening {
            return;
        }
        self.as_mut().rust_mut().listening = true;
        let Some(path) = crate::instance_socket() else { return };
        let _ = std::fs::remove_file(&path);
        let Ok(listener) = std::os::unix::net::UnixListener::bind(&path) else { return };
        let qt = self.qt_thread();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                if conn.is_err() {
                    continue;
                }
                if qt.queue(|obj| obj.toggle_requested()).is_err() {
                    break;
                }
            }
        });
    }
}

/// Percent-encodes a path for a `file://` URI.
pub fn percent_encode(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for &b in path.as_bytes() {
        if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_lines() {
        let l = "f   2.0K 2026-03-08 08:21 /etc/bash.bashrc";
        assert_eq!(parse_long_line(l), Some(('f', "2.0K", "2026-03-08 08:21", "/etc/bash.bashrc")));
        let l = "d      -                - /root/a dir/with  spaces";
        assert_eq!(parse_long_line(l), Some(('d', "-", "-", "/root/a dir/with  spaces")));
        assert_eq!(parse_long_line("garbage"), None);
    }

    #[test]
    fn queries_are_never_options() {
        let a = ffind_args("--rebuild", false, "f");
        let dd = a.iter().position(|x| x == "--").unwrap();
        assert_eq!(&a[dd + 1..], ["*--rebuild*"]);
        assert_eq!(ffind_args("*.pdf", false, "").last().unwrap(), "*.pdf");
        assert_eq!(ffind_args("src/main.rs", false, "").last().unwrap(), "src/main.rs");
        assert!(a[..dd].contains(&"-a".to_string()) && a[..dd].contains(&"-t".to_string()));
        assert!(!ffind_args("x", true, "").contains(&"-a".to_string()));
    }

    #[test]
    fn ranking() {
        let home = "/home/me";
        let mut v = vec![
            "/usr/lib/ruby/templates/Cargo.toml.tt",
            "/opt/src/x/Cargo.toml",
            "/home/me/.cargo/registry/a/Cargo.toml",
            "/home/me/proj/Cargo.toml",
            "/home/me/proj/deep/er/Cargo.toml",
            "/home/me/notes/my-cargo.toml.bak",
            "/home/meow/Cargo.toml",
        ];
        v.sort_by_cached_key(|p| rank(p, "cargo.toml", home));
        assert_eq!(
            v,
            [
                "/home/me/proj/Cargo.toml",
                "/home/me/proj/deep/er/Cargo.toml",
                "/home/me/.cargo/registry/a/Cargo.toml",
                "/home/meow/Cargo.toml",
                "/opt/src/x/Cargo.toml",
                "/usr/lib/ruby/templates/Cargo.toml.tt",
                "/home/me/notes/my-cargo.toml.bak",
            ]
        );
    }

    #[test]
    fn uris() {
        assert_eq!(percent_encode("/a b/ü#1.txt"), "/a%20b/%C3%BC%231.txt");
    }
}
