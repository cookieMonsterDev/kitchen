//! Redis or Valkey is gone for a while, or does not do what it should.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use base64::{Engine, prelude::BASE64_STANDARD};
use futures_util::future::join_all;
use serde_json::{Value, json};
use tokio::{
    join, select,
    time::{sleep, timeout},
};

use super::{
    GIVE_UP_TIME, NAMESPACES, Observer, Seen, Visitor, config, error, present, read_each, status,
    two_nodes, visit, wait_until_ready,
};
use crate::support::{
    Client, Event, Proxy, Reader, Redis, Server, WebhookBackend, publish_numbers, token,
    wait_at_most, wait_until,
};

/// What Redis still knows when it starts again.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Data {
    All,
    Nothing,
    /// It was saved before the last messages.
    Older,
}

/// Checks that a command that needs Redis fails for now, and that the connection stays.
async fn fails_for_now(client: &mut Client) {
    let reply = client.call("history", json!({ "channel": "news" })).await;
    let error = &reply["error"];
    assert_eq!(
        (&error["code"], &error["temporary"]),
        (&json!(100), &json!(true))
    );
}

/// Two nodes, of which the second one can lose Redis.
async fn one_behind_a_proxy(redis: &Redis) -> (Server, Server, Proxy) {
    let proxy = Proxy::start(&redis.address()).await;
    let config = config().on_one_node().with_redis(&redis.url());
    let behind = config.clone().set("REDIS_URL", proxy.url());
    let (first, second) = join!(config.start(), behind.start());
    (first, second, proxy)
}

/// Repeats what a backend asks for until it succeeds.
async fn insist(server: &Server, method: &str, request: &Value) {
    let start = Instant::now();
    while let Some(code) = error(server, method, request.clone()).await {
        assert_eq!(code, 100);
        assert!(start.elapsed() < GIVE_UP_TIME, "{method} still fails");
        sleep(Duration::from_millis(100)).await;
    }
}

