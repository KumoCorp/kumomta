//! Fast single-pass RFC 2045 quoted-printable text encoder.
//!
//! Produces byte-for-byte identical output to `quoted_printable::encode`
//! (Text mode, 76-character line length limit) while scanning safe ASCII runs
//! 8 bytes at a time via SWAR, copying runs in bulk, avoiding soft-wrap
//! backtracking/memmoves, tracking `modified` and `is_ascii` in the same pass,
//! and returning raw ASCII bytes (`Vec<u8>`) without redundant UTF-8
//! re-validation.

const LINE_LIMIT: usize = 76;
const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

const SAFE_TABLE: [bool; 256] = {
    let mut t = [false; 256];
    t[b'\t' as usize] = true;
    let mut b = b' ' as usize;
    while b <= b'~' as usize {
        if b != b'=' as usize {
            t[b] = true;
        }
        b += 1;
    }
    t
};

/// Returns a bitmask with bit 7 set in each byte lane that is NOT a printable
/// ASCII byte in `0x20..=0x7E` excluding `'='` (`0x3D`).  Tabs (`0x09`) are
/// intentionally flagged and handled by the scalar tail so the SWAR check
/// stays branchless.
///
/// For the lowest failing lane `k` (all lanes `< k` safe), no borrow or carry
/// can occur in lanes `< k`, so `(mask.trailing_zeros() >> 3)` gives `k`.
#[inline(always)]
fn unsafe_mask_no_tab(word: u64) -> u64 {
    const HIGH_BITS: u64 = 0x8080_8080_8080_8080;
    const SPACE_BROADCAST: u64 = 0x2020_2020_2020_2020;
    const ONE_BROADCAST: u64 = 0x0101_0101_0101_0101;
    const EQ_BROADCAST: u64 = 0x3D3D_3D3D_3D3D_3D3D;

    let has_high = word & HIGH_BITS;
    let has_lt_space = word.wrapping_sub(SPACE_BROADCAST) & HIGH_BITS;
    let has_del = word.wrapping_add(ONE_BROADCAST) & HIGH_BITS;
    let eq = word ^ EQ_BROADCAST;
    let has_eq = eq.wrapping_sub(ONE_BROADCAST) & !eq & HIGH_BITS;

    has_high | has_lt_space | has_del | has_eq
}

#[inline(always)]
fn is_line_end(input: &[u8], idx: usize) -> bool {
    idx == input.len() || (idx + 1 < input.len() && input[idx] == b'\r' && input[idx + 1] == b'\n')
}

#[inline(always)]
fn encode_trailing_space_tab(out: &mut Vec<u8>, on_line: &mut usize, modified: &mut bool) {
    let replacement: &[u8; 3] = match out.last().copied() {
        Some(b' ') => b"=20",
        Some(b'\t') => b"=09",
        _ => return,
    };
    out.pop();
    *on_line -= 1;
    *modified = true;
    if *on_line + 3 > LINE_LIMIT {
        out.extend_from_slice(b"=\r\n");
        *on_line = 0;
    }
    out.extend_from_slice(replacement);
    *on_line += 3;
}

pub(crate) enum QpEncodeResult {
    Encoded {
        encoded: Vec<u8>,
        modified: bool,
        is_ascii: bool,
    },
    ExceedsMaxLen {
        is_ascii: bool,
    },
}

