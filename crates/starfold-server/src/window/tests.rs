//! real connections over a modelled link, on a clock of their own.

use super::*;
use bytes::BytesMut;
use parking_lot::Mutex;
use quinn_proto::{
    Connection, ConnectionHandle, DatagramEvent, Dir, Endpoint, EndpointConfig, Event, StreamEvent,
    StreamId, TransportConfig,
};
use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// what a controller was told and what window it had then.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Call {
    what: &'static str,
    now: Instant,
    bytes: u64,
    idle: bool,
    sent: Option<Instant>,
    packet: Option<u64>,
    rtt: Option<[Duration; 2]>,
    window: u64,
}

type Log = Arc<Mutex<Vec<Call>>>;

/// notes every call before it passes it on.
struct Spy(Box<dyn Controller>, Log);

impl Spy {
    fn note(&self, what: &'static str, now: Instant, bytes: u64, idle: bool) {
        let window = self.0.window();
        self.1.lock().push(Call {
            what,
            now,
            bytes,
            idle,
            sent: None,
            packet: None,
            rtt: None,
            window,
        });
    }

    fn add(&self, add: impl Fn(&mut Call)) {
        self.1.lock().last_mut().into_iter().for_each(add);
    }
}

impl Controller for Spy {
    fn on_sent(&mut self, now: Instant, bytes: u64, last: u64) {
        self.note("sent", now, bytes, false);
        self.add(|c| c.packet = Some(last));
        self.0.on_sent(now, bytes, last);
    }
    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, idle: bool, rtt: &RttEstimator) {
        self.note("ack", now, bytes, idle);
        self.add(|c| (c.sent, c.rtt) = (Some(sent), Some([rtt.get(), rtt.min()])));
        self.0.on_ack(now, sent, bytes, idle, rtt);
    }
    fn on_end_acks(&mut self, now: Instant, in_flight: u64, idle: bool, largest: Option<u64>) {
        self.note("end", now, in_flight, idle);
        self.add(|c| c.packet = largest);
        self.0.on_end_acks(now, in_flight, idle, largest);
    }
    fn on_congestion_event(&mut self, now: Instant, sent: Instant, persistent: bool, lost: u64) {
        self.note("lost", now, lost, persistent);
        self.add(|c| c.sent = Some(sent));
        self.0.on_congestion_event(now, sent, persistent, lost);
    }
    fn on_mtu_update(&mut self, mtu: u16) {
        let last = self.1.lock().last().map(|c| c.now);
        if let Some(now) = last {
            self.note("mtu", now, mtu as u64, false);
        }
        self.0.on_mtu_update(mtu);
    }
    fn window(&self) -> u64 {
        self.0.window()
    }
    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Spy(self.0.clone_box(), self.1.clone()))
    }
    fn initial_window(&self) -> u64 {
        self.0.initial_window()
    }
    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

/// BBR alone or with a bound, with what each of them was told.
struct Rule {
    bound: bool,
    outer: Log,
    inner: Log,
}

impl ControllerFactory for Rule {
    fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
        let bbr = Arc::new(BbrConfig::default()).build(now, mtu);
        let bbr = Box::new(Spy(bbr, self.inner.clone()));
        match self.bound {
            true => Box::new(Spy(
                Box::new(Window::new(bbr, now, mtu)),
                self.outer.clone(),
            )),
            false => bbr,
        }
    }
}

struct End {
    ep: Endpoint,
    conn: Option<(ConnectionHandle, Connection)>,
}

struct Picture {
    at: Duration,
    left: usize,
    done: Option<Duration>,
}

/// a packet on the wire: when it arrives, a number to keep the order, at which end, and its bytes.
type Packet = Reverse<(Duration, u64, usize, Vec<u8>)>;

