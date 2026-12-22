//! The subscription to the ALPSTUGA (stage R5): liveness and resubscription, as a pure
//! state machine.
//!
//! Events in ([`Event`]), actions out ([`Action`]): the machine performs no I/O and reads
//! no clock. The firmware glue turns rs-matter's outcomes (CASE established, subscription
//! established, a report arrived…) into events, performs the actions, and runs one timer.
//!
//! ```text
//!            Start                 CASE ok → SubscribeRequest           SubscribeResponse
//!   Idle ───────────► Connecting ─────────────────────────────────────► Established
//!                       ▲   │ CASE failed, subscribe failed,              │  │ report (data or
//!          backoff      │   │ attempt timeout                             │  │ keep-alive): re-arm
//!          expired      │   ▼                     liveness timeout        │  ◄─┘ the liveness timer
//!                       └─ Lost ◄─────────────────────────────────────────┘
//!                           report of the last subscription (the device kept it): Established
//! ```
//!
//! Rules, measured on the real device with the C firmware (ESP-IDF + esp-matter):
//! - requested intervals 60–180 s, `KeepSubscriptions = false` (a new request purges what
//!   the device kept for a previous instance of the bridge);
//! - the subscription is lost when no report arrives within the negotiated max interval
//!   plus a margin: CHIP derives the margin from the session's MRP parameters, and the C
//!   firmware measured **253 s** for a negotiated 180 s, so the margin defaults to 73 s;
//! - retries back off 5 s, 10 s, 20 s… **capped at 300 s**, each delay drawn in
//!   `[cap/2, cap)` so that several controllers do not synchronise, and **never give up**;
//! - every resubscription runs CASE again: the session is dropped when it becomes suspect
//!   (liveness timeout, attempt timeout, subscribe failure).
//!
//! The one timer is armed with a token ([`Action::ArmTimer`]); a [`Event::TimerFired`]
//! whose token is not the last one armed is ignored, so a timer that fires while it is
//! being re-armed does no harm.

/// Requested minimum interval (floor), seconds.
pub const MIN_INTERVAL_S: u16 = 60;
/// Requested maximum interval (ceiling), seconds.
pub const MAX_INTERVAL_S: u16 = 180;
/// Added to the negotiated max interval before the subscription is declared lost
/// (253 s measured for 180 s).
pub const LIVENESS_MARGIN_MS: u64 = 73_000;
/// First retry delay cap.
pub const BACKOFF_BASE_MS: u64 = 5_000;
/// Retry delays never exceed this.
pub const BACKOFF_CAP_MS: u64 = 300_000;
/// Upper bound for each phase of an attempt (CASE, then subscribe) when the glue never
/// reports an outcome: the machine never waits forever.
pub const ATTEMPT_TIMEOUT_MS: u64 = 90_000;

/// Tunables; [`Config::DEFAULT`] holds the measured values above.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Config {
    /// Requested minimum interval, seconds.
    pub min_interval_s: u16,
    /// Requested maximum interval, seconds; also the liveness basis if the device ever
    /// returns 0.
    pub max_interval_s: u16,
    /// See [`LIVENESS_MARGIN_MS`].
    pub liveness_margin_ms: u64,
    /// See [`BACKOFF_BASE_MS`].
    pub backoff_base_ms: u64,
    /// See [`BACKOFF_CAP_MS`].
    pub backoff_cap_ms: u64,
    /// See [`ATTEMPT_TIMEOUT_MS`].
    pub attempt_timeout_ms: u64,
}

impl Config {
    /// The values measured with the C firmware.
    pub const DEFAULT: Config = Config {
        min_interval_s: MIN_INTERVAL_S,
        max_interval_s: MAX_INTERVAL_S,
        liveness_margin_ms: LIVENESS_MARGIN_MS,
        backoff_base_ms: BACKOFF_BASE_MS,
        backoff_cap_ms: BACKOFF_CAP_MS,
        attempt_timeout_ms: ATTEMPT_TIMEOUT_MS,
    };

    /// Liveness timeout for a negotiated max interval (0 = unknown: the requested one).
    pub const fn liveness_timeout_ms(&self, max_interval_s: u16) -> u64 {
        let max = if max_interval_s == 0 { self.max_interval_s } else { max_interval_s };
        max as u64 * 1000 + self.liveness_margin_ms
    }

