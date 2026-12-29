//! A viewer's media on QUIC: its video and audio over UDP, beside the WebSocket that keeps
//! everything else, so a lost packet delays only the frame it belongs to and never the
//! frames behind it.
//!
//! The listener is on by default, on the UDP port with the TCP listener's address and
//! number, and on the same port of the other loopback address (`[::1]` beside `0.0.0.0` or
//! `127.0.0.1`, `127.0.0.1` beside `[::1]`): for a page on localhost a browser falls back
//! from one loopback address to the other for TCP, but tries only one for QUIC, `::1` in
//! Chrome and `127.0.0.1` in Firefox. Both share the certificate and the tokens.
//! `--listen-quic HOST:PORT` moves the listener to that address alone and
//! `--listen-quic=false` turns it off. A server without a TCP listener
//! (`--listen-tcp=false`) has none unless `--listen-quic` names an address. A UDP port that
//! can't be had leaves one log line and the media on the WebSocket; if only the other
//! loopback address can't be had (no IPv6), one log line says so.
//!
//! Before a viewer's valid token the endpoint sends only what QUIC itself must: a Retry to
//! a first Initial (every address is validated, so a spoofed source gets one packet
//! smaller than the one it sent), the handshake to an address that answered it, a
//! version negotiation to a full-size Initial of a version it does not speak, and a
//! stateless reset, smaller than its cause, to a packet for a connection it no longer
//! has; on ALPN `h3`, also its HTTP/3 settings and the 200 below. Its certificate names no
//! one, and a connection refused closes with code 1 and no reason, also when HTTP/3 itself
//! gives up on it.
//!
//! A protocol 2 viewer sends `media,quic` on its WebSocket and gets
//! `{"t":"media-offer","quic":<port>,"token":"<64 hex digits>","cert":"<64 hex digits>",
//! "input":1}`, or `{"t":"media-offer"}` from a server without the listener. It connects to
//! that UDP port with ALPN `starfold-media`, accepts the server's certificate only if its
//! SHA-256 is `cert`, opens one unidirectional stream, sends the token on it and ends the
//! stream, within 5 s. That stream is all the server reads from the viewer besides datagrams.
//! A browser needs room for three streams from the handshake on, so a viewer may open two
//! more, never read, within the 1 KiB it may send in all. The token follows the same rules as
//! on TCP (media.rs), and so do the switch notices on the WebSocket, with `"on":"quic"`.
//!
//! `"input":1` says that the server reads datagrams as soon as it has the token: each
//! holds copies of input and acknowledgements that the viewer also sends on its WebSocket, one
//! to a line. A copy overtakes a WebSocket that waits for a lost packet, and input_order.rs
//! applies each message once and in order. Before that, up to 4 KiB of datagrams are held.
//!
//! A browser also gets datagrams: on a connection that keeps losing packets, a copy of each
//! video message that fits in one, with its stripe's count, so that a lost picture is not late
//! by the time it takes to notice and send it again. An empty one asks for a sign of life.
//!
//! A browser reaches the same port through WebTransport: ALPN `h3`, its HTTP/3 settings,
//! then one extended CONNECT with `:protocol` `webtransport` and `:path` `/media`; the
//! server answers 200, and the browser's first unidirectional stream of that session
//! carries the token, under the same rules and the same 5 s. Before the token the server
//! sends only its HTTP/3 settings and that 200. Any other request, a client without
//! WebTransport in its settings, or a wrong token, and the connection closes with code 1
//! and no reason. Each stream the server opens then starts with the WebTransport stream
//! header, and each video stream ends with 4 more bytes: a big-endian count of the video
//! messages of that stripe sent before it on this connection, since a browser does not
//! see stream ids. A browser takes a stripe's video in that order, and a keyframe at once.
//!
//! The server then opens unidirectional streams towards the viewer:
//! - each video message (a stripe of a frame) on a stream of its own, which ends with it;
//! - audio on one stream that starts with the byte 0x02 and carries each audio message as
//!   a 4-byte big-endian length and the message, sent ahead of any video waiting to go.
//!
//! Streams complete in any order: the server opens them in the order it sends, so a viewer
//! takes a stripe's video in the order of their stream ids. When a stripe's
//! keyframe is sent, every stream still unacknowledged for that stripe, or from an older
//! epoch, is reset: the keyframe replaces it, so a retransmission never delays it.
//!
//! The server paces these connections with BBR rather than quinn's default, loss-based
//! controller: on a lossy link a loss-based window shrinks at every lost packet and holds
//! the frame rate down, where BBR follows the measured bandwidth and round-trip time. Its
//! window has a bound, see `window.rs`.
//!
//! A connection can die without a word: a firewall forgets it, a network changes. When what
//! the server sent on it stays unanswered for 2 s and three round trips while the viewer's
//! WebSocket does answer, the server ends it and the media goes back to the WebSocket. If
//! that is silent too the whole network is out, and QUIC may be the first to come back.
//! After a quarter of a second and three round trips the pace and bitrate of the other viewers
//! no longer follow this one's acknowledgements.
//!
//! The certificate is self-signed, made at startup and again on the first offer after it
//! is 6 days old, valid for 13 days from the start of the day it was made in (WebTransport
//! accepts a pinned certificate for at most 14). Open connections keep theirs; a viewer
//! that was offered the old one and connects after the switch fails the handshake and
//! stays on the WebSocket until it asks again.

use crate::hub::{Client, Hub};
use crate::media::{carry, Slot, Start, Tokens, SHOWN_WITHIN, TOKEN_LEN, TOKEN_WAIT};
use crate::negotiate::{HDR_V2, VIDEO_V2};
use bytes::Bytes;
use parking_lot::Mutex;
use quinn::VarInt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};

pub const ALPN: &[u8] = b"starfold-media";
/// A browser's WebTransport session.
pub const H3: &[u8] = b"h3";
const PATH: &str = "/media";
/// The streams a viewer may open before the server knows its ALPN: a browser refuses a
/// handshake with room for fewer than its HTTP/3 control and two QPACK streams. The server
/// reads only the first on `starfold-media`.
const FIRST_UNI: u32 = 3;
/// A browser's control stream, its two QPACK streams, and the token's stream.
const H3_UNI: u32 = 4;
/// The datagrams that wait to be read; past it the oldest are dropped.
const DATAGRAM_ROOM: usize = 4096;
/// The round trip assumed before the first is measured: what of the handshake got no answer is
/// sent again after three of these. quinn's 333 ms make that a second for every loss.
const FIRST_RTT: Duration = Duration::from_millis(100);
/// How often a connection is asked whether anything came back, and how long nothing may, on
/// top of three round trips, before the other viewers stop waiting for this one and before
/// its media leaves the connection.
const LOOK_EVERY: Duration = Duration::from_millis(100);
const QUIET: Duration = Duration::from_millis(250);
const DEAD: Duration = Duration::from_secs(2);
/// A picture that fits in a datagram goes in one too if it has no answer after `COPY_AFTER`, so
/// on a longer round trip always, while the connection keeps losing packets: each time within
/// `LOSSY` of the last ([`Losses`]).
const COPY_AFTER: Duration = Duration::from_millis(10);
const LOSSY: Duration = Duration::from_secs(30);
/// A WebSocket that brought nothing for this long, two of its pings, does not answer.
const WS_QUIET: Duration = Duration::from_secs(1);
const AUDIO: u8 = 0x02;
const DAY: u64 = 86_400;
const VALID_DAYS: u64 = 13;
const ROLL: Duration = Duration::from_secs(6 * DAY);
/// All a viewer may send: the token, so a few bytes of credit are enough.
const TOKEN_WINDOW: u32 = 1024;

/// The QUIC listener, its certificate and the tokens it has handed out.
pub struct Quic {
    port: u16,
    tokens: Tokens,
    endpoint: quinn::Endpoint,
    /// The same port of the other loopback address.
    other: Option<quinn::Endpoint>,
    cert: Mutex<Cert>,
}

pub(crate) struct Cert {
    pub(crate) sha256: String,
    made: SystemTime,
}

/// The year, month and day of the `days`th day since 1970-01-01.
fn civil(days: i64) -> (i32, u8, u8) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u8;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u8;
    let y = (yoe + era * 400 + i64::from(m <= 2)) as i32;
    (y, m, d)
}

/// A new self-signed certificate made at `now`, as the server config that presents it.
pub(crate) fn make(now: SystemTime) -> io::Result<(quinn::ServerConfig, Cert)> {
    let day = now
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs()
        / DAY;
    let date = |d: u64| {
        let (y, m, d) = civil(d as i64);
        rcgen::date_time_ymd(y, m, d)
    };
    let mut params =
        rcgen::CertificateParams::new(vec!["localhost".into()]).map_err(io::Error::other)?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.not_before = date(day);
    params.not_after = date(day + VALID_DAYS);
    let key = rcgen::KeyPair::generate().map_err(io::Error::other)?;
    let cert = params.self_signed(&key).map_err(io::Error::other)?;
    let der = cert.der().clone();
    let sha256 = hex(ring::digest::digest(&ring::digest::SHA256, &der).as_ref());
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der());
    // keep ring as the provider despite its lack of post-quantum support
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(vec![der], key.into())
        .map_err(io::Error::other)?;
    tls.alpn_protocols = vec![ALPN.to_vec(), H3.to_vec()];
    let crypto =
        quinn::crypto::rustls::QuicServerConfig::try_from(tls).map_err(io::Error::other)?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    let mut transport = quinn::TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(VarInt::from_u32(0))
        .max_concurrent_uni_streams(VarInt::from_u32(FIRST_UNI))
        .stream_receive_window(VarInt::from_u32(TOKEN_WINDOW))
        .receive_window(VarInt::from_u32(TOKEN_WINDOW))
        .datagram_receive_buffer_size(Some(DATAGRAM_ROOM))
        .keep_alive_interval(Some(Duration::from_secs(5)))
        .initial_rtt(FIRST_RTT)
        .congestion_controller_factory(Arc::new(crate::window::Windows));
    config.transport_config(Arc::new(transport));
    Ok((config, Cert { sha256, made: now }))
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Quic {
    /// Listens on `at` (UDP) with a new certificate.
    #[cfg(test)]
    pub fn bind(at: SocketAddr) -> io::Result<Arc<Self>> {
        Self::bind_with(at, None)
    }

    /// Listens on `at` (UDP) with a new certificate, and on the same port of `other` with
    /// the same one, or says in one line why not there.
    fn bind_with(at: SocketAddr, other: Option<IpAddr>) -> io::Result<Arc<Self>> {
        let (config, cert) = make(SystemTime::now())?;
        let endpoint = crate::udp::server(config.clone(), at)?;
        let port = endpoint.local_addr()?.port();
        let other = other.and_then(|ip| {
            let o = SocketAddr::new(ip, port);
            crate::udp::server(config, o)
                .inspect_err(|e| {
                    log::info!("media on quic: not on udp {o} as well: {e}; a page opened as localhost may keep its video and audio on the WebSocket");
                })
                .ok()
        });
        Ok(Arc::new(Quic {
            port,
            tokens: Tokens::default(),
            endpoint,
            other,
            cert: Mutex::new(cert),
        }))
    }

    fn endpoints(&self) -> impl Iterator<Item = &quinn::Endpoint> {
        std::iter::once(&self.endpoint).chain(&self.other)
    }

    /// A new token for `c`, replacing one it was given before, and the offer that carries it.
    pub fn offer(&self, c: &Arc<Client>) -> String {
        self.offer_at(c, SystemTime::now())
    }

    fn offer_at(&self, c: &Arc<Client>, now: SystemTime) -> String {
        let sha256 = {
            let mut cert = self.cert.lock();
            if now.duration_since(cert.made).unwrap_or_default() >= ROLL {
                match make(now) {
                    Ok((config, new)) => {
                        for e in self.endpoints() {
                            e.set_server_config(Some(config.clone()));
                        }
                        *cert = new;
                    }
                    Err(e) => log::warn!("media on quic: a new certificate: {e}"),
                }
            }
            cert.sha256.clone()
        };
        format!(
            r#"{{"t":"media-offer","quic":{},"token":"{}","cert":"{}","input":1}}"#,
            self.port,
            self.tokens.issue(c),
            sha256
        )
    }
}

