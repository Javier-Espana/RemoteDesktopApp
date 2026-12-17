//! Wayland support through the RemoteDesktop + ScreenCast XDG portals.
//!
//! One portal session provides, together:
//! - a **virtual monitor** (ScreenCast source type `VIRTUAL`), i.e. a real extra
//!   screen in the compositor that windows can be dragged onto,
//! - the PipeWire stream of that monitor (video capture),
//! - pointer/keyboard injection mapped onto that monitor, with no uinput needed.

use anyhow::{anyhow, Context, Result};
use ashpd::desktop::remote_desktop::{
    Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions,
    StartOptions as RdStartOptions,
};
use ashpd::desktop::screencast::{
    CursorMode, Screencast, SelectSourcesOptions, SourceType,
};
use ashpd::desktop::Session;
use ashpd::desktop::PersistMode;
use screenextend_common::protocol::{InputEvent, MouseButton};
use std::os::fd::{AsRawFd, OwnedFd};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::{info, warn};

use ashpd::zbus;
use ashpd::zbus::zvariant::OwnedValue;

/// Where the virtual monitor sits inside the desktop (logical pixels).
#[derive(Debug, Clone, Copy)]
struct Layout {
    /// Top-left corner of the whole desktop (union of all monitors).
    desk_x: i32,
    desk_y: i32,
    /// Top-left corner of the virtual monitor.
    mon_x: i32,
    mon_y: i32,
}

/// Software pointer tracking. Mutter rejects `NotifyPointerMotionAbsolute` on
/// virtual-monitor streams ("Invalid position" for every coordinate), so the
/// pointer is driven with relative motion instead. The estimate is calibrated
/// by slamming the pointer into the desktop's top-left corner (a known point).
struct PointerState {
    est: (f64, f64),
    calibrated: bool,
    last_event: Instant,
}

/// Idle time after which the pointer is calibrated again (the host user may
/// have moved the physical mouse meanwhile).
const RECALIBRATE_AFTER: Duration = Duration::from_millis(1500);

type MonitorsRaw = Vec<(
    (String, String, String, String),
    Vec<(String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>)>,
    HashMap<String, OwnedValue>,
)>;
type LogicalRaw = Vec<(
    i32, i32, f64, u32, bool,
    Vec<(String, String, String, String)>,
    HashMap<String, OwnedValue>,
)>;

/// Read monitor positions from Mutter and find the virtual monitor.
async fn read_layout() -> Result<Layout> {
    let conn = zbus::Connection::session().await?;
    let reply = conn
        .call_method(
            Some("org.gnome.Mutter.DisplayConfig"),
            "/org/gnome/Mutter/DisplayConfig",
            Some("org.gnome.Mutter.DisplayConfig"),
            "GetCurrentState",
            &(),
        )
        .await?;
    let (_serial, _monitors, logical, _props): (u32, MonitorsRaw, LogicalRaw, HashMap<String, OwnedValue>) =
        reply.body().deserialize()?;

    let desk_x = logical.iter().map(|l| l.0).min().unwrap_or(0);
    let desk_y = logical.iter().map(|l| l.1).min().unwrap_or(0);
    // Virtual monitors created through ScreenCast are named "Meta-N"; if several
    // exist (stale sessions) the newest one is the last.
    let virt = logical
        .iter()
        .rev()
        .find(|l| l.5.iter().any(|m| m.0.starts_with("Meta-")))
        .ok_or_else(|| anyhow!("Virtual monitor not found in Mutter layout"))?;
    Ok(Layout { desk_x, desk_y, mon_x: virt.0, mon_y: virt.1 })
}

/// A running portal session: virtual monitor + PipeWire stream + input injection.
pub struct PortalSession {
    rd: RemoteDesktop,
    session: Session<RemoteDesktop>,
    _pw_fd: OwnedFd,
    node_id: u32,
    size: (i32, i32),
    layout: Option<Layout>,
    pointer: Mutex<PointerState>,
}

impl PortalSession {
    /// Ask the compositor for a virtual monitor and input control.
    ///
    /// GNOME shows a one-time confirmation dialog.
    pub async fn start(width: u32, height: u32) -> Result<Self> {
        let rd = RemoteDesktop::new().await.context("RemoteDesktop portal unavailable")?;
        let sc = Screencast::new().await.context("ScreenCast portal unavailable")?;

        let session = rd
            .create_session(Default::default())
            .await
            .context("Failed to create portal session")?;

        rd.select_devices(
            &session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                .set_persist_mode(PersistMode::DoNot),
        )
        .await?
        .response()?;

        sc.select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_sources(SourceType::VIRTUAL)
                .set_multiple(false)
                .set_cursor_mode(CursorMode::EMBEDDED),
        )
        .await?
        .response()
        .context("Compositor refused to create a virtual monitor")?;

        let started = rd
            .start(&session, None, RdStartOptions::default())
            .await?
            .response()
            .context("Portal session was cancelled or denied")?;

