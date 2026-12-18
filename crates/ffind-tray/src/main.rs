//! ffind-tray: a system tray search box for ffind.
//!
//!   ffind-tray            start in the tray and show the search window
//!   ffind-tray --hidden   start in the tray only (for autostart)
//!   ffind-tray --toggle   show or hide the window of the running instance
//!                         (bind this to a global shortcut); starts one if none runs

mod finder;

use std::path::PathBuf;

/// Where a running instance listens for later launches.
pub fn instance_socket() -> Option<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")?;
    Some(PathBuf::from(dir).join("ffind-tray.sock"))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        println!("ffind-tray [--hidden | --toggle]\n\n  (no option)  start in the tray and show the search window\n  --hidden     start in the tray only (for autostart)\n  --toggle     show or hide the running instance's window; starts one if none runs");
        return;
    }
    // One instance per session: a later launch just asks the first to show itself.
    if std::env::var_os("FFIND_TRAY_SELFTEST").is_none() {
        if let Some(sock) = instance_socket() {
            if std::os::unix::net::UnixStream::connect(&sock).is_ok() {
                return;
            }
        }
    }

    let url = std::ffi::CString::new("qrc:/qt/qml/com/ffind/tray/qml/Main.qml").unwrap();
    // SAFETY: a valid NUL-terminated string that outlives the call.
    let code = unsafe { finder::qobject::run_app(url.as_ptr()) };
    std::process::exit(code);
}
