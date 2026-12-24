//! How large the pictures of a session are, and their bitrate. When the
//! viewer falls behind, what it received meanwhile says what the link
//! carries, and the bitrate goes just below that. An encoder can only make
//! a picture of some size so small: where a lower bitrate changes nothing,
//! the pictures shrink.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How to encode from now on: [`super::ScreenStream::plan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    /// Even, and in the shape asked for.
    pub width: u32,
    pub height: u32,
    /// Kilobits a second.
    pub kbps: u32,
}

/// Kilobits a second: where a session starts at most, and the least.
const START: u32 = 4_000;
const LEAST: u32 = 300;
/// Behind for this long, the viewer gets less.
const PATIENCE: Duration = Duration::from_millis(250);
/// A change shows its effect before the next one.
const SETTLE: Duration = Duration::from_secs(1);
/// Past what the link carried last time, the bitrate grows this slowly.
const CAREFUL: Duration = Duration::from_secs(4);
/// What the link carried counts for this long, and longer each time it
/// turns out the same: every try past it stalls the picture.
const REMEMBER: Duration = Duration::from_secs(30);
const REMEMBER_MOST: Duration = Duration::from_secs(120);
/// With this little to show for this long, pictures are full size again.
const CALM: Duration = Duration::from_secs(3);
/// A round trip this much above the lowest means a queue.
const QUEUED: Duration = Duration::from_millis(60);
/// The lowest round trip is that of the last one to two of these.
const MEMORY: Duration = Duration::from_secs(3);
/// Picture sizes, in eighths of a side.
const SIZES: [u32; 4] = [8, 6, 4, 3];

/// What a session did so far.
#[derive(Debug, Clone, Copy, Default)]
pub struct Totals {
    pub pictures: u64,
    pub sent: u64,
    /// Bytes the viewer has shown.
    pub shown: u64,
}

/// A tenth of a second.
struct Slice {
    at: Instant,
    time: Duration,
    held: Duration,
    of: Totals,
}

/// Slices added up, in kilobits a second.
struct Lately {
    time: Duration,
    held: Duration,
    pictures: u64,
    sent: f64,
    shown: f64,
}

/// The counts here are of a few seconds.
fn float(n: u64) -> f64 {
    f64::from(u32::try_from(n).unwrap_or(u32::MAX))
}

/// A bitrate, never negative and far below the most a u32 holds.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn whole(kbps: f64) -> u32 {
    kbps as u32
}

/// What the link carried when the viewer last fell behind.
struct Carried {
    kbps: f64,
    until: Instant,
    remember: Duration,
}

pub struct Planner {
    kbps: u32,
    /// Index into [`SIZES`].
    size: usize,
    /// The bitrate each larger size needed when it was given up.
    needed: Vec<f64>,
    changed: Instant,
    cut: bool,
    behind: Option<Instant>,
    carried: Option<Carried>,
    slices: VecDeque<Slice>,
    last: Instant,
    seen: Totals,
    floor: (Instant, Duration, Duration),
}

impl Planner {
    pub fn new(now: Instant) -> Self {
        Self {
            kbps: START,
            size: 0,
            needed: Vec::new(),
            changed: now,
            cut: false,
            behind: None,
            carried: None,
            slices: VecDeque::new(),
            last: now,
            seen: Totals::default(),
            floor: (now, Duration::MAX, Duration::MAX),
        }
    }

    /// The plan for pictures of `width` by `height`, `fps` a second at
    /// most. `held`: a picture waits because the viewer is behind.
    pub fn plan(
        &mut self,
        now: Instant,
        held: bool,
        rtt: Duration,
        totals: Totals,
        (width, height, fps): (u32, u32, u32),
    ) -> Plan {
        let most = u64::from(width) * u64::from(height) * u64::from(fps) * 12 / 100_000;
        let most = u32::try_from(most.clamp(1_000, 16_000)).unwrap_or(16_000);
        self.kbps = self.kbps.min(most);
        self.note(now, held, totals);
        let queued = self.queued(now, rtt);
        let lately = self.lately(now, SETTLE);
        if held || (queued && self.fills(&lately)) {
            let since = *self.behind.get_or_insert(now);
            let settled = !self.cut || now - self.changed >= SETTLE;
            if now - since >= PATIENCE && settled {
                self.less(now, &lately, fps);
            }
        } else {
            self.behind = None;
            self.more(now, most);
        }
        let side = |s: u32| (s * SIZES[self.size] / 8) & !1;
        Plan {
            width: side(width).max(2),
            height: side(height).max(2),
            kbps: self.kbps,
        }
    }