    /// Cap of the delay before retry number `retry` (0 for the first retry):
    /// base × 2^retry, at most [`Config::backoff_cap_ms`].
    pub const fn backoff_cap(&self, retry: u32) -> u64 {
        let shift = if retry > 20 { 20 } else { retry };
        let cap = self.backoff_base_ms.saturating_mul(1 << shift);
        if cap > self.backoff_cap_ms { self.backoff_cap_ms } else { cap }
    }

    /// The delay before retry number `retry`, drawn in `[cap/2, cap)` from `random`.
    pub const fn backoff_delay(&self, retry: u32, random: u32) -> u64 {
        let cap = self.backoff_cap(retry);
        let half = cap / 2;
        // Multiply-shift: uniform over [0, cap - half) without a division or modulo bias.
        half + (((cap - half) as u128 * random as u128) >> 32) as u64
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Where the subscription stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum State {
    /// Not started (no device commissioned, or stopped).
    Idle,
    /// CASE, then the subscribe request, in progress.
    Connecting,
    /// Subscribed; reports keep the liveness timer from firing.
    Established,
    /// Not subscribed: waiting for the backoff delay before the next attempt.
    Lost,
}

impl State {
    /// Text in the JSON document and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            State::Idle => "idle",
            State::Connecting => "connecting",
            State::Established => "established",
            State::Lost => "lost",
        }
    }
}

/// Why the subscription was lost, or why the last attempt failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Failure {
    /// CASE did not complete (device absent, unreachable, refused).
    CaseFailed,
    /// The subscribe request failed (status, timeout, exchange closed).
    SubscribeFailed,
    /// The glue reported no outcome within [`Config::attempt_timeout_ms`].
    AttemptTimeout,
    /// No report within the negotiated max interval plus the margin.
    LivenessTimeout,
}

impl Failure {
    /// Text in the JSON document and logs.
    pub const fn as_str(self) -> &'static str {
        match self {
            Failure::CaseFailed => "case_failed",
            Failure::SubscribeFailed => "subscribe_failed",
            Failure::AttemptTimeout => "attempt_timeout",
            Failure::LivenessTimeout => "liveness_timeout",
        }
    }
}

/// What happened, as told by the glue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Event {
    /// A device is commissioned and the network is up: start subscribing.
    Start,
    /// Stop (device removed, factory reset): back to idle.
    Stop,
    /// The CASE session asked by [`Action::StartCase`] is established.
    CaseEstablished,
    /// The CASE session asked by [`Action::StartCase`] could not be established.
    CaseFailed,
    /// The subscribe request succeeded (`SubscribeResponse`), with the max interval
    /// **returned by the device**.
    SubscribeEstablished {
        /// Subscription ID chosen by the device.
        subscription_id: u32,
        /// Negotiated max interval, seconds.
        max_interval_s: u16,
    },
    /// The subscribe request failed.
    SubscribeFailed,
    /// A report of a subscription reached its end, with data or empty (keep-alive). The
    /// glue applies its attribute data to the store **before** sending this event.
    Report {
        /// Subscription ID carried by the report.
        subscription_id: u32,
    },
    /// The timer armed with this token expired.
    TimerFired {
        /// Token of [`Action::ArmTimer`].
        token: u32,
    },
}

/// What the glue must do, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum Action {
    /// Establish a CASE session with the device (resolve it, Sigma1…), then send
    /// [`Event::CaseEstablished`] or [`Event::CaseFailed`].
    StartCase,
    /// Drop the CASE session with the device and abort any exchange in flight on it (an
    /// outcome that arrives afterwards is ignored by the machine anyway).
    DropSession,
    /// Send a `SubscribeRequest` for [`crate::store::SUBSCRIBED_PATHS`] on the session,
    /// then send [`Event::SubscribeEstablished`] or [`Event::SubscribeFailed`].
    SendSubscribe {
        /// `MinIntervalFloor`, seconds.
        min_interval_s: u16,
        /// `MaxIntervalCeiling`, seconds.
        max_interval_s: u16,
        /// `KeepSubscriptions` (always false).
        keep_subscriptions: bool,
    },
    /// (Re)arm the one timer: it fires `after_ms` from now with this token. Replaces any
    /// timer armed before.
    ArmTimer {
        /// Token to send back in [`Event::TimerFired`].
        token: u32,
        /// Delay, milliseconds.
        after_ms: u64,
    },
    /// Disarm the timer.
    CancelTimer,
    /// Call [`crate::store::Store::subscription_established`] with this max interval.
    StoreEstablished {
        /// Negotiated max interval, seconds.
        max_interval_s: u16,
    },
    /// The report proved the subscription alive: call [`crate::store::Store::confirm`].
    StoreConfirm,
}

