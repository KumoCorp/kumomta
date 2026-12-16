//! Baseline benchmark for a header-heavy reception workload: a sequence of
//! header reads, mutations, a conformance check and fix, and one DKIM sign
//! over a message with a realistic body. Each iteration builds a fresh
//! message.

use criterion::{criterion_group, criterion_main, Criterion, SamplingMode, Throughput};
use kumo_dkim::{DkimPrivateKey, SignerBuilder};
use mailparsing::MessageConformance;
use message::dkim::{CFSigner, Signer};
use message::Message;
use rfc5321::parser::EnvelopeAddress;
use spool::SpoolId;
use std::sync::Arc;

const BODY_SIZE: usize = 102_400;

/// RFC-standard headers plus a dozen generic X- headers, CRLF line endings.
fn header_block() -> String {
    let mut s = String::new();
    s.push_str("Received: from mail.example.com by mx.example.com\r\n");
    s.push_str("Message-ID: <20261109.000000@example.com>\r\n");
    s.push_str("Date: Mon, 09 Nov 2026 00:00:00 +0000\r\n");
    s.push_str("From: sender@example.com\r\n");
    s.push_str("To: recip@example.com\r\n");
    s.push_str("Subject: A representative subject line\r\n");
    s.push_str("Content-Type: multipart/alternative; boundary=\"my-boundary\"\r\n");
    s.push_str("List-Unsubscribe: <mailto:unsubscribe@example.com>\r\n");
    for i in 0..12 {
        s.push_str(&format!("X-Example-{i}: value-{i}\r\n"));
    }
    s.push_str("\r\n");
    s
}

fn append_body(mut v: Vec<u8>) -> Vec<u8> {
    v.extend_from_slice(b"--my-boundary\r\n");
    v.extend_from_slice(b"Content-Type: text/plain\r\n\r\n");
    let filler = b"Lorem ipsum dolor sit amet, consectetur adipiscing elit. ";
    while v.len() < BODY_SIZE {
        v.extend_from_slice(filler);
    }
    v.truncate(BODY_SIZE);
    v.extend_from_slice(b"\r\n--my-boundary--\r\n");
    v
}

fn message_bytes() -> Vec<u8> {
    append_body(header_block().into_bytes())
}

/// Returns workload fixture bytes that already include a MIME-Version header,
/// unlike `message_bytes()`.
fn message_bytes_conformant() -> Vec<u8> {
    let mut header = header_block();
    // Insert before the blank line (the trailing "\r\n") that ends the block.
    let blank = header.len() - 2;
    header.insert_str(blank, "MIME-Version: 1.0\r\n");
    append_body(header.into_bytes())
}

fn message_from(bytes: Vec<u8>) -> Message {
    Message::new_dirty(
        SpoolId::new(),
        EnvelopeAddress::parse("sender@example.com").unwrap(),
        vec![EnvelopeAddress::parse("recip@example.com").unwrap()],
        serde_json::json!({}),
        Arc::new(bytes.into_boxed_slice()),
    )
    .unwrap()
}

fn new_message() -> Message {
    message_from(message_bytes())
}

fn sign_key() -> DkimPrivateKey {
    // Throwaway in-test key. Only the shape of the workload matters.
    openssl::rsa::Rsa::generate(2048)
        .map(DkimPrivateKey::OpenSSLRsa)
        .unwrap()
}

fn sign_headers() -> Vec<String> {
    let mut v = vec!["From".to_string(), "Subject".to_string()];
    for i in 0..12 {
        v.push(format!("X-Example-{i}"));
    }
    v
}

fn run_iteration(rt: &tokio::runtime::Runtime, signer: &Signer, make: impl Fn() -> Message) {
    let msg = make();

    rt.block_on(async {
        msg.get_first_named_header_value("X-Example-0")
            .await
            .unwrap();
        msg.get_first_named_header_value("Subject").await.unwrap();
        msg.get_first_named_header_value("Date").await.unwrap();
        msg.get_first_named_header_value("Message-ID")
            .await
            .unwrap();
        msg.get_first_named_header_value("List-Unsubscribe")
            .await
            .unwrap();
        msg.get_first_named_header_value("X-Example-1")
            .await
            .unwrap();
        msg.get_first_named_header_value("X-Example-2")
            .await
            .unwrap();
        msg.get_first_named_header_value("X-Example-3")
            .await
            .unwrap();
        msg.get_all_named_header_values("Received").await.unwrap();
        msg.get_all_named_header_values("X-Example-4")
            .await
            .unwrap();
        msg.get_all_headers().await.unwrap();
        msg.get_address_header("From").await.unwrap();
        msg.get_address_header("To").await.unwrap();
        msg.import_x_headers((0..6).map(|i| format!("X-Example-{i}")).collect())
            .await
            .unwrap();
        msg.get_first_named_header_value("X-Example-5")
            .await
            .unwrap();

        msg.prepend_header(Some("X-Example-6"), b"prepended")
            .await
            .unwrap();
        msg.prepend_header(Some("X-Example-7"), b"prepended")
            .await
            .unwrap();
        msg.prepend_header(Some("X-Example-8"), b"prepended")
            .await
            .unwrap();
        msg.remove_all_named_headers("X-Example-9").await.unwrap();
        msg.remove_x_headers((10..12).map(|i| format!("X-Example-{i}")).collect())
            .await
            .unwrap();

        msg.check_fix_conformance(
            MessageConformance::default(),
            MessageConformance::MISSING_MIME_VERSION,
            None,
        )
        .await
        .unwrap();

        msg.dkim_sign(signer.clone()).await.unwrap();
    });
}

/// One-shot check that the conformance fix actually repairs the fixture,
/// which deliberately lacks a MIME-Version header.
fn verify_mime_version_fix(rt: &tokio::runtime::Runtime) {
    rt.block_on(async {
        let msg = new_message();
        let before = msg.data().await.unwrap();
        msg.check_fix_conformance(
            MessageConformance::default(),
            MessageConformance::MISSING_MIME_VERSION,
            None,
        )
        .await
        .unwrap();
        let after = msg.data().await.unwrap();
        assert_ne!(
            &*before, &*after,
            "MISSING_MIME_VERSION fix left the message unchanged"
        );
    });
}

fn criterion_benchmark(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    verify_mime_version_fix(&rt);

    let key = sign_key();
    let kumo_signer = SignerBuilder::new()
        .with_signed_headers(sign_headers())
        .unwrap()
        .with_private_key(key)
        .with_selector("s1")
        .with_signing_domain("example.com")
        .build()
        .unwrap();
    let signer = Signer::from(Arc::new(CFSigner::from(kumo_signer)));

    let bytes = message_bytes();
    let mut group = c.benchmark_group("header_heavy_workload");
    group.sampling_mode(SamplingMode::Flat);
    group.throughput(Throughput::Bytes(bytes.len() as u64));
    group.bench_function("reception", |b| {
        b.iter(|| run_iteration(&rt, std::hint::black_box(&signer), new_message))
    });
    group.bench_function("reception_conformant", |b| {
        b.iter(|| {
            run_iteration(&rt, std::hint::black_box(&signer), || {
                message_from(message_bytes_conformant())
            })
        })
    });
    group.finish();
}

criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
