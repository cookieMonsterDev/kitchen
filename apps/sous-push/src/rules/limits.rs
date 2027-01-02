//! Per-user frequency limits rule (Rule 10, Phase 3E).
//!
//! Each configured limit has a rolling window that starts at the user's first message (never
//! aligned to calendar days). Urgent messages always bypass frequency limits, and so do silent ones,
//! which nobody sees.

use super::UserCounters;
use crate::{
    config::{LimitConfig, LimitPeriod},
    message::Message,
    model::{Millis, Urgency},
};

const HOUR_MS: Millis = 3_600_000;
const DAY_MS: Millis = 24 * HOUR_MS;
const WEEK_MS: Millis = 7 * DAY_MS;

/// Duration of a [`LimitPeriod`] in milliseconds.
pub const fn period_ms(period: LimitPeriod) -> Millis {
    match period {
        LimitPeriod::Hour => HOUR_MS,
        LimitPeriod::Day => DAY_MS,
        LimitPeriod::Week => WEEK_MS,
    }
}

/// Counter key in `user_counters` for a configured limit.
pub fn counter_name(limit: &LimitConfig) -> Box<str> {
    format!("limit:{}", limit.name).into()
}

/// Returns every configured limit that applies to `message` (empty for urgent and silent messages).
pub fn matching_limits<'a>(
    message: &Message,
    limits: &'a [LimitConfig],
) -> impl Iterator<Item = &'a LimitConfig> {
    let is_free = message.urgency == Urgency::Urgent || message.content.is_silent();
    let category = message.category.as_deref();
    limits.iter().filter(move |limit| {
        !is_free
            && limit
                .category
                .as_deref()
                .is_none_or(|wanted| category == Some(wanted))
    })
}

/// Returns `true` when `message` exceeds any applicable frequency limit according to `counters`
/// (which hold the post-increment count for this message).
///
/// Urgent and silent messages always pass.
pub fn ask(
    message: &Message,
    limits: &[LimitConfig],
    counters: &UserCounters,
    now: Millis,
) -> bool {
    for limit in matching_limits(message, limits) {
        let key = counter_name(limit);
        let Some(counter) = counters.get(key.as_ref()) else {
            continue;
        };
        if now - counter.window_start < period_ms(limit.per) && counter.count > limit.messages.get()
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::*;
    use crate::{
        store::Counter,
        testing::{message, silent_message, user},
    };

    const NOW: Millis = 1_798_538_400_000;

    fn limit(name: &str, category: Option<&str>, messages: u32, per: LimitPeriod) -> LimitConfig {
        LimitConfig {
            name: name.into(),
            category: category.map(Into::into),
            messages: NonZeroU32::new(messages).unwrap(),
            per,
        }
    }

    fn counters(entries: impl IntoIterator<Item = (&'static str, Millis, u32)>) -> UserCounters {
        entries
            .into_iter()
            .map(|(name, window_start, count)| {
                (
                    Box::from(name),
                    Counter {
                        window_start,
                        count,
                        last_source: None,
                    },
                )
            })
            .collect()
    }

    #[test]
    fn enforces_category_and_global_limits_and_skips_urgent() {
        let limits = vec![
            limit("news_day", Some("news"), 2, LimitPeriod::Day),
            limit("all_hour", None, 5, LimitPeriod::Hour),
        ];

        let mut news = message([user("ann")]);
        news.category = Some("news".into());

        // Count <= limit passes; count > limit stops.
        assert!(!ask(
            &news,
            &limits,
            &counters([("limit:news_day", NOW, 2), ("limit:all_hour", NOW, 2)]),
            NOW + 1_000,
        ));
        assert!(ask(
            &news,
            &limits,
            &counters([("limit:news_day", NOW, 3), ("limit:all_hour", NOW, 3)]),
            NOW + 1_000,
        ));

        // Expired window does not block.
        assert!(!ask(
            &news,
            &limits,
            &counters([("limit:news_day", NOW - DAY_MS, 99)]),
            NOW,
        ));

        // Different category only checks the global limit.
        let mut orders = message([user("ann")]);
        orders.category = Some("orders".into());
        assert!(!ask(
            &orders,
            &limits,
            &counters([("limit:news_day", NOW, 99), ("limit:all_hour", NOW, 5)]),
            NOW + 1_000,
        ));
        assert!(ask(
            &orders,
            &limits,
            &counters([("limit:news_day", NOW, 99), ("limit:all_hour", NOW, 6)]),
            NOW + 1_000,
        ));

        // Urgent messages always bypass limits, and nobody sees a silent one.
        let mut urgent = message([user("ann")]);
        urgent.urgency = Urgency::Urgent;
        for mut free in [urgent, silent_message()] {
            free.category = Some("news".into());
            assert!(!ask(
                &free,
                &limits,
                &counters([("limit:news_day", NOW, 99), ("limit:all_hour", NOW, 99)]),
                NOW + 1_000,
            ));
        }
    }
}
