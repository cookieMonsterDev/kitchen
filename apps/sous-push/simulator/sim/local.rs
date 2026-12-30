//! Each service on a port of its own on this machine, for tests and for a first try without the
//! names of the real ones.

use std::{
    io,
    net::{Ipv4Addr, SocketAddr},
};

use super::{Place, Simulator, behaviour::Service};

/// The URLs of the services.
pub struct Local {
    pub apns: String,
    pub apns_sandbox: String,
    /// Also has the login of Google, at `/token`.
    pub fcm: String,
    pub web_push: String,
    /// Has only HTTP/1.1.
    pub small_push_server: String,
}

impl Simulator {
    pub async fn listen_locally(&mut self) -> io::Result<Local> {
        Ok(Local {
            apns: self.url(Place::One(Service::Apns)).await?,
            apns_sandbox: self.url(Place::One(Service::ApnsSandbox)).await?,
            fcm: self.url(Place::One(Service::Fcm)).await?,
            web_push: self.url(Place::One(Service::WebPush)).await?,
            small_push_server: self.url(Place::Http1(Service::WebPush)).await?,
        })
    }

    async fn url(&mut self, place: Place) -> io::Result<String> {
        let address = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let address = self.listen(address, place).await?;
        Ok(format!("https://{address}"))
    }
}
