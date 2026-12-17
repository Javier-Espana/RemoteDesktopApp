//! UI-agnostic client session: handshake, WebRTC, frame delivery, input forwarding.
//!
//! Used by both the GTK client view and the headless CLI.

use anyhow::{Context, Result};
use screenextend_common::protocol::{InputEvent, SessionControlPayload, SignalingMessage};
use screenextend_discovery::handshake::HandshakeClient;
use screenextend_streaming::client_pipeline::ClientPipeline;
use screenextend_streaming::signaling::{apply_ice_candidate, negotiate_as_client};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// A decoded RGBA frame: (width, height, bytes).
pub type Frame = (i32, i32, Vec<u8>);

pub type InputRx = Arc<tokio::sync::Mutex<mpsc::Receiver<InputEvent>>>;

/// Run a client session until `running` turns false or the host goes away.
///
/// * `frame_tx` receives decoded frames (dropped if the consumer is slow).
/// * `on_status` receives human-readable progress.
/// * `on_connected` fires once video can start flowing.
pub async fn run_client_session(
    addr: SocketAddr,
    pin: &str,
    input_rx: InputRx,
    running: Arc<AtomicBool>,
    frame_tx: mpsc::Sender<Frame>,
    on_status: impl Fn(&str),
    on_connected: impl Fn(),
) -> Result<()> {
    let mut channel = HandshakeClient::connect(addr, pin)
        .await
        .context("Authentication failed")?;
    info!("Handshake complete. Initializing client streaming pipeline...");
    on_status("Handshake OK! Setting up WebRTC...");

    let pipeline = ClientPipeline::new().context("Pipeline error")?;

    pipeline.set_frame_callback(move |sample| {
        let Some(s) = sample.caps().and_then(|c| c.structure(0).map(|s| s.to_owned())) else {
            return;
        };
        let width = s.get::<i32>("width").unwrap_or(0);
        let height = s.get::<i32>("height").unwrap_or(0);
        if width > 0 && height > 0 {
            if let Some(buf) = sample.buffer() {
                if let Ok(map) = buf.map_readable() {
                    let _ = frame_tx.try_send((width, height, map.as_slice().to_vec()));
                }
            }
        }
    });

    pipeline.start().context("Failed to start pipeline")?;

    // The tunnel must live as long as the session.
    let (mut ice_rx, tunnel) = match negotiate_as_client(&mut channel, pipeline.webrtcbin(), || {
        on_status("Waiting for the host to allow screen sharing...")
    })
    .await {
        Ok(rx) => rx,
        Err(e) => {
            let _ = pipeline.stop();
            return Err(e.context("WebRTC negotiation error"));
        }
    };

    if tunnel.is_some() {
        pipeline.use_tunnel();
    }
    let mut rx_guard = input_rx.lock().await;
    // Input queued after the previous session ended must not reach this host.
    while rx_guard.try_recv().is_ok() {}
    running.store(true, Ordering::SeqCst);
    on_connected();
    info!("Connected to host. Streaming started.");

    while running.load(Ordering::SeqCst) {
        tokio::select! {
            Some(local) = ice_rx.recv() => {
                let _ = channel.send(&SignalingMessage::IceCandidate(local)).await;
            }
            Some(input_ev) = rx_guard.recv() => {
                let _ = channel.send(&SignalingMessage::Input(input_ev)).await;
            }
            msg = channel.recv() => {
                match msg {
                    Ok(SignalingMessage::SessionControl(SessionControlPayload::Disconnect)) => {
                        info!("Host disconnected");
                        break;
                    }
                    Ok(SignalingMessage::SessionControl(SessionControlPayload::Ping { timestamp_ms })) => {
                        let pong = SessionControlPayload::Pong { timestamp_ms };
                        let _ = channel.send(&SignalingMessage::SessionControl(pong)).await;
                    }
                    Ok(SignalingMessage::IceCandidate(ice)) => {
                        let _ = apply_ice_candidate(pipeline.webrtcbin(), &ice);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        warn!("Signaling channel closed: {}", e);
                        break;
                    }
                }
            }
            _ = tokio::time::sleep(tokio::time::Duration::from_millis(5)) => {}
        }
    }

    let _ = pipeline.stop();
    running.store(false, Ordering::SeqCst);
    Ok(())
}
