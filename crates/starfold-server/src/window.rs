//! a bound on the send window of a media connection, for links whose queue it overflows.
//!
//! quinn's BBR takes no measure of a sender that needs less than the link carries, and widens its
//! window with every answer instead. a stream is such a sender, until a large picture overflows
//! the link's queue. the bound comes after such a loss, from what was on its way then, and opens
//! again with time.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quinn::congestion::{BbrConfig, Controller, ControllerFactory};
use quinn_proto::RttEstimator;

/// packets the bound leaves room for at least, and while it shows whose queue it is.
const LEAST: u64 = 4;
const FEW: u64 = 2;
/// how long a viewer may hold an answer back (max_ack_delay in RFC 9000).
const HELD: f64 = 0.025;
/// how long trips and what was sent count, and somebody else's queue.
const LASTS: Duration = Duration::from_secs(10);
/// how near the longest trip those over a full queue are, in parts of all that they vary by.
const NEAR: f64 = 0.2;
/// how much a loss says about the next one, how sure that has to be, and for how long it counts.
const WEIGHT: f64 = 0.25;
const SURE: f64 = 0.5;
const FORGET: Duration = Duration::from_secs(30);
/// the bound while it shows whose queue it is, and then, in parts of what the link held.
const LOOK: f64 = 0.5;
const KEEP: f64 = 0.9;
/// how long the window still shows the losses from before a bound.
const SETTLES: Duration = Duration::from_secs(1);
/// how long a bound stands, and how many seconds it then takes to double.
const STANDS: Duration = Duration::from_secs(2);
const DOUBLES: f64 = 2.0;
/// how much faster than at the loss things have to arrive for the link to have changed.
const FASTER: f64 = 1.5;
/// how many moments of sending are remembered, for `LASTS` at most: a packet that only answers the
/// viewer is never answered itself.
const MANY: usize = 2000;

/// the least or the most of something in the last one to two `time`s.
#[derive(Clone, Copy)]
struct Lately {
    now: f64,
    before: f64,
    turned: Instant,
}

impl Lately {
    fn new(x: f64, turned: Instant) -> Self {
        Lately {
            now: x,
            before: x,
            turned,
        }
    }

    fn add(&mut self, now: Instant, x: f64, time: Duration, pick: fn(f64, f64) -> f64) -> f64 {
        let age = now - self.turned;
        if age > 2 * time {
            *self = Lately::new(x, now);
        } else if age > time {
            (self.before, self.now, self.turned) = (self.now, x, self.turned + time);
        }
        self.now = pick(self.now, x);
        pick(self.now, self.before)
    }
}

/// the packets sent at `at`: what had come through by then, and the last trip of one of them.
#[derive(Clone, Copy)]
struct Sent {
    at: Instant,
    acked: u64,
    trip: Option<Trip>,
}

/// how long a packet took, and how much came through meanwhile: what the link and its queue held
/// in front of it.
#[derive(Clone, Copy)]
struct Trip {
    took: f64,
    held: f64,
}

impl Trip {
    fn pace(self) -> f64 {
        self.held / self.took
    }
}

/// an overflow: since when the bound holds, when the lost packet was sent, the last trip before
/// it, and whether it still has to show whose queue it was.
#[derive(Clone, Copy)]
struct Full {
    at: Instant,
    lost: Instant,
    trip: Trip,
    look: bool,
}

/// BBR with a bound: the narrower of the two windows holds.
pub struct Window {
    bbr: Box<dyn Controller>,
    bound: f64,
    mtu: u64,
    sent: VecDeque<Sent>,
    acked: u64,
    /// the shortest and the longest trip of the answers being read.
    trips: Option<(f64, f64)>,
    short: Lately,
    long: Lately,
    shortest: f64,
    longest: f64,
    /// how sure it is that losses come from a full queue, and when the last one did.
    sure: f64,
    lost_at: Instant,
    full: Option<Full>,
    /// when a queue turned out to be somebody else's.
    foreign: Option<Instant>,
    grown: Instant,
}

pub struct Windows;

impl ControllerFactory for Windows {
    fn build(self: Arc<Self>, now: Instant, mtu: u16) -> Box<dyn Controller> {
        let bbr = Arc::new(BbrConfig::default()).build(now, mtu);
        Box::new(Window::new(bbr, now, mtu))
    }
}

impl Window {
    fn new(bbr: Box<dyn Controller>, now: Instant, mtu: u16) -> Self {
        Window {
            bbr,
            bound: f64::INFINITY,
            mtu: mtu as u64,
            sent: VecDeque::new(),
            acked: 0,
            trips: None,
            short: Lately::new(f64::INFINITY, now),
            long: Lately::new(0.0, now),
            shortest: f64::INFINITY,
            longest: 0.0,
            sure: 0.0,
            lost_at: now,
            full: None,
            foreign: None,
            grown: now,
        }
    }

    fn bind(&mut self, bytes: f64, least: u64) {
        self.bound = bytes.max((least * self.mtu) as f64);
    }

    fn binds(&self) -> bool {
        self.window() < self.bbr.window()
    }

    /// the last known trip of what was sent up to `at`.
    fn trip_at(&self, at: Instant) -> Option<Trip> {
        let n = self.sent.partition_point(|s| s.at <= at);
        self.sent.iter().take(n).rev().find_map(|s| s.trip)
    }

