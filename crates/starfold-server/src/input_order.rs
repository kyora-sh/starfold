//! One order for a viewer's input that comes on two paths: all of it on the WebSocket, and
//! most of it also in QUIC datagrams (quic.rs), which overtake a WebSocket that waits for a
//! lost packet, and may be lost, doubled or reordered themselves.
//!
//! - `n,<number>,<message>`: a key, a button, a scroll step, the clipboard. Numbers count from
//!   1 on each WebSocket; each message is applied once, after all those before it. An empty
//!   message only keeps its place: a viewer sends one on the WebSocket alone after something
//!   without a number, and what it numbers later waits for that.
//! - `mv,<number>,<count>,<x>,<y>`: the pointer, once everything up to `number` is applied, and
//!   only if no position with this `count` or a later one was. Before anything with a number a
//!   viewer numbers the last position too, so a button or a scroll step lands there.

use std::collections::BTreeMap;

/// How far ahead of the last applied message a number may be, and the longest message that is
/// kept until its turn; what is refused comes on the WebSocket in its turn.
const WINDOW: u64 = 256;
const LONGEST: usize = 1200;

#[derive(Default)]
pub struct Inbox {
    /// The last number applied.
    applied: u64,
    held: BTreeMap<u64, String>,
    /// The count of the last position applied.
    count: u64,
    /// The newest position whose turn has not come: its number, count and place.
    ahead: Option<(u64, u64, String)>,
}

impl Inbox {
    /// Takes `line`, from the WebSocket (`ws`) or a datagram, and returns the messages whose
    /// turn it now is, in order, as a viewer without numbers would have sent them. None if
    /// `line` has no place in the order. The WebSocket brings everything in order: a number
    /// missing there never comes, and nothing waits for it.
    pub fn take(&mut self, line: &str, ws: bool) -> Option<Vec<String>> {
        let mut now = Vec::new();
        if let Some(rest) = line.strip_prefix("n,") {
            if let Some((Ok(n), m)) = rest.split_once(',').map(|(n, m)| (n.parse::<u32>(), m)) {
                self.numbered(n.into(), m, ws, &mut now);
            }
        } else {
            let mut it = line.strip_prefix("mv,")?.splitn(3, ',');
            let mut num = || it.next()?.parse::<u32>().ok().map(u64::from);
            if let (Some(after), Some(count)) = (num(), num()) {
                if ws {
                    self.pass(after, &mut now);
                }
                self.position(after, count, it.next().unwrap_or_default(), &mut now);
            }
        }
        Some(now)
    }

    fn numbered(&mut self, n: u64, m: &str, ws: bool, now: &mut Vec<String>) {
        if ws {
            self.pass(n.saturating_sub(1), now);
        }
        if n == self.applied + 1 {
            self.apply(m, now);
            self.pass(n, now);
        } else if n > self.applied && n <= self.applied + WINDOW && m.len() <= LONGEST {
            self.held.insert(n, m.into());
        }
    }

    /// Applies what is held up to number `to`, waiting for nothing else before it, and what
    /// follows without a gap.
    fn pass(&mut self, to: u64, now: &mut Vec<String>) {
        loop {
            let last = to.max(self.applied + 1);
            if let Some(e) = self.held.first_entry().filter(|e| *e.key() <= last) {
                self.applied = e.key() - 1;
                let m = e.remove();
                self.apply(&m, now);
            } else if self.applied < to {
                self.applied = to;
                self.release(now);
            } else {
                return;
            }
        }
    }

    fn apply(&mut self, m: &str, now: &mut Vec<String>) {
        self.applied += 1;
        if let Some(p) = m.strip_prefix("mv,") {
            let mut it = p.splitn(3, ',').skip(1);
            if let Some(Ok(count)) = it.next().map(str::parse::<u32>) {
                let at = it.next().unwrap_or_default();
                self.position(self.applied, count.into(), at, now);
            }
        } else if !m.is_empty() {
            now.push(m.into());
        }
        self.release(now);
    }

