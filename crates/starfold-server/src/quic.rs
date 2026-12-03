//! A viewer's media on QUIC (--listen-quic): its video and audio over UDP, beside the
//! WebSocket that keeps everything else, so a lost packet delays only the frame it belongs
//! to and never the frames behind it.
//!
//! A protocol 2 viewer sends `media,quic` on its WebSocket and gets
//! `{"t":"media-offer","quic":<port>,"token":"<64 hex digits>","cert":"<64 hex digits>"}`,
//! or `{"t":"media-offer"}` from a server without the listener. It connects to that UDP
//! port with ALPN `starfold-media`, accepts the server's certificate only if its SHA-256
//! is `cert`, opens one unidirectional stream, sends the token on it and ends the stream,
//! within 5 s. That stream is all the server takes from the viewer: no datagrams, no
//! other stream. The token follows the same rules as on TCP (media.rs), and so do the
//! switch notices on the WebSocket, with `"on":"quic"`.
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
//! The certificate is self-signed, made at startup and again on the first offer after it
//! is 6 days old, valid for 13 days from the start of the day it was made in (WebTransport
//! accepts a pinned certificate for at most 14). Open connections keep theirs; a viewer
//! that was offered the old one and connects after the switch fails the handshake and
//! stays on the WebSocket until it asks again.

use crate::hub::{Client, Hub};
use crate::media::{carry, Slot, Tokens, TOKEN_LEN, TOKEN_WAIT};
use crate::negotiate::{HDR_V2, VIDEO_V2};
use bytes::Bytes;
use parking_lot::Mutex;
use quinn::VarInt;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};

pub const ALPN: &[u8] = b"starfold-media";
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
    cert: Mutex<Cert>,
}

struct Cert {
    sha256: String,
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
fn make(now: SystemTime) -> io::Result<(quinn::ServerConfig, Cert)> {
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
    params.not_before = date(day);
    params.not_after = date(day + VALID_DAYS);
    let key = rcgen::KeyPair::generate().map_err(io::Error::other)?;
    let cert = params.self_signed(&key).map_err(io::Error::other)?;
    let der = cert.der().clone();
    let sha256 = hex(ring::digest::digest(&ring::digest::SHA256, &der).as_ref());
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut tls = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(vec![der], key.into())
        .map_err(io::Error::other)?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let crypto =
        quinn::crypto::rustls::QuicServerConfig::try_from(tls).map_err(io::Error::other)?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    let mut transport = quinn::TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(VarInt::from_u32(0))
        .max_concurrent_uni_streams(VarInt::from_u32(1))
        .stream_receive_window(VarInt::from_u32(TOKEN_WINDOW))
        .receive_window(VarInt::from_u32(TOKEN_WINDOW))
        .datagram_receive_buffer_size((feedback() == Feedback::Datagram).then_some(1 << 16))
        .keep_alive_interval(Some(Duration::from_secs(5)));
    if std::env::var("STARFOLD_BENCH_QUIC_CC").as_deref() == Ok("bbr") {
        transport.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    }
    config.transport_config(Arc::new(transport));
    Ok((config, Cert { sha256, made: now }))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Quic {
    /// Listens on `at` (UDP) with a new certificate.
    pub fn bind(at: SocketAddr) -> io::Result<Arc<Self>> {
        let (config, cert) = make(SystemTime::now())?;
        let endpoint = quinn::Endpoint::server(config, at)?;
        Ok(Arc::new(Quic {
            port: endpoint.local_addr()?.port(),
            tokens: Tokens::default(),
            endpoint,
            cert: Mutex::new(cert),
        }))
    }

    pub fn port(&self) -> u16 {
        self.port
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
                        self.endpoint.set_server_config(Some(config));
                        *cert = new;
                    }
                    Err(e) => log::warn!("--listen-quic: a new certificate: {e}"),
                }
            }
            cert.sha256.clone()
        };
        format!(
            r#"{{"t":"media-offer","quic":{},"token":"{}","cert":"{}"}}"#,
            self.port,
            self.tokens.issue(c),
            sha256
        )
    }
}

