use std::sync::Arc;

use kitchen_telemetry::testing::Logs;
use sqlx::{AnyConnection, AssertSqlSafe, Executor};

use crate::{
    message::{Address, Message},
    model::{AppName, Lane, MessageId, Platform, ReplaceId},
    reason::Reason,
    store::{Asked, Engine, StoreError, testing::TestDatabase},
    testing::{apns, message, user, user_device, web_push},
};

struct Stored<'a> {
    app: &'a str,
    user: &'a str,
    device: &'a str,
    platform: i64,
    address: Option<Address>,
}

async fn store_device(connection: &mut AnyConnection, device: Stored<'_>) {
    let details = device.address.as_ref().map(Address::details);
    let hash = device
        .address
        .as_ref()
        .map(|address| address.hash(&device.app.into()).to_vec());
    let is_removed = device.address.is_none();
    let details_type = match connection.backend_name() {
        "PostgreSQL" => "$7::jsonb",
        _ => "$7",
    };
    let insert = format!(
        "INSERT INTO devices (app, user_id, device_id, platform, provider, address, details, \
         address_hash, language, created_at, registered_at, changed_at, removed_at, removed_reason) \
         VALUES ($1, $2, $3, $4, $5, $6, {details_type}, $8, 'de', 1, 2, 3, $9, $10)"
    );
    let provider = device
        .address
        .as_ref()
        .map_or(1, |it| it.provider().number());
    let insert = sqlx::query(sqlx::AssertSqlSafe(insert))
        .bind(device.app)
        .bind(device.user)
        .bind(device.device)
        .bind(device.platform)
        .bind(provider)
        .bind(
            device
                .address
                .as_ref()
                .map(|address| address.text().to_owned()),
        )
        .bind(details)
        .bind(hash)
        .bind(is_removed.then_some(9_i64))
        .bind(is_removed.then(|| Reason::DeviceGone.code()));
    insert.execute(connection).await.unwrap();
}

/// PostgreSQL has a type for JSON, so it stores no such details.
#[tokio::test]
async fn a_device_with_damaged_details_has_no_address() {
    let database = TestDatabase::new();
    let store = database.open().await;
    if store.engine == Engine::Postgres {
        return;
    }
    let mut connection = database.connect().await;
    for user in ["ann", "bob"] {
        let device = Stored {
            app: "shop",
            user,
            device: "phone",
            platform: 1,
            address: Some(apns(user)),
        };
        store_device(&mut connection, device).await;
    }
    let damage = sqlx::query("UPDATE devices SET details = '{' WHERE user_id = 'ann'");
    damage.execute(&mut connection).await.unwrap();
    let app = "shop".into();
    let asked = ["ann", "bob"].map(|user| Asked {
        app: &app,
        user,
        device: None,
    });
    let loaded = store.load(Lane::Direct, &asked, false).await.unwrap();
    let addresses = loaded.into_iter().map(|(_, device)| device.address);
    assert_eq!(Vec::from_iter(addresses), [None, Some(apns("bob"))]);
}

/// The dispatcher repeats every other failure without end.
#[tokio::test]
async fn only_a_read_that_the_database_refuses_is_hopeless() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let app = "shop".into();
    let asked = [Asked {
        app: &app,
        user: "ann",
        device: None,
    }];
    let with_key = Arc::new(Message {
        replace_id: Some(ReplaceId([7; 16])),
        ..message([user("ann")])
    });
    let read = async || {
        let ids = [MessageId::new()];
        let with_key = [Arc::clone(&with_key)];
        [
            store.load(Lane::Direct, &asked, false).await.map(drop),
            store.handled_before(&ids).await.map(drop),
            store.replace_older(&with_key).await.map(drop),
            store.devices(&app, "ann").await.map(drop),
        ]
    };
    assert!(read().await.iter().all(Result::is_ok));
    let mut connection = database.connect().await;
    for table in ["devices", "deliveries"] {
        let rename = format!("ALTER TABLE {table} RENAME TO other_{table}");
        let rename = sqlx::query(sqlx::AssertSqlSafe(rename));
        rename.execute(&mut connection).await.unwrap();
    }
    for result in read().await {
        assert!(
            matches!(&result, Err(error) if error.is_hopeless()),
            "{result:?}"
        );
    }
    store.close().await;
    for result in read().await {
        assert!(
            matches!(&result, Err(error) if !error.is_hopeless()),
            "{result:?}"
        );
    }
}