/// The actions of one event (at most [`Actions::CAPACITY`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Actions {
    buf: [Action; Actions::CAPACITY],
    len: usize,
}

impl Actions {
    /// Most actions one event produces.
    pub const CAPACITY: usize = 3;

    const fn new() -> Self {
        Actions { buf: [Action::CancelTimer; Self::CAPACITY], len: 0 }
    }

    fn push(&mut self, a: Action) {
        // CAPACITY covers every transition; a full list is a bug caught by the tests.
        debug_assert!(self.len < Self::CAPACITY);
        if let Some(slot) = self.buf.get_mut(self.len) {
            *slot = a;
            self.len += 1;
        }
    }

    /// The actions, in the order they must be performed.
    pub fn as_slice(&self) -> &[Action] {
        &self.buf[..self.len]
    }

    /// `true` when the event changed nothing.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl<'a> IntoIterator for &'a Actions {
    type Item = &'a Action;
    type IntoIter = core::slice::Iter<'a, Action>;
    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

/// Random numbers for the backoff jitter (the firmware passes its TRNG).
pub trait RandomSource {
    /// A uniformly distributed `u32`.
    fn next_u32(&mut self) -> u32;
}

impl<F: FnMut() -> u32> RandomSource for F {
    fn next_u32(&mut self) -> u32 {
        self()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Case,
    Subscribe,
}

/// The subscription state machine.
#[derive(Clone, Debug)]
pub struct Subscription {
    cfg: Config,
    state: State,
    phase: Phase,
    entered_ms: u64,
    /// Failures since the last establishment: the next retry's number.
    retries: u32,
    subscription_id: Option<u32>,
    max_interval_s: Option<u16>,
    token: u32,
    deadline_ms: Option<u64>,
    last_failure: Option<Failure>,
    established_count: u32,
    lost_count: u32,
    last_report_ms: Option<u64>,
}

impl Default for Subscription {
    fn default() -> Self {
        Self::new(Config::DEFAULT)
    }
}

impl Subscription {
    /// An idle machine.
    pub const fn new(cfg: Config) -> Self {
        Subscription {
            cfg,
            state: State::Idle,
            phase: Phase::Case,
            entered_ms: 0,
            retries: 0,
            subscription_id: None,
            max_interval_s: None,
            token: 0,
            deadline_ms: None,
            last_failure: None,
            established_count: 0,
            lost_count: 0,
            last_report_ms: None,
        }
    }

    /// The configuration.
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// Current state.
    pub fn state(&self) -> State {
        self.state
    }

    /// Handles one event at `now_ms` and returns what to do. Events that make no sense
    /// in the current state (a late outcome, a stale timer, a report of another
    /// subscription) are ignored: the result is empty.
    pub fn handle<R: RandomSource + ?Sized>(&mut self, now_ms: u64, event: Event, rng: &mut R) -> Actions {
        let mut out = Actions::new();
        match (self.state, event) {
            (State::Idle, Event::Start) => self.connect(now_ms, &mut out),
            (State::Idle, Event::Stop) | (_, Event::Start) => {}
            (_, Event::Stop) => {
                out.push(Action::DropSession);
                self.cancel_timer(&mut out);
                self.enter(State::Idle, now_ms);
                self.subscription_id = None;
                self.max_interval_s = None;
                self.retries = 0;
            }

            (State::Connecting, Event::CaseEstablished) if self.phase == Phase::Case => {
                self.phase = Phase::Subscribe;
                out.push(Action::SendSubscribe {
                    min_interval_s: self.cfg.min_interval_s,
                    max_interval_s: self.cfg.max_interval_s,
                    keep_subscriptions: false,
                });
                self.arm(now_ms, self.cfg.attempt_timeout_ms, &mut out);
            }
            (State::Connecting, Event::CaseFailed) if self.phase == Phase::Case => {
                self.fail(now_ms, Failure::CaseFailed, rng, &mut out);
            }
            (State::Connecting, Event::SubscribeFailed) if self.phase == Phase::Subscribe => {
                self.fail(now_ms, Failure::SubscribeFailed, rng, &mut out);
            }
            (State::Connecting, Event::SubscribeEstablished { subscription_id, max_interval_s })
                if self.phase == Phase::Subscribe =>
            {
                let max = if max_interval_s == 0 { self.cfg.max_interval_s } else { max_interval_s };
                self.subscription_id = Some(subscription_id);
                self.max_interval_s = Some(max);
                self.established(now_ms);
                out.push(Action::StoreEstablished { max_interval_s: max });
                self.arm(now_ms, self.cfg.liveness_timeout_ms(max), &mut out);
            }

            // A report of the live subscription re-arms the liveness timer. In `Lost`, a
            // report of the last subscription means the device kept it (or resumed it by
            // itself after a restart): it is alive again, no need to resubscribe.
            (State::Established | State::Lost, Event::Report { subscription_id })
                if self.subscription_id == Some(subscription_id) =>
            {
                if self.state == State::Lost {
                    self.established(now_ms);
                }
                self.last_report_ms = Some(now_ms);
                out.push(Action::StoreConfirm);
                let max = self.max_interval_s.unwrap_or(self.cfg.max_interval_s);
                self.arm(now_ms, self.cfg.liveness_timeout_ms(max), &mut out);
            }

            (state, Event::TimerFired { token }) if token == self.token && self.deadline_ms.is_some() => {
                self.deadline_ms = None;
                match state {
                    State::Connecting => self.fail(now_ms, Failure::AttemptTimeout, rng, &mut out),
                    State::Established => {
                        self.lost_count = self.lost_count.saturating_add(1);
                        self.fail(now_ms, Failure::LivenessTimeout, rng, &mut out);
                    }
                    State::Lost => self.connect(now_ms, &mut out),
                    State::Idle => {}
                }
            }

            _ => {}
        }
        out
    }