struct Link {
    base: Instant,
    now: Duration,
    /// the server and the viewer.
    ends: [End; 2],
    wire: BinaryHeap<Packet>,
    packets: u64,
    mbit: f64,
    way: Duration,
    /// how long the queue is when it is full, and how much of that somebody else's packets take.
    room: Duration,
    other: Duration,
    /// one packet in so many gets lost, and answers come up to so much later, in lots.
    loses: u64,
    swings: Duration,
    lots: Duration,
    free: Duration,
    back: Duration,
    dice: u64,
    dropped: Vec<Duration>,
    pictures: Vec<Picture>,
    outer: Log,
    inner: Log,
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

impl Link {
    fn new(bound: bool, mbit: f64, trip: u64, room: u64) -> Self {
        let base = Instant::now();
        let (outer, inner) = (Log::default(), Log::default());
        let (mut server, cert) = crate::quic::make(std::time::SystemTime::now()).unwrap();
        let mut transport = TransportConfig::default();
        transport
            .initial_rtt(ms(100))
            .max_idle_timeout(None)
            .congestion_controller_factory(Arc::new(Rule {
                bound,
                outer: outer.clone(),
                inner: inner.clone(),
            }));
        server.transport_config(Arc::new(transport));
        let mut viewer = crate::quic::receiver::config(&cert.sha256, crate::quic::ALPN, 0).unwrap();
        let mut transport = TransportConfig::default();
        transport
            .max_idle_timeout(None)
            .max_concurrent_uni_streams(1000u32.into())
            .stream_receive_window((1u32 << 20).into());
        viewer.transport_config(Arc::new(transport));
        let config = Arc::new(EndpointConfig::default());
        let mut ep = Endpoint::new(config.clone(), None, true, None);
        let at = "127.0.0.1:4433".parse().unwrap();
        let conn = Some(ep.connect(base, viewer, at, "localhost").unwrap());
        let viewer = End { ep, conn };
        let server = End {
            ep: Endpoint::new(config, Some(Arc::new(server)), true, None),
            conn: None,
        };
        let mut l = Link {
            base,
            now: Duration::ZERO,
            ends: [server, viewer],
            wire: BinaryHeap::new(),
            packets: 0,
            mbit,
            way: ms(trip) / 2,
            room: ms(room),
            other: Duration::ZERO,
            loses: 0,
            swings: Duration::ZERO,
            lots: Duration::ZERO,
            free: Duration::ZERO,
            back: Duration::ZERO,
            dice: 7,
            dropped: Vec::new(),
            pictures: Vec::new(),
            outer,
            inner,
        };
        l.drive(1);
        l.until(ms(1000));
        l
    }

    fn roll(&mut self, n: u64) -> u64 {
        self.dice = self
            .dice
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.dice >> 33) % n
    }

    /// a packet from an end: when it arrives at the other, unless it gets lost.
    fn goes(&mut self, from: usize, bytes: usize) -> Option<Duration> {
        if from == 1 {
            let swing = self.swings * (self.now.as_millis() / 40 * 7 % 11) as u32 / 10;
            let lots = self.lots.max(Duration::from_nanos(1)).as_nanos();
            let at = (self.now + self.way + swing).as_nanos().div_ceil(lots) * lots;
            self.back = self.back.max(Duration::from_nanos(at as u64));
            return Some(self.back);
        }
        let takes = Duration::from_secs_f64((bytes + 28) as f64 * 8e-6 / self.mbit);
        let start = self.free.max(self.now);
        if start + takes - self.now + self.other > self.room {
            self.dropped.push(self.now);
            return None;
        }
        self.free = start + takes;
        if self.loses > 0 && self.roll(self.loses) == 0 {
            return None;
        }
        Some(self.free + self.other + self.way)
    }

    /// sends and reads all that an end has.
    fn drive(&mut self, end: usize) {
        let now = self.base + self.now;
        loop {
            let e = &mut self.ends[end];
            let Some((handle, conn)) = e.conn.as_mut() else {
                return;
            };
            let mut more = false;
            while let Some(event) = conn.poll_endpoint_events() {
                if let Some(event) = e.ep.handle_event(*handle, event) {
                    conn.handle_event(event);
                }
                more = true;
            }
            let (mut out, mut buf) = (Vec::new(), Vec::new());
            while let Some(t) = conn.poll_transmit(now, 10, &mut buf) {
                let size = t.segment_size.unwrap_or(t.size);
                out.extend(buf[..t.size].chunks(size).map(<[u8]>::to_vec));
                buf.clear();
            }
            while let Some(event) = conn.poll() {
                more = true;
                match event {
                    Event::Stream(StreamEvent::Opened { .. }) if end == 1 => {
                        while let Some(id) = conn.streams().accept(Dir::Uni) {
                            read(conn, id, &mut self.pictures, self.now);
                        }
                    }
                    Event::Stream(StreamEvent::Readable { id }) if end == 1 => {
                        read(conn, id, &mut self.pictures, self.now);
                    }
                    Event::ConnectionLost { reason } => panic!("{reason}"),
                    _ => {}
                }
            }
            for packet in out {
                if let Some(at) = self.goes(end, packet.len()) {
                    self.packets += 1;
                    let packet = (at, self.packets, 1 - end, packet);
                    self.wire.push(Reverse(packet));
                }
            }
            if !more {
                return;
            }
        }
    }

