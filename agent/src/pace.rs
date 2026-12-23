//! Keeps the screen stream from running ahead of the connection: pictures wait in the network when it is slow, and the
//! viewer would see the screen late. This watches how long the viewer takes to show each picture and adapts.
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Most pictures allowed on their way at once.
const MAX_OUT: usize = 16;
/// Pictures allowed on their way before the first answer has told us what a normal delay is.
const MAX_OUT_AT_START: usize = 2;
/// A picture out longer than the normal delay plus this blocks sending.
const STALL: Duration = Duration::from_millis(80);
/// A delay above the normal one by this much means a queue is building.
const QUEUE: Duration = Duration::from_millis(40);
/// How long one bucket of the smallest-delay record lasts; two buckets are kept.
const BUCKET: Duration = Duration::from_secs(30);
/// A cut multiplies the rate by (normal delay + QUEUE) / delay, but by no less than this...
const CUT_MIN: f64 = 0.25;
/// ...and by no more than this.
const CUT_MAX: f64 = 0.85;
/// The rate is multiplied by this on each step up.
const RAISE: f64 = 1.05;
/// Shortest time between two cuts; pictures sent before a cut are ignored, so the delay need not be waited out.
const CUT_EVERY: Duration = Duration::from_millis(200);
/// Quiet time after a cut before the rate may go up again.
const QUIET: Duration = Duration::from_secs(1);
/// Shortest time between two steps up.
const RAISE_EVERY: Duration = Duration::from_millis(200);
/// The rate never goes below this, so the picture stays usable.
const FLOOR: u32 = 300_000;

pub struct Pace {
    max: u32,
    rate: u32,
    /// When each unanswered picture was sent, oldest first.
    out: VecDeque<Instant>,
    /// Smallest delay in the current and the previous bucket, and when the current one began.
    low: (Option<Duration>, Option<Duration>, Instant),
    answered: bool,
    last_cut: Option<Instant>,
    last_raise: Option<Instant>,
}

impl Pace {
    /// `max` is in bits per second; the rate starts there.
    pub fn new(max: u32) -> Self {
        Self {
            max,
            rate: max,
            out: VecDeque::new(),
            low: (None, None, Instant::now()),
            answered: false,
            last_cut: None,
            last_raise: None,
        }
    }

    /// A new maximum: a rate that was at the old maximum follows it, otherwise it is only capped.
    pub fn limit(&mut self, max: u32) {
        self.rate = if self.rate == self.max { max } else { self.rate.min(max) };
        self.max = max;
    }

    /// One picture left.
    pub fn sent(&mut self, now: Instant) {
        self.out.push_back(now);
    }

    /// The viewer has shown the oldest picture; ignored if none is out.
    pub fn shown(&mut self, now: Instant) {
        let Some(at) = self.out.pop_front() else { return };
        let delay = now.saturating_duration_since(at);
        if !self.answered {
            (self.answered, self.low.2) = (true, now);
        }
        if now.saturating_duration_since(self.low.2) >= BUCKET {
            self.low = (None, self.low.0, now);
        }
        self.low.0 = Some(self.low.0.map_or(delay, |l| l.min(delay)));
        let base = self.base().unwrap_or(delay);
        let since = |t: Option<Instant>| t.map_or(Duration::MAX, |t| now.saturating_duration_since(t));
        // A picture sent before the last cut says nothing about the new rate.
        if self.last_cut.is_some_and(|c| at < c) {
            return;
        }
        if delay > base + QUEUE {
            if since(self.last_cut) >= CUT_EVERY {
                let f = ((base + QUEUE).as_secs_f64() / delay.as_secs_f64()).clamp(CUT_MIN, CUT_MAX);
                self.rate = ((f64::from(self.rate) * f) as u32).max(FLOOR).min(self.max);
                self.last_cut = Some(now);
            }
        } else if since(self.last_cut) >= QUIET && since(self.last_raise) >= RAISE_EVERY {
            self.rate = ((f64::from(self.rate) * RAISE) as u32).min(self.max);
            self.last_raise = Some(now);
        }
    }

    /// May another picture be sent now?
    pub fn ready(&self, now: Instant) -> bool {
        let Some(oldest) = self.out.front() else { return true };
        match self.base() {
            None => self.out.len() < MAX_OUT_AT_START,
            Some(base) => self.out.len() < MAX_OUT && now.saturating_duration_since(*oldest) <= base + STALL,
        }
    }

    pub fn bitrate(&self) -> u32 {
        self.rate
    }

    /// The smallest delay seen in the last 30 to 60 seconds.
    fn base(&self) -> Option<Duration> {
        match (self.low.0, self.low.1) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 20 s over a link of `rate` bits per second with the given round trip. Returns the longest a picture took after
    /// the first 3 s, the bits per second delivered after them, and the final bitrate.
    fn simulate(rate: f64, rtt: u64, max: u32) -> (Duration, f64, u32) {
        let (start, rtt) = (Instant::now(), Duration::from_millis(rtt));
        let (mut p, mut answers, mut free) = (Pace::new(max), VecDeque::new(), Duration::ZERO);
        let (mut worst, mut bits) = (Duration::ZERO, 0.0);
        for ms in 0..20_000 {
            let now = Duration::from_millis(ms);
            while answers.front().is_some_and(|a| *a <= now) {
                answers.pop_front();
                p.shown(start + now);
            }
            if ms % 16 == 0 && p.ready(start + now) {
                let size = f64::from(p.bitrate()) / 60.0;
                free = free.max(now) + Duration::from_secs_f64(size / rate);
                answers.push_back(free + rtt);
                p.sent(start + now);
                if ms > 3_000 {
                    worst = worst.max(free + rtt - now);
                    bits += size;
                }
            }
        }
        (worst, bits / 17.0, p.bitrate())
    }

    #[test]
    fn a_fast_link_gets_everything() {
        for rtt in [2, 60, 200] {
            let (worst, bits, rate) = simulate(50e6, rtt, 8_000_000);
            assert_eq!(rate, 8_000_000, "{rtt} ms");
            assert!(bits > 7.5e6 && worst < Duration::from_millis(rtt + 20), "{rtt} ms: {bits} {worst:?}");
        }
    }

    #[test]
    fn a_slow_link_stays_quick_and_is_used() {
        for (rate, rtt, max) in
            [(2e6, 60, 8_000_000), (10e6, 60, 29_000_000), (1e6, 150, 8_000_000), (5e6, 5, 8_000_000)]
        {
            let (worst, bits, _) = simulate(rate, rtt, max);
            assert!(worst < Duration::from_millis(rtt + 150), "{rate} {rtt}: {worst:?}");
            assert!(bits > rate * 0.6, "{rate} {rtt}: {bits}");
        }
    }

    #[test]
    fn a_silent_viewer_stops_the_stream() {
        let (now, mut p) = (Instant::now(), Pace::new(8_000_000));
        p.shown(now);
        let mut sent = 0;
        while sent < 100 && p.ready(now) {
            p.sent(now);
            sent += 1;
        }
        assert_eq!(sent, 2);
        p.shown(now + Duration::from_millis(50));
        assert!(!p.ready(now + Duration::from_secs(5)));
    }

    #[test]
    fn a_new_maximum_is_followed() {
        let mut p = Pace::new(8_000_000);
        p.limit(29_000_000);
        assert_eq!(p.bitrate(), 29_000_000);
        p.limit(4_000_000);
        assert_eq!(p.bitrate(), 4_000_000);
    }
}
