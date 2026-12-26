//! Whether the server knows who is in each channel, after many clients came and went.

use std::{thread, time::Instant};

use crate::{
    http::ApiClient,
    options::{Action, Options},
    protocol::channel_name,
};

/// Returns how many channels have a presence that is not what the clients did last. Several nodes
/// may need a moment to agree. Returns `None` if no client has changed its subscription.
pub fn count_wrong_channels(options: &Options) -> anyhow::Result<Option<usize>> {
    if options.plan.action != Action::ChangeSubscription {
        return Ok(None);
    }
    let mut api = ApiClient::connect(options.api_address(), &options.api_key)?;
    let deadline = Instant::now() + options.patience;
    let mut wrong: Vec<_> = expected_clients(options).into_iter().enumerate().collect();
    loop {
        let mut still_wrong = Vec::new();
        for (channel, expected) in wrong {
            let name = channel_name(channel as u64);
            let all = api.ask("presence", &name)?;
            let listed = all["presence"].as_object().map(|clients| clients.len());
            let stats = api.ask("presence_stats", &name)?;
            let counted = stats["num_clients"].as_u64();
            if listed != Some(expected) || counted != Some(expected as u64) {
                still_wrong.push((channel, expected));
            }
        }
        wrong = still_wrong;
        if wrong.is_empty() || Instant::now() > deadline {
            return Ok(Some(wrong.len()));
        }
        thread::sleep(options.patience / 20);
    }
}

/// How many clients are in each channel at the end.
fn expected_clients(options: &Options) -> Vec<usize> {
    let plan = &options.plan;
    let turns = options.turns(plan.rate);
    let mut clients = vec![0; plan.channels as usize];
    for actor in 0..plan.actors {
        let turns = turns.saturating_sub(actor).div_ceil(plan.actors);
        let is_in = turns == 0 || plan.is_in_channel(turns - 1, actor);
        clients[(actor % plan.channels) as usize] += usize::from(is_in);
    }
    clients
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_who_is_there_at_the_end() {
        let expected = |rate: u64| {
            let line = format!(
                "presence --channels 2 --subscribers 2 --warm-up 1 --seconds 1 --rate {rate}"
            );
            let arguments = line.split_whitespace().map(str::to_owned);
            expected_clients(&Options::from_arguments(arguments).unwrap())
        };
        assert_eq!(expected(0), [2, 2]);
        // The first client of the first channel has left, and that of the second one too.
        assert_eq!(expected(1), [1, 1]);
        // Then the others stay for a round.
        assert_eq!(expected(2), [1, 1]);
        // The first client of the first channel is back and the second one is still there.
        assert_eq!(expected(3), [2, 2]);
    }
}
