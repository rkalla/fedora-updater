//! Native `systemd-logind` (`org.freedesktop.login1.Manager`) D-Bus integration.
//!
//! Queries `CanReboot()` and `ListInhibitors()` to detect active shutdown block
//! inhibitors before invoking `Reboot(true)`, while falling back cleanly when
//! `org.freedesktop.login1` is unavailable.

use std::fmt;
use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use serde::Deserialize;
use zbus::blocking::fdo::DBusProxy;
use zbus::blocking::{Connection, Proxy};
use zbus::export::futures_core::Stream;
use zbus::fdo::{DBusProxy as AsyncDBusProxy, PropertiesProxy as AsyncPropertiesProxy};

use super::NativeOutcome;

pub const LOGIND_DEST: &str = "org.freedesktop.login1";
pub const LOGIND_PATH: &str = "/org/freedesktop/login1";
pub const LOGIND_IFACE: &str = "org.freedesktop.login1.Manager";
pub const BLOCK_INHIBITED_PROP: &str = "BlockInhibited";

/// Refresh cadence used ONLY while at least one shutdown block inhibitor is
/// active (`blockers` non-empty): because `BlockInhibited` is a set of operation
/// names, it won't re-emit when blockers change from 1 -> 2 or 2 -> 1, while
/// still firing instantaneously when the last blocker clears (and using zero
/// timers whenever unblocked).
pub const ACTIVE_BLOCKER_REFRESH_INTERVAL: Duration = Duration::from_millis(1500);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CanRebootStatus {
    Yes,
    Challenge,
    No,
    Na,
    Other(String),
}

impl CanRebootStatus {
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "yes" => Self::Yes,
            "challenge" => Self::Challenge,
            "no" => Self::No,
            "na" => Self::Na,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::Yes | Self::Challenge)
    }
}

impl fmt::Display for CanRebootStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Yes => f.write_str("yes"),
            Self::Challenge => f.write_str("challenge"),
            Self::No => f.write_str("no"),
            Self::Na => f.write_str("na"),
            Self::Other(s) => f.write_str(s),
        }
    }
}

/// Active inhibitor entry returned by `org.freedesktop.login1.Manager.ListInhibitors`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ShutdownInhibitor {
    pub what: String,
    pub who: String,
    pub why: String,
    pub mode: String,
    #[serde(default)]
    pub uid: u32,
    #[serde(default)]
    pub pid: u32,
}

impl ShutdownInhibitor {
    pub fn from_tuple(raw: (String, String, String, String, u32, u32)) -> Self {
        Self {
            what: raw.0,
            who: raw.1,
            why: raw.2,
            mode: raw.3,
            uid: raw.4,
            pid: raw.5,
        }
    }

    /// True only when this entry actively blocks `shutdown` (ignoring `delay`
    /// locks and `sleep`/`handle-*-key` locks).
    pub fn blocks_shutdown(&self) -> bool {
        self.mode.trim().eq_ignore_ascii_case("block")
            && self
                .what
                .split(':')
                .any(|tok| tok.trim().eq_ignore_ascii_case("shutdown"))
    }
}

/// Result of pre-flight reboot capability + shutdown inhibitor checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebootPreflight {
    pub can_reboot: CanRebootStatus,
    pub blockers: Vec<ShutdownInhibitor>,
}

impl RebootPreflight {
    pub fn from_raw(can_reboot: &str, inhibitors: Vec<ShutdownInhibitor>) -> Self {
        let can_reboot = CanRebootStatus::parse(can_reboot);
        let blockers = inhibitors
            .into_iter()
            .filter(ShutdownInhibitor::blocks_shutdown)
            .collect();
        Self {
            can_reboot,
            blockers,
        }
    }

    /// Non-transient explanation when `CanReboot()` is not allowed (`no`, `na`, etc.).
    pub fn disallowed_detail(&self) -> Option<String> {
        if self.can_reboot.is_allowed() {
            return None;
        }
        Some(match &self.can_reboot {
            CanRebootStatus::Na => {
                "System restart is not supported in this environment (logind returned \"na\")."
                    .to_string()
            }
            other => format!(
                "System restart is currently not permitted (logind CanReboot returned \"{other}\")."
            ),
        })
    }