/// Only PostgreSQL has a function that waits. It ends the first read after half a second, and the
/// connection that follows has the usual limit.
#[tokio::test]
async fn a_read_that_is_too_slow_for_many_is_repeated_with_fewer() {
    let database = TestDatabase::new();
    let store = database.open().await;
    if store.engine == Engine::Sqlite {
        return;
    }
    let mut connection = database.connect().await;
    for table in ["devices", "deliveries"] {
        let slow = format!(
            "ALTER TABLE {table} RENAME TO all_{table}; CREATE VIEW {table} AS \
             SELECT * FROM all_{table} WHERE pg_sleep(0.01) IS NOT NULL"
        );
        connection.execute(AssertSqlSafe(slow)).await.unwrap();
    }
    let users: Vec<_> = (0..100).map(|number| format!("u{number}")).collect();
    let with_key = || Message {
        replace_id: Some(ReplaceId([7; 16])),
        ..message(users.iter().map(|name| user_device(name, "phone")))
    };
    let (older, newer) = (Arc::new(with_key()), with_key());
    let insert = "INSERT INTO all_devices (app, user_id, device_id, platform, provider, created_at, \
                  registered_at, changed_at) \
                  SELECT 'shop', 'u' || i, 'phone', 1, 1, 1, 1, 1 FROM generate_series(0, 99) n(i)";
    connection.execute(insert).await.unwrap();
    let insert = "INSERT INTO all_deliveries (message_id, user_id, device_id, status, tries, \
                  finished_at, replace_id) SELECT $1, 'u' || i, 'phone', 1, 1, 1, $2 \
                  FROM generate_series(0, 99) n(i)";
    let insert = sqlx::query(insert)
        .bind(newer.id.0.to_vec())
        .bind(vec![7; 16]);
    insert.execute(&mut connection).await.unwrap();
    let set_limit = async |limit: &str| {
        let mut connection = store.loader(Lane::Direct).acquire().await.unwrap();
        let limit = format!("SET statement_timeout = '{limit}'");
        connection.execute(AssertSqlSafe(limit)).await.unwrap();
    };

    let app = "shop".into();
    let asked = users.iter().map(|user| Asked {
        app: &app,
        user,
        device: None,
    });
    let asked: Vec<_> = asked.collect();
    set_limit("500ms").await;
    let result = store.load(Lane::Direct, &asked, false).await;
    assert!(matches!(result, Err(StoreError::TooSlow)), "{result:?}");
    let loaded = store.load(Lane::Direct, &asked[..50], false).await.unwrap();
    assert_eq!(loaded.len(), 50);

    let (logs, _guards) = Logs::collect();
    set_limit("500ms").await;
    let obsolete = store.replace_older(&[older]).await.unwrap();
    assert_eq!(obsolete.len(), 100);
    let lines = logs.lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let has = |text| lines[0].contains(text);
    assert!(
        has("too slow") && has("count=100") && !has("u7"),
        "{lines:?}"
    );

    // Then the database is slow, and a repeat can help.
    set_limit("5ms").await;
    let result = store.load(Lane::Direct, &asked[..1], false).await;
    assert!(matches!(result, Err(StoreError::Database(_))), "{result:?}");
}

#[tokio::test]
async fn each_device_comes_with_the_position_of_its_recipient() {
    let database = TestDatabase::new();
    let store = database.open().await;
    let mut connection = database.connect().await;
    let ann = "ann \"\\ü🔑";
    let browser = web_push("https://push.example/a?b=\"");
    let devices = [
        ("shop", "bob", "phone", 1, Some(apns("bob's"))),
        ("shop", ann, "phone", 1, Some(apns("token"))),
        ("shop", ann, "browser", 4, Some(browser.clone())),
        // A newer version stored these two.
        ("shop", ann, "gone", 77, None),
        ("shop", ann, "watch", 77, Some(apns("watch"))),
        ("blog", ann, "phone", 1, Some(apns("blog"))),
    ];
    for (app, user, device, platform, address) in devices {
        let device = Stored {
            app,
            user,
            device,
            platform,
            address,
        };
        store_device(&mut connection, device).await;
    }
    let (shop, blog): (AppName, AppName) = ("shop".into(), "blog".into());
    let ask = |app, user, device| Asked { app, user, device };
    let asked = [
        ask(&shop, ann, Some("browser")),
        ask(&shop, "nobody", None),
        ask(&shop, ann, None),
        ask(&shop, ann, Some("nothing")),
        ask(&blog, ann, None),
        ask(&shop, "bob", None),
    ];
    for lane in [Lane::Urgent, Lane::Direct] {
        let mut loaded = store.load(lane, &asked, false).await.unwrap();
        let positions: Vec<u32> = loaded.iter().map(|(position, _)| *position).collect();
        assert_eq!(positions, [0, 2, 2, 2, 2, 4, 5]);
        loaded.sort_by(|a, b| (a.0, &a.1.id).cmp(&(b.0, &b.1.id)));
        let ids: Vec<&str> = loaded.iter().map(|(_, device)| &*device.id).collect();
        assert_eq!(
            ids,
            [
                "browser", "browser", "gone", "phone", "watch", "phone", "phone"
            ]
        );
        let first = &loaded[0].1;
        assert_eq!((&*first.user, first.platform), (ann, Platform::Web));
        assert_eq!(first.address, Some(browser.clone()));
        let gone = &loaded[2].1;
        assert_eq!(gone.removed, Some((9, Reason::DeviceGone.into())));
        assert_eq!(gone.address, None);
        // It is still there, so its messages wait.
        let watch = &loaded[4].1;
        assert_eq!((&watch.address, &watch.removed), (&None, &None));
        assert_eq!(loaded[5].1.address, Some(apns("blog")));
    }
    assert!(
        store
            .load(Lane::Direct, &[], false)
            .await
            .unwrap()
            .is_empty()
    );
    let nobody = store.load(Lane::Direct, &asked[1..2], false).await.unwrap();
    assert!(nobody.is_empty());
    // With `with_locale = true`, language is returned; with `false`, it is `None`.
    let plain = store.load(Lane::Direct, &asked[0..1], false).await.unwrap();
    assert_eq!(plain[0].1.language, None);
    let with_locale = store.load(Lane::Direct, &asked[0..1], true).await.unwrap();
    assert_eq!(with_locale[0].1.language.as_deref(), Some("de"));
    let nothing = store.handled_before(&[]).await.unwrap();
    assert!(nothing.is_empty());
    let nothing = store.handled_before(&[MessageId::new()]).await;
    assert!(nothing.unwrap().is_empty());
}
