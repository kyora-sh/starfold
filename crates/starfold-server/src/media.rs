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
//! A browser's switch from the WebSocket to QUIC (quic.rs) needs no keyframe if the viewer has a
//! picture that can be read and has acknowledged every one it was sent: the next one follows
//! them there. The server waits [`SHOWN_WITHIN`] for that, but not where QUIC has already lost
//! packets, and starts from a keyframe otherwise: one that replaces a coarse picture makes it
//! readable sooner. So whatever comes first there is the switch. Nothing moves to a connection
//! that closes meanwhile.
//!
//! The connection is not encrypted and does not pass through a TLS proxy in front of the
//! WebSocket: it is for loopback, a LAN or a tunnel.

use crate::hub::{Client, Hub, Out};
use bytes::Bytes;
use futures_util::FutureExt;
use parking_lot::Mutex;
use std::future::Future;
use std::pin::Pin;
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

/// How long a new connection waits for the viewer to show what it was sent before.
pub(crate) const SHOWN_WITHIN: Duration = Duration::from_millis(150);

/// What a new connection starts from.
pub enum Start {
    Keyframe,
    /// The next picture, if the viewer's can be read and it shows all before it in this time,
    /// unless the connection is `gone` by then.
    Next {
        within: Duration,
        gone: Pin<Box<dyn Future<Output = ()> + Send>>,
    },
}

/// Makes `slot` the viewer's media path, unless its WebSocket has ended or it was offered
/// another connection since `offer`. Gives it back if the viewer's media could go on there with
/// the next picture, but for one it has yet to show. Only from the WebSocket: QUIC may bring a
/// picture before an older one, and its acknowledgement then covers both.
fn attach(
    hub: &Hub,
    c: &Client,
    offer: u64,
    slot: Slot,
    next: bool,
) -> std::io::Result<Option<Slot>> {
    let _route = c.route.lock();
    let mut m = c.media.lock();
    if matches!(*m, Slot::Closed) {
        return Err(std::io::Error::other("its viewer has gone"));
    }
    if c.media_offer.load(Ordering::Relaxed) != offer {
        return Err(std::io::Error::other("superseded by a newer offer"));
    }
    let goes_on = next && matches!(*m, Slot::Ws) && c.legible.load(Ordering::Relaxed);
    if goes_on && c.backlog().0 > 0 {
        return Ok(Some(slot));
    }
    let on = slot.name();
    *m = slot;
    match goes_on {
        true => moved(c, on),
        false => switched(hub, c, on),
    }
    Ok(None)
}

/// Attaches `slot` as soon as the viewer has shown all it was sent, and from a keyframe if
/// that takes longer than `within` or its picture can't be read. Not at all once the connection
/// is `gone`.
async fn attach_next(
    hub: &Hub,
    c: &Client,
    offer: u64,
    mut slot: Slot,
    within: Duration,
    mut gone: impl Future<Output = ()> + Unpin,
) -> std::io::Result<()> {
    let late = tokio::time::sleep(within);
    tokio::pin!(late);
    let closed = || std::io::Error::other("it closed before the media moved");
    let done = loop {
        if (&mut gone).now_or_never().is_some() {
            break Err(closed());
        }
        slot = match attach(hub, c, offer, slot, true) {
            Ok(Some(s)) => s,
            Ok(None) => break Ok(()),
            Err(e) => break Err(e),
        };
        tokio::select! {
            biased;
            _ = &mut gone => break Err(closed()),
            _ = c.waiting.notified() => {}
            _ = &mut late => break attach(hub, c, offer, slot, false).map(|_| ()),
        }
    };
    if done.is_err() {
        // a newer connection may wait for the news this one took
        c.waiting.notify_one();
    }
    done
}