    fn release(&mut self, now: &mut Vec<String>) {
        if let Some((after, count, at)) = self.ahead.take() {
            self.position(after, count, &at, now);
        }
    }

    fn position(&mut self, after: u64, count: u64, at: &str, now: &mut Vec<String>) {
        if count <= self.count || at.len() > LONGEST {
            return;
        }
        if after <= self.applied {
            self.count = count;
            now.push(format!("m,{at}"));
        } else if self.ahead.as_ref().is_none_or(|a| a.1 < count) {
            self.ahead = Some((after, count, at.into()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(b: &mut Inbox, lines: &[&str]) -> Vec<String> {
        lines
            .iter()
            .flat_map(|l| b.take(l, false).unwrap())
            .collect()
    }

    #[test]
    fn each_message_is_applied_once_and_in_order_whatever_comes_first() {
        let mut b = Inbox::default();
        assert!(all(&mut b, &["n,3,k,97,0", "n,2,k,97,1", "n,3,k,97,0"]).is_empty());
        assert_eq!(all(&mut b, &["n,1,"]), ["k,97,1", "k,97,0"]);
        let late = ["n,1,", "n,2,k,97,1", "n,3,k,97,0"];
        assert!(all(&mut b, &late).is_empty(), "the WebSocket's copies");
        assert_eq!(all(&mut b, &["n,4,c,a,b\nc"]), ["c,a,b\nc"]);
    }

    #[test]
    fn a_button_lands_on_the_last_position_before_it_and_a_drag_starts_after_it() {
        let mut b = Inbox::default();
        assert_eq!(all(&mut b, &["n,1,", "mv,1,1,10,10"]), ["m,10,10"]);
        // the drag's first move and the button overtake the position the button was pressed at
        assert!(all(&mut b, &["mv,3,3,30,30", "n,3,b,1,1"]).is_empty());
        assert_eq!(
            all(&mut b, &["n,2,mv,1,2,20,20"]),
            ["m,20,20", "b,1,1", "m,30,30"]
        );
        assert!(all(&mut b, &["mv,1,2,20,20", "mv,3,3,30,30"]).is_empty());
    }

    #[test]
    fn a_position_that_waited_counts_after_a_key_too_and_only_the_newest_does() {
        let mut b = Inbox::default();
        assert!(all(&mut b, &["mv,1,2,20,20", "mv,1,1,10,10", "n,2,k,97,1"]).is_empty());
        assert_eq!(all(&mut b, &["n,1,"]), ["m,20,20", "k,97,1"]);
        assert_eq!(all(&mut b, &["mv,1,3,30,30"]), ["m,30,30"]);
    }

    #[test]
    fn what_is_too_far_ahead_or_too_long_is_not_kept_and_what_is_no_number_ignored() {
        let mut b = Inbox::default();
        let long = format!("n,2,c,{}", "x".repeat(LONGEST));
        let far = format!("n,{},r", WINDOW + 1);
        let odd = [&long, &far, "n,", "n,x,r", "n,-1,r", "mv,1", "mv,,,"];
        assert!(all(&mut b, &odd).is_empty());
        assert!(b.held.is_empty() && b.ahead.is_none());
        for l in ["k,97,1", "", "n", "{\"t\":\"ack\"}"] {
            assert!(b.take(l, true).is_none(), "{l}");
        }
    }

    #[test]
    fn a_number_the_websocket_left_out_holds_nothing_back() {
        let mut b = Inbox::default();
        assert!(all(&mut b, &["n,3,k,97,1", "mv,4,1,10,10", "n,6,k,98,1"]).is_empty());
        let ws = |b: &mut Inbox, l: &str| b.take(l, true).unwrap();
        assert_eq!(
            ws(&mut b, "n,5,k,97,0"),
            ["k,97,1", "m,10,10", "k,97,0", "k,98,1"]
        );
        assert_eq!(ws(&mut b, "mv,8,2,20,20"), ["m,20,20"]);
        assert_eq!(ws(&mut b, "n,9,r"), ["r"]);
        assert!(ws(&mut b, "n,7,k,99,1").is_empty());
    }
}