/// Accepts media connections for as long as the server runs.
pub async fn serve(q: Arc<Quic>, hub: Arc<Hub>) {
    while let Some(incoming) = q.endpoint.accept().await {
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
            conn.close(VarInt::from_u32(1), b"refused");
            return Err(e);
        }
    };
    let Some((c, offer)) = q.tokens.redeem(&token) else {
        conn.close(VarInt::from_u32(1), b"refused");
        return Err(io::Error::other("refused: not a token handed out"));
    };
    let closing = conn.clone();
    let (done, delivered) = mpsc::unbounded_channel();
    let done = (feedback() == Feedback::Delivery).then_some(done);
    let heard = hear(conn.clone(), c.clone(), hub, delivered);
    let r = tokio::select! {
        r = carry(hub, c, offer, Slot::Quic, |rx, stop| pump(conn, rx, stop, done)) => r,
        _ = heard => Ok(()),
    };
    closing.close(VarInt::from_u32(0), b"");
    r
}

/// Bench only (STARFOLD_BENCH_QUIC_FEEDBACK): where the media's feedback comes from besides
/// the WebSocket. `datagram`: the viewer sends acks (`a`, epoch, frame) and keyframe
/// requests (`k`, epoch) as datagrams on this connection. `delivery`: a video stream the
/// viewer has acknowledged in full counts as an ack of its frame.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Feedback {
    Off,
    Datagram,
    Delivery,
}

fn feedback() -> Feedback {
    static F: std::sync::LazyLock<Feedback> = std::sync::LazyLock::new(|| {
        match std::env::var("STARFOLD_BENCH_QUIC_FEEDBACK").as_deref() {
            Ok("datagram") => Feedback::Datagram,
            Ok("delivery") => Feedback::Delivery,
            _ => Feedback::Off,
        }
    });
    *F
}

/// Takes the feedback `feedback()` allows until the connection ends; never returns.
async fn hear(
    conn: quinn::Connection,
    c: Arc<Client>,
    hub: &Hub,
    mut delivered: mpsc::UnboundedReceiver<u32>,
) {
    let be = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    loop {
        tokio::select! {
            d = conn.read_datagram(), if feedback() == Feedback::Datagram => {
                let Ok(d) = d else { break };
                let at = crate::trace::wall_ms();
                let woke = match (d.first(), d.len()) {
                    (Some(b'a'), 9) => {
                        crate::trace::emit(serde_json::json!({"e": "ackmsg", "c": c.id,
                            "f": be(&d[5..9]), "at": at, "via": "quic"}));
                        c.ack(Some(be(&d[1..5])), be(&d[5..9]))
                    }
                    (Some(b'k'), 5) => {
                        crate::trace::emit(serde_json::json!({"e": "kfmsg", "c": c.id,
                            "at": at, "via": "quic"}));
                        c.request_keyframe(Some(be(&d[1..5])))
                    }
                    _ => false,
                };
                if woke {
                    hub.wake();
                }
            }
            f = delivered.recv(), if feedback() == Feedback::Delivery => {
                let Some(f) = f else { break };
                c.on_ack(f);
                hub.wake();
            }
            else => break,
        }
    }
    std::future::pending::<()>().await
}

/// A video stream still being sent or retransmitted.
struct Live {
    stripe: u8,
    epoch: u32,
    reset: oneshot::Sender<()>,
}