    fn arrives(&mut self, end: usize, packet: Vec<u8>) {
        let (now, from) = (self.base + self.now, "127.0.0.1:4433".parse().unwrap());
        let e = &mut self.ends[end];
        let (data, mut buf) = (BytesMut::from(&packet[..]), Vec::new());
        match e.ep.handle(now, from, None, None, data, &mut buf) {
            Some(DatagramEvent::ConnectionEvent(_, event)) => {
                e.conn.as_mut().unwrap().1.handle_event(event);
            }
            Some(DatagramEvent::NewConnection(new)) => {
                e.conn = e.ep.accept(new, now, &mut buf, None).ok();
            }
            _ => {}
        }
    }

    fn until(&mut self, end: Duration) {
        loop {
            let due = |e: &mut End| e.conn.as_mut().and_then(|c| c.1.poll_timeout());
            let due = self.ends.each_mut().map(due);
            let due = due.map(|t| t.map_or(Duration::MAX, |t| t - self.base));
            let wire = self.wire.peek().map_or(Duration::MAX, |p| p.0 .0);
            let next = wire.min(due[0]).min(due[1]);
            if next > end {
                self.now = end;
                return;
            }
            self.now = self.now.max(next);
            let mut got = [due[0] <= self.now, due[1] <= self.now];
            for i in 0..2 {
                if got[i] {
                    let now = self.base + self.now;
                    self.ends[i].conn.as_mut().unwrap().1.handle_timeout(now);
                }
            }
            while self.wire.peek().is_some_and(|p| p.0 .0 <= self.now) {
                let Reverse((_, _, end, packet)) = self.wire.pop().unwrap();
                self.arrives(end, packet);
                got[end] = true;
            }
            (0..2).filter(|i| got[*i]).for_each(|i| self.drive(i));
        }
    }

    /// a picture of about `bytes` every `every` for `secs`, each left out while an older one is late.
    fn plays(&mut self, secs: u64, bytes: usize, every: f64) {
        let start = self.now;
        for n in 0.. {
            let at = start + Duration::from_secs_f64(n as f64 * every / 1e3);
            if at >= start + Duration::from_secs(secs) {
                break;
            }
            self.until(at);
            let bytes = bytes / 2 + self.roll(bytes as u64) as usize;
            let trip = 2 * self.way + self.swings;
            let old = self.pictures.iter().rev().take(30);
            let late = |p: &Picture| p.done.is_none() && self.now - p.at > trip + ms(120);
            if old.into_iter().any(late) {
                continue;
            }
            let conn = &mut self.ends[0].conn.as_mut().unwrap().1;
            let id = conn.streams().open(Dir::Uni).unwrap();
            let mut s = conn.send_stream(id);
            s.set_priority(-(id.index() as i32)).unwrap();
            assert_eq!(s.write(&vec![7; bytes]).unwrap(), bytes);
            s.finish().unwrap();
            self.pictures.push(Picture {
                at: self.now,
                left: bytes,
                done: None,
            });
            self.drive(0);
        }
        self.until(start + Duration::from_secs(secs));
    }

    /// the viewer sends a little every `every` ms for `secs`, and the server only answers that.
    fn hears(&mut self, secs: u64, every: u64) {
        for _ in 0..secs * 1000 / every {
            let conn = &mut self.ends[1].conn.as_mut().unwrap().1;
            conn.datagrams().send("input".into(), true).unwrap();
            self.drive(1);
            self.until(self.now + ms(every));
        }
    }