    fn enter(&mut self, state: State, now_ms: u64) {
        self.state = state;
        self.entered_ms = now_ms;
    }

    fn connect(&mut self, now_ms: u64, out: &mut Actions) {
        self.enter(State::Connecting, now_ms);
        self.phase = Phase::Case;
        out.push(Action::StartCase);
        self.arm(now_ms, self.cfg.attempt_timeout_ms, out);
    }

    fn established(&mut self, now_ms: u64) {
        self.enter(State::Established, now_ms);
        self.retries = 0;
        self.established_count = self.established_count.saturating_add(1);
        self.last_report_ms = Some(now_ms);
    }

    fn fail<R: RandomSource + ?Sized>(&mut self, now_ms: u64, why: Failure, rng: &mut R, out: &mut Actions) {
        // Without a CASE session there is nothing to drop.
        if why != Failure::CaseFailed {
            out.push(Action::DropSession);
        }
        let delay = self.cfg.backoff_delay(self.retries, rng.next_u32());
        self.retries = self.retries.saturating_add(1);
        self.last_failure = Some(why);
        self.enter(State::Lost, now_ms);
        self.arm(now_ms, delay, out);
    }

    fn arm(&mut self, now_ms: u64, after_ms: u64, out: &mut Actions) {
        self.token = self.token.wrapping_add(1);
        self.deadline_ms = Some(now_ms.saturating_add(after_ms));
        out.push(Action::ArmTimer { token: self.token, after_ms });
    }

    fn cancel_timer(&mut self, out: &mut Actions) {
        self.token = self.token.wrapping_add(1);
        self.deadline_ms = None;
        out.push(Action::CancelTimer);
    }

    /// What the JSON document and the logs show.
    pub fn status(&self, now_ms: u64) -> Status {
        Status {
            state: self.state,
            since_ms: now_ms.saturating_sub(self.entered_ms),
            subscription_id: self.subscription_id,
            max_interval_s: self.max_interval_s,
            retries: self.retries,
            last_failure: self.last_failure,
            next_attempt_in_ms: match (self.state, self.deadline_ms) {
                (State::Lost, Some(d)) => Some(d.saturating_sub(now_ms)),
                _ => None,
            },
            last_report_age_ms: self.last_report_ms.map(|t| now_ms.saturating_sub(t)),
            established_count: self.established_count,
            lost_count: self.lost_count,
        }
    }
}

/// A view of the machine at one instant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct Status {
    /// Current state.
    pub state: State,
    /// Time spent in this state.
    pub since_ms: u64,
    /// Last subscription established (kept while lost, cleared by [`Event::Stop`]).
    pub subscription_id: Option<u32>,
    /// Its negotiated max interval.
    pub max_interval_s: Option<u16>,
    /// Failures since the last establishment.
    pub retries: u32,
    /// Last failure since boot.
    pub last_failure: Option<Failure>,
    /// While lost: time until the next attempt.
    pub next_attempt_in_ms: Option<u64>,
    /// Time since the last report of the subscription (or its establishment).
    pub last_report_age_ms: Option<u64>,
    /// Establishments since boot (revivals included).
    pub established_count: u32,
    /// Liveness losses since boot.
    pub lost_count: u32,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tiny deterministic generator (xorshift32) for the jitter.
    struct Xorshift(u32);
    impl RandomSource for Xorshift {
        fn next_u32(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0
        }
    }

