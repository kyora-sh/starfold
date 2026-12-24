//! The UDP socket of the QUIC listener: quinn's own, but a refused batch is sent again. Several
//! packets for a viewer go to the system in one call, a batch, and the network device on their
//! way may refuse that: on Linux some without checksum offload do, tunnels for example. quinn
//! sends no more batches then, but drops the refused one, and its packets come late, once they
//! count as lost. Here they are sent at once, one by one.

use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, Runtime, UdpPoller};
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

/// `quinn::Endpoint::server` with such a socket.
pub fn server(config: quinn::ServerConfig, at: SocketAddr) -> io::Result<quinn::Endpoint> {
    quinn::Endpoint::new_with_abstract_socket(
        quinn::EndpointConfig::default(),
        Some(config),
        Arc::new(Socket(quinns(std::net::UdpSocket::bind(at)?)?)),
        Arc::new(quinn::TokioRuntime),
    )
}

fn quinns(s: std::net::UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
    quinn::TokioRuntime.wrap_udp_socket(s)
}

#[derive(Debug)]
struct Socket(Arc<dyn AsyncUdpSocket>);

impl AsyncUdpSocket for Socket {
    /// quinn's socket does not report a refused batch, but wants only single packets after it. So a
    /// batch that gets through when another was refused goes twice, which does no harm in QUIC.
    /// If the socket is full before all packets are out, the rest is lost, as all were before.
    fn try_send(&self, t: &Transmit) -> io::Result<()> {
        self.0.try_send(t)?;
        match t.segment_size {
            Some(size) if size < t.contents.len() && self.0.max_transmit_segments() == 1 => {
                let _ = t.contents.chunks(size).try_for_each(|contents| {
                    self.0.try_send(&Transmit {
                        contents,
                        segment_size: None,
                        ..*t
                    })
                });
            }
            _ => {}
        }
        Ok(())
    }

    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.0.clone().create_io_poller()
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        self.0.poll_recv(cx, bufs, meta)
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.0.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.0.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.0.may_fragment()
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use quinn::udp::EcnCodepoint;
    use std::net::IpAddr;
    use std::os::fd::AsRawFd;
    use std::sync::Mutex;
    use std::time::Duration;

    fn bind(ip: &str) -> std::net::UdpSocket {
        std::net::UdpSocket::bind(SocketAddr::new(ip.parse().unwrap(), 0)).unwrap()
    }

    fn ours(s: std::net::UdpSocket) -> Arc<dyn AsyncUdpSocket> {
        Arc::new(Socket(quinns(s).unwrap()))
    }

    /// A read as it arrives: bytes, packet size, ECN mark, from where and to which address.
    type Read = (usize, usize, Option<EcnCodepoint>, IpAddr, Option<IpAddr>);

    /// Sends 2500 bytes in packets of 1000 to `ip` and returns the reads they arrive in, once
    /// each: a batch stays one on loopback.
    async fn sent(
        from: &Arc<dyn AsyncUdpSocket>,
        src_ip: Option<IpAddr>,
        to: &Arc<dyn AsyncUdpSocket>,
        ip: IpAddr,
    ) -> Vec<Read> {
        let contents: Vec<u8> = (0..2500).map(|i| (i % 251) as u8).collect();
        let mut room = from.clone().create_io_poller();
        std::future::poll_fn(|cx| room.as_mut().poll_writable(cx))
            .await
            .unwrap();
        from.try_send(&Transmit {
            destination: SocketAddr::new(ip, to.local_addr().unwrap().port()),
            ecn: Some(EcnCodepoint::Ect0),
            contents: &contents,
            segment_size: Some(1000),
            src_ip,
        })
        .unwrap();
        let (mut got, mut reads) = (Vec::new(), Vec::new());
        loop {
            let all = got.len() >= contents.len();
            let wait = Duration::from_millis(if all { 50 } else { 5000 });
            let mut b = [0; 4096];
            let mut meta = [RecvMeta::default()];
            let read = std::future::poll_fn(|cx| {
                to.poll_recv(cx, &mut [IoSliceMut::new(&mut b)], &mut meta)
            });
            let n = match tokio::time::timeout(wait, read).await {
                Err(_) if all => break,
                n => n.expect("a packet is missing").unwrap(),
            };
            assert_eq!(n, 1);
            let m = &meta[0];
            got.extend_from_slice(&b[..m.len]);
            reads.push((m.len, m.stride, m.ecn, m.addr.ip(), m.dst_ip));
        }
        assert_eq!(got, contents);
        reads
    }

