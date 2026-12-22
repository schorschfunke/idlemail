//! Minimal systemd notification protocol (sd_notify) without extra dependencies.
use std::time::Duration;

/// Sends a notification to systemd; silently does nothing when not started by systemd.
#[cfg(target_os = "linux")]
pub fn notify(state: &str) {
    use std::os::{
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixDatagram},
    };

    let Some(path) = std::env::var_os("NOTIFY_SOCKET").filter(|p| !p.is_empty()) else {
        return;
    };
    let path = path.to_string_lossy().into_owned();
    let Ok(socket) = UnixDatagram::unbound() else {
        return;
    };
    // a leading '@' denotes an abstract socket
    let addr = match path.strip_prefix('@') {
        Some(name) => SocketAddr::from_abstract_name(name.as_bytes()),
        None => SocketAddr::from_pathname(&path),
    };
    if let Ok(addr) = addr {
        let _ = socket.send_to_addr(state.as_bytes(), &addr);
    }
}

#[cfg(not(target_os = "linux"))]
pub fn notify(_state: &str) {}

/// Watchdog timeout configured via `WatchdogSec=`, if any.
pub fn watchdog_interval() -> Option<Duration> {
    let usec: u64 = std::env::var("WATCHDOG_USEC").ok()?.parse().ok()?;
    (usec > 0).then(|| Duration::from_micros(usec))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notify_reaches_socket() {
        use std::os::unix::net::UnixDatagram;
        let path = std::env::temp_dir().join(format!("imapfetch-notify-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let server = UnixDatagram::bind(&path).unwrap();
        // SAFETY: only this test touches NOTIFY_SOCKET
        unsafe { std::env::set_var("NOTIFY_SOCKET", &path) };
        notify("WATCHDOG=1");
        let mut buf = [0u8; 32];
        let n = server.recv(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"WATCHDOG=1");
        let _ = std::fs::remove_file(&path);
    }
}
