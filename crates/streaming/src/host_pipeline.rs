//! Host-side GStreamer pipeline for screen capture, encoding, and WebRTC transmission.
//!
//! Pipeline architecture:
//! ```text
//! ximagesrc → videoconvert → x264enc (zerolatency) → rtph264pay → webrtcbin
//! pulsesrc  → audioconvert → opusenc               → rtpopuspay → webrtcbin
//! ```

use anyhow::{Context, Result};
use gstreamer::prelude::*;
use tracing::{debug, error, info};

/// Seconds between periodic keyframes. They are large and cause bursts; after
/// packet loss the client requests one explicitly (RTCP PLI).
const KEYFRAME_SECS: u32 = 10;

/// Supported H.264 video encoders with automatic hardware acceleration detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum H264Encoder {
    Nvenc,
    Vaapi,
    SoftwareX264,
}

impl H264Encoder {
    /// Test the encoder until GStreamer reports whether initialization succeeded.
    fn test_encoder(desc: &str) -> bool {
        let _ = gstreamer::init();
        if let Ok(pipeline) = gstreamer::parse::launch(desc) {
            let bus = match pipeline.bus() {
                Some(bus) => bus,
                None => return false,
            };

            if pipeline.set_state(gstreamer::State::Paused).is_err() {
                let _ = pipeline.set_state(gstreamer::State::Null);
                return false;
            }

            let mut initialized = false;
            for _ in 0..10 {
                let message = bus.timed_pop_filtered(
                    gstreamer::ClockTime::from_mseconds(500),
                    &[
                        gstreamer::MessageType::Error,
                        gstreamer::MessageType::AsyncDone,
                        gstreamer::MessageType::Eos,
                    ],
                );

                match message {
                    Some(message) => match message.view() {
                        gstreamer::MessageView::Error(error) => {
                        tracing::warn!(
                            "Encoder validation failed: {} ({:?})",
                            error.error(),
                            error.debug()
                        );
                        initialized = false;
                        break;
                        }
                        gstreamer::MessageView::AsyncDone(_)
                        | gstreamer::MessageView::Eos(_) => {
                            initialized = true;
                            break;
                        }
                        _ => {}
                    },
                    None => {}
                }
            }

            let _ = pipeline.set_state(gstreamer::State::Null);
            initialized
        } else {
            false
        }
    }

    /// Detect the best available video encoder on the system.
    pub fn detect_best() -> Self {
        if gstreamer::ElementFactory::find("nvh264enc").is_some()
            && std::path::Path::new("/dev/nvidia0").exists()
        {
            if Self::test_encoder(
                "videotestsrc num-buffers=1 ! videoconvert ! \
                 nvh264enc bitrate=1000 preset=default rc-mode=cbr bframes=0 \
                 gop-size=60 ! fakesink",
            ) {
                info!("Hardware video encoder detected and verified: NVIDIA NVENC (nvh264enc)");
                return H264Encoder::Nvenc;
            } else {
                tracing::warn!("NVIDIA GPU found but nvh264enc failed verification (driver preset incompatibility), falling back to x264enc");
            }
        }

        if gstreamer::ElementFactory::find("vaapih264enc").is_some()
            && std::path::Path::new("/dev/dri/renderD128").exists()
        {
            if Self::test_encoder("videotestsrc num-buffers=1 ! videoconvert ! vaapih264enc ! fakesink") {
                info!("Hardware video encoder detected and verified: VA-API (vaapih264enc)");
                return H264Encoder::Vaapi;
            } else {
                tracing::warn!("VA-API device found but vaapih264enc failed verification, falling back to x264enc");
            }
        }

        info!("Using software video encoder: x264enc (CPU ultrafast zero-latency)");
        H264Encoder::SoftwareX264
    }

