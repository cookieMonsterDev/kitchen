//! Problems of a target that a person has to solve, found by counting its answers.

use std::collections::VecDeque;

use crate::{model::Millis, reason::Reason};

const MINUTE: Millis = 60_000;

/// The minutes that a window counts.
const WINDOW: Millis = 10 * MINUTE;

/// How long a provider may be out of reach before it is a problem for a person.
const UNREACHABLE_TIME: Millis = 5 * MINUTE;

/// A lasting problem is told again after this time.
const REPEAT_INTERVAL: Millis = MINUTE;

/// A problem without a new case for this time is over.
const FORGET_TIME: Millis = 60 * MINUTE;

/// The answers of one target in the last 10 minutes. The dispatcher has one for each target.
#[derive(Debug, Default)]
pub struct AlertWindow {
    /// The answers of each minute, with its start.
    minutes: VecDeque<(Millis, AnswerCounts)>,
    alerts: Vec<Alert>,
    /// The first and the last pause of the current time without a connection.
    unreachable: Option<(Millis, Millis)>,
}

#[derive(Debug)]
struct Alert {
    reason: Reason,
    raised_at: Millis,
    last_case_at: Millis,
    /// Cases since it was raised last.
    cases: u32,
}

/// What the owner of the app has to hear.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlertChange {
    /// A new problem, or once a minute one that lasts, with the cases since the last time.
    Raised { reason: Reason, count: u32 },
    /// It accepted a message again, or nothing happened for an hour.
    Recovered { reason: Reason },
}

impl AlertWindow {
    /// Counts the deliveries of one batch of results.
    pub fn record(&mut self, answers: &AnswerCounts, now: Millis) -> Vec<AlertChange> {
        self.count(answers, now);
        if answers.total() > 0 {
            self.unreachable = None;
        }
        let window = self.sum();
        let mut problems = Vec::new();
        if window.has_many_invalid() {
            problems.push((
                Reason::ManyInvalidAddresses,
                answers.invalid,
                window.invalid,
            ));
        }
        if window.has_many_gone() {
            problems.push((Reason::ManyDevicesGone, answers.gone, window.gone));
        }
        let mut changes = Vec::new();
        for &(reason, new_cases, all_cases) in &problems {
            if new_cases > 0 {
                let is_known = self.alerts.iter().any(|alert| alert.reason == reason);
                let cases = if is_known { new_cases } else { all_cases };
                changes.extend(self.add_cases(reason, cases, now));
            }
        }
        if answers.accepted > 0 {
            // Wrong answers between accepted ones are a problem as long as they are many.
            self.alerts.retain(|alert| {
                let lasts = problems.iter().any(|(reason, ..)| *reason == alert.reason);
                if !lasts {
                    changes.push(AlertChange::Recovered {
                        reason: alert.reason,
                    });
                }
                lasts
            });
        }
        changes
    }

    /// Counts a pause for a reason such as refused credentials, or a provider that cannot be reached.
    pub fn record_pause(&mut self, reason: Reason, now: Millis) -> Option<AlertChange> {
        match reason {
            Reason::CredentialsRefused | Reason::TopicRefused | Reason::DomainBlocked => {
                self.add_cases(reason, 1, now)
            }
            Reason::ProviderUnreachable => {
                // Without work nobody connects, so an old failure says nothing about the time since.
                let current = self.unreachable;
                let current = current.filter(|(_, last)| now - last < UNREACHABLE_TIME);
                let began_at = current.map_or(now, |(first, _)| first);
                self.unreachable = Some((began_at, now));
                let lasts = now - began_at >= UNREACHABLE_TIME;
                lasts.then(|| self.add_cases(reason, 1, now)).flatten()
            }
            _ => None,
        }
    }

    /// Ends the alerts that are over. Called now and then, because a target without work has no
    /// answers.
    pub fn check(&mut self, now: Millis) -> Vec<AlertChange> {
        let mut changes = Vec::new();
        self.alerts.retain_mut(|alert| {
            changes.extend(alert.repeat(now));
            let lasts = now - alert.last_case_at < FORGET_TIME;
            if !lasts {
                changes.push(AlertChange::Recovered {
                    reason: alert.reason,
                });
            }
            lasts
        });
        changes
    }

