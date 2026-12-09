use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::Path;

use crate::desktop::DesktopEnvironment;
use crate::monitors::Monitor;

pub type ListMonitors = fn() -> anyhow::Result<Vec<Monitor>>;

/// Extra polls that still query the compositor after a hardware change. The kernel
/// reports a hot-plugged monitor before KWin has finished configuring it, so a single
/// query made right away could record an incomplete list and never look again.
const SETTLE_POLLS: u8 = 2;

/// Answers "did the connected monitors change?" without spawning a `kscreen-doctor`
/// subprocess on every check: under KDE it first compares the kernel's own connector
/// state, and only runs the real listing when that changed.
///
/// The kernel doesn't know how monitors are *arranged*, so callers that depend on
/// position must use `list_now` right before relying on it.
pub struct MonitorPoller {
    list: ListMonitors,
    fingerprint: fn() -> Option<String>,
    last_fingerprint: Option<String>,
    settle_polls_left: u8,
}

impl MonitorPoller {
    /// Only KDE is gated by hardware state. GNOME's listing is already free, and XFCE's
    /// comes from xfconf properties, which appear without any hardware change.
    pub fn new(env: Option<DesktopEnvironment>, list: ListMonitors) -> Self {
        match env {
            Some(DesktopEnvironment::Kde) => {
                Self::with_fingerprint(list, || drm_fingerprint(Path::new("/sys/class/drm")))
            }
            _ => Self::with_fingerprint(list, || None),
        }
    }

    /// `fingerprint` returning `None` means "unknown", which always queries.
    pub fn with_fingerprint(list: ListMonitors, fingerprint: fn() -> Option<String>) -> Self {
        MonitorPoller { list, fingerprint, last_fingerprint: None, settle_polls_left: 0 }
    }

    /// Queries the connected monitors unconditionally.
    pub fn list_now(&self) -> anyhow::Result<Vec<Monitor>> {
        (self.list)()
    }

    /// Queries the connected monitors only if they may have changed since the last
    /// poll; `None` means there is nothing new to look at.
    pub fn poll(&mut self) -> Option<anyhow::Result<Vec<Monitor>>> {
        let current = (self.fingerprint)();
        if current.is_none() || current != self.last_fingerprint {
            self.last_fingerprint = current;
            self.settle_polls_left = SETTLE_POLLS;
        } else if self.settle_polls_left > 0 {
            self.settle_polls_left -= 1;
        } else {
            return None;
        }

        let result = self.list_now();
        // A failed or empty listing (e.g. the compositor is still starting) is not an
        // answer worth settling on.
        if !matches!(&result, Ok(monitors) if !monitors.is_empty()) {
            self.settle_polls_left = SETTLE_POLLS;
        }
        Some(result)
    }
}

