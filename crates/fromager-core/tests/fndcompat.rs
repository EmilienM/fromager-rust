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

/// `Basic base64("cacheuser:cachepass")`, the cache host's credentials.
const CACHE_AUTHORIZATION: &str = "Basic Y2FjaGV1c2VyOmNhY2hlcGFzcw==";
/// `Basic base64("blobuser:blobpass")`, the blob host's credentials.
const BLOB_AUTHORIZATION: &str = "Basic YmxvYnVzZXI6YmxvYnBhc3M=";
/// The wheel the blob host serves.
const BLOB_FILENAME: &str = "stub_pkg-1.0.0-0-py3-none-any.whl";

/// Start a server on `bind` answering every request with `body`, recording each
/// request's Authorization header.
async fn serve_recording_on(
    bind: &str,
    body: Vec<u8>,
) -> (String, Arc<Mutex<Vec<Option<String>>>>) {
    let listener = TcpListener::bind(bind).await.unwrap();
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
            recorded.lock().unwrap().push(authorization);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&body).await;
            let _ = socket.shutdown().await;
        }
    });
    (url, headers)
}

/// Hex-encoded SHA-256 of `bytes`.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A PEP 691 page whose single wheel lives on `blob_base`.
fn blob_page(blob_base: &str, digest: &str) -> String {
    format!(
        "{{\"meta\": {{\"api-version\": \"1.0\"}}, \"name\": \"stub-pkg\", \"files\": [{{\"filename\": \"{BLOB_FILENAME}\", \"url\": \"{blob_base}/files/{BLOB_FILENAME}\", \"hashes\": {{\"sha256\": \"{digest}\"}}}}]}}"
    )
}

/// Find the cached wheel and download its blob into a fresh directory.
async fn find_and_download(
    cache: &WheelCache,
) -> (Option<fromager_core::index::CachedWheel>, Vec<u8>, TempDir) {
    let cached = cache
        .find(
            "stub-pkg",
            &version("1.0.0"),
            "0",
            PyTarget::parse("cp312").unwrap(),
        )
        .await
        .unwrap();
    let dir = TempDir::new().unwrap();
    let bytes = match &cached {
        Some(cached) => {
            let dest = dir.path().join(BLOB_FILENAME);
            cache.download(cached, &dest).await.unwrap();
            std::fs::read(&dest).unwrap()
        }
        None => Vec::new(),
    };
    (cached, bytes, dir)
}

#[tokio::test]
async fn test_blob_download_uses_each_hosts_own_credentials() {
    // Arrange: the cache page is served from 127.0.0.1 and points its blob URL
    // at a second local server on 127.0.0.2, each with its own netrc entry.
    let wheel = b"cached wheel from the blob host".to_vec();
    let digest = sha256_hex(&wheel);
    let (blob_base, blob_headers) = serve_recording_on("127.0.0.2:0", wheel.clone()).await;
    let page = blob_page(&blob_base, &digest);
    let (cache_base, cache_headers) = serve_recording_on("127.0.0.1:0", page.into_bytes()).await;
    let netrc = Netrc::parse(
        "machine 127.0.0.1 login cacheuser password cachepass\n\
         machine 127.0.0.2 login blobuser password blobpass\n",
    );
    let cache = WheelCache::with_netrc(cache_base, netrc);

    // Act
    let (cached, bytes, _dir) = find_and_download(&cache).await;

    // Assert: the cache host gets only its own credentials and the blob host
    // gets only its own, even though both are configured in one netrc file.
    assert!(cached.is_some(), "the cache page must yield a wheel");
    assert_eq!(bytes, wheel, "the blob must be downloaded and verified");
    assert_eq!(
        cache_headers.lock().unwrap().clone(),
        vec![Some(CACHE_AUTHORIZATION.to_owned())],
        "the cache page host must receive its own credentials"
    );
    assert_eq!(
        blob_headers.lock().unwrap().clone(),
        vec![Some(BLOB_AUTHORIZATION.to_owned())],
        "the blob host must receive its own credentials"
    );
}

#[tokio::test]
async fn test_blob_download_does_not_leak_the_cache_host_credentials() {
    // Arrange: only the cache host has a netrc entry. The blob host is a
    // third-party host and must receive no Authorization header at all.
    let wheel = b"cached wheel from the blob host".to_vec();
    let digest = sha256_hex(&wheel);
    let (blob_base, blob_headers) = serve_recording_on("127.0.0.2:0", wheel.clone()).await;
    let page = blob_page(&blob_base, &digest);
    let (cache_base, cache_headers) = serve_recording_on("127.0.0.1:0", page.into_bytes()).await;
    let netrc = Netrc::parse("machine 127.0.0.1 login cacheuser password cachepass\n");
    let cache = WheelCache::with_netrc(cache_base, netrc);

    // Act
    let (cached, bytes, _dir) = find_and_download(&cache).await;

    // Assert: the cache host's credentials stay on the cache host.
    assert!(cached.is_some());
    assert_eq!(bytes, wheel);
    assert_eq!(
        cache_headers.lock().unwrap().clone(),
        vec![Some(CACHE_AUTHORIZATION.to_owned())],
        "the cache page host must receive its own credentials"
    );
    assert_eq!(
        blob_headers.lock().unwrap().clone(),
        vec![None],
        "a blob host with no netrc entry must receive no credentials"
    );
}

#[tokio::test]
async fn test_blob_download_sends_no_auth_without_a_netrc_entry() {
    // Arrange: no netrc entries at all.
    let wheel = b"cached wheel from the blob host".to_vec();
    let digest = sha256_hex(&wheel);
    let (blob_base, blob_headers) = serve_recording_on("127.0.0.2:0", wheel.clone()).await;
    let page = blob_page(&blob_base, &digest);
    let (cache_base, cache_headers) = serve_recording_on("127.0.0.1:0", page.into_bytes()).await;
    let cache = WheelCache::with_netrc(cache_base, Netrc::default());

    // Act
    let (cached, bytes, _dir) = find_and_download(&cache).await;

    // Assert: neither host sees an Authorization header.
    assert!(cached.is_some());
    assert_eq!(bytes, wheel);
    assert_eq!(cache_headers.lock().unwrap().clone(), vec![None]);
    assert_eq!(blob_headers.lock().unwrap().clone(), vec![None]);
}
