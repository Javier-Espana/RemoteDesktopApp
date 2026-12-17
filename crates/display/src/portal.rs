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
use std::os::fd::OwnedFd;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::{info, trace, warn};

use ashpd::zbus;
use ashpd::zbus::zvariant::OwnedValue;

/// Where the virtual monitor sits inside the desktop (logical pixels).
#[derive(Debug, Clone, Copy)]
struct Layout {
    /// Left edge of the whole desktop (union of all monitors).
    desk_x: i32,
    /// Left edge of the virtual monitor.
    mon_x: i32,
    /// Number of monitors, i.e. how many borders may need crossing.
    count: usize,
}

/// Software pointer tracking. Mutter rejects `NotifyPointerMotionAbsolute` on
/// virtual-monitor streams ("Invalid position" for every coordinate), so the
/// pointer is driven with relative motion instead. The estimate is calibrated
/// by pushing the pointer into the virtual monitor and then into its top-left
/// corner (a known point).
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
    // Virtual monitors created through ScreenCast are named "Meta-N"; if several
    // exist (stale sessions) the newest one is the last.
    let virt = logical
        .iter()
        .rev()
        .find(|l| l.5.iter().any(|m| m.0.starts_with("Meta-")))
        .ok_or_else(|| anyhow!("Virtual monitor not found in Mutter layout"))?;
    Ok(Layout { desk_x, mon_x: virt.0, count: logical.len() })
}

/// A running portal session: virtual monitor + PipeWire stream + input injection.
pub struct PortalSession {
    rd: RemoteDesktop,
    session: Session<RemoteDesktop>,
    sc: Screencast,
    node_id: u32,
    size: (i32, i32),
    /// Read lazily: the monitor only exists once a client consumes the stream.
    layout: Mutex<Option<Layout>>,
    pointer: Mutex<PointerState>,
    /// Keys and buttons currently held down on the host, as `held_id` gives them.
    held: Mutex<HashSet<i64>>,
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

        // Remember the user's approval so the dialog appears only once.
        let saved_token = load_token();
        rd.select_devices(
            &session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(saved_token.as_deref()),
        )
        .await?
        .response()?;