/// Sends `c`'s media back to its WebSocket: it says its media connection is gone, which may
/// still be waiting to take the media over.
pub fn back_to_ws(hub: &Hub, c: &Client) {
    let _route = c.route.lock();
    let mut m = c.media.lock();
    if m.link().is_some() {
        *m = Slot::Ws;
        switched(hub, c, "ws");
    } else {
        c.media_offer.fetch_add(1, Ordering::Relaxed);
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
    from: Start,
    pump: impl FnOnce(mpsc::UnboundedReceiver<Bytes>, oneshot::Receiver<()>) -> F,
) -> std::io::Result<()>
where
    F: Future<Output = std::io::Result<()>>,
{
    let (tx, rx) = mpsc::unbounded_channel::<Bytes>();
    let (stop_tx, stop) = oneshot::channel();
    let ours = tx.downgrade();
    let slot = wrap(Link { tx, _stop: stop_tx });
    let on = slot.name();
    match from {
        Start::Keyframe => {
            attach(hub, &c, offer, slot, false)?;
        }
        Start::Next { within, gone } => {
            attach_next(hub, &c, offer, slot, within, gone).await?;
        }
    }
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
    carry(hub, c, offer, Slot::Tcp, Start::Keyframe, |rx, stop| {
        pump(s, rx, stop)
    })
    .await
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
    moved(c, on);
    hub.wake();
}

/// Tells the viewer that its media comes on `on` from here.
fn moved(c: &Client, on: &str) {
    c.quiet.store(false, Ordering::Relaxed);
    c.link.lock().moved(Instant::now());
    c.send(Out::Text(format!(r#"{{"t":"media","on":"{on}"}}"#)));
}

/// Moves `c` to a new QUIC link if it has shown everything, and gives what the link queues.
#[cfg(test)]
pub(crate) fn try_next(hub: &Hub, c: &Client) -> Option<mpsc::UnboundedReceiver<Bytes>> {
    let (tx, rx) = mpsc::unbounded_channel();
    let slot = Slot::Quic(Link {
        tx,
        _stop: oneshot::channel().0,
    });
    let offer = c.media_offer.load(Ordering::Relaxed);
    let refused = attach(hub, c, offer, slot, true).unwrap();
    refused.is_none().then_some(rx)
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

    /// A viewer that plays, with one picture on its way over the WebSocket.
    fn playing(hub: &Arc<Hub>) -> (Arc<Client>, mpsc::UnboundedReceiver<Out>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        c.started.store(true, Ordering::Relaxed);
        c.needs_keyframe.store(false, Ordering::Relaxed);
        c.legible.store(true, Ordering::Relaxed);
        c.inflight.lock().push_back(crate::hub::Inflight {
            id: 7,
            sent: Instant::now(),
            bytes: 100,
            held: false,
            pass: false,
            sharpens: false,
        });
        (c, rx)
    }

    fn asks_for_a_keyframe(c: &Client) -> bool {
        c.needs_keyframe.load(Ordering::Relaxed) || !c.started.load(Ordering::Relaxed)
    }

    async fn to_quic(hub: &Hub, c: &Client, offer: u64, within: Duration) -> std::io::Result<()> {
        let open = std::future::pending();
        attach_next(hub, c, offer, Slot::Quic(link().0), within, open).await
    }

    #[tokio::test(start_paused = true)]
    async fn media_moves_without_a_keyframe_once_the_viewer_has_shown_everything() {
        let hub = Hub::new();
        let (c, mut ws) = playing(&hub);
        let t = tokio::time::Instant::now();
        let (moving, _) = tokio::join!(to_quic(&hub, &c, 0, SHOWN_WITHIN), async {
            tokio::time::sleep(SHOWN_WITHIN / 2).await;
            assert!(matches!(*c.media.lock(), Slot::Ws));
            c.send_media(Bytes::from_static(b"on the socket"));
            c.on_ack(7);
        });
        moving.unwrap();
        assert!(t.elapsed() < SHOWN_WITHIN);
        assert!(matches!(*c.media.lock(), Slot::Quic(_)));
        assert!(!asks_for_a_keyframe(&c));
        assert!(matches!(ws.try_recv(), Ok(Out::Bin(_))));
        assert!(matches!(ws.try_recv(), Ok(Out::Text(t)) if t.contains("quic")));
    }

    #[tokio::test(start_paused = true)]
    async fn a_picture_that_does_not_arrive_in_time_is_replaced_by_a_keyframe() {
        let hub = Hub::new();
        let (c, _ws) = playing(&hub);
        let t = tokio::time::Instant::now();
        to_quic(&hub, &c, 0, SHOWN_WITHIN).await.unwrap();
        assert!(t.elapsed() >= SHOWN_WITHIN);
        assert!(matches!(*c.media.lock(), Slot::Quic(_)));
        assert!(asks_for_a_keyframe(&c) && c.backlog().0 == 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_coarse_picture_is_replaced_by_a_keyframe_at_once() {
        for shown in [false, true] {
            let hub = Hub::new();
            let (c, _ws) = playing(&hub);
            c.legible.store(false, Ordering::Relaxed);
            if shown {
                c.on_ack(7);
            }
            let t = tokio::time::Instant::now();
            to_quic(&hub, &c, 0, SHOWN_WITHIN).await.unwrap();
            assert!(t.elapsed().is_zero());
            assert!(matches!(*c.media.lock(), Slot::Quic(_)));
            assert!(asks_for_a_keyframe(&c));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn without_a_wait_only_a_viewer_that_has_shown_everything_goes_on() {
        for shown in [false, true] {
            let hub = Hub::new();
            let (c, _ws) = playing(&hub);
            if shown {
                c.on_ack(7);
            }
            to_quic(&hub, &c, 0, Duration::ZERO).await.unwrap();
            assert!(matches!(*c.media.lock(), Slot::Quic(_)));
            assert_eq!(asks_for_a_keyframe(&c), !shown);
        }
    }

    /// Its last acknowledgement may cover a picture that is still on its way there.
    #[tokio::test(start_paused = true)]
    async fn a_connection_that_replaces_one_on_quic_starts_from_a_keyframe() {
        let hub = Hub::new();
        let (c, _ws) = playing(&hub);
        let (older, _open) = link();
        *c.media.lock() = Slot::Quic(older);
        c.on_ack(7);
        to_quic(&hub, &c, 0, SHOWN_WITHIN).await.unwrap();
        assert!(asks_for_a_keyframe(&c));
    }

    #[tokio::test(start_paused = true)]
    async fn a_viewer_that_leaves_or_gives_the_connection_up_while_it_waits_is_not_moved() {
        let leaves: fn(&Hub, &Client) = |_, c| *c.media.lock() = Slot::Closed;
        for (gone, ends) in [(true, leaves), (false, back_to_ws)] {
            let hub = Hub::new();
            let (c, _ws) = playing(&hub);
            let (moving, _) = tokio::join!(to_quic(&hub, &c, 0, SHOWN_WITHIN), async {
                tokio::time::sleep(SHOWN_WITHIN / 2).await;
                ends(&hub, &c);
                c.on_ack(7);
            });
            assert!(moving.is_err());
            assert_eq!(matches!(*c.media.lock(), Slot::Closed), gone);
            assert!(c.media.lock().link().is_none() && !asks_for_a_keyframe(&c));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_picture_that_turns_out_coarse_ends_the_wait_with_a_keyframe() {
        let hub = Hub::new();
        let (c, _ws) = playing(&hub);
        let t = tokio::time::Instant::now();
        let (moving, _) = tokio::join!(to_quic(&hub, &c, 0, SHOWN_WITHIN), async {
            tokio::time::sleep(SHOWN_WITHIN / 2).await;
            c.legible.store(false, Ordering::Relaxed);
            c.waiting.notify_one();
        });
        moving.unwrap();
        assert_eq!(t.elapsed(), SHOWN_WITHIN / 2);
        assert!(matches!(*c.media.lock(), Slot::Quic(_)) && asks_for_a_keyframe(&c));
    }

    /// Closes before the first try, while it waits, and together with what it waits for.
    #[tokio::test(start_paused = true)]
    async fn a_connection_that_closes_first_leaves_the_media_where_it_is() {
        for (closes, shown) in [(0, true), (1, false), (1, true)] {
            let hub = Hub::new();
            let (c, _ws) = playing(&hub);
            let t = tokio::time::Instant::now();
            let at = closes * SHOWN_WITHIN / 2;
            let ack = async {
                tokio::time::sleep(at).await;
                if shown {
                    c.on_ack(7);
                }
            };
            let gone = Box::pin(tokio::time::sleep(at));
            let slot = Slot::Quic(link().0);
            let moving = attach_next(&hub, &c, 0, slot, SHOWN_WITHIN, gone);
            let (_, moving) = tokio::join!(ack, moving);
            assert!(moving.is_err());
            assert_eq!(t.elapsed(), at);
            assert!(matches!(*c.media.lock(), Slot::Ws) && !asks_for_a_keyframe(&c));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_closes_passes_the_news_on_to_a_newer_one() {
        let hub = Hub::new();
        let (c, _ws) = playing(&hub);
        let t = tokio::time::Instant::now();
        let half = SHOWN_WITHIN / 2;
        let gone = Box::pin(tokio::time::sleep(half));
        let slot = Slot::Quic(link().0);
        let older = attach_next(&hub, &c, 0, slot, SHOWN_WITHIN, gone);
        let (_, older, newer) = tokio::join!(
            async {
                tokio::time::sleep(half).await;
                c.on_ack(7);
            },
            older,
            async {
                tokio::time::sleep(half / 2).await;
                c.media_offer.store(1, Ordering::Relaxed);
                to_quic(&hub, &c, 1, SHOWN_WITHIN).await
            }
        );
        assert!(older.is_err() && newer.is_ok());
        assert_eq!(t.elapsed(), half);
        assert!(!asks_for_a_keyframe(&c));
    }

    #[tokio::test(start_paused = true)]
    async fn a_newer_connection_hears_of_what_an_older_one_waited_for() {
        let hub = Hub::new();
        let (c, _ws) = playing(&hub);
        let t = tokio::time::Instant::now();
        let (older, newer, _) = tokio::join!(
            to_quic(&hub, &c, 0, SHOWN_WITHIN),
            async {
                tokio::time::sleep(SHOWN_WITHIN / 4).await;
                c.media_offer.store(1, Ordering::Relaxed);
                to_quic(&hub, &c, 1, SHOWN_WITHIN).await
            },
            async {
                tokio::time::sleep(SHOWN_WITHIN / 2).await;
                c.on_ack(7);
            }
        );
        assert!(older.is_err() && newer.is_ok());
        assert_eq!(t.elapsed(), SHOWN_WITHIN / 2);
        assert!(!asks_for_a_keyframe(&c));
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
        attach(&hub, &c, newer, Slot::Tcp(l2), false).unwrap();
        let (l1, _) = link();
        assert!(attach(&hub, &c, older, Slot::Quic(l1), false).is_err());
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
