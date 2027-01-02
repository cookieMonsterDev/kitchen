//! Rich notification validation and platform capability checks (Phase 3B).

use reqwest::Url;

use crate::{
    api::error::ApiError,
    message::{Action, Content, Device},
    model::{Platform, ProviderKind},
};

/// Maximum URL length in bytes for `image` and action `link`.
pub const MAX_IMAGE_BYTES: usize = 2000;
pub const MAX_ACTION_LINK_BYTES: usize = 2000;

/// Maximum number of interactive action buttons per message.
pub const MAX_ACTIONS: usize = 3;

/// Maximum lengths for action button identifiers, titles and sound names.
pub const MAX_ACTION_ID_BYTES: usize = 64;
pub const MAX_ACTION_TITLE_BYTES: usize = 128;
pub const MAX_SOUND_BYTES: usize = 128;

/// Unvalidated action button from a message or campaign request.
pub struct ActionInput<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub link: Option<&'a str>,
}

/// Unvalidated rich and silent fields from a message or campaign request.
pub struct RichInput<'a> {
    pub image: Option<&'a str>,
    pub actions: Option<&'a [ActionInput<'a>]>,
    pub sound: Option<&'a str>,
    pub badge: Option<u32>,
    pub silent: bool,
    /// True when `title`, `subtitle`, `text` or `template` is present.
    pub has_visible_text: bool,
}

/// Validated rich notification fields ready to merge into [`crate::message::Extras`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckedRich {
    pub image: Option<Box<str>>,
    pub actions: Vec<Action>,
    pub sound: Option<Box<str>>,
    pub badge: Option<u32>,
    pub is_silent: bool,
}

impl CheckedRich {
    /// True when no rich or silent field was set, so plain messages allocate no `Extras`.
    pub fn is_empty(&self) -> bool {
        self.image.is_none()
            && self.actions.is_empty()
            && self.sound.is_none()
            && self.badge.is_none()
            && !self.is_silent
    }
}

/// Validates `image`, `actions`, `sound`, `badge` and `silent` fields.
pub fn check(input: RichInput<'_>) -> Result<CheckedRich, ApiError> {
    if input.silent {
        let has_actions = input.actions.is_some_and(|actions| !actions.is_empty());
        if input.has_visible_text
            || input.image.is_some()
            || has_actions
            || input.sound.is_some()
            || input.badge.is_some()
        {
            return Err(ApiError::invalid_request(
                "a silent message cannot have title, subtitle, text, template, image, actions, \
                 sound or badge",
            ));
        }
        return Ok(CheckedRich {
            is_silent: true,
            ..CheckedRich::default()
        });
    }

    let image = input.image.map(check_image).transpose()?;
    let actions = match input.actions {
        Some(list) => check_actions(list)?,
        None => Vec::new(),
    };
    let sound = input.sound.map(check_sound).transpose()?;
    Ok(CheckedRich {
        image,
        actions,
        sound,
        badge: input.badge,
        is_silent: false,
    })
}

/// Rule 13 (`is_supported`): whether a provider can deliver this content.
///
/// Browsers and KaiOS require a visible notification (`userVisibleOnly: true`), so silent updates
/// are not supported on Web Push.
pub fn is_supported(content: &Content, provider: Option<ProviderKind>) -> bool {
    !(content.is_silent() && provider == Some(ProviderKind::WebPush))
}

/// Rule 13 (`is_supported`) with full device and encryption context: handles Live Activities,
/// silent updates and Windows WNS toasts, none of which can be end-to-end encrypted.
pub fn is_supported_for(content: &Content, device: &Device, encryption_required: bool) -> bool {
    let provider = device.provider();
    if let Some(activity) = content
        .extras
        .as_deref()
        .and_then(|extras| extras.activity.as_ref())
    {
        if encryption_required {
            return false;
        }
        let is_broadcast =
            activity.event != crate::message::ActivityEvent::Start && activity.channel.is_some();
        return match provider {
            Some(ProviderKind::Apns) => true,
            Some(ProviderKind::Fcm) if !is_broadcast => {
                matches!(device.platform, Platform::Ios | Platform::Macos)
            }
            _ => false,
        };
    }
    if content.is_silent() && encryption_required {
        return false;
    }
    if provider == Some(ProviderKind::Wns)
        && !content.is_silent()
        && !content.is_backend_sealed()
        && encryption_required
    {
        return false;
    }
    is_supported(content, provider)
}