    /// Return the GStreamer pipeline string for this encoder.
    pub fn to_pipeline_str(&self, bitrate_kbps: u32, framerate: u32) -> String {
        match self {
            H264Encoder::Nvenc => {
                format!(
                    "nvh264enc bitrate={bitrate} preset=default rc-mode=cbr bframes=0 gop-size={key_int}",
                    bitrate = bitrate_kbps,
                    key_int = framerate * KEYFRAME_SECS
                )
            }
            H264Encoder::Vaapi => {
                format!(
                    "vaapih264enc bitrate={bitrate} rate-control=cbr keyframe-period={key_int}",
                    bitrate = bitrate_kbps,
                    key_int = framerate * KEYFRAME_SECS
                )
            }
            H264Encoder::SoftwareX264 => {
                format!(
                    "x264enc tune=zerolatency speed-preset=ultrafast bitrate={bitrate} \
                     key-int-max={key_int} bframes=0 byte-stream=true vbv-buf-capacity=200",
                    bitrate = bitrate_kbps,
                    key_int = framerate * KEYFRAME_SECS
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BitrateController, H264Encoder, NetworkStats};

    #[test]
    fn bitrate_backs_off_on_congestion_and_recovers() {
        let mut c = BitrateController::new(15_000);
        let good = NetworkStats { rtt_ms: 5.0, loss: 0.0 };
        assert!(c.update(good).unwrap() > 4_000);
        let before = c.current();
        assert!(c.update(NetworkStats { rtt_ms: 300.0, loss: 0.0 }).unwrap() < before);
        let lossy = NetworkStats { rtt_ms: 5.0, loss: 0.5 };
        c.update(lossy);
        let once = c.current();
        c.update(lossy); // same report seen again
        assert_eq!(c.current(), once);
        for _ in 0..50 { c.update(NetworkStats { rtt_ms: 300.0, loss: 0.5 }); }
        assert_eq!(c.current(), 800);
        for _ in 0..200 { c.update(good); }
        assert_eq!(c.current(), 15_000);
    }

    #[test]
    fn nvenc_uses_driver_compatible_default_preset() {
        let pipeline = H264Encoder::Nvenc.to_pipeline_str(15_000, 60);
        assert!(pipeline.contains("preset=default"));
        assert!(!pipeline.contains("low-latency-hq"));
    }
}

/// One measurement of the path to the client.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NetworkStats {
    pub rtt_ms: f64,
    /// 0..=1
    pub loss: f64,
}

/// Worst `fraction-lost` over all remote-inbound streams in a stats reply.
fn loss_from_stats(reply: &gstreamer::StructureRef) -> Option<f64> {
    reply
        .iter()
        .filter_map(|(_, v)| v.get::<gstreamer::Structure>().ok())
        .filter_map(|s| s.get::<f64>("fraction-lost").ok())
        .reduce(f64::max)
}

/// Bitrate controller: back off quickly on congestion, probe up slowly.
#[derive(Debug)]
pub struct BitrateController {
    current: u32,
    max: u32,
    base_rtt: f64,
    last_loss: f64,
}

impl BitrateController {
    const MIN_KBPS: u32 = 800;
    const START_KBPS: u32 = 4_000;

    pub fn new(max: u32) -> Self {
        Self { current: Self::START_KBPS.min(max), max, base_rtt: f64::MAX, last_loss: 0.0 }
    }

    pub fn current(&self) -> u32 {
        self.current
    }

    /// Feed one measurement; returns the new bitrate if it should change.
    pub fn update(&mut self, s: NetworkStats) -> Option<u32> {
        if s.rtt_ms > 0.0 {
            self.base_rtt = self.base_rtt.min(s.rtt_ms);
        }
        let queueing = if self.base_rtt == f64::MAX { 0.0 } else { s.rtt_ms - self.base_rtt };
        // RTCP reports arrive every few seconds: act on each one only once.
        let new_loss = s.loss != self.last_loss;
        self.last_loss = s.loss;
        let next = if (new_loss && s.loss > 0.05) || queueing > 100.0 {
            self.current * 7 / 10
        } else if s.loss < 0.02 && queueing < 40.0 {
            self.current + self.current / 20
        } else {
            self.current
        }
        .clamp(Self::MIN_KBPS.min(self.max), self.max);
        (next != self.current).then(|| {
            self.current = next;
            next
        })
    }
}

/// Host-side streaming pipeline.
pub struct HostPipeline {
    pipeline: gstreamer::Pipeline,
    webrtcbin: gstreamer::Element,
    _bus_watch: gstreamer::bus::BusWatchGuard,
    encoder: H264Encoder,
}

impl HostPipeline {
    /// Create a new host pipeline with the given capture region and encoding parameters.
    pub fn new(
        startx: u32,
        starty: u32,
        width: u32,
        height: u32,
        framerate: u32,
        bitrate_kbps: u32,
        pipewire_props: Option<&str>,
    ) -> Result<Self> {
        gstreamer::init().context("Failed to initialize GStreamer")?;

        let endx = startx + width - 1;
        let endy = starty + height - 1;

        let encoder = H264Encoder::detect_best();
        let encoder_str = encoder.to_pipeline_str(bitrate_kbps, framerate);

        let video_src = if let Some(props) = pipewire_props {
            // The size caps matter: Mutter sizes the virtual monitor from the
            // negotiated format, so an unconstrained source yields a tiny monitor.
            //
            // `videorate` must only drop: when producing a constant rate it holds
            // each frame until the next one, and the compositor sends frames only
            // on damage, which would delay them up to a keepalive.
            format!(
                "pipewiresrc {props} do-timestamp=true keepalive-time=100 \
                 ! video/x-raw,width={width},height={height} \
                 ! videorate drop-only=true max-rate={framerate}"
            )
        } else {
            format!(
                "ximagesrc use-damage=false show-pointer=true \
                 startx={startx} starty={starty} endx={endx} endy={endy} \
                 ! video/x-raw,framerate={framerate}/1"
            )
        };

        // Build the pipeline description
        let pipeline_desc = format!(
            "{video_src} \
             ! queue leaky=downstream max-size-buffers=1 max-size-bytes=0 max-size-time=0 \
             ! videoconvert \
             ! {encoder_str} \
             ! rtph264pay config-interval=-1 pt=96 aggregate-mode=zero-latency \
             ! application/x-rtp,media=video,encoding-name=H264,payload=96 \
             ! webrtcbin name=sendrecv bundle-policy=max-bundle \
             \
             pulsesrc device=@DEFAULT_MONITOR@ \
             ! queue leaky=downstream max-size-time=60000000 max-size-bytes=0 max-size-buffers=0 \
             ! audioconvert \
             ! opusenc bitrate=128000 frame-size=10 \
             ! rtpopuspay pt=97 \
             ! application/x-rtp,media=audio,encoding-name=OPUS,payload=97 \
             ! sendrecv.",
            video_src = video_src,
            encoder_str = encoder_str,
        );

        info!("Creating host pipeline with encoder: {:?}", encoder);
        debug!("Pipeline: {}", pipeline_desc);

        let pipeline = gstreamer::parse::launch(&pipeline_desc)
            .context("Failed to parse host pipeline")?
            .downcast::<gstreamer::Pipeline>()
            .map_err(|_| anyhow::anyhow!("Pipeline is not a GstPipeline"))?;

        let webrtcbin = pipeline
            .by_name("sendrecv")
            .context("webrtcbin element 'sendrecv' not found in pipeline")?;

        crate::trace_flow(&pipeline, &["pipewiresrc", "videorate", "x264enc", "nvh264enc", "rtph264pay"]);

        // Disable STUN/TURN (not needed for LAN)
        webrtcbin.set_property_from_str("stun-server", "");

        // Retransmit lost packets (Wi-Fi) instead of showing corruption.
        for i in 0..2i32 {
            if let Some(t) = webrtcbin
                .emit_by_name::<Option<gstreamer::glib::Object>>("get-transceiver", &[&i])
            {
                t.set_property("do-nack", true);
            }
        }

        // Setup bus error handling
        let bus = pipeline.bus().context("No bus on pipeline")?;
        let pipeline_weak = pipeline.downgrade();
        let bus_watch = bus.add_watch(move |_, msg| {
            use gstreamer::MessageView;
            match msg.view() {
                MessageView::Error(err) => {
                    error!(
                        "GStreamer error from {:?}: {} ({:?})",
                        err.src().map(|s| s.path_string()),
                        err.error(),
                        err.debug()
                    );
                    if let Some(pipeline) = pipeline_weak.upgrade() {
                        let _ = pipeline.set_state(gstreamer::State::Null);
                    }
                }
                MessageView::Warning(warn) => {
                    debug!(
                        "GStreamer warning: {} ({:?})",
                        warn.error(),
                        warn.debug()
                    );
                }
                MessageView::StateChanged(sc) => {
                    if let Some(element) = sc.src() {
                        if element.type_() == gstreamer::Pipeline::static_type() {
                            info!(
                                "Pipeline state: {:?} → {:?}",
                                sc.old(),
                                sc.current()
                            );
                        }
                    }
                }
                _ => {}
            }
            gstreamer::glib::ControlFlow::Continue
        })
        .context("Failed to add bus watch")?;

        info!("Host pipeline created successfully");

        Ok(Self {
            pipeline,
            webrtcbin,
            _bus_watch: bus_watch,
            encoder,
        })
    }

    /// Get the active encoder type.
    pub fn encoder(&self) -> H264Encoder {
        self.encoder
    }

    /// Dynamically update video bitrate in kbps during active streaming.
    pub fn set_bitrate(&self, bitrate_kbps: u32) -> Result<()> {
        let encoder_names = ["x264enc", "nvh264enc", "vaapih264enc"];
        for element in self.pipeline.iterate_elements() {
            if let Ok(element) = element {
                if let Some(factory) = element.factory() {
                    if encoder_names.iter().any(|name| factory.name() == *name) {
                        element.set_property("bitrate", bitrate_kbps);
                        info!("Dynamically updated encoder bitrate to {} kbps", bitrate_kbps);
                        return Ok(());
                    }
                }
            }
        }
        anyhow::bail!("No active video encoder found in pipeline to update bitrate")
    }

    /// Fraction of packets (0..=1) the receiver reported lost, if known yet.
    pub async fn packet_loss(&self) -> Option<f64> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let promise = gstreamer::Promise::with_change_func(move |reply| {
            let stats = reply.ok().flatten().and_then(loss_from_stats);
            let _ = tx.send(stats);
        });
        self.webrtcbin
            .emit_by_name::<()>("get-stats", &[&None::<gstreamer::Pad>, &promise]);
        rx.await.ok().flatten()
    }

    /// Get a reference to the webrtcbin element (for signaling).
    pub fn webrtcbin(&self) -> &gstreamer::Element {
        &self.webrtcbin
    }

    /// Get a reference to the underlying GStreamer pipeline.
    pub fn pipeline(&self) -> &gstreamer::Pipeline {
        &self.pipeline
    }

    /// Create a WebRTC data channel for input forwarding.
    pub fn create_input_data_channel(&self) -> Result<()> {
        let structure = gstreamer::Structure::builder("data-channel")
            .field("ordered", true)
            .field("max-retransmits", 0i32)
            .field("label", "input")
            .build();

        self.webrtcbin
            .emit_by_name::<Option<gstreamer::glib::Object>>(
                "create-data-channel",
                &[&"input", &structure],
            );

        info!("Created 'input' data channel");
        Ok(())
    }

    /// Start the pipeline (set to Playing state).
    pub fn start(&self) -> Result<()> {
        info!("Starting host pipeline");
        self.pipeline
            .set_state(gstreamer::State::Playing)
            .context("Failed to set pipeline to Playing")?;
        Ok(())
    }

    /// Stop the pipeline (set to Null state).
    pub fn stop(&self) -> Result<()> {
        info!("Stopping host pipeline");
        self.pipeline
            .set_state(gstreamer::State::Null)
            .context("Failed to set pipeline to Null")?;
        Ok(())
    }

    /// Update the capture region dynamically.
    pub fn set_capture_region(
        &self,
        startx: u32,
        starty: u32,
        width: u32,
        height: u32,
    ) -> Result<()> {
        // Find ximagesrc in the pipeline
        let iter = self.pipeline.iterate_sources();
        for element in iter {
            if let Ok(element) = element {
                if element.factory().map(|f| f.name() == "ximagesrc").unwrap_or(false) {
                    element.set_property("startx", startx);
                    element.set_property("starty", starty);
                    element.set_property("endx", startx + width - 1);
                    element.set_property("endy", starty + height - 1);
                    info!("Updated capture region: {}x{} at ({}, {})", width, height, startx, starty);
                    return Ok(());
                }
            }
        }
        anyhow::bail!("ximagesrc element not found in pipeline")
    }
}

impl Drop for HostPipeline {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gstreamer::State::Null);
    }
}