    /// what the pictures of the last `secs` waited, in ms, the shortest wait first.
    fn waits(&self, secs: u64) -> Vec<f64> {
        let from = self.now - Duration::from_secs(secs);
        let of = |p: &Picture| (p.done.unwrap_or(self.now) - p.at).as_secs_f64() * 1e3;
        let new = self.pictures.iter().filter(|p| p.at >= from);
        let mut w: Vec<f64> = new.map(of).collect();
        w.sort_by(f64::total_cmp);
        w
    }

    fn mean(&self, secs: u64) -> f64 {
        let w = self.waits(secs);
        w.iter().sum::<f64>() / w.len() as f64
    }

    fn most(&self, secs: u64) -> f64 {
        let w = self.waits(secs);
        w[w.len() * 95 / 100]
    }

    /// how many pictures of the last `secs` are there.
    fn seen(&self, secs: u64) -> usize {
        let from = self.now - Duration::from_secs(secs);
        let new = self.pictures.iter().filter(|p| p.at >= from);
        new.filter(|p| p.done.is_some()).count()
    }

    /// packets that the full queue dropped in the last `secs`.
    fn drops(&self, secs: u64) -> usize {
        let from = self.now - Duration::from_secs(secs);
        self.dropped.iter().filter(|t| **t >= from).count()
    }

    /// in how large a part of the calls since `from` the bound was the narrower window.
    fn bound(&self, from: Duration) -> f64 {
        let (outer, inner) = (self.outer.lock(), self.inner.lock());
        let calls = outer.iter().zip(inner.iter());
        let calls = calls.filter(|c| c.0.now >= self.base + from);
        let narrow = calls.clone().filter(|c| c.0.window < c.1.window);
        narrow.count() as f64 / calls.count() as f64
    }
}

fn read(conn: &mut Connection, id: StreamId, pictures: &mut [Picture], now: Duration) {
    let p = &mut pictures[id.index() as usize];
    let mut stream = conn.recv_stream(id);
    let Ok(mut chunks) = stream.read(false) else {
        return;
    };
    while let Ok(Some(c)) = chunks.next(usize::MAX) {
        p.left -= c.bytes.len();
    }
    if p.left == 0 && p.done.is_none() {
        p.done = Some(now);
    }
    let _ = chunks.finalize();
}

/// the same visit with BBR alone and with the bound.
fn both(link: (f64, u64, u64), visit: impl Fn(&mut Link)) -> [Link; 2] {
    [false, true].map(|bound| {
        let mut l = Link::new(bound, link.0, link.1, link.2);
        visit(&mut l);
        l
    })
}

/// the packets dropped, the longer waits and the pictures seen of the last `secs` with BBR alone
/// and with the bound, each the sum of five visits.
fn five(link: (f64, u64, u64), secs: u64, visit: impl Fn(&mut Link)) -> [(usize, f64, usize); 2] {
    let mut sums = [(0, 0.0, 0); 2];
    for dice in 1..=5 {
        let ends = both(link, |l| {
            l.dice = dice;
            visit(l);
        });
        for (sum, l) in sums.iter_mut().zip(&ends) {
            let (drops, most, seen) = (l.drops(secs), l.most(secs), l.seen(secs));
            *sum = (sum.0 + drops, sum.1 + most, sum.2 + seen);
        }
    }
    sums
}

#[test]
fn a_moving_picture_on_a_slow_link_loses_far_less() {
    for (mbit, bytes) in [(2.0, 5000), (1.0, 3100), (0.5, 3100)] {
        let [was, is] = five((mbit, 40, 100), 15, |l| l.plays(20, bytes, 16.7));
        assert!(
            was.0 > 250 && is.0 * 3 < was.0 * 2,
            "{mbit}: {was:?} {is:?}"
        );
        assert!(is.1 < 1.05 * was.1, "{mbit}: {was:?} {is:?}");
        assert!(is.2 * 20 > was.2 * 19, "{mbit}: {was:?} {is:?}");
    }
}