    /// The machine plus a fake timer, the way the firmware glue drives it.
    struct Harness {
        sub: Subscription,
        rng: Xorshift,
        now: u64,
        timer: Option<(u32, u64)>,
        log: Vec<Action>,
    }

    impl Harness {
        fn new() -> Self {
            Harness { sub: Subscription::default(), rng: Xorshift(0x1234_5678), now: 0, timer: None, log: Vec::new() }
        }

        fn send(&mut self, e: Event) -> Vec<Action> {
            let acts = self.sub.handle(self.now, e, &mut self.rng);
            for a in &acts {
                match *a {
                    Action::ArmTimer { token, after_ms } => self.timer = Some((token, self.now + after_ms)),
                    Action::CancelTimer => self.timer = None,
                    _ => {}
                }
            }
            self.log.extend_from_slice(acts.as_slice());
            acts.as_slice().to_vec()
        }

        /// Advances the clock to `t`, firing the timer if it expires on the way.
        fn advance_to(&mut self, t: u64) -> Vec<Action> {
            let mut acts = Vec::new();
            while let Some((token, at)) = self.timer {
                if at > t {
                    break;
                }
                self.now = at;
                self.timer = None;
                acts.extend(self.send(Event::TimerFired { token }));
            }
            self.now = t;
            acts
        }

        fn timer_in(&self) -> u64 {
            self.timer.map(|(_, at)| at - self.now).expect("a timer is armed")
        }

        fn subscribe(&mut self, id: u32, max: u16) {
            assert_eq!(self.send(Event::CaseEstablished).len(), 2);
            assert_eq!(self.send(Event::SubscribeEstablished { subscription_id: id, max_interval_s: max }).len(), 2);
            assert_eq!(self.sub.state(), State::Established);
        }
    }

    const SUBSCRIBE: Action =
        Action::SendSubscribe { min_interval_s: 60, max_interval_s: 180, keep_subscriptions: false };

    #[test]
    fn nominal_subscription() {
        let mut h = Harness::new();
        assert_eq!(h.sub.state(), State::Idle);
        assert_eq!(h.send(Event::Start), [Action::StartCase, Action::ArmTimer { token: 1, after_ms: 90_000 }]);
        assert_eq!(h.sub.state(), State::Connecting);
        h.now = 800;
        assert_eq!(h.send(Event::CaseEstablished), [SUBSCRIBE, Action::ArmTimer { token: 2, after_ms: 90_000 }]);
        h.now = 1500;
        assert_eq!(
            h.send(Event::SubscribeEstablished { subscription_id: 7, max_interval_s: 180 }),
            [Action::StoreEstablished { max_interval_s: 180 }, Action::ArmTimer { token: 3, after_ms: 253_000 }]
        );
        let st = h.sub.status(2000);
        assert_eq!(st.state, State::Established);
        assert_eq!((st.subscription_id, st.max_interval_s, st.since_ms), (Some(7), Some(180), 500));
        assert_eq!((st.retries, st.established_count, st.next_attempt_in_ms), (0, 1, None));
    }

    #[test]
    fn liveness_timeout_is_253_s_for_180_s() {
        let c = Config::DEFAULT;
        assert_eq!(c.liveness_timeout_ms(180), 253_000);
        assert_eq!(c.liveness_timeout_ms(60), 133_000);
        assert_eq!(c.liveness_timeout_ms(0), 253_000, "0 = unknown: the requested ceiling");
        assert_eq!(c.liveness_timeout_ms(u16::MAX), 65_535_000 + 73_000);
    }