    fn note(&mut self, now: Instant, held: bool, totals: Totals) {
        // Nobody asks while the session is paused.
        let time = (now - self.last).min(Duration::from_millis(100));
        self.last = now;
        if self
            .slices
            .back()
            .is_none_or(|s| now - s.at >= Duration::from_millis(100))
        {
            self.slices.push_back(Slice {
                at: now,
                time: Duration::ZERO,
                held: Duration::ZERO,
                of: Totals::default(),
            });
        }
        while self.slices.front().is_some_and(|s| now - s.at > CALM) {
            self.slices.pop_front();
        }
        if let Some(s) = self.slices.back_mut() {
            s.time += time;
            s.held += if held { time } else { Duration::ZERO };
            s.of.pictures += totals.pictures - self.seen.pictures;
            s.of.sent += totals.sent - self.seen.sent;
            s.of.shown += totals.shown - self.seen.shown;
        }
        self.seen = totals;
    }

    /// The last `span`, or since the last change.
    fn lately(&self, now: Instant, span: Duration) -> Lately {
        let mut l = Lately {
            time: Duration::ZERO,
            held: Duration::ZERO,
            pictures: 0,
            sent: 0.0,
            shown: 0.0,
        };
        for s in &self.slices {
            if s.at >= self.changed && now - s.at <= span {
                l.time += s.time;
                l.held += s.held;
                l.pictures += s.of.pictures;
                l.sent += float(s.of.sent);
                l.shown += float(s.of.shown);
            }
        }
        let per = 8.0 / 1000.0 / l.time.as_secs_f64().max(0.1);
        l.sent *= per;
        l.shown *= per;
        l
    }

    /// Whether this session uses all the link gives it.
    fn fills(&self, lately: &Lately) -> bool {
        lately.held * 4 >= lately.time || lately.sent > 0.7 * f64::from(self.kbps)
    }

    /// The round trip without the queue this session makes: a delay grown
    /// by a queue must not excuse a longer one.
    pub fn round_trip(&self, rtt: Duration) -> Duration {
        let lowest = self.floor.1.min(self.floor.2);
        rtt.min(lowest.saturating_add(QUEUED))
    }

    fn queued(&mut self, now: Instant, rtt: Duration) -> bool {
        let (since, lowest, before) = &mut self.floor;
        if now - *since >= MEMORY {
            (*since, *before, *lowest) = (now, *lowest, Duration::MAX);
        }
        *lowest = (*lowest).min(rtt);
        rtt > (*lowest).min(*before) + QUEUED
    }

    fn less(&mut self, now: Instant, lately: &Lately, fps: u32) {
        let old = f64::from(self.kbps);
        let new = if self.fills(lately) && lately.shown > 0.0 {
            let carried = lately.shown;
            let remember = match &self.carried {
                Some(c) if (c.kbps / carried - 1.0).abs() < 0.25 => {
                    (c.remember * 2).min(REMEMBER_MOST)
                }
                _ => REMEMBER,
            };
            self.carried = Some(Carried {
                kbps: carried,
                until: now + remember,
                remember,
            });
            // At the full frame rate, pictures like the last ones need this.
            let each = lately.sent * lately.time.as_secs_f64() / float(lately.pictures.max(1));
            let needs = each * f64::from(fps);
            if old <= carried && needs > old * 1.3 && self.size + 1 < SIZES.len() {
                self.size += 1;
                self.needed.push(needs);
                old.min(carried * 0.85)
            } else {
                // A link that just slowed down carried more a second ago.
                let latest = self.lately(now, PATIENCE * 2).shown;
                (carried.min(latest) * 0.85).clamp(old * 0.3, old * 0.9)
            }
        } else {
            // A hiccup, or nothing has arrived yet: no telling what the
            // link carries.
            old * 0.6
        };
        self.kbps = whole(new).max(LEAST);
        self.cut = true;
        self.changed = now;
    }

    fn more(&mut self, now: Instant, most: u32) {
        let steady = now - self.changed;
        if self.size > 0 && steady >= CALM {
            let lately = self.lately(now, CALM);
            if lately.sent < f64::from(self.kbps) / 3.0 {
                self.size = 0;
                self.needed.clear();
                self.changed = now;
                return;
            }
        }
        let known = self.carried.as_ref().filter(|c| now < c.until);
        let (limit, wait) = match known {
            Some(c) => (whole(c.kbps * 0.9).min(most), SETTLE),
            None if self.cut => (most, CAREFUL),
            None => (most, SETTLE),
        };
        if steady < wait || self.kbps >= limit {
            return;
        }
        self.kbps = (self.kbps * 5 / 4).min(limit);
        if self
            .needed
            .last()
            .is_some_and(|n| f64::from(self.kbps) > n * 1.2)
        {
            self.needed.pop();
            self.size -= 1;
        }
        self.changed = now;
    }
}

#[cfg(test)]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
mod tests {
    use super::*;

