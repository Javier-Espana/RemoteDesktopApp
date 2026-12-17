//! WebRTC signaling exchange over the established TCP signaling channel.
//!
//! Bridges the discovery handshake channel with GStreamer's webrtcbin
//! element for SDP offer/answer and ICE candidate exchange.

use crate::tunnel::{PendingTunnel, Tunnel};
use std::net::SocketAddr;
use std::time::Duration;
use anyhow::{Context, Result};
use gstreamer::prelude::*;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;
use screenextend_common::protocol::*;
use screenextend_discovery::handshake::SignalingChannel;
use tracing::{debug, error, info, warn};

/// Receiver of locally gathered ICE candidates, to be forwarded to the peer.
pub type LocalIce = tokio::sync::mpsc::Receiver<IceCandidatePayload>;

/// Start collecting local ICE candidates. Must be called before `set-local-description`.
fn watch_local_ice(webrtcbin: &gstreamer::Element) -> LocalIce {
    let (tx, rx) = tokio::sync::mpsc::channel::<IceCandidatePayload>(64);
    webrtcbin.connect("on-ice-candidate", false, move |args| {
        let sdp_m_line_index = args[1].get::<u32>().unwrap();
        let candidate = args[2].get::<String>().unwrap();
        debug!("Local ICE candidate: {} (mline={})", candidate, sdp_m_line_index);
        if let Err(e) = tx.try_send(IceCandidatePayload { candidate, sdp_m_line_index }) {
            error!("Failed to queue ICE candidate: {}", e);
        }
        None
    });
    rx
}

/// Run WebRTC signaling as the host (offerer).
///
/// Returns the stream of local ICE candidates; the caller must keep forwarding
/// them with `SignalingMessage::IceCandidate` and feed incoming remote
/// candidates to [`apply_ice_candidate`] for as long as the session lives.
pub async fn negotiate_as_host(
    channel: &mut SignalingChannel,
    webrtcbin: &gstreamer::Element,
) -> Result<(LocalIce, Option<Tunnel>)> {
    info!("Starting WebRTC negotiation as host (offerer)");
    let ice_rx = watch_local_ice(webrtcbin);

    let tunnel = match offer_tunnel(channel).await {
        Ok(t) => {
            // Nothing gets lost inside TCP; NACK timers would only misfire.
            set_nack(webrtcbin, false);
            Some(t)
        }
        Err(e) => {
            warn!("Media over TCP unavailable, using UDP: {:#}", e);
            None
        }
    };

    let offer = create_offer(webrtcbin).await?;
    // Without set-local-description webrtcbin never starts ICE/DTLS.
    webrtcbin.emit_by_name::<()>("set-local-description", &[&offer, &None::<gstreamer::Promise>]);

    channel
        .send(&SignalingMessage::SdpOffer(SdpPayload {
            sdp_type: "offer".into(),
            sdp: offer.sdp().to_string(),
        }))
        .await
        .context("Failed to send SDP offer")?;
    info!("Sent SDP offer, waiting for answer...");

    let answer_sdp = loop {
        match channel.recv().await? {
            SignalingMessage::SdpAnswer(payload) => break payload.sdp,
            SignalingMessage::IceCandidate(ice) => apply_ice_candidate(webrtcbin, &ice)?,
            other => debug!("Ignoring message during negotiation: {:?}", other),
        }
    };
    apply_answer(webrtcbin, &answer_sdp)?;
    info!("Applied remote SDP answer");

    Ok(finish(webrtcbin, ice_rx, tunnel))
}

/// Run WebRTC signaling as the client (answerer). See [`negotiate_as_host`].
///
/// `on_waiting` runs if the host is still waiting for its user's permission.
pub async fn negotiate_as_client(
    channel: &mut SignalingChannel,
    webrtcbin: &gstreamer::Element,
    on_waiting: impl Fn(),
) -> Result<(LocalIce, Option<Tunnel>)> {
    info!("Starting WebRTC negotiation as client (answerer)");
    let ice_rx = watch_local_ice(webrtcbin);

    let mut tunnel = None;
    let offer_sdp = loop {
        match channel.recv().await? {
            SignalingMessage::MediaTcp { port, token } => {
                let addr = SocketAddr::new(channel.peer_addr().ip(), port);
                match Tunnel::connect(addr, &token).await {
                    Ok(t) => tunnel = Some(t),
                    Err(e) => warn!("Media over TCP failed: {:#}", e),
                }
            }
            SignalingMessage::SdpOffer(payload) => break payload.sdp,
            SignalingMessage::SessionControl(SessionControlPayload::AwaitingApproval) => on_waiting(),
            other => debug!("Ignoring message while waiting for offer: {:?}", other),
        }
    };
    apply_offer(webrtcbin, &offer_sdp)?;
    info!("Applied remote SDP offer");

    let answer = create_answer(webrtcbin).await?;
    webrtcbin.emit_by_name::<()>("set-local-description", &[&answer, &None::<gstreamer::Promise>]);

    channel
        .send(&SignalingMessage::SdpAnswer(SdpPayload {
            sdp_type: "answer".into(),
            sdp: answer.sdp().to_string(),
        }))
        .await
        .context("Failed to send SDP answer")?;
    info!("Sent SDP answer");

    Ok(finish(webrtcbin, ice_rx, tunnel))
}

