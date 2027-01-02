use std::sync::Arc;

use super::*;
use crate::{
    model::Urgency,
    reason::StoredReason,
    store::{Finished, MessageFilter, NewMessage, Page, Results},
    story::{Entry, Step},
    testing::{APP, ended, message, user, user_device},
};

const DAY: Millis = 86_400_000;

fn page<C>(limit: u32) -> Page<C> {
    Page { limit, after: None }
}

/// A message to Ann that was accepted at this time.
fn message_at(at: Millis) -> Message {
    Message {
        id: MessageId::first_at(at).nth(1),
        ..message([user("ann")])
    }
}

impl Setup {
    async fn list(&self, filter: &MessageFilter, page: Page<MessageId>) -> Vec<MessageId> {
        let found = self.store.messages(&APP.into(), filter, page).await;
        let messages = found.unwrap().messages.into_iter();
        messages.map(|message| message.id).collect()
    }
}

#[tokio::test]
async fn a_finished_message_shows_its_deliveries_in_pages() {
    let mut setup = Setup::new().await;
    let users = ["ann", "bob", "cid"];
    let sent = message(users.map(user));
    let failed = ended("bob", "", Status::Skipped, Some(Reason::NoDevice));
    let mut waited = accepted("ann", "tablet");
    waited.story.push(Entry::tried(5, 1));
    waited.tries = 2;
    let deliveries = [
        accepted("cid", "phone"),
        failed,
        waited,
        accepted("ann", "phone"),
    ];
    let finished_at = now();
    setup.finished(&sent, &deliveries, finished_at).await;

    let app = APP.into();
    let found = setup.store.message(&app, sent.id, page(3)).await.unwrap();
    let found = found.unwrap();
    assert_eq!(found.summary.id, sent.id);
    assert_eq!(found.summary.status, Status::Accepted);
    assert_eq!(found.summary.reason, None);
    assert_eq!(found.summary.recipients, 3);
    let counts = Counts {
        accepted: 3,
        failed: 0,
        stopped: 1,
    };
    assert_eq!(found.summary.counts, counts);
    assert_eq!(found.summary.finished_at, Some(finished_at));
    assert!(found.story.is_empty());
    let names = |deliveries: &[crate::store::DeliveryRecord]| {
        let names = deliveries.iter();
        let names = names.map(|one| format!("{} {:?}", one.user, one.device.as_deref()));
        names.collect::<Vec<_>>()
    };
    assert_eq!(
        names(&found.deliveries),
        [r#"ann Some("phone")"#, r#"ann Some("tablet")"#, "bob None"]
    );
    let [_, tablet, bob] = &found.deliveries[..] else {
        panic!("{found:?}");
    };
    assert_eq!((tablet.tries, tablet.took), (2, Some(50)));
    assert_eq!(tablet.finished_at, Some(deliveries[2].finished_at));
    assert_eq!(tablet.story, deliveries[2].story);
    assert_eq!((bob.status, bob.provider), (Status::Skipped, None));
    let no_device = StoredReason::from(Reason::NoDevice);
    assert_eq!(bob.reason, Some(no_device));

    let next = Page {
        limit: 3,
        after: found.next_deliveries,
    };
    let last = setup.store.message(&app, sent.id, next).await.unwrap();
    let last = last.unwrap();
    assert_eq!(names(&last.deliveries), [r#"cid Some("phone")"#]);
    assert_eq!(last.next_deliveries, None);

    let of_other_app = setup.store.message(&"bare".into(), sent.id, page(3)).await;
    assert!(of_other_app.unwrap().is_none());
    let unknown = setup.store.message(&app, MessageId::new(), page(3)).await;
    assert!(unknown.unwrap().is_none());
}

/// The list goes on after a page that has only such a message.
#[tokio::test]
async fn a_message_of_a_newer_version_hides_no_other_one() {
    let mut setup = Setup::new().await;
    let start = now() - 10;
    let sent: Vec<_> = (0..4).map(|age| message_at(start - age)).collect();
    for message in &sent {
        setup
            .finished(message, &[accepted("ann", "phone")], start)
            .await;
    }
    for hidden in &sent[1..3] {
        let query = sqlx::query("UPDATE messages SET status = 99 WHERE id = $1");
        let query = query.bind(hidden.id.0.to_vec());
        query.execute(&mut setup.connection).await.unwrap();
    }
    let mut found = Vec::new();
    let mut next = page(1);
    loop {
        let filter = MessageFilter::default();
        let list = setup.store.messages(&APP.into(), &filter, next).await;
        let list = list.unwrap();
        found.extend(list.messages.iter().map(|message| message.id));
        if list.next.is_none() {
            break;
        }
        next = Page {
            after: list.next,
            ..page(1)
        };
    }
    assert_eq!(found, [sent[0].id, sent[3].id]);
}

#[tokio::test]
async fn an_open_message_tells_what_it_waits_for() {
    let mut setup = Setup::new().await;
    let app = APP.into();
    let node = setup.store.lease().node();
    let mut sent = message(["ann", "bob"].map(user));
    let busy = Entry::waiting(3, Reason::ServerBusy, None);
    sent.story.push(busy.clone());
    setup.open_message(&sent, None, Some(now())).await;
    let status = async |setup: &Setup| {
        let found = setup.store.message(&app, sent.id, page(9)).await.unwrap();
        let summary = found.unwrap().summary;
        assert_eq!((summary.reason, summary.finished_at), (None, None));
        summary.status
    };
    assert_eq!(status(&setup).await, Status::Queued);
    setup.execute("UPDATE open_messages SET lease = 1").await;
    assert_eq!(status(&setup).await, Status::Sending);

    // One delivery ended, one waits, and one is tried again.
    let only_waiting = "UPDATE open_messages SET lease = NULL, due_at = NULL";
    setup.execute(only_waiting).await;
    setup.delivery(sent.id, &accepted("ann", "phone")).await;
    setup.waiting(sent.id, "ann", "tablet", None).await;
    assert_eq!(status(&setup).await, Status::Waiting);
    setup.waiting(sent.id, "bob", "phone", Some(node)).await;
    assert_eq!(status(&setup).await, Status::Sending);

    let found = setup.store.message(&app, sent.id, page(2)).await.unwrap();
    let found = found.unwrap();
    assert_eq!(found.story.entries(), [busy]);
    let [phone, tablet] = &found.deliveries[..] else {
        panic!("{found:?}");
    };
    assert_eq!(phone.status, Status::Accepted);
    assert_eq!(tablet.status, Status::Waiting);
    let reason = StoredReason::from(Reason::ProviderBusy);
    assert_eq!(tablet.reason.as_ref(), Some(&reason));
    assert_eq!((tablet.finished_at, tablet.tries), (None, 1));
    assert_eq!(tablet.story.entries()[0].step, Step::Sent);
    let next = found.next_deliveries.unwrap();
    assert_eq!(next, ("ann".into(), "tablet".into()));
    let next = Page {
        limit: 2,
        after: Some(next),
    };
    let found = setup.store.message(&app, sent.id, next).await.unwrap();
    let deliveries = found.unwrap().deliveries;
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].status, Status::Sending);
}

#[tokio::test]
async fn why_tells_what_is_known_about_one_user() {
    let mut setup = Setup::new().await;
    let app = APP.into();
    let odd = r#"o"d\d"#;
    let open = message([user("ann"), user_device("bob", "phone"), user(odd)]);
    setup.open_message(&open, None, Some(now())).await;
    setup.waiting(open.id, "ann", "phone", None).await;
    setup.delivery(open.id, &accepted("ann", "tablet")).await;
    let done = message([user("ann"), user("bob")]);
    let deliveries = [accepted("ann", "phone"), accepted("bob", "phone")];
    setup.finished(&done, &deliveries, now()).await;

    for (id, user, is_recipient, count) in [
        (open.id, "ann", true, 2),
        (open.id, "bob", true, 0),
        (open.id, odd, true, 0),
        // The name of a device is not that of a user.
        (open.id, "phone", false, 0),
        (done.id, "ann", true, 1),
        (done.id, "cid", false, 0),
    ] {
        let why = setup.store.why(&app, id, user).await.unwrap().unwrap();
        assert_eq!(why.message.id, id);
        assert_eq!(why.is_recipient, is_recipient, "{user}");
        assert_eq!(why.deliveries.len(), count, "{user}");
        assert!(why.deliveries.iter().all(|one| *one.user == *user));
    }
    let unknown = setup.store.why(&app, MessageId::new(), "ann").await;
    assert!(unknown.unwrap().is_none());
    let of_other_app = setup.store.why(&"bare".into(), done.id, "ann").await;
    assert!(of_other_app.unwrap().is_none());
}

#[tokio::test]
async fn lists_open_and_finished_messages_newest_first() {
    let mut setup = Setup::new().await;
    let start = now() - DAY;
    let mut expected = Vec::new();
    for i in 0..9 {
        let sent = message_at(start + i);
        if i % 3 == 0 {
            setup.open_message(&sent, None, Some(now())).await;
        } else {
            setup
                .finished(&sent, &[accepted("ann", "phone")], now())
                .await;
        }
        expected.insert(0, sent.id);
    }
    let other = Message {
        app: "bare".into(),
        ..message([user("ann")])
    };
    setup
        .finished(&other, &[accepted("ann", "phone")], now())
        .await;

    let filter = MessageFilter::default();
    assert_eq!(setup.list(&filter, page(9)).await, expected);
    let mut after = None;
    for ids in expected.chunks(4) {
        let page = Page { limit: 4, after };
        let found = setup.store.messages(&APP.into(), &filter, page).await;
        let found = found.unwrap();
        let found_ids: Vec<_> = found.messages.iter().map(|one| one.id).collect();
        assert_eq!(found_ids, ids);
        after = found.next;
    }
    assert_eq!(after, None);
}

#[tokio::test]
async fn a_list_has_only_what_the_filter_wants() {
    let mut setup = Setup::new().await;
    let start = now() - DAY;
    let odd = r#"o"d\d"#;
    let of = |at, category: Option<&str>, recipients: Vec<_>| Message {
        category: category.map(Box::from),
        urgency: Urgency::Low,
        recipients,
        ..message_at(start + at)
    };
    let queued = of(
        0,
        Some("orders"),
        vec![user("ann"), user_device(odd, "bob")],
    );
    setup.open_message(&queued, None, Some(now())).await;
    let waiting = of(1, None, vec![user("bob")]);
    setup.open_message(&waiting, None, None).await;
    setup.waiting(waiting.id, "bob", "phone", None).await;
    let sending = of(2, Some("orders"), vec![user("ann")]);
    setup.open_message(&sending, Some(1), Some(now())).await;
    let done = of(3, Some("orders"), vec![user("ann"), user("bob")]);
    let deliveries = [accepted("ann", "phone"), accepted("bob", "phone")];
    setup.finished(&done, &deliveries, now()).await;
    let failed = of(4, None, vec![user(odd)]);
    let deliveries = [ended(odd, "a", Status::Failed, Some(Reason::DeviceGone))];
    setup.finished(&failed, &deliveries, now()).await;

    let filter = MessageFilter::default;
    let status = |status| MessageFilter {
        status: Some(status),
        ..filter()
    };
    let of_user = |user: &str| MessageFilter {
        user: Some(user.into()),
        ..filter()
    };
    let orders = MessageFilter {
        category: Some("orders".into()),
        ..filter()
    };
    let both = MessageFilter {
        status: Some(Status::Accepted),
        ..of_user("bob")
    };
    let times = MessageFilter {
        from: Some(start + 1),
        to: Some(start + 4),
        ..filter()
    };
    let after = MessageFilter {
        from: Some(start + 5),
        ..filter()
    };
    for (filter, expected) in [
        (status(Status::Queued), vec![queued.id]),
        (status(Status::Waiting), vec![waiting.id]),
        (status(Status::Sending), vec![sending.id]),
        (status(Status::Failed), vec![failed.id]),
        (status(Status::Expired), vec![]),
        (of_user("ann"), vec![done.id, sending.id, queued.id]),
        (of_user("bob"), vec![done.id, waiting.id]),
        (of_user(odd), vec![failed.id, queued.id]),
        (of_user("phone"), vec![]),
        (orders, vec![done.id, sending.id, queued.id]),
        (both, vec![done.id]),
        (times, vec![done.id, sending.id, waiting.id]),
        (after, vec![]),
    ] {
        assert_eq!(setup.list(&filter, page(9)).await, expected, "{filter:?}");
    }
}

/// The search compares the text of the names, which the database can write in its own way.
#[tokio::test]
async fn an_open_message_is_found_by_every_name_of_a_user() {
    let setup = Setup::new().await;
    let odd = "o\"d\\d/\u{e9}\u{1f600}\t\u{b}\u{1f}\u{7f}\u{2028}";
    let part = "d\\d/\u{e9}\u{1f600}\t\u{b}\u{1f}\u{7f}\u{2028}";
    let sent = Arc::new(message([user("ann"), user_device(odd, "phone")]));
    let accept = NewMessage {
        message: Arc::clone(&sent),
        waits_for: None,
    };
    setup.store.accept_now(vec![accept], None).await.unwrap();
    for (user, is_named) in [("ann", true), (odd, true), (part, false), ("phone", false)] {
        let filter = MessageFilter {
            user: Some(user.into()),
            ..MessageFilter::default()
        };
        let found = setup.list(&filter, page(9)).await;
        assert_eq!(!found.is_empty(), is_named, "{user:?}");
    }
}

#[tokio::test]
async fn damaged_recipients_keep_no_message_out_of_the_list_of_a_user() {
    let mut setup = Setup::new().await;
    let start = now() - 10;
    let sent = [0, 1, 2].map(|age| message_at(start - age));
    for message in &sent {
        setup.open_message(message, None, Some(start)).await;
    }
    for damaged in ["[[\"bob\"],[\"an", "{}", "[\"ann", "[]", ""] {
        let query = sqlx::query("UPDATE open_messages SET recipients = $1 WHERE id = $2");
        let query = query.bind(damaged).bind(sent[1].id.0.to_vec());
        query.execute(&mut setup.connection).await.unwrap();
        let filter = MessageFilter {
            user: Some("ann".into()),
            ..MessageFilter::default()
        };
        let found = setup.list(&filter, page(9)).await;
        assert_eq!(found, [sent[0].id, sent[2].id], "{damaged}");
    }
}

/// A page looks at a limited number of rows, and the next one goes on after them. They can be those of
/// another app, whose IDs are not for this one.
#[tokio::test]
async fn a_search_for_a_rare_message_goes_on_in_the_next_page() {
    let mut setup = Setup::new().await;
    let start = now() - DAY;
    let rare = message_at(start - 1);
    let deliveries = [accepted("ann", "phone")];
    setup.finished(&rare, &deliveries, now()).await;
    let others =
        "INSERT INTO messages SELECT id, 'bare', NULL, 1, 1, NULL, 1, 1, 0, 0, 1, NULL FROM n";
    setup.insert_many(50_100, start, others).await;

    let filter = MessageFilter {
        user: Some("ann".into()),
        ..MessageFilter::default()
    };
    let app = APP.into();
    let first = setup.store.messages(&app, &filter, page(5)).await;
    let first = first.unwrap();
    assert!(first.messages.is_empty());
    let next = Page {
        limit: 5,
        after: first.next,
    };
    assert_eq!(next.after, Some(MessageId::first_at(start)));
    let second = setup.store.messages(&app, &filter, next).await;
    let second = second.unwrap();
    assert_eq!(second.messages.len(), 1);
    assert_eq!(second.messages[0].id, rare.id);
    assert_eq!(second.next, None);
}

/// The recorder stores empty stories, which have to come back.
#[tokio::test]
async fn reads_what_the_recorder_stores() {
    let setup = Setup::new().await;
    let sent = Arc::new(message([user("ann")]));
    let accept = NewMessage {
        message: Arc::clone(&sent),
        waits_for: None,
    };
    setup.store.accept_now(vec![accept], None).await.unwrap();
    let finished = Finished {
        message: Arc::clone(&sent),
        finished_at: now(),
        deliveries: vec![accepted("ann", "phone")],
    };
    let results = Results {
        finished: vec![finished],
        ..Results::default()
    };
    setup.store.record_now(results).await.unwrap();
    let found = setup.store.message(&sent.app, sent.id, page(9)).await;
    let found = found.unwrap().unwrap();
    assert_eq!(found.summary.status, Status::Accepted);
    assert!(found.story.is_empty());
    assert!(found.deliveries[0].story.is_empty());
}
