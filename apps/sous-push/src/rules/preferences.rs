//! Category preferences rule (Rule 6, Phase 3D).

use std::collections::BTreeMap;

use crate::{config::CategoryConfig, message::Message, store::UserRow};

/// Returns `true` when the message's category is turned off for this user and is not required.
///
/// Precedence for a message with a category:
/// 1. Required categories (`is_required == true`) are never off.
/// 2. An explicit user preference in `users.preferences` overrides the default.
/// 3. Otherwise, a configured category uses its `default_on` setting (unconfigured categories
///    default to on).
pub fn is_off(
    message: &Message,
    categories: &BTreeMap<Box<str>, CategoryConfig>,
    row: Option<&UserRow>,
) -> bool {
    let Some(category) = message.category.as_deref() else {
        return false;
    };
    if let Some(config) = categories.get(category) {
        if config.is_required {
            return false;
        }
        if let Some(&(is_on, _)) = row.and_then(|row| row.preferences.get(category)) {
            return !is_on;
        }
        return !config.default_on;
    }
    row.and_then(|row| row.preferences.get(category))
        .is_some_and(|&(is_on, _)| !is_on)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{APP, message, user};

    fn categories() -> BTreeMap<Box<str>, CategoryConfig> {
        BTreeMap::from([
            (
                "orders".into(),
                CategoryConfig {
                    name: Some("Orders".into()),
                    is_required: false,
                    default_on: true,
                },
            ),
            (
                "news".into(),
                CategoryConfig {
                    name: Some("News".into()),
                    is_required: false,
                    default_on: false,
                },
            ),
            (
                "security".into(),
                CategoryConfig {
                    name: Some("Security".into()),
                    is_required: true,
                    default_on: true,
                },
            ),
        ])
    }

    fn row(prefs: impl IntoIterator<Item = (&'static str, bool)>) -> UserRow {
        UserRow {
            app: APP.into(),
            user: "ann".into(),
            preferences: prefs
                .into_iter()
                .map(|(cat, on)| (cat.into(), (on, 1_798_538_400_000)))
                .collect(),
            online: None,
            status_at: None,
            online_until: None,
            clears: Vec::new(),
        }
    }

    fn msg(category: Option<&str>) -> Message {
        let mut m = message([user("ann")]);
        m.category = category.map(Into::into);
        m
    }

    #[test]
    fn no_category_is_never_off() {
        let cats = categories();
        assert!(!is_off(&msg(None), &cats, None));
        assert!(!is_off(&msg(None), &cats, Some(&row([("orders", false)]))));
    }

    #[test]
    fn respects_defaults_and_user_overrides() {
        let cats = categories();
        // Default on (`orders`) -> on until user turns it off.
        assert!(!is_off(&msg(Some("orders")), &cats, None));
        assert!(is_off(
            &msg(Some("orders")),
            &cats,
            Some(&row([("orders", false)]))
        ));
        assert!(!is_off(
            &msg(Some("orders")),
            &cats,
            Some(&row([("orders", true)]))
        ));

        // Default off (`news`) -> off until user turns it on.
        assert!(is_off(&msg(Some("news")), &cats, None));
        assert!(is_off(
            &msg(Some("news")),
            &cats,
            Some(&row([("orders", true)]))
        ));
        assert!(!is_off(
            &msg(Some("news")),
            &cats,
            Some(&row([("news", true)]))
        ));
    }

    #[test]
    fn required_category_cannot_be_turned_off_even_with_stale_row() {
        let cats = categories();
        assert!(!is_off(&msg(Some("security")), &cats, None));
        assert!(!is_off(
            &msg(Some("security")),
            &cats,
            Some(&row([("security", false)]))
        ));
    }

    #[test]
    fn unconfigured_categories_default_on_and_honor_stored_opt_out() {
        let empty = BTreeMap::new();
        assert!(!is_off(&msg(Some("promo")), &empty, None));
        assert!(is_off(
            &msg(Some("promo")),
            &empty,
            Some(&row([("promo", false)]))
        ));
        assert!(!is_off(
            &msg(Some("promo")),
            &empty,
            Some(&row([("promo", true)]))
        ));
    }
}