/// Where the QUIC listener goes, from `--listen-quic`.
#[derive(Debug, PartialEq)]
pub enum Place {
    /// The TCP listener's address and port, if there is a TCP listener.
    BesideTcp,
    Off,
    At(String),
}

impl Place {
    pub fn from_arg(v: Option<&String>) -> Self {
        match v.map(String::as_str) {
            None | Some("" | "true" | "1" | "yes" | "on") => Place::BesideTcp,
            Some("false" | "0" | "no" | "off") => Place::Off,
            Some(at) => Place::At(at.into()),
        }
    }
}

/// The loopback address of the other family, for a TCP listener at `tcp` that a page on
/// localhost reaches through one family only. `[::]` is left alone: by default Linux and
/// macOS make it both families, for TCP and UDP alike.
fn other_loopback(tcp: IpAddr) -> Option<IpAddr> {
    match tcp {
        IpAddr::V4(Ipv4Addr::UNSPECIFIED | Ipv4Addr::LOCALHOST) => Some(Ipv6Addr::LOCALHOST.into()),
        IpAddr::V6(Ipv6Addr::LOCALHOST) => Some(Ipv4Addr::LOCALHOST.into()),
        _ => None,
    }
}

/// Binds the listener at `place` (`tcp` is where the TCP listener is) and serves it, or
/// says in one line why there is none.
pub async fn start(place: Place, tcp: Option<SocketAddr>, hub: &Arc<Hub>) -> Option<Arc<Quic>> {
    let (at, other, named) = match (place, tcp) {
        (Place::Off, _) | (Place::BesideTcp, None) => return None,
        (Place::BesideTcp, Some(tcp)) => (Ok(tcp), other_loopback(tcp.ip()), tcp.to_string()),
        (Place::At(at), _) => {
            let addr = match tokio::net::lookup_host(at.as_str()).await {
                Ok(mut a) => a.next().ok_or_else(|| io::Error::other("no address")),
                Err(e) => Err(e),
            };
            (addr, None, at)
        }
    };
    match at.and_then(|at| Quic::bind_with(at, other)) {
        Ok(q) => {
            let on: Vec<String> = q
                .endpoints()
                .filter_map(|e| e.local_addr().ok())
                .map(|a| a.to_string())
                .collect();
            log::info!(
                "media on quic, udp {}: viewers that ask get their video and audio there",
                on.join(" and ")
            );
            tokio::spawn(serve(q.clone(), hub.clone()));
            Some(q)
        }
        Err(e) => {
            log::warn!("media on quic: udp {named}: {e}; video and audio stay on the WebSocket");
            None
        }
    }
}

/// Accepts media connections for as long as the server runs.
pub async fn serve(q: Arc<Quic>, hub: Arc<Hub>) {
    let other = async {
        if let Some(e) = &q.other {
            accept(e, &q, &hub).await;
        }
    };
    tokio::join!(accept(&q.endpoint, &q, &hub), other);
}

async fn accept(on: &quinn::Endpoint, q: &Arc<Quic>, hub: &Arc<Hub>) {
    while let Some(incoming) = on.accept().await {
        if !incoming.remote_address_validated() {
            let _ = incoming.retry();
            continue;
        }
        let (q, hub) = (q.clone(), hub.clone());
        tokio::spawn(async move {
            let peer = incoming.remote_address();
            if let Err(e) = connection(incoming, &q, &hub).await {
                log::info!("quic media connection from {peer}: {e}");
            }
        });
    }
}

async fn connection(incoming: quinn::Incoming, q: &Quic, hub: &Hub) -> io::Result<()> {
    let by = tokio::time::Instant::now() + TOKEN_WAIT;
    let late = |_| io::Error::other("no token within 5 s");
    let conn = tokio::time::timeout_at(by, incoming)
        .await
        .map_err(late)?
        .map_err(io::Error::other)?;
    let alpn = conn
        .handshake_data()
        .and_then(|h| h.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
        .and_then(|h| h.protocol);
    if alpn.as_deref() == Some(H3) {
        return webtransport(conn, by, q, hub).await;
    }
    let token = tokio::time::timeout_at(by, async {
        let mut r = conn.accept_uni().await.map_err(io::Error::other)?;
        conn.set_max_concurrent_uni_streams(VarInt::from_u32(0));
        r.read_to_end(TOKEN_LEN).await.map_err(io::Error::other)
    })
    .await
    .map_err(late)
    .flatten()
    .and_then(|t| match t.len() == TOKEN_LEN {
        true => Ok(t),
        false => Err(io::Error::other("not a token")),
    });
    let token = match token {
        Ok(t) => t,
        Err(e) => {
            conn.close(VarInt::from_u32(1), b"");
            return Err(e);
        }
    };
    let Some((c, offer)) = q.tokens.redeem(&token) else {
        conn.close(VarInt::from_u32(1), b"");
        return Err(io::Error::other("refused: not a token handed out"));
    };
    let closing = conn.clone();
    let viewer = Arc::downgrade(&c);
    let listener = tokio::spawn(listen(conn.clone(), viewer.clone(), Bytes::new()));
    let r = carry(hub, c, offer, Slot::Quic, Start::Keyframe, |rx, stop| {
        pump(conn, viewer, rx, stop, None)
    })
    .await;
    listener.abort();
    closing.close(VarInt::from_u32(0), b"");
    r
}

/// Closes `conn` as a refusal: code 1, no reason. Done before any HTTP/3 state is dropped,
/// whose own close would carry a reason.
fn refuse(conn: &quinn::Connection, why: impl Into<String>) -> io::Error {
    conn.close(VarInt::from_u32(1), b"");
    io::Error::other(why.into())
}

/// `f` by `by`, or the connection refused.
async fn by_or_refuse<T, E: std::fmt::Display>(
    conn: &quinn::Connection,
    by: tokio::time::Instant,
    f: impl std::future::Future<Output = Result<T, E>>,
) -> io::Result<T> {
    match tokio::time::timeout_at(by, f).await {
        Ok(Ok(t)) => Ok(t),
        Ok(Err(e)) => Err(refuse(conn, e.to_string())),
        Err(_) => Err(refuse(conn, "no token within 5 s")),
    }
}

/// A browser's media connection: HTTP/3, the WebTransport session at `/media` and, on the
/// first stream the browser opens in it, the token.
async fn webtransport(
    conn: quinn::Connection,
    by: tokio::time::Instant,
    q: &Quic,
    hub: &Hub,
) -> io::Result<()> {
    use h3::ConnectionState;
    use tokio::io::AsyncReadExt;
    conn.set_max_concurrent_bi_streams(VarInt::from_u32(1));
    conn.set_max_concurrent_uni_streams(VarInt::from_u32(H3_UNI));
    let mut h3: h3::server::Connection<Quiet<h3_quinn::Connection>, Bytes> = by_or_refuse(
        &conn,
        by,
        h3::server::builder()
            .enable_webtransport(true)
            .enable_extended_connect(true)
            .enable_datagram(true)
            .max_webtransport_sessions(1)
            .send_grease(false)
            .build(Quiet(h3_quinn::Connection::new(conn.clone()))),
    )
    .await?;
    let Some(resolver) = by_or_refuse(&conn, by, h3.accept()).await? else {
        return Err(refuse(&conn, "no request"));
    };
    let (req, stream) = by_or_refuse(&conn, by, resolver.resolve_request()).await?;
    conn.set_max_concurrent_bi_streams(VarInt::from_u32(0));
    while matches!(h3.inner.shared.settings(), std::borrow::Cow::Owned(_)) {
        by_or_refuse(
            &conn,
            by,
            std::future::poll_fn(|cx| h3.inner.poll_control(cx)),
        )
        .await?;
    }
    let peer = h3.inner.shared.settings();
    let wt = h3::ext::Protocol::WEB_TRANSPORT;
    if req.method() != http::Method::CONNECT
        || req.extensions().get::<h3::ext::Protocol>() != Some(&wt)
        || req.uri().path() != PATH
        || !peer.enable_webtransport()
        || !peer.enable_datagram()
    {
        return Err(refuse(&conn, "not the media session"));
    }
    let id = stream.id().into_inner();
    let session = by_or_refuse(
        &conn,
        by,
        h3_webtransport::server::WebTransportSession::accept(req, stream, h3),
    )
    .await?;
    let token = by_or_refuse(&conn, by, async {
        let (_, r) = session
            .accept_uni()
            .await
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("no stream"))?;
        conn.set_max_concurrent_uni_streams(VarInt::from_u32(0));
        let mut t = Vec::with_capacity(TOKEN_LEN);
        r.take(TOKEN_LEN as u64 + 1).read_to_end(&mut t).await?;
        match t.len() == TOKEN_LEN {
            true => Ok(t),
            false => Err(io::Error::other("not a token")),
        }
    })
    .await?;
    let Some((c, offer)) = q.tokens.redeem(&token) else {
        return Err(refuse(&conn, "refused: not a token handed out"));
    };
    let closing = conn.clone();
    let viewer = Arc::downgrade(&c);
    let from = Start::Next {
        within: match conn.stats().path.lost_packets {
            0 => SHOWN_WITHIN,
            _ => Duration::ZERO,
        },
        gone: Box::pin({
            let conn = conn.clone();
            async move { drop(conn.closed().await) }
        }),
    };
    // the page acknowledges here from now on, also what `carry` waits for
    let listener = tokio::spawn(listen(conn.clone(), viewer.clone(), datagram_head(id)));
    let r = carry(hub, c, offer, Slot::Quic, from, |rx, stop| {
        pump(conn, viewer, rx, stop, Some(id))
    })
    .await;
    listener.abort();
    closing.close(VarInt::from_u32(0), b"");
    drop(session);
    r
}

