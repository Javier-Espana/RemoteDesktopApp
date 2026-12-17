//! Headless command-line interface.
//!
//! Everything the GUI does can be driven from a terminal, so the app can be
//! tested (also over SSH) without clicking:
//!
//! ```text
//! screenextend-app info
//! screenextend-app discover [--secs N]
//! screenextend-app host   [--pin 1234] [--duration SECS]
//! screenextend-app client <ip> <pin> [--duration SECS] [--script SCRIPT] [--save-frame out.ppm]
//! ```
//!
//! Script actions (`;` separated): `move:x,y` (0..1), `click`, `rclick`,
//! `down` / `up` (left button), `key:evdevcode`, `keydown:code` / `keyup:code`,
//! `wait:ms`, `sweep`.

use crate::host_view::HostView;
use crate::session::{run_client_session, Frame};
use gtk4::glib;
use screenextend_common::config::{AppConfig, SessionType};
use screenextend_common::protocol::{InputEvent, MouseButton, DEFAULT_SIGNALING_PORT};
use screenextend_discovery::mdns::{DiscoveryEvent, DiscoveryService};
use screenextend_streaming::host_pipeline::H264Encoder;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

pub const COMMANDS: &[&str] = &["info", "discover", "host", "client", "help"];

const USAGE: &str = "\
Usage: screenextend-app [COMMAND]

No command starts the graphical interface. Commands (headless):
  info                         session type, IPs, detected encoder
  discover [--secs N]          list hosts found through mDNS
  host [--pin 1234] [--duration SECS] [--max-bitrate KBPS] [--fps N]
                               share the virtual monitor; prints PIN=<pin>
  client <ip> <pin> [--duration SECS] [--script SCRIPT] [--save-frame FILE.ppm]
                               [--frames-dir DIR]  (dump a frame every 40 ms, named by ms)
                               connect, print frame stats, send scripted input
Script actions, ';'-separated: move:x,y  click  rclick  down  up  key:CODE  keydown:CODE  keyup:CODE  wait:MS  sweep";

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

pub fn run(args: Vec<String>) -> gtk4::glib::ExitCode {
    let code = match args[0].as_str() {
        "info" => cmd_info(),
        "discover" => glib::MainContext::default().block_on(cmd_discover(&args)),
        "host" => glib::MainContext::default().block_on(cmd_host(&args)),
        "client" => glib::MainContext::default().block_on(cmd_client(&args)),
        _ => {
            println!("{USAGE}");
            0
        }
    };
    gtk4::glib::ExitCode::from(code as i32)
}

fn cmd_info() -> u8 {
    println!("session   : {}", SessionType::detect());
    println!(
        "ips       : {}",
        screenextend_discovery::get_local_ips().iter().map(|i| i.to_string()).collect::<Vec<_>>().join(", ")
    );
    println!("encoder   : {:?}", H264Encoder::detect_best());
    println!("port      : {DEFAULT_SIGNALING_PORT}");
    0
}

async fn cmd_discover(args: &[String]) -> u8 {
    let secs: u64 = flag(args, "--secs").and_then(|s| s.parse().ok()).unwrap_or(5);
    let (tx, mut rx) = mpsc::channel(32);
    let svc = match DiscoveryService::new("cli", DEFAULT_SIGNALING_PORT, tx) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("mDNS error: {e:#}");
            return 1;
        }
    };
    if let Err(e) = svc.start_browsing() {
        eprintln!("browse error: {e:#}");
        return 1;
    }
    let end = Instant::now() + Duration::from_secs(secs);
    let mut found = 0;
    while let Ok(Some(ev)) = tokio::time::timeout(end.saturating_duration_since(Instant::now()), rx.recv()).await {
        if let DiscoveryEvent::PeerDiscovered(p) = ev {
            println!("PEER {:?}", p);
            found += 1;
        }
    }
    println!("RESULT peers={found}");
    if found > 0 { 0 } else { 1 }
}