/// Summarizes every connector under `root` (`/sys/class/drm`): whether something is
/// plugged in, whether it's enabled, and which display it is (EDID, so swapping one
/// monitor for another on the same port between two polls is noticed). `None` if there
/// are no readable connectors, e.g. inside some virtual machines.
fn drm_fingerprint(root: &Path) -> Option<String> {
    let mut connectors: Vec<String> = std::fs::read_dir(root)
        .ok()?
        .filter_map(|entry| {
            let dir = entry.ok()?.path();
            let status = std::fs::read_to_string(dir.join("status")).ok()?;
            let enabled = std::fs::read_to_string(dir.join("enabled")).unwrap_or_default();
            let mut edid = DefaultHasher::new();
            std::fs::read(dir.join("edid")).unwrap_or_default().hash(&mut edid);
            let name = dir.file_name()?.to_string_lossy().into_owned();
            Some(format!("{name} {} {} {:x}", status.trim(), enabled.trim(), edid.finish()))
        })
        .collect();
    connectors.sort();
    (!connectors.is_empty()).then(|| connectors.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    // Thread-local because the poller takes plain `fn` pointers, and the test harness
    // runs each test on its own thread.
    thread_local! {
        static QUERIES: Cell<usize> = const { Cell::new(0) };
        static HARDWARE: RefCell<Option<String>> = const { RefCell::new(None) };
    }

    fn one_monitor() -> anyhow::Result<Vec<Monitor>> {
        QUERIES.set(QUERIES.get() + 1);
        Ok(vec![Monitor { uuid: "a".into(), connector: "DP-1".into(), is_primary: true, x: 0, y: 0 }])
    }

    fn no_monitors_yet() -> anyhow::Result<Vec<Monitor>> {
        QUERIES.set(QUERIES.get() + 1);
        Ok(vec![])
    }

    fn failing() -> anyhow::Result<Vec<Monitor>> {
        QUERIES.set(QUERIES.get() + 1);
        anyhow::bail!("kscreen-doctor unavailable")
    }

    fn hardware() -> Option<String> {
        HARDWARE.with_borrow(|h| h.clone())
    }

    fn set_hardware(value: &str) {
        HARDWARE.set(Some(value.to_string()));
    }

    fn poll_times(poller: &mut MonitorPoller, times: usize) -> usize {
        let before = QUERIES.get();
        for _ in 0..times {
            let _ = poller.poll();
        }
        QUERIES.get() - before
    }

    #[test]
    fn stops_querying_once_unchanged_hardware_has_settled() {
        set_hardware("DP-1 connected");
        let mut poller = MonitorPoller::with_fingerprint(one_monitor, hardware);
        assert_eq!(poll_times(&mut poller, 50), 1 + SETTLE_POLLS as usize);
        assert!(poller.poll().is_none());
    }

    #[test]
    fn a_hardware_change_queries_again_until_the_compositor_has_had_time_to_settle() {
        set_hardware("DP-1 connected");
        let mut poller = MonitorPoller::with_fingerprint(one_monitor, hardware);
        poll_times(&mut poller, 10);

        set_hardware("DP-1 connected, DP-2 connected");
        assert_eq!(poll_times(&mut poller, 10), 1 + SETTLE_POLLS as usize);
    }

    #[test]
    fn keeps_querying_while_the_listing_fails() {
        set_hardware("DP-1 connected");
        let mut poller = MonitorPoller::with_fingerprint(failing, hardware);
        assert_eq!(poll_times(&mut poller, 10), 10);
    }

    #[test]
    fn keeps_querying_while_the_compositor_reports_no_monitors() {
        set_hardware("DP-1 connected");
        let mut poller = MonitorPoller::with_fingerprint(no_monitors_yet, hardware);
        assert_eq!(poll_times(&mut poller, 10), 10);
    }

    #[test]
    fn always_queries_when_the_hardware_cannot_be_fingerprinted() {
        let mut poller = MonitorPoller::with_fingerprint(one_monitor, || None);
        assert_eq!(poll_times(&mut poller, 10), 10);
    }

    /// XFCE's monitor list comes from xfconf properties, which appear without any
    /// hardware change, so hardware must not gate its polling.
    #[test]
    fn xfce_is_never_gated_by_hardware() {
        let mut poller = MonitorPoller::new(Some(DesktopEnvironment::Xfce), one_monitor);
        assert_eq!(poll_times(&mut poller, 10), 10);
    }

    fn write_connector(root: &Path, name: &str, status: &str, enabled: &str, edid: &[u8]) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("status"), status).unwrap();
        std::fs::write(dir.join("enabled"), enabled).unwrap();
        std::fs::write(dir.join("edid"), edid).unwrap();
    }

    #[test]
    fn drm_fingerprint_is_stable_while_nothing_changes() {
        let dir = tempfile::tempdir().unwrap();
        write_connector(dir.path(), "card1-DP-1", "connected\n", "enabled\n", b"edid-a");
        assert!(drm_fingerprint(dir.path()).is_some());
        assert_eq!(drm_fingerprint(dir.path()), drm_fingerprint(dir.path()));
    }

    #[test]
    fn drm_fingerprint_changes_with_status_enabled_or_the_attached_display() {
        let dir = tempfile::tempdir().unwrap();
        let mut seen = std::collections::HashSet::new();
        for (status, enabled, edid) in [
            ("connected\n", "enabled\n", b"edid-a".as_slice()),
            ("connected\n", "disabled\n", b"edid-a"),
            ("connected\n", "enabled\n", b"edid-b"),
            ("disconnected\n", "disabled\n", b""),
        ] {
            write_connector(dir.path(), "card1-DP-1", status, enabled, edid);
            assert!(seen.insert(drm_fingerprint(dir.path())), "no change for {status:?} {enabled:?} {edid:?}");
        }
    }

    #[test]
    fn drm_fingerprint_is_none_without_any_connector() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("version"), "drm 1.1.0").unwrap();
        assert_eq!(drm_fingerprint(dir.path()), None);
        assert_eq!(drm_fingerprint(&dir.path().join("missing")), None);
    }
}
