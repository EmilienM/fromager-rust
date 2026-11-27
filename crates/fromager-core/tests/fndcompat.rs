//! Tests for the fnd-compatible remote wheel cache gate.

use std::sync::{Arc, Mutex};

use fromager_core::fndcompat::WheelCache;
use fromager_core::netrc::Netrc;
use fromager_core::pytarget::PyTarget;
use pep440_rs::Version;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// The wheel the authenticated cache publishes.
const WHEEL: &str = "stub_pkg-1.0.0-0-py3-none-any.whl";
/// `Basic base64("user:secret")`, the header a matching netrc entry produces.
const AUTHORIZATION: &str = "Basic dXNlcjpzZWNyZXQ=";

fn version(text: &str) -> Version {
    text.parse().unwrap()
}

/// A PEP 691 page publishing [`WHEEL`].
fn page() -> String {
    format!(
        "{{\"meta\": {{\"api-version\": \"1.0\"}}, \"name\": \"stub-pkg\", \"files\": [{{\"filename\": \"{WHEEL}\", \"url\": \"https://cache.test/files/{WHEEL}\", \"hashes\": {{\"sha256\": \"aa\"}}}}]}}"
    )
}

/// Start a server that answers 200 only when the request carries `expected`
/// as its Authorization header, and records the header of every request.
async fn serve_requiring_auth(expected: &'static str) -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let headers = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&headers);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut request = Vec::new();
            let mut buffer = [0_u8; 1024];
            loop {
                match socket.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        request.extend_from_slice(&buffer[..read]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                }
            }
            let text = String::from_utf8_lossy(&request);
            let authorization = text.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("authorization")
                    .then(|| value.trim().to_owned())
            });
            recorded.lock().unwrap().push(authorization.clone());
            let (status, body) = if authorization.as_deref() == Some(expected) {
                ("200 OK", page())
            } else {
                ("401 Unauthorized", String::new())
            };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/vnd.pypi.simple.v1+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(body.as_bytes()).await;
            let _ = socket.shutdown().await;
        }
    });
    (url, headers)
}

#[tokio::test]
async fn test_cache_gate_sends_netrc_basic_auth() {
    // Arrange: a netrc entry for the cache host and a server that demands it.
    let (url, headers) = serve_requiring_auth(AUTHORIZATION).await;
    let netrc = Netrc::parse("machine 127.0.0.1 login user password secret");
    let cache = WheelCache::with_netrc(url, netrc);

    // Act
    let found = cache
        .find(
            "stub-pkg",
            &version("1.0.0"),
            "0",
            PyTarget::parse("cp312").unwrap(),
        )
        .await
        .unwrap();

    // Assert: the request authenticated, so the server answered with the page
    // and the gate selected the wheel.
    assert!(
        found.is_some(),
        "the authenticated cache must serve the wheel"
    );
    let headers = headers.lock().unwrap().clone();
    assert!(!headers.is_empty(), "the gate must send a request");
    assert!(
        headers
            .iter()
            .all(|header| header.as_deref() == Some(AUTHORIZATION)),
        "every request must carry the netrc credentials, got: {headers:?}"
    );
}

#[tokio::test]
async fn test_cache_gate_sends_no_auth_without_netrc() {
    // Arrange: NETRC points at a file that does not exist, so there are no
    // credentials for any host.
    let (url, headers) = serve_requiring_auth(AUTHORIZATION).await;
    let root = TempDir::new().unwrap();
    let netrc = Netrc::load_file(&root.path().join("missing-netrc"));
    let cache = WheelCache::with_netrc(url, netrc);

    // Act
    let found = cache
        .find(
            "stub-pkg",
            &version("1.0.0"),
            "0",
            PyTarget::parse("cp312").unwrap(),
        )
        .await
        .unwrap();

    // Assert: the unauthenticated requests are rejected, so the gate misses,
    // and no request carried an Authorization header.
    assert!(found.is_none(), "an unauthenticated cache is a miss");
    let headers = headers.lock().unwrap().clone();
    assert!(!headers.is_empty(), "the gate must send a request");
    assert!(
        headers.iter().all(Option::is_none),
        "an absent netrc must send no credentials, got: {headers:?}"
    );
}
