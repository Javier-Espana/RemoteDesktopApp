//! Host mode view.
//!
//! Provides controls for starting the screen extension host service,
//! displays the 4-digit PIN for client authentication, and shows streaming metrics.

use gtk4::glib;
use gtk4::prelude::*;
use libadwaita::prelude::*;
use screenextend_common::config::{AppConfig, SessionType};
use screenextend_common::protocol::{SessionControlPayload, SignalingMessage, DEFAULT_SIGNALING_PORT};
use screenextend_discovery::handshake::HandshakeServer;
use screenextend_discovery::mdns::DiscoveryService;
use screenextend_display::create_display_backend;
use screenextend_display::portal::PortalSession;
use screenextend_input::InputInjector;
use screenextend_streaming::capture::PipewireSource;
use screenextend_streaming::host_pipeline::{BitrateController, HostPipeline, NetworkStats};
use screenextend_streaming::signaling::negotiate_as_host;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{error, info, warn};

/// Without an answer from the client for this long, held keys and buttons are
/// released (GNOME starts repeating a held key after 500 ms).
const STALL_RELEASE_MS: u64 = 500;

pub struct HostView {
    container: gtk4::Box,
    status_label: gtk4::Label,
    pin_label: gtk4::Label,
    ip_label: gtk4::Label,
    toggle_btn: gtk4::Button,
    is_running: Arc<AtomicBool>,
}

impl HostView {
    pub fn new() -> Self {
        let container = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(18)
            .margin_top(24)
            .margin_bottom(24)
            .margin_start(24)
            .margin_end(24)
            .build();

        // Header info
        let title = gtk4::Label::builder()
            .label("Host Mode: Extend Display")
            .css_classes(["title-2"])
            .halign(gtk4::Align::Start)
            .build();
        container.append(&title);

        let desc = gtk4::Label::builder()
            .label("Share a virtual screen with another machine on your local network.")
            .css_classes(["dim-label"])
            .halign(gtk4::Align::Start)
            .wrap(true)
            .build();
        container.append(&desc);

        // Status Card
        let status_group = libadwaita::PreferencesGroup::builder()
            .title("Service Status")
            .build();

        let status_row = libadwaita::ActionRow::builder()
            .title("Status")
            .subtitle("Inactive")
            .build();
        let status_label = gtk4::Label::builder()
            .label("Stopped")
            .css_classes(["dim-label"])
            .build();
        status_row.add_suffix(&status_label);
        status_group.add(&status_row);

        // IP Address Card
        let ip_row = libadwaita::ActionRow::builder()
            .title("Host IP Address")
            .subtitle("Use this IP on your client machine to connect directly")
            .build();
        let local_ips = screenextend_discovery::get_local_ips();
        let ip_str = if local_ips.is_empty() {
            "127.0.0.1".to_string()
        } else {
            local_ips.iter().map(|ip| ip.to_string()).collect::<Vec<_>>().join(", ")
        };
        let ip_label = gtk4::Label::builder()
            .label(&ip_str)
            .css_classes(["title-3"])
            .selectable(true)
            .build();
        ip_row.add_suffix(&ip_label);
        status_group.add(&ip_row);

        // PIN Card
        let pin_row = libadwaita::ActionRow::builder()
            .title("Authentication PIN")
            .subtitle("Enter this 4-digit code on the client machine")
            .build();
        let pin_label = gtk4::Label::builder()
            .label("----")
            .css_classes(["title-1"])
            .build();
        pin_row.add_suffix(&pin_label);
        status_group.add(&pin_row);

        // Session info row
        let session = SessionType::detect();
        let session_row = libadwaita::ActionRow::builder()
            .title("Display Server")
            .subtitle(&format!("Detected session: {}", session))
            .build();
        status_group.add(&session_row);

        container.append(&status_group);

        // Action button
        let toggle_btn = gtk4::Button::builder()
            .label("Start Sharing")
            .css_classes(["suggested-action", "pill"])
            .halign(gtk4::Align::Center)
            .margin_top(12)
            .build();
        container.append(&toggle_btn);

        let is_running = Arc::new(AtomicBool::new(false));

        let view = Self {
            container,
            status_label,
            pin_label,
            ip_label,
            toggle_btn,
            is_running,
        };

        view.setup_callbacks();
        view
    }