async fn restart(data: Data) {
    let redis = Redis::start().await;
    let (first, second) = two_nodes(&redis.url()).await;
    let servers = [&first, &second];
    let mut readers = read_each(servers, "news").await;
    let mut plain = read_each(servers, "plain:1").await;
    let mut clients = Vec::new();
    for server in servers {
        clients.push(Client::connect(server.address()).await);
    }
    let (visitor, observer) = visit(&second, &first).await;
    let mut published = publish_numbers(&servers, "news", 1..=5).await;
    if data == Data::Older {
        redis.save().await;
    }
    published.extend(publish_numbers(&servers, "news", 6..=10).await);
    if data == Data::All {
        redis.save().await;
    }
    for reader in &mut readers {
        reader.read_until(10).await;
        assert_eq!(reader.numbers(), Vec::from_iter(1..=10));
    }

    let statuses = observer.seen().statuses;
    redis.kill().await;
    for (server, client) in servers.iter().zip(&mut clients) {
        wait_until_ready(server, false).await;
        fails_for_now(client).await;
        for channel in ["news", "plain:1"] {
            let publication = json!({ "channel": channel, "data": 0 });
            assert_eq!(error(server, "publish", publication).await, Some(100));
        }
    }
    redis.start_again().await;
    join!(
        wait_until_ready(&first, true),
        wait_until_ready(&second, true)
    );

    // As many as before, so that the offsets come again.
    let later = publish_numbers(&servers, "news", 11..=20).await;
    let old_epoch = &published[0].epoch;
    assert!(
        later.iter().all(|message| message.epoch != *old_epoch),
        "{later:?}"
    );
    for reader in &mut readers {
        reader.read_until(20).await;
        assert_eq!(reader.count(&Event::Gap), 1);
        assert_eq!(
            reader.count(&Event::Subscribed),
            2,
            "a connection has not stayed"
        );
    }
    for reader in &mut plain {
        reader.learns_of_gap().await;
    }
    // Somebody who was offline all the time comes back.
    let since = &published[8];
    let request = json!({
        "channel": "news", "recover": true, "offset": since.offset, "epoch": since.epoch,
    });
    let result = clients[0].result("subscribe", request).await;
    assert_eq!(
        (&result["recovered"], &result["was_recovering"]),
        (&Value::Null, &json!(true))
    );

    // Everything about clients is there again, and nothing twice.
    observer
        .wait_until("the visitor is active", Seen::is_active)
        .await;
    let is_there =
        async || present(&first).await.contains(&visitor.id) && present(&first).await.len() == 2;
    wait_until("everybody is present", is_there).await;
    let stats = async || {
        let stats = second
            .result("presence_stats", json!({ "channel": "room:1" }))
            .await;
        stats == json!({ "num_clients": 2, "num_users": 2 })
    };
    wait_until("nobody is counted twice", stats).await;
    // The node of the observer can be the first that is back, when Redis does not know who is online.
    assert_eq!(observer.seen().statuses, statuses);
    drop(visitor);
    observer
        .wait_until("the visitor is gone", Seen::is_gone)
        .await;
    assert_eq!(status(&second).await, "offline");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn redis_comes_back_with_its_data() {
    restart(Data::All).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn redis_comes_back_empty() {
    restart(Data::Nothing).await;
}

/// Offsets would be used twice, and nobody would notice that messages are missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn redis_comes_back_with_older_data() {
    restart(Data::Older).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn nothing_is_missing_when_nodes_stop_to_hear_redis() {
    const LAST: u64 = 2000;
    let redis = Redis::start().await;
    let (first, second) = two_nodes(&redis.url()).await;
    let servers = [&first, &second];
    let mut readers = read_each(servers, "news").await;
    let mut plain = read_each(servers, "plain:1").await;
    let cut = async {
        for _ in 0..8 {
            sleep(Duration::from_millis(250)).await;
            redis.cut_subscribers().await;
        }
    };
    let (published, _, ()) = join!(
        publish_numbers(&servers, "news", 1..=LAST),
        publish_numbers(&servers, "plain:1", 1..=LAST),
        cut,
    );
    for reader in &mut readers {
        reader.read_until(LAST).await;
        reader.assert_has_everything(&published);
    }
    for reader in &mut plain {
        reader.learns_of_gap().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn redis_hangs_for_a_moment() {
    let redis = Redis::start().await;
    let (first, second) = two_nodes(&redis.url()).await;
    let servers = [&first, &second];
    let mut readers = read_each(servers, "news").await;
    let hang = async {
        for _ in 0..3 {
            sleep(Duration::from_millis(300)).await;
            redis.command::<()>("CLIENT PAUSE 1000 ALL").await;
        }
    };
    let (published, ()) = join!(publish_numbers(&servers, "news", 1..=1000), hang);
    for reader in &mut readers {
        reader.read_until(1000).await;
        reader.assert_has_everything(&published);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn redis_hangs_for_long() {
    let redis = Redis::start().await;
    let (first, second) = two_nodes(&redis.url()).await;
    let servers = [&first, &second];
    let mut readers = read_each(servers, "news").await;
    let (visitor, observer) = visit(&second, &first).await;
    let statuses = observer.seen().statuses;
    let mut published = publish_numbers(&servers, "news", 1..=10).await;
    let mut client = Client::connect(first.address()).await;

    redis.pause().await;
    let paused = Instant::now();
    join!(
        wait_until_ready(&first, false),
        wait_until_ready(&second, false)
    );
    fails_for_now(&mut client).await;
    let publication = json!({ "channel": "news", "data": 0 });
    assert_eq!(error(&second, "publish", publication).await, Some(100));
    // Nobody can say any more when this ends.
    observer
        .wait_until("0 are typing", |seen| seen.typing == 0)
        .await;
    assert!(paused.elapsed() > Duration::from_secs(15));
    redis.resume().await;
    join!(
        wait_until_ready(&first, true),
        wait_until_ready(&second, true)
    );

    published.extend(publish_numbers(&servers, "news", 11..=20).await);
    for reader in &mut readers {
        reader.read_until(20).await;
        reader.assert_has_everything(&published);
        assert_eq!(
            reader.count(&Event::Subscribed),
            1,
            "a connection has not stayed"
        );
    }
    observer
        .wait_until("the visitor is active", Seen::is_active)
        .await;
    // All nodes were silent, and none of them is gone.
    assert_eq!(observer.seen().statuses, statuses);
    drop(visitor);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn redis_has_no_memory_left() {
    let redis = Redis::start().await;
    let (first, second) = two_nodes(&redis.url()).await;
    let servers = [&first, &second];
    let mut readers = read_each(servers, "news").await;
    let mut published = publish_numbers(&servers, "news", 1..=10).await;
    let (visitor, observer) = visit(&second, &first).await;
    // Redis can refuse to send a node the messages of a channel that is new there.
    let mut others = Vec::new();
    for server in servers {
        let mut client = Client::connect(server.address()).await;
        client.subscribe("room:1").await;
        client.subscribe("plain:1").await;
        others.push(client);
    }

    redis
        .command::<()>("CONFIG SET maxmemory-policy noeviction")
        .await;
    redis.command::<()>("CONFIG SET maxmemory 1").await;
    let mut client = Client::connect(first.address()).await;
    let everything = json!({ "channel": "news", "limit": -1 });
    for server in servers {
        let publication = json!({ "channel": "news", "data": 0 });
        assert_eq!(error(server, "publish", publication).await, Some(100));
        let history = server.result("history", everything.clone()).await;
        assert_eq!(history["publications"].as_array().unwrap().len(), 10);
        // It would need a position of its own.
        let new = json!({ "channel": "never-used" });
        assert_eq!(client.error("subscribe", new).await, 100);
    }
    // Everything else goes on, for longer than the time between two signs of life.
    client.subscribe("news").await;
    client.subscribe("plain:1").await;
    second.publish("plain:1", 1).await;
    assert_eq!(client.publication().await, ("plain:1".to_owned(), json!(1)));
    drop(visitor);
    observer
        .wait_until("the visitor is gone", Seen::is_gone)
        .await;
    let visitor = Visitor::enter(&second).await;
    observer
        .wait_until("the visitor is active", Seen::is_active)
        .await;
    assert!(present(&first).await.contains(&visitor.id));
    sleep(Duration::from_secs(4)).await;
    for server in servers {
        assert_eq!(server.status("/health/ready").await, Some(200));
    }

    redis.command::<()>("CONFIG SET maxmemory 0").await;
    client.subscribe("never-used").await;
    published.extend(publish_numbers(&servers, "news", 11..=20).await);
    for reader in &mut readers {
        reader.read_until(20).await;
        reader.assert_has_everything(&published);
        assert_eq!(
            reader.count(&Event::Subscribed),
            1,
            "a connection has not stayed"
        );
    }
}

/// Newer versions of Redis let nobody listen while the memory is full. When that begins after a node
/// has connected, only the channels are refused, which the rights of the user can do here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn nodes_hear_everything_after_redis_has_refused_to_let_them_listen() {
    let redis = Redis::start().await;
    let (first, second) = two_nodes(&redis.url()).await;
    let servers = [&first, &second];
    let mut readers = read_each(servers, "news").await;
    let mut published = publish_numbers(&servers, "news", 1..=10).await;
    redis
        .command::<()>("CONFIG SET maxmemory-policy noeviction")
        .await;
    for (refuse, allow, numbers) in [
        // This comes first, because a node soon waits longer before it connects again.
        (
            "ACL SETUSER default resetchannels &*:t:n*",
            "ACL SETUSER default allchannels",
            11..=20,
        ),
        ("CONFIG SET maxmemory 1", "CONFIG SET maxmemory 0", 21..=30),
    ] {
        redis.command::<()>(refuse).await;
        redis.cut_subscribers().await;
        // Time to try it several times.
        sleep(Duration::from_secs(1)).await;
        redis.command::<()>(allow).await;
        for server in servers {
            wait_until_ready(server, true).await;
        }
        let last = *numbers.end();
        published.extend(publish_numbers(&servers, "news", numbers).await);
        for reader in &mut readers {
            reader.read_until(last).await;
            reader.assert_has_everything(&published);
        }
    }
}

/// Otherwise a single one could keep Redis busy for everybody else.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn a_request_publishes_to_few_channels_at_once() {
    let redis = Redis::start().await;
    let (other, server, proxy) = one_behind_a_proxy(&redis).await;
    let channels = |name: &str| Vec::from_iter((0..30).map(|n| format!("plain:{name}-{n}")));
    let broadcast = |name| json!({ "channels": channels(name), "data": 1 });
    let batch = |name, count, parallel| {
        let mut commands = vec![json!({ "broadcast": broadcast(name) }); count];
        // Other calls leave the broadcasts their share.
        let publish = json!({ "publish": { "channel": "plain:1", "data": 1 } });
        commands.extend(vec![publish; 7]);
        json!({ "commands": commands, "parallel": parallel })
    };
    for (name, method, request, at_once) in [
        ("alone", "broadcast", broadcast("alone"), 8),
        ("in-turn", "batch", batch("in-turn", 3, false), 8),
        ("one", "batch", batch("one", 1, true), 8),
        ("few", "batch", batch("few", 3, true), 6),
        ("many", "batch", batch("many", 20, true), 8),
    ] {
        let mut client = Client::connect(other.address()).await;
        for channel in channels(name) {
            client.subscribe(&channel).await;
        }
        proxy.hold_answers(true);
        let hold = async {
            client.publication().await;
            let mut count = 1;
            // Time for more than may be sent.
            let short = Duration::from_millis(300);
            while timeout(short, client.publication()).await.is_ok() {
                count += 1;
            }
            assert_eq!(count, at_once, "{name}");
            proxy.hold_answers(false);
        };
        let (answer, ()) = join!(server.call(method, request), hold);
        assert!(!answer.to_string().contains("error"), "{answer}");
    }
}

/// A firewall can forget a connection, and then neither side learns that nothing arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn a_node_notices_that_it_hears_nothing_from_redis() {
    let redis = Redis::start().await;
    let (second, first, proxy) = one_behind_a_proxy(&redis).await;
    let mut reader = Reader::start(&[&first], "news").await;
    let mut plain = Reader::start(&[&first], "plain:1").await;
    let mut published = publish_numbers(&[&second], "news", 1..=5).await;
    reader.read_until(5).await;

    proxy.silence_subscribers();
    published.extend(publish_numbers(&[&second], "news", 6..=10).await);
    reader.read_until(10).await;
    reader.assert_has_everything(&published);
    plain.learns_of_gap().await;
    // New channels work, too.
    Client::connect(first.address())
        .await
        .subscribe("other")
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn a_channel_that_was_left_while_redis_was_away_begins_anew() {
    let redis = Redis::start().await;
    // Fewer than are published after the interruption.
    let namespaces = NAMESPACES.replace("max_recovered = 100000", "max_recovered = 5");
    let config = config().on_one_node().with_redis(&redis.url());
    let server = config.set("NAMESPACES", namespaces).start().await;
    let mut client = Client::connect(server.address()).await;
    client.subscribe("news").await;
    redis.pause().await;
    wait_until_ready(&server, false).await;
    let news = json!({ "channel": "news" });
    client.result("unsubscribe", news.clone()).await;
    redis.resume().await;
    wait_until_ready(&server, true).await;

    publish_numbers(&[&server], "news", 1..=20).await;
    let result = client.result("subscribe", news).await;
    assert_eq!(result["offset"], 20);
    server.publish("news", 21).await;
    // Not that it has missed something.
    assert_eq!(client.publication().await.1, 21);
}

/// Redis evicts keys when its memory is full, unless it is told not to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn a_history_without_its_position_is_not_used() {
    let redis = Redis::start().await;
    let (first, second) = two_nodes(&redis.url()).await;
    let mut reader = Reader::start(&[&first], "news").await;
    let evict = async || {
        let keys: Vec<String> = redis.command("KEYS *:position:news").await;
        redis.command::<()>(&format!("DEL {}", keys[0])).await;
    };
    let everything = json!({ "channel": "news", "limit": -1 });
    let published = publish_numbers(&[&first], "news", 1..=3).await;
    reader.read_until(3).await;

    evict().await;
    let later = publish_numbers(&[&second], "news", 4..=5).await;
    assert_ne!(published[0].epoch, later[0].epoch);
    // The reader may miss them, and learns that.
    reader.learns_of_gap().await;
    second.publish("news", 6).await;
    reader.read_until(6).await;
    let history = second.result("history", everything.clone()).await;
    assert_eq!(history["publications"].as_array().unwrap().len(), 3);

    evict().await;
    let history = second.result("history", everything).await;
    assert_eq!(
        (&history["offset"], &history["publications"]),
        (&json!(0), &json!([]))
    );
}

/// The server says that it has carried out an order only when every node gets it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn no_order_is_lost_while_a_node_hears_nothing() {
    let redis = Redis::start().await;
    let mut nodes = one_behind_a_proxy(&redis).await;
    let (first, second, proxy) = &nodes;
    let user = json!({ "user": "robot" });

    // Redis cannot know that the connection is dead, and still counts the listener.
    let mut robot = Client::connect_as(second.address(), "robot").await;
    proxy.silence_subscribers();
    assert_eq!(error(first, "disconnect", user.clone()).await, Some(100));
    // The node connects again after some seconds, but Redis goes on to count the dead connection.
    robot.patience = Duration::from_secs(20);
    let ((), closed) = join!(insist(first, "disconnect", &user), robot.closed());
    assert_eq!(closed.0, 3503);

    for turn in 1..=10 {
        if turn % 4 == 0 {
            // Nodes that lose Redis again and again take longer each time to come back.
            nodes = one_behind_a_proxy(&redis).await;
        }
        let (first, second, _proxy) = &nodes;
        wait_until_ready(second, true).await;
        let mut robot = Client::connect_as(second.address(), "robot").await;
        redis.cut_newest_subscriber().await;
        insist(first, "disconnect", &user).await;
        assert_eq!(robot.closed().await.0, 3503);
    }
}

/// The others do not wait for a node for ever. It cannot know what the order was, so all its clients
/// connect again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn clients_connect_again_when_their_node_has_missed_an_order() {
    let redis = Redis::start().await;
    let (first, second, proxy) = one_behind_a_proxy(&redis).await;
    let mut robot = Client::connect_as(second.address(), "robot").await;
    let mut other = Client::connect(second.address()).await;
    proxy.cut(true);
    insist(&first, "disconnect", &json!({ "user": "robot" })).await;
    proxy.cut(false);
    for client in [&mut robot, &mut other] {
        assert_eq!(client.closed().await.0, 3010);
    }

    // Nothing is missed now.
    let mut robot = Client::connect_as(second.address(), "robot").await;
    wait_until_ready(&second, true).await;
    proxy.cut(true);
    wait_until_ready(&second, false).await;
    proxy.cut(false);
    wait_until_ready(&second, true).await;
    insist(&first, "disconnect", &json!({ "user": "robot" })).await;
    assert_eq!(robot.closed().await.0, 3503);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn clients_stay_when_their_node_was_away_for_long_and_missed_no_order() {
    let redis = Redis::start().await;
    let (first, second, proxy) = one_behind_a_proxy(&redis).await;
    let mut robot = Client::connect_as(second.address(), "robot").await;
    robot.subscribe("news").await;
    insist(&first, "disconnect", &json!({ "user": "nobody" })).await;
    // The node learns with its next sign of life that this one counts.
    sleep(Duration::from_secs(4)).await;
    proxy.cut(true);
    let is_given_up = async || {
        let info = first.result("info", json!({})).await;
        info["nodes"].as_array().unwrap().len() == 1
    };
    wait_at_most(GIVE_UP_TIME, "the node is given up", is_given_up).await;
    proxy.cut(false);
    wait_until_ready(&second, true).await;
    // It would be closed at once.
    sleep(Duration::from_secs(1)).await;
    first.publish("news", 1).await;
    assert_eq!(robot.publication().await.1, 1);
}

/// It lets clients in as soon as it has started.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn a_node_notices_that_it_has_missed_an_order_before_it_reached_redis() {
    let redis = Redis::start().await;
    let proxy = Proxy::start(&redis.address()).await;
    proxy.cut(true);
    let config = config().on_one_node().with_redis(&redis.url());
    let behind = config.clone().set("REDIS_URL", proxy.url());
    let (first, second) = join!(config.start(), behind.start_unready());
    let mut robot = Client::connect_as(second.address(), "robot").await;
    insist(&first, "disconnect", &json!({ "user": "robot" })).await;
    proxy.cut(false);
    assert_eq!(robot.closed().await.0, 3010);
}

/// Redis counts the orders from the beginning then, and has as many as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn a_node_notices_that_it_has_missed_an_order_when_redis_has_lost_its_data() {
    let redis = Redis::start().await;
    let (first, second, proxy) = one_behind_a_proxy(&redis).await;
    let mut robot = Client::connect_as(second.address(), "robot").await;
    let mut other = Client::connect(first.address()).await;
    other.subscribe("plain:1").await;
    insist(&first, "disconnect", &json!({ "user": "nobody" })).await;
    // The nodes learn the number with their next sign of life.
    sleep(Duration::from_secs(4)).await;
    proxy.cut(true);
    redis.kill().await;
    redis.start_again().await;
    wait_until_ready(&first, true).await;
    insist(&first, "disconnect", &json!({ "user": "robot" })).await;
    proxy.cut(false);
    assert_eq!(robot.closed().await.0, 3010);
    // The other node has missed nothing.
    first.publish("plain:1", 1).await;
    loop {
        // It subscribes again, because something may be missing in the channel.
        let message = other.next().await;
        if message["push"]["unsubscribe"].is_object() {
            other.subscribe("plain:1").await;
            break;
        }
    }
}

/// Redis has lost the list of nodes, and one is back before the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn orders_wait_until_all_nodes_are_back() {
    let redis = Redis::start().await;
    let (first, second, proxy) = one_behind_a_proxy(&redis).await;
    let mut robot = Client::connect_as(second.address(), "robot").await;
    robot.patience = GIVE_UP_TIME;
    proxy.cut(true);
    redis.kill().await;
    redis.start_again().await;
    wait_until_ready(&first, true).await;
    let user = json!({ "user": "robot" });
    assert_eq!(error(&first, "disconnect", user.clone()).await, Some(100));
    proxy.cut(false);
    let ((), closed) = join!(insist(&first, "disconnect", &user), robot.closed());
    assert_eq!(closed.0, 3503);
}