        let stream = started
            .streams()
            .first()
            .ok_or_else(|| anyhow!("Portal returned no stream"))?;
        let node_id = stream.pipe_wire_node_id();
        // The virtual monitor is created with the size negotiated by the capture
        // pipeline (see HostPipeline), so that is the size input must map onto.
        let reported = stream.size();
        let size = (width as i32, height as i32);

        let pw_fd = sc
            .open_pipe_wire_remote(&session, Default::default())
            .await
            .context("Failed to open PipeWire remote")?;

        info!(
            "Portal session ready: node={} size={}x{} (portal reported {:?})",
            node_id, size.0, size.1, reported
        );

        // The monitor may take a moment to appear in Mutter's layout.
        let mut layout = None;
        for _ in 0..10 {
            match read_layout().await {
                Ok(l) => {
                    layout = Some(l);
                    break;
                }
                Err(e) => {
                    warn!("Reading monitor layout: {:#}", e);
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        }
        info!("Virtual monitor layout: {:?}", layout);

        Ok(Self {
            rd,
            session,
            _pw_fd: pw_fd,
            node_id,
            size,
            layout,
            pointer: Mutex::new(PointerState {
                est: (0.0, 0.0),
                calibrated: false,
                last_event: Instant::now(),
            }),
        })
    }

    /// `fd=<n> path=<node>` properties for `pipewiresrc`.
    pub fn pipewiresrc_props(&self) -> String {
        format!("fd={} path={}", self._pw_fd.as_raw_fd(), self.node_id)
    }

    /// Size of the virtual monitor in logical pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.size.0.max(1) as u32, self.size.1.max(1) as u32)
    }

    /// Inject an event received from the peer. Keycodes are evdev codes;
    /// absolute pointer coordinates are normalized 0..=1.
    pub async fn inject(&self, ev: &InputEvent) -> Result<()> {
        let s = &self.session;
        match ev {
            InputEvent::MouseMove { dx, dy } => {
                self.rd.notify_pointer_motion(s, *dx, *dy, Default::default()).await?
            }
            InputEvent::MouseMoveAbsolute { x, y } => {
                let Some(layout) = self.layout else {
                    return Ok(());
                };
                let (w, h) = ((self.size.0 - 1).max(1) as f64, (self.size.1 - 1).max(1) as f64);
                let target = (
                    (layout.mon_x - layout.desk_x) as f64 + (x.clamp(0.0, 1.0) * w).round(),
                    (layout.mon_y - layout.desk_y) as f64 + (y.clamp(0.0, 1.0) * h).round(),
                );
                let (recalibrate, from) = {
                    let st = self.pointer.lock().unwrap();
                    (
                        !st.calibrated || st.last_event.elapsed() > RECALIBRATE_AFTER,
                        st.est,
                    )
                };
                let from = if recalibrate {
                    // Slam into the desktop's top-left corner: a known position.
                    self.rd
                        .notify_pointer_motion(s, -100_000.0, -100_000.0, Default::default())
                        .await?;
                    (0.0, 0.0)
                } else {
                    from
                };
                let (dx, dy) = (target.0 - from.0, target.1 - from.1);
                if dx != 0.0 || dy != 0.0 {
                    self.rd.notify_pointer_motion(s, dx, dy, Default::default()).await?;
                }
                let mut st = self.pointer.lock().unwrap();
                st.est = target;
                st.calibrated = true;
                st.last_event = Instant::now();
            }
            InputEvent::MouseButton { button, pressed } => {
                let code = match button {
                    MouseButton::Left => 0x110,
                    MouseButton::Right => 0x111,
                    MouseButton::Middle => 0x112,
                    MouseButton::Back => 0x113,
                    MouseButton::Forward => 0x114,
                };
                self.rd
                    .notify_pointer_button(s, code, key_state(*pressed), Default::default())
                    .await?
            }
            InputEvent::MouseScroll { dx, dy } => {
                if *dy != 0.0 {
                    let steps = if *dy > 0.0 { 1 } else { -1 };
                    self.rd
                        .notify_pointer_axis_discrete(s, Axis::Vertical, steps, Default::default())
                        .await?;
                }
                if *dx != 0.0 {
                    let steps = if *dx > 0.0 { 1 } else { -1 };
                    self.rd
                        .notify_pointer_axis_discrete(s, Axis::Horizontal, steps, Default::default())
                        .await?;
                }
            }
            InputEvent::Key { keycode, pressed } => {
                self.rd
                    .notify_keyboard_keycode(s, *keycode as i32, key_state(*pressed), Default::default())
                    .await?
            }
        }
        Ok(())
    }

    pub async fn close(&self) {
        if let Err(e) = self.session.close().await {
            warn!("Failed to close portal session: {}", e);
        }
    }
}

fn key_state(pressed: bool) -> KeyState {
    if pressed { KeyState::Pressed } else { KeyState::Released }
}
