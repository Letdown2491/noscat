//! Files give way to a screen session. A file sent at full speed fills the
//! link's queue, and everything behind it waits there: video falls a second
//! behind and input with it. While this device is in a session, the files it
//! sends share one pace, which grows while the session's round trip stays
//! low and drops when it rises: a queue is building.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// Bits a second: where a session starts, the least a file gets, how fast
/// the pace grows each second.
const START: f64 = 4e6;
const LEAST: f64 = 1e6;
const GROWTH: f64 = 8e6;
/// A round trip this much above the lowest means a queue.
const QUEUED: Duration = Duration::from_millis(15);
/// The lowest round trip is that of the last one to two of these: a session
/// may move to a longer path.
const MEMORY: Duration = Duration::from_secs(15);
/// The most written at once while giving way.
const PIECE: u16 = 16 * 1024;

/// The lowest round trip lately.
struct Floor {
    since: Instant,
    now: Duration,
    before: Duration,
}

impl Floor {
    fn new(now: Instant) -> Self {
        Self {
            since: now,
            now: Duration::MAX,
            before: Duration::MAX,
        }
    }

    /// Take a round trip in. Whether it is well above the lowest.
    fn queued(&mut self, now: Instant, rtt: Duration) -> bool {
        if now.duration_since(self.since) >= MEMORY {
            self.before = self.now;
            self.now = Duration::MAX;
            self.since = now;
        }
        self.now = self.now.min(rtt);
        rtt > self.now.min(self.before) + QUEUED
    }
}

/// The pace, and how much may go now.
struct Pace {
    rate: f64,
    /// Bytes; below zero after a piece went out.
    credit: f64,
    last: Instant,
    /// The last time it was cut.
    cut: Option<Instant>,
}

impl Pace {
    fn new(now: Instant) -> Self {
        Self {
            rate: START,
            credit: 0.0,
            last: now,
            cut: None,
        }
    }

    /// Time passed, with or without a queue on a path of this round trip.
    fn step(&mut self, now: Instant, queued: bool, rtt: Duration) {
        // A pause in sending is no reason to grow, or to send a burst.
        let dt = now
            .duration_since(self.last)
            .min(Duration::from_millis(100))
            .as_secs_f64();
        self.last = now;
        if !queued {
            self.rate += GROWTH * dt;
        } else if self
            .cut
            .is_none_or(|at| now.duration_since(at) > (rtt * 2).max(Duration::from_millis(20)))
        {
            // Once for each queue: the round trip needs one to show it.
            self.rate = (self.rate * 0.7).max(LEAST);
            self.cut = Some(now);
        }
        let most = self.rate / 8.0 * 0.05;
        self.credit = (self.credit + self.rate / 8.0 * dt).min(most);
    }
}

struct Session {
    id: u64,
    conn: quinn::Connection,
    floor: Floor,
}

#[derive(Default)]
struct State {
    next: u64,
    sessions: Vec<Session>,
    pace: Option<Pace>,
}

/// This device's screen sessions, as the files it sends see them.
#[derive(Clone, Default)]
pub struct GiveWay(Arc<Mutex<State>>);

/// Files give way while this exists.
pub struct InSession {
    of: GiveWay,
    id: u64,
}

impl Drop for InSession {
    fn drop(&mut self) {
        let mut s = self.of.state();
        s.sessions.retain(|x| x.id != self.id);
        if s.sessions.is_empty() {
            s.pace = None;
        }
    }
}

impl GiveWay {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A session on `conn` starts.
    #[must_use]
    pub fn session(&self, conn: quinn::Connection) -> InSession {
        let mut s = self.state();
        s.next += 1;
        let id = s.next;
        let now = Instant::now();
        s.sessions.push(Session {
            id,
            conn,
            floor: Floor::new(now),
        });
        s.pace.get_or_insert_with(|| Pace::new(now));
        InSession {
            of: self.clone(),
            id,
        }
    }