/// The other node still knows the last status then, and first has to ask again whether it is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn who_hides_after_an_interruption_is_offline_at_once() {
    let redis = Redis::start().await;
    let (first, second, proxy) = one_behind_a_proxy(&redis).await;
    let _robot = Client::connect_as(second.address(), "robot").await;
    let mut watcher = Client::connect(first.address()).await;
    let ids = json!({ "channel": "status", "data": { "ids": ["robot"] } });
    let state = watcher.result("subscribe", ids.clone()).await;
    if state["data"]["robot"]["status"] == "offline" {
        assert_eq!(watcher.publication().await.1["robot"]["status"], "online");
    }
    proxy.cut(true);
    redis.kill().await;
    redis.start_again().await;
    wait_until_ready(&first, true).await;
    let mut newcomer = Client::connect(first.address()).await;
    let state = newcomer.result("subscribe", ids).await;
    assert_eq!(state["data"]["robot"]["status"], "online");
    let hide = json!({ "id": "robot", "hidden": true });
    first.result("status_update", hide).await;
    for client in [&mut watcher, &mut newcomer] {
        client.patience = Duration::from_secs(3);
        assert_eq!(client.publication().await.1["robot"]["status"], "offline");
    }
}

/// There can be many of them, and none is told much later than the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn all_who_went_with_their_node_are_offline_soon() {
    const COUNT: usize = 300;
    let redis = Redis::start().await;
    let config = config().on_one_node().with_redis(&redis.url());
    let config = config.set("MAX_WATCHED_STATUSES", COUNT);
    let (first, second) = join!(config.clone().start(), config.start());
    let ids: Vec<_> = (0..COUNT).map(|number| format!("robot{number}")).collect();
    let clients = ids
        .iter()
        .map(|id| Client::connect_as(second.address(), id));
    let _clients = join_all(clients).await;
    let mut watcher = Client::connect(first.address()).await;
    let request = json!({ "channel": "status", "data": { "ids": ids } });
    let mut state = watcher.result("subscribe", request).await["data"].take();
    let mut wait_for = async |status: &str| {
        while ids.iter().any(|id| state[id]["status"] != status) {
            let mut changes = watcher.publication().await.1;
            state
                .as_object_mut()
                .unwrap()
                .append(changes.as_object_mut().unwrap());
        }
    };
    wait_for("online").await;
    redis.kill().await;
    second.kill();
    redis.start_again().await;
    wait_until_ready(&first, true).await;
    let start = Instant::now();
    wait_for("offline").await;
    assert!(
        start.elapsed() < Duration::from_secs(15),
        "{:?}",
        start.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn who_is_hidden_stays_so_when_redis_forgets_it() {
    who_is_hidden_stays_so(Data::Nothing).await;
}

/// The user can have been visible when it was saved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn who_is_hidden_stays_so_when_redis_has_older_data() {
    who_is_hidden_stays_so(Data::Older).await;
}