async fn cmd_host(args: &[String]) -> u8 {
    let running = Arc::new(AtomicBool::new(true));
    if let Some(d) = flag(args, "--duration").and_then(|s| s.parse::<u64>().ok()) {
        let r = Arc::clone(&running);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(d)).await;
            r.store(false, Ordering::SeqCst);
        });
    }
    let r = Arc::clone(&running);
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        r.store(false, Ordering::SeqCst);
    });

    let mut config = AppConfig::default();
    if let Some(v) = flag(args, "--max-bitrate").and_then(|s| s.parse().ok()) {
        config.video_bitrate_kbps = v;
    }
    if let Some(v) = flag(args, "--fps").and_then(|s| s.parse().ok()) {
        config.framerate = v;
    }

    let res = HostView::run_host_service(
        running,
        |t| println!("STATUS {t}"),
        |p| println!("PIN={p}"),
        flag(args, "--pin"),
        config,
    )
    .await;
    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("ERROR {e:#}");
            1
        }
    }
}

/// One step of an input script.
fn parse_script(script: &str) -> Vec<Step> {
    script
        .split(';')
        .filter_map(|raw| {
            let raw = raw.trim();
            let (name, arg) = raw.split_once(':').unwrap_or((raw, ""));
            Some(match name {
                "move" => {
                    let (x, y) = arg.split_once(',')?;
                    Step::Ev(InputEvent::MouseMoveAbsolute { x: x.parse().ok()?, y: y.parse().ok()? })
                }
                "click" => Step::Click(MouseButton::Left),
                "rclick" => Step::Click(MouseButton::Right),
                "down" => Step::Ev(InputEvent::MouseButton { button: MouseButton::Left, pressed: true }),
                "up" => Step::Ev(InputEvent::MouseButton { button: MouseButton::Left, pressed: false }),
                "key" => {
                    let code: u32 = arg.parse().ok()?;
                    Step::Key(code)
                }
                "keydown" | "keyup" => Step::Ev(InputEvent::Key {
                    keycode: arg.parse().ok()?,
                    pressed: name == "keydown",
                }),
                "wait" => Step::Wait(arg.parse().ok()?),
                "sweep" => Step::Sweep,
                "" => return None,
                other => {
                    eprintln!("unknown script action: {other}");
                    return None;
                }
            })
        })
        .collect()
}

enum Step {
    Ev(InputEvent),
    Click(MouseButton),
    Key(u32),
    Wait(u64),
    Sweep,
}

