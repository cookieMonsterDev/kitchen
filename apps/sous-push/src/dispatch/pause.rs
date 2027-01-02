//! Pauses a target that fails, so that an outage does not cost a request for each message. After a
//! pause, one delivery finds out whether the target works again.

use std::time::Duration;

use tokio::time::Instant;

use super::clock::Time;
use crate::{
    model::{Millis, millis},
    providers::Backoff,
    reason::Reason,
};

/// Answers are counted for this time, and then again from zero.
const WINDOW: Duration = Duration::from_secs(10);

/// A target with fewer answers is not paused, because they say too little.
const MIN_ANSWERS: u32 = 20;

/// The same for an unknown push server, which has fewer requests at a time. When it never answers, each of
/// them only ends after half a minute.
const MIN_ANSWERS_OF_STRANGER: u32 = 10;

/// As long as the pace is not known, those that wait for it come back every few seconds.
const MIN_ANSWERS_FOR_PACE: u32 = MIN_ANSWERS_OF_STRANGER;

/// A target can be much slower at the start, after a quiet time and after a pause than a moment later. Its
/// pace says little until it had work for this time.
const WARM_UP: Duration = Duration::from_secs(3);

/// The pauses of a target that does not work.
const TROUBLE: PauseLength = PauseLength {
    wait: Backoff::doubling(Duration::from_secs(5)),
    limit: Duration::from_mins(5),
};

/// The pauses of a target that refuses the credentials.
pub const REFUSED: PauseLength = PauseLength {
    wait: Backoff::doubling(Duration::from_mins(1)),
    limit: Duration::from_mins(15),
};

#[derive(Clone, Copy)]
pub struct PauseLength {
    pub wait: Backoff,
    pub limit: Duration,
}

/// Whether a target takes messages.
#[derive(Debug, PartialEq, Eq)]
pub enum Allowance {
    All,
    /// Only one, which shows whether the target works again.
    One,
    /// None until its answer is there.
    AfterAnswer,
    /// None until the end of the pause.
    At(Instant),
}

pub struct Health {
    /// With fewer answers, the target is not paused.
    min_answers: u32,
    pause: Option<Pause>,
    probe_generation: u64,
    window: Window,
    /// Since when the target has work whose time is not counted yet.
    busy_since: Option<Instant>,
    /// How long it had work since the last quiet time or pause.
    worked: Duration,
    /// When it had nothing to do any more.
    idle_since: Instant,
}

struct Pause {
    reason: Reason,
    until: Time,
    /// How many followed each other without an answer that shows that the target works.
    times: u32,
    /// Generation of the single in-flight probe, if one is currently out.
    probing: Option<u64>,
}

struct Window {
    began_at: Instant,
    answers: u32,
    troubles: u32,
    /// How long the target had work.
    busy: Duration,
    /// The time for one answer in the window before.
    previous_pace: Option<Duration>,
}

impl Window {
    fn new(now: Instant) -> Self {
        Self {
            began_at: now,
            answers: 0,
            troubles: 0,
            busy: Duration::ZERO,
            previous_pace: None,
        }
    }

    fn pace(&self) -> Option<Duration> {
        (self.answers >= MIN_ANSWERS_FOR_PACE).then(|| self.busy / self.answers)
    }
}

impl Health {
    pub fn new(now: Instant) -> Self {
        Self {
            min_answers: MIN_ANSWERS,
            pause: None,
            probe_generation: 0,
            window: Window::new(now),
            busy_since: None,
            worked: Duration::ZERO,
            idle_since: now,
        }
    }

    /// The health of an unknown push server.
    pub fn of_stranger(now: Instant) -> Self {
        Self {
            min_answers: MIN_ANSWERS_OF_STRANGER,
            ..Self::new(now)
        }
    }

    /// The target has something to do from now on.
    pub fn begin_work(&mut self, now: Instant) {
        if self.busy_since.is_some() {
            return;
        }
        let is_quiet_time = now.duration_since(self.idle_since) >= WINDOW;
        if is_quiet_time {
            self.worked = Duration::ZERO;
        }
        self.busy_since = Some(now);
    }

    /// Nothing is left to do.
    pub fn end_work(&mut self, now: Instant) {
        self.count_work(now);
        if self.busy_since.take().is_some() {
            self.idle_since = now;
        }
    }

    fn count_work(&mut self, now: Instant) {
        if let Some(since) = &mut self.busy_since {
            let worked = now.duration_since(*since);
            self.window.busy += worked;
            self.worked += worked;
            *since = now;
        }
    }