async fn who_is_hidden_stays_so(data: Data) {
    let redis = Redis::start().await;
    let (first, second) = two_nodes(&redis.url()).await;
    let ids = ["by-token", "by-app"];
    let _clients = join!(
        async {
            let claims = json!({ "sub": ids[0], "hidden": true });
            let connect = json!({ "token": token(&claims) });
            Client::connect_with(second.address(), connect).await
        },
        async {
            let client = Client::connect_as(second.address(), ids[1]).await;
            let update = |hidden: bool| json!({ "id": ids[1], "hidden": hidden });
            if data == Data::Older {
                first.result("status_update", update(false)).await;
                redis.save().await;
            }
            first.result("status_update", update(true)).await;
            client
        }
    );
    let is_known = async || {
        let result = first.result("status", json!({ "ids": ids })).await;
        let is_known = |id: &&str| {
            let status = &result["statuses"][id];
            assert!(status["status"] == "offline" || status["hidden"] == true);
            status["status"] == "online"
        };
        ids.iter().all(is_known)
    };
    wait_until("both are online", is_known).await;
    let mut watcher = Client::connect(first.address()).await;
    let watch = json!({ "channel": "status", "data": { "ids": ids } });
    let state = watcher.result("subscribe", watch).await;
    let seems_offline = |id: &str| state["data"][id]["status"] == "offline";
    assert!(ids.into_iter().all(seems_offline), "{state}");

    redis.kill().await;
    redis.start_again().await;
    wait_until("both are online", async || {
        error(&first, "status", json!({ "ids": ids }))
            .await
            .is_none()
            && is_known().await
    })
    .await;
    select! {
        push = watcher.push() => panic!("{push}"),
        () = sleep(Duration::from_secs(1)) => {}
    }
}