    /// Linux takes no batches from a socket that sends without checksums.
    #[tokio::test]
    async fn the_packets_of_a_refused_batch_go_out_at_once_one_by_one() {
        let s = bind("0.0.0.0");
        let on: libc::c_int = 1;
        let r = unsafe {
            libc::setsockopt(
                s.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_NO_CHECK,
                (&raw const on).cast(),
                size_of_val(&on) as libc::socklen_t,
            )
        };
        assert_eq!(r, 0, "{}", io::Error::last_os_error());
        let from = ours(s);
        let to = quinns(bind("127.0.0.1")).unwrap();
        assert!(from.max_transmit_segments() > 1);
        let src = "127.0.0.3".parse().unwrap();
        for what in ["the first batch", "a batch after it"] {
            let reads = sent(&from, Some(src), &to, "127.0.0.1".parse().unwrap()).await;
            let reads: Vec<_> = reads.iter().map(|r| (r.0, r.3)).collect();
            assert_eq!(reads, [(1000, src), (1000, src), (500, src)], "{what}");
            assert_eq!(from.max_transmit_segments(), 1);
        }
    }

    /// Refuses batches and has room for so many packets, which it keeps.
    #[derive(Debug)]
    struct Room(usize, Mutex<Vec<Vec<u8>>>);

    impl AsyncUdpSocket for Room {
        fn try_send(&self, t: &Transmit) -> io::Result<()> {
            let mut sent = self.1.lock().unwrap();
            if sent.len() == self.0 {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            if t.segment_size.is_none() {
                sent.push(t.contents.to_vec());
            }
            Ok(())
        }

        fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
            unimplemented!()
        }

        fn poll_recv(
            &self,
            _: &mut Context,
            _: &mut [IoSliceMut<'_>],
            _: &mut [RecvMeta],
        ) -> Poll<io::Result<usize>> {
            unimplemented!()
        }

        fn local_addr(&self) -> io::Result<SocketAddr> {
            unimplemented!()
        }
    }

    #[test]
    fn a_full_socket_makes_no_packet_go_twice() {
        let contents: Vec<u8> = (0..2500).map(|i| (i % 251) as u8).collect();
        for room in [0, 2, 9] {
            let to = Arc::new(Room(room, Mutex::default()));
            let r = Socket(to.clone()).try_send(&Transmit {
                destination: "127.0.0.1:9".parse().unwrap(),
                ecn: None,
                contents: &contents,
                segment_size: Some(1000),
                src_ip: None,
            });
            assert_eq!(r.is_err(), room == 0, "room for {room}");
            let sent = to.1.lock().unwrap();
            assert!(sent.iter().eq(contents.chunks(1000).take(room)), "{room}");
        }
    }

    #[tokio::test]
    async fn all_else_is_as_with_quinns_socket() {
        let v6 = crate::quic::receiver::has_v6();
        for (at, src, ip) in [
            ("0.0.0.0", Some("127.0.0.3"), "127.0.0.2"),
            ("::", None, "::ffff:127.0.0.2"),
            ("::1", None, "::1"),
        ] {
            if at != "0.0.0.0" && !v6 {
                continue;
            }
            let src = src.map(|s| s.parse().unwrap());
            let ip = ip.parse().unwrap();
            let theirs = [quinns(bind(at)).unwrap(), quinns(bind(at)).unwrap()];
            let ours = [ours(bind(at)), ours(bind(at))];
            let before = sent(&theirs[0], src, &theirs[1], ip).await;
            assert_eq!(sent(&ours[0], src, &ours[1], ip).await, before, "{at}");
            let (len, size, ecn, from, to) = before[0];
            assert_eq!((len, size), (2500, 1000), "{at}: one batch");
            assert_eq!(ecn, Some(EcnCodepoint::Ect0), "{at}");
            assert_eq!(src.unwrap_or(from), from, "{at}");
            assert!(to.is_some(), "{at}");
            for (o, t) in ours.iter().zip(&theirs) {
                assert_eq!(o.max_transmit_segments(), t.max_transmit_segments());
                assert_eq!(o.max_receive_segments(), t.max_receive_segments());
                assert_eq!(o.may_fragment(), t.may_fragment());
            }
        }
    }
}
