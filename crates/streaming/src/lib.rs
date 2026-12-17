//! # ScreenExtend Streaming
//!
//! GStreamer-based video and audio streaming pipelines using WebRTC.
//! Handles screen capture, encoding, transport, decoding, and rendering.

pub mod capture;
pub mod tunnel;
pub mod client_pipeline;
pub mod host_pipeline;
pub mod signaling;

pub use client_pipeline::ClientPipeline;
pub use host_pipeline::{H264Encoder, HostPipeline};

/// With `RUST_LOG=screenextend_streaming=trace`, log every buffer leaving the
/// given element types. Shows at which stage frames get delayed or lost.
pub(crate) fn trace_flow(bin: &gstreamer::Pipeline, factories: &[&str]) {
    use gstreamer::prelude::*;
    if !tracing::enabled!(tracing::Level::TRACE) {
        return;
    }
    for e in bin.iterate_elements().into_iter().flatten() {
        let Some(name) = e.factory().map(|f| f.name().to_string()) else { continue };
        if !factories.contains(&name.as_str()) {
            continue;
        }
        if let Some(pad) = e.static_pad("src") {
            pad.add_probe(
                gstreamer::PadProbeType::BUFFER | gstreamer::PadProbeType::BUFFER_LIST,
                move |_, info| {
                    let size = info.buffer().map(|b| b.size())
                        .or_else(|| info.buffer_list().map(|l| l.calculate_size()));
                    tracing::trace!("flow {} {:?}", name, size);
                    gstreamer::PadProbeReturn::Ok
                },
            );
        }
    }
}