/// Redis can remove what it remembers only for some time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn who_is_hidden_stays_so_when_redis_needs_memory() {
    let redis = Redis::start().await;
    let config = config().on_one_node().with_redis(&redis.url());
    let server = config.start().await;
    let ids = ["hidden", "shown"];
    for (id, hidden) in ids.into_iter().zip([true, false]) {
        let update = json!({ "id": id, "hidden": hidden });
        server.result("status_update", update).await;
    }
    redis
        .command::<()>("CONFIG SET maxmemory-policy volatile-lru")
        .await;
    redis.command::<()>("CONFIG SET maxmemory 1").await;
    let keys = async || redis.command::<Vec<String>>("KEYS *:status:*").await;
    wait_until("Redis has removed what it may", async || {
        let _ = server
            .call("publish", json!({ "channel": "news", "data": 1 }))
            .await;
        keys().await.len() == 1
    })
    .await;
    redis.command::<()>("CONFIG SET maxmemory 0").await;
    let result = server.result("status", json!({ "ids": ids })).await;
    let is_hidden = ids.map(|id| result["statuses"][id]["hidden"] == true);
    assert_eq!(is_hidden, [true, false]);
}

/// Otherwise a backend that asks again and again would keep users for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn to_ask_for_a_status_does_not_prolong_it() {
    const TIME_LEFT: i64 = 1000;
    let redis = Redis::start().await;
    let config = config().on_one_node().with_redis(&redis.url());
    let server = config.start().await;
    let update = json!({ "id": "ann", "hidden": false });
    server.result("status_update", update).await;
    let keys: Vec<String> = redis.command("KEYS *:status:ann").await;
    let [key] = &*keys else { panic!("{keys:?}") };
    let has_changed: bool = redis.command(&format!("EXPIRE {key} {TIME_LEFT}")).await;
    assert!(has_changed);
    assert_eq!(status(&server).await, "offline");
    let time_left: i64 = redis.command(&format!("TTL {key}")).await;
    assert!((1..=TIME_LEFT).contains(&time_left), "{time_left}");
}