/// h3 over quinn, except that every close h3 makes on its own (a malformed frame, a second
/// control stream) is a refusal like ours: code 1 and no reason.
struct Quiet<C>(C);

impl<B: bytes::Buf, C: h3::quic::Connection<B>> h3::quic::Connection<B> for Quiet<C> {
    type RecvStream = C::RecvStream;
    type OpenStreams = Quiet<C::OpenStreams>;

    fn poll_accept_recv(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<Self::RecvStream, h3::quic::ConnectionErrorIncoming>> {
        self.0.poll_accept_recv(cx)
    }

    fn poll_accept_bidi(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<Self::BidiStream, h3::quic::ConnectionErrorIncoming>> {
        self.0.poll_accept_bidi(cx)
    }

    fn opener(&self) -> Self::OpenStreams {
        Quiet(self.0.opener())
    }
}

impl<B: bytes::Buf, O: h3::quic::OpenStreams<B>> h3::quic::OpenStreams<B> for Quiet<O> {
    type BidiStream = O::BidiStream;
    type SendStream = O::SendStream;

    fn poll_open_bidi(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<Self::BidiStream, h3::quic::StreamErrorIncoming>> {
        self.0.poll_open_bidi(cx)
    }

    fn poll_open_send(
        &mut self,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<Self::SendStream, h3::quic::StreamErrorIncoming>> {
        self.0.poll_open_send(cx)
    }

    fn close(&mut self, _code: h3::error::Code, _reason: &[u8]) {
        self.0.close(h3::error::Code::from(1), b"");
    }
}

impl<B: bytes::Buf, C: h3_datagram::quic_traits::DatagramConnectionExt<B>>
    h3_datagram::quic_traits::DatagramConnectionExt<B> for Quiet<C>
{
    type SendDatagramHandler = C::SendDatagramHandler;
    type RecvDatagramHandler = C::RecvDatagramHandler;

    fn send_datagram_handler(&self) -> Self::SendDatagramHandler {
        self.0.send_datagram_handler()
    }

    fn recv_datagram_handler(&self) -> Self::RecvDatagramHandler {
        self.0.recv_datagram_handler()
    }
}

/// QUIC's variable-length integer.
fn varint(n: u64) -> Vec<u8> {
    match n {
        0..=63 => vec![n as u8],
        64..=16_383 => (n as u16 | 0x4000).to_be_bytes().to_vec(),
        16_384..=1_073_741_823 => (n as u32 | 0x8000_0000).to_be_bytes().to_vec(),
        _ => (n | 0xc000_0000_0000_0000).to_be_bytes().to_vec(),
    }
}

/// The start of each stream the server opens in WebTransport session `id`.
fn wt_head(id: u64) -> Bytes {
    Bytes::from([vec![0x40, 0x54], varint(id)].concat())
}

/// The start of each datagram in WebTransport session `id`.
fn datagram_head(id: u64) -> Bytes {
    varint(id / 4).into()
}

/// Hands what the viewer sends in datagrams, each behind `head`, to the loop that reads its
/// WebSocket; what finds no room there is dropped.
async fn listen(conn: quinn::Connection, viewer: Weak<Client>, head: Bytes) {
    while let Ok(d) = conn.read_datagram().await {
        let Some(c) = viewer.upgrade() else {
            return;
        };
        let to = c.datagrams.lock().clone();
        if let Some(to) = to.filter(|_| d.starts_with(&head)) {
            let _ = to.try_send(d.slice(head.len()..));
        }
    }
}

/// A video stream still being sent or retransmitted.
struct Live {
    stripe: u8,
    epoch: u32,
    reset: oneshot::Sender<()>,
}

/// How long a viewer's WebSocket has answered while its QUIC connection has not.
#[derive(Default)]
struct Silence {
    heard: Duration,
    asked: u64,
    since: Option<Instant>,
}

impl Silence {
    /// A look at `now`: the connection's smoothed round trip, the frames sent on it that want an
    /// answer, and how long the WebSocket has brought nothing. The round trip changes, but for a
    /// rare coincidence, when a packet is acknowledged for the first time. That something comes
    /// is no answer: a viewer's input does even if nothing gets through to it, and repeats its
    /// last acknowledgement.
    fn look(&mut self, heard: Duration, asked: u64, ws: Duration, now: Instant) -> Duration {
        if heard != self.heard {
            (self.heard, self.asked) = (heard, asked);
        }
        if asked == self.asked || ws > WS_QUIET {
            self.since = None;
            return Duration::ZERO;
        }
        now - *self.since.get_or_insert(now)
    }
}

/// Whether a connection keeps losing packets: whether looks found new losses twice within
/// [`LOSSY`], however many each time. One such look alone says little about the link.
#[derive(Default)]
struct Losses {
    lost: u64,
    last: Option<Instant>,
    again: bool,
}

impl Losses {
    /// A look at `now`: the packets the connection lost so far.
    fn look(&mut self, lost: u64, now: Instant) {
        if lost > self.lost {
            self.again = self.recent(now);
            (self.lost, self.last) = (lost, Some(now));
        }
    }

    fn recent(&self, now: Instant) -> bool {
        self.last.is_some_and(|t| now - t < LOSSY)
    }

    fn go_on(&self, now: Instant) -> bool {
        self.again && self.recent(now)
    }
}

/// Sends what the viewer's link queues until the link is dropped, the peer closes or the
/// connection no longer answers ([`Silence`]). In WebTransport session `wt`, video streams end
/// with their stripe's count.
async fn pump(
    conn: quinn::Connection,
    viewer: Weak<Client>,
    mut rx: mpsc::UnboundedReceiver<Bytes>,
    mut stop: oneshot::Receiver<()>,
    wt: Option<u64>,
) -> io::Result<()> {
    let head = wt.map(wt_head).unwrap_or_default();
    let mut counts = wt.map(|_| [0u32; 256]);
    let ask = wt.map(datagram_head).unwrap_or_default();
    let mut audio: Option<mpsc::UnboundedSender<Bytes>> = None;
    let mut live: Vec<Live> = Vec::new();
    let (open, opening) = mpsc::unbounded_channel();
    let opener = tokio::spawn(open_in_order(conn.clone(), opening));
    let mut silence = Silence::default();
    let mut losses = Losses::default();
    let mut look = tokio::time::interval(LOOK_EVERY);
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let m = tokio::select! {
            biased;
            _ = &mut stop => break,
            _ = conn.closed() => break,
            _ = look.tick() => {
                let Some(c) = viewer.upgrade() else {
                    break;
                };
                let s = conn.stats();
                let f = &s.frame_tx;
                let asked = f.stream + f.reset_stream + f.ping + f.immediate_ack;
                let ws = c.heard_at.lock().elapsed();
                let quiet = silence.look(s.path.rtt, asked, ws, Instant::now());
                let trips = 3 * s.path.rtt;
                losses.look(s.path.lost_packets, Instant::now());
                {
                    // a link is dropped under this lock: the flag is only ours until then
                    let _slot = c.media.lock();
                    if !rx.is_closed() {
                        c.quiet.store(quiet > QUIET + trips, Ordering::Relaxed);
                    }
                }
                if quiet > QUIET + trips {
                    // an answer may leave the round trip as it was, so more than one has to be missing
                    let _ = conn.send_datagram(ask.clone());
                }
                if quiet > DEAD + trips {
                    log::info!("client {}: quic no longer answers", c.id);
                    break;
                }
                continue;
            }
            m = rx.recv() => match m {
                Some(m) => m,
                None => break,
            },
        };
        if m.first() == Some(&AUDIO) {
            audio
                .get_or_insert_with(|| audio_stream(conn.clone(), head.clone()))
                .send(m)
                .ok();
            continue;
        }
        live.retain(|l| !l.reset.is_closed());
        let (reset, gone) = oneshot::channel();
        let mut tail = Bytes::new();
        if m.len() >= HDR_V2 && m[0] == VIDEO_V2 {
            let stripe = m[10];
            if let Some(n) = counts.as_mut().map(|c| &mut c[stripe as usize]) {
                tail = Bytes::copy_from_slice(&n.to_be_bytes());
                *n = n.wrapping_add(1);
            }
            let epoch = u32::from_be_bytes([m[16], m[17], m[18], m[19]]);
            if m[1] & 1 != 0 {
                let (old, keep) = std::mem::take(&mut live)
                    .into_iter()
                    .partition(|l| l.stripe == stripe || l.epoch != epoch);
                live = keep;
                old.into_iter().for_each(|l: Live| {
                    let _ = l.reset.send(());
                });
            }
            live.push(Live {
                stripe,
                epoch,
                reset,
            });
        }
        let size = ask.len() + m.len() + tail.len();
        let copy = (!tail.is_empty()
            && losses.go_on(Instant::now())
            && conn.max_datagram_size().is_some_and(|max| size <= max))
        .then(|| Bytes::from([&ask[..], &m, &tail].concat()));
        let _ = open.send(([head.clone(), m, tail], copy, gone));
    }
    opener.abort();
    Ok(())
}

/// Opens a stream for each video message in the order they were sent, so the viewer's
/// stream ids keep that order, and skips those reset while they waited for the viewer's
/// stream credit. Of the data waiting on open streams, that of the oldest goes first: with one
/// priority they would share the link, and a picture would come as late as the newer one beside
/// it. A keyframe goes before them all.
async fn open_in_order(
    conn: quinn::Connection,
    mut opening: mpsc::UnboundedReceiver<([Bytes; 3], Option<Bytes>, oneshot::Receiver<()>)>,
) {
    let mut priority = 0;
    while let Some((m, copy, gone)) = opening.recv().await {
        let key = m[1].first() == Some(&VIDEO_V2) && m[1].get(1).is_some_and(|f| f & 1 != 0);
        let mut gone = Some(gone);
        let s = tokio::select! {
            biased;
            _ = fired(&mut gone) => continue,
            s = conn.open_uni() => s,
        };
        let Ok(s) = s else {
            return;
        };
        let _ = s.set_priority(if key { 0 } else { next(&mut priority) });
        tokio::spawn(send(conn.clone(), s, m, copy, gone));
    }
}

/// One below the last priority, and from the top again after the lowest.
fn next(priority: &mut i32) -> i32 {
    *priority = priority.checked_sub(1).unwrap_or(-1);
    *priority
}

/// Completes when `gone` fires; never if its sender is dropped without firing.
async fn fired(gone: &mut Option<oneshot::Receiver<()>>) {
    if let Some(g) = gone {
        if g.await.is_ok() {
            return;
        }
        *gone = None;
    }
    std::future::pending::<()>().await
}

/// One message on its own stream, reset if `gone` fires before the viewer has it all, and
/// `copy` in a datagram if that takes longer than [`COPY_AFTER`].
async fn send(
    conn: quinn::Connection,
    mut s: quinn::SendStream,
    mut m: [Bytes; 3],
    mut copy: Option<Bytes>,
    mut gone: Option<oneshot::Receiver<()>>,
) {
    let reset = fired(&mut gone);
    tokio::pin!(reset);
    let sent = tokio::select! {
        biased;
        _ = &mut reset => false,
        r = s.write_all_chunks(&mut m) => r.is_ok(),
    };
    if !sent || s.finish().is_err() {
        let _ = s.reset(VarInt::from_u32(0));
        return;
    }
    let late = tokio::time::sleep(COPY_AFTER);
    tokio::pin!(late);
    loop {
        tokio::select! {
            biased;
            _ = &mut reset => {
                let _ = s.reset(VarInt::from_u32(0));
                return;
            }
            _ = s.stopped() => return,
            _ = &mut late, if copy.is_some() => {
                let _ = copy.take().map(|c| conn.send_datagram(c));
            }
        }
    }
}

/// The audio stream: `head`, its marker, then each message as it comes.
fn audio_stream(conn: quinn::Connection, head: Bytes) -> mpsc::UnboundedSender<Bytes> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Bytes>();
    tokio::spawn(async move {
        let Ok(mut s) = conn.open_uni().await else {
            return;
        };
        let _ = s.set_priority(1);
        if s.write_all(&head).await.is_err() || s.write_all(&[AUDIO]).await.is_err() {
            return;
        }
        while let Some(m) = rx.recv().await {
            let len = (m.len() as u32).to_be_bytes();
            if s.write_all(&len).await.is_err() || s.write_all(&m).await.is_err() {
                return;
            }
        }
        let _ = s.finish();
    });
    tx
}

/// A native viewer's side of the media connection, for tests: it pins the offered
/// certificate and reads messages off the streams as they complete.
#[cfg(test)]
pub mod receiver {
    use super::*;
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use rustls::{DigitallySignedStruct, SignatureScheme};
    use std::sync::atomic::AtomicBool;

    #[derive(Debug)]
    struct Pinned(String, Arc<rustls::crypto::CryptoProvider>);

    impl ServerCertVerifier for Pinned {
        fn verify_server_cert(
            &self,
            end: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            match hex(ring::digest::digest(&ring::digest::SHA256, end).as_ref()) == self.0 {
                true => Ok(ServerCertVerified::assertion()),
                false => Err(rustls::Error::General("not the pinned certificate".into())),
            }
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            Err(rustls::Error::General("TLS 1.3 only".into()))
        }

        fn verify_tls13_signature(
            &self,
            m: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(
                m,
                cert,
                dss,
                &self.1.signature_verification_algorithms,
            )
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.1.signature_verification_algorithms.supported_schemes()
        }
    }

    pub struct Receiver {
        pub conn: quinn::Connection,
        /// While set, a video stream that is not a keyframe is left unread after its header.
        pub hold: Arc<std::sync::atomic::AtomicBool>,
        /// How many video streams are left unread now.
        pub held: Arc<std::sync::atomic::AtomicUsize>,
        _endpoint: quinn::Endpoint,
        rx: mpsc::UnboundedReceiver<Result<Bytes, quinn::ReadError>>,
    }

    /// `port` on 127.0.0.1.
    pub fn v4(port: u16) -> SocketAddr {
        (Ipv4Addr::LOCALHOST, port).into()
    }

    /// `port` on ::1.
    pub fn v6(port: u16) -> SocketAddr {
        (Ipv6Addr::LOCALHOST, port).into()
    }

    /// Whether this machine has ::1.
    pub fn has_v6() -> bool {
        std::net::UdpSocket::bind(v6(0)).is_ok()
    }

    /// A TCP listener at `ip` and the default QUIC listener beside it, on a port that was
    /// free on both loopback addresses.
    pub async fn beside(ip: &str, hub: &Arc<Hub>) -> (tokio::net::TcpListener, Arc<Quic>) {
        for _ in 0..50 {
            let tcp = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
            let q = start(Place::BesideTcp, tcp.local_addr().ok(), hub).await;
            if let Some(q) = q.filter(|q| q.other.is_some() == has_v6()) {
                return (tcp, q);
            }
        }
        panic!("no port free on both loopback addresses beside {ip}");
    }

    /// A connection to `at` with ALPN `alpn`, pinning `cert`, on which the server may open
    /// up to `streams` streams at once.
    pub async fn dial(
        at: SocketAddr,
        cert: &str,
        alpn: &[u8],
        streams: u32,
    ) -> io::Result<(quinn::Endpoint, quinn::Connection)> {
        let config = config(cert, alpn, streams)?;
        let mut endpoint = quinn::Endpoint::client(match at {
            SocketAddr::V4(_) => v4(0),
            SocketAddr::V6(_) => v6(0),
        })?;
        endpoint.set_default_client_config(config);
        let conn = endpoint
            .connect(at, "localhost")
            .map_err(io::Error::other)?
            .await
            .map_err(io::Error::other)?;
        Ok((endpoint, conn))
    }

    pub fn config(cert: &str, alpn: &[u8], streams: u32) -> io::Result<quinn::ClientConfig> {
        // keep ring as the provider despite its lack of post-quantum support
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(io::Error::other)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned(cert.into(), provider)))
            .with_no_client_auth();
        tls.alpn_protocols = vec![alpn.to_vec()];
        let crypto =
            quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(io::Error::other)?;
        let mut config = quinn::ClientConfig::new(Arc::new(crypto));
        let mut transport = quinn::TransportConfig::default();
        transport
            .max_concurrent_uni_streams(VarInt::from_u32(streams))
            .stream_receive_window(VarInt::from_u32(1 << 20));
        config.transport_config(Arc::new(transport));
        Ok(config)
    }

