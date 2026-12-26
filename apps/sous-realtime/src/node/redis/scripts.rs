//! What Redis does in one step. Each script has a file with the same name, and shares what is in
//! `lib` with others.

use std::sync::OnceLock;

use redis::Cmd;

pub struct Script {
    /// The first line, which says what Redis does with the script when its memory is full.
    header: &'static str,
    parts: &'static [&'static str],
    /// The body, and the hash by which Redis knows it.
    texts: OnceLock<(String, String)>,
}

macro_rules! scripts {
    ($($header:literal { $($name:ident = $($file:literal)+;)* })*) => {
        $($(pub static $name: Script = Script {
            header: $header,
            parts: &[$(include_str!(concat!("scripts/", $file, ".lua"))),+],
            texts: OnceLock::new(),
        };)*)*

        pub static ALL: &[&Script] = &[$($(&$name),*),*];
    };
}

scripts! {
    // Redis refuses it when its memory is full.
    "#!lua" {
    PUBLISH = "lib/time" "lib/history" "publish";
    }
    // Redis refuses it then only if the channel is new.
    "" {
    RECOVER = "lib/time" "lib/history" "recover";
    HISTORY = "lib/time" "lib/history" "history";
    }
    // Nodes need these also then. They write little, about nodes and about clients that are there.
    "#!lua flags=allow-oom" {
    REGISTER = "lib/time" "lib/parts" "lib/nodes" "register";
    BEAT = "lib/time" "lib/parts" "lib/nodes" "beat";
    CLAIM = "lib/time" "lib/parts" "claim";
    TELL_NODES = "lib/parts" "tell-nodes";
    NODES = "lib/parts" "nodes";
    LEAVE = "lib/time" "lib/parts" "lib/nodes" "leave";
    RELEASE = "lib/parts" "release";
    CLEAR_UP = "lib/time" "lib/parts" "lib/presence" "lib/activity" "lib/events" "lib/occupied"
        "lib/status" "clear-up";
    ENTER = "lib/parts" "lib/presence" "enter";
    EXIT = "lib/parts" "lib/presence" "exit";
    PRESENCE = "lib/parts" "presence";
    PRESENCE_STATS = "lib/parts" "lib/presence" "presence-stats";
    ACT = "lib/parts" "lib/activity" "act";
    FOLLOW = "lib/parts" "follow";
    SET_STATUS = "lib/time" "lib/parts" "lib/events" "lib/status" "set-status";
    STATUS = "lib/time" "lib/parts" "lib/events" "lib/status" "status";
    WATCH = "lib/time" "lib/parts" "lib/events" "lib/status" "watch";
    OCCUPY = "lib/time" "lib/parts" "lib/events" "lib/occupied" "occupy";
    TAKE_EVENTS = "lib/time" "lib/parts" "lib/events" "take-events";
    GIVE_BACK = "lib/time" "lib/parts" "lib/events" "give-back";
    }
}

impl Script {
    pub fn body(&self) -> &str {
        &self.texts().0
    }

    /// Calls the script with these keys. The arguments follow. The connection has loaded it.
    pub fn call(&self, keys: &[&str]) -> Cmd {
        let mut command = redis::cmd("EVALSHA");
        command.arg(&self.texts().1).arg(keys.len()).arg(keys);
        command
    }

    fn texts(&self) -> &(String, String) {
        self.texts.get_or_init(|| {
            let body = format!("{}\n{}", self.header, self.parts.join("\n"));
            let hash = redis::Script::new(&body).get_hash().to_owned();
            (body, hash)
        })
    }
}
