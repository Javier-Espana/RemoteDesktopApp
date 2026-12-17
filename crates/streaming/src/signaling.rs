//! WebRTC signaling exchange over the established TCP signaling channel.
//!
//! Bridges the discovery handshake channel with GStreamer's webrtcbin
//! element for SDP offer/answer and ICE candidate exchange.

use anyhow::{Context, Result};
use gstreamer::prelude::*;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;
use screenextend_common::protocol::*;
use screenextend_discovery::handshake::SignalingChannel;
use tracing::{debug, error, info};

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
) -> Result<LocalIce> {
    info!("Starting WebRTC negotiation as host (offerer)");
    let ice_rx = watch_local_ice(webrtcbin);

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

    Ok(ice_rx)
}

/// Run WebRTC signaling as the client (answerer). See [`negotiate_as_host`].
pub async fn negotiate_as_client(
    channel: &mut SignalingChannel,
    webrtcbin: &gstreamer::Element,
) -> Result<LocalIce> {
    info!("Starting WebRTC negotiation as client (answerer)");
    let ice_rx = watch_local_ice(webrtcbin);

    let offer_sdp = loop {
        match channel.recv().await? {
            SignalingMessage::SdpOffer(payload) => break payload.sdp,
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

    Ok(ice_rx)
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
