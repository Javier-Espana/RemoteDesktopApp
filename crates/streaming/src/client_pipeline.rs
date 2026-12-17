//! Client-side GStreamer pipeline for WebRTC reception, decoding, and rendering.
//!
//! Pipeline architecture:
//! ```text
//! webrtcbin → (pad-added) → rtph264depay → avdec_h264 → videoconvert → appsink
//! webrtcbin → (pad-added) → rtpopusdepay → opusdec → audioconvert → queue → pulsesink
//! ```
//!
//! The appsink provides decoded video frames to the GTK4 rendering widget.

use anyhow::{Context, Result};
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::{debug, error, info, warn};

/// Audio kept in reserve to play through short network stalls.
const AUDIO_CUSHION: Duration = Duration::from_millis(200);
/// Most audio allowed to wait; beyond it the oldest is dropped.
const AUDIO_MAX_DELAY: Duration = Duration::from_millis(350);

/// Callback type for receiving decoded video frames.
pub type FrameCallback = Arc<Mutex<Option<Box<dyn Fn(gstreamer::Sample) + Send + 'static>>>>;

/// Client-side receiving pipeline.
pub struct ClientPipeline {
    pipeline: gstreamer::Pipeline,
    webrtcbin: gstreamer::Element,
    frame_callback: FrameCallback,
    tunnelled: Arc<AtomicBool>,
    _bus_watch: gstreamer::bus::BusWatchGuard,
}

impl ClientPipeline {
    /// Create a new client pipeline ready to receive WebRTC streams.
    pub fn new() -> Result<Self> {
        gstreamer::init().context("Failed to initialize GStreamer")?;

        let pipeline = gstreamer::Pipeline::new();

        // Create webrtcbin
        let webrtcbin = gstreamer::ElementFactory::make("webrtcbin")
            .name("recvbin")
            .property_from_str("bundle-policy", "max-bundle")
            .property_from_str("stun-server", "")
            // Jitter buffer (default 200 ms): keep interaction responsive.
            .property("latency", 60u32)
            .build()
            .context("Failed to create webrtcbin element")?;

        pipeline.add(&webrtcbin).context("Failed to add webrtcbin to pipeline")?;

        // Inside a TCP tunnel packets can be late but never lost: waiting is right,
        // giving up on them would break every following frame.
        let tunnelled = Arc::new(AtomicBool::new(false));
        if let Some(rtpbin) = webrtcbin
            .downcast_ref::<gstreamer::Bin>()
            .and_then(|b| b.by_name("rtpbin"))
        {
            let tunnelled = Arc::clone(&tunnelled);
            rtpbin.connect("new-jitterbuffer", false, move |args| {
                if tunnelled.load(Ordering::Relaxed) {
                    if let Ok(jb) = args[1].get::<gstreamer::Element>() {
                        jb.set_property("do-lost", false);
                        jb.set_property("do-retransmission", false);
                        jb.set_property("drop-on-latency", false);
                    }
                }
                None
            });
        } else {
            warn!("rtpbin not found inside webrtcbin");
        }

        webrtcbin.connect("on-new-transceiver", false, |args| {
            if let Ok(t) = args[1].get::<gstreamer::glib::Object>() {
                t.set_property("do-nack", true);
            }
            None
        });

        let frame_callback: FrameCallback = Arc::new(Mutex::new(None));

        // Connect to pad-added to dynamically link decoders
        let pipeline_weak = pipeline.downgrade();
        let frame_cb = Arc::clone(&frame_callback);
        webrtcbin.connect_pad_added(move |_webrtcbin, pad| {
            let pipeline = match pipeline_weak.upgrade() {
                Some(p) => p,
                None => return,
            };

            let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
            if caps.is_empty() {
                warn!("pad-added with no caps, ignoring");
                return;
            }

            let media_type = caps
                .structure(0)
                .and_then(|s| s.get::<&str>("media").ok().map(|m| m.to_string()))
                .unwrap_or_default();

            info!("WebRTC pad added: media={}, caps={}", media_type, caps);

            match media_type.as_str() {
                "video" => {
                    if let Err(e) = Self::link_video_decoder(&pipeline, pad, &frame_cb) {
                        error!("Failed to link video decoder: {}", e);
                    }
                }
                "audio" => {
                    if let Err(e) = Self::link_audio_decoder(&pipeline, pad) {
                        error!("Failed to link audio decoder: {}", e);
                    }
                }
                _ => {
                    debug!("Ignoring pad with media type: {}", media_type);
                }
            }
        });

        // Setup bus error handling
        let bus = pipeline.bus().context("No bus on pipeline")?;
        let bus_watch = bus.add_watch(move |_, msg| {
            use gstreamer::MessageView;
            match msg.view() {
                MessageView::Error(err) => {
                    error!(
                        "Client GStreamer error: {} ({:?})",
                        err.error(),
                        err.debug()
                    );
                }
                MessageView::Warning(warn) => {
                    debug!("Client GStreamer warning: {}", warn.error());
                }
                MessageView::StateChanged(sc) => {
                    if let Some(element) = sc.src() {
                        if element.type_() == gstreamer::Pipeline::static_type() {
                            info!("Client pipeline state: {:?} → {:?}", sc.old(), sc.current());
                        }
                    }
                }
                _ => {}
            }
            gstreamer::glib::ControlFlow::Continue
        })
        .context("Failed to add bus watch")?;

        info!("Client pipeline created successfully");

        Ok(Self {
            pipeline,
            webrtcbin,
            frame_callback,
            tunnelled,
            _bus_watch: bus_watch,
        })
    }

