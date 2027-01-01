//! A request in flight must fail as soon as the connection is gone, not
//! wait for its timeout (#56).

use rstmdb_client::{Client, ClientError, ConnectionConfig};
use rstmdb_protocol::{Decoder, Encoder, Operation, Request, Response};
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// What the fake server does with the first request after HELLO.
#[derive(Clone, Copy)]
enum OnRequest {
    /// Close the connection without answering.
    Close,
    /// Answer with bytes that are not a frame.
    Garbage,
}

/// A server that completes the HELLO handshake, then misbehaves.
async fn fake_server(on_request: OnRequest) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut decoder = Decoder::new();
        let mut buf = vec![0u8; 4096];
        loop {
            let n = stream.read(&mut buf).await.unwrap();
            if n == 0 {
                return;
            }
            decoder.extend(&buf[..n]);
            while let Some(frame) = decoder.decode_frame().unwrap() {
                let request: Request = serde_json::from_slice(&frame.payload).unwrap();
                if request.op == Operation::Hello {
                    let hello = Response::ok(&request.id, serde_json::json!({}));
                    let encoded = Encoder::encode_response(&hello).unwrap();
                    stream.write_all(&encoded).await.unwrap();
                    continue;
                }
                match on_request {
                    OnRequest::Close => return,
                    OnRequest::Garbage => {
                        stream
                            .write_all(b"this is not a frame at all....")
                            .await
                            .unwrap();
                        // Keep the socket open: only the bad data can end the read loop.
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        return;
                    }
                }
            }
        }
    });
    addr
}

const TIMEOUT: Duration = Duration::from_secs(30);

async fn connect(addr: SocketAddr) -> Client {
    let client = Client::new(ConnectionConfig::new(addr).with_request_timeout(TIMEOUT));
    client.connect().await.unwrap();
    let conn = client.connection();
    tokio::spawn(async move {
        let _ = conn.read_loop().await;
    });
    client
}

/// Runs `ping` and returns its error and how long it took (bounded well
/// below the request timeout, so a hang fails the test rather than it).
async fn failing_ping(client: &Client) -> (ClientError, Duration) {
    let start = Instant::now();
    let result = tokio::time::timeout(Duration::from_secs(5), client.ping())
        .await
        .expect("the request waited for its timeout after the connection was gone");
    (result.expect_err("the request succeeded"), start.elapsed())
}

#[tokio::test]
async fn request_fails_fast_when_the_server_closes_the_connection() {
    let client = connect(fake_server(OnRequest::Close).await).await;
    let (err, took) = failing_ping(&client).await;
    assert!(
        matches!(err, ClientError::ConnectionClosed),
        "{err:?} after {took:?}"
    );

    // Later requests fail at once too.
    let (err, _) = failing_ping(&client).await;
    assert!(
        matches!(
            err,
            ClientError::NotConnected | ClientError::ConnectionClosed
        ),
        "{err:?}"
    );
    assert!(!client.is_connected());
}

#[tokio::test]
async fn request_fails_fast_when_the_server_sends_garbage() {
    let client = connect(fake_server(OnRequest::Garbage).await).await;
    let (err, took) = failing_ping(&client).await;
    assert!(
        matches!(err, ClientError::ConnectionClosed),
        "{err:?} after {took:?}"
    );
    assert!(!client.is_connected());
}