    /// The end of the current pause, and its reason.
    pub fn paused(&self, now: Instant) -> Option<(Time, Reason)> {
        let pause = self.pause.as_ref()?;
        (now < pause.until.instant).then_some((pause.until, pause.reason))
    }

    /// Why the target takes nothing, or only one message.
    pub fn problem(&self) -> Option<Reason> {
        self.pause.as_ref().map(|pause| pause.reason)
    }

    pub fn allowance(&self, now: Instant) -> Allowance {
        match &self.pause {
            None => Allowance::All,
            Some(pause) if now < pause.until.instant => Allowance::At(pause.until.instant),
            Some(pause) if pause.probing.is_some() => Allowance::AfterAnswer,
            Some(_) => Allowance::One,
        }
    }

    /// A message went out while only one was allowed. Returns its probe generation.
    pub fn probe(&mut self) -> u64 {
        self.probe_generation += 1;
        let generation = self.probe_generation;
        if let Some(pause) = &mut self.pause {
            pause.probing = Some(generation);
        }
        generation
    }

    /// Notes that the probe with `generation` has come back. Late pre-pause responses carry no
    /// generation and therefore cannot clear an active probe.
    pub fn end_probe(&mut self, generation: u64) {
        if let Some(pause) = &mut self.pause
            && pause.probing == Some(generation)
        {
            pause.probing = None;
        }
    }

    /// Counts the answers of some requests. The first of `works` that went out after the pause ends
    /// it.
    pub fn answered(&mut self, answers: u32, works: Option<Instant>, now: Instant) {
        if now.duration_since(self.window.began_at) >= WINDOW {
            self.window = Window {
                previous_pace: self.window.pace(),
                ..Window::new(now)
            };
        }
        self.count_work(now);
        self.window.answers += answers;
        if let Some(pause) = &mut self.pause
            && works.is_some_and(|sent_at| sent_at >= pause.until.instant)
        {
            self.end();
            self.window = Window::new(now);
            self.worked = Duration::ZERO;
        }
    }

    /// Ends the pause, because its reason is gone.
    pub fn end(&mut self) {
        self.pause = None;
    }

    /// Counts a request that failed because the target does not work, after [`Self::answered`]. Pauses
    /// the target when most of them do.
    pub fn failed(&mut self, reason: Reason, sent_at: Instant, now: Time) {
        self.window.troubles += 1;
        let window = &self.window;
        let is_failing = match &self.pause {
            // The requests from before it tell nothing new.
            Some(pause) => sent_at >= pause.until.instant,
            None => window.answers >= self.min_answers && window.troubles > window.answers / 2,
        };
        if is_failing {
            self.begin(reason, TROUBLE, sent_at, now);
        }
    }

    /// Pauses the target because of a request that went out at `sent_at`, and returns when the next one
    /// can go. Those from before a pause do not make it count as failed again.
    pub fn begin(
        &mut self,
        reason: Reason,
        length: PauseLength,
        sent_at: Instant,
        now: Time,
    ) -> Millis {
        let previous = self.pause.as_ref();
        let is_from_before = previous.is_some_and(|pause| sent_at < pause.until.instant);
        let times = previous.map_or(0, |pause| pause.times) + u32::from(!is_from_before);
        let wait = length.wait.after(times).min(length.limit);
        // A provider can ask for more than the limit.
        let wait = wait.max(length.wait.at_least.unwrap_or_default());
        let until = Time {
            instant: now.instant + wait,
            millis: now.millis + millis(wait),
        };
        match &mut self.pause {
            Some(pause) if is_from_before && pause.until.instant >= until.instant => {}
            // Many answers with the same problem must not make it longer and longer.
            Some(pause)
                if is_from_before && pause.reason == reason && length.wait.at_least.is_none() => {}
            pause => {
                *pause = Some(Pause {
                    reason,
                    until,
                    times,
                    probing: None,
                });
            }
        }
        // An answer can come so late that the pause is over.
        let end = self.pause.as_ref().map_or(until, |pause| pause.until);
        end.millis.max(now.millis)
    }

    /// Pauses the target until a time that somebody else chose, or until the end of the current pause when
    /// that is later.
    pub fn begin_until(&mut self, reason: Reason, until: Instant, now: Time) {
        if self.paused(until).is_some() {
            return;
        }
        self.pause = Some(Pause {
            reason,
            until: Time {
                instant: until,
                millis: now.millis_at(until),
            },
            times: self.pause.as_ref().map_or(0, |pause| pause.times),
            probing: None,
        });
    }

