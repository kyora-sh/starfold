//! A viewer's media channel (--listen-media-tcp): its video and audio on a TCP connection
//! of their own, beside the WebSocket that keeps everything else (input, acks, keyframe
//! requests, the clipboard, negotiation).
//!
//! A viewer sends `media,tcp` on its WebSocket and gets `{"t":"media-offer","tcp":<port>,
//! "token":"<64 hex digits>"}` back, or `{"t":"media-offer"}` from a server without the
//! listener. It connects to that port and sends the token, 64 bytes, within 5 s. A token is
//! good once, for 10 s, for that viewer only, and the connection lasts no longer than the
//! viewer's WebSocket. From then on every video and audio message the WebSocket would have
//! carried comes on the connection as a 4-byte big-endian length and the message, and the
//! WebSocket says `{"t":"media","on":"tcp"}`; when the connection ends the media goes back
//! to the WebSocket, from a keyframe, with `{"t":"media","on":"ws"}`.
//!
//! The connection is not encrypted and does not pass through a TLS proxy in front of the
//! WebSocket: it is for loopback, a LAN or a tunnel.

use crate::hub::{Client, Hub, Out};
use bytes::Bytes;
use parking_lot::Mutex;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

pub const TOKEN_LEN: usize = 64;
const TOKEN_TTL: Duration = Duration::from_secs(10);
const TOKEN_WAIT: Duration = Duration::from_secs(5);

struct Pending {
    token: [u8; TOKEN_LEN],
    client: Weak<Client>,
    until: Instant,
}

/// The media listener and the tokens it has handed out.
pub struct Tcp {
    port: u16,
    pending: Mutex<Vec<Pending>>,
}