#[test]
fn a_link_that_got_faster_is_as_fast_as_without_a_bound() {
    for (mbit, trip, bytes) in [
        (100.0, 20, 24_000),
        (30.0, 20, 24_000),
        (100.0, 100, 24_000),
    ] {
        let [bbr, w] = both((1.0, 20, 100), |l| {
            l.plays(8, 24_000, 250.0);
            (l.mbit, l.way) = (mbit, ms(trip) / 2);
            l.plays(20, bytes, 250.0);
        });
        assert!(w.bound(ms(0)) > 0.0, "{mbit}");
        let (was, is) = (bbr.mean(10), w.mean(10));
        assert!(is < 1.05 * was + 1.0, "{mbit} {trip}: {was} {is}");
    }
}

#[test]
fn a_link_that_got_faster_carries_as_much_when_its_answers_come_in_lots() {
    let [bbr, w] = both((1.0, 40, 100), |l| {
        l.plays(8, 24_000, 250.0);
        (l.mbit, l.way, l.lots) = (100.0, ms(50), ms(50));
        l.plays(20, 80_000, 33.0);
    });
    let (was, is) = (bbr.waits(10).len(), w.waits(10).len());
    assert!(is * 100 >= was * 97, "{was} {is}");
    let (was, is) = (bbr.mean(10), w.mean(10));
    assert!(is < 1.05 * was + 1.0, "{was} {is}");
}

#[test]
fn a_link_that_got_slower_loses_far_less_after_a_moment() {
    let [was, is] = five((10.0, 40, 100), 12, |l| {
        l.plays(6, 48_000, 33.0);
        l.plays(3, 24_000, 250.0);
        l.mbit = 1.0;
        l.plays(20, 24_000, 250.0);
    });
    assert!(was.0 > 500 && is.0 * 2 < was.0, "{was:?} {is:?}");
    assert!(is.2 * 20 > was.2 * 19, "{was:?} {is:?}");
}

#[test]
fn losses_without_a_queue_bring_no_bound_on_a_steady_way() {
    for (loses, bytes, every) in [(33, 60_000, 250.0), (20, 8000, 16.7), (100, 25_000, 33.0)] {
        let mut l = Link::new(true, 30.0, 40, 300);
        l.loses = loses;
        l.plays(30, bytes, every);
        assert_eq!((l.drops(30), l.bound(ms(0))), (0, 0.0), "{loses}");
    }
}

#[test]
fn losses_without_a_queue_bring_hardly_a_bound_where_the_way_varies() {
    for (loses, swings, bytes, every) in [
        (100, 60, 60_000, 250.0),
        (33, 60, 25_000, 33.0),
        (0, 100, 24_000, 250.0),
    ] {
        let (mut waits, mut narrow) = ([0.0; 2], 0.0);
        for dice in 1..=5 {
            let ends = both((30.0, 40, 300), |l| {
                (l.dice, l.loses, l.swings) = (dice, loses, ms(swings));
                l.plays(30, bytes, every);
            });
            for (sum, l) in waits.iter_mut().zip(&ends) {
                *sum += l.mean(30) / 5.0;
            }
            narrow += ends[1].bound(ms(0)) / 5.0;
        }
        let [was, is] = waits;
        assert!(narrow < 0.03, "{loses} {swings}: {narrow}");
        assert!(is < 1.2 * was, "{loses} {swings}: {was} {is}");
    }
}

#[test]
fn a_queue_of_somebody_else_brings_hardly_a_bound() {
    let mut l = Link::new(true, 8.0, 40, 200);
    l.other = ms(170);
    l.plays(20, 40_000, 50.0);
    assert!(l.drops(20) > 100);
    let narrow = l.bound(ms(3000));
    let (outer, inner) = (l.outer.lock(), l.inner.lock());
    let calls = outer.iter().zip(inner.iter());
    let narrower: Vec<_> = calls.map(|(o, i)| o.window < i.window).collect();
    let looks = narrower.windows(2).filter(|w| !w[0] && w[1]).count();
    assert!(narrow < 0.05 && looks <= 3, "{narrow} {looks}");
}