    /// Wait for a turn to send up to `want` bytes of a file; how many may
    /// go. Outside a session all of them, at once.
    pub(crate) async fn turn(&self, want: usize) -> usize {
        loop {
            let wait = {
                let mut s = self.state();
                let State { sessions, pace, .. } = &mut *s;
                let Some(pace) = pace else { return want };
                let now = Instant::now();
                let (mut queued, mut longest) = (false, Duration::ZERO);
                for x in sessions {
                    let rtt = x.conn.rtt();
                    queued |= x.floor.queued(now, rtt);
                    longest = longest.max(rtt);
                }
                pace.step(now, queued, longest);
                if pace.credit > 0.0 {
                    let n = u16::try_from(want).unwrap_or(u16::MAX).min(PIECE);
                    pace.credit -= f64::from(n);
                    return n.into();
                }
                Duration::from_secs_f64(-pace.credit / (pace.rate / 8.0))
            };
            // Never long: the session may end meanwhile.
            tokio::time::sleep(wait.clamp(Duration::from_millis(2), Duration::from_millis(50)))
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    /// Send as fast as allowed for `secs` over a link of `link` bits a
    /// second that `video` already uses part of. The rate the file got over
    /// the second half, and the longest queue then.
    fn run(link: f64, video: f64, secs: u32) -> (f64, Duration) {
        let start = Instant::now();
        let (mut pace, mut floor) = (Pace::new(start), Floor::new(start));
        let (mut queue, mut sent, mut longest) = (0.0f64, 0.0, 0.0f64);
        for i in 1..=secs * 200 {
            let now = start + 5 * MS * i;
            let wait = Duration::from_secs_f64(queue * 8.0 / link);
            pace.step(now, floor.queued(now, 40 * MS + wait), 40 * MS);
            while pace.credit > 0.0 {
                pace.credit -= f64::from(PIECE);
                queue += f64::from(PIECE);
                if i > secs * 100 {
                    sent += f64::from(PIECE);
                }
            }
            queue = (queue - (link - video) / 8.0 * 0.005).max(0.0);
            if i > secs * 100 {
                longest = longest.max(queue * 8.0 / link);
            }
        }
        (
            sent * 8.0 / f64::from(secs / 2),
            Duration::from_secs_f64(longest),
        )
    }

    #[test]
    fn a_file_uses_what_is_left_and_leaves_the_queue_short() {
        for (link, video) in [(30e6, 10e6), (100e6, 10e6), (8e6, 5e6)] {
            let (got, queue) = run(link, video, 60);
            let left = link - video;
            assert!(got > left * 0.6, "{got} of {left}");
            assert!(got <= left * 1.02, "{got} of {left}");
            assert!(queue < 60 * MS, "{queue:?} at {link}");
        }
    }

    #[test]
    fn a_longer_path_becomes_the_normal_one() {
        let start = Instant::now();
        let mut f = Floor::new(start);
        assert!(!f.queued(start, 20 * MS));
        assert!(f.queued(start + MS, 90 * MS));
        assert!(f.queued(start + MEMORY, 90 * MS), "still remembered");
        assert!(!f.queued(start + MEMORY * 2, 90 * MS));
    }

    #[test]
    fn it_never_stops_and_a_pause_saves_nothing_up() {
        let start = Instant::now();
        let mut p = Pace::new(start);
        for i in 1..100 {
            p.step(start + 100 * MS * i, true, 40 * MS);
        }
        assert!((p.rate - LEAST).abs() < f64::EPSILON);
        p.credit = 0.0;
        p.step(start + Duration::from_secs(3600), false, 40 * MS);
        assert!(p.rate <= LEAST + GROWTH * 0.1 + 1.0);
        assert!(p.credit <= p.rate / 8.0 * 0.05 + 1.0);
    }

    #[tokio::test]
    async fn without_a_session_nothing_waits() {
        assert_eq!(GiveWay::default().turn(1 << 20).await, 1 << 20);
    }
}