fn check_image(url: &str) -> Result<Box<str>, ApiError> {
    check_bounded("image", url, MAX_IMAGE_BYTES)?;
    let parsed =
        Url::parse(url).map_err(|_| ApiError::invalid_request("image must be an HTTPS URL"))?;
    if parsed.scheme() != "https"
        || !parsed.has_host()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return Err(ApiError::invalid_request("image must be an HTTPS URL"));
    }
    Ok(url.into())
}

fn check_actions(list: &[ActionInput<'_>]) -> Result<Vec<Action>, ApiError> {
    if list.len() > MAX_ACTIONS {
        return Err(ApiError::invalid_request(format!(
            "actions can have at most {MAX_ACTIONS} entries"
        )));
    }
    let mut checked = Vec::with_capacity(list.len());
    for action in list {
        check_bounded("actions.id", action.id, MAX_ACTION_ID_BYTES)?;
        if action.id.trim().is_empty() {
            return Err(ApiError::invalid_request("actions.id must not be blank"));
        }
        if checked.iter().any(|other: &Action| &*other.id == action.id) {
            return Err(ApiError::invalid_request("actions has a duplicate id"));
        }
        check_bounded("actions.title", action.title, MAX_ACTION_TITLE_BYTES)?;
        if action.title.trim().is_empty() {
            return Err(ApiError::invalid_request("actions.title must not be blank"));
        }
        let link = action
            .link
            .map(|link| {
                check_bounded("actions.link", link, MAX_ACTION_LINK_BYTES)?;
                if Url::parse(link).is_err() {
                    return Err(ApiError::invalid_request(
                        "actions.link must be a complete URL",
                    ));
                }
                Ok::<Box<str>, ApiError>(link.into())
            })
            .transpose()?;
        checked.push(Action {
            id: action.id.into(),
            title: action.title.into(),
            link,
        });
    }
    Ok(checked)
}

fn check_sound(sound: &str) -> Result<Box<str>, ApiError> {
    check_bounded("sound", sound, MAX_SOUND_BYTES)?;
    if sound.trim().is_empty() {
        return Err(ApiError::invalid_request("sound must not be blank"));
    }
    Ok(sound.into())
}

fn check_bounded(field: &str, text: &str, max_bytes: usize) -> Result<(), ApiError> {
    if text.is_empty() || text.len() > max_bytes {
        return Err(ApiError::invalid_request(format!(
            "{field} must have 1 to {max_bytes} bytes"
        )));
    }
    if text.as_bytes().contains(&0) {
        return Err(ApiError::invalid_request(format!(
            "{field} must not have U+0000"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Extras;

    fn plain_input<'a>() -> RichInput<'a> {
        RichInput {
            image: None,
            actions: None,
            sound: None,
            badge: None,
            silent: false,
            has_visible_text: true,
        }
    }

    #[test]
    fn validates_rich_fields_and_returns_empty_for_plain() {
        assert!(check(plain_input()).unwrap().is_empty());

        let actions = [
            ActionInput {
                id: "reply",
                title: "Reply",
                link: Some("https://shop.example/reply"),
            },
            ActionInput {
                id: "archive",
                title: "Archive",
                link: None,
            },
        ];
        let checked = check(RichInput {
            image: Some("https://cdn.shop.example/pic.png"),
            actions: Some(&actions),
            sound: Some("chime.caf"),
            badge: Some(3),
            silent: false,
            has_visible_text: true,
        })
        .unwrap();
        assert!(!checked.is_empty());
        assert_eq!(
            checked.image.as_deref(),
            Some("https://cdn.shop.example/pic.png")
        );
        assert_eq!(checked.actions.len(), 2);
        assert_eq!(checked.sound.as_deref(), Some("chime.caf"));
        assert_eq!(checked.badge, Some(3));
        assert!(!checked.is_silent);
    }

    #[test]
    fn rejects_invalid_image_urls() {
        for bad in [
            "",
            "http://shop.example/pic.png",
            "javascript:alert(1)",
            "data:image/png;base64,AAAA",
            "/relative.png",
            "https://user:pass@shop.example/pic.png",
            "https://shop.example/a\0b.png",
            &format!("https://shop.example/{}", "a".repeat(2000)),
        ] {
            let error = check(RichInput {
                image: Some(bad),
                ..plain_input()
            })
            .unwrap_err();
            assert_eq!(error.status(), 422, "{bad}");
        }
    }

    #[test]
    fn rejects_invalid_actions_and_sound() {
        let too_many = [
            ActionInput {
                id: "a",
                title: "A",
                link: None,
            },
            ActionInput {
                id: "b",
                title: "B",
                link: None,
            },
            ActionInput {
                id: "c",
                title: "C",
                link: None,
            },
            ActionInput {
                id: "d",
                title: "D",
                link: None,
            },
        ];
        assert_eq!(
            check(RichInput {
                actions: Some(&too_many),
                ..plain_input()
            })
            .unwrap_err()
            .status(),
            422
        );

        let dup = [
            ActionInput {
                id: "reply",
                title: "Reply",
                link: None,
            },
            ActionInput {
                id: "reply",
                title: "Reply 2",
                link: None,
            },
        ];
        assert_eq!(
            check(RichInput {
                actions: Some(&dup),
                ..plain_input()
            })
            .unwrap_err()
            .message(),
            "actions has a duplicate id"
        );

        let bad_link = [ActionInput {
            id: "open",
            title: "Open",
            link: Some("/not-complete"),
        }];
        assert_eq!(
            check(RichInput {
                actions: Some(&bad_link),
                ..plain_input()
            })
            .unwrap_err()
            .status(),
            422
        );

        for bad_sound in ["", "   ", "a\0b", &"s".repeat(129)] {
            assert_eq!(
                check(RichInput {
                    sound: Some(bad_sound),
                    ..plain_input()
                })
                .unwrap_err()
                .status(),
                422
            );
        }
    }

    #[test]
    fn silent_forbids_visible_fields_and_is_unsupported_on_web_push() {
        let silent = check(RichInput {
            silent: true,
            has_visible_text: false,
            ..plain_input()
        })
        .unwrap();
        assert!(silent.is_silent);

        // Any visible field with silent: true is rejected.
        for bad in [
            RichInput {
                silent: true,
                has_visible_text: true,
                ..plain_input()
            },
            RichInput {
                silent: true,
                has_visible_text: false,
                image: Some("https://shop.example/a.png"),
                ..plain_input()
            },
            RichInput {
                silent: true,
                has_visible_text: false,
                sound: Some("default"),
                ..plain_input()
            },
            RichInput {
                silent: true,
                has_visible_text: false,
                badge: Some(1),
                ..plain_input()
            },
        ] {
            assert_eq!(check(bad).unwrap_err().status(), 422);
        }

        let silent_content = Content {
            extras: Some(Box::new(Extras {
                is_silent: true,
                ..Extras::default()
            })),
            ..Content::default()
        };
        assert!(is_supported(&silent_content, Some(ProviderKind::Apns)));
        assert!(is_supported(&silent_content, Some(ProviderKind::Fcm)));
        assert!(!is_supported(&silent_content, Some(ProviderKind::WebPush)));
        assert!(is_supported(
            &Content::default(),
            Some(ProviderKind::WebPush)
        ));
    }
}
