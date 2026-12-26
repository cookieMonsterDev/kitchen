use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

/// Answers one request with this status and these headers, and stops listening.
pub async fn answer_once(listener: TcpListener, head: &str) {
    let (mut stream, _) = listener.accept().await.unwrap();
    drop(listener);
    let _ = stream.read(&mut [0; 1024]).await.unwrap();
    let response = format!("HTTP/1.1 {head}\r\nContent-Length: 0\r\n\r\n");
    stream.write_all(response.as_bytes()).await.unwrap();
}