#[test]
fn bbr_hears_all_and_that_we_are_idle_only_while_the_bound_is_narrower() {
    let mut slow = Link::new(true, 2.0, 40, 100);
    slow.plays(10, 5000, 16.7);
    slow.mbit = 30.0;
    slow.plays(20, 24_000, 250.0);
    let mut busy = Link::new(true, 30.0, 40, 1000);
    busy.plays(3, 400_000, 100.0);
    let mut told = [0; 2];
    for l in [slow, busy] {
        let (outer, inner) = (l.outer.lock(), l.inner.lock());
        assert_eq!(outer.len(), inner.len());
        for (o, i) in outer.iter().zip(inner.iter()) {
            assert_eq!((o.what, o.now, o.bytes), (i.what, i.now, i.bytes));
            assert_eq!((o.sent, o.packet, o.rtt), (i.sent, i.packet, i.rtt));
            let narrower = o.window < i.window;
            assert!(o.window <= i.window);
            let acks = matches!(o.what, "ack" | "end");
            assert_eq!(i.idle, o.idle || narrower && acks, "{o:?} {i:?}");
            told[usize::from(narrower)] += usize::from(acks && !o.idle);
        }
    }
    assert!(told[0] > 100 && told[1] > 100, "{told:?}");
}

#[test]
fn a_bound_is_gone_some_time_after_the_last_overflow() {
    let mut l = Link::new(true, 1.0, 20, 100);
    l.plays(8, 24_000, 250.0);
    l.mbit = 100.0;
    l.plays(60, 2000, 250.0);
    let (outer, inner) = (l.outer.lock(), l.inner.lock());
    let narrow = |c: &(&Call, &Call)| c.0.window < c.1.window;
    let last = outer.iter().zip(inner.iter()).rfind(narrow);
    let after = last.unwrap().0.now - l.base;
    assert!(after < ms(40_000), "{after:?}");
}

#[test]
fn a_bound_does_not_outlast_a_pause() {
    for busy in 3000..3010 {
        let [bbr, w] = both((1.0, 40, 100), |l| {
            l.plays(3, 24_000, 100.0);
            l.until(ms(busy + 60_000));
            l.mbit = 30.0;
            l.plays(1, 150_000, 1000.0);
        });
        let (was, is) = (bbr.mean(1), w.mean(1));
        assert!(is < 1.05 * was + 1.0, "{was} {is}");
    }
}

fn window(start: Instant) -> Window {
    Window::new(
        Arc::new(BbrConfig::default()).build(start, 1200),
        start,
        1200,
    )
}

/// one acknowledgement at `now` of so many of the packets sent at `sent`.
fn answer(w: &mut Window, now: Instant, sent: Instant, packets: u64) {
    for _ in 0..packets {
        w.came(now, sent, 1200);
    }
    let (short, long) = w.trips.take().unwrap();
    w.answered(now, short, long);
}

fn full(at: Instant, look: bool) -> Full {
    let trip = Trip {
        took: 0.1,
        held: 10_000.0,
    };
    Full {
        at,
        lost: at,
        trip,
        look,
    }
}

#[test]
fn a_bound_opens_as_much_in_one_step_as_in_many() {
    let start = Instant::now();
    for steps in [1, 64] {
        let mut w = window(start);
        w.full = Some(full(start, false));
        w.bind(5000.0, LEAST);
        for step in 1..=steps {
            w.open(start + STANDS + ms(16_000 * step / steps));
        }
        assert!((w.bound / 5000.0 - 256.0).abs() < 0.1, "{}", w.bound);
    }
}

#[test]
fn what_is_answered_at_one_moment_counts_together() {
    let start = Instant::now();
    for frames in [&[9][..], &[3, 6], &[3, 1, 1, 1, 1, 1, 1]] {
        let mut w = window(start);
        w.on_sent(start, 1200, 0);
        answer(&mut w, start + ms(40), start, 1);
        let (sent, now) = (start + ms(50), start + ms(150));
        w.on_sent(sent, 12_000, 10);
        w.sure = 0.45;
        for (i, packets) in frames.iter().enumerate() {
            answer(&mut w, now, sent, *packets);
            if i == 0 {
                w.lost(now, sent, 1200);
            }
        }
        assert_eq!(w.bound, LOOK * 9.0 * 1200.0, "{frames:?}");
        w.on_sent(now + ms(1), 1200, 11);
        answer(&mut w, now + ms(46), now + ms(1), 1);
        assert_eq!(w.bound, KEEP * 9.0 * 1200.0, "{frames:?}");
    }
}