    /// Actionable explanation when reboot is currently blocked or disallowed.
    pub fn blocking_detail(&self) -> Option<String> {
        if self.can_reboot == CanRebootStatus::Na {
            return self.disallowed_detail();
        }

        if !self.blockers.is_empty() {
            if self.blockers.len() == 1 {
                let desc = format_blocker(&self.blockers[0]);
                return Some(format!(
                    "Restart is currently blocked by {desc}. Wait for it to finish, then try again."
                ));
            }

            let summary: Vec<String> = self.blockers.iter().map(format_blocker).collect();
            return Some(format!(
                "Restart is currently blocked by: {}. Wait for them to finish, then try again.",
                summary.join("; ")
            ));
        }

        self.disallowed_detail()
    }
}

/// Concise human-readable description of a single inhibitor (`who (why)` or `who`).
pub fn format_blocker(blocker: &ShutdownInhibitor) -> String {
    let who = display_who(&blocker.who);
    let why = blocker.why.trim();
    if why.is_empty() {
        who.to_string()
    } else {
        format!("{who} ({why})")
    }
}

/// Snapshot emitted by the live `systemd-logind` reboot readiness watcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RebootProbe {
    Preflight(RebootPreflight),
    Unavailable(String),
}

/// True when a `org.freedesktop.DBus.Properties.PropertiesChanged` signal
/// touches `org.freedesktop.login1.Manager.BlockInhibited`.
pub fn properties_changed_touches_block_inhibited<'a>(
    interface_name: &str,
    changed_keys: impl IntoIterator<Item = &'a str>,
    invalidated_keys: impl IntoIterator<Item = &'a str>,
) -> bool {
    if interface_name != LOGIND_IFACE {
        return false;
    }
    changed_keys.into_iter().any(|k| k == BLOCK_INHIBITED_PROP)
        || invalidated_keys
            .into_iter()
            .any(|k| k == BLOCK_INHIBITED_PROP)
}

fn display_who(who: &str) -> &str {
    let trimmed = who.trim();
    if trimmed.is_empty() {
        "another process"
    } else {
        trimmed
    }
}

/// Classify `zbus` errors that indicate the target daemon or system D-Bus is absent.
pub(crate) fn is_dbus_unavailable(err: &zbus::Error) -> bool {
    match err {
        zbus::Error::InterfaceNotFound | zbus::Error::InputOutput(_) => true,
        zbus::Error::MethodError(name, _, _) => {
            let s = name.as_str();
            s == "org.freedesktop.DBus.Error.ServiceUnknown"
                || s == "org.freedesktop.DBus.Error.NameHasNoOwner"
                || s == "org.freedesktop.DBus.Error.UnknownObject"
                || s == "org.freedesktop.DBus.Error.UnknownInterface"
                || s == "org.freedesktop.DBus.Error.UnknownMethod"
                || s.starts_with("org.freedesktop.DBus.Error.Spawn.")
        }
        other => {
            let msg = other.to_string().to_ascii_lowercase();
            msg.contains("no such file or directory")
                || msg.contains("connection refused")
                || msg.contains("dbus_system_bus_address")
                || msg.contains("serviceunknown")
                || msg.contains("namehasnoowner")
        }
    }
}

fn open_logind_proxy() -> Result<Proxy<'static>, NativeOutcome<()>> {
    let conn = Connection::system().map_err(|e| {
        if is_dbus_unavailable(&e) {
            NativeOutcome::Unavailable(e.to_string())
        } else {
            NativeOutcome::Handled(Err(format!("Could not connect to system D-Bus: {e}")))
        }
    })?;

    // Check whether org.freedesktop.login1 exists on the bus (owned or activatable).
    if let Ok(dbus) = DBusProxy::new(&conn) {
        let owned = zbus::names::BusName::try_from(LOGIND_DEST)
            .ok()
            .and_then(|n| dbus.name_has_owner(n).ok())
            .unwrap_or(false);
        if !owned {
            let activatable = dbus
                .list_activatable_names()
                .map(|names| names.iter().any(|n| n.as_str() == LOGIND_DEST))
                .unwrap_or(false);
            if !activatable {
                return Err(NativeOutcome::Unavailable(
                    "org.freedesktop.login1 is not available on system D-Bus".into(),
                ));
            }
        }
    }

    Proxy::new(&conn, LOGIND_DEST, LOGIND_PATH, LOGIND_IFACE)
        .map_err(|e| NativeOutcome::Unavailable(e.to_string()))
}