    /// `connect_at` for `port` on 127.0.0.1.
    pub async fn connect(
        port: u16,
        cert: &str,
        token: &[u8],
        streams: u32,
    ) -> io::Result<Receiver> {
        connect_at(v4(port), cert, token, streams).await
    }

    /// Connects to `at` pinning `cert`, lets the server open up to `streams` streams at
    /// once, and sends `token`.
    pub async fn connect_at(
        at: SocketAddr,
        cert: &str,
        token: &[u8],
        streams: u32,
    ) -> io::Result<Receiver> {
        let (endpoint, conn) = dial(at, cert, ALPN, streams).await?;
        let mut s = conn.open_uni().await.map_err(io::Error::other)?;
        s.write_all(token).await.map_err(io::Error::other)?;
        s.finish().map_err(io::Error::other)?;
        let (tx, rx) = mpsc::unbounded_channel();
        let accepting = conn.clone();
        let hold = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let held = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (h, n) = (hold.clone(), held.clone());
        tokio::spawn(async move {
            while let Ok(s) = accepting.accept_uni().await {
                tokio::spawn(read(s, tx.clone(), h.clone(), n.clone()));
            }
        });
        Ok(Receiver {
            conn,
            hold,
            held,
            _endpoint: endpoint,
            rx,
        })
    }

    async fn read(
        mut s: quinn::RecvStream,
        tx: mpsc::UnboundedSender<Result<Bytes, quinn::ReadError>>,
        hold: Arc<std::sync::atomic::AtomicBool>,
        held: Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::atomic::Ordering::Relaxed;
        let mut first = [0u8; 2];
        match s.read_exact(&mut first[..1]).await {
            Ok(()) => {}
            Err(quinn::ReadExactError::ReadError(e)) => {
                let _ = tx.send(Err(e));
                return;
            }
            Err(quinn::ReadExactError::FinishedEarly(_)) => return,
        }
        if first[0] == AUDIO {
            let mut len = [0u8; 4];
            while s.read_exact(&mut len).await.is_ok() {
                let mut b = vec![0; u32::from_be_bytes(len) as usize];
                if s.read_exact(&mut b).await.is_err() {
                    return;
                }
                let _ = tx.send(Ok(Bytes::from(b)));
            }
            return;
        }
        let mut b = vec![first[0]];
        if first[0] == VIDEO_V2 && s.read_exact(&mut first[1..]).await.is_ok() {
            b.push(first[1]);
            if first[1] & 1 == 0 && hold.load(Relaxed) {
                held.fetch_add(1, Relaxed);
                while hold.load(Relaxed) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                held.fetch_sub(1, Relaxed);
            }
        }
        loop {
            match s.read_chunk(usize::MAX, true).await {
                Ok(Some(c)) => b.extend_from_slice(&c.bytes),
                Ok(None) => break,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            }
        }
        let _ = tx.send(Ok(Bytes::from(b)));
    }

    impl Receiver {
        /// The next whole message, or the error of a stream that was reset.
        pub async fn next(&mut self) -> Result<Bytes, quinn::ReadError> {
            tokio::time::timeout(Duration::from_secs(5), self.rx.recv())
                .await
                .expect("no media message within 5 s")
                .expect("the connection ended")
        }

        /// Whether any message or stream reset arrives within `d`.
        pub async fn more_within(&mut self, d: Duration) -> bool {
            tokio::time::timeout(d, self.rx.recv()).await.is_ok()
        }
    }