    fn count(&mut self, answers: &AnswerCounts, now: Millis) {
        let minute = now - now % MINUTE;
        match self.minutes.back_mut() {
            Some((start, counts)) if *start == minute => counts.add(answers),
            _ => self.minutes.push_back((minute, *answers)),
        }
        self.minutes
            .retain(|(start, _)| (now - WINDOW..=now).contains(start));
    }

    fn sum(&self) -> AnswerCounts {
        let mut sum = AnswerCounts::default();
        for (_, counts) in &self.minutes {
            sum.add(counts);
        }
        sum
    }

    fn add_cases(&mut self, reason: Reason, cases: u32, now: Millis) -> Option<AlertChange> {
        let known = self.alerts.iter_mut().find(|alert| alert.reason == reason);
        if let Some(alert) = known {
            alert.cases = alert.cases.saturating_add(cases);
            alert.last_case_at = now;
            return alert.repeat(now);
        }
        self.alerts.push(Alert {
            reason,
            raised_at: now,
            last_case_at: now,
            cases: 0,
        });
        Some(AlertChange::Raised {
            reason,
            count: cases,
        })
    }
}

impl Alert {
    /// Tells it again when there are new cases and the last time is long enough ago.
    fn repeat(&mut self, now: Millis) -> Option<AlertChange> {
        if self.cases == 0 || now - self.raised_at < REPEAT_INTERVAL {
            return None;
        }
        self.raised_at = now;
        Some(AlertChange::Raised {
            reason: self.reason,
            count: std::mem::take(&mut self.cases),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AnswerCounts {
    pub accepted: u32,
    /// Those with `counts_as_invalid`.
    pub invalid: u32,
    pub gone: u32,
    pub others: u32,
}

impl AnswerCounts {
    fn total(&self) -> u64 {
        let counts = [self.accepted, self.invalid, self.gone, self.others];
        counts.into_iter().map(u64::from).sum()
    }

    pub fn add(&mut self, other: &Self) {
        self.accepted = self.accepted.saturating_add(other.accepted);
        self.invalid = self.invalid.saturating_add(other.invalid);
        self.gone = self.gone.saturating_add(other.gone);
        self.others = self.others.saturating_add(other.others);
    }

    /// At least 50, and 20% of all answers.
    fn has_many_invalid(&self) -> bool {
        self.invalid >= 50 && u64::from(self.invalid) * 5 >= self.total()
    }

    /// At least 30% of 200 answers or more.
    fn has_many_gone(&self) -> bool {
        let total = self.total();
        total >= 200 && u64::from(self.gone) * 10 >= total * 3
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Millis = 1_798_761_600_000;

    fn accepted(accepted: u32) -> AnswerCounts {
        AnswerCounts {
            accepted,
            ..AnswerCounts::default()
        }
    }

    fn invalid(invalid: u32, accepted: u32) -> AnswerCounts {
        AnswerCounts {
            invalid,
            accepted,
            ..AnswerCounts::default()
        }
    }

    fn gone(gone: u32, accepted: u32) -> AnswerCounts {
        AnswerCounts {
            gone,
            accepted,
            ..AnswerCounts::default()
        }
    }

    fn raised(reason: Reason, count: u32) -> AlertChange {
        AlertChange::Raised { reason, count }
    }

    fn recovered(reason: Reason) -> AlertChange {
        AlertChange::Recovered { reason }
    }

    #[test]
    fn many_invalid_addresses_are_50_and_a_fifth() {
        let first = |answers| AlertWindow::default().record(&answers, NOW);
        let alert = [raised(Reason::ManyInvalidAddresses, 50)];
        assert_eq!(first(invalid(50, 200)), alert);
        assert_eq!(first(invalid(50, 201)), []);
        assert_eq!(first(invalid(49, 0)), []);
        let others = AnswerCounts {
            others: 201,
            ..invalid(50, 0)
        };
        assert_eq!(first(others), []);
    }

    #[test]
    fn many_devices_gone_are_30_percent_of_200() {
        let first = |answers| AlertWindow::default().record(&answers, NOW);
        let alert = [raised(Reason::ManyDevicesGone, 60)];
        assert_eq!(first(gone(60, 140)), alert);
        assert_eq!(first(gone(60, 141)), []);
        assert_eq!(first(gone(199, 0)), []);
    }

    #[test]
    fn counts_the_last_ten_minutes() {
        let mut window = AlertWindow::default();
        assert_eq!(window.record(&invalid(25, 0), NOW), []);
        let next = window.record(&invalid(25, 0), NOW + 10 * MINUTE);
        assert_eq!(next, [raised(Reason::ManyInvalidAddresses, 50)]);

        let mut window = AlertWindow::default();
        assert_eq!(window.record(&invalid(25, 0), NOW), []);
        assert_eq!(window.record(&invalid(25, 0), NOW + 11 * MINUTE), []);
        assert_eq!(window.minutes.len(), 1);
    }

    #[test]
    fn a_problem_that_lasts_is_told_once_a_minute() {
        let mut window = AlertWindow::default();
        window.record(&invalid(50, 0), NOW);
        let mut told = Vec::new();
        for second in 1..=120 {
            told.extend(window.record(&invalid(3, 1), NOW + second * 1000));
        }
        assert_eq!(told, [raised(Reason::ManyInvalidAddresses, 180); 2]);
        window.record(&invalid(3, 1), NOW + 121_000);
        assert_eq!(window.check(NOW + 179_000), []);
        let rest = window.check(NOW + 180_000);
        assert_eq!(rest, [raised(Reason::ManyInvalidAddresses, 3)]);
        assert_eq!(window.check(NOW + 300_000), []);
    }

    /// Otherwise a target with 30% of wrong addresses would raise and end the alert with each batch.
    #[test]
    fn many_wrong_answers_are_over_when_they_are_few_again() {
        let mut window = AlertWindow::default();
        window.record(&invalid(50, 0), NOW);
        assert_eq!(window.record(&accepted(200), NOW + 1000), []);
        let over = window.record(&accepted(1), NOW + 2000);
        assert_eq!(over, [recovered(Reason::ManyInvalidAddresses)]);
        assert_eq!(window.record(&accepted(1), NOW + 3000), []);
    }

    #[test]
    fn a_refusal_is_told_at_once_and_ends_with_an_accepted_message() {
        for reason in [
            Reason::CredentialsRefused,
            Reason::TopicRefused,
            Reason::DomainBlocked,
        ] {
            let mut window = AlertWindow::default();
            assert_eq!(window.record_pause(reason, NOW), Some(raised(reason, 1)));
            assert_eq!(window.record_pause(reason, NOW + 30_000), None);
            let again = window.record_pause(reason, NOW + 60_000);
            assert_eq!(again, Some(raised(reason, 2)));
            let failed = AnswerCounts {
                others: 1,
                ..AnswerCounts::default()
            };
            assert_eq!(window.record(&failed, NOW + 61_000), []);
            let over = window.record(&accepted(1), NOW + 62_000);
            assert_eq!(over, [recovered(reason)]);
        }
    }

    #[test]
    fn a_provider_is_out_of_reach_for_5_minutes_before_it_is_told() {
        let reason = Reason::ProviderUnreachable;
        let mut window = AlertWindow::default();
        for minute in 0..5 {
            assert_eq!(window.record_pause(reason, NOW + minute * MINUTE), None);
        }
        let told = window.record_pause(reason, NOW + 5 * MINUTE);
        assert_eq!(told, Some(raised(reason, 1)));

        // An answer shows that it can be reached, and so does nothing for a target without work.
        for is_answered in [true, false] {
            let mut window = AlertWindow::default();
            window.record_pause(reason, NOW);
            if is_answered {
                window.record(&invalid(1, 0), NOW + 4 * MINUTE);
            }
            assert_eq!(window.record_pause(reason, NOW + 6 * MINUTE), None);
        }
    }

    #[test]
    fn other_pauses_are_no_alert() {
        let mut window = AlertWindow::default();
        for reason in [Reason::ProviderUnavailable, Reason::ProviderThrottled] {
            for minute in 0..20 {
                assert_eq!(window.record_pause(reason, NOW + minute * MINUTE), None);
            }
        }
    }

    #[test]
    fn a_problem_without_a_new_case_is_over_after_an_hour() {
        let mut window = AlertWindow::default();
        window.record_pause(Reason::TopicRefused, NOW);
        window.record_pause(Reason::CredentialsRefused, NOW + 30 * MINUTE);
        assert_eq!(window.check(NOW + 60 * MINUTE - 1), []);
        let over = window.check(NOW + 60 * MINUTE);
        assert_eq!(over, [recovered(Reason::TopicRefused)]);
        let over = window.check(NOW + 90 * MINUTE);
        assert_eq!(over, [recovered(Reason::CredentialsRefused)]);
        assert_eq!(window.check(NOW + 120 * MINUTE), []);
    }
}