    /// Link a video decoder chain to a webrtcbin pad.
    fn link_video_decoder(
        pipeline: &gstreamer::Pipeline,
        pad: &gstreamer::Pad,
        frame_callback: &FrameCallback,
    ) -> Result<()> {
        let depay = gstreamer::ElementFactory::make("rtph264depay")
            // Keyframes are rare: ask for one when packets are lost.
            .property("request-keyframe", true)
            // Better a short freeze than grey blocks.
            .property("wait-for-keyframe", true)
            .build()
            .context("Failed to create rtph264depay")?;

        let decoder = gstreamer::ElementFactory::make("avdec_h264")
            .property("output-corrupt", false)
            .build()
            .context("Failed to create avdec_h264")?;

        let convert = gstreamer::ElementFactory::make("videoconvert")
            .build()
            .context("Failed to create videoconvert")?;

        let appsink = gst_app::AppSink::builder()
            .name("videosink")
            .caps(
                &gstreamer_video::VideoCapsBuilder::new()
                    .format(gstreamer_video::VideoFormat::Rgba)
                    .build(),
            )
            .max_buffers(1)
            .drop(true) // Drop old frames if we're too slow
            .sync(false) // Don't sync to clock — render ASAP for low latency
            .build();

        // Set callback for new video frames
        let frame_cb = Arc::clone(frame_callback);
        appsink.set_callbacks(
            gst_app::AppSinkCallbacks::builder()
                .new_sample(move |sink| {
                    let sample = sink.pull_sample().map_err(|_| gstreamer::FlowError::Error)?;

                    if let Some(ref cb) = *frame_cb.lock().unwrap() {
                        cb(sample);
                    }

                    Ok(gstreamer::FlowSuccess::Ok)
                })
                .build(),
        );

        pipeline.add_many([&depay, &decoder, &convert, appsink.upcast_ref()])?;
        // `wait-for-keyframe` only works on whole access units.
        let access_units = gstreamer::Caps::builder("video/x-h264")
            .field("stream-format", "byte-stream")
            .field("alignment", "au")
            .build();
        depay.link_filtered(&decoder, &access_units)?;
        gstreamer::Element::link_many([&decoder, &convert, appsink.upcast_ref()])?;

        depay.sync_state_with_parent()?;
        decoder.sync_state_with_parent()?;
        convert.sync_state_with_parent()?;
        appsink.sync_state_with_parent()?;

        let sink_pad = depay
            .static_pad("sink")
            .context("No sink pad on depay")?;
        pad.link(&sink_pad)
            .context("Failed to link webrtcbin pad to depay")?;

        crate::trace_flow(pipeline, &["rtph264depay", "avdec_h264"]);
        info!("Video decoder chain linked successfully");
        Ok(())
    }