    pub fn widget(&self) -> &gtk4::Widget {
        self.container.upcast_ref()
    }

    fn setup_callbacks(&self) {
        let is_running = Arc::clone(&self.is_running);
        let toggle_btn = self.toggle_btn.clone();
        let status_label = self.status_label.clone();
        let pin_label = self.pin_label.clone();
        let ip_label = self.ip_label.clone();

        toggle_btn.connect_clicked(move |btn| {
            if is_running.load(Ordering::SeqCst) {
                // Stop service
                is_running.store(false, Ordering::SeqCst);
                btn.set_label("Start Sharing");
                btn.remove_css_class("destructive-action");
                btn.add_css_class("suggested-action");
                status_label.set_label("Stopped");
                pin_label.set_label("----");
                info!("Host service stopped by user");
            } else {
                // Start service
                is_running.store(true, Ordering::SeqCst);
                btn.set_label("Stop Sharing");
                btn.remove_css_class("suggested-action");
                btn.add_css_class("destructive-action");
                status_label.set_label("Starting...");

                // Refresh IP display
                let current_ips = screenextend_discovery::get_local_ips();
                if !current_ips.is_empty() {
                    let ips_str = current_ips.iter().map(|ip| ip.to_string()).collect::<Vec<_>>().join(", ");
                    ip_label.set_label(&ips_str);
                }

                let running_flag = Arc::clone(&is_running);
                let btn_clone = btn.clone();
                let status_clone = status_label.clone();
                let pin_clone = pin_label.clone();

                // Launch background async task for mDNS, Handshake, Display and WebRTC
                glib::MainContext::default().spawn_local(async move {
                    let (sl, pl) = (status_clone.clone(), pin_clone.clone());
                    if let Err(e) = Self::run_host_service(
                        running_flag.clone(),
                        move |t| sl.set_label(t),
                        move |t| pl.set_label(t),
                        None,
                        AppConfig::default(),
                    )
                    .await
                    {
                        error!("Host service error: {:#}", e);
                        status_clone.set_label(&format!("Error: {:#}", e));
                        running_flag.store(false, Ordering::SeqCst);
                        btn_clone.set_label("Start Sharing");
                        btn_clone.remove_css_class("destructive-action");
                        btn_clone.add_css_class("suggested-action");
                    }
                });
            }
        });
    }