/// Sends what the viewer's link queues until the link is dropped or the peer closes.
async fn pump(
    conn: quinn::Connection,
    mut rx: mpsc::UnboundedReceiver<Bytes>,
    mut stop: oneshot::Receiver<()>,
    done: Option<mpsc::UnboundedSender<u32>>,
) -> io::Result<()> {
    let mut audio: Option<mpsc::UnboundedSender<Bytes>> = None;
    let mut live: Vec<Live> = Vec::new();
    let (open, opening) = mpsc::unbounded_channel();
    let opener = tokio::spawn(open_in_order(conn.clone(), opening, done));
    loop {
        let m = tokio::select! {
            biased;
            _ = &mut stop => break,
            _ = conn.closed() => break,
            m = rx.recv() => match m {
                Some(m) => m,
                None => break,
            },
        };
        if m.first() == Some(&AUDIO) {
            audio
                .get_or_insert_with(|| audio_stream(conn.clone()))
                .send(m)
                .ok();
            continue;
        }
        live.retain(|l| !l.reset.is_closed());
        let (reset, gone) = oneshot::channel();
        if m.len() >= HDR_V2 && m[0] == VIDEO_V2 {
            let stripe = m[10];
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
        let _ = open.send((m, gone));
    }
    opener.abort();
    Ok(())
}

/// Opens a stream for each video message in the order they were sent, so the viewer's
/// stream ids keep that order, and skips those reset while they waited for the viewer's
/// stream credit.
async fn open_in_order(
    conn: quinn::Connection,
    mut opening: mpsc::UnboundedReceiver<(Bytes, oneshot::Receiver<()>)>,
    done: Option<mpsc::UnboundedSender<u32>>,
) {
    while let Some((m, gone)) = opening.recv().await {
        let done = done
            .clone()
            .filter(|_| m.len() >= HDR_V2 && m[0] == VIDEO_V2)
            .map(|d| (d, u32::from_be_bytes([m[2], m[3], m[4], m[5]])));
        let mut gone = Some(gone);
        let s = tokio::select! {
            biased;
            _ = fired(&mut gone) => continue,
            s = conn.open_uni() => s,
        };
        let Ok(s) = s else {
            return;
        };
        tokio::spawn(send(s, m, gone, done));
    }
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

/// One message on its own stream, reset if `gone` fires before the viewer has it all.
async fn send(
    mut s: quinn::SendStream,
    m: Bytes,
    mut gone: Option<oneshot::Receiver<()>>,
    done: Option<(mpsc::UnboundedSender<u32>, u32)>,
) {
    let reset = fired(&mut gone);
    tokio::pin!(reset);
    let sent = tokio::select! {
        biased;
        _ = &mut reset => false,
        r = s.write_all(&m) => r.is_ok(),
    };
    if !sent || s.finish().is_err() {
        let _ = s.reset(VarInt::from_u32(0));
        return;
    }
    tokio::select! {
        biased;
        _ = &mut reset => {
            let _ = s.reset(VarInt::from_u32(0));
        }
        r = s.stopped() => {
            if let (Ok(None), Some((d, f))) = (r, done) {
                let _ = d.send(f);
            }
        }
    }
}

/// The audio stream: its marker, then each message as it comes.
fn audio_stream(conn: quinn::Connection) -> mpsc::UnboundedSender<Bytes> {
    let (tx, mut rx) = mpsc::unbounded_channel::<Bytes>();
    tokio::spawn(async move {
        let Ok(mut s) = conn.open_uni().await else {
            return;
        };
        let _ = s.set_priority(1);
        if s.write_all(&[AUDIO]).await.is_err() {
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

    /// Connects to `port` pinning `cert`, lets the server open up to `streams` streams at
    /// once, and sends `token`.
    pub async fn connect(
        port: u16,
        cert: &str,
        token: &[u8],
        streams: u32,
    ) -> io::Result<Receiver> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut tls = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(io::Error::other)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Pinned(cert.into(), provider)))
            .with_no_client_auth();
        tls.alpn_protocols = vec![ALPN.to_vec()];
        let crypto =
            quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(io::Error::other)?;
        let mut config = quinn::ClientConfig::new(Arc::new(crypto));
        let mut transport = quinn::TransportConfig::default();
        transport
            .max_concurrent_uni_streams(VarInt::from_u32(streams))
            .stream_receive_window(VarInt::from_u32(1 << 20));
        config.transport_config(Arc::new(transport));
        let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap())?;
        endpoint.set_default_client_config(config);
        let conn = endpoint
            .connect(SocketAddr::from(([127, 0, 0, 1], port)), "localhost")
            .map_err(io::Error::other)?
            .await
            .map_err(io::Error::other)?;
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
        assert!(r.conn.send_datagram(Bytes::from_static(b"x")).is_err());
        assert!(
            tokio::time::timeout(Duration::from_millis(500), r.conn.open_uni())
                .await
                .is_err(),
            "a second stream from the viewer"
        );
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
}
