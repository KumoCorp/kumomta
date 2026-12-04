use criterion::{criterion_group, criterion_main, Criterion, SamplingMode, Throughput};
use mailparsing::MimePart;

fn html_182k() -> String {
    let mut html = String::with_capacity(186_000);
    html.push_str("<!DOCTYPE html><html><body>\r\n");
    let row = "  <tr class=\"item\" style=\"padding: 8px 12px; color: #222;\"><td><a href=\"https://example.com/item?id=12345&amp;utm_source=email\">Featured product description &mdash; save 20% today!</a></td></tr>\r\n";
    while html.len() < 182 * 1024 {
        html.push_str(row);
    }
    html.push_str("</body></html>\r\n");
    html
}

fn html_182k_utf8() -> String {
    let mut html = String::with_capacity(186_000);
    html.push_str("<!DOCTYPE html><html><body>\r\n");
    let row = "  <tr class=\"item\" style=\"padding: 8px 12px;\"><td><a href=\"https://example.com/item?id=12345\">Café résumé — save €20 today! 🚀</a></td></tr>\r\n";
    while html.len() < 182 * 1024 {
        html.push_str(row);
    }
    html.push_str("</body></html>\r\n");
    html
}

fn plain_182k_clean() -> String {
    let mut text = String::with_capacity(186_000);
    let line = "This is a clean 7-bit ASCII line under 76 characters with no equals.\r\n";
    while text.len() < 182 * 1024 {
        text.push_str(line);
    }
    text
}

pub fn criterion_benchmark(c: &mut Criterion) {
    let cases = [
        ("new_html 182KB ASCII", "text/html", html_182k()),
        ("new_html 182KB UTF-8", "text/html", html_182k_utf8()),
        ("new_text 182KB clean", "text/plain", plain_182k_clean()),
    ];

    for (name, ct, body) in cases {
        let mut group = c.benchmark_group("mailparsing MimePart::new_text");
        group.sampling_mode(SamplingMode::Flat);
        group.throughput(Throughput::Bytes(body.len() as u64));
        group.bench_function(name, |b| {
            b.iter(|| MimePart::new_text(ct, std::hint::black_box(body.as_str())).unwrap())
        });
        group.finish();
    }
}

criterion_group!(benches, criterion_benchmark);
criterion_main!(benches);
