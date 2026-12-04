//! RO (R-03): a `Socket` over a TLS stream flushes what the stream accepted. `tokio_rustls` answers `poll_write` with
//! `Ready(Ok(n))` while ciphertext is still in rustls's buffer when the transport would block; the bytes must go out when the
//! peer reads, without another write of the engine (the RTMPS bytes were stranded until the next write), and
//! `writable_length()` counts them until they are out (design P7). The transport here is a `tokio::io::duplex` of 2 KiB.

mod helpers;

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use helpers::harness::test_tls_files;
use helpers::in_local;
use helpers::rtmp_client::noverify::NoVerify;
use neolab_media_engine::netsock::{Socket, SocketListener};
use neolab_media_engine::rtmp::server::create_secure_context;
use neolab_media_engine::tls::{TlsPaths, load_tls_material};
use tokio::io::{AsyncReadExt, DuplexStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

#[derive(Default)]
struct L {
    drains: Cell<usize>,
}

impl SocketListener for L {
    fn data(&self, _chunk: Bytes) {}
    fn end(&self) {}
    fn drain(&self) {
        self.drains.set(self.drains.get() + 1);
    }
    fn error(&self, _code: Option<String>) {}
    fn close(&self) {}
}

#[allow(deprecated)]
async fn tls_pair(
    capacity: usize,
) -> (
    tokio_rustls::server::TlsStream<DuplexStream>,
    tokio_rustls::client::TlsStream<DuplexStream>,
) {
    let (cert, key) = test_tls_files();
    let m = load_tls_material(
        "rtmps",
        &TlsPaths {
            cert_path: &cert,
            key_path: &key,
        },
    )
    .unwrap();
    let acceptor = TlsAcceptor::from(create_secure_context(&m).unwrap());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(NoVerify(
            provider.signature_verification_algorithms,
        )))
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(cfg));
    let name = rustls::pki_types::ServerName::IpAddress(rustls::pki_types::IpAddr::from(
        "127.0.0.1".parse::<std::net::Ipv4Addr>().unwrap(),
    ));
    let (a, b) = tokio::io::duplex(capacity);
    let (s, c) = tokio::join!(acceptor.accept(a), connector.connect(name, b));
    (s.unwrap(), c.unwrap())
}

fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i * 31 % 251) as u8).collect()
}

async fn until(f: impl Fn() -> bool, what: &str) {
    for _ in 0..250 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timeout waiting for {what}");
}

/// A message that does not fit the transport: the peer reads it all without any further write of the engine.
#[tokio::test]
async fn bytes_buffered_by_tls_go_out_when_the_peer_reads() {
    in_local(async {
        let (server, mut client) = tls_pair(2048).await;
        let sock = Socket::new(Box::new(server));
        let l = Rc::new(L::default());
        sock.listen(l.clone());
        let data = pattern(8000);
        assert!(sock.write(Bytes::from(data.clone())));
        // The peer does not read yet; then it reads, and the engine writes nothing more.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut got = vec![0u8; data.len()];
        tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut got))
            .await
            .expect("all 8000 bytes arrive without another write (they were stranded in rustls's buffer)")
            .unwrap();
        assert_eq!(got, data);
        sock.destroy();
    })
    .await;
}

/// `writable_length()` counts the bytes the TLS stream holds back, until they are out.
#[tokio::test]
async fn writable_length_counts_the_bytes_tls_holds_back() {
    in_local(async {
        let (server, mut client) = tls_pair(2048).await;
        let sock = Socket::new(Box::new(server));
        sock.listen(Rc::new(L::default()));
        assert!(sock.write(Bytes::from(pattern(8000))));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            sock.writable_length(),
            8000,
            "the peer did not read: nothing is out"
        );
        let mut got = vec![0u8; 8000];
        tokio::time::timeout(Duration::from_secs(5), client.read_exact(&mut got))
            .await
            .expect("all bytes arrive")
            .unwrap();
        until(|| sock.writable_length() == 0, "writableLength back to 0").await;
        sock.destroy();
    })
    .await;
}

/// The P7 accounting over TLS: `write` returns false at the high-water mark, `drain` follows once everything is out.
#[tokio::test]
async fn writable_length_need_drain_and_drain_follow_the_flush_over_tls() {
    in_local(async {
        let (server, mut client) = tls_pair(2048).await;
        let sock = Socket::new(Box::new(server));
        let l = Rc::new(L::default());
        sock.listen(l.clone());
        let data = pattern(150_000);
        assert!(
            !sock.write(Bytes::from(data.clone())),
            "above the high-water mark"
        );
        assert!(sock.writable_need_drain());
        assert_eq!(sock.writable_length(), 150_000);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(l.drains.get(), 0);
        assert!(sock.writable_length() > 0);
        let mut got = vec![0u8; data.len()];
        tokio::time::timeout(Duration::from_secs(10), client.read_exact(&mut got))
            .await
            .expect("all bytes arrive")
            .unwrap();
        assert_eq!(got, data);
        until(|| l.drains.get() == 1, "drain").await;
        assert_eq!(sock.writable_length(), 0);
        assert!(!sock.writable_need_drain());
        sock.destroy();
    })
    .await;
}

/// Plain TCP keeps its accounting: what the stream takes is out at once (no flush wait).
#[tokio::test]
async fn plain_stream_accounting_is_unchanged() {
    in_local(async {
        let (a, mut b) = tokio::io::duplex(1 << 20);
        let sock = Socket::new(Box::new(a));
        sock.listen(Rc::new(L::default()));
        assert!(sock.write(Bytes::from_static(b"hello")));
        assert_eq!(sock.writable_length(), 0);
        let mut got = [0u8; 5];
        b.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello");
        sock.destroy();
    })
    .await;
}