    /// What a [`relay`] stops passing on.
    #[derive(Clone, Copy, PartialEq)]
    pub enum Cut {
        ToViewer,
        FromViewer,
        Both,
    }

    /// A UDP relay to `port` on loopback, and the switch that makes it stop.
    pub async fn relay(
        port: u16,
        what: Cut,
    ) -> (u16, Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
        let front = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let back = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        back.connect(("127.0.0.1", port)).await.unwrap();
        let at = front.local_addr().unwrap().port();
        let cut = Arc::new(AtomicBool::new(false));
        let is_cut = cut.clone();
        let task = tokio::spawn(async move {
            let (mut b, mut r) = (vec![0; 2048], vec![0; 2048]);
            let mut viewer = None;
            loop {
                tokio::select! {
                    Ok((n, from)) = front.recv_from(&mut b) => {
                        viewer = Some(from);
                        if what == Cut::ToViewer || !is_cut.load(Ordering::Relaxed) {
                            let _ = back.send(&b[..n]).await;
                        }
                    }
                    Ok(n) = back.recv(&mut r) => {
                        let goes = what == Cut::FromViewer || !is_cut.load(Ordering::Relaxed);
                        if let (Some(v), true) = (viewer, goes) {
                            let _ = front.send_to(&r[..n], v).await;
                        }
                    }
                    else => break,
                }
            }
        });
        (at, cut, task)
    }
}

/// A browser's side of a WebTransport media session, for tests: just enough HTTP/3 to
/// ask for a session, and the streams the server opens in it.
#[cfg(test)]
pub mod browser {
    use super::*;