/// During an update of the nodes, some can have another list, in which another status comes first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn watchers_learn_the_status_that_the_backend_gets_from_their_node() {
    let redis = Redis::start().await;
    let old = config().on_one_node().with_redis(&redis.url());
    let new = old.clone().set("STATUSES", "away,online");
    let (old, new) = join!(old.start(), new.start());
    let mut watcher = Client::connect(new.address()).await;
    let request = json!({ "channel": "status", "data": { "ids": ["ann"] } });
    watcher.result("subscribe", request).await;
    let mut news = async || watcher.publication().await.1["ann"]["status"].take();

    let _away = Client::connect_as(new.address(), "ann").await;
    assert_eq!(news().await, "away");
    let mut online = Client::connect_as(old.address(), "ann").await;
    let request = json!({ "status": "online" });
    online.rpc("status:set", request).await.unwrap();
    assert_eq!(news().await, "online");

    assert_eq!(status(&new).await, "away");
    assert_eq!(news().await, "away");
}

/// So many that a node writes them in several parts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn many_clients_can_leave_while_others_enter() {
    const LEAVING: usize = 400;
    const ENTERING: usize = 400;
    const USERS: usize = 50;
    let redis = Redis::start().await;
    let config = config().on_one_node().with_redis(&redis.url());
    let namespaces = "[room]
        subscribe = \"everyone\"
        presence = true";
    let server = config.set("NAMESPACES", namespaces).start().await;
    let connect = async |number: usize| {
        let claims = json!({ "sub": format!("robot{}", number % USERS) });
        let connect = json!({ "token": token(&claims) });
        let (client, result) = Client::connect_with(server.address(), connect).await;
        (client, result["client"].as_str().unwrap().to_owned())
    };
    // The node goes on to listen to the channel for this one.
    let (mut staying, id) = connect(0).await;
    staying.subscribe("room:1").await;
    let mut leaving = join_all((0..LEAVING).map(connect)).await;
    join_all(
        leaving
            .iter_mut()
            .map(|(client, _)| client.subscribe("room:1")),
    )
    .await;
    let mut entering = join_all((0..ENTERING).map(connect)).await;

    // Meanwhile the node collects what has changed.
    redis.command::<()>("CLIENT PAUSE 1500").await;
    let leave = leaving.iter_mut().map(async |(client, _)| {
        let request = json!({ "channel": "room:1" });
        client.result("unsubscribe", request).await;
    });
    let enter = entering
        .iter_mut()
        .map(|(client, _)| client.subscribe("room:1"));
    join!(join_all(leave), join_all(enter));

    let ids = entering.iter().map(|(_, id)| id.clone());
    let mut expected: Vec<_> = ids.chain([id]).collect();
    expected.sort();
    wait_until("only those who have not left are there", async || {
        let mut present = present(&server).await;
        present.sort();
        present == expected
    })
    .await;
    let request = json!({ "channel": "room:1" });
    let stats = server.result("presence_stats", request).await;
    let expected = json!({ "num_clients": ENTERING + 1, "num_users": USERS });
    assert_eq!(stats, expected);
}

/// Joins are not in the history, so nobody else could tell that some are missing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn whoever_learns_of_joins_learns_that_some_may_be_missing() {
    let redis = Redis::start().await;
    let server = config().on_one_node().with_redis(&redis.url());
    let server = server.start().await;
    let mut client = Client::connect(server.address()).await;
    client.subscribe("news").await;
    client.subscribe("room:1").await;
    assert_eq!(client.push().await["channel"], "room:1", "its own join");
    redis.cut_subscribers().await;
    let push = client.push().await;
    assert_eq!(
        (&push["channel"], &push["unsubscribe"]["code"]),
        (&json!("room:1"), &json!(2500))
    );
    server.publish("news", 1).await;
    assert_eq!(client.publication().await, ("news".to_owned(), json!(1)));
}

/// A user to whose connections the server gives these channels.
fn with_channels(channels: &[&str]) -> Value {
    let claims = json!({ "sub": "ann", "channels": channels });
    json!({ "token": token(&claims) })
}

/// A client that is let in needs its turn no longer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn nobody_waits_for_a_turn_while_others_learn_who_has_joined() {
    let redis = Redis::start().await;
    let proxy = Proxy::start(&redis.address()).await;
    let config = config().on_one_node().with_redis(&proxy.url());
    let server = config.set("MAX_CONNECTS_IN_PROGRESS", 1).start().await;
    proxy.stop_at_join();
    // It hears that it is let in only after Redis has not answered for three seconds.
    let first = Client::connect_with(server.address(), with_channels(&["room:1"]));
    let second = async {
        wait_until("a join has stopped", async || proxy.has_stopped()).await;
        let start = Instant::now();
        Client::connect(server.address()).await;
        start.elapsed()
    };
    let (_, waited) = join!(first, second);
    assert!(waited < Duration::from_secs(2), "{waited:?}");
}