    #[test]
    fn reports_and_keepalives_keep_it_alive() {
        let mut h = Harness::new();
        h.send(Event::Start);
        h.subscribe(7, 180);
        // Reports every 180 s for an hour (empty keep-alives or data alike).
        for i in 1..=20 {
            assert!(h.advance_to(i * 180_000).is_empty(), "no loss at {i}");
            let acts = h.send(Event::Report { subscription_id: 7 });
            assert_eq!(acts[0], Action::StoreConfirm);
            assert!(matches!(acts[1], Action::ArmTimer { after_ms: 253_000, .. }));
        }
        assert_eq!(h.sub.state(), State::Established);
        assert_eq!(h.sub.status(h.now).last_report_age_ms, Some(0));
    }

    #[test]
    fn report_of_another_subscription_does_not_count() {
        let mut h = Harness::new();
        h.send(Event::Start);
        h.subscribe(7, 180);
        h.now = 100_000;
        assert!(h.send(Event::Report { subscription_id: 8 }).is_empty());
        // The liveness timer still expires 253 s after the establishment.
        let acts = h.advance_to(253_000);
        assert_eq!(acts[0], Action::DropSession);
        assert_eq!(h.sub.state(), State::Lost);
    }

    #[test]
    fn device_power_cut_then_return() {
        // Case (b): the ALPSTUGA loses power; reports stop.
        let mut h = Harness::new();
        h.send(Event::Start);
        h.subscribe(7, 180);
        h.now = 10_000;
        h.send(Event::Report { subscription_id: 7 });
        // Declared lost exactly at the liveness timeout.
        assert!(h.advance_to(10_000 + 252_999).is_empty());
        let acts = h.advance_to(10_000 + 253_000);
        assert_eq!(acts[0], Action::DropSession);
        let Action::ArmTimer { after_ms, .. } = acts[1] else { panic!("{acts:?}") };
        assert!((2_500..5_000).contains(&after_ms), "first retry in [2.5 s, 5 s): {after_ms}");
        let st = h.sub.status(h.now);
        assert_eq!((st.state, st.last_failure, st.lost_count, st.retries), (State::Lost, Some(Failure::LivenessTimeout), 1, 1));
        assert_eq!(st.next_attempt_in_ms, Some(after_ms));
        // The device is still off: attempts fail with a growing, capped backoff.
        let mut caps = Vec::new();
        for _ in 0..12 {
            let t = h.now + h.timer_in();
            assert_eq!(h.advance_to(t)[0], Action::StartCase);
            h.now += 2_000;
            let acts = h.send(Event::CaseFailed);
            assert_eq!(acts.len(), 1, "no session to drop after a CASE failure: {acts:?}");
            caps.push(h.timer_in());
        }
        let expected = [10_000, 20_000, 40_000, 80_000, 160_000, 300_000, 300_000, 300_000, 300_000, 300_000, 300_000, 300_000];
        for (d, cap) in caps.iter().zip(expected) {
            assert!((cap / 2..cap).contains(d), "{d} not in [{}, {cap})", cap / 2);
        }
        assert_eq!(h.sub.status(h.now).retries, 13, "never gives up");
        // The device returns: the next attempt subscribes, and the backoff resets.
        let t = h.now + h.timer_in();
        h.advance_to(t);
        h.subscribe(9, 180);
        let st = h.sub.status(h.now);
        assert_eq!((st.retries, st.subscription_id, st.established_count), (0, Some(9), 2));
    }

    #[test]
    fn bridge_boots_with_the_device_absent() {
        // Case (c): retries forever with backoff, subscribes when the device appears.
        let mut h = Harness::new();
        h.send(Event::Start);
        let mut total = 0u64;
        for i in 0..40 {
            h.now += 1_000;
            if i % 2 == 0 {
                h.send(Event::CaseFailed);
            } else {
                // CASE ok but the subscribe request fails: the session is dropped.
                h.send(Event::CaseEstablished);
                assert_eq!(h.send(Event::SubscribeFailed)[0], Action::DropSession);
            }
            assert_eq!(h.sub.state(), State::Lost);
            let d = h.timer_in();
            assert!(d < 300_000);
            total += d;
            assert_eq!(h.advance_to(h.now + d), [Action::StartCase, Action::ArmTimer { token: h.sub.token, after_ms: 90_000 }]);
        }
        assert!(total > 40 * 60_000, "backoff reached its cap: {total}");
        h.subscribe(1, 180);
    }

    #[test]
    fn bridge_reboot_resubscribes_within_a_minute() {
        // Case (a): at boot the device is there; the first attempt starts at once.
        let mut h = Harness::new();
        assert_eq!(h.send(Event::Start)[0], Action::StartCase);
        h.now = 3_000;
        h.subscribe(42, 180);
        assert!(h.now < 60_000);
    }