/// Equal without returning early, so a guess learns nothing from the time it took.
fn same(a: &[u8; TOKEN_LEN], b: &[u8]) -> bool {
    b.len() == TOKEN_LEN && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

impl Tcp {
    pub fn new(port: u16) -> Arc<Self> {
        Arc::new(Tcp {
            port,
            pending: Mutex::new(Vec::new()),
        })
    }

    /// A new token for `c`, replacing one it was given before, and the offer that carries it.
    pub fn offer(&self, c: &Arc<Client>) -> String {
        let mut raw = [0u8; TOKEN_LEN / 2];
        getrandom::fill(&mut raw).expect("random media token");
        let mut token = [0u8; TOKEN_LEN];
        for (i, b) in raw.iter().enumerate() {
            token[2 * i] = b"0123456789abcdef"[(b >> 4) as usize];
            token[2 * i + 1] = b"0123456789abcdef"[(b & 15) as usize];
        }
        let now = Instant::now();
        let mut p = self.pending.lock();
        p.retain(|t| {
            t.until > now && t.client.strong_count() > 0 && t.client.as_ptr() != Arc::as_ptr(c)
        });
        p.push(Pending {
            token,
            client: Arc::downgrade(c),
            until: now + TOKEN_TTL,
        });
        format!(
            r#"{{"t":"media-offer","tcp":{},"token":"{}"}}"#,
            self.port,
            std::str::from_utf8(&token).expect("hex")
        )
    }

    /// The viewer `token` was given to, if it is still good; the token is spent either way.
    fn redeem(&self, token: &[u8]) -> Option<Arc<Client>> {
        let now = Instant::now();
        let mut p = self.pending.lock();
        let mut found = None;
        for (i, t) in p.iter().enumerate() {
            if same(&t.token, token) {
                found = Some(i);
            }
        }
        let t = p.remove(found?);
        p.retain(|t| t.until > now);
        (t.until > now).then(|| t.client.upgrade()).flatten()
    }
}

/// Accepts media connections on `l` for as long as the server runs.
pub async fn serve(l: TcpListener, tcp: Arc<Tcp>, hub: Arc<Hub>) {
    loop {
        let (s, peer) = match l.accept().await {
            Ok(a) => a,
            Err(e) => {
                log::warn!("--listen-media-tcp: accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let (tcp, hub) = (tcp.clone(), hub.clone());
        tokio::spawn(async move {
            if let Err(e) = connection(s, &tcp, &hub).await {
                log::info!("media connection from {peer}: {e}");
            }
        });
    }
}

async fn connection(mut s: TcpStream, tcp: &Tcp, hub: &Hub) -> std::io::Result<()> {
    let mut token = [0u8; TOKEN_LEN];
    tokio::time::timeout(TOKEN_WAIT, s.read_exact(&mut token))
        .await
        .map_err(|_| std::io::Error::other("no token within 5 s"))??;
    let Some(c) = tcp.redeem(&token) else {
        return Err(std::io::Error::other("refused: not a token handed out"));
    };
    s.set_nodelay(true)?;
    let (tx, rx) = mpsc::unbounded_channel::<Bytes>();
    let ours = tx.downgrade();
    *c.media.lock() = Some(tx);
    if !hub.clients.lock().iter().any(|x| Arc::ptr_eq(x, &c)) {
        c.media.lock().take();
        return Err(std::io::Error::other("its viewer has gone"));
    }
    log::info!("client {} media on tcp", c.id);
    c.send(Out::Text(r#"{"t":"media","on":"tcp"}"#.into()));
    let id = c.id;
    let weak = Arc::downgrade(&c);
    drop(c);
    let r = pump(s, rx).await;
    if let (Some(c), Some(ours)) = (weak.upgrade(), ours.upgrade()) {
        let mut m = c.media.lock();
        if m.as_ref().is_some_and(|m| m.same_channel(&ours)) {
            *m = None;
            drop(m);
            back_to_websocket(hub, &c);
        }
    }
    log::info!("client {id} media connection closed");
    r
}

/// Writes what the viewer's media sender queues until the sender is dropped (the viewer
/// left, or another media connection took its place) or the peer closes.
async fn pump(s: TcpStream, mut rx: mpsc::UnboundedReceiver<Bytes>) -> std::io::Result<()> {
    let (mut r, w) = s.into_split();
    let mut w = BufWriter::new(w);
    let mut sink = [0u8; 256];
    loop {
        let m = tokio::select! {
            m = rx.recv() => match m {
                Some(m) => m,
                None => break,
            },
            n = r.read(&mut sink) => match n {
                Ok(0) | Err(_) => break,
                Ok(_) => continue,
            },
        };
        w.write_all(&(m.len() as u32).to_be_bytes()).await?;
        w.write_all(&m).await?;
        if rx.is_empty() {
            w.flush().await?;
        }
    }
    let _ = w.shutdown().await;
    Ok(())
}

/// Frames that were on the closed connection are lost: the viewer starts over from a
/// keyframe on its WebSocket.
fn back_to_websocket(hub: &Hub, c: &Client) {
    c.inflight.lock().clear();
    c.started.store(false, Ordering::Relaxed);
    c.needs_keyframe.store(true, Ordering::Relaxed);
    c.send(Out::Text(r#"{"t":"media","on":"ws"}"#.into()));
    hub.wake();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(offer: &str) -> Vec<u8> {
        let v: serde_json::Value = serde_json::from_str(offer).unwrap();
        v["token"].as_str().unwrap().as_bytes().to_vec()
    }

    #[test]
    fn a_token_is_good_once_for_its_viewer() {
        let hub = Hub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let tcp = Tcp::new(7000);
        let offer = tcp.offer(&c);
        assert!(
            offer.starts_with(r#"{"t":"media-offer","tcp":7000,"token":""#),
            "{offer}"
        );
        let t = token(&offer);
        assert_eq!(t.len(), TOKEN_LEN);
        let mut wrong = t.clone();
        wrong[0] = if wrong[0] == b'0' { b'1' } else { b'0' };
        assert!(tcp.redeem(&wrong).is_none());
        assert!(tcp.redeem(&t[..TOKEN_LEN - 1]).is_none());
        assert!(Arc::ptr_eq(&tcp.redeem(&t).unwrap(), &c));
        assert!(tcp.redeem(&t).is_none());
    }

    #[test]
    fn a_new_offer_spends_the_old_one_and_tokens_differ() {
        let hub = Hub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let tcp = Tcp::new(7000);
        let first = token(&tcp.offer(&c));
        let second = token(&tcp.offer(&c));
        assert_ne!(first, second);
        assert!(tcp.redeem(&first).is_none());
        assert!(tcp.redeem(&second).is_some());
    }

    #[test]
    fn a_token_of_a_viewer_that_left_or_expired_is_refused() {
        let hub = Hub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let tcp = Tcp::new(7000);
        let t = token(&tcp.offer(&c));
        hub.remove_client(c.id);
        drop(c);
        assert!(tcp.redeem(&t).is_none());

        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let t = token(&tcp.offer(&c));
        tcp.pending.lock()[0].until = Instant::now() - Duration::from_millis(1);
        assert!(tcp.redeem(&t).is_none());
    }
}