    /// Host service. UI-agnostic: status text and PIN are reported through
    /// callbacks so the same code serves the GUI and the headless CLI.
    pub(crate) async fn run_host_service(
        running_flag: Arc<AtomicBool>,
        set_status: impl Fn(&str),
        set_pin: impl Fn(&str),
        fixed_pin: Option<String>,
        config: AppConfig,
    ) -> anyhow::Result<()> {
        let port = DEFAULT_SIGNALING_PORT;
        let server = HandshakeServer::with_pin(port, fixed_pin).await?;
        let pin = server.pin().to_string();

        set_pin(&pin);
        set_status("Broadcasting & Listening...");
        info!("Host service listening on port {} with PIN {}", port, pin);

        // Start mDNS registration
        let (event_tx, _event_rx) = mpsc::channel(10);
        let mut discovery = DiscoveryService::new(&config.hostname, port, event_tx)?;
        discovery.register(port, true)?;

        // Capture + input backend. On Wayland one portal session gives a real
        // virtual monitor, its PipeWire stream and input injection.
        let session = SessionType::detect();
        let mut portal: Option<PortalSession> = None;
        // A client that arrives before the user allowed sharing is told to wait.
        let mut early_client = None;
        let mut display = None;
        let (vx, vy, vw, vh);
        if session == SessionType::Wayland {
            set_status("Waiting for screen-sharing approval...");
            let start = PortalSession::start(config.resolution.width, config.resolution.height);
            tokio::pin!(start);
            let p = loop {
                tokio::select! {
                    r = &mut start => break r?,
                    r = server.accept(), if early_client.is_none() => match r {
                        Ok(mut c) => {
                            info!("Client is waiting for screen-sharing approval");
                            let wait = SignalingMessage::SessionControl(SessionControlPayload::AwaitingApproval);
                            if c.send(&wait).await.is_ok() {
                                early_client = Some(c);
                            }
                        }
                        Err(e) => warn!("Client handshake failed: {:#}", e),
                    },
                }
            };
            let (w, h) = p.size();
            (vx, vy, vw, vh) = (0, 0, w, h);
            portal = Some(p);
        } else {
            let mut d = create_display_backend(session)?;
            d.create(config.resolution.width, config.resolution.height)?;
            (vx, vy, vw, vh) = d.capture_region();
            display = Some(d);
        }

        // uinput injector (X11 only; Wayland uses the portal)
        let mut injector = if portal.is_none() {
            match InputInjector::new(vw, vh) {
                Ok(inj) => Some(inj),
                Err(e) => {
                    warn!("Could not create uinput device: {}. Input forwarding disabled.", e);
                    None
                }
            }
        } else {
            None
        };

        set_status("Broadcasting & Listening...");

        // Serve clients one after another until the user stops sharing.
        while running_flag.load(Ordering::SeqCst) {
            let mut channel = match early_client.take() {
                Some(c) => c,
                None => {
                    let accepted = tokio::select! {
                        r = server.accept() => Some(r),
                        _ = tokio::time::sleep(tokio::time::Duration::from_millis(300)) => None,
                    };
                    match accepted {
                        None => continue,
                        Some(Ok(c)) => c,
                        Some(Err(e)) => {
                            warn!("Client handshake failed: {:#}", e);
                            continue;
                        }
                    }
                }
            };
            set_status("Client connected! Streaming...");
            info!("Client connected successfully");

            let pipewire = match portal.as_ref() {
                Some(p) => match p.open_stream().await {
                    Ok((fd, node_id)) => Some(PipewireSource { fd, node_id }),
                    Err(e) => {
                        warn!("{:#}", e);
                        set_status(&format!("Error: {:#}", e));
                        continue;
                    }
                },
                None => None,
            };
            let mut bitrate = BitrateController::new(config.video_bitrate_kbps);
            let mut stats_tick = tokio::time::interval(tokio::time::Duration::from_millis(250));
            let session_start = std::time::Instant::now();
            let mut ping_sent: Option<u64> = None;
            // Keys and buttons were let go because the connection froze.
            let mut released_for_stall = false;
            let mut last_rtt: Option<f64> = None;
            let pipeline = match HostPipeline::new(
                vx, vy, vw, vh,
                config.framerate,
                bitrate.current(),
                pipewire,
            ) {
                Ok(p) => p,
                Err(e) => {
                    warn!("Pipeline creation failed: {:#}", e);
                    set_status(&format!("Error: {:#}", e));
                    continue;
                }
            };
            set_status(&format!("Streaming ({:?})", pipeline.encoder()));
            pipeline.create_input_data_channel()?;
            pipeline.start()?;

            let (mut ice_rx, tunnel) = match negotiate_as_host(&mut channel, pipeline.webrtcbin()).await {
                Ok(rx) => rx,
                Err(e) => {
                    warn!("WebRTC negotiation failed: {:#}", e);
                    let _ = pipeline.stop();
                    continue;
                }
            };
            if let Some(t) = &tunnel {
                pipeline.use_tunnel(t);
            }

            while running_flag.load(Ordering::SeqCst) {
                tokio::select! {
                    Some(local) = ice_rx.recv() => {
                        if let Err(e) = channel
                            .send(&screenextend_common::protocol::SignalingMessage::IceCandidate(local))
                            .await
                        {
                            warn!("Failed to send ICE candidate: {}", e);
                            break;
                        }
                    }
                    msg = channel.recv() => {
                        match msg {
                            Ok(screenextend_common::protocol::SignalingMessage::IceCandidate(ice)) => {
                                let _ = screenextend_streaming::signaling::apply_ice_candidate(
                                    pipeline.webrtcbin(), &ice);
                            }
                            Ok(screenextend_common::protocol::SignalingMessage::Input(input_ev)) => {
                                if let Some(p) = portal.as_ref() {
                                    if let Err(e) = p.inject(&input_ev).await {
                                        warn!("Error injecting input event: {}", e);
                                    }
                                } else if let Some(ref mut inj) = injector {
                                    if let Err(e) = inj.inject(&input_ev) {
                                        warn!("Error injecting input event: {}", e);
                                    }
                                }
                            }
                            Ok(screenextend_common::protocol::SignalingMessage::SessionControl(
                                screenextend_common::protocol::SessionControlPayload::Pong { timestamp_ms }
                            )) => {
                                let now = session_start.elapsed().as_millis() as u64;
                                last_rtt = Some(now.saturating_sub(timestamp_ms).max(1) as f64);
                                ping_sent = None;
                                released_for_stall = false;
                            }
                            Ok(screenextend_common::protocol::SignalingMessage::SessionControl(
                                screenextend_common::protocol::SessionControlPayload::Disconnect
                            )) => {
                                info!("Client requested disconnect");
                                break;
                            }
                            Ok(_) => {}
                            Err(e) => {
                                warn!("Signaling connection lost: {}", e);
                                break;
                            }
                        }
                    }
                    _ = stats_tick.tick() => {
                        // RTT over the signaling socket: it shares the path with
                        // the video, so it rises as soon as queues build up.
                        let now = session_start.elapsed().as_millis() as u64;
                        // With the connection frozen, a key's release can arrive
                        // seconds late while the compositor repeats it: let go now.
                        if let (Some(sent), Some(p)) = (ping_sent, portal.as_ref()) {
                            if now - sent > STALL_RELEASE_MS && !released_for_stall {
                                released_for_stall = true;
                                p.release_all().await;
                            }
                        }
                        let rtt_ms = match ping_sent {
                            // Still unanswered: at least this late.
                            Some(sent) => Some((now - sent) as f64).filter(|r| *r > 150.0),
                            None => last_rtt.take(),
                        };
                        if let Some(rtt_ms) = rtt_ms {
                            let loss = pipeline.packet_loss().await.unwrap_or(0.0);
                            let change = bitrate.update(NetworkStats { rtt_ms, loss });
                            info!("Network rtt={:.0}ms loss={:.1}% bitrate={}kbps",
                                rtt_ms, loss * 100.0, bitrate.current());
                            if let Some(kbps) = change {
                                if let Err(e) = pipeline.set_bitrate(kbps) {
                                    warn!("{:#}", e);
                                }
                            }
                        }
                        if ping_sent.is_none() {
                            ping_sent = Some(now);
                            let ping = screenextend_common::protocol::SignalingMessage::SessionControl(
                                screenextend_common::protocol::SessionControlPayload::Ping { timestamp_ms: now });
                            if let Err(e) = channel.send(&ping).await {
                                warn!("Failed to send ping: {}", e);
                                break;
                            }
                        }
                    }
                }
            }

            let _ = pipeline.stop();
            if let Some(p) = portal.as_ref() {
                p.release_all().await;
            }
            set_status("Broadcasting & Listening...");
        }

        if let Some(p) = portal.take() {
            p.close().await;
        }
        if let Some(mut d) = display.take() {
            d.destroy()?;
        }
        let _ = discovery.shutdown();
        drop(injector);

        set_status("Stopped");
        set_pin("----");
        Ok(())
    }
}

impl Default for HostView {
    fn default() -> Self {
        Self::new()
    }
}