    #[test]
    fn attempt_timeouts_bound_each_phase() {
        let mut h = Harness::new();
        h.send(Event::Start);
        // The glue never answers CASE.
        let acts = h.advance_to(90_000);
        assert_eq!(acts[0], Action::DropSession);
        assert_eq!(h.sub.status(h.now).last_failure, Some(Failure::AttemptTimeout));
        // Next attempt: CASE ok, the subscribe request never answers.
        let t = h.now + h.timer_in();
        h.advance_to(t);
        h.send(Event::CaseEstablished);
        let t = h.now + 90_000;
        assert_eq!(h.advance_to(t)[0], Action::DropSession);
        assert_eq!(h.sub.state(), State::Lost);
        assert_eq!(h.sub.status(h.now).retries, 2);
    }

    #[test]
    fn late_and_out_of_place_events_are_ignored() {
        let mut h = Harness::new();
        let mut rng = Xorshift(1);
        // Idle ignores everything but Start.
        for e in [
            Event::Stop,
            Event::CaseEstablished,
            Event::CaseFailed,
            Event::SubscribeFailed,
            Event::SubscribeEstablished { subscription_id: 1, max_interval_s: 180 },
            Event::Report { subscription_id: 1 },
            Event::TimerFired { token: 0 },
        ] {
            assert!(h.sub.handle(0, e, &mut rng).is_empty(), "{e:?}");
        }
        h.send(Event::Start);
        // Subscribe outcomes before CASE, CASE outcomes after it, a second Start.
        assert!(h.send(Event::SubscribeEstablished { subscription_id: 1, max_interval_s: 180 }).is_empty());
        assert!(h.send(Event::SubscribeFailed).is_empty());
        assert!(h.send(Event::Start).is_empty());
        h.send(Event::CaseEstablished);
        assert!(h.send(Event::CaseEstablished).is_empty());
        assert!(h.send(Event::CaseFailed).is_empty());
        // A report while connecting does not establish anything.
        assert!(h.send(Event::Report { subscription_id: 1 }).is_empty());
        // A stale timer token is ignored.
        let stale = h.sub.token - 1;
        assert!(h.send(Event::TimerFired { token: stale }).is_empty());
        h.send(Event::SubscribeEstablished { subscription_id: 1, max_interval_s: 180 });
        // Late outcomes once established.
        assert!(h.send(Event::SubscribeFailed).is_empty());
        assert!(h.send(Event::CaseFailed).is_empty());
        assert!(h.send(Event::SubscribeEstablished { subscription_id: 2, max_interval_s: 60 }).is_empty());
        assert_eq!(h.sub.status(h.now).subscription_id, Some(1));
        // The same timer token fired twice: only the first counts.
        let (token, at) = h.timer.unwrap();
        h.now = at;
        assert!(!h.send(Event::TimerFired { token }).is_empty());
        assert!(h.send(Event::TimerFired { token }).is_empty());
        // A late success after the attempt timed out is ignored.
        let mut h = Harness::new();
        h.send(Event::Start);
        h.send(Event::CaseEstablished);
        h.advance_to(90_000);
        assert!(h.send(Event::SubscribeEstablished { subscription_id: 3, max_interval_s: 180 }).is_empty());
        assert_eq!(h.sub.state(), State::Lost);
    }

    #[test]
    fn device_kept_the_subscription_while_we_were_lost() {
        // Liveness fired (our network was down), but the device kept the subscription or
        // resumed it by itself: its next report revives it without resubscribing.
        let mut h = Harness::new();
        h.send(Event::Start);
        h.subscribe(7, 180);
        h.advance_to(253_000);
        assert_eq!(h.sub.state(), State::Lost);
        h.now += 1_000;
        let acts = h.send(Event::Report { subscription_id: 7 });
        assert_eq!(acts, [Action::StoreConfirm, Action::ArmTimer { token: h.sub.token, after_ms: 253_000 }]);
        let st = h.sub.status(h.now);
        assert_eq!((st.state, st.retries, st.established_count, st.lost_count), (State::Established, 0, 2, 1));
        // The backoff timer that was armed is gone: no StartCase later.
        assert!(h.advance_to(h.now + 200_000).is_empty());
        // A report of an unknown subscription while lost does not revive.
        h.advance_to(254_000 + 253_000);
        assert_eq!(h.sub.state(), State::Lost);
        assert!(h.send(Event::Report { subscription_id: 99 }).is_empty());
    }

