use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use mailparsing::Header;

const HEADERS: &str = concat!(
    "Received: from mail.example.org (mail.example.org [192.0.2.10])\r\n",
    "\tby mx.example.com (Postfix) with ESMTPS id 4XyZ1234abcd\r\n",
    "\tfor <user@example.com>; Thu, 10 Dec 2026 09:15:02 +0000 (UTC)\r\n",
    "Received: from [198.51.100.7] (helo=client.example.org)\r\n",
    "\tby mail.example.org with esmtpsa (TLS1.3) id 1abcde-000123-AB;\r\n",
    "\tThu, 10 Dec 2026 09:15:01 +0000\r\n",
    "DKIM-Signature: v=1; a=rsa-sha256; c=relaxed/relaxed; d=example.org;\r\n",
    "\ts=selector1; t=1797066901; h=from:to:subject:date:message-id:list-unsubscribe;\r\n",
    "\tbh=47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU=;\r\n",
    "\tb=dGhpcyBpcyBub3QgYSByZWFsIHNpZ25hdHVyZSBidXQgaXQgaXMgYWJvdXQgdGhlIHJpZ2h0\r\n",
    "\t bGVuZ3RoIGZvciBhIDIwNDggYml0IFJTQSBrZXkgc28gdGhhdCB0aGUgaGVhZGVyIGxvb2tz\r\n",
    "\t IHJlYWxpc3RpYy4gTG9yZW0gaXBzdW0gZG9sb3Igc2l0IGFtZXQsIGNvbnNlY3RldHVyIGFk\r\n",
    "\t aXBpc2NpbmcgZWxpdC4gU2VkIGRvIGVpdXNtb2QgdGVtcG9yIGluY2lkaWR1bnQgdXQ=\r\n",
    "From: \"Example Newsletter\" <news@example.org>\r\n",
    "To: \"Jane Doe\" <jane.doe@example.com>\r\n",
    "Subject: =?UTF-8?Q?Gr=C3=BC=C3=9Fe_aus_K=C3=B6ln?= =?UTF-8?B?4oCUIG5ldWUgQW5nZWJvdGU=?=\r\n",
    "Subject: Your weekly summary: 12 new comments, 3 mentions and 5 pull requests\r\n",
    " are waiting for your review in the example project\r\n",
    "Subject: Réunion annuelle — ordre du jour et résumé des décisions\r\n",
    "List-Unsubscribe: <https://example.org/unsubscribe/0123456789abcdef0123456789abcdef>,\r\n",
    " <mailto:unsubscribe@example.org?subject=unsubscribe-0123456789abcdef>\r\n",
    "List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n",
    "Message-ID: <20261210091501.1abcde-000123-AB@mail.example.org>\r\n",
    "Date: Thu, 10 Dec 2026 09:15:01 +0000\r\n",
    "\r\n",
);

pub fn bench_unstructured(c: &mut Criterion) {
    let headers = Header::parse_headers(HEADERS).unwrap().headers;

    let mut group = c.benchmark_group("unstructured");
    group.throughput(Throughput::Bytes(HEADERS.len() as u64));
    group.bench_function("as_unstructured", |b| {
        b.iter(|| {
            for header in std::hint::black_box(&headers).iter() {
                std::hint::black_box(header.as_unstructured().unwrap());
            }
        })
    });
    group.finish();
}

criterion_group!(benches, bench_unstructured);
criterion_main!(benches);