/// Query `org.freedesktop.login1.Manager` `CanReboot()` and `ListInhibitors()`.
pub fn query_reboot_preflight() -> NativeOutcome<RebootPreflight> {
    let proxy = match open_logind_proxy() {
        Ok(p) => p,
        Err(NativeOutcome::Unavailable(reason)) => return NativeOutcome::Unavailable(reason),
        Err(NativeOutcome::Handled(Err(e))) => return NativeOutcome::Handled(Err(e)),
        Err(NativeOutcome::Handled(Ok(()))) => unreachable!(),
    };

    let can_reboot: String = match proxy.call("CanReboot", &()) {
        Ok(val) => val,
        Err(e) if is_dbus_unavailable(&e) => return NativeOutcome::Unavailable(e.to_string()),
        Err(e) => {
            return NativeOutcome::Handled(Err(format!("logind CanReboot failed: {e}")));
        }
    };

    let raw_inhibitors: Vec<(String, String, String, String, u32, u32)> =
        match proxy.call("ListInhibitors", &()) {
            Ok(list) => list,
            Err(e) if is_dbus_unavailable(&e) => return NativeOutcome::Unavailable(e.to_string()),
            Err(e) => {
                return NativeOutcome::Handled(Err(format!("logind ListInhibitors failed: {e}")));
            }
        };

    let inhibitors = raw_inhibitors
        .into_iter()
        .map(ShutdownInhibitor::from_tuple)
        .collect();
    NativeOutcome::Handled(Ok(RebootPreflight::from_raw(&can_reboot, inhibitors)))
}

/// Run pre-flight checks and invoke `org.freedesktop.login1.Manager.Reboot(true)`.
pub fn request_reboot_interactive(on_line: &mut dyn FnMut(String)) -> NativeOutcome<()> {
    let proxy = match open_logind_proxy() {
        Ok(p) => p,
        Err(out) => return out,
    };

    let can_reboot: String = match proxy.call("CanReboot", &()) {
        Ok(val) => val,
        Err(e) if is_dbus_unavailable(&e) => return NativeOutcome::Unavailable(e.to_string()),
        Err(e) => {
            return NativeOutcome::Handled(Err(format!("logind CanReboot failed: {e}")));
        }
    };

    let raw_inhibitors: Vec<(String, String, String, String, u32, u32)> =
        match proxy.call("ListInhibitors", &()) {
            Ok(list) => list,
            Err(e) if is_dbus_unavailable(&e) => return NativeOutcome::Unavailable(e.to_string()),
            Err(e) => {
                return NativeOutcome::Handled(Err(format!("logind ListInhibitors failed: {e}")));
            }
        };

    let inhibitors: Vec<ShutdownInhibitor> = raw_inhibitors
        .into_iter()
        .map(ShutdownInhibitor::from_tuple)
        .collect();
    let preflight = RebootPreflight::from_raw(&can_reboot, inhibitors);
    on_line(format!(
        "logind CanReboot={can_reboot}, shutdown blockers={}",
        preflight.blockers.len()
    ));

    if let Some(detail) = preflight.blocking_detail() {
        on_line(detail.clone());
        return NativeOutcome::Handled(Err(detail));
    }

    on_line("Requesting interactive system restart via systemd-logind…".into());
    match proxy.call::<_, _, ()>("Reboot", &(true,)) {
        Ok(()) => NativeOutcome::Handled(Ok(())),
        Err(e) if is_dbus_unavailable(&e) => NativeOutcome::Unavailable(e.to_string()),
        Err(e) => {
            let msg = e.to_string();
            on_line(format!("logind Reboot failed: {msg}"));
            let mapped = if msg.to_ascii_lowercase().contains("inhibitor") {
                crate::orchestrator::reboot_failure_detail(&msg, 1)
            } else {
                msg
            };
            NativeOutcome::Handled(Err(mapped))
        }
    }
}

