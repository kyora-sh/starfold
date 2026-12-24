//! A viewer's media channel (--listen-media-tcp): its video and audio on a TCP connection
//! of their own, beside the WebSocket that keeps everything else (input, acks, keyframe
//! requests, the clipboard, negotiation).
//!
//! A viewer sends `media,tcp` on its WebSocket, which makes it a protocol 2 viewer if it
//! has not said yet, and gets `{"t":"media-offer","tcp":<port>,"token":"<64 hex digits>"}`
//! back, or `{"t":"media-offer"}` from a server without the listener and on protocol 1
//! (whose frames carry no epoch to line them up with the hellos on the WebSocket). It
//! connects to that port and sends the token, 64 bytes, within 5 s. A token is good once,
//! for 10 s, for that viewer only, and the connection lasts no longer than the viewer's
//! WebSocket; a connection with a newer offer's token replaces the one before it, which
//! the server closes, and one with an older offer's token is refused. A viewer may ask
//! again on the same WebSocket, 8 times at once and then once a second; a request beyond
//! that gets no answer.
//!
//! On the switch the WebSocket says `{"t":"media","on":"tcp"}`, after whatever media it
//! had queued, and audio at once and video from a keyframe come on the connection, each
//! message as a 4-byte big-endian length and the message (without --framed's kind byte).
//! The two connections race, so a viewer takes media from the WebSocket until it reads
//! that notice, holding what the connection brings meanwhile, and from the connection only
//! after it. It may instead take the first keyframe of its current epoch on the connection as
//! the switch, and then drops the media the WebSocket still brings. When the connection ends
//! the server says `{"t":"media","on":"ws"}` and media resumes on the WebSocket after it,
//! video again from a keyframe; nothing more from the old connection counts. A viewer that
//! finds its connection gone before the server does sends `media,ws`, and the server does
//! the same at once.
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
use tokio::sync::{mpsc, oneshot};

/// Where a viewer's video and audio go.
#[derive(Default)]
pub enum Slot {
    #[default]
    Ws,
    Tcp(Link),
    /// On QUIC (quic.rs).
    Quic(Link),
    /// Its WebSocket has ended: no media connection attaches any more.
    Closed,
}

impl Slot {
    pub fn link(&self) -> Option<&Link> {
        match self {
            Slot::Tcp(l) | Slot::Quic(l) => Some(l),
            Slot::Ws | Slot::Closed => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Slot::Tcp(_) => "tcp",
            Slot::Quic(_) => "quic",
            Slot::Ws | Slot::Closed => "ws",
        }
    }
}

/// A live media connection as its viewer holds it: dropping it ends the connection at
/// once, whatever it is writing, and what was queued for it with it.
pub struct Link {
    tx: mpsc::UnboundedSender<Bytes>,
    _stop: oneshot::Sender<()>,
}

impl Link {
    pub fn send(&self, b: Bytes) {
        let _ = self.tx.send(b);
    }
}

/// How often a viewer may ask for a media connection: `ASKS` times at once, then once per
/// `ASK_EVERY`.
const ASKS: u32 = 8;
const ASK_EVERY: Duration = Duration::from_secs(1);

/// A viewer's requests for a media connection, as the time by which one per `ASK_EVERY` would
/// have covered them all.
#[derive(Default)]
pub struct Asks(Mutex<Option<Instant>>);

impl Asks {
    /// Whether a request at `now` gets an answer.
    pub fn allow(&self, now: Instant) -> bool {
        let mut covered = self.0.lock();
        let next = covered.map_or(now, |t| t.max(now)) + ASK_EVERY;
        let ok = next <= now + ASK_EVERY * ASKS;
        if ok {
            *covered = Some(next);
        }
        ok
    }
}

pub const TOKEN_LEN: usize = 64;
const TOKEN_TTL: Duration = Duration::from_secs(10);
pub const TOKEN_WAIT: Duration = Duration::from_secs(5);

struct Pending {
    token: [u8; TOKEN_LEN],
    client: Weak<Client>,
    offer: u64,
    until: Instant,
}

/// The tokens a media listener has handed out.
#[derive(Default)]
pub struct Tokens {
    pending: Mutex<Vec<Pending>>,
}

/// The media listener on TCP and its tokens.
pub struct Tcp {
    port: u16,
    tokens: Tokens,
}

