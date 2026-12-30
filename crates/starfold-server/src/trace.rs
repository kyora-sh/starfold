//! Bench-only tracing of flow control, off unless STARFOLD_BENCH_TRACE names a file: one
//! JSON line per event, with wall-clock times in milliseconds so a client on the same host
//! can be joined with it. bench/trace_table.py reads it.
//!
//! - `ack`: a frame retired from a viewer's queue, when it was sent and when it was
//!   retired, and whether its own ack retired it or a later one did.
//! - `ackmsg`, `kfmsg`: an ack or a keyframe request as it reached the server.
//! - `gate`: one spell of flow control holding frames back for a viewer: when it began,
//!   how long it lasted, why (`count` or `age`), the oldest unacknowledged frame when it
//!   began and the largest age seen during it.
//! - `ask`: a ping because the answer to the newest picture on a WebSocket is late.

use crate::hub::Client;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::sync::LazyLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static OUT: LazyLock<Option<Mutex<File>>> = LazyLock::new(|| {
    let path = std::env::var_os("STARFOLD_BENCH_TRACE")?;
    File::create(path).ok().map(Mutex::new)
});

struct Spell {
    since: Instant,
    from: f64,
    cause: &'static str,
    oldest: Option<u32>,
    max_age: u128,
    max_n: usize,
    refusals: u32,
}

static SPELLS: LazyLock<Mutex<HashMap<u64, Spell>>> = LazyLock::new(Default::default);

fn on() -> bool {
    OUT.is_some()
}

pub fn wall_ms() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

/// Writes the event `v` builds; `v` runs only when tracing is on.
pub fn emit(v: impl FnOnce() -> serde_json::Value) {
    if let Some(f) = &*OUT {
        let mut line = v().to_string();
        line.push('\n');
        let _ = f.lock().write_all(line.as_bytes());
    }
}

/// One flow-control decision for `c`: `refused` with `cause`, or let through.
pub fn gate(c: &Client, refused: bool, cause: &'static str, n: usize, age: u128) {
    if !on() {
        return;
    }
    let mut spells = SPELLS.lock();
    if refused {
        let s = spells.entry(c.id).or_insert_with(|| Spell {
            since: Instant::now(),
            from: wall_ms(),
            cause,
            oldest: c.inflight.lock().front().map(|f| f.id),
            max_age: 0,
            max_n: 0,
            refusals: 0,
        });
        s.max_age = s.max_age.max(age);
        s.max_n = s.max_n.max(n);
        s.refusals += 1;
    } else {
        end(&mut spells, c.id);
    }
}

/// Ends the spell of a viewer that left while flow control held frames back for it.
pub fn gone(id: u64) {
    if on() {
        end(&mut SPELLS.lock(), id);
    }
}

fn end(spells: &mut HashMap<u64, Spell>, id: u64) {
    if let Some(s) = spells.remove(&id) {
        emit(|| {
            serde_json::json!({
                "e": "gate", "c": id, "from": s.from, "ms": s.since.elapsed().as_secs_f64() * 1000.0,
                "cause": s.cause, "oldest": s.oldest, "maxAge": s.max_age as u64, "maxN": s.max_n,
                "refusals": s.refusals,
            })
        });
    }
}
