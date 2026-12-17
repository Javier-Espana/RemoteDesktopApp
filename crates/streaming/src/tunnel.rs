//! Carries WebRTC's UDP datagrams over a TCP connection.
//!
//! Wi-Fi links were measured losing hundreds of consecutive UDP packets at any
//! bitrate, which breaks the picture for seconds; TCP repairs that in
//! milliseconds. (libnice's own ICE-TCP proved unreliable.) Each side runs a
//! local UDP relay and gives webrtcbin the relay's address as the only remote
//! candidate, so media stays DTLS-SRTP encrypted end to end.
//!
//! Wire format: a token line, then `u16` big-endian length + datagram, repeated.

use anyhow::{bail, Context, Result};
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{info, warn};

const TOKEN_LEN: usize = 32;
const MAX_DATAGRAM: usize = 2048;
/// Beyond this the connection is stuck; drop rather than grow without bound.
const MAX_BACKLOG: usize = 2 * 1024 * 1024;

/// A running tunnel; closes when dropped.
pub struct Tunnel {
    relay: SocketAddr,
    backlog: Arc<AtomicUsize>,
    tasks: Vec<JoinHandle<()>>,
}

/// A host waiting for the client's media connection.
pub struct PendingTunnel {
    listener: TcpListener,
    pub port: u16,
    pub token: String,
}

impl PendingTunnel {
    /// Listen on the address the client already reached us at.
    pub async fn listen(mut local: SocketAddr) -> Result<Self> {
        local.set_port(0);
        let listener = TcpListener::bind(local).await.context("media listener")?;
        let port = listener.local_addr()?.port();
        let token = format!("{:032x}", rand::random::<u128>());
        Ok(Self { listener, port, token })
    }

    /// Wait for the client; connections without the token are ignored.
    pub async fn accept(self, timeout: Duration) -> Result<Tunnel> {
        tokio::time::timeout(timeout, async {
            loop {
                let (mut stream, peer) = self.listener.accept().await?;
                let mut token = [0u8; TOKEN_LEN];
                let read = stream.read_exact(&mut token);
                match tokio::time::timeout(Duration::from_secs(1), read).await {
                    Ok(Ok(_)) if token == self.token.as_bytes() => {
                        return Tunnel::start(stream).await;
                    }
                    _ => warn!("Rejected media connection from {}", peer),
                }
            }
        })
        .await
        .context("client did not open the media connection")?
    }
}

impl Tunnel {
    pub async fn connect(addr: SocketAddr, token: &str) -> Result<Self> {
        if token.len() != TOKEN_LEN {
            bail!("bad media token");
        }
        let mut stream = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr))
            .await
            .context("media connection timed out")??;
        stream.write_all(token.as_bytes()).await?;
        Self::start(stream).await
    }

    async fn start(stream: TcpStream) -> Result<Self> {
        stream.set_nodelay(true)?;
        // Keep unsent data here, where it can be counted, not in the kernel.
        let lowat: libc::c_int = 32 * 1024;
        // SAFETY: valid fd and a properly sized option value.
        unsafe {
            libc::setsockopt(
                stream.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_NOTSENT_LOWAT,
                &lowat as *const _ as *const libc::c_void,
                std::mem::size_of_val(&lowat) as libc::socklen_t,
            );
        }
        let ip = stream.local_addr()?.ip();
        let udp = Arc::new(UdpSocket::bind((ip, 0)).await.context("media relay")?);
        let relay = udp.local_addr()?;
        info!("Media over TCP: {} <-> {}", relay, stream.peer_addr()?);

        let (mut tcp_rx, mut tcp_tx) = stream.into_split();
        let backlog = Arc::new(AtomicUsize::new(0));
        // webrtcbin's own socket, learnt from its first packet.
        let webrtc: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
        let (queue_tx, mut queue_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        let (u, w, b) = (Arc::clone(&udp), Arc::clone(&webrtc), Arc::clone(&backlog));
        let collect = tokio::spawn(async move {
            let mut buf = [0u8; MAX_DATAGRAM];
            loop {
                let Ok((n, from)) = u.recv_from(&mut buf).await else { continue };
                // Only this machine may use the relay.
                if from.ip() != ip {
                    continue;
                }
                *w.lock().unwrap() = Some(from);
                if b.load(Ordering::Relaxed) > MAX_BACKLOG {
                    continue;
                }
                let mut msg = Vec::with_capacity(n + 2);
                msg.extend_from_slice(&(n as u16).to_be_bytes());
                msg.extend_from_slice(&buf[..n]);
                b.fetch_add(msg.len(), Ordering::Relaxed);
                if queue_tx.send(msg).is_err() {
                    break;
                }
            }
        });
        let b = Arc::clone(&backlog);
        let send = tokio::spawn(async move {
            while let Some(msg) = queue_rx.recv().await {
                if tcp_tx.write_all(&msg).await.is_err() {
                    break;
                }
                b.fetch_sub(msg.len(), Ordering::Relaxed);
            }
        });
        let receive = tokio::spawn(async move {
            let mut buf = [0u8; MAX_DATAGRAM];
            while let Ok(n) = tcp_rx.read_u16().await {
                let n = n as usize;
                if n > MAX_DATAGRAM || tcp_rx.read_exact(&mut buf[..n]).await.is_err() {
                    break;
                }
                let to = *webrtc.lock().unwrap();
                if let Some(to) = to {
                    let _ = udp.send_to(&buf[..n], to).await;
                }
            }
        });
        Ok(Self { relay, backlog, tasks: vec![collect, send, receive] })
    }

    /// Bytes waiting for the network.
    pub fn backlog(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.backlog)
    }

    /// ICE candidate pointing webrtcbin at the local relay.
    pub fn candidate(&self) -> String {
        format!(
            "candidate:1 1 UDP 2015363327 {} {} typ host",
            self.relay.ip(),
            self.relay.port()
        )
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.tasks.iter().for_each(|t| t.abort());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn datagrams_cross_both_ways_and_bad_tokens_are_rejected() {
        let pending = PendingTunnel::listen("127.0.0.1:0".parse().unwrap()).await.unwrap();
        let addr = SocketAddr::from(([127, 0, 0, 1], pending.port));
        let token = pending.token.clone();
        let host = tokio::spawn(pending.accept(Duration::from_secs(3)));
        let _bad = Tunnel::connect(addr, &"0".repeat(TOKEN_LEN)).await;
        let client = Tunnel::connect(addr, &token).await.unwrap();
        let host = host.await.unwrap().unwrap();

        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut buf = [0u8; 100];
        // Teaches the client relay where b is; may be lost, as a is unknown yet.
        b.send_to(b"hi", client.relay).await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        a.send_to(b"video", host.relay).await.unwrap();
        assert_eq!(b.recv(&mut buf).await.unwrap(), 5);
        b.send_to(b"rtcp", client.relay).await.unwrap();
        let n = a.recv(&mut buf).await.unwrap();
        assert_eq!(&buf[..n], b"rtcp");
    }
}