    pub struct Request<'a> {
        pub method_connect: bool,
        pub path: &'a str,
        /// Whether its settings say it speaks WebTransport.
        pub webtransport: bool,
        /// `:protocol`, or none if empty.
        pub protocol: &'a str,
        /// Whether its control stream starts with a frame HTTP/3 forbids there.
        pub broken: bool,
        /// Whether its settings go out only after its request.
        pub late: bool,
    }

    pub const MEDIA: Request<'static> = Request {
        method_connect: true,
        path: PATH,
        webtransport: true,
        protocol: "webtransport",
        broken: false,
        late: false,
    };

    pub struct Browser {
        pub conn: quinn::Connection,
        _endpoint: quinn::Endpoint,
        _control: quinn::SendStream,
        pub response: Vec<u8>,
        pub rx: mpsc::UnboundedReceiver<Bytes>,
    }

    fn string(b: &mut Vec<u8>, s: &[u8]) {
        assert!(s.len() < 0x7f);
        b.push(s.len() as u8);
        b.extend_from_slice(s);
    }

    /// Connects to `port` pinning `cert`, sends `req` and, if a 200 comes back, `token` on
    /// a stream of the session.
    pub async fn connect(
        port: u16,
        cert: &str,
        req: Request<'_>,
        token: &[u8],
    ) -> io::Result<Browser> {
        let (endpoint, conn) =
            super::receiver::dial(super::receiver::v4(port), cert, H3, 100).await?;
        let mut control = conn.open_uni().await.map_err(io::Error::other)?;
        let settings: &[u8] = match req.webtransport {
            true => &[0x33, 0x01, 0xab, 0x60, 0x37, 0x42, 0x01],
            false => &[],
        };
        let mut c = match req.broken {
            true => vec![0x00, 0x01, 0x00],
            false => vec![0x00],
        };
        c.extend_from_slice(&[0x04, settings.len() as u8]);
        c.extend_from_slice(settings);
        if !req.late {
            control.write_all(&c).await.map_err(io::Error::other)?;
        }
        let method = if req.method_connect { 0xcf } else { 0xd1 };
        let mut f = vec![0x00, 0x00, method, 0xd7, 0x50];
        string(&mut f, b"localhost");
        f.push(0x51);
        string(&mut f, req.path.as_bytes());
        if !req.protocol.is_empty() {
            f.extend_from_slice(&[0x27, 0x02]);
            f.extend_from_slice(b":protocol");
            string(&mut f, req.protocol.as_bytes());
        }
        assert!(f.len() < 64);
        let mut headers = vec![0x01, f.len() as u8];
        headers.extend_from_slice(&f);
        let mut response = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            let Ok((mut send, mut recv)) = conn.open_bi().await else {
                return;
            };
            if send.write_all(&headers).await.is_err() {
                return;
            }
            if req.late {
                tokio::time::sleep(Duration::from_millis(200)).await;
                let _ = control.write_all(&c).await;
            }
            let mut b = [0u8; 64];
            while response.len() < 2 || response.len() < 2 + response[1] as usize {
                match recv.read(&mut b).await {
                    Ok(Some(n)) => response.extend_from_slice(&b[..n]),
                    _ => return,
                }
            }
        })
        .await;
        let (tx, rx) = mpsc::unbounded_channel();
        let accepting = conn.clone();
        tokio::spawn(async move {
            while let Ok(mut s) = accepting.accept_uni().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let mut head = [0u8; 3];
                    let ours = s.read_exact(&mut head).await.is_ok() && head == [0x40, 0x54, 0];
                    match s.read_to_end(64 << 20).await {
                        Ok(b) if ours => {
                            let _ = tx.send(Bytes::from(b));
                        }
                        _ => {}
                    }
                });
            }
        });
        if response.get(2..4) == Some(&[0x00, 0x00]) && response.get(4) == Some(&0xd9) {
            let mut s = conn.open_uni().await.map_err(io::Error::other)?;
            let mut first = vec![0x40, 0x54, 0x00];
            first.extend_from_slice(token);
            s.write_all(&first).await.map_err(io::Error::other)?;
            s.finish().map_err(io::Error::other)?;
        }
        Ok(Browser {
            conn,
            _endpoint: endpoint,
            _control: control,
            response,
            rx,
        })
    }

    impl Browser {
        /// The next stream of the session, after its header, read to its end.
        pub async fn next(&mut self) -> Bytes {
            tokio::time::timeout(Duration::from_secs(5), self.rx.recv())
                .await
                .expect("no stream within 5 s")
                .expect("the connection ended")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(11_016), (2000, 2, 29));
        assert_eq!(civil(20_790), (2026, 12, 3));
    }

    #[tokio::test]
    async fn the_certificate_rolls_over_after_6_days_and_open_connections_keep_theirs() {
        let hub = Hub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let q = Quic::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let serving = tokio::spawn(serve(q.clone(), hub.clone()));
        let offer =
            |at| -> serde_json::Value { serde_json::from_str(&q.offer_at(&c, at)).unwrap() };
        let made = q.cert.lock().made;
        let first = offer(made + Duration::from_secs(5 * DAY));
        let cert = first["cert"].as_str().unwrap().to_string();
        let mut old = receiver::connect(
            q.port,
            &cert,
            first["token"].as_str().unwrap().as_bytes(),
            100,
        )
        .await
        .unwrap();
        on_quic(&c).await;

        let second = offer(made + ROLL);
        let rolled = second["cert"].as_str().unwrap();
        assert_ne!(rolled, cert);
        assert_eq!(offer(made + ROLL)["cert"], rolled, "once per roll");
        c.send_media(Bytes::from_static(&[0x05, 1]));
        assert_eq!(old.next().await.unwrap(), Bytes::from_static(&[0x05, 1]));

        let token = offer(made + ROLL)["token"].as_str().unwrap().to_string();
        assert!(receiver::connect(q.port, &cert, token.as_bytes(), 100)
            .await
            .is_err());
        let token = offer(made + ROLL)["token"].as_str().unwrap().to_string();
        let mut new = receiver::connect(q.port, rolled, token.as_bytes(), 100)
            .await
            .unwrap();
        assert!(matches!(
            closed(&old).await,
            quinn::ConnectionError::ApplicationClosed(_)
        ));
        c.send_media(Bytes::from_static(&[0x05, 2]));
        assert_eq!(new.next().await.unwrap(), Bytes::from_static(&[0x05, 2]));
        serving.abort();
    }

    #[tokio::test]
    async fn media_connections_use_bbr_with_a_bound() {
        let q = Quic::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let accepting = {
            let q = q.clone();
            tokio::spawn(async move { q.endpoint.accept().await.unwrap().await.unwrap() })
        };
        let cert = q.cert.lock().sha256.clone();
        let _r = receiver::connect(q.port, &cert, &[b'0'; TOKEN_LEN], 1)
            .await
            .unwrap();
        let conn = accepting.await.unwrap();
        assert!(conn
            .congestion_state()
            .into_any()
            .downcast::<crate::window::Window>()
            .is_ok());
    }

    #[tokio::test]
    async fn a_wrong_token_gets_nothing() {
        let hub = Hub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let q = Quic::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let serving = tokio::spawn(serve(q.clone(), hub.clone()));
        let offer: serde_json::Value = serde_json::from_str(&q.offer(&c)).unwrap();
        let r = receiver::connect(
            q.port,
            offer["cert"].as_str().unwrap(),
            &[b'0'; TOKEN_LEN],
            100,
        )
        .await
        .unwrap();
        assert!(matches!(
            closed(&r).await,
            quinn::ConnectionError::ApplicationClosed(_)
        ));
        assert!(matches!(*c.media.lock(), Slot::Ws));
        serving.abort();
    }

    #[tokio::test]
    async fn a_token_must_end_its_stream_and_nothing_else_is_taken_from_the_viewer() {
        let hub = Hub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let q = Quic::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let serving = tokio::spawn(serve(q.clone(), hub.clone()));
        let offer: serde_json::Value = serde_json::from_str(&q.offer(&c)).unwrap();
        let mut longer = offer["token"].as_str().unwrap().as_bytes().to_vec();
        longer.push(b'0');
        let r = receiver::connect(q.port, offer["cert"].as_str().unwrap(), &longer, 100)
            .await
            .unwrap();
        assert!(matches!(
            closed(&r).await,
            quinn::ConnectionError::ApplicationClosed(_)
        ));
        assert!(matches!(*c.media.lock(), Slot::Ws));

        let offer: serde_json::Value = serde_json::from_str(&q.offer(&c)).unwrap();
        let r = receiver::connect(
            q.port,
            offer["cert"].as_str().unwrap(),
            offer["token"].as_str().unwrap().as_bytes(),
            100,
        )
        .await
        .unwrap();
        on_quic(&c).await;
        r.conn.send_datagram(Bytes::from_static(b"x")).unwrap();
        for _ in 1..FIRST_UNI {
            let mut s = r.conn.open_uni().await.unwrap();
            s.write_all(&[0; 256]).await.unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(500), r.conn.open_uni())
                .await
                .is_err(),
            "a stream past the first {FIRST_UNI}"
        );
        on_quic(&c).await;
        serving.abort();
    }

    #[test]
    fn listen_quic_moves_or_turns_off_the_listener() {
        let arg = |v: &str| Place::from_arg(Some(&v.to_string()));
        assert_eq!(Place::from_arg(None), Place::BesideTcp);
        assert_eq!(arg("true"), Place::BesideTcp);
        assert_eq!(arg("false"), Place::Off);
        assert_eq!(arg("0.0.0.0:7003"), Place::At("0.0.0.0:7003".into()));
    }

    #[tokio::test]
    async fn the_listener_takes_the_tcp_listeners_address_and_number_and_needs_one() {
        let hub = Hub::new();
        let (_tcp, at) = loop {
            let free = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let at = free.local_addr().unwrap();
            drop(free);
            if let Ok(tcp) = std::net::TcpListener::bind(at) {
                break (tcp, at);
            }
        };
        let q = start(Place::BesideTcp, Some(at), &hub).await.unwrap();
        assert_eq!(
            q.endpoint.local_addr().unwrap(),
            at,
            "loopback stays loopback"
        );
        assert!(start(Place::BesideTcp, None, &hub).await.is_none());
        let anywhere = "127.0.0.1:0".parse().unwrap();
        assert!(start(Place::Off, Some(anywhere), &hub).await.is_none());
        let unix_only = start(Place::At("127.0.0.1:0".into()), None, &hub).await;
        assert!(unix_only
            .unwrap()
            .endpoint
            .local_addr()
            .unwrap()
            .ip()
            .is_loopback());
    }

    async fn answers(q: &Quic, at: SocketAddr) -> bool {
        let cert = q.cert.lock().sha256.clone();
        let dial = receiver::dial(at, &cert, ALPN, 1);
        matches!(
            tokio::time::timeout(Duration::from_secs(2), dial).await,
            Ok(Ok(_))
        )
    }

    /// Without IPv6 the server starts all the same, on IPv4 alone.
    #[tokio::test]
    async fn by_default_both_loopback_addresses_answer_a_handshake() {
        let hub = Hub::new();
        for ip in ["127.0.0.1", "0.0.0.0", "::1"] {
            if ip == "::1" && !receiver::has_v6() {
                continue;
            }
            let (_tcp, q) = receiver::beside(ip, &hub).await;
            assert!(answers(&q, receiver::v4(q.port)).await, "{ip}: 127.0.0.1");
            assert_eq!(
                answers(&q, receiver::v6(q.port)).await,
                receiver::has_v6(),
                "{ip}: ::1"
            );
        }
    }

    #[test]
    fn only_a_loopback_or_any_ipv4_tcp_listener_gets_the_other_loopback_address() {
        let other = |ip: &str| other_loopback(ip.parse().unwrap()).map(|a| a.to_string());
        assert_eq!(other("0.0.0.0").as_deref(), Some("::1"));
        assert_eq!(other("127.0.0.1").as_deref(), Some("::1"));
        assert_eq!(other("::1").as_deref(), Some("127.0.0.1"));
        for alone in ["::", "192.0.2.7", "127.0.0.2", "2001:db8::7"] {
            assert_eq!(other(alone), None, "{alone}");
        }
    }

    #[tokio::test]
    async fn an_address_given_to_listen_quic_is_the_only_one() {
        let hub = Hub::new();
        let tcp = Some(receiver::v4(1));
        let q = start(Place::At("127.0.0.1:0".into()), tcp, &hub)
            .await
            .unwrap();
        assert!(q.other.is_none());
        assert!(answers(&q, receiver::v4(q.port)).await);
    }

    #[tokio::test]
    async fn the_other_loopback_address_taken_leaves_the_first_listening() {
        if !receiver::has_v6() {
            return;
        }
        let hub = Hub::new();
        for _ in 0..50 {
            let taken = std::net::UdpSocket::bind(receiver::v6(0)).unwrap();
            let at = receiver::v4(taken.local_addr().unwrap().port());
            if let Some(q) = start(Place::BesideTcp, Some(at), &hub).await {
                assert!(q.other.is_none());
                assert!(answers(&q, at).await);
                return;
            }
        }
        panic!("no port free on 127.0.0.1");
    }

    #[tokio::test]
    async fn both_loopback_addresses_present_the_same_certificate_also_after_it_rolls_over() {
        if !receiver::has_v6() {
            return;
        }
        let hub = Hub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let (_tcp, q) = receiver::beside("127.0.0.1", &hub).await;
        let both = [receiver::v4(q.port), receiver::v6(q.port)];
        for at in both {
            assert!(answers(&q, at).await, "{at}: the first certificate");
        }
        let old = q.cert.lock().sha256.clone();
        let offer = q.offer_at(&c, SystemTime::now() + ROLL);
        let new = q.cert.lock().sha256.clone();
        assert_ne!(new, old);
        assert!(offer.contains(&new), "{offer}");
        for at in both {
            assert!(answers(&q, at).await, "{at}: the new certificate");
            assert!(
                receiver::dial(at, &old, ALPN, 1).await.is_err(),
                "{at}: the old certificate"
            );
        }
    }

    #[tokio::test]
    async fn a_udp_port_that_cannot_be_had_leaves_the_server_running_without_quic() {
        let hub = Hub::new();
        let taken = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let at = taken.local_addr().unwrap();
        let started = tokio::time::timeout(
            Duration::from_secs(1),
            start(Place::BesideTcp, Some(at), &hub),
        );
        assert!(started.await.expect("at once").is_none());
        let named = tokio::time::timeout(
            Duration::from_secs(1),
            start(Place::At(at.to_string()), None, &hub),
        );
        assert!(named.await.expect("at once").is_none());
    }

    /// A few bytes that look random, the same on every run.
    fn noise(n: usize, mut x: u64) -> Vec<u8> {
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    async fn reply(s: &tokio::net::UdpSocket, within: Duration) -> Option<Vec<u8>> {
        let mut b = vec![0; 2048];
        let n = tokio::time::timeout(within, s.recv(&mut b))
            .await
            .ok()?
            .unwrap();
        Some(b[..n].to_vec())
    }

    #[tokio::test]
    async fn before_a_handshake_only_what_quic_requires_and_never_more_than_was_sent() {
        let hub = Hub::new();
        let q = start(Place::At("127.0.0.1:0".into()), None, &hub)
            .await
            .unwrap();
        let s = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        s.connect(q.endpoint.local_addr().unwrap()).await.unwrap();
        for (i, n) in [1, 21, 64, 300, 1199, 1200, 1452].into_iter().enumerate() {
            for first in [0x40, 0x5f, 0xc0, 0xe0] {
                let mut d = noise(n, 0x9e37_79b9 + i as u64 * 31 + first as u64);
                d[0] = first;
                if first >= 0xc0 && n > 5 {
                    d[1..5].copy_from_slice(&1u32.to_be_bytes());
                }
                s.send(&d).await.unwrap();
                let quiet = reply(&s, Duration::from_millis(300)).await;
                assert_eq!(quiet, None, "{n} bytes, first {first:#x}");
            }
        }
        let mut unknown = vec![0u8; 1200];
        unknown[0] = 0xc0;
        unknown[1..5].copy_from_slice(&0x1a2a_3a4au32.to_be_bytes());
        unknown[5] = 8;
        unknown[14] = 8;
        s.send(&unknown[..1199]).await.unwrap();
        let quiet = reply(&s, Duration::from_millis(300)).await;
        assert_eq!(quiet, None, "a short packet of another version");
        s.send(&unknown).await.unwrap();
        let vn = reply(&s, Duration::from_secs(5))
            .await
            .expect("version negotiation");
        assert_eq!(vn[1..5], [0, 0, 0, 0]);
        assert!(vn.len() < 64, "{} bytes", vn.len());
    }

    #[test]
    fn a_connection_keeps_losing_packets_from_the_second_loss_until_30_s_after_the_last() {
        let t = Instant::now();
        let at = |s: u64| t + Duration::from_secs(s);
        let mut l = Losses::default();
        let mut look = |lost, s| {
            l.look(lost, at(s));
            l.go_on(at(s))
        };
        assert!(!look(0, 0));
        assert!(!look(6, 1), "the start");
        assert!(!look(7, 31), "the second 30 s after the first");
        assert!(!look(7, 32));
        assert!(look(8, 60), "29 s after it");
        assert!(look(8, 89), "29 s after the last");
        assert!(!look(8, 90), "30 s after the last");
        assert!(!look(9, 91), "one alone");
        assert!(look(10, 92));
    }

    #[test]
    fn a_session_s_datagrams_start_with_a_quarter_of_its_id() {
        assert_eq!(datagram_head(0), [0][..]);
        assert_eq!(datagram_head(4 * 63), [63][..]);
        assert_eq!(datagram_head(4 * 64), [0x40, 64][..]);
        assert_eq!(datagram_head(4 * 16_384), [0x80, 0, 0x40, 0][..]);
    }

    #[test]
    fn a_connection_is_silent_only_with_a_question_open_and_a_websocket_that_answers() {
        let t = Instant::now();
        let at = |ms: u64| t + Duration::from_millis(ms);
        let (lively, dull) = (Duration::from_millis(400), Duration::from_millis(1100));
        let ms = |d: Duration| d.as_millis();
        let (trip, other) = (Duration::from_nanos(5), Duration::from_nanos(6));
        let mut s = Silence::default();
        assert_eq!(ms(s.look(trip, 9, lively, at(0))), 0, "just heard");
        assert_eq!(ms(s.look(trip, 9, lively, at(9000))), 0, "nothing asked");
        assert_eq!(ms(s.look(trip, 10, lively, at(9100))), 0);
        assert_eq!(ms(s.look(trip, 10, lively, at(9900))), 800);
        assert_eq!(ms(s.look(trip, 11, dull, at(10_000))), 0, "all is silent");
        assert_eq!(ms(s.look(trip, 11, lively, at(12_000))), 0);
        assert_eq!(ms(s.look(trip, 11, lively, at(13_000))), 1000, "still open");
        assert_eq!(ms(s.look(other, 12, lively, at(13_100))), 0, "heard again");
    }

    /// How long a handshake takes when all the server sends in the 100 ms after its Retry is lost.
    async fn handshake_with_a_loss() -> Duration {
        let hub = Hub::new();
        let q = start(Place::At("127.0.0.1:0".into()), None, &hub)
            .await
            .unwrap();
        let front = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let back = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        back.connect(q.endpoint.local_addr().unwrap())
            .await
            .unwrap();
        let at = front.local_addr().unwrap();
        let cert = q.cert.lock().sha256.clone();
        let relay = async {
            let (mut b, mut r) = (vec![0; 2048], vec![0; 2048]);
            let (mut viewer, mut lossy) = (at, None);
            loop {
                tokio::select! {
                    n = front.recv_from(&mut b) => {
                        let (n, from) = n.unwrap();
                        viewer = from;
                        back.send(&b[..n]).await.unwrap();
                    }
                    n = back.recv(&mut r) => {
                        let n = n.unwrap();
                        let retry = r[0] & 0xf0 == 0xf0;
                        let until = Duration::from_millis(100);
                        let lost = !retry
                            && lossy.get_or_insert_with(std::time::Instant::now).elapsed() < until;
                        if !lost {
                            front.send_to(&r[..n], viewer).await.unwrap();
                        }
                    }
                }
            }
        };
        let t = std::time::Instant::now();
        tokio::select! {
            () = relay => {}
            c = receiver::dial(at, &cert, ALPN, 1) => drop(c.unwrap()),
        }
        let took = t.elapsed();
        assert!(
            took > Duration::from_millis(100),
            "nothing was lost: {took:?}"
        );
        took
    }

    /// A busy machine can only make one slower, so the fastest of a few counts.
    #[tokio::test]
    async fn a_lost_handshake_is_sent_again_well_within_a_second() {
        let mut took = vec![];
        for _ in 0..5 {
            took.push(handshake_with_a_loss().await);
            if took.last() < Some(&Duration::from_millis(900)) {
                return;
            }
        }
        panic!("{took:?}");
    }

    #[tokio::test]
    async fn a_spoofed_source_gets_only_retries_smaller_than_what_it_sent() {
        let hub = Hub::new();
        let q = start(Place::At("127.0.0.1:0".into()), None, &hub)
            .await
            .unwrap();
        let server = q.endpoint.local_addr().unwrap();
        let front = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let back = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        back.connect(server).await.unwrap();
        let port = front.local_addr().unwrap().port();
        let cert = q.cert.lock().sha256.clone();
        let client = tokio::spawn(async move {
            let _ = receiver::connect(port, &cert, &[b'0'; TOKEN_LEN], 1).await;
        });
        let (mut sent, mut packets, mut got, mut replies) = (0, 0, 0, Vec::new());
        let (mut b, mut r) = (vec![0; 2048], vec![0; 2048]);
        let mut until = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut forwarding = true;
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(until) => match forwarding {
                    true => {
                        forwarding = false;
                        client.abort();
                        until = tokio::time::Instant::now() + Duration::from_millis(500);
                    }
                    false => break,
                },
                n = front.recv_from(&mut b), if forwarding => {
                    let (n, _) = n.unwrap();
                    sent += n;
                    packets += 1;
                    back.send(&b[..n]).await.unwrap();
                }
                n = back.recv(&mut r) => {
                    let n = n.unwrap();
                    got += n;
                    replies.push(r[..n.min(5)].to_vec());
                }
            }
        }
        assert!(sent >= 1200, "{sent}");
        assert!(!replies.is_empty());
        assert!(replies.len() <= packets, "{} for {packets}", replies.len());
        let retry = |p: &Vec<u8>| p.len() == 5 && p[0] & 0xf0 == 0xf0 && p[1..5] == [0, 0, 0, 1];
        assert!(replies.iter().all(retry), "only Retry: {replies:x?}");
        assert!(got * 5 < sent, "{got} bytes back for {sent}");
    }

    #[tokio::test]
    async fn the_handshake_names_no_one_and_a_refusal_carries_no_reason_or_data() {
        let hub = Hub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let q = Quic::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let serving = tokio::spawn(serve(q.clone(), hub.clone()));
        let offer: serde_json::Value = serde_json::from_str(&q.offer(&c)).unwrap();
        let r = receiver::connect(
            q.port,
            offer["cert"].as_str().unwrap(),
            &[b'0'; TOKEN_LEN],
            100,
        )
        .await
        .unwrap();
        let certs = r
            .conn
            .peer_identity()
            .unwrap()
            .downcast::<Vec<rustls::pki_types::CertificateDer<'static>>>()
            .unwrap();
        let der = certs[0].as_ref();
        for name in [&b"rcgen"[..], b"starfold", b"quinn"] {
            assert!(!der.windows(name.len()).any(|w| w == name));
        }
        match closed(&r).await {
            quinn::ConnectionError::ApplicationClosed(c) => {
                assert_eq!(c.error_code, VarInt::from_u32(1));
                assert!(c.reason.is_empty());
            }
            e => panic!("{e:?}"),
        }
        let rx = r.conn.stats().frame_rx;
        assert_eq!((rx.stream, rx.datagram), (0, 0));
        serving.abort();
    }

    async fn on_quic(c: &Arc<Client>) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !matches!(*c.media.lock(), Slot::Quic(_)) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("not on QUIC within 5 s");
    }

    async fn closed(r: &receiver::Receiver) -> quinn::ConnectionError {
        tokio::time::timeout(Duration::from_secs(5), r.conn.closed())
            .await
            .expect("still open after 5 s")
    }

    async fn held(r: &receiver::Receiver, n: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while r.held.load(std::sync::atomic::Ordering::Relaxed) < n {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("streams not held within 5 s");
    }

    /// A protocol 2 video message: `stripe`, `frame`, its flags (1: a keyframe, 2: a
    /// paintover) and `len` bytes.
    fn video(stripe: u8, frame: u32, flags: u8, len: usize) -> Bytes {
        let mut m = vec![0u8; HDR_V2];
        m[0] = VIDEO_V2;
        m[1] = flags;
        m[2..6].copy_from_slice(&frame.to_be_bytes());
        m[10] = stripe;
        m[16..20].copy_from_slice(&7u32.to_be_bytes());
        m.extend((0..len).map(|i| (i * 7 % 251) as u8));
        Bytes::from(m)
    }

    #[tokio::test]
    async fn a_keyframe_painted_over_or_not_resets_the_older_frames_of_its_stripe_only() {
        let (c, mut r, serving) = attached(100).await;
        let other = video(1, 1, 0, 100);
        c.send_media(other.clone());
        assert_eq!(r.next().await.unwrap(), other);
        let audio = Bytes::from_static(&[AUDIO, 9, 9]);
        c.send_media(audio.clone());
        assert_eq!(r.next().await.unwrap(), audio);
        r.hold.store(true, std::sync::atomic::Ordering::Relaxed);
        c.send_media(video(0, 2, 0, 8 << 20));
        c.send_media(video(1, 2, 0, 8 << 20));
        held(&r, 2).await;
        let later = Bytes::from_static(&[AUDIO, 8]);
        c.send_media(later.clone());
        assert_eq!(r.next().await.unwrap(), later, "audio behind stalled video");
        let key = video(0, 3, 3, 100);
        c.send_media(key.clone());
        assert_eq!(r.next().await.unwrap(), key);
        r.hold.store(false, std::sync::atomic::Ordering::Relaxed);
        let mut got = [r.next().await, r.next().await];
        got.sort_by_key(|g| g.is_ok());
        assert!(
            matches!(got[0], Err(quinn::ReadError::Reset(_))),
            "{:?}",
            got[0]
        );
        assert_eq!(got[1].as_ref().unwrap(), &video(1, 2, 0, 8 << 20));
        serving.abort();
    }

    #[tokio::test]
    async fn a_large_picture_is_through_before_a_smaller_one_sent_after_it() {
        let (c, mut r, serving) = attached(100).await;
        for n in 0..5 {
            let large = video(0, 2 * n, 0, 1_000_000);
            let small = video(1, 2 * n + 1, 0, 500_000);
            c.send_media(large.clone());
            c.send_media(small.clone());
            let first = r.next().await.unwrap();
            assert_eq!(first.len(), large.len(), "the newer picture came first");
            assert_eq!(r.next().await.unwrap(), small);
        }
        serving.abort();
    }

    #[tokio::test]
    async fn a_keyframe_passes_the_pictures_of_other_stripes() {
        let (c, mut r, serving) = attached(100).await;
        for n in 0..5 {
            let large = video(0, 2 * n, 0, 8 << 20);
            let key = video(1, 2 * n + 1, 1, 100_000);
            c.send_media(large.clone());
            c.send_media(key.clone());
            assert_eq!(r.next().await.unwrap().len(), key.len());
            assert_eq!(r.next().await.unwrap().len(), large.len());
        }
        serving.abort();
    }

    #[test]
    fn priorities_go_down_and_start_again_after_the_lowest() {
        let mut p = 0;
        assert_eq!((next(&mut p), next(&mut p)), (-1, -2));
        p = i32::MIN + 1;
        assert_eq!((next(&mut p), next(&mut p)), (i32::MIN, -1));
    }

    #[tokio::test]
    async fn audio_and_a_keyframe_pass_video_waiting_for_a_stream() {
        let (c, mut r, serving) = attached(3).await;
        let audio = Bytes::from_static(&[AUDIO, 9]);
        c.send_media(audio.clone());
        assert_eq!(r.next().await.unwrap(), audio);
        r.hold.store(true, std::sync::atomic::Ordering::Relaxed);
        let stalled = video(1, 2, 0, 8 << 20);
        c.send_media(video(0, 2, 0, 8 << 20));
        c.send_media(stalled.clone());
        held(&r, 2).await;
        c.send_media(video(0, 3, 0, 100));
        let waiting = video(1, 3, 0, 100);
        c.send_media(waiting.clone());
        let later = Bytes::from_static(&[AUDIO, 8]);
        c.send_media(later.clone());
        assert_eq!(
            r.next().await.unwrap(),
            later,
            "audio behind video waiting for a stream"
        );
        let key = video(0, 4, 1, 100);
        c.send_media(key.clone());
        let after = Bytes::from_static(&[AUDIO, 7]);
        c.send_media(after.clone());
        assert_eq!(r.next().await.unwrap(), after);
        r.hold.store(false, std::sync::atomic::Ordering::Relaxed);
        let mut got = Vec::new();
        for _ in 0..4 {
            got.push(r.next().await);
        }
        let resets = got
            .iter()
            .filter(|g| matches!(g, Err(quinn::ReadError::Reset(_))))
            .count();
        assert_eq!(resets, 1, "{got:?}");
        let mut got: Vec<Bytes> = got.into_iter().filter_map(Result::ok).collect();
        let mut want = vec![stalled, waiting, key];
        got.sort();
        want.sort();
        assert_eq!(got, want);
        assert!(
            !r.more_within(Duration::from_millis(500)).await,
            "a stream opened for a frame the keyframe replaced"
        );
        serving.abort();
    }

    struct Serving {
        task: tokio::task::JoinHandle<()>,
        _ws: mpsc::UnboundedReceiver<crate::hub::Out>,
    }

    impl Serving {
        fn abort(&self) {
            self.task.abort();
        }
    }

    /// A viewer on QUIC that lets the server open `streams` streams at once.
    async fn attached(streams: u32) -> (Arc<Client>, receiver::Receiver, Serving) {
        let hub = Hub::new();
        let (tx, ws) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let q = Quic::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let serving = tokio::spawn(serve(q.clone(), hub.clone()));
        let offer: serde_json::Value = serde_json::from_str(&q.offer(&c)).unwrap();
        let r = receiver::connect(
            q.port,
            offer["cert"].as_str().unwrap(),
            offer["token"].as_str().unwrap().as_bytes(),
            streams,
        )
        .await
        .unwrap();
        on_quic(&c).await;
        (
            c,
            r,
            Serving {
                task: serving,
                _ws: ws,
            },
        )
    }

    fn counted(m: Bytes, n: u32) -> Bytes {
        let mut b = m.to_vec();
        b.extend_from_slice(&n.to_be_bytes());
        Bytes::from(b)
    }

    #[tokio::test]
    async fn a_browser_whose_settings_arrive_after_its_request_still_gets_its_session() {
        let hub = Hub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let q = Quic::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let serving = tokio::spawn(serve(q.clone(), hub.clone()));
        let offer: serde_json::Value = serde_json::from_str(&q.offer(&c)).unwrap();
        let late = browser::Request {
            late: true,
            ..browser::MEDIA
        };
        let b = browser::connect(
            q.port,
            offer["cert"].as_str().unwrap(),
            late,
            offer["token"].as_str().unwrap().as_bytes(),
        )
        .await
        .unwrap();
        assert_eq!(b.response.get(4), Some(&0xd9), "{:02x?}", b.response);
        on_quic(&c).await;
        serving.abort();
    }

    #[tokio::test]
    async fn a_browser_session_takes_the_token_and_ends_each_video_stream_with_its_stripes_count() {
        let hub = Hub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let q = Quic::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let serving = tokio::spawn(serve(q.clone(), hub.clone()));
        let offer: serde_json::Value = serde_json::from_str(&q.offer(&c)).unwrap();
        let mut b = browser::connect(
            q.port,
            offer["cert"].as_str().unwrap(),
            browser::MEDIA,
            offer["token"].as_str().unwrap().as_bytes(),
        )
        .await
        .unwrap();
        assert_eq!(b.response.get(4), Some(&0xd9), "{:02x?}", b.response);
        on_quic(&c).await;
        let sent = [video(0, 1, 1, 10), video(0, 2, 0, 10), video(1, 2, 0, 10)];
        sent.iter().for_each(|m| c.send_media(m.clone()));
        let mut got = vec![b.next().await, b.next().await, b.next().await];
        got.sort();
        let mut want = vec![
            counted(sent[0].clone(), 0),
            counted(sent[1].clone(), 1),
            counted(sent[2].clone(), 0),
        ];
        want.sort();
        assert_eq!(got, want);
        serving.abort();
    }

    /// A browser that has yet to show a picture it can read, once the server has heard from it on
    /// QUIC, and whether its media still waits to move there: a machine may take longer than that.
    async fn moving() -> (
        Arc<Client>,
        browser::Browser,
        tokio::task::JoinHandle<()>,
        bool,
    ) {
        let hub = Hub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        c.started.store(true, Ordering::Relaxed);
        c.needs_keyframe.store(false, Ordering::Relaxed);
        c.legible.store(true, Ordering::Relaxed);
        let (to, mut heard) = mpsc::channel(1);
        *c.datagrams.lock() = Some(to);
        c.inflight.lock().push_back(crate::hub::Inflight {
            id: 7,
            sent: Instant::now(),
            bytes: 100,
            held: false,
            pass: false,
            sharpens: false,
        });
        let q = Quic::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let serving = tokio::spawn(serve(q.clone(), hub.clone()));
        let offer: serde_json::Value = serde_json::from_str(&q.offer(&c)).unwrap();
        let b = browser::connect(
            q.port,
            offer["cert"].as_str().unwrap(),
            browser::MEDIA,
            offer["token"].as_str().unwrap().as_bytes(),
        )
        .await
        .unwrap();
        let ack = [&datagram_head(0)[..], b"ack"].concat();
        b.conn.send_datagram(ack.into()).unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), heard.recv()).await;
        assert_eq!(got.unwrap().as_deref(), Some(&b"ack"[..]));
        let waits = matches!(*c.media.lock(), Slot::Ws);
        (c, b, serving, waits)
    }

    #[tokio::test]
    async fn a_browser_is_heard_on_quic_before_its_media_moves_there() {
        for _ in 0..10 {
            let (_c, _b, serving, waits) = moving().await;
            serving.abort();
            if waits {
                return;
            }
        }
        panic!("only heard after the move");
    }

    #[tokio::test]
    async fn a_session_that_ends_before_its_media_moved_there_costs_no_keyframe() {
        for _ in 0..10 {
            let (c, b, serving, waits) = moving().await;
            b.conn.close(VarInt::from_u32(0), b"");
            // the server's task for the session holds the viewer until it is done with it
            tokio::time::timeout(Duration::from_secs(5), async {
                while Arc::strong_count(&c) > 2 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the session is over within 5 s");
            serving.abort();
            let goes_on = c.started.load(Ordering::Relaxed);
            if waits && goes_on && !c.needs_keyframe.load(Ordering::Relaxed) {
                assert!(matches!(*c.media.lock(), Slot::Ws));
                return;
            }
        }
        panic!("the media moved to a session that had ended");
    }

    #[tokio::test]
    async fn on_a_link_that_keeps_losing_packets_the_copy_of_a_lost_picture_comes_first() {
        let hub = Hub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let q = Quic::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let serving = tokio::spawn(serve(q.clone(), hub.clone()));
        let offer: serde_json::Value = serde_json::from_str(&q.offer(&c)).unwrap();
        let (at, cut, relaying) = receiver::relay(q.port, receiver::Cut::ToViewer).await;
        let mut b = browser::connect(
            at,
            offer["cert"].as_str().unwrap(),
            browser::MEDIA,
            offer["token"].as_str().unwrap().as_bytes(),
        )
        .await
        .unwrap();
        on_quic(&c).await;
        let conn = b.conn.clone();
        for n in 0..5 {
            c.send_media(video(0, n, (n == 0) as u8, 10));
            assert_eq!(b.next().await.len(), HDR_V2 + 14);
            let copy = tokio::time::timeout(Duration::from_millis(60), conn.read_datagram());
            assert!(copy.await.is_err(), "a copy before anything was lost");
        }
        let mut copied = false;
        for n in 5..100 {
            cut.store(true, Ordering::Relaxed);
            c.send_media(video(0, n, 0, 10));
            tokio::time::sleep(Duration::from_millis(5)).await;
            cut.store(false, Ordering::Relaxed);
            let m = counted(video(0, n, 0, 10), n);
            let copy = [&[0], &m[..]].concat();
            while !copied {
                tokio::select! {
                    d = conn.read_datagram() => copied = d.unwrap() == copy,
                    s = b.next() => {
                        assert_eq!(s, m);
                        break;
                    }
                }
            }
            if copied {
                assert_eq!(b.next().await, m, "its stream still ends");
                break;
            }
        }
        assert!(copied, "no copy came before the lost picture did");
        serving.abort();
        relaying.abort();
    }

    #[tokio::test]
    async fn a_browser_asking_for_anything_else_is_refused_with_no_reason_and_no_media() {
        let hub = Hub::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        let c = hub.add_client(tx);
        let q = Quic::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let serving = tokio::spawn(serve(q.clone(), hub.clone()));
        let ask = |method_connect, path, webtransport, protocol| browser::Request {
            method_connect,
            path,
            webtransport,
            protocol,
            broken: false,
            late: false,
        };
        let broken = browser::Request {
            broken: true,
            ..browser::MEDIA
        };
        let asks = [
            ("a GET", ask(false, PATH, true, "webtransport")),
            ("another path", ask(true, "/", true, "webtransport")),
            ("a longer path", ask(true, "/media/x", true, "webtransport")),
            ("no WebTransport", ask(true, PATH, false, "webtransport")),
            ("no :protocol", ask(true, PATH, true, "")),
            ("another :protocol", ask(true, PATH, true, "connect-udp")),
            ("a HEADERS frame on the control stream", broken),
            ("a wrong token", browser::MEDIA),
        ];
        for (what, req) in asks {
            let answered = what == "a wrong token";
            let offer: serde_json::Value = serde_json::from_str(&q.offer(&c)).unwrap();
            let token = match answered {
                false => offer["token"].as_str().unwrap().as_bytes().to_vec(),
                true => vec![b'0'; TOKEN_LEN],
            };
            let t0 = std::time::Instant::now();
            let mut b = browser::connect(q.port, offer["cert"].as_str().unwrap(), req, &token)
                .await
                .unwrap();
            let e = tokio::time::timeout(Duration::from_secs(2), b.conn.closed())
                .await
                .unwrap_or_else(|_| panic!("{what}: still open"));
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "{what}: {:?}",
                t0.elapsed()
            );
            match e {
                quinn::ConnectionError::ApplicationClosed(e) => {
                    assert_eq!(e.error_code, VarInt::from_u32(1), "{what}");
                    assert!(e.reason.is_empty(), "{what}: {:?}", e.reason);
                }
                e => panic!("{what}: {e:?}"),
            }
            match answered {
                true => assert_eq!(b.response.get(2..5), Some(&[0, 0, 0xd9][..]), "{what}"),
                false => assert!(b.response.is_empty(), "{what}: {:02x?}", b.response),
            }
            c.send_media(video(0, 1, 1, 10));
            assert!(b.rx.try_recv().is_err(), "{what}");
            assert!(matches!(*c.media.lock(), Slot::Ws), "{what}");
        }
        serving.abort();
    }
}