async fn play_script(steps: Vec<Step>, tx: mpsc::Sender<InputEvent>, started: Instant) {
    // Give the stream a moment to start before sending input.
    tokio::time::sleep(Duration::from_secs(2)).await;
    for step in steps {
        match step {
            Step::Ev(e) => {
                println!("INPUT t={}ms {:?}", started.elapsed().as_millis(), e);
                let _ = tx.send(e).await;
            }
            Step::Click(button) => {
                let _ = tx.send(InputEvent::MouseButton { button, pressed: true }).await;
                tokio::time::sleep(Duration::from_millis(60)).await;
                let _ = tx.send(InputEvent::MouseButton { button, pressed: false }).await;
            }
            Step::Key(keycode) => {
                let _ = tx.send(InputEvent::Key { keycode, pressed: true }).await;
                tokio::time::sleep(Duration::from_millis(40)).await;
                let _ = tx.send(InputEvent::Key { keycode, pressed: false }).await;
            }
            Step::Wait(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
            Step::Sweep => {
                // Left -> right across the middle, then top -> bottom.
                for i in 0..=40 {
                    let x = i as f64 / 40.0;
                    let _ = tx.send(InputEvent::MouseMoveAbsolute { x, y: 0.5 }).await;
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                for i in 0..=40 {
                    let y = i as f64 / 40.0;
                    let _ = tx.send(InputEvent::MouseMoveAbsolute { x: 0.5, y }).await;
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
            }
        }
    }
}

fn save_ppm(path: &str, f: &Frame) {
    let (w, h, data) = f;
    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    for px in data.chunks_exact(4) {
        out.extend_from_slice(&px[..3]);
    }
    if let Err(e) = std::fs::write(path, out) {
        eprintln!("could not save frame: {e}");
    }
}

async fn cmd_client(args: &[String]) -> u8 {
    let (Some(ip), Some(pin)) = (args.get(1), args.get(2)) else {
        println!("{USAGE}");
        return 2;
    };
    let addr: SocketAddr = match format!("{ip}:{DEFAULT_SIGNALING_PORT}").parse() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("invalid IP: {e}");
            return 2;
        }
    };
    let duration: u64 = flag(args, "--duration").and_then(|s| s.parse().ok()).unwrap_or(15);
    let save = flag(args, "--save-frame");

    let (input_tx, input_rx) = mpsc::channel::<InputEvent>(256);
    let started = Instant::now();
    let frames_dir = flag(args, "--frames-dir");
    let mut last_dump = Instant::now();
    if let Some(script) = flag(args, "--script") {
        tokio::spawn(play_script(parse_script(&script), input_tx.clone(), started));
    }
    let input_rx = Arc::new(tokio::sync::Mutex::new(input_rx));
    let running = Arc::new(AtomicBool::new(true));
    let (frame_tx, mut frame_rx) = mpsc::channel::<Frame>(2);

    let session = run_client_session(
        addr,
        pin,
        input_rx,
        Arc::clone(&running),
        frame_tx,
        |t| println!("STATUS {t}"),
        || println!("CONNECTED"),
    );
    tokio::pin!(session);

    let deadline = tokio::time::sleep(Duration::from_secs(duration));
    tokio::pin!(deadline);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let (mut total, mut window) = (0u64, 0u64);
    let mut first_frame_at: Option<Duration> = None;
    let mut last: Option<Frame> = None;
    let mut result: Result<(), String> = Ok(());

    loop {
        tokio::select! {
            r = &mut session => {
                if let Err(e) = r { result = Err(format!("{e:#}")); }
                break;
            }
            Some(f) = frame_rx.recv() => {
                total += 1;
                window += 1;
                first_frame_at.get_or_insert(started.elapsed());
                if let Some(dir) = &frames_dir {
                    if last_dump.elapsed() >= Duration::from_millis(40) {
                        last_dump = Instant::now();
                        // Off the main thread: it also answers the host's pings.
                        let path = format!("{dir}/{:06}.ppm", started.elapsed().as_millis());
                        let frame = f.clone();
                        tokio::task::spawn_blocking(move || save_ppm(&path, &frame));
                    }
                }
                last = Some(f);
            }
            _ = tick.tick() => {
                if let Some((w, h, _)) = &last {
                    println!("FRAMES size={w}x{h} fps={window}");
                } else {
                    println!("FRAMES none yet");
                }
                window = 0;
            }
            _ = &mut deadline => {
                running.store(false, Ordering::SeqCst);
                // Let the session loop wind down.
                let _ = tokio::time::timeout(Duration::from_secs(3), &mut session).await;
                break;
            }
        }
    }

    if let (Some(path), Some(f)) = (&save, &last) {
        save_ppm(path, f);
    }
    let secs = started.elapsed().as_secs_f64().max(0.001);
    let (size, ) = (last.as_ref().map(|(w, h, _)| format!("{w}x{h}")).unwrap_or_else(|| "none".into()),);
    println!(
        "RESULT frames={total} size={size} avg_fps={:.1} first_frame_ms={}",
        total as f64 / secs,
        first_frame_at.map(|d| d.as_millis().to_string()).unwrap_or_else(|| "none".into())
    );
    if let Err(e) = result {
        eprintln!("ERROR {e}");
        return 1;
    }
    if total > 0 { 0 } else { 1 }
}
