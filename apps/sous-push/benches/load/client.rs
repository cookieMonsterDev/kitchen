//! A connection to the server under test, which carries one request at a time.

use anyhow::{Context, bail};
use bytes::Bytes;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

pub struct Client {
    server: String,
    protocol: Protocol,
    /// A new one is opened after a failure.
    connection: Option<Connection>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Protocol {
    Http1,
    Grpc,
}

enum Connection {
    Http1(http1::SendRequest<Full<Bytes>>),
    Http2(h2::client::SendRequest<Bytes>),
}

pub struct Answer {
    pub status: StatusCode,
    pub body: Bytes,
}

impl Client {
    pub fn new(server: &str, protocol: Protocol) -> Self {
        Self {
            server: server.to_owned(),
            protocol,
            connection: None,
        }
    }

    pub async fn send(&mut self, request: Request<Vec<u8>>) -> anyhow::Result<Answer> {
        let mut connection = match self.connection.take() {
            Some(connection) => connection,
            None => self.connect().await?,
        };
        let answer = match &mut connection {
            Connection::Http1(sender) => {
                sender.ready().await?;
                let answer = sender.send_request(request.map(Full::from)).await?;
                let (head, body) = answer.into_parts();
                Answer {
                    status: head.status,
                    body: body.collect().await?.to_bytes(),
                }
            }
            Connection::Http2(sender) => call(sender, request).await?,
        };
        self.connection = Some(connection);
        Ok(answer)
    }

    async fn connect(&self) -> anyhow::Result<Connection> {
        let stream = TcpStream::connect(&self.server).await;
        let stream = stream.with_context(|| format!("cannot connect to {}", self.server))?;
        stream.set_nodelay(true)?;
        Ok(match self.protocol {
            Protocol::Http1 => {
                let (sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
                tokio::spawn(connection);
                Connection::Http1(sender)
            }
            Protocol::Grpc => {
                let (sender, connection) = h2::client::handshake(stream).await?;
                tokio::spawn(connection);
                Connection::Http2(sender)
            }
        })
    }
}

/// Makes a call of gRPC. Its failures become the status 500.
async fn call(
    sender: &mut h2::client::SendRequest<Bytes>,
    request: Request<Vec<u8>>,
) -> anyhow::Result<Answer> {
    let (head, body) = request.into_parts();
    let mut sender = sender.clone().ready().await?;
    let (answer, mut stream) = sender.send_request(Request::from_parts(head, ()), false)?;
    stream.send_data(body.into(), true)?;

    let answer: Response<h2::RecvStream> = answer.await?;
    let (head, mut content) = answer.into_parts();
    let mut body = Vec::new();
    while let Some(data) = content.data().await {
        let data = data?;
        content.flow_control().release_capacity(data.len())?;
        body.extend(data);
    }
    let trailers = content.trailers().await?.unwrap_or_default();
    // A call that failed at once has it in the headers.
    let status = trailers
        .get("grpc-status")
        .or(head.headers.get("grpc-status"));
    let Some(status) = status else {
        bail!("an answer without a status, {}", head.status);
    };
    let is_success = status == "0";
    Ok(Answer {
        status: match is_success {
            true => head.status,
            false => StatusCode::INTERNAL_SERVER_ERROR,
        },
        body: match is_success {
            true => body.into(),
            false => Bytes::from(format!("{trailers:?}")),
        },
    })
}

#[cfg(test)]
mod tests {
    use axum::{Router, routing::post};
    use http::{HeaderMap, HeaderValue};
    use tokio::net::TcpListener;

    use super::*;

    fn request(body: &str) -> Request<Vec<u8>> {
        let request = Request::post("http://server/echo").header("host", "server");
        request.body(body.into()).unwrap()
    }

    #[tokio::test]
    async fn connects_again_after_a_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let mut client = Client::new(&address, Protocol::Http1);
        let refused = tokio::spawn(async move {
            drop(listener.accept().await.unwrap());
            listener
        });
        assert!(client.send(request("a")).await.is_err());

        let listener = refused.await.unwrap();
        let router = Router::new().route("/echo", post(async |body: String| body));
        tokio::spawn(axum::serve(listener, router).into_future());
        for body in ["b", "c"] {
            let answer = client.send(request(body)).await.unwrap();
            assert_eq!((answer.status, answer.body), (StatusCode::OK, body.into()));
        }
    }

    #[tokio::test]
    async fn a_call_succeeds_only_with_the_status_zero() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut connection = h2::server::handshake(stream).await.unwrap();
            for status in ["0", "8"] {
                let (_, mut respond) = connection.accept().await.unwrap().unwrap();
                let mut answer = respond.send_response(Response::new(()), false).unwrap();
                answer.send_data("reply".into(), false).unwrap();
                let status = HeaderValue::from_static(status);
                let trailers = HeaderMap::from_iter([("grpc-status".parse().unwrap(), status)]);
                answer.send_trailers(trailers).unwrap();
            }
            while connection.accept().await.is_some() {}
        });

        let mut client = Client::new(&address, Protocol::Grpc);
        let answer = client.send(request("a")).await.unwrap();
        assert_eq!(
            (answer.status, answer.body),
            (StatusCode::OK, "reply".into())
        );
        let answer = client.send(request("a")).await.unwrap();
        assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR);
    }
}
