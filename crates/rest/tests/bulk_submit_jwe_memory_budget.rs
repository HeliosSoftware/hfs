//! The process-wide memory budget for JWE-encrypted input files, through the
//! real [`HttpSubmitInputFetcher`]: a file is charged before its body is
//! read, waits while another file holds the budget, and fails when its charge
//! is above the whole budget.

use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use aes_gcm::aead::consts::U12;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use axum::Router;
use axum::routing::get;
use base64::Engine;
use flate2::Compression;
use flate2::write::DeflateEncoder;
use helios_persistence::TenantId;
use helios_persistence::core::SubmitInputFetcher;
use helios_rest::bulk_submit_fetcher::{
    ENCRYPTED_FILE_MEMORY_MULTIPLE, HttpSubmitInputFetcher, default_encrypted_memory_budget,
};
use helios_rest::bulk_submit_oauth::TrustedProviders;
use helios_rest::jwe;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncReadExt};

fn tenant() -> TenantId {
    TenantId::new("t")
}

const B64URL: base64::engine::general_purpose::GeneralPurpose =
    base64::engine::general_purpose::URL_SAFE_NO_PAD;
const KEY: [u8; 32] = [0x5c; 32];
const IV: [u8; 12] = [42; 12];
const MANIFEST_CEILING: u64 = 64 * 1024;
const FILE_CEILING: u64 = 1024 * 1024;

/// A `dir`/A256GCM compact JWE over `payload` with the given protected header.
fn seal(header: &[u8], payload: &[u8]) -> String {
    let header_b64 = B64URL.encode(header);
    let sealed = Aes256Gcm::new_from_slice(&KEY)
        .unwrap()
        .encrypt(
            Nonce::<U12>::from_slice(&IV),
            Payload {
                msg: payload,
                aad: header_b64.as_bytes(),
            },
        )
        .unwrap();
    let (ct, tag) = sealed.split_at(sealed.len() - 16);
    format!(
        "{header_b64}..{}.{}.{}",
        B64URL.encode(IV),
        B64URL.encode(ct),
        B64URL.encode(tag)
    )
}