    fn answered(&mut self, now: Instant, trip: f64, long: f64) {
        self.shortest = self.short.add(now, trip, LASTS, f64::min);
        self.longest = self.long.add(now, long, LASTS, f64::max);
        let sent = now - Duration::from_secs_f64(trip);
        self.open(now);
        let Some(full) = self.full else {
            return;
        };
        if full.look {
            if sent >= full.at {
                self.looked(now, trip, full);
            } else {
                self.look(full.at, full.lost);
            }
            return;
        }
        if self
            .trip_at(sent)
            .is_some_and(|t| t.pace() > FASTER * full.trip.pace())
        {
            self.bound *= 2.0;
        }
    }

    /// with time alone a bound gets wider, and a look that nothing answered ends.
    fn open(&mut self, now: Instant) {
        let Some(full) = self.full else {
            return;
        };
        let since = self.grown.max(full.at + STANDS);
        let open = now.saturating_duration_since(since).as_secs_f64();
        if full.look && open > 0.0 {
            (self.full, self.bound) = (None, f64::INFINITY);
        }
        self.bound *= (open / DOUBLES).exp2();
        self.grown = now;
    }

    /// less on its way from `at` on. what the link held shows better with every answer to what was
    /// sent before the lost packet.
    fn look(&mut self, at: Instant, lost: Instant) {
        let Some(trip) = self.trip_at(lost) else {
            return;
        };
        self.full = Some(Full {
            at,
            lost,
            trip,
            look: true,
        });
        self.bind(LOOK * trip.held, FEW);
    }

    /// the first answer to something sent with less on its way: a queue of ours got shorter by as
    /// much, one that somebody else fills did not. where ours is a small part, less cannot show.
    fn looked(&mut self, now: Instant, trip: f64, full: Full) {
        let part = (self.bound + self.mtu as f64) / full.trip.held;
        if part > KEEP || trip > (part * full.trip.took).max(self.shortest + HELD) {
            (self.full, self.foreign) = (None, Some(now));
            self.bound = f64::INFINITY;
            return;
        }
        self.full = Some(Full {
            at: now,
            look: false,
            ..full
        });
        self.grown = now;
        self.bind(KEEP * full.trip.held, LEAST);
    }

    /// a full queue loses packets only when trips are at their longest, a bad link at any time.
    fn lost(&mut self, now: Instant, sent: Instant, bytes: u64) {
        self.open(now);
        let old = |f: Full| f.look || sent < f.at + SETTLES;
        if bytes == 0 || self.full.is_some_and(old) {
            return;
        }
        let Some(trip) = self.trip_at(sent) else {
            return;
        };
        let near = NEAR * (self.longest - self.shortest);
        let top = trip.took > (self.shortest + HELD).max(self.longest - near);
        if now - self.lost_at > FORGET {
            self.sure = 0.0;
        }
        self.lost_at = now;
        self.sure += WEIGHT * (f64::from(top) - self.sure);
        let foreign = self.foreign.is_some_and(|t| now - t < LASTS);
        if !top || self.sure < SURE || foreign {
            return;
        }
        self.look(now, sent);
    }

    fn came(&mut self, now: Instant, sent: Instant, bytes: u64) {
        let trip = now.saturating_duration_since(sent).as_secs_f64();
        let (short, long) = self.trips.unwrap_or((trip, trip));
        self.trips = Some((short.min(trip), long.max(trip)));
        self.acked += bytes;
        let n = self.sent.partition_point(|s| s.at < sent);
        if let Some(s) = self.sent.get_mut(n).filter(|s| s.at == sent) {
            s.trip = Some(Trip {
                took: trip,
                held: (self.acked - s.acked) as f64,
            });
        }
    }
}

impl Controller for Window {
    fn on_sent(&mut self, now: Instant, bytes: u64, last: u64) {
        self.open(now);
        if self.sent.back().is_none_or(|s| s.at < now) {
            self.sent.push_back(Sent {
                at: now,
                acked: self.acked,
                trip: None,
            });
            let old = |s: &Sent| s.at + LASTS < now;
            while self.sent.len() > MANY || self.sent.front().is_some_and(old) {
                self.sent.pop_front();
            }
        }
        self.bbr.on_sent(now, bytes, last);
    }

    /// to BBR a stream held back only by the bound has nothing to send, as it would without one:
    /// it would take the bound's pace for the link's, and never unlearn it.
    fn on_ack(&mut self, now: Instant, sent: Instant, bytes: u64, idle: bool, rtt: &RttEstimator) {
        self.came(now, sent, bytes);
        let idle = idle || self.binds();
        self.bbr.on_ack(now, sent, bytes, idle, rtt);
    }

    fn on_end_acks(&mut self, now: Instant, in_flight: u64, idle: bool, largest: Option<u64>) {
        let idle = idle || self.binds();
        if let Some((short, long)) = self.trips.take() {
            self.answered(now, short, long);
        }
        self.bbr.on_end_acks(now, in_flight, idle, largest);
    }

    fn on_congestion_event(&mut self, now: Instant, sent: Instant, persistent: bool, lost: u64) {
        self.lost(now, sent, lost);
        self.bbr.on_congestion_event(now, sent, persistent, lost);
    }

    fn on_mtu_update(&mut self, mtu: u16) {
        self.mtu = mtu as u64;
        let look = self.full.is_some_and(|f| f.look);
        self.bind(self.bound, if look { FEW } else { LEAST });
        self.bbr.on_mtu_update(mtu);
    }

    fn window(&self) -> u64 {
        self.bbr.window().min(self.bound as u64)
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(Window {
            bbr: self.bbr.clone_box(),
            sent: self.sent.clone(),
            ..*self
        })
    }

    fn initial_window(&self) -> u64 {
        self.bbr.initial_window()
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests;
