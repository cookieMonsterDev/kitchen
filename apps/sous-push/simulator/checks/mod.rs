mod apns;
mod apns_channels;
mod behaviour;
mod client;
mod control;
mod fcm;
mod harmonyos;
mod hms;
mod setup;
mod ubuntu_touch;
mod web_push;
mod wns;

use std::sync::{Arc, LazyLock};

use crate::sim::{
    Simulator,
    behaviour::Behaviour,
    credentials::Credentials,
    local::Local,
    record::{Keep, Outcome},
};

/// Making the RSA key takes long.
static CREDENTIALS: LazyLock<Arc<Credentials>> =
    LazyLock::new(|| Arc::new(Credentials::generate()));

async fn simulator(behaviour: Behaviour) -> (Simulator, Local) {
    let mut simulator = Simulator::new(Arc::clone(&CREDENTIALS), behaviour, Keep::All);
    let local = simulator.listen_locally().await.unwrap();
    (simulator, local)
}

/// The notes so far, without the services and counts.
fn notes(simulator: &Simulator) -> Vec<String> {
    let notes = simulator.records().take_notes();
    notes.into_iter().map(|note| note.text).collect()
}

fn outcomes(simulator: &Simulator) -> Vec<Outcome> {
    let requests = simulator.records().requests();
    requests.iter().map(|request| request.outcome).collect()
}