fn seal_plain(plaintext: &[u8]) -> String {
    seal(br#"{"alg":"dir","enc":"A256GCM"}"#, plaintext)
}

fn seal_def(plaintext: &[u8]) -> String {
    let mut e = DeflateEncoder::new(Vec::new(), Compression::best());
    e.write_all(plaintext).unwrap();
    seal(
        br#"{"alg":"dir","enc":"A256GCM","zip":"DEF"}"#,
        &e.finish().unwrap(),
    )
}

fn ndjson(bytes: usize) -> Vec<u8> {
    let line = b"{\"resourceType\":\"Patient\",\"id\":\"p\"}\n";
    line.iter().copied().cycle().take(bytes).collect()
}

async fn serve(file: String) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route("/f1.ndjson", get(move || async move { file }));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

fn enc_key() -> Value {
    json!({"value": B64URL.encode(KEY)})
}

/// A fetcher that trusts the test server, so that a refusal reads with its
/// detail rather than the fixed sentence.
fn fetcher(addr: &SocketAddr) -> HttpSubmitInputFetcher {
    HttpSubmitInputFetcher::new(None, "system/*.rs".to_string())
        .with_body_limits(MANIFEST_CEILING, FILE_CEILING)
        .with_trusted_providers(
            TrustedProviders::parse([format!("http://{addr}")]).expect("test origin parses"),
        )
}

type Reader = Box<dyn AsyncBufRead + Send + Unpin>;

async fn open(f: &HttpSubmitInputFetcher, addr: SocketAddr) -> Result<Reader, String> {
    f.open_file_stream(
        &tenant(),
        None,
        &format!("http://{addr}/f1.ndjson"),
        &[],
        false,
        &[],
        Some(&enc_key()),
    )
    .await
    .map(|(reader, _)| reader)
    .map_err(|e| e.to_string())
}

async fn read_all(mut reader: Reader) -> Vec<u8> {
    let mut out = Vec::new();
    reader.read_to_end(&mut out).await.unwrap();
    out
}

#[tokio::test]
async fn a_file_charged_above_the_whole_budget_is_refused() {
    let jwe = seal_plain(&ndjson(30_000));
    let charge = jwe.len() as u64 * ENCRYPTED_FILE_MEMORY_MULTIPLE;
    let addr = serve(jwe).await;

    let err = match open(
        &fetcher(&addr).with_encrypted_memory_budget(charge / 2),
        addr,
    )
    .await
    {
        Err(e) => e,
        Ok(_) => panic!("a file charged twice the budget opens no stream"),
    };
    assert!(
        err.contains("HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES"),
        "{err}"
    );
}

#[tokio::test]
async fn a_file_within_the_budget_is_read_and_releases_it() {
    let plaintext = ndjson(30_000);
    let jwe = seal_plain(&plaintext);
    let charge = jwe.len() as u64 * ENCRYPTED_FILE_MEMORY_MULTIPLE;
    let addr = serve(jwe).await;
    let f = fetcher(&addr).with_encrypted_memory_budget(charge);

    for _ in 0..3 {
        let reader = open(&f, addr).await.expect("the file fits the budget");
        assert_eq!(read_all(reader).await, plaintext);
    }
}

/// The budget has room for one file's charge and no more: while the first
/// file's reader is alive it keeps the size of its plaintext, so the second
/// file's charge is not free until that reader is dropped.
#[tokio::test]
async fn a_second_file_waits_until_the_first_reader_is_dropped() {
    let plaintext = ndjson(30_000);
    let jwe = seal_plain(&plaintext);
    let charge = jwe.len() as u64 * ENCRYPTED_FILE_MEMORY_MULTIPLE;
    let addr = serve(jwe).await;
    let f = Arc::new(fetcher(&addr).with_encrypted_memory_budget(charge + 4096));

    let first = open(&f, addr).await.expect("the first file fits");

    let mut second = {
        let f = Arc::clone(&f);
        tokio::spawn(async move { open(&f, addr).await.map(|_| ()) })
    };
    assert!(
        tokio::time::timeout(Duration::from_millis(500), &mut second)
            .await
            .is_err(),
        "the second file must wait while the first holds the budget"
    );

    drop(first);
    tokio::time::timeout(Duration::from_secs(20), &mut second)
        .await
        .expect("the second file proceeds once the budget is released")
        .expect("the task does not panic")
        .expect("the second file opens");
}

/// The wait for the budget has a deadline: past it the second file fails,
/// naming the setting, and keeps nothing of the budget (#3541).
#[tokio::test]
async fn a_file_that_gets_no_memory_within_the_wait_timeout_fails() {
    let plaintext = ndjson(30_000);
    let jwe = seal_plain(&plaintext);
    let charge = jwe.len() as u64 * ENCRYPTED_FILE_MEMORY_MULTIPLE;
    let addr = serve(jwe).await;
    let f = fetcher(&addr)
        .with_encrypted_memory_budget(charge + 4096)
        .with_encrypted_memory_wait_timeout(Duration::from_millis(300));

    let first = open(&f, addr).await.expect("the first file fits");

    let err = match tokio::time::timeout(Duration::from_secs(20), open(&f, addr))
        .await
        .expect("the wait ends at its deadline")
    {
        Err(e) => e,
        Ok(_) => panic!("the second file gets no memory while the first is held"),
    };
    assert!(
        err.contains("HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_WAIT_TIMEOUT"),
        "{err}"
    );
    assert!(
        err.contains("HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES"),
        "{err}"
    );

    drop(first);
    let reader = open(&f, addr)
        .await
        .expect("the budget is whole again once the first reader is dropped");
    assert_eq!(read_all(reader).await, plaintext);
}

/// A `zip` JWE may inflate to the file ceiling whatever its own length, so it
/// is charged for the ceiling.
#[tokio::test]
async fn a_zip_jwe_is_charged_for_the_file_ceiling() {
    let plaintext = ndjson(30_000);
    let jwe = seal_def(&plaintext);
    assert!(jwe::may_inflate(jwe.as_bytes()));
    let own_charge = jwe.len() as u64 * ENCRYPTED_FILE_MEMORY_MULTIPLE;
    let addr = serve(jwe).await;

    let tight = fetcher(&addr).with_encrypted_memory_budget(own_charge + 4096);
    let err = match open(&tight, addr).await {
        Err(e) => e,
        Ok(_) => panic!("a zip JWE needs the charge of a file at the ceiling"),
    };
    assert!(
        err.contains("HFS_BULK_SUBMIT_ENCRYPTED_MEMORY_BUDGET_BYTES"),
        "{err}"
    );

    let roomy =
        fetcher(&addr).with_encrypted_memory_budget(default_encrypted_memory_budget(FILE_CEILING));
    let reader = open(&roomy, addr)
        .await
        .expect("it fits the default budget");
    assert_eq!(read_all(reader).await, plaintext);
}

#[test]
fn only_a_compact_jwe_without_zip_is_known_not_to_inflate() {
    assert!(!jwe::may_inflate(seal_plain(b"{}\n").as_bytes()));
    assert!(!jwe::may_inflate(
        format!("  {}", seal_plain(b"{}\n")).as_bytes()
    ));
    assert!(jwe::may_inflate(seal_def(b"{}\n").as_bytes()));
    assert!(jwe::may_inflate(br#"{"ciphertext":"AAAA"}"#));
    assert!(jwe::may_inflate(b"not a jwe"));
    assert!(jwe::may_inflate(b"!!!.a.b.c.d"));
}
