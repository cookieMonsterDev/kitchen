//! Tells where the program panicked, but not the text of the panic. That can quote a message, an address or
//! a key.

use std::panic::{self, Location};

use tracing::error;

/// Replaces the hook of the standard library, which prints the text.
pub fn hide_texts() {
    panic::set_hook(Box::new(|panic| {
        let place = panic.location().map(Location::to_string);
        let place = place.unwrap_or_default();
        if tracing::dispatcher::has_been_set() {
            error!(place, "sous-push made a mistake");
        } else {
            eprintln!("sous-push: made a mistake at {place}");
        }
    }));
}

#[cfg(test)]
mod tests {
    use std::{env, process::Command};

    use kitchen_telemetry::testing::Logs;

    use super::*;

    const SECRET: &str = "the text of a message";
    const IN_CHILD: &str = "SOUS_PUSH_TEST_PANICS";

    /// The hook is that of the whole process, so this test has one of its own.
    #[test]
    fn a_panic_is_logged_with_its_place_and_without_its_text() {
        if env::var_os(IN_CHILD).is_some() {
            return panic_twice();
        }
        let name = "panics::tests::a_panic_is_logged_with_its_place_and_without_its_text";
        let mut child = Command::new(env::current_exe().unwrap());
        let child = child.args(["--exact", name, "--nocapture"]);
        let output = child.env(IN_CHILD, "1").output().unwrap();
        let text = [output.stdout, output.stderr].map(|text| String::from_utf8(text).unwrap());
        let text = text.concat();
        assert!(output.status.success(), "{text}");
        assert!(text.contains("made a mistake at apps/sous-push/src/panics.rs:"));
        assert!(!text.contains(SECRET), "{text}");
    }

    fn panic_twice() {
        hide_texts();
        let fail = || panic::catch_unwind(|| panic!("{SECRET}")).unwrap_err();
        // Before the logs exist, and with them.
        fail();
        let (logs, _guards) = Logs::collect();
        fail();
        let lines = logs.lines();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("ERROR"), "{lines:?}");
        assert!(lines[0].contains("src/panics.rs:"), "{lines:?}");
        assert!(!lines[0].contains(SECRET), "{lines:?}");
    }
}