/// Equal without returning early, so a guess learns nothing from the time it took.
fn same(a: &[u8; TOKEN_LEN], b: &[u8]) -> bool {
    b.len() == TOKEN_LEN && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

impl Tcp {
    pub fn new(port: u16) -> Arc<Self> {
        Arc::new(Tcp {
            port,
            tokens: Tokens::default(),
        })
    }

    /// A new token for `c`, replacing one it was given before, and the offer that carries it.
    pub fn offer(&self, c: &Arc<Client>) -> String {
        format!(
            r#"{{"t":"media-offer","tcp":{},"token":"{}"}}"#,
            self.port,
            self.tokens.issue(c)
        )
    }
}

impl Tokens {
    /// A new token for `c`, as 64 hex digits, replacing one it was given before; it is
    /// `c`'s latest offer from now on, whichever transport made it.
    pub fn issue(&self, c: &Arc<Client>) -> String {
        let mut raw = [0u8; TOKEN_LEN / 2];
        getrandom::fill(&mut raw).expect("random media token");
        let mut token = [0u8; TOKEN_LEN];
        for (i, b) in raw.iter().enumerate() {
            token[2 * i] = b"0123456789abcdef"[(b >> 4) as usize];
            token[2 * i + 1] = b"0123456789abcdef"[(b & 15) as usize];
        }
        let offer = {
            let _m = c.media.lock();
            c.media_offer.fetch_add(1, Ordering::Relaxed) + 1
        };
        let now = Instant::now();
        let mut p = self.pending.lock();
        p.retain(|t| {
            t.until > now && t.client.strong_count() > 0 && t.client.as_ptr() != Arc::as_ptr(c)
        });
        p.push(Pending {
            token,
            client: Arc::downgrade(c),
            offer,
            until: now + TOKEN_TTL,
        });
        String::from_utf8(token.to_vec()).expect("hex")
    }

    /// The viewer `token` was given to and the offer it came with, if it is still good; the
    /// token is spent either way.
    pub fn redeem(&self, token: &[u8]) -> Option<(Arc<Client>, u64)> {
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
        (t.until > now)
            .then(|| t.client.upgrade())
            .flatten()
            .map(|c| (c, t.offer))
    }
}

/// Makes `slot` the viewer's media path, unless its WebSocket has ended or it was offered
/// another connection since `offer`.
fn attach(hub: &Hub, c: &Client, offer: u64, slot: Slot) -> std::io::Result<()> {
    let _route = c.route.lock();
    let mut m = c.media.lock();
    if matches!(*m, Slot::Closed) {
        return Err(std::io::Error::other("its viewer has gone"));
    }
    if c.media_offer.load(Ordering::Relaxed) != offer {
        return Err(std::io::Error::other("superseded by a newer offer"));
    }
    let on = slot.name();
    *m = slot;
    switched(hub, c, on);
    Ok(())
}

/// Sends `c`'s media back to its WebSocket: it says its media connection is gone.
pub fn back_to_ws(hub: &Hub, c: &Client) {
    let _route = c.route.lock();
    let mut m = c.media.lock();
    if m.link().is_some() {
        *m = Slot::Ws;
        switched(hub, c, "ws");
    }
}

/// Carries `c`'s media on a connection that redeemed `offer`: attaches it as `wrap` of a
/// new link, runs `pump` on what the link queues and, when that returns, sends media back
/// to the WebSocket unless another connection has taken over meanwhile.
pub async fn carry<F>(
    hub: &Hub,
    c: Arc<Client>,
    offer: u64,
    wrap: fn(Link) -> Slot,
    pump: impl FnOnce(mpsc::UnboundedReceiver<Bytes>, oneshot::Receiver<()>) -> F,
) -> std::io::Result<()>
where
    F: std::future::Future<Output = std::io::Result<()>>,
{
    let (tx, rx) = mpsc::unbounded_channel::<Bytes>();
    let (stop_tx, stop) = oneshot::channel();
    let ours = tx.downgrade();
    let slot = wrap(Link { tx, _stop: stop_tx });
    let on = slot.name();
    attach(hub, &c, offer, slot)?;
    log::info!("client {} media on {on}", c.id);
    let id = c.id;
    let weak = Arc::downgrade(&c);
    drop(c);
    let r = pump(rx, stop).await;
    if let (Some(c), Some(ours)) = (weak.upgrade(), ours.upgrade()) {
        let _route = c.route.lock();
        let mut m = c.media.lock();
        if m.link().is_some_and(|l| l.tx.same_channel(&ours)) {
            *m = Slot::Ws;
            switched(hub, &c, "ws");
        }
    }
    log::info!("client {id} media connection closed");
    r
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
    let Some((c, offer)) = tcp.tokens.redeem(&token) else {
        return Err(std::io::Error::other("refused: not a token handed out"));
    };
    s.set_nodelay(true)?;
    carry(hub, c, offer, Slot::Tcp, |rx, stop| pump(s, rx, stop)).await
}

/// Writes what the viewer's link queues until the link is dropped (the viewer left, or
/// another media connection took its place) or the peer closes.
async fn pump(
    s: TcpStream,
    mut rx: mpsc::UnboundedReceiver<Bytes>,
    mut stop: oneshot::Receiver<()>,
) -> std::io::Result<()> {
    let (mut r, w) = s.into_split();
    let mut w = BufWriter::new(w);
    let mut sink = [0u8; 256];
    loop {
        let m = tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            m = rx.recv() => match m {
                Some(m) => m,
                None => return Ok(()),
            },
            n = r.read(&mut sink) => match n {
                Ok(0) | Err(_) => return Ok(()),
                Ok(_) => continue,
            },
        };
        let write = async {
            w.write_all(&(m.len() as u32).to_be_bytes()).await?;
            w.write_all(&m).await?;
            match rx.is_empty() {
                true => w.flush().await,
                false => Ok(()),
            }
        };
        tokio::select! {
            biased;
            _ = &mut stop => return Ok(()),
            r = write => r?,
        }
    }
}