    const SIZE: (u32, u32, u32) = (1920, 1200, 30);

    /// A link of some kilobits a second with 40 ms there and back, and a
    /// sender that wants to send 30 pictures a second through it.
    struct Link {
        p: Planner,
        now: Instant,
        totals: Totals,
        /// When each picture on its way was sent, and its bytes.
        way: VecDeque<(Instant, u64)>,
        room: f64,
        next: Instant,
        plan: Plan,
        pictures: u32,
    }

    impl Link {
        fn new() -> Self {
            let now = Instant::now();
            Self {
                p: Planner::new(now),
                now,
                totals: Totals::default(),
                way: VecDeque::new(),
                room: 0.0,
                next: now,
                plan: Plan {
                    width: 0,
                    height: 0,
                    kbps: 0,
                },
                pictures: 0,
            }
        }

        /// `least`: the bytes of a full size picture at the worst quality.
        /// `busy`: whether there is anything new to show. Returns the
        /// pictures a second.
        fn run(&mut self, secs: u32, kbps: f64, least: f64, busy: bool) -> u32 {
            self.pictures = 0;
            for _ in 0..secs * 200 {
                self.now += Duration::from_millis(5);
                let queue: u64 = self.way.iter().map(|w| w.1).sum();
                self.room = if queue == 0 {
                    0.0
                } else {
                    self.room + kbps * 5.0 / 8.0
                };
                while let Some((_, len)) = self.way.front().copied()
                    && self.room >= len as f64
                {
                    self.room -= len as f64;
                    self.totals.shown += len;
                    self.way.pop_front();
                }
                let rtt = Duration::from_millis(40)
                    + Duration::from_secs_f64((queue as f64 * 8.0 / 1000.0 / kbps).min(0.2));
                let held = self.way.front().is_some_and(|(at, _)| {
                    self.now - *at > self.p.round_trip(rtt) + Duration::from_millis(100)
                });
                self.plan = self.p.plan(self.now, held, rtt, self.totals, SIZE);
                if busy && !held && self.now >= self.next {
                    self.next = self.now + Duration::from_millis(33);
                    let area =
                        f64::from(self.plan.width * self.plan.height) / f64::from(SIZE.0 * SIZE.1);
                    let len =
                        (f64::from(self.plan.kbps) * 1000.0 / 8.0 / 30.0).max(least * area) as u64;
                    self.way.push_back((self.now, len));
                    self.totals.sent += len;
                    self.totals.pictures += 1;
                    self.pictures += 1;
                }
            }
            self.pictures / secs
        }
    }

    #[test]
    fn a_fast_link_gets_the_most() {
        let mut l = Link::new();
        l.run(6, 50_000.0, 5_000.0, true);
        assert_eq!(
            l.plan,
            Plan {
                width: 1920,
                height: 1200,
                kbps: 8294
            }
        );
        assert!(l.run(20, 50_000.0, 5_000.0, true) >= 28);
        assert_eq!(l.plan.kbps, 8294);
    }

    #[test]
    fn a_slow_link_gets_what_it_carries_at_full_size() {
        let mut l = Link::new();
        l.run(8, 3_000.0, 5_000.0, true);
        let fps = l.run(15, 3_000.0, 5_000.0, true);
        assert!(fps >= 28, "{fps}");
        assert!((1_900..=2_800).contains(&l.plan.kbps), "{:?}", l.plan);
        assert_eq!(l.plan.width, 1920);
    }

    #[test]
    fn pictures_shrink_where_less_bitrate_does_not_help_and_grow_back() {
        let mut l = Link::new();
        l.run(8, 2_000.0, 15_000.0, true);
        let fps = l.run(15, 2_000.0, 15_000.0, true);
        assert!(fps >= 27, "{fps} {:?}", l.plan);
        assert!(
            l.plan.width < 1920 && l.plan.width.is_multiple_of(2),
            "{:?}",
            l.plan
        );
        // Nothing moves: text should be sharp.
        l.run(5, 2_000.0, 15_000.0, false);
        assert_eq!((l.plan.width, l.plan.height), (1920, 1200));
        // A faster link: full size with everything moving.
        l.run(90, 50_000.0, 15_000.0, true);
        assert_eq!(
            l.plan,
            Plan {
                width: 1920,
                height: 1200,
                kbps: 8294
            }
        );
    }

    #[test]
    fn a_link_that_slows_down_is_followed() {
        let mut l = Link::new();
        l.run(10, 50_000.0, 5_000.0, true);
        l.run(5, 3_000.0, 5_000.0, true);
        assert!(l.run(10, 3_000.0, 5_000.0, true) >= 28);
        assert!(l.plan.kbps < 3_000, "{:?}", l.plan);
    }
}