/// Otherwise each short interruption would bring all of them back at the same time.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn clients_stay_in_channels_that_the_server_has_chosen() {
    const COUNT: u64 = 50;
    let redis = Redis::start().await;
    let (first, second) = two_nodes(&redis.url()).await;
    let connect = with_channels(&["news", "plain:1", "room:1"]);
    let (mut client, result) = Client::connect_with(first.address(), connect).await;
    let id = result["client"].as_str().unwrap();
    assert_eq!(client.push().await["join"]["info"]["client"], *id);
    let feed = json!({ "channel": "activity:room:1" });
    client.result("subscribe", feed).await;
    let typing = json!({ "channel": "room:1", "kind": "typing" });
    client.rpc("activity:set", typing.clone()).await.unwrap();
    let observer = Observer::start(&second).await;
    observer
        .wait_until("the client is active", Seen::is_active)
        .await;
    let known = observer.seen();

    // It does not matter how often this happens.
    for round in 0..3 {
        let numbers = round * COUNT + 1..=(round + 1) * COUNT;
        let servers = [&first, &second];
        join!(
            publish_numbers(&servers, "news", numbers.clone()),
            redis.cut_subscribers()
        );
        let mut news = Vec::new();
        let mut told = BTreeMap::<_, Vec<_>>::new();
        while news.len() < COUNT as usize || told.values().flatten().count() < 4 {
            let mut push = client.push().await;
            let channel = push["channel"].as_str().unwrap().to_owned();
            match &*channel {
                "news" => news.push(push["pub"]["data"].as_u64().expect("only messages")),
                // The other one has subscribed again, too.
                "room:1" if push["join"].is_object() || push["leave"].is_object() => {
                    let kind = if push["join"].is_object() {
                        "join"
                    } else {
                        "leave"
                    };
                    assert_ne!(push[kind]["info"]["client"], *id);
                }
                "activity:room:1" => assert!(push["pub"].is_object(), "{push}"),
                _ => told.entry(channel).or_default().push(push.take()),
            }
        }
        assert_eq!(news, Vec::from_iter(numbers), "nothing is lost");
        let position = json!({
            "recoverable": true, "positioned": true, "epoch": result["subs"]["room:1"]["epoch"],
        });
        for (channel, subscribe) in [("plain:1", json!({})), ("room:1", position)] {
            let reason = json!({ "code": 2500, "reason": "insufficient state" });
            let expected = [
                json!({ "channel": channel, "unsubscribe": reason }),
                json!({ "channel": channel, "subscribe": subscribe }),
            ];
            assert_eq!(told[channel], expected);
        }
    }

    // Nobody else has noticed anything, and what the client does goes on.
    let seen = observer.seen();
    assert_eq!((seen.typing, &seen.statuses), (1, &known.statuses));
    assert!(
        !seen.news.iter().any(|(_, client)| client == id),
        "{seen:?}"
    );
    client.rpc("activity:clear", typing).await.unwrap();
    observer
        .wait_until("nobody is typing", |seen| seen.typing == 0)
        .await;
    drop(observer);
    second.publish("plain:1", "still here").await;
    second.publish("room:1", "here too").await;
    let mut last = Vec::new();
    while last.len() < 2 {
        let push = client.push().await;
        if push["channel"] != "activity:room:1" && push["pub"].is_object() {
            last.push(push["pub"]["data"].clone());
        }
    }
    last.sort_by_key(Value::to_string);
    assert_eq!(last, ["here too", "still here"]);
    let unsubscribe = json!({ "user": "ann", "channel": "room:1" });
    second.result("unsubscribe", unsubscribe).await;
    let mut ended = Vec::new();
    while ended.len() < 2 {
        let push = client.push().await;
        if push["unsubscribe"].is_object() {
            assert_eq!(push["unsubscribe"]["code"], 2000);
            ended.push(push["channel"].clone());
        }
    }
    assert_eq!(ended, ["room:1", "activity:room:1"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn all_clients_stay_when_the_history_of_a_chosen_channel_is_lost() {
    let redis = Redis::start().await;
    // They have to wait for each other.
    let config = config().set("MAX_CONNECTS_IN_PROGRESS", 4);
    let server = config.on_one_node().with_redis(&redis.url()).start().await;
    let connect = with_channels(&["news"]);
    let mut clients = Vec::new();
    for _ in 0..2 {
        // macOS refuses more than 128 connections that nobody has accepted yet.
        let connects = (0..100).map(|_| Client::connect_with(server.address(), connect.clone()));
        clients.extend(join_all(connects).await);
    }
    let before = publish_numbers(&[&server], "news", 1..=5).await;
    for (client, _) in &mut clients {
        for number in 1..=5 {
            assert_eq!(client.publication().await.1, number);
        }
    }
    redis.kill().await;
    wait_until_ready(&server, false).await;
    redis.start_again().await;
    wait_until_ready(&server, true).await;

    let after = publish_numbers(&[&server], "news", 6..=15).await;
    for (client, _) in &mut clients {
        assert_eq!(client.push().await["unsubscribe"]["code"], 2500);
        let push = client.push().await;
        let subscribe = &push["subscribe"];
        assert_eq!(subscribe["epoch"], after[0].epoch);
        assert_ne!(subscribe["epoch"], before[0].epoch);
        // From there on it gets everything.
        let offset = subscribe["offset"].as_u64().unwrap_or(0);
        for message in after.iter().filter(|message| message.offset > offset) {
            assert_eq!(client.publication().await.1, message.number);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn a_client_connects_again_when_the_server_cannot_subscribe_it() {
    let redis = Redis::start().await;
    let server = config().on_one_node().with_redis(&redis.url());
    let server = server.start().await;
    let connect = with_channels(&["news", "plain:1"]);
    let (mut client, _) = Client::connect_with(server.address(), connect.clone()).await;
    let published = publish_numbers(&[&server], "news", 1..=3).await;
    // From now on, Redis answers everything about this channel with an error.
    let keys: Vec<String> = redis.command("KEYS *:position:news").await;
    let saved = "saved-position";
    redis
        .command::<()>(&format!("RENAME {} {saved}", keys[0]))
        .await;
    redis.command::<()>(&format!("SET {} 1", keys[0])).await;
    redis.cut_subscribers().await;
    let is_about = |push: &Value| push["channel"] == "news";
    let end = loop {
        match client.next_or_closed().await {
            Ok(message) => {
                // It would forget its position, and could not recover later.
                let push = &message["push"];
                assert!(!is_about(push) || push["pub"].is_object(), "{message}");
            }
            Err(end) => break end,
        }
    };
    assert_eq!(end, (3010, "insufficient state".to_owned()));

    redis
        .command::<()>(&format!("RENAME {saved} {}", keys[0]))
        .await;
    let mut connect = connect;
    let last = &published[1];
    connect["subs"] = json!({
        "news": { "recover": true, "epoch": last.epoch, "offset": last.offset },
    });
    let comes_back = async || {
        let mut client = Client::open(server.address()).await;
        let reply = client.call("connect", connect.clone()).await;
        let news = &reply["connect"]["subs"]["news"];
        news["recovered"] == true && news["publications"][0]["data"] == 3
    };
    wait_until("the client recovers", comes_back).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn a_node_leaves_nothing_that_nobody_needs() {
    let redis = Redis::start().await;
    let namespaces = NAMESPACES.replace("history_ttl = \"10m\"", "history_ttl = \"5s\"");
    let config = config().on_one_node().with_redis(&redis.url());
    let server = config.set("NAMESPACES", namespaces).start().await;
    let topics = async || {
        let topics: Vec<String> = redis.command("PUBSUB CHANNELS *news").await;
        topics.len()
    };
    let mut client = Client::connect(server.address()).await;
    client.subscribe("news").await;
    assert_eq!(topics().await, 1);
    let news = json!({ "channel": "news" });
    client.result("unsubscribe", news).await;
    wait_until("the node stops to listen", async || topics().await == 0).await;

    let publication = json!({ "channel": "news", "data": 1, "idempotency_key": "first" });
    server.result("publish", publication).await;
    let keys: Vec<String> = redis.command("KEYS *:news*").await;
    assert_eq!(keys.len(), 3, "position, messages and idempotency key");
    assert!(keys.iter().any(|key| key.ends_with(":history:news")));
    for key in keys {
        // It can be over already, which is another number.
        let time_left: i64 = redis.command(&format!("PTTL {key}")).await;
        assert_ne!(time_left, -1, "{key} stays for ever");
    }
    let histories = async || {
        let histories: Vec<String> = redis.command("KEYS *:history:news").await;
        histories.len()
    };
    wait_until("the message is gone", async || histories().await == 0).await;
}

/// Otherwise somebody could invent channels faster than the backend learns about them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn channels_that_are_empty_again_are_not_kept_for_the_backend() {
    const COUNT: usize = 100;
    let redis = Redis::start().await;
    let namespaces = "[default]\nsubscribe = \"everyone\"\nwebhooks = true";
    let secret = BASE64_STANDARD.encode([7; 32]);
    let config = config().on_one_node().with_redis(&redis.url());
    let config = config
        .set("NAMESPACES", namespaces)
        .set("REDIS_PREFIX", "test")
        .set("WEBHOOK_URL", "http://127.0.0.1:1/")
        .set("WEBHOOK_SECRETS", format!("whsec_{secret}"));
    let server = config.start().await;
    let mut client = Client::connect(server.address()).await;
    client.subscribe("news").await;
    for number in 0..COUNT {
        let channel = format!("other-{number}");
        client.subscribe(&channel).await;
        let request = json!({ "channel": channel });
        client.result("unsubscribe", request).await;
    }
    // In one look, because the node takes what is due, and gives it back when it could not tell the
    // backend.
    let kept = async || -> Vec<String> {
        let look = "ZUNION 2 test:events:due test:events:taken";
        redis.command(look).await
    };
    let has_news = async || kept().await.iter().any(|thing| thing == "o:news");
    wait_until("the channel with a client is kept", has_news).await;
    // Besides `news`, a few can have been looked at while the client was there.
    let kept = kept().await;
    assert!(kept.len() < COUNT / 4, "{kept:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "needs TEST_REDIS_IMAGE"]
async fn the_backend_learns_again_who_is_there_when_redis_has_lost_its_data() {
    let redis = Redis::start().await;
    let backend = WebhookBackend::default();
    let config = backend.start().await.on_one_node();
    let config = config.with_redis(&redis.url());
    let (first, second) = join!(config.clone().start(), config.start());
    // Clients stay in a channel that the server has chosen, without subscribing again.
    let connect = with_channels(&["room"]);
    let (mut client, _) = Client::connect_with(first.address(), connect.clone()).await;
    let _other = Client::connect_with(second.address(), connect).await;
    client.subscribe("left").await;
    let (online, occupied) = (&["user.online"][..], &["channel.occupied"][..]);
    backend
        .learns(&[("ann", online), ("room", occupied), ("left", occupied)])
        .await;

    redis.kill().await;
    wait_until_ready(&first, false).await;
    let left = json!({ "channel": "left" });
    client.result("unsubscribe", left).await;
    redis.start_again().await;
    // Nobody remembers that `left` was there.
    backend
        .learns(&[
            ("ann", &["user.online", "user.online"]),
            ("room", &["channel.occupied", "channel.occupied"]),
            ("left", occupied),
        ])
        .await;
}