/// Query `OnExternalPower` property on `org.freedesktop.login1.Manager` if available.
pub fn query_on_external_power() -> Option<bool> {
    let proxy = open_logind_proxy().ok()?;
    proxy.get_property::<bool>("OnExternalPower").ok()
}

/// Cancellation handle for a running `systemd-logind` reboot readiness watcher.
/// Dropping the handle automatically tears down the background watcher thread.
#[derive(Debug)]
pub struct RebootWatcherHandle {
    cancelled: Arc<AtomicBool>,
    cancel_tx: async_channel::Sender<()>,
}

impl RebootWatcherHandle {
    pub fn stop(&self) {
        self.cancelled.store(true, Ordering::Release);
        let _ = self.cancel_tx.try_send(());
        self.cancel_tx.close();
    }

    pub fn is_stopped(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

impl Drop for RebootWatcherHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WatcherWake {
    Cancelled,
    Signal,
    MultiBlockerTick,
    StreamClosed,
}

async fn query_preflight_async(proxy: &zbus::Proxy<'_>) -> RebootProbe {
    let can_reboot: String = match proxy.call("CanReboot", &()).await {
        Ok(val) => val,
        Err(e) => return RebootProbe::Unavailable(format!("logind CanReboot failed: {e}")),
    };

    let raw_inhibitors: Vec<(String, String, String, String, u32, u32)> =
        match proxy.call("ListInhibitors", &()).await {
            Ok(list) => list,
            Err(e) => {
                return RebootProbe::Unavailable(format!("logind ListInhibitors failed: {e}"));
            }
        };

    let inhibitors = raw_inhibitors
        .into_iter()
        .map(ShutdownInhibitor::from_tuple)
        .collect();
    RebootProbe::Preflight(RebootPreflight::from_raw(&can_reboot, inhibitors))
}

async fn run_reboot_watcher_async(
    probe_tx: async_channel::Sender<RebootProbe>,
    cancel_rx: async_channel::Receiver<()>,
    cancelled: Arc<AtomicBool>,
) {
    let conn = match zbus::Connection::system().await {
        Ok(c) => c,
        Err(e) => {
            let _ = probe_tx
                .send(RebootProbe::Unavailable(format!(
                    "System D-Bus unavailable: {e}"
                )))
                .await;
            return;
        }
    };

    if let Ok(dbus) = AsyncDBusProxy::new(&conn).await {
        let owned = zbus::names::BusName::try_from(LOGIND_DEST)
            .ok()
            .map(|n| dbus.name_has_owner(n));
        let is_owned = match owned {
            Some(fut) => fut.await.unwrap_or(false),
            None => false,
        };
        if !is_owned {
            let activatable = dbus
                .list_activatable_names()
                .await
                .map(|names| names.iter().any(|n| n.as_str() == LOGIND_DEST))
                .unwrap_or(false);
            if !activatable {
                let _ = probe_tx
                    .send(RebootProbe::Unavailable(
                        "org.freedesktop.login1 is not available on system D-Bus".into(),
                    ))
                    .await;
                return;
            }
        }
    }

    let logind_proxy = match zbus::Proxy::new(&conn, LOGIND_DEST, LOGIND_PATH, LOGIND_IFACE).await {
        Ok(p) => p,
        Err(e) => {
            let _ = probe_tx
                .send(RebootProbe::Unavailable(format!(
                    "Could not create logind proxy: {e}"
                )))
                .await;
            return;
        }
    };

    let props_proxy = match AsyncPropertiesProxy::builder(&conn)
        .destination(LOGIND_DEST)
        .and_then(|b| b.path(LOGIND_PATH))
    {
        Ok(builder) => match builder.build().await {
            Ok(p) => p,
            Err(e) => {
                let _ = probe_tx
                    .send(RebootProbe::Unavailable(format!(
                        "Could not create logind Properties proxy: {e}"
                    )))
                    .await;
                return;
            }
        },
        Err(e) => {
            let _ = probe_tx
                .send(RebootProbe::Unavailable(format!(
                    "Invalid logind Properties target: {e}"
                )))
                .await;
            return;
        }
    };

    // Subscribe BEFORE the initial CanReboot()/ListInhibitors() probe so no
    // lock transition between the initial query and signal subscription can be missed.
    let mut props_stream = match props_proxy.receive_properties_changed().await {
        Ok(s) => s,
        Err(e) => {
            let _ = probe_tx
                .send(RebootProbe::Unavailable(format!(
                    "Could not subscribe to logind PropertiesChanged: {e}"
                )))
                .await;
            return;
        }
    };

    let mut last_sent: Option<RebootProbe> = None;

    loop {
        if cancelled.load(Ordering::Acquire) {
            break;
        }

        let probe = query_preflight_async(&logind_proxy).await;
        if cancelled.load(Ordering::Acquire) {
            break;
        }

        let blocker_count = match &probe {
            RebootProbe::Preflight(pf) => pf.blockers.len(),
            RebootProbe::Unavailable(_) => 0,
        };
        let is_unavailable = matches!(probe, RebootProbe::Unavailable(_));

        if last_sent.as_ref() != Some(&probe) {
            if probe_tx.send(probe.clone()).await.is_err() {
                break;
            }
            last_sent = Some(probe);
        }

        if is_unavailable {
            break;
        }

        let mut cancel_fut = Box::pin(cancel_rx.recv());
        let mut timer_fut: Option<Pin<Box<dyn Future<Output = ()>>>> = if blocker_count > 0 {
            Some(Box::pin(glib::timeout_future(
                ACTIVE_BLOCKER_REFRESH_INTERVAL,
            )))
        } else {
            None
        };

        let wake = poll_fn(|cx| {
            if cancelled.load(Ordering::Acquire) {
                return Poll::Ready(WatcherWake::Cancelled);
            }
            if cancel_fut.as_mut().poll(cx).is_ready() {
                return Poll::Ready(WatcherWake::Cancelled);
            }

            loop {
                match Pin::new(&mut props_stream).poll_next(cx) {
                    Poll::Ready(Some(sig)) => {
                        if let Ok(args) = sig.args() {
                            let changed = args.changed_properties();
                            let invalidated = args.invalidated_properties();
                            if properties_changed_touches_block_inhibited(
                                args.interface_name.as_str(),
                                changed.keys().copied(),
                                invalidated.iter().copied(),
                            ) {
                                return Poll::Ready(WatcherWake::Signal);
                            }
                        }
                    }
                    Poll::Ready(None) => return Poll::Ready(WatcherWake::StreamClosed),
                    Poll::Pending => break,
                }
            }

            if let Some(ref mut timer) = timer_fut {
                if timer.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(WatcherWake::MultiBlockerTick);
                }
            }

            Poll::Pending
        })
        .await;

        match wake {
            WatcherWake::Cancelled | WatcherWake::StreamClosed => break,
            WatcherWake::Signal | WatcherWake::MultiBlockerTick => {}
        }
    }
}

/// Spawn a cancellable background `systemd-logind` watcher on a private
/// `glib::MainContext` thread (zero `tokio`). Emits the initial pre-flight
/// snapshot immediately, then re-queries on `BlockInhibited` `PropertiesChanged`
/// signals (plus a light refresh tick only while at least one blocker is active;
/// zero timers when unblocked).
pub fn spawn_reboot_watcher(probe_tx: async_channel::Sender<RebootProbe>) -> RebootWatcherHandle {
    let cancelled = Arc::new(AtomicBool::new(false));
    let (cancel_tx, cancel_rx) = async_channel::bounded::<()>(1);
    let cancelled_bg = cancelled.clone();
    std::thread::spawn(move || {
        let ctx = glib::MainContext::new();
        let _ = ctx.with_thread_default(|| {
            ctx.block_on(run_reboot_watcher_async(probe_tx, cancel_rx, cancelled_bg));
        });
    });
    RebootWatcherHandle {
        cancelled,
        cancel_tx,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_reboot_status_parses_all_variants() {
        assert_eq!(CanRebootStatus::parse("yes"), CanRebootStatus::Yes);
        assert!(CanRebootStatus::parse("yes").is_allowed());
        assert_eq!(
            CanRebootStatus::parse("challenge"),
            CanRebootStatus::Challenge
        );
        assert!(CanRebootStatus::parse("challenge").is_allowed());
        assert_eq!(CanRebootStatus::parse("no"), CanRebootStatus::No);
        assert!(!CanRebootStatus::parse("no").is_allowed());
        assert_eq!(CanRebootStatus::parse("na"), CanRebootStatus::Na);
        assert!(!CanRebootStatus::parse("na").is_allowed());
        assert_eq!(
            CanRebootStatus::parse(" custom "),
            CanRebootStatus::Other("custom".into())
        );
        assert!(!CanRebootStatus::parse("custom").is_allowed());
    }

    #[test]
    fn inhibitor_filtering_matches_only_shutdown_blockers() {
        let delay = ShutdownInhibitor {
            what: "shutdown:sleep".into(),
            who: "GNOME Shell".into(),
            why: "Cleanup".into(),
            mode: "delay".into(),
            uid: 1000,
            pid: 100,
        };
        assert!(!delay.blocks_shutdown());

        let power_key = ShutdownInhibitor {
            what: "handle-power-key:handle-lid-switch".into(),
            who: "GNOME Shell".into(),
            why: "GNOME handles keys".into(),
            mode: "block".into(),
            uid: 1000,
            pid: 101,
        };
        assert!(!power_key.blocks_shutdown());

        let fw_blocker = ShutdownInhibitor {
            what: "shutdown".into(),
            who: "dnf-automatic".into(),
            why: "RPM transaction in progress".into(),
            mode: "block".into(),
            uid: 0,
            pid: 200,
        };
        assert!(fw_blocker.blocks_shutdown());

        let multi_blocker = ShutdownInhibitor {
            what: "shutdown:sleep".into(),
            who: "fwupd".into(),
            why: "Flashing UEFI firmware".into(),
            mode: "block".into(),
            uid: 0,
            pid: 201,
        };
        assert!(multi_blocker.blocks_shutdown());

        let preflight = RebootPreflight::from_raw(
            "yes",
            vec![delay, power_key, fw_blocker.clone(), multi_blocker],
        );
        assert_eq!(preflight.blockers.len(), 2);
        let detail = preflight.blocking_detail().expect("blockers present");
        assert!(detail.contains("dnf-automatic"), "{detail}");
        assert!(detail.contains("RPM transaction in progress"), "{detail}");
        assert!(detail.contains("fwupd"), "{detail}");
        assert!(detail.contains("Flashing UEFI firmware"), "{detail}");
    }

    #[test]
    fn preflight_blocking_detail_covers_allowed_denied_and_single_blocker() {
        let ok = RebootPreflight::from_raw("yes", Vec::new());
        assert_eq!(ok.blocking_detail(), None);

        let denied = RebootPreflight::from_raw("no", Vec::new());
        let detail = denied.blocking_detail().expect("denied detail");
        assert!(detail.contains("not permitted"), "{detail}");

        let na = RebootPreflight::from_raw("na", Vec::new());
        let detail = na.blocking_detail().expect("na detail");
        assert!(detail.contains("not supported"), "{detail}");

        let one = RebootPreflight::from_raw(
            "yes",
            vec![ShutdownInhibitor {
                what: "shutdown".into(),
                who: "Steam".into(),
                why: "Finishing cloud sync".into(),
                mode: "block".into(),
                uid: 1000,
                pid: 42,
            }],
        );
        let detail = one.blocking_detail().expect("single blocker");
        assert!(detail.contains("Steam"), "{detail}");
        assert!(detail.contains("Finishing cloud sync"), "{detail}");
        assert!(detail.contains("try again"), "{detail}");

        // Polkit `reboot-ignore-inhibit` can make CanReboot return "no" while an
        // inhibitor is active; blocking_detail should still name the active blocker,
        // whereas "na" remains non-transiently unsupported.
        let akmods = ShutdownInhibitor {
            what: "idle:sleep:shutdown".into(),
            who: "akmods".into(),
            why: "Akmods Transaction running".into(),
            mode: "block".into(),
            uid: 0,
            pid: 77,
        };
        let polkit_no_with_blocker = RebootPreflight::from_raw("no", vec![akmods.clone()]);
        let detail = polkit_no_with_blocker
            .blocking_detail()
            .expect("blocker detail");
        assert!(detail.contains("akmods"), "{detail}");
        assert!(!detail.contains("not permitted"), "{detail}");

        let na_with_blocker = RebootPreflight::from_raw("na", vec![akmods]);
        let detail = na_with_blocker.blocking_detail().expect("na detail");
        assert!(detail.contains("not supported"), "{detail}");
    }

    #[test]
    fn format_blocker_handles_who_and_why_combinations() {
        let full = ShutdownInhibitor {
            what: "idle:sleep:shutdown".into(),
            who: "akmods".into(),
            why: "Akmods Transaction running".into(),
            mode: "block".into(),
            uid: 0,
            pid: 123,
        };
        assert_eq!(format_blocker(&full), "akmods (Akmods Transaction running)");

        let no_why = ShutdownInhibitor {
            why: "   ".into(),
            ..full.clone()
        };
        assert_eq!(format_blocker(&no_why), "akmods");

        let no_who = ShutdownInhibitor {
            who: "".into(),
            why: "Busy".into(),
            ..full
        };
        assert_eq!(format_blocker(&no_who), "another process (Busy)");
    }

    #[test]
    fn properties_changed_filter_matches_only_logind_block_inhibited() {
        assert!(properties_changed_touches_block_inhibited(
            LOGIND_IFACE,
            ["BlockInhibited"],
            []
        ));
        assert!(properties_changed_touches_block_inhibited(
            LOGIND_IFACE,
            [],
            ["BlockInhibited"]
        ));
        assert!(!properties_changed_touches_block_inhibited(
            LOGIND_IFACE,
            ["DelayInhibited", "IdleHint"],
            []
        ));
        assert!(!properties_changed_touches_block_inhibited(
            "org.freedesktop.login1.Session",
            ["BlockInhibited"],
            []
        ));
    }

    #[test]
    fn watcher_handle_stop_marks_cancelled_and_closes_channel() {
        let (tx, rx) = async_channel::bounded::<()>(1);
        let handle = RebootWatcherHandle {
            cancelled: Arc::new(AtomicBool::new(false)),
            cancel_tx: tx,
        };
        assert!(!handle.is_stopped());
        handle.stop();
        assert!(handle.is_stopped());
        assert!(rx.try_recv().is_ok());
        assert!(rx.is_closed());
    }

    #[test]
    #[ignore = "probes live system org.freedesktop.login1 on host"]
    fn live_logind_preflight_probe() {
        let out = query_reboot_preflight();
        match out {
            NativeOutcome::Handled(Ok(pf)) => {
                assert!(matches!(
                    pf.can_reboot,
                    CanRebootStatus::Yes
                        | CanRebootStatus::Challenge
                        | CanRebootStatus::No
                        | CanRebootStatus::Na
                ));
            }
            NativeOutcome::Handled(Err(e)) => panic!("live logind error: {e}"),
            NativeOutcome::Unavailable(e) => panic!("live logind unavailable: {e}"),
        }
    }

    #[test]
    #[ignore = "probes live system org.freedesktop.login1 with systemd-inhibit on host"]
    fn live_logind_watcher_observes_acquire_multi_and_release() {
        use std::process::Command;
        use std::time::Instant;

        let (tx, rx) = async_channel::bounded::<RebootProbe>(16);
        let handle = spawn_reboot_watcher(tx);

        // 1) Initial probe arrives promptly.
        let initial = rx
            .recv_blocking()
            .expect("initial live logind probe should arrive");
        assert!(
            matches!(initial, RebootProbe::Preflight(_)),
            "expected live logind preflight, got {initial:?}"
        );

        // 2) Acquire two shutdown block locks -> watcher detects acquire via PropertiesChanged.
        let mut child1 = Command::new("systemd-inhibit")
            .args([
                "--mode=block",
                "--what=shutdown",
                "--who=fedora-updater-test-1",
                "--why=Test blocker one",
                "sleep",
                "10",
            ])
            .spawn()
            .expect("spawn systemd-inhibit 1");

        let recv_until =
            |pred: &dyn Fn(&RebootPreflight) -> bool, timeout: Duration| -> RebootPreflight {
                let deadline = Instant::now() + timeout;
                loop {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    assert!(
                        !remaining.is_zero(),
                        "timed out waiting for expected live logind probe"
                    );
                    let ctx = glib::MainContext::new();
                    let res = ctx.with_thread_default(|| {
                        ctx.block_on(async {
                            let mut recv_fut = Box::pin(rx.recv());
                            let mut timer = Box::pin(glib::timeout_future(remaining));
                            poll_fn(|cx| {
                                if let Poll::Ready(v) = recv_fut.as_mut().poll(cx) {
                                    return Poll::Ready(Some(v));
                                }
                                if timer.as_mut().poll(cx).is_ready() {
                                    return Poll::Ready(None);
                                }
                                Poll::Pending
                            })
                            .await
                        })
                    });
                    let probe = res
                        .expect("thread-default context")
                        .expect("timed out waiting for probe")
                        .expect("watcher channel closed");
                    if let RebootProbe::Preflight(pf) = probe {
                        if pred(&pf) {
                            return pf;
                        }
                    }
                }
            };

        let pf1 = recv_until(
            &|pf| pf.blockers.iter().any(|b| b.who == "fedora-updater-test-1"),
            Duration::from_secs(2),
        );
        assert!(pf1.blockers.iter().any(|b| b.why == "Test blocker one"));

        // 3) Spawn a second blocker, then kill the first to verify multi-blocker refresh updates list.
        let mut child2 = Command::new("systemd-inhibit")
            .args([
                "--mode=block",
                "--what=shutdown",
                "--who=fedora-updater-test-2",
                "--why=Test blocker two",
                "sleep",
                "10",
            ])
            .spawn()
            .expect("spawn systemd-inhibit 2");

        // Wait briefly so child2 acquires its lock, then kill child1.
        std::thread::sleep(Duration::from_millis(250));
        let _ = child1.kill();
        let _ = child1.wait();

        // Active-blocker refresh should update the live blocker list to show child2 (and no longer child1).
        let pf2 = recv_until(
            &|pf| {
                !pf.blockers.iter().any(|b| b.who == "fedora-updater-test-1")
                    && pf.blockers.iter().any(|b| b.who == "fedora-updater-test-2")
            },
            Duration::from_secs(3),
        );
        assert!(pf2.blockers.iter().any(|b| b.why == "Test blocker two"));

        // Killing the last blocker clears instantaneously via BlockInhibited PropertiesChanged.
        let t_kill = Instant::now();
        let _ = child2.kill();
        let _ = child2.wait();

        let cleared = recv_until(
            &|pf| {
                !pf.blockers
                    .iter()
                    .any(|b| b.who == "fedora-updater-test-1" || b.who == "fedora-updater-test-2")
            },
            Duration::from_secs(2),
        );
        let clear_elapsed = t_kill.elapsed();
        assert!(
            clear_elapsed < Duration::from_millis(750),
            "release should be event-driven via PropertiesChanged, took {clear_elapsed:?}"
        );
        assert!(cleared.can_reboot.is_allowed());

        handle.stop();
        assert!(handle.is_stopped());
    }
}