#[test]
fn a_loss_found_late_still_has_its_trip() {
    let start = Instant::now();
    let mut w = window(start);
    w.on_sent(start, 12_000, 9);
    answer(&mut w, start + ms(145), start, 6);
    w.on_sent(start + ms(150), 40, 10);
    w.on_sent(start + ms(250), 1200, 11);
    answer(&mut w, start + ms(310), start + ms(250), 1);
    w.sure = 1.0;
    w.lost(start + ms(310), start, 4800);
    assert_eq!(w.bound, LOOK * 6.0 * 1200.0);
}

#[test]
fn what_nothing_answers_is_forgotten() {
    let start = Instant::now();
    let mut w = window(start);
    for n in 0..5000 {
        w.on_sent(start + ms(n), 40, n);
    }
    assert_eq!(w.sent.len(), MANY);
    w.on_sent(start + ms(20_000), 40, 5000);
    assert_eq!(w.sent.len(), 1);
}

#[test]
fn an_hour_of_input_leaves_no_more_behind_than_ten_seconds() {
    let mut l = Link::new(true, 10.0, 40, 100);
    l.hears(3600, 50);
    assert!(l.outer.lock().len() > 30_000);
    let conn = &l.ends[0].conn.as_ref().unwrap().1;
    let spy = conn.congestion_state().clone_box().into_any();
    let w = spy.downcast::<Spy>().unwrap().0.into_any();
    let sent = w.downcast::<Window>().unwrap().sent.len();
    assert!(sent <= 201, "{sent}");
}

#[test]
fn a_look_ends_by_time_alone() {
    let start = Instant::now();
    let (sent, late) = (start + ms(1900), start + ms(2100));
    let ends: [fn(&mut Window, Instant, Instant); 3] = [
        |w, _, late| w.on_sent(late, 1200, 2),
        |w, sent, late| answer(w, late, sent, 1),
        |w, sent, late| w.lost(late, sent, 1200),
    ];
    for end in ends {
        let mut w = window(start);
        w.full = Some(full(start, true));
        w.bind(5000.0, FEW);
        w.on_sent(sent, 1200, 1);
        assert_eq!(w.window(), 5000);
        end(&mut w, sent, late);
        assert_eq!(w.window(), w.bbr.window());
        assert!(w.full.is_none() && w.foreign.is_none());
    }
}

#[test]
fn what_losses_were_like_is_forgotten_with_time_alone() {
    let start = Instant::now();
    for (after, sure) in [(29, 0.75), (31, 0.0)] {
        let mut w = window(start);
        (w.sure, w.shortest, w.longest) = (1.0, 0.04, 0.2);
        let trip = Some(Trip {
            took: 0.04,
            held: 10_000.0,
        });
        let at = start + Duration::from_secs(after);
        w.sent.push_back(Sent { at, acked: 0, trip });
        w.lost(at, at, 1200);
        assert_eq!(w.sure, sure);
    }
}

#[test]
fn a_larger_packet_size_raises_the_least_bound_but_not_a_look() {
    let start = Instant::now();
    for (look, bytes, then) in [(false, 0.0, 5808), (true, 3600.0, 3600)] {
        let mut w = window(start);
        w.full = Some(full(start, look));
        w.bind(bytes, if look { FEW } else { LEAST });
        w.on_mtu_update(1452);
        assert_eq!(w.window(), then);
    }
}

#[test]
fn the_least_of_something_is_forgotten_with_time_alone() {
    let start = Instant::now();
    for seen in [
        &[
            (1, 5.0, 5.0),
            (11, 9.0, 5.0),
            (22, 9.0, 9.0),
            (23, 5.0, 5.0),
            (50, 9.0, 9.0),
        ][..],
        &[(1, 5.0, 5.0), (19, 9.0, 5.0), (29, 9.0, 9.0)],
        &[(1, 9.0, 9.0), (19, 5.0, 5.0), (21, 9.0, 5.0)],
    ] {
        let mut l = Lately::new(f64::INFINITY, start);
        for &(s, x, least) in seen {
            let at = start + Duration::from_secs(s);
            assert_eq!(l.add(at, x, LASTS, f64::min), least, "{s}");
        }
    }
}