/// Offer the client a TCP media connection and wait for it.
async fn offer_tunnel(channel: &mut SignalingChannel) -> Result<Tunnel> {
    let local = channel.local_addr().context("unknown local address")?;
    let pending = PendingTunnel::listen(local).await?;
    let msg = SignalingMessage::MediaTcp { port: pending.port, token: pending.token.clone() };
    channel.send(&msg).await?;
    pending.accept(Duration::from_secs(3)).await
}

/// With a tunnel, its relay is the only remote candidate and the local ones
/// must not reach the peer: they would let ICE pick the direct UDP path.
fn finish(
    webrtcbin: &gstreamer::Element,
    mut ice_rx: LocalIce,
    tunnel: Option<Tunnel>,
) -> (LocalIce, Option<Tunnel>) {
    let Some(tunnel) = tunnel else { return (ice_rx, None) };
    webrtcbin.emit_by_name::<()>("add-ice-candidate", &[&0u32, &tunnel.candidate()]);
    tokio::spawn(async move { while ice_rx.recv().await.is_some() {} });
    let (_, closed) = tokio::sync::mpsc::channel(1);
    (closed, Some(tunnel))
}

/// Enable or disable packet retransmission on every transceiver.
pub(crate) fn set_nack(webrtcbin: &gstreamer::Element, on: bool) {
    for i in 0..2i32 {
        if let Some(t) = webrtcbin
            .emit_by_name::<Option<gstreamer::glib::Object>>("get-transceiver", &[&i])
        {
            t.set_property("do-nack", on);
        }
    }
}

/// Create an SDP offer from webrtcbin.
async fn create_offer(
    webrtcbin: &gstreamer::Element,
) -> Result<gst_webrtc::WebRTCSessionDescription> {
    let (tx, rx) = tokio::sync::oneshot::channel();

    let promise = gstreamer::Promise::with_change_func(move |reply| {
        let reply = match reply {
            Ok(Some(reply)) => reply,
            Ok(None) => {
                let _ = tx.send(Err(anyhow::anyhow!("Empty reply from create-offer")));
                return;
            }
            Err(_) => {
                let _ = tx.send(Err(anyhow::anyhow!("create-offer promise interrupted")));
                return;
            }
        };

        let offer = match reply.value("offer") {
            Ok(offer) => offer,
            Err(e) => {
                let _ = tx.send(Err(anyhow::anyhow!("No offer in reply: {}", e)));
                return;
            }
        };

        let offer = offer
            .get::<gst_webrtc::WebRTCSessionDescription>()
            .expect("offer is not WebRTCSessionDescription");

        let _ = tx.send(Ok(offer));
    });

    webrtcbin.emit_by_name::<()>("create-offer", &[&None::<gstreamer::Structure>, &promise]);

    rx.await.context("create-offer channel closed")?
}

/// Create an SDP answer from webrtcbin.
async fn create_answer(
    webrtcbin: &gstreamer::Element,
) -> Result<gst_webrtc::WebRTCSessionDescription> {
    let (tx, rx) = tokio::sync::oneshot::channel();

    let promise = gstreamer::Promise::with_change_func(move |reply| {
        let reply = match reply {
            Ok(Some(reply)) => reply,
            Ok(None) => {
                let _ = tx.send(Err(anyhow::anyhow!("Empty reply from create-answer")));
                return;
            }
            Err(_) => {
                let _ = tx.send(Err(anyhow::anyhow!("create-answer promise interrupted")));
                return;
            }
        };

        let answer = match reply.value("answer") {
            Ok(answer) => answer,
            Err(e) => {
                let _ = tx.send(Err(anyhow::anyhow!("No answer in reply: {}", e)));
                return;
            }
        };

        let answer = answer
            .get::<gst_webrtc::WebRTCSessionDescription>()
            .expect("answer is not WebRTCSessionDescription");

        let _ = tx.send(Ok(answer));
    });

    webrtcbin.emit_by_name::<()>("create-answer", &[&None::<gstreamer::Structure>, &promise]);

    rx.await.context("create-answer channel closed")?
}

/// Apply a remote SDP offer to webrtcbin.
fn apply_offer(webrtcbin: &gstreamer::Element, sdp_str: &str) -> Result<()> {
    let sdp =
        gst_sdp::SDPMessage::parse_buffer(sdp_str.as_bytes()).context("Failed to parse SDP offer")?;
    let offer =
        gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Offer, sdp);

    webrtcbin.emit_by_name::<()>("set-remote-description", &[&offer, &None::<gstreamer::Promise>]);

    Ok(())
}

/// Apply a remote SDP answer to webrtcbin.
fn apply_answer(webrtcbin: &gstreamer::Element, sdp_str: &str) -> Result<()> {
    let sdp = gst_sdp::SDPMessage::parse_buffer(sdp_str.as_bytes())
        .context("Failed to parse SDP answer")?;
    let answer =
        gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Answer, sdp);

    webrtcbin.emit_by_name::<()>("set-remote-description", &[&answer, &None::<gstreamer::Promise>]);

    Ok(())
}

/// Apply a remote ICE candidate to webrtcbin.
pub fn apply_ice_candidate(
    webrtcbin: &gstreamer::Element,
    ice: &IceCandidatePayload,
) -> Result<()> {
    debug!(
        "Applying remote ICE candidate: {} (mline={})",
        ice.candidate, ice.sdp_m_line_index
    );

    webrtcbin.emit_by_name::<()>(
        "add-ice-candidate",
        &[&ice.sdp_m_line_index, &ice.candidate],
    );

    Ok(())
}