        sc.select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_sources(SourceType::VIRTUAL)
                .set_multiple(false)
                // Cursor-only moves produce no frame in EMBEDDED mode (GNOME 50);
                // the capture code draws the cursor from this metadata instead.
                .set_cursor_mode(CursorMode::METADATA),
        )
        .await?
        .response()
        .context("Compositor refused to create a virtual monitor")?;

        let started = rd
            .start(&session, None, RdStartOptions::default())
            .await?
            .response()
            .context("Portal session was cancelled or denied")?;

        if let Some(token) = started.restore_token() {
            save_token(token);
        }

        let stream = started
            .streams()
            .first()
            .ok_or_else(|| anyhow!("Portal returned no stream"))?;
        let node_id = stream.pipe_wire_node_id();
        // The virtual monitor is created with the size negotiated by the capture
        // pipeline (see HostPipeline), so that is the size input must map onto.
        let reported = stream.size();
        let size = (width as i32, height as i32);

        info!(
            "Portal session ready: node={} size={}x{} (portal reported {:?})",
            node_id, size.0, size.1, reported
        );

        Ok(Self {
            rd,
            session,
            sc,
            node_id,
            size,
            layout: Mutex::new(None),
            pointer: Mutex::new(PointerState {
                est: (0.0, 0.0),
                calibrated: false,
                last_event: Instant::now(),
            }),
            held: Mutex::default(),
        })
    }

    /// Open a PipeWire connection for one capture; returns it with the node id.
    ///
    /// The monitor exists only while a capture runs, so what is known about its
    /// position and the pointer is discarded here.
    pub async fn open_stream(&self) -> Result<(OwnedFd, u32)> {
        *self.layout.lock().unwrap() = None;
        self.pointer.lock().unwrap().calibrated = false;
        // The portal was once seen never answering this call; do not hang with it.
        for attempt in 1..=3 {
            let open = self.sc.open_pipe_wire_remote(&self.session, Default::default());
            match tokio::time::timeout(Duration::from_secs(2), open).await {
                Ok(fd) => {
                    return Ok((fd.context("Failed to open PipeWire remote")?, self.node_id));
                }
                Err(_) => warn!("Portal did not answer OpenPipeWireRemote (attempt {})", attempt),
            }
        }
        Err(anyhow!("Portal does not answer OpenPipeWireRemote"))
    }

    /// Size of the virtual monitor in logical pixels.
    pub fn size(&self) -> (u32, u32) {
        (self.size.0.max(1) as u32, self.size.1.max(1) as u32)
    }

    /// Put the pointer on the virtual monitor's top-left corner.
    ///
    /// Mutter clamps an escaping pointer to the monitor it is *currently* on, so
    /// first hop border by border towards the virtual monitor (which Mutter
    /// places at one end of the row), then push into its corner. Assumes
    /// monitors laid out in a row with aligned tops.
    async fn calibrate(&self, layout: Layout) -> Result<()> {
        const FAR: f64 = 100_000.0;
        let dir = if layout.mon_x > layout.desk_x { 1.0 } else { -1.0 };
        let mv = |dx: f64, dy: f64| {
            self.rd.notify_pointer_motion(&self.session, dx, dy, Default::default())
        };
        mv(0.0, -FAR).await?;
        for _ in 1..layout.count {
            mv(dir * FAR, 0.0).await?;
            mv(dir * 2.0, 0.0).await?;
        }
        mv(-FAR, -FAR).await?;
        Ok(())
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
                let (w, h) = ((self.size.0 - 1).max(1) as f64, (self.size.1 - 1).max(1) as f64);
                let cached = *self.layout.lock().unwrap();
                let layout = match cached {
                    Some(l) => l,
                    None => {
                        let l = read_layout().await?;
                        info!("Virtual monitor layout: {:?}", l);
                        *self.layout.lock().unwrap() = Some(l);
                        l
                    }
                };
                // Relative to the virtual monitor's own top-left corner.
                let target = ((x.clamp(0.0, 1.0) * w).round(), (y.clamp(0.0, 1.0) * h).round());
                let (recalibrate, from) = {
                    let st = self.pointer.lock().unwrap();
                    (
                        !st.calibrated || st.last_event.elapsed() > RECALIBRATE_AFTER,
                        st.est,
                    )
                };
                let from = if recalibrate {
                    self.calibrate(layout).await?;
                    (0.0, 0.0)
                } else {
                    from
                };
                trace!("flow inject target={:?} recalibrate={}", target, recalibrate);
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
                let code: i32 = match button {
                    MouseButton::Left => 0x110,
                    MouseButton::Right => 0x111,
                    MouseButton::Middle => 0x112,
                    MouseButton::Back => 0x113,
                    MouseButton::Forward => 0x114,
                };
                if !self.track(held_id(true, code), *pressed) {
                    return Ok(());
                }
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
                if !self.track(held_id(false, *keycode as i32), *pressed) {
                    return Ok(());
                }
                self.rd
                    .notify_keyboard_keycode(s, *keycode as i32, key_state(*pressed), Default::default())
                    .await?
            }
        }
        Ok(())
    }

    /// Record a press or release; false for the release of something not held
    /// (already let go by [`Self::release_all`]), which must not be sent.
    fn track(&self, id: i64, pressed: bool) -> bool {
        let mut held = self.held.lock().unwrap();
        if pressed {
            held.insert(id);
            true
        } else {
            held.remove(&id)
        }
    }

    /// Let go of every key and button held down by the peer.
    pub async fn release_all(&self) {
        let held: Vec<i64> = self.held.lock().unwrap().drain().collect();
        if held.is_empty() {
            return;
        }
        info!("Releasing {} held key(s)/button(s)", held.len());
        for id in held {
            let (button, code) = (id >> 32 != 0, id as i32);
            let r = if button {
                self.rd
                    .notify_pointer_button(&self.session, code, KeyState::Released, Default::default())
                    .await
            } else {
                self.rd
                    .notify_keyboard_keycode(&self.session, code, KeyState::Released, Default::default())
                    .await
            };
            if let Err(e) = r {
                warn!("Failed to release input {}: {}", id, e);
            }
        }
    }

    pub async fn close(&self) {
        if let Err(e) = self.session.close().await {
            warn!("Failed to close portal session: {}", e);
        }
    }
}

fn token_path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".config")))?;
    Some(base.join("screenextend").join("portal_token"))
}

fn load_token() -> Option<String> {
    let t = std::fs::read_to_string(token_path()?).ok()?;
    let t = t.trim().to_string();
    (!t.is_empty()).then_some(t)
}

fn save_token(token: &str) {
    if let Some(path) = token_path() {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Err(e) = std::fs::write(&path, token) {
            warn!("Could not save portal restore token: {}", e);
        }
    }
}

/// Keys and buttons share one set: buttons get bit 32.
fn held_id(button: bool, code: i32) -> i64 {
    ((button as i64) << 32) | code as u32 as i64
}

#[cfg(test)]
mod tests {
    use super::held_id;

    #[test]
    fn held_ids_keep_keys_and_buttons_apart() {
        let (key, button) = (held_id(false, 0x110), held_id(true, 0x110));
        assert_ne!(key, button);
        assert_eq!((key >> 32 != 0, key as i32), (false, 0x110));
        assert_eq!((button >> 32 != 0, button as i32), (true, 0x110));
    }
}

fn key_state(pressed: bool) -> KeyState {
    if pressed { KeyState::Pressed } else { KeyState::Released }
}
