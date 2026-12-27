use std::{
    future::pending,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    select,
    sync::watch,
};

/// How the message starts that a client has joined a channel, in a command for Redis: its kind,
/// no offset and no epoch, as in `src/node/redis/messages.rs`.
const JOIN: &[u8] = b"\r\nj 0  ";

/// Stands between a node and Redis.
pub struct Proxy {
    port: u16,
    /// Connections with a lower number that listen to topics are silent.
    silent_below: watch::Sender<usize>,
    opened: Arc<watch::Sender<usize>>,
    is_cut: Arc<watch::Sender<bool>>,
    stops_at_join: Arc<AtomicBool>,
    /// Whether everything from Redis waits.
    is_held: watch::Sender<bool>,
}

impl Proxy {
    pub async fn start(target: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let silent_below = watch::Sender::new(0);
        let opened = Arc::new(watch::Sender::new(0));
        let is_cut = Arc::new(watch::Sender::new(false));
        let stops_at_join = Arc::new(AtomicBool::new(false));
        let is_held = watch::Sender::new(false);
        let held = is_held.subscribe();
        let (silent, count, cut, stops, target) = (
            silent_below.subscribe(),
            Arc::clone(&opened),
            Arc::clone(&is_cut),
            Arc::clone(&stops_at_join),
            target.to_owned(),
        );
        tokio::spawn(async move {
            while let Ok((node, _)) = listener.accept().await {
                let number = *count.borrow();
                count.send_replace(number + 1);
                let mut cut = cut.subscribe();
                if !*cut.borrow()
                    && let Ok(redis) = TcpStream::connect(&target).await
                {
                    let (silent, held) = (silent.clone(), held.clone());
                    let stops = Arc::clone(&stops);
                    tokio::spawn(async move {
                        select! {
                            () = forward(node, redis, number, silent, &stops, held) => {}
                            _ = cut.wait_for(|is_cut| *is_cut) => {}
                        }
                    });
                }
            }
        });
        Self {
            port,
            silent_below,
            opened,
            is_cut,
            stops_at_join,
            is_held,
        }
    }

    pub fn url(&self) -> String {
        format!("redis://127.0.0.1:{}", self.port)
    }

    /// Closes all connections and refuses new ones, or no longer does that.
    pub fn cut(&self, is_cut: bool) {
        self.is_cut.send_replace(is_cut);
    }

    /// From now on nothing passes on the open connections that bring messages, and neither side is
    /// told. That is what a firewall does that has forgotten a connection.
    pub fn silence_subscribers(&self) {
        self.silent_below.send_replace(*self.opened.borrow());
    }

    /// Stops the connection on which a node tells next that a client has joined a channel.
    pub fn stop_at_join(&self) {
        self.stops_at_join.store(true, SeqCst);
    }

    /// Whether that has happened since [`Self::stop_at_join`].
    pub fn has_stopped(&self) -> bool {
        !self.stops_at_join.load(SeqCst)
    }

    /// Lets everything from Redis wait, or no longer does that.
    pub fn hold_answers(&self, is_held: bool) {
        self.is_held.send_replace(is_held);
    }
}

async fn forward(
    node: TcpStream,
    redis: TcpStream,
    number: usize,
    silent: watch::Receiver<usize>,
    stops_at_join: &AtomicBool,
    mut held: watch::Receiver<bool>,
) {
    let is_subscriber = AtomicBool::new(false);
    let (mut from_node, mut to_node) = node.into_split();
    let (mut from_redis, mut to_redis) = redis.into_split();
    let pass = async || {
        let mut silent = silent.clone();
        let may_pass = |below: &usize| number >= *below || !is_subscriber.load(SeqCst);
        silent.wait_for(may_pass).await.is_ok()
    };
    let requests = async {
        let mut buffer = vec![0; 64 * 1024];
        while let Ok(count @ 1..) = from_node.read(&mut buffer).await {
            let bytes = &buffer[..count];
            if bytes.windows(9).any(|word| word == b"SUBSCRIBE") {
                is_subscriber.store(true, SeqCst);
            }
            let is_join = bytes.windows(JOIN.len()).any(|start| start == JOIN);
            if is_join && stops_at_join.swap(false, SeqCst) {
                pending::<()>().await;
            }
            if !pass().await || to_redis.write_all(bytes).await.is_err() {
                break;
            }
        }
    };
    let answers = async {
        let mut buffer = vec![0; 64 * 1024];
        while let Ok(count @ 1..) = from_redis.read(&mut buffer).await {
            let _ = held.wait_for(|is_held| !is_held).await;
            if !pass().await || to_node.write_all(&buffer[..count]).await.is_err() {
                break;
            }
        }
    };
    select! {
        () = requests => {}
        () = answers => {}
    }
}
