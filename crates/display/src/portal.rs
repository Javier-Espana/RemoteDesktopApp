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
use tracing::{info, warn};

/// A running portal session: virtual monitor + PipeWire stream + input injection.
pub struct PortalSession {
    rd: RemoteDesktop,
    session: Session<RemoteDesktop>,
    _pw_fd: OwnedFd,
    node_id: u32,
    stream_id: u32,
    size: (i32, i32),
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

        Ok(Self { rd, session, _pw_fd: pw_fd, node_id, stream_id: node_id, size })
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
                // Valid positions are 0..size-1; exactly `size` is rejected as invalid.
                let (w, h) = ((self.size.0 - 1).max(1) as f64, (self.size.1 - 1).max(1) as f64);
                self.rd
                    .notify_pointer_motion_absolute(
                        s,
                        self.stream_id,
                        (x.clamp(0.0, 1.0) * w).floor().min(w),
                        (y.clamp(0.0, 1.0) * h).floor().min(h),
                        Default::default(),
                    )
                    .await?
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