/// Called with the viewer's route locked, which [`crate::video`] holds while it sends a
/// frame's stripes, so no frame is split between the two paths: the viewer starts over
/// from a keyframe on the new one, and frames in flight on the old one no longer count.
fn switched(hub: &Hub, c: &Client, on: &str) {
    c.inflight.lock().clear();
    c.started.store(false, Ordering::Relaxed);
    c.needs_keyframe.store(true, Ordering::Relaxed);
    c.quiet.store(false, Ordering::Relaxed);
    c.send(Out::Text(format!(r#"{{"t":"media","on":"{on}"}}"#)));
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
        assert!(tcp.tokens.redeem(&wrong).is_none());
        assert!(tcp.tokens.redeem(&t[..TOKEN_LEN - 1]).is_none());
        assert!(Arc::ptr_eq(&tcp.tokens.redeem(&t).unwrap().0, &c));
        assert!(tcp.tokens.redeem(&t).is_none());
    }

    #[test]
    fn a_viewer_may_ask_a_few_times_at_once_and_then_once_a_second() {
        let asks = Asks::default();
        let t = Instant::now();
        let at = |ms: u64| asks.allow(t + Duration::from_millis(ms));
        assert_eq!((0..100).filter(|_| at(0)).count(), 8);
        assert!(!at(999));
        assert!(at(1000));
        assert!(!at(1001));
        assert_eq!((0..100).filter(|_| at(60_000)).count(), 8);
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
        assert!(tcp.tokens.redeem(&first).is_none());
        assert!(tcp.tokens.redeem(&second).is_some());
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
        assert!(tcp.tokens.redeem(&t).is_none());

        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let t = token(&tcp.offer(&c));
        tcp.tokens.pending.lock()[0].until = Instant::now() - Duration::from_millis(1);
        assert!(tcp.tokens.redeem(&t).is_none());
    }

    fn link() -> (Link, mpsc::UnboundedSender<Bytes>) {
        let (tx, _rx) = mpsc::unbounded_channel();
        let (stop, _) = oneshot::channel();
        let keep = tx.clone();
        (Link { tx, _stop: stop }, keep)
    }

    #[test]
    fn a_connection_from_an_older_offer_does_not_replace_a_newer_one() {
        let hub = Hub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let tcp = Tcp::new(7000);
        let (_, older) = tcp.tokens.redeem(&token(&tcp.offer(&c))).unwrap();
        let (_, newer) = tcp.tokens.redeem(&token(&tcp.offer(&c))).unwrap();
        let (l2, tx2) = link();
        attach(&hub, &c, newer, Slot::Tcp(l2)).unwrap();
        let (l1, _) = link();
        assert!(attach(&hub, &c, older, Slot::Quic(l1)).is_err());
        assert!(matches!(&*c.media.lock(), Slot::Tcp(l) if l.tx.same_channel(&tx2)));
    }

    #[test]
    fn no_media_goes_to_a_websocket_that_has_ended() {
        let hub = Hub::new();
        let (tx, mut rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        c.send_media(Bytes::from_static(&[0x05, 1]));
        assert!(matches!(rx.try_recv(), Ok(Out::Bin(_))));
        *c.media.lock() = Slot::Closed;
        c.send_media(Bytes::from_static(&[0x05, 2]));
        assert!(rx.try_recv().is_err());
    }
}
