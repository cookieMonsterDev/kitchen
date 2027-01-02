//! What a running campaign needs from time to time: its event `campaign.progress`, and its end when
//! nothing noticed that before.

use std::time::Duration;

use tracing::error;

use crate::{
    model::{AppName, now},
    store::{Store, StoreError},
};

/// A progress is late by at most this.
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(5);

/// Each node does it for the campaigns of all apps. The database lets one of them tell each progress.
pub async fn look_after_running(store: &Store, apps: &[AppName]) -> Result<(), StoreError> {
    let running = store.running_campaigns(apps).await?;
    let at = now();
    for campaign in running.iter().filter(|campaign| campaign.progress_at <= at) {
        match store.tell_campaign_progress(campaign.id, at).await {
            Ok(_) => {}
            // It would fail again, and must not stop the others.
            Err(problem) if problem.is_hopeless() => {
                error!(campaign_id = %campaign.id, error = %problem, "cannot tell the progress");
            }
            Err(problem) => return Err(problem),
        }
    }
    let ids: Vec<_> = running.iter().map(|campaign| campaign.id).collect();
    store.finish_campaigns_of(&ids).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use sqlx::Row;

    use super::*;
    use crate::{
        campaigns::{CampaignSchedule, parts_of},
        config::App,
        message::Content,
        model::{CampaignId, CampaignStatus, Millis, Urgency},
        store::{Audience, AudienceKey, FeedPart, NewCampaign, testing::TestDatabase},
        testing::APP,
    };

    fn campaign(app: &App, start: Millis) -> NewCampaign {
        let at_once = CampaignSchedule {
            send_at: None,
            send_at_local: None,
        };
        NewCampaign {
            id: CampaignId::first_at(start),
            app: app.name.clone(),
            name: None,
            audience: Audience::Everyone,
            content: Content::default(),
            category: None,
            urgency: Urgency::Normal,
            options: None,
            replace_id: None,
            speed: None,
            lifetime: 60_000,
            parts: parts_of(&at_once, app, start),
        }
    }

    async fn create(store: &Store, start: Millis) -> CampaignId {
        let new = campaign(&App::for_tests(APP), start);
        let (id, app) = (new.id, new.app.clone());
        store.create_campaign(new, None, start).await.unwrap();
        let page = FeedPart {
            campaign_id: id,
            app,
            name: None,
            campaign_status: CampaignStatus::Running,
            part: 0,
            old_cursor: None,
            new_cursor: Some(AudienceKey {
                user: "ann".into(),
                device: "phone".into(),
            }),
            next_due: now(),
            part_reason: None,
            scanned: 5,
            devices: 5,
            batches: Vec::new(),
            node: store.lease().node(),
        };
        store.feed_part(page).await.unwrap();
        id
    }

    async fn progress_events(database: &TestDatabase) -> Vec<serde_json::Value> {
        let mut connection = database.connect().await;
        let rows = sqlx::query("SELECT body FROM event_batches ORDER BY id");
        let rows = rows.fetch_all(&mut connection).await.unwrap();
        let events = rows.iter().flat_map(|row| {
            let body: serde_json::Value = serde_json::from_str(row.get(0)).unwrap();
            body["data"]["events"].as_array().unwrap().clone()
        });
        events
            .filter(|event| event["type"] == "campaign.progress")
            .collect()
    }

    #[tokio::test]
    async fn one_node_tells_a_progress_and_only_when_something_changed() {
        let database = TestDatabase::new();
        let (store, other) = (database.open().await, database.open().await);
        let start = now();
        let id = create(&store, start).await;

        let tick = start + 10_000;
        let (one, two) = tokio::join!(
            store.tell_campaign_progress(id, tick),
            other.tell_campaign_progress(id, tick),
        );
        assert_eq!(u8::from(one.unwrap()) + u8::from(two.unwrap()), 1);
        let events = progress_events(&database).await;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["campaign_id"], id.to_string());

        // Nothing changed since then, also for a node that did not tell the last one.
        assert!(
            other
                .tell_campaign_progress(id, tick + 10_000)
                .await
                .unwrap()
        );
        assert_eq!(progress_events(&database).await.len(), 1);
        // It is not time yet for the next.
        assert!(
            !store
                .tell_campaign_progress(id, tick + 15_000)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn a_sweep_looks_after_each_running_campaign() {
        let database = TestDatabase::new();
        let store = database.open().await;
        let id = create(&store, now() - 60_000).await;
        let apps = [APP.into()];
        look_after_running(&store, &apps).await.unwrap();
        look_after_running(&store, &apps).await.unwrap();
        assert_eq!(progress_events(&database).await.len(), 1);
        let campaign = store.campaign(&apps[0], id).await.unwrap().unwrap();
        assert_eq!(campaign.status, CampaignStatus::Running);
    }
}