    /// About the time that the target needs for one message, if it answered enough lately. The time
    /// without work does not count, or a target would look slow after a quiet time.
    pub fn pace(&self) -> Option<Duration> {
        self.window.pace().or(self.window.previous_pace)
    }

    /// Whether the target had work for long enough to trust that it is as slow as its pace says.
    pub fn is_warm(&self) -> bool {
        self.worked >= WARM_UP
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::advance;

    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    fn seconds_left(health: &Health) -> f64 {
        let now = Time::now();
        let until = health
            .paused(now.instant)
            .map_or(now, |(until, _)| until)
            .millis;
        (until - now.millis) as f64 / 1000.0
    }

    fn fail(health: &mut Health, count: u32) {
        let now = Time::now();
        health.answered(count, None, now.instant);
        for _ in 0..count {
            health.failed(Reason::NoAnswer, now.instant, now);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pauses_a_target_when_most_requests_fail() {
        let mut health = Health::new(Instant::now());
        let now = Instant::now();
        fail(&mut health, 19);
        assert_eq!(health.allowance(now), Allowance::All);
        health.answered(20, Some(now), now);
        fail(&mut health, 1);
        assert_eq!(health.allowance(now), Allowance::All);
        fail(&mut health, 1);
        assert!(matches!(health.allowance(now), Allowance::At(_)));
        assert_eq!(health.paused(now).unwrap().1, Reason::NoAnswer);
        assert!((5.0..=6.0).contains(&seconds_left(&health)));
    }

    #[tokio::test(start_paused = true)]
    async fn forgets_failures_after_a_while() {
        let mut health = Health::new(Instant::now());
        fail(&mut health, 19);
        advance(WINDOW).await;
        fail(&mut health, 19);
        assert_eq!(health.allowance(Instant::now()), Allowance::All);
    }

    #[tokio::test(start_paused = true)]
    async fn one_message_finds_out_whether_the_target_works() {
        let mut health = Health::new(Instant::now());
        for expected in [5.0, 10.0, 20.0, 40.0, 80.0, 160.0, 300.0, 300.0] {
            let count = if expected == 5.0 { 20 } else { 1 };
            fail(&mut health, count);
            let left = seconds_left(&health);
            assert!((0.99..=1.21).contains(&(left / expected)), "{left}");
            advance(SECOND * 330).await;
            assert_eq!(health.allowance(Instant::now()), Allowance::One);
            health.probe();
            assert_eq!(health.allowance(Instant::now()), Allowance::AfterAnswer);
        }
        health.answered(1, Some(Instant::now()), Instant::now());
        assert_eq!(health.allowance(Instant::now()), Allowance::All);
        fail(&mut health, 19);
        assert_eq!(health.allowance(Instant::now()), Allowance::All);
    }

    #[tokio::test(start_paused = true)]
    async fn answers_to_older_requests_say_nothing_about_a_pause() {
        let mut health = Health::new(Instant::now());
        let before = Instant::now();
        let first = health.begin(Reason::CredentialsRefused, REFUSED, before, Time::now());
        advance(SECOND).await;
        let again = health.begin(Reason::CredentialsRefused, REFUSED, before, Time::now());
        assert_eq!(first, again);
        health.answered(1, Some(before), Instant::now());
        assert!(health.paused(Instant::now()).is_some());
        advance(SECOND * 72).await;
        health.answered(1, Some(before), Instant::now());
        assert_eq!(health.allowance(Instant::now()), Allowance::One);
        let now = Time::now();
        let late = health.begin(Reason::CredentialsRefused, REFUSED, before, now);
        assert_eq!(late, now.millis);
        health.begin(
            Reason::CredentialsRefused,
            REFUSED,
            Instant::now(),
            Time::now(),
        );
        assert!((119.0..=145.0).contains(&seconds_left(&health)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_provider_can_ask_for_a_longer_pause() {
        let asked = |seconds| PauseLength {
            wait: Backoff {
                at_least: Some(SECOND * seconds),
                ..Backoff::doubling(SECOND)
            },
            limit: SECOND * 60,
        };
        let mut health = Health::new(Instant::now());
        let now = Time::now();
        health.begin(Reason::ProviderThrottled, asked(120), now.instant, now);
        assert_eq!(seconds_left(&health), 120.0);
        health.begin(Reason::ProviderThrottled, asked(30), now.instant, now);
        assert_eq!(seconds_left(&health), 120.0);
        health.begin(Reason::ProviderThrottled, asked(200), now.instant, now);
        assert_eq!(seconds_left(&health), 200.0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_shorter_pause_does_not_end_a_longer_one() {
        let minute = |at_least| PauseLength {
            wait: Backoff {
                at_least,
                ..Backoff::doubling(SECOND * 60)
            },
            limit: Duration::MAX,
        };
        let mut health = Health::new(Instant::now());
        let now = Time::now();
        let two_minutes = minute(Some(SECOND * 120));
        health.begin(Reason::ProviderThrottled, two_minutes, now.instant, now);
        health.begin_until(Reason::ProviderUnreachable, now.instant + SECOND, now);
        assert_eq!(seconds_left(&health), 120.0);
        assert_eq!(health.problem(), Some(Reason::ProviderThrottled));
        let later = now.instant + SECOND * 130;
        health.begin_until(Reason::ProviderUnreachable, later, now);
        assert_eq!(seconds_left(&health), 130.0);

        // The provider asks for a minute, but names no time.
        let mut health = Health::new(now.instant);
        fail(&mut health, 20);
        assert!((5.0..=6.0).contains(&seconds_left(&health)));
        health.begin(Reason::ProviderThrottled, minute(None), now.instant, now);
        let left = seconds_left(&health);
        assert!((60.0..=72.0).contains(&left), "{left}");
        assert_eq!(health.problem(), Some(Reason::ProviderThrottled));
    }

    #[tokio::test(start_paused = true)]
    async fn failures_from_before_a_pause_do_not_make_it_longer() {
        let mut health = Health::new(Instant::now());
        let before = Instant::now();
        fail(&mut health, 20);
        advance(SECOND * 4).await;
        for reason in [Reason::NoAnswer, Reason::ProviderUnavailable] {
            health.answered(1, None, Instant::now());
            health.failed(reason, before, Time::now());
        }
        assert!(seconds_left(&health) <= 2.0);
    }

    #[tokio::test(start_paused = true)]
    async fn knows_how_fast_a_target_is() {
        let mut health = Health::new(Instant::now());
        assert_eq!(health.pace(), None);
        let pace = Some(SECOND / 100);
        for quiet in [0, 5, 30, 3] {
            advance(SECOND * quiet).await;
            health.begin_work(Instant::now());
            for answers in [30, 70] {
                advance(SECOND * answers / 100).await;
                health.answered(answers, None, Instant::now());
            }
            health.end_work(Instant::now());
            assert_eq!(health.pace(), pace);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn trusts_a_pace_after_some_seconds_of_work() {
        let mut health = Health::new(Instant::now());
        // A short time without work changes nothing, and neither does the next window.
        for (quiet, is_warm) in [(0, false), (9, false), (9, true), (9, true), (10, false)] {
            advance(SECOND * quiet).await;
            health.begin_work(Instant::now());
            advance(SECOND).await;
            health.answered(100, None, Instant::now());
            health.end_work(Instant::now());
            assert_eq!(health.is_warm(), is_warm);
        }
        health.begin_work(Instant::now());
        advance(SECOND * 2).await;
        health.answered(100, None, Instant::now());
        assert!(health.is_warm());
        let now = Time::now();
        let end = now.instant + SECOND;
        health.begin_until(Reason::ProviderUnreachable, end, now);
        advance(SECOND).await;
        health.answered(1, Some(Instant::now()), Instant::now());
        assert!(!health.is_warm(), "it starts again after a pause");
    }

    #[tokio::test(start_paused = true)]
    async fn late_pre_pause_responses_do_not_clear_active_probe() {
        let mut health = Health::new(Instant::now());
        let before = Instant::now();
        fail(&mut health, 20);
        advance(SECOND * 10).await;
        assert_eq!(health.allowance(Instant::now()), Allowance::One);
        let probe_gen = health.probe();
        assert_eq!(health.allowance(Instant::now()), Allowance::AfterAnswer);

        // Late responses sent before the pause must NOT allow a second concurrent probe.
        health.answered(1, Some(before), Instant::now());
        health.answered(1, None, Instant::now());
        assert_eq!(health.allowance(Instant::now()), Allowance::AfterAnswer);

        // Ending the actual probe (e.g., NotProcessed) re-allows a single probe.
        health.end_probe(probe_gen);
        assert_eq!(health.allowance(Instant::now()), Allowance::One);
    }
}