    #[test]
    fn negotiated_interval_drives_liveness() {
        let mut h = Harness::new();
        h.send(Event::Start);
        h.send(Event::CaseEstablished);
        let acts = h.send(Event::SubscribeEstablished { subscription_id: 5, max_interval_s: 300 });
        assert_eq!(acts, [Action::StoreEstablished { max_interval_s: 300 }, Action::ArmTimer { token: h.sub.token, after_ms: 373_000 }]);
        // A device that returns 0 gets the requested ceiling.
        let mut h = Harness::new();
        h.send(Event::Start);
        h.send(Event::CaseEstablished);
        let acts = h.send(Event::SubscribeEstablished { subscription_id: 5, max_interval_s: 0 });
        assert_eq!(acts[0], Action::StoreEstablished { max_interval_s: 180 });
    }

    #[test]
    fn stop_returns_to_idle_from_anywhere() {
        for setup in 0..3 {
            let mut h = Harness::new();
            h.send(Event::Start);
            if setup >= 1 {
                h.subscribe(7, 180);
            }
            if setup >= 2 {
                h.advance_to(253_000);
            }
            assert_eq!(h.send(Event::Stop), [Action::DropSession, Action::CancelTimer]);
            assert_eq!(h.timer, None);
            let st = h.sub.status(h.now);
            assert_eq!((st.state, st.subscription_id, st.retries), (State::Idle, None, 0));
            // Start again from scratch.
            assert_eq!(h.send(Event::Start)[0], Action::StartCase);
        }
    }

    #[test]
    fn backoff_caps_and_jitter_bounds() {
        let c = Config::DEFAULT;
        let caps: Vec<u64> = (0..9).map(|r| c.backoff_cap(r)).collect();
        assert_eq!(caps, [5_000, 10_000, 20_000, 40_000, 80_000, 160_000, 300_000, 300_000, 300_000]);
        assert_eq!(c.backoff_cap(u32::MAX), 300_000);
        for r in [0, 3, 6, 100] {
            let cap = c.backoff_cap(r);
            assert_eq!(c.backoff_delay(r, 0), cap / 2);
            assert_eq!(c.backoff_delay(r, u32::MAX), cap - 1);
            assert!((cap / 2..cap).contains(&c.backoff_delay(r, 0x8000_0000)));
        }
        // A closure is a random source too.
        let mut n = 0u32;
        let mut rng = || {
            n = n.wrapping_add(0x9e37_79b9);
            n
        };
        let mut sub = Subscription::default();
        sub.handle(0, Event::Start, &mut rng);
        let acts = sub.handle(1, Event::CaseFailed, &mut rng);
        assert!(matches!(acts.as_slice(), [Action::ArmTimer { after_ms: 2_500..5_000, .. }]));
    }

    #[test]
    fn jitter_spreads_over_the_window() {
        let c = Config::DEFAULT;
        let mut rng = Xorshift(42);
        let (mut lo, mut hi) = (u64::MAX, 0);
        for _ in 0..10_000 {
            let d = c.backoff_delay(6, rng.next_u32());
            lo = lo.min(d);
            hi = hi.max(d);
        }
        assert!(lo < 151_000 && hi > 299_000, "{lo}..{hi}");
    }

    #[test]
    fn soak_never_exceeds_capacity_nor_gives_up() {
        // A long random walk through every event: no panic (debug_assert on capacity),
        // never stuck without a timer outside Idle.
        let mut h = Harness::new();
        let mut rng = Xorshift(7);
        h.send(Event::Start);
        for _ in 0..50_000 {
            let r = rng.next_u32();
            h.now += (r % 20_000) as u64;
            let id = (r >> 8) % 3;
            let e = match (r >> 16) % 8 {
                0 => Event::CaseEstablished,
                1 => Event::CaseFailed,
                2 => Event::SubscribeEstablished { subscription_id: id, max_interval_s: 180 },
                3 => Event::SubscribeFailed,
                4 | 5 => Event::Report { subscription_id: id },
                _ => Event::TimerFired { token: h.timer.map_or(0, |t| t.0) },
            };
            h.send(e);
            assert!(h.sub.state() == State::Idle || h.timer.is_some(), "{:?} without a timer", h.sub.state());
        }
        assert!(h.sub.status(h.now).established_count > 0);
    }
}