/// Encodes `input` using RFC 2045 quoted-printable (text mode, 76-char line
/// limit).  When `max_len` is `Some(limit)`, stops early and returns
/// `QpEncodeResult::ExceedsMaxLen` once the encoded output grows beyond
/// `limit`, allowing callers to fall back to base64 without finishing QP.
pub(crate) fn encode_quoted_printable(input: &[u8], max_len: Option<usize>) -> QpEncodeResult {
    let len = input.len();
    // Pre-size with enough headroom to avoid reallocations for typical HTML
    // and UTF-8 bodies while capping at `max_len` (base64 fallback threshold).
    let initial_cap = len
        .saturating_add(len >> 2)
        .saturating_add(len >> 3)
        .saturating_add(16);
    let initial_cap = match max_len {
        Some(limit) => initial_cap.min(limit.saturating_add(16)),
        None => initial_cap,
    };
    let mut out = Vec::with_capacity(initial_cap);
    let mut on_line: usize = 0;
    let mut modified = false;
    let mut is_ascii = true;

    let mut i = 0;
    while i < len {
        let byte = input[i];

        // Fast path: bulk-scan and memcpy contiguous runs of safe ASCII bytes
        // up to column 75 (`LINE_LIMIT - 1`).
        if on_line < LINE_LIMIT - 1 && SAFE_TABLE[byte as usize] {
            let max_end = (i + (LINE_LIMIT - 1 - on_line)).min(len);
            let start = i;
            let mut j = i;

            while j + 8 <= max_end {
                let word = u64::from_le_bytes(input[j..j + 8].try_into().unwrap());
                let mask = unsafe_mask_no_tab(word);
                if mask != 0 {
                    j += (mask.trailing_zeros() >> 3) as usize;
                    break;
                }
                j += 8;
            }
            while j < max_end && SAFE_TABLE[input[j] as usize] {
                j += 1;
            }

            out.extend_from_slice(&input[start..j]);
            on_line += j - start;
            i = j;
            continue;
        }

        if byte == b'\r' && i + 1 < len && input[i + 1] == b'\n' {
            encode_trailing_space_tab(&mut out, &mut on_line, &mut modified);
            out.extend_from_slice(b"\r\n");
            on_line = 0;
            i += 2;
        } else if SAFE_TABLE[byte as usize] {
            // Reached only at column 75 (`LINE_LIMIT - 1`): a 76th safe
            // non-whitespace byte stays on the current line only if followed
            // directly by CRLF or EOF; otherwise emit a soft line break now
            // and let the next iteration bulk-copy from `i` on the new line.
            debug_assert_eq!(on_line, LINE_LIMIT - 1);
            if byte != b' ' && byte != b'\t' && is_line_end(input, i + 1) {
                out.push(byte);
                on_line = LINE_LIMIT;
                i += 1;
            } else {
                out.extend_from_slice(b"=\r\n");
                modified = true;
                on_line = 0;
            }
        } else {
            if byte >= 0x80 {
                is_ascii = false;
            }
            modified = true;
            // A 3-byte `=XX` escape fits at columns 74..=76 only when followed
            // directly by CRLF or EOF; otherwise break before it.
            if on_line > LINE_LIMIT - 3 || (on_line == LINE_LIMIT - 3 && !is_line_end(input, i + 1))
            {
                out.extend_from_slice(b"=\r\n");
                on_line = 0;
            }
            out.extend_from_slice(&[
                b'=',
                HEX_UPPER[(byte >> 4) as usize],
                HEX_UPPER[(byte & 0x0F) as usize],
            ]);
            on_line += 3;
            i += 1;
        }

        if let Some(limit) = max_len {
            if out.len() > limit {
                if is_ascii {
                    is_ascii = input[i..].is_ascii();
                }
                return QpEncodeResult::ExceedsMaxLen { is_ascii };
            }
        }
    }

    encode_trailing_space_tab(&mut out, &mut on_line, &mut modified);

    if let Some(limit) = max_len {
        if out.len() > limit {
            return QpEncodeResult::ExceedsMaxLen { is_ascii };
        }
    }

    debug_assert!(out.is_ascii());

    QpEncodeResult::Encoded {
        encoded: out,
        modified,
        is_ascii,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_matches_reference(input: &[u8]) {
        let expected = quoted_printable::encode(input);
        match encode_quoted_printable(input, None) {
            QpEncodeResult::Encoded {
                encoded,
                modified,
                is_ascii,
            } => {
                assert_eq!(
                    encoded.as_slice(),
                    expected.as_slice(),
                    "mismatch for input len={}",
                    input.len()
                );
                assert_eq!(modified, expected.as_slice() != input);
                assert_eq!(is_ascii, input.is_ascii());
            }
            QpEncodeResult::ExceedsMaxLen { .. } => unreachable!(),
        }
    }

    #[test]
    fn test_qp_parity_edge_cases() {
        let cases: &[&[u8]] = &[
            b"",
            b"hello",
            b"hello\r\n",
            b"hello\n",
            b"hello\r",
            b"hello\r\r\n",
            b"\r",
            b"\n",
            b"\r\n",
            b" ",
            b"\t",
            b"trailing space \r\nnext",
            b"trailing tab\t\r\nnext",
            b"trailing space at eof ",
            b"trailing tab at eof\t",
            b"a=b=c",
            b"===",
            "hello, \u{20ac} zone! 🚀\r\n".as_bytes(),
            &[
                0x00, 0x08, 0x09, 0x0A, 0x0B, 0x0D, 0x1F, 0x20, 0x3D, 0x7E, 0x7F, 0x80, 0xFF,
            ],
        ];
        for c in cases {
            assert_matches_reference(c);
        }
    }

    #[test]
    fn test_qp_parity_line_length_boundaries() {
        // Test every line length around the 76-byte RFC 2045 wrap limit with
        // clean chars, trailing spaces/tabs, '=', non-ASCII, and CRLF endings.
        for len in 70..=82 {
            let base = vec![b'a'; len];
            assert_matches_reference(&base);

            let mut with_crlf = base.clone();
            with_crlf.extend_from_slice(b"\r\nnext");
            assert_matches_reference(&with_crlf);

            let mut with_sp = vec![b'a'; len - 1];
            with_sp.push(b' ');
            assert_matches_reference(&with_sp);

            let mut with_sp_crlf = with_sp.clone();
            with_sp_crlf.extend_from_slice(b"\r\nnext");
            assert_matches_reference(&with_sp_crlf);

            let mut with_tab_crlf = vec![b'a'; len - 1];
            with_tab_crlf.push(b'\t');
            with_tab_crlf.extend_from_slice(b"\r\nnext");
            assert_matches_reference(&with_tab_crlf);

            let mut with_eq = vec![b'a'; len - 1];
            with_eq.push(b'=');
            with_eq.extend_from_slice(b"tail");
            assert_matches_reference(&with_eq);

            let mut with_cr = vec![b'a'; len - 1];
            with_cr.push(b'\r');
            with_cr.push(b'x');
            assert_matches_reference(&with_cr);
        }

        // Exhaustive matrix around columns 70..=78 for every token class and suffix.
        let tokens: &[&[u8]] = &[b"x", b" ", b"\t", b"=", b"\r", b"\n", b"\xc3\xa9"];
        let suffixes: &[&[u8]] = &[b"", b"\r\n", b"\r\nz", b"z", b" ", b" \r\n", b"=", b"=\r\n"];
        for prefix_len in 70..=78 {
            for tok in tokens {
                for suf in suffixes {
                    let mut buf = vec![b'a'; prefix_len];
                    buf.extend_from_slice(tok);
                    buf.extend_from_slice(suf);
                    assert_matches_reference(&buf);
                }
            }
        }
    }

    #[test]
    fn test_qp_parity_all_byte_values_and_large_html() {
        let all_bytes: Vec<u8> = (0u8..=255).collect();
        assert_matches_reference(&all_bytes);

        let mut html = String::with_capacity(186_000);
        html.push_str("<!DOCTYPE html><html><body>\r\n");
        let row = "  <tr class=\"item\" style=\"padding: 8px 12px;\"><td><a href=\"https://example.com/item?id=12345\">Café\t— €20 🚀</a></td></tr>  \r\n";
        while html.len() < 182 * 1024 {
            html.push_str(row);
        }
        html.push_str("</body></html>\r\n");
        assert_matches_reference(html.as_bytes());
    }

    #[test]
    fn test_qp_max_len_early_exit() {
        let non_ascii = "日本語のテスト文字列".repeat(500);
        let limit = data_encoding::BASE64.encode_len(non_ascii.len());
        match encode_quoted_printable(non_ascii.as_bytes(), Some(limit)) {
            QpEncodeResult::ExceedsMaxLen { is_ascii } => assert!(!is_ascii),
            QpEncodeResult::Encoded { .. } => panic!("expected early exit for non-ASCII payload"),
        }

        let ascii_equals = "=".repeat(500);
        let limit = data_encoding::BASE64.encode_len(ascii_equals.len());
        match encode_quoted_printable(ascii_equals.as_bytes(), Some(limit)) {
            QpEncodeResult::ExceedsMaxLen { is_ascii } => assert!(is_ascii),
            QpEncodeResult::Encoded { .. } => panic!("expected early exit for '='-heavy payload"),
        }
    }

    #[test]
    fn test_new_text_transfer_encoding_and_charset_selection() {
        let clean = crate::MimePart::new_text_plain("clean ascii line\r\n").unwrap();
        assert_eq!(clean.headers().content_transfer_encoding().unwrap(), None);
        assert_eq!(
            clean
                .headers()
                .content_type()
                .unwrap()
                .unwrap()
                .get("charset")
                .as_deref()
                .map(Vec::as_slice),
            Some(b"us-ascii".as_slice())
        );

        let qp_ascii =
            crate::MimePart::new_html("<a href=\"https://example.com?a=1\">hi</a>\r\n").unwrap();
        assert_eq!(
            qp_ascii
                .headers()
                .content_transfer_encoding()
                .unwrap()
                .unwrap()
                .value,
            "quoted-printable"
        );
        assert_eq!(
            qp_ascii
                .headers()
                .content_type()
                .unwrap()
                .unwrap()
                .get("charset")
                .as_deref()
                .map(Vec::as_slice),
            Some(b"us-ascii".as_slice())
        );

        let qp_utf8 = crate::MimePart::new_html("<p>Café</p>\r\n").unwrap();
        assert_eq!(
            qp_utf8
                .headers()
                .content_transfer_encoding()
                .unwrap()
                .unwrap()
                .value,
            "quoted-printable"
        );
        assert_eq!(
            qp_utf8
                .headers()
                .content_type()
                .unwrap()
                .unwrap()
                .get("charset")
                .as_deref()
                .map(Vec::as_slice),
            Some(b"utf-8".as_slice())
        );

        let utf8_body = "日本語のテスト".repeat(50);
        let b64_utf8 = crate::MimePart::new_text_plain(utf8_body.as_str()).unwrap();
        assert_eq!(
            b64_utf8
                .headers()
                .content_transfer_encoding()
                .unwrap()
                .unwrap()
                .value,
            "base64"
        );
        assert_eq!(
            b64_utf8
                .headers()
                .content_type()
                .unwrap()
                .unwrap()
                .get("charset")
                .as_deref()
                .map(Vec::as_slice),
            Some(b"utf-8".as_slice())
        );

        let eq_body = "=".repeat(200);
        let b64_ascii = crate::MimePart::new_text_plain(eq_body.as_str()).unwrap();
        assert_eq!(
            b64_ascii
                .headers()
                .content_transfer_encoding()
                .unwrap()
                .unwrap()
                .value,
            "base64"
        );
        assert_eq!(
            b64_ascii
                .headers()
                .content_type()
                .unwrap()
                .unwrap()
                .get("charset")
                .as_deref()
                .map(Vec::as_slice),
            Some(b"us-ascii".as_slice())
        );
    }
}