    /// Link an audio decoder chain to a webrtcbin pad.
    fn link_audio_decoder(
        pipeline: &gstreamer::Pipeline,
        pad: &gstreamer::Pad,
    ) -> Result<()> {
        let depay = gstreamer::ElementFactory::make("rtpopusdepay")
            .build()
            .context("Failed to create rtpopusdepay")?;

        let decoder = gstreamer::ElementFactory::make("opusdec")
            .build()
            .context("Failed to create opusdec")?;

        let convert = gstreamer::ElementFactory::make("audioconvert")
            .build()
            .context("Failed to create audioconvert")?;

        // Wi-Fi stalls deliver audio late, in bursts. Play it in arrival order
        // from a small cushion, and drop the oldest audio when the burst leaves
        // more than AUDIO_MAX_DELAY: a clocked sink would fall further behind
        // with every stall instead.
        let cushion = gstreamer::ElementFactory::make("queue")
            .property("max-size-time", AUDIO_MAX_DELAY.as_nanos() as u64)
            .property("max-size-buffers", 0u32)
            .property("max-size-bytes", 0u32)
            .property_from_str("leaky", "downstream")
            .build()
            .context("Failed to create audio queue")?;
        // Holding back the first buffer lets the cushion fill up.
        cushion
            .static_pad("src")
            .context("No src pad on audio queue")?
            .add_probe(gstreamer::PadProbeType::BUFFER, |_, _| {
                std::thread::sleep(AUDIO_CUSHION);
                gstreamer::PadProbeReturn::Remove
            });

        let sink = gstreamer::ElementFactory::make("pulsesink")
            .property("buffer-time", 60_000i64)
            .build()
            .or_else(|_| gstreamer::ElementFactory::make("autoaudiosink").build())
            .context("Failed to create audio sink")?;
        sink.set_property("sync", false);

        pipeline.add_many([&depay, &decoder, &convert, &cushion, &sink])?;
        gstreamer::Element::link_many([&depay, &decoder, &convert, &cushion, &sink])?;

        cushion.sync_state_with_parent()?;
        depay.sync_state_with_parent()?;
        decoder.sync_state_with_parent()?;
        convert.sync_state_with_parent()?;
        sink.sync_state_with_parent()?;

        let sink_pad = depay
            .static_pad("sink")
            .context("No sink pad on audio depay")?;
        pad.link(&sink_pad)
            .context("Failed to link webrtcbin pad to audio depay")?;

        info!("Audio decoder chain linked successfully");
        Ok(())
    }

    /// Media arrives through a TCP tunnel.
    pub fn use_tunnel(&self) {
        self.tunnelled.store(true, Ordering::Relaxed);
    }

    /// Get a reference to the webrtcbin element (for signaling).
    pub fn webrtcbin(&self) -> &gstreamer::Element {
        &self.webrtcbin
    }

    /// Get a reference to the underlying GStreamer pipeline.
    pub fn pipeline(&self) -> &gstreamer::Pipeline {
        &self.pipeline
    }

    /// Set a callback to receive decoded video frames.
    ///
    /// The callback receives a `gstreamer::Sample` containing an RGBA frame.
    pub fn set_frame_callback<F>(&self, callback: F)
    where
        F: Fn(gstreamer::Sample) + Send + 'static,
    {
        *self.frame_callback.lock().unwrap() = Some(Box::new(callback));
    }

    /// Start the pipeline.
    pub fn start(&self) -> Result<()> {
        info!("Starting client pipeline");
        self.pipeline
            .set_state(gstreamer::State::Playing)
            .context("Failed to set client pipeline to Playing")?;
        Ok(())
    }

    /// Stop the pipeline.
    pub fn stop(&self) -> Result<()> {
        info!("Stopping client pipeline");
        self.pipeline
            .set_state(gstreamer::State::Null)
            .context("Failed to set client pipeline to Null")?;
        Ok(())
    }
}

impl Drop for ClientPipeline {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gstreamer::State::Null);
    }
}
