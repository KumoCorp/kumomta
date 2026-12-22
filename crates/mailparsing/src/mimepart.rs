use crate::header::MessageConformance;
use crate::headermap::HeaderMap;
use crate::strings::IntoSharedString;
use crate::{
    has_lone_cr_or_lf, BStringUtf8, Header, MailParsingError, MessageID, MimeParameterEncoding,
    MimeParameters, Result, SharedString,
};
use bstr::{BStr, BString, ByteSlice};
use charset_normalizer_rs::entity::NormalizerSettings;
use charset_normalizer_rs::Encoding;
use kumo_chrono_helper::DateTime;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use std::borrow::Cow;
use std::str::FromStr;
use std::sync::Arc;

const MAX_MIME_NESTING_DEPTH: usize = 100;

/// Returns true if `boundary` is usable as a multipart delimiter. Only the obviously
/// broken forms are rejected:
///
///  * an empty boundary matches everywhere
///  * one containing whitespace cannot be written back as a `--boundary` line
///
/// This is deliberately permissive to avoid reclassifying otherwise splittable,
/// if non-conforming, real-world boundaries.
fn is_valid_boundary(boundary: &[u8]) -> bool {
    !boundary.is_empty() && !boundary.iter().any(|b| b.is_ascii_whitespace())
}

/// Define our own because data_encoding::BASE64_MIME, despite its name,
/// is not RFC2045 compliant, and will not ignore spaces.
/// check_trailing_bits is disabled because real-world MIME producers emit
/// final quantums whose discarded padding bits are non-zero; a strict decoder
/// would reject those otherwise-decodable bodies.
const BASE64_RFC2045: data_encoding::Encoding = data_encoding_macro::new_encoding! {
    symbols: "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/",
    padding: '=',
    ignore: " \r\n\t",
    wrap_width: 76,
    wrap_separator: "\r\n",
    check_trailing_bits: false,
};

#[derive(Debug, Clone, PartialEq)]
pub struct MimePart<'a> {
    /// The bytes that comprise this part, from its beginning to its end
    bytes: SharedString<'a>,
    /// The parsed headers from the start of bytes
    headers: HeaderMap<'a>,
    /// The index into bytes of the first non-header byte.
    body_offset: usize,
    body_len: usize,
    conformance: MessageConformance,
    parts: Vec<Self>,
    /// For multipart, the content the precedes the first boundary
    intro: SharedString<'a>,
    /// For multipart, the content the follows the last boundary
    outro: SharedString<'a>,
}

#[derive(PartialEq, Debug)]
pub struct Rfc2045Info {
    pub encoding: ContentTransferEncoding,
    pub charset: Result<&'static Encoding>,
    pub content_type: Option<MimeParameters>,
    pub is_text: bool,
    pub is_multipart: bool,
    pub attachment_options: Option<AttachmentOptions>,
    pub invalid_mime_headers: bool,
}

impl Rfc2045Info {
    // This must be infallible so that a basic mime structure can be parsed
    // even if the mime headers are a bit borked
    fn new(headers: &HeaderMap) -> Self {
        let mut invalid_mime_headers = false;
        let encoding = match headers.content_transfer_encoding() {
            Ok(Some(cte)) => match cte
                .value
                .to_str()
                .map_err(|_| ())
                .and_then(|s| ContentTransferEncoding::from_str(s).map_err(|_| ()))
            {
                Ok(encoding) => encoding,
                Err(_) => {
                    invalid_mime_headers = true;
                    ContentTransferEncoding::SevenBit
                }
            },
            Ok(None) => ContentTransferEncoding::SevenBit,
            Err(_) => {
                invalid_mime_headers = true;
                ContentTransferEncoding::SevenBit
            }
        };

        let content_type = match headers.content_type() {
            Ok(ct) => ct,
            Err(_) => {
                invalid_mime_headers = true;
                None
            }
        };

        let mut ct_name = None;
        let charset = if let Some(ct) = &content_type {
            ct_name = ct.get("name");
            ct.get("charset")
        } else {
            None
        };
        let charset = charset.unwrap_or_else(|| "us-ascii".into());

        let charset = match charset.to_str() {
            Ok(charset) => Encoding::by_name(&*charset).ok_or_else(|| {
                MailParsingError::BodyParse(format!("unsupported charset {charset}"))
            }),
            Err(_) => Err(MailParsingError::BodyParse(format!(
                "non-ascii charset name {charset}"
            ))),
        };

        let (is_text, is_multipart) = if let Some(ct) = &content_type {
            (ct.is_text(), ct.is_multipart())
        } else {
            (true, false)
        };

        let mut inline = false;
        let mut cd_file_name = None;

        match headers.content_disposition() {
            Ok(Some(cd)) => {
                inline = cd.value.eq_ignore_ascii_case(b"inline");
                cd_file_name = cd.get("filename");
            }
            Ok(None) => {}
            Err(_) => {
                invalid_mime_headers = true;
            }
        };

        let content_id = match headers.content_id() {
            Ok(cid) => cid.map(|cid| cid.0),
            Err(_) => {
                invalid_mime_headers = true;
                None
            }
        };

        let file_name = match (cd_file_name, ct_name) {
            (Some(name), _) | (None, Some(name)) => Some(name),
            (None, None) => None,
        };

        let attachment_options = if inline || file_name.is_some() || content_id.is_some() {
            Some(AttachmentOptions {
                file_name,
                inline,
                content_id,
            })
        } else {
            None
        };

        Self {
            encoding,
            charset,
            content_type,
            is_text,
            is_multipart,
            attachment_options,
            invalid_mime_headers,
        }
    }

    pub fn content_type(&self) -> Option<&str> {
        self.content_type
            .as_ref()
            .and_then(|params| params.value.to_str().ok())
    }
}

impl<'a> MimePart<'a> {
    /// Parse some data into a tree of MimeParts
    pub fn parse<S>(bytes: S) -> Result<Self>
    where
        S: IntoSharedString<'a>,
    {
        let bytes = bytes.into_shared_string();
        Self::parse_impl(bytes, true, 0)
    }

    /// Obtain a version of self that has a static lifetime
    pub fn to_owned(&self) -> MimePart<'static> {
        MimePart {
            bytes: self.bytes.to_owned(),
            headers: self.headers.to_owned(),
            body_offset: self.body_offset,
            body_len: self.body_len,
            conformance: self.conformance,
            parts: self.parts.iter().map(|p| p.to_owned()).collect(),
            intro: self.intro.to_owned(),
            outro: self.outro.to_owned(),
        }
    }

    fn parse_impl(
        bytes: SharedString<'a>,
        is_top_level: bool,
        nesting_depth: usize,
    ) -> Result<Self> {
        let parsed = Header::parse_headers(bytes.clone())?;
        let mut conformance = parsed.overall_conformance();
        let body_offset = parsed.body_offset();
        let headers = parsed.into_headers();

        let body_len = bytes.len();

        {
            let mut prev = 0;
            for idx in memchr::memchr_iter(b'\n', bytes.as_bytes()) {
                if idx - prev > 78 {
                    conformance.set(MessageConformance::LINE_TOO_LONG, true);
                    break;
                }
                prev = idx;
            }
        }
        conformance.set(
            MessageConformance::NON_CANONICAL_LINE_ENDINGS,
            has_lone_cr_or_lf(bytes.as_bytes()),
        );

        if is_top_level {
            conformance |= headers.header_presence_conformance();
        }

        let mut part = Self {
            bytes,
            headers,
            body_offset,
            body_len,
            conformance,
            parts: vec![],
            intro: SharedString::Borrowed(b""),
            outro: SharedString::Borrowed(b""),
        };

        part.recursive_parse(nesting_depth)?;

        Ok(part)
    }

    fn recursive_parse(&mut self, nesting_depth: usize) -> Result<()> {
        let info = Rfc2045Info::new(&self.headers);
        if info.invalid_mime_headers {
            self.conformance |= MessageConformance::INVALID_MIME_HEADERS;
        }
        if info.is_multipart {
            let boundary = info.content_type.as_ref().and_then(|ct| ct.get("boundary"));

            let boundary = match boundary {
                Some(b) if is_valid_boundary(b.as_bytes()) => b,
                _ => {
                    // Retain the part as an opaque leaf, because it has an
                    // invalid boundary.
                    self.conformance |= MessageConformance::MIME_INVALID_BOUNDARY;
                    return Ok(());
                }
            };

            let boundary = format!("\n--{boundary}");
            // Begin the boundary search one byte ahead of the body so that the
            // leading \n of the `\n--boundary` needle can match a boundary that
            // sits at the very start of the body.
            let raw_body_start = self.body_offset.saturating_sub(1);
            // Offset of the real body within raw_body: 1 when we stepped back
            // over a preceding byte, 0 when the body starts the message.
            let body_start_in_raw = self.body_offset - raw_body_start;
            let raw_body = self.bytes.slice(raw_body_start..self.bytes.len());

            let mut iter = memchr::memmem::find_iter(raw_body.as_bytes(), &boundary);
            if let Some(first_boundary_pos) = iter.next() {
                if nesting_depth >= MAX_MIME_NESTING_DEPTH {
                    self.conformance |= MessageConformance::MIME_NESTING_LIMIT_EXCEEDED;
                    return Ok(());
                }

                // first_boundary_pos is the \n that ends the line before the
                // boundary. The intro is the body up to and including that \n,
                // excluding the synthetic byte we stepped back over. Keeping
                // the \n preserves the line ending the boundary must start
                // after.
                self.intro = raw_body.slice(body_start_in_raw..first_boundary_pos + 1);

                // When we create parts, we ignore the original body span in
                // favor of what we're parsing out here now
                self.body_len = 0;

                let mut boundary_end = first_boundary_pos + boundary.len();

                while let Some(part_start) =
                    memchr::memchr(b'\n', &raw_body.as_bytes()[boundary_end..])
                        .map(|p| p + boundary_end + 1)
                {
                    let part_end = iter
                        .next()
                        .map(|p| {
                            // P is the newline; we want to include it in the raw
                            // bytes for this part, so look beyond it
                            p + 1
                        })
                        .unwrap_or(raw_body.len());

                    let child = Self::parse_impl(
                        raw_body.slice(part_start..part_end),
                        false,
                        nesting_depth + 1,
                    )?;
                    self.conformance |= child.conformance;
                    self.parts.push(child);

                    boundary_end = part_end -
                        1 /* newline we adjusted for when assigning part_end */
                        + boundary.len();

                    if boundary_end + 2 > raw_body.len() {
                        break;
                    }
                    if &raw_body.as_bytes()[boundary_end..boundary_end + 2] == b"--" {
                        if let Some(after_boundary) =
                            memchr::memchr(b'\n', &raw_body.as_bytes()[boundary_end..])
                                .map(|p| p + boundary_end + 1)
                        {
                            self.outro = raw_body.slice(after_boundary..raw_body.len());
                        }
                        break;
                    }
                }
            }
        }

        Ok(())
    }

    /// Recursively performs deeper conformance checks on the message.
    /// At this time that includes attempting to decode any text parts
    /// into UTF-8 to see if they are correctly annotated, but it may
    /// include more checks in the future.
    /// The results of the deep checks are combined with any conformance
    /// issues detected during parsing, and returned.
    pub fn deep_conformance_check(&self) -> MessageConformance {
        if self.parts.is_empty() {
            match self.extract_body(None) {
                Ok((_, conformance)) => conformance,
                Err(_) => self.conformance | MessageConformance::NEEDS_TRANSFER_ENCODING,
            }
        } else {
            let mut conformance = self.conformance;
            for p in &self.parts {
                conformance |= p.deep_conformance_check();
            }
            conformance
        }
    }

    /// Returns the conformance flags determined during parsing
    pub fn conformance(&self) -> MessageConformance {
        self.conformance
    }

    /// Obtain a reference to the child parts
    pub fn child_parts(&self) -> &[Self] {
        &self.parts
    }

    /// Obtain a mutable reference to the child parts
    pub fn child_parts_mut(&mut self) -> &mut Vec<Self> {
        &mut self.parts
    }

    /// Obtains a reference to the headers
    pub fn headers(&'_ self) -> &'_ HeaderMap<'_> {
        &self.headers
    }

    /// Obtain a mutable reference to the headers
    pub fn headers_mut<'b>(&'b mut self) -> &'b mut HeaderMap<'a> {
        &mut self.headers
    }

    /// Get the raw, transfer-encoded body
    pub fn raw_body(&'_ self) -> SharedString<'_> {
        self.bytes
            .slice(self.body_offset..self.body_len.max(self.body_offset))
    }

    pub fn rfc2045_info(&self) -> Rfc2045Info {
        Rfc2045Info::new(&self.headers)
    }

    /// Decode transfer decoding and return the body
    pub fn body(&'_ self) -> Result<DecodedBody<'_>> {
        let (body, _conformance) = self.extract_body(None)?;
        Ok(body)
    }

    /// Undo the Content-Transfer-Encoding and return the resulting octets. The
    /// bytes are those that the transfer encoding produced because charset
    /// decoding is not performed. This is the right choice when the
    /// content is itself a message or set of headers whose own charset must be
    /// preserved, rather than something to be rendered as text.
    pub fn transfer_decoded_body(&self) -> Result<Vec<u8>> {
        let info = Rfc2045Info::new(&self.headers);
        match info.encoding {
            ContentTransferEncoding::Base64 => {
                let data = self.raw_body();
                let bytes = data.as_bytes();
                BASE64_RFC2045.decode(bytes).map_err(|err| {
                    let region =
                        &bytes[err.position.saturating_sub(8)..(err.position + 8).min(bytes.len())];
                    let region = String::from_utf8_lossy(region);
                    match bytes.get(err.position) {
                        Some(b) => {
                            let b = *b as char;
                            MailParsingError::BodyParse(format!(
                                "base64 decode: {err:#} b={b:?} in {region}"
                            ))
                        }
                        None => MailParsingError::BodyParse(format!(
                            "base64 decode: {err:#} at end of input in {region}"
                        )),
                    }
                })
            }
            ContentTransferEncoding::QuotedPrintable => quoted_printable::decode(
                self.raw_body().as_bytes(),
                quoted_printable::ParseMode::Robust,
            )
            .map_err(|err| {
                MailParsingError::BodyParse(format!("quoted printable decode: {err:#}"))
            }),
            ContentTransferEncoding::SevenBit
            | ContentTransferEncoding::EightBit
            | ContentTransferEncoding::Binary => Ok(self.raw_body().as_bytes().to_vec()),
        }
    }

    fn extract_body(
        &'_ self,
        options: Option<&CheckFixSettings>,
    ) -> Result<(DecodedBody<'_>, MessageConformance)> {
        let info = Rfc2045Info::new(&self.headers);

        let bytes = self.transfer_decoded_body()?;

        if info.is_text {
            let charset = info.charset?;

            match charset.decode_simple(&bytes) {
                Ok(decoded) => Ok((
                    DecodedBody::Text(decoded.to_string().into()),
                    self.conformance,
                )),
                Err(_err) => {
                    if let Some(settings) = options {
                        if settings.detect_encoding {
                            let norm_settings = NormalizerSettings {
                                include_encodings: settings.include_encodings.clone(),
                                exclude_encodings: settings.exclude_encodings.clone(),
                                ..Default::default()
                            };

                            if let Ok(guess) =
                                charset_normalizer_rs::from_bytes(&*bytes, Some(norm_settings))
                            {
                                if let Some(decoded) =
                                    guess.get_best().and_then(|best| best.decoded_payload())
                                {
                                    return Ok((
                                        DecodedBody::Text(decoded.to_string().into()),
                                        MessageConformance::NEEDS_TRANSFER_ENCODING
                                            | self.conformance,
                                    ));
                                }
                            }

                            // No charset was detected.  This is a strong indicator
                            // that the content is actually binary, according to
                            // the docs of the detector, but we know that it should
                            // be text.  Regardless, we can't represent it as UTF-8
                            // here.
                            // We'll return it as a binary part and let the caller
                            // decide if that is an issue
                            return Ok((
                                DecodedBody::Binary(bytes),
                                MessageConformance::NEEDS_TRANSFER_ENCODING | self.conformance,
                            ));
                        }
                    }

                    // We don't know what the charset is, just that this should
                    // be some kind of text.  For the sake of compatibility with
                    // international email, let's try it as UTF-8, and if that
                    // sticks, we'll use it.
                    if let Ok(decoded) = std::str::from_utf8(&bytes) {
                        return Ok((
                            DecodedBody::Text(decoded.to_string().into()),
                            MessageConformance::NEEDS_TRANSFER_ENCODING | self.conformance,
                        ));
                    }

                    // Who knows what it is? Return it as binary and leave the
                    // final decision on what to do with it to our caller.
                    Ok((
                        DecodedBody::Binary(bytes),
                        MessageConformance::NEEDS_TRANSFER_ENCODING | self.conformance,
                    ))
                }
            }
        } else {
            Ok((DecodedBody::Binary(bytes), self.conformance))
        }
    }

    /// Re-constitute the message.
    /// Each element will be parsed out, and the parsed form used
    /// to build a new message.
    /// This has the side effect of "fixing" non-conforming elements,
    /// but may come at the cost of "losing" the non-sensical or otherwise
    /// out of spec elements in the rebuilt message
    pub fn rebuild(&self, settings: Option<&CheckFixSettings>) -> Result<Self> {
        let info = Rfc2045Info::new(&self.headers);

        // When we declined to split a multipart part (nesting limit reached, or
        // an invalid boundary), its body is still the original raw multipart
        // content. Copy it through unchanged rather than trying to decode and
        // reconstruct it as a leaf below.
        let is_opaque_multipart = self.parts.is_empty()
            && self.conformance.intersects(
                MessageConformance::MIME_NESTING_LIMIT_EXCEEDED
                    | MessageConformance::MIME_INVALID_BOUNDARY,
            );

        let mut children = vec![];
        for part in &self.parts {
            children.push(part.rebuild(settings)?);
        }

        let mut rebuilt = if is_opaque_multipart {
            let mut rebuilt = self.clone();
            rebuilt.headers = HeaderMap::default();
            rebuilt
        } else if children.is_empty() {
            let (body, _conformance) = self.extract_body(settings)?;
            match body {
                DecodedBody::Text(text) => {
                    let ct = info
                        .content_type
                        .as_ref()
                        .map(|ct| ct.value.as_bstr())
                        .unwrap_or_else(|| BStr::new("text/plain"));
                    Self::new_text(ct, text.as_bytes())?
                }
                DecodedBody::Binary(data) => {
                    let ct = info
                        .content_type
                        .as_ref()
                        .map(|ct| ct.value.as_bstr())
                        .unwrap_or_else(|| BStr::new("application/octet-stream"));
                    Self::new_binary(ct, &data, info.attachment_options.as_ref())?
                }
            }
        } else {
            let ct = info.content_type.ok_or_else(|| {
                MailParsingError::BodyParse(
                    "multipart message has no content-type information!?".to_string(),
                )
            })?;
            Self::new_multipart(
                &ct.value,
                children,
                ct.get("boundary").as_deref().map(|b| b.as_bytes()),
            )?
        };

        for hdr in self.headers.iter() {
            let name = hdr.get_name();
            if name.eq_ignore_ascii_case(b"Content-ID") {
                continue;
            }

            if is_opaque_multipart {
                if let Ok(hdr) = hdr.rebuild() {
                    rebuilt.headers_mut().push(hdr);
                }
                continue;
            }

            // Merge in any MimeParameters that we might otherwise have lost
            // in the rebuild
            if name.eq_ignore_ascii_case(b"Content-Type") {
                if let Ok(params) = hdr.as_content_type() {
                    let Some(mut dest) = rebuilt.headers_mut().content_type()? else {
                        continue;
                    };

                    dest.merge_missing_parameters(params.parameter_map());

                    rebuilt.headers_mut().set_content_type(dest)?;
                }
                continue;
            }
            if name.eq_ignore_ascii_case(b"Content-Transfer-Encoding") {
                if let Ok(params) = hdr.as_content_transfer_encoding() {
                    let Some(mut dest) = rebuilt.headers_mut().content_transfer_encoding()? else {
                        continue;
                    };

                    dest.merge_missing_parameters(params.parameter_map());

                    rebuilt.headers_mut().set_content_transfer_encoding(dest)?;
                }
                continue;
            }
            if name.eq_ignore_ascii_case(b"Content-Disposition") {
                if let Ok(params) = hdr.as_content_disposition() {
                    // Merge the original parameters into the rebuilt header,
                    // or, when the rebuild doesn't produce a
                    // Content-Disposition at all, use the original unchanged.
                    let dest = match rebuilt.headers_mut().content_disposition()? {
                        Some(mut dest) => {
                            dest.merge_missing_parameters(params.parameter_map());
                            dest
                        }
                        None => params,
                    };

                    rebuilt.headers_mut().set_content_disposition(dest)?;
                }
                continue;
            }

            if let Ok(hdr) = hdr.rebuild() {
                rebuilt.headers_mut().push(hdr);
            }
        }

        Ok(rebuilt)
    }

    /// Write the message content to the provided output stream
    pub fn write_message<W: std::io::Write>(&self, out: &mut W) -> Result<()> {
        let line_ending = if self
            .conformance
            .contains(MessageConformance::NON_CANONICAL_LINE_ENDINGS)
        {
            "\n"
        } else {
            "\r\n"
        };

        for hdr in self.headers.iter() {
            hdr.write_header(out)
                .map_err(|_| MailParsingError::WriteMessageIOError)?;
        }
        out.write_all(line_ending.as_bytes())
            .map_err(|_| MailParsingError::WriteMessageIOError)?;

        if self.parts.is_empty() {
            out.write_all(self.raw_body().as_bytes())
                .map_err(|_| MailParsingError::WriteMessageIOError)?;
        } else {
            let info = Rfc2045Info::new(&self.headers);
            let ct = info.content_type.ok_or({
                MailParsingError::WriteMessageWtf(
                    "expected to have Content-Type when there are child parts",
                )
            })?;
            let boundary = ct.get("boundary").ok_or({
                MailParsingError::WriteMessageWtf("expected Content-Type to have a boundary")
            })?;
            out.write_all(self.intro.as_bytes())
                .map_err(|_| MailParsingError::WriteMessageIOError)?;
            for p in &self.parts {
                write!(out, "--{boundary}{line_ending}")
                    .map_err(|_| MailParsingError::WriteMessageIOError)?;
                p.write_message(out)?;
            }
            write!(out, "--{boundary}--{line_ending}")
                .map_err(|_| MailParsingError::WriteMessageIOError)?;
            out.write_all(self.outro.as_bytes())
                .map_err(|_| MailParsingError::WriteMessageIOError)?;
        }
        Ok(())
    }

    /// Convenience method wrapping write_message that returns
    /// the formatted message as a standalone string
    pub fn to_message_bytes(&self) -> Result<Vec<u8>> {
        let mut out = vec![];
        self.write_message(&mut out)?;
        Ok(out)
    }

    pub fn replace_text_body(
        &mut self,
        content_type: impl AsRef<[u8]>,
        content: impl AsRef<BStr>,
    ) -> Result<()> {
        let mut new_part = Self::new_text(content_type, content)?;
        self.bytes = new_part.bytes;
        self.body_offset = new_part.body_offset;
        self.body_len = new_part.body_len;
        // Remove any rfc2047 headers that might reflect how the content
        // is encoded. Note that we preserve Content-Disposition as that
        // isn't related purely to the how the content is encoded
        self.headers.remove_all_named("Content-Type");
        self.headers.remove_all_named("Content-Transfer-Encoding");
        // And add any from the new part
        self.headers.append(&mut new_part.headers.headers);
        Ok(())
    }

    pub fn replace_binary_body(&mut self, content_type: &[u8], content: &[u8]) -> Result<()> {
        let mut new_part = Self::new_binary(content_type, content, None)?;
        self.bytes = new_part.bytes;
        self.body_offset = new_part.body_offset;
        self.body_len = new_part.body_len;
        // Remove any rfc2047 headers that might reflect how the content
        // is encoded. Note that we preserve Content-Disposition as that
        // isn't related purely to the how the content is encoded
        self.headers.remove_all_named("Content-Type");
        self.headers.remove_all_named("Content-Transfer-Encoding");
        // And add any from the new part
        self.headers.append(&mut new_part.headers.headers);
        Ok(())
    }

    pub fn new_no_transfer_encoding(content_type: &str, bytes: &[u8]) -> Result<Self> {
        if bytes.iter().any(|b| !b.is_ascii()) {
            return Err(MailParsingError::EightBit);
        }

        let mut headers = HeaderMap::default();

        let ct = MimeParameters::new(content_type);
        headers.set_content_type(ct)?;

        let bytes = String::from_utf8_lossy(bytes).to_string();
        let body_len = bytes.len();

        Ok(Self {
            bytes: bytes.into(),
            headers,
            body_offset: 0,
            body_len,
            conformance: MessageConformance::default(),
            parts: vec![],
            intro: "".into(),
            outro: "".into(),
        })
    }

    /// Constructs a new part with textual utf8 content.
    /// quoted-printable transfer encoding will be applied,
    /// unless it is smaller to represent the text in base64
    pub fn new_text(content_type: impl AsRef<[u8]>, content: impl AsRef<BStr>) -> Result<Self> {
        let content = content.as_ref();
        // We'll probably use qp, so speculatively do the work
        let qp_encoded = quoted_printable::encode(content);

        let (mut encoded, encoding) = if qp_encoded == content {
            (qp_encoded, None)
        } else if qp_encoded.len() <= BASE64_RFC2045.encode_len(content.len()) {
            (qp_encoded, Some("quoted-printable"))
        } else {
            // Turns out base64 will be smaller; perhaps the content
            // is dominated by non-ASCII text?
            (BASE64_RFC2045.encode(content).into_bytes(), Some("base64"))
        };

        if !encoded.ends_with(b"\r\n") {
            encoded.extend_from_slice(b"\r\n");
        }
        let mut headers = HeaderMap::default();

        let mut ct = MimeParameters::new(content_type);
        ct.set(
            "charset",
            if content.is_ascii() {
                "us-ascii"
            } else {
                "utf-8"
            },
        );
        headers.set_content_type(ct)?;

        if let Some(encoding) = encoding {
            headers.set_content_transfer_encoding(MimeParameters::new(encoding))?;
        }

        let body_len = encoded.len();
        let bytes =
            String::from_utf8(encoded).expect("transfer encoder to produce valid ASCII output");

        Ok(Self {
            bytes: bytes.into(),
            headers,
            body_offset: 0,
            body_len,
            conformance: MessageConformance::default(),
            parts: vec![],
            intro: "".into(),
            outro: "".into(),
        })
    }

    pub fn new_text_plain(content: impl AsRef<BStr>) -> Result<Self> {
        Self::new_text("text/plain", content)
    }

    pub fn new_html(content: impl AsRef<BStr>) -> Result<Self> {
        Self::new_text("text/html", content)
    }

    pub fn new_multipart(
        content_type: impl AsRef<[u8]>,
        parts: Vec<Self>,
        boundary: Option<&[u8]>,
    ) -> Result<Self> {
        let mut headers = HeaderMap::default();

        let mut ct = MimeParameters::new(content_type);
        match boundary {
            Some(b) if is_valid_boundary(b) => {
                ct.set("boundary", b);
            }
            Some(_) => {
                return Err(MailParsingError::BuildError("invalid multipart boundary"));
            }
            None => {
                // Generate a random boundary
                let uuid = uuid::Uuid::new_v4();
                let boundary = data_encoding::BASE64_NOPAD.encode(uuid.as_bytes());
                ct.set("boundary", &boundary);
            }
        }
        headers.set_content_type(ct)?;

        Ok(Self {
            bytes: "".into(),
            headers,
            body_offset: 0,
            body_len: 0,
            conformance: MessageConformance::default(),
            parts,
            intro: "".into(),
            outro: "".into(),
        })
    }

    pub fn new_binary(
        content_type: impl AsRef<[u8]>,
        content: &[u8],
        options: Option<&AttachmentOptions>,
    ) -> Result<Self> {
        let mut encoded = BASE64_RFC2045.encode(content);
        if !encoded.ends_with("\r\n") {
            encoded.push_str("\r\n");
        }
        let mut headers = HeaderMap::default();

        let mut ct = MimeParameters::new(content_type);

        if let Some(opts) = options {
            let mut cd = MimeParameters::new(if opts.inline { "inline" } else { "attachment" });
            if let Some(name) = &opts.file_name {
                cd.set("filename", name);
                let encoding = if name.chars().any(|c| !c.is_ascii()) {
                    MimeParameterEncoding::QuotedRfc2047
                } else {
                    MimeParameterEncoding::None
                };
                ct.set_with_encoding("name", name, encoding);
            }
            headers.set_content_disposition(cd)?;

            if let Some(id) = &opts.content_id {
                headers.set_content_id(MessageID(id.clone()))?;
            }
        }

        headers.set_content_type(ct)?;
        headers.set_content_transfer_encoding(MimeParameters::new("base64"))?;

        let body_len = encoded.len();

        Ok(Self {
            bytes: encoded.into(),
            headers,
            body_offset: 0,
            body_len,
            conformance: MessageConformance::default(),
            parts: vec![],
            intro: "".into(),
            outro: "".into(),
        })
    }

    /// Returns a SimplifiedStructure representation of the mime tree,
    /// with the (probable) primary text/plain and text/html parts
    /// pulled out, and the remaining parts recorded as a flat
    /// attachments array
    pub fn simplified_structure(&'a self) -> Result<SimplifiedStructure<'a>> {
        let parts = self.simplified_structure_pointers()?;

        let mut text = None;
        let mut html = None;
        let mut amp_html = None;

        let headers = &self
            .resolve_ptr(parts.header_part)
            .expect("header part to always be valid")
            .headers;

        if let Some(p) = parts.text_part.and_then(|p| self.resolve_ptr(p)) {
            text = match p.body()? {
                DecodedBody::Text(t) => Some(t),
                DecodedBody::Binary(_) => {
                    return Err(MailParsingError::BodyParse(
                        "expected text/plain part to be text, but it is binary".to_string(),
                    ))
                }
            };
        }
        if let Some(p) = parts.html_part.and_then(|p| self.resolve_ptr(p)) {
            html = match p.body()? {
                DecodedBody::Text(t) => Some(t),
                DecodedBody::Binary(_) => {
                    return Err(MailParsingError::BodyParse(
                        "expected text/html part to be text, but it is binary".to_string(),
                    ))
                }
            };
        }
        if let Some(p) = parts.amp_html_part.and_then(|p| self.resolve_ptr(p)) {
            amp_html = match p.body()? {
                DecodedBody::Text(t) => Some(t),
                DecodedBody::Binary(_) => {
                    return Err(MailParsingError::BodyParse(
                        "expected text/x-amp-html part to be text, but it is binary".to_string(),
                    ))
                }
            };
        }

        let mut attachments = vec![];
        for ptr in parts.attachments {
            attachments.push(self.resolve_ptr(ptr).expect("pointer to be valid").clone());
        }

        Ok(SimplifiedStructure {
            text,
            html,
            amp_html,
            headers,
            attachments,
        })
    }

    /// Resolve a PartPointer to the corresponding MimePart
    pub fn resolve_ptr(&self, ptr: PartPointer) -> Option<&Self> {
        let mut current = self;
        let mut cursor = ptr.0.as_slice();

        loop {
            match cursor.first() {
                Some(&idx) => {
                    current = current.parts.get(idx as usize)?;
                    cursor = &cursor[1..];
                }
                None => {
                    // We have completed the walk
                    return Some(current);
                }
            }
        }
    }

    /// Resolve a PartPointer to the corresponding MimePart, for mutable access
    pub fn resolve_ptr_mut(&mut self, ptr: PartPointer) -> Option<&mut Self> {
        let mut current = self;
        let mut cursor = ptr.0.as_slice();

        loop {
            match cursor.first() {
                Some(&idx) => {
                    current = current.parts.get_mut(idx as usize)?;
                    cursor = &cursor[1..];
                }
                None => {
                    // We have completed the walk
                    return Some(current);
                }
            }
        }
    }

    /// Returns a set of PartPointers that locate the (probable) primary
    /// text/plain and text/html parts, and the remaining parts recorded
    /// as a flat attachments array.  The resulting
    /// PartPointers can be resolved to their actual instances for both
    /// immutable and mutable operations via resolve_ptr and resolve_ptr_mut.
    pub fn simplified_structure_pointers(&self) -> Result<SimplifiedStructurePointers> {
        self.simplified_structure_pointers_impl(None)
    }

    fn simplified_structure_pointers_impl(
        &self,
        my_idx: Option<u8>,
    ) -> Result<SimplifiedStructurePointers> {
        let info = Rfc2045Info::new(&self.headers);
        // Content-ID identifies a MIME entity; it doesn't make that entity
        // an attachment. Prefer an explicit disposition, otherwise only a
        // filename is an attachment hint. Keep Content-ID in attachment_options
        // for callers that need the original metadata.
        let is_inline = self
            .headers
            .content_disposition()
            .ok()
            .flatten()
            .map(|cd| cd.value.eq_ignore_ascii_case(b"inline"))
            .unwrap_or_else(|| {
                info.attachment_options
                    .as_ref()
                    .and_then(|ao| ao.file_name.as_ref())
                    .is_none()
            });

        if let Some(ct) = &info.content_type {
            if is_inline {
                if ct.value == "text/plain" {
                    return Ok(SimplifiedStructurePointers {
                        amp_html_part: None,
                        text_part: Some(PartPointer::root_or_nth(my_idx)),
                        html_part: None,
                        header_part: PartPointer::root_or_nth(my_idx),
                        attachments: vec![],
                    });
                }
                if ct.value == "text/html" {
                    return Ok(SimplifiedStructurePointers {
                        amp_html_part: None,
                        html_part: Some(PartPointer::root_or_nth(my_idx)),
                        text_part: None,
                        header_part: PartPointer::root_or_nth(my_idx),
                        attachments: vec![],
                    });
                }
                if ct.value == "text/x-amp-html" {
                    return Ok(SimplifiedStructurePointers {
                        amp_html_part: Some(PartPointer::root_or_nth(my_idx)),
                        html_part: None,
                        text_part: None,
                        header_part: PartPointer::root_or_nth(my_idx),
                        attachments: vec![],
                    });
                }
            }

            if ct.value.starts_with_str("multipart/") {
                let mut text_part = None;
                let mut html_part = None;
                let mut amp_html_part = None;
                let mut attachments = vec![];

                for (i, p) in self.parts.iter().enumerate() {
                    let part_idx = i.try_into().map_err(|_| MailParsingError::TooManyParts)?;
                    if let Ok(s) = p.simplified_structure_pointers_impl(Some(part_idx)) {
                        if let Some(p) = s.text_part {
                            let ptr = PartPointer::root_or_nth(my_idx).append(p);
                            if text_part.is_none() {
                                text_part.replace(ptr);
                            } else {
                                attachments.push(ptr);
                            }
                        }
                        if let Some(p) = s.html_part {
                            let ptr = PartPointer::root_or_nth(my_idx).append(p);
                            if html_part.is_none() {
                                html_part.replace(ptr);
                            } else {
                                attachments.push(ptr);
                            }
                        }
                        if let Some(p) = s.amp_html_part {
                            let ptr = PartPointer::root_or_nth(my_idx).append(p);
                            if amp_html_part.is_none() {
                                amp_html_part.replace(ptr);
                            } else {
                                attachments.push(ptr);
                            }
                        }
                        for attachment in s.attachments {
                            attachments.push(PartPointer::root_or_nth(my_idx).append(attachment));
                        }
                    }
                }

                return Ok(SimplifiedStructurePointers {
                    amp_html_part,
                    html_part,
                    text_part,
                    header_part: PartPointer::root_or_nth(my_idx),
                    attachments,
                });
            }

            return Ok(SimplifiedStructurePointers {
                html_part: None,
                text_part: None,
                amp_html_part: None,
                header_part: PartPointer::root_or_nth(my_idx),
                attachments: vec![PartPointer::root_or_nth(my_idx)],
            });
        }

        // Assume text/plain content-type
        Ok(SimplifiedStructurePointers {
            text_part: Some(PartPointer::root_or_nth(my_idx)),
            html_part: None,
            amp_html_part: None,
            header_part: PartPointer::root_or_nth(my_idx),
            attachments: vec![],
        })
    }

    pub fn check_fix_conformance(
        &self,
        check: MessageConformance,
        fix: MessageConformance,
        settings: CheckFixSettings,
    ) -> Result<Option<Self>> {
        let mut msg = self.clone();
        let conformance = msg.deep_conformance_check();

        // Don't raise errors for things that we're going to fix anyway
        let check = check.difference(fix);

        if check.intersects(conformance) {
            let problems = check.intersection(conformance);
            return Err(MailParsingError::ConformanceIssues(problems));
        }

        if !fix.intersects(conformance) {
            return Ok(None);
        }

        let to_fix = fix.intersection(conformance);

        let missing_headers_only = to_fix
            .difference(
                MessageConformance::MISSING_DATE_HEADER
                    | MessageConformance::MISSING_MIME_VERSION
                    | MessageConformance::MISSING_MESSAGE_ID_HEADER,
            )
            .is_empty();

        if !missing_headers_only {
            if to_fix.contains(MessageConformance::NEEDS_TRANSFER_ENCODING) {
                // Something is 8-bit. If we're lucky, it's simply UTF-8,
                // but it could be some other "legacy" charset encoding.
                // If we've been asked to detect an encoding, try that now,
                // and re-parse the message with the re-coded input.
                // Otherwise, we'll attempt a lossy conversion to UTF-8
                // and the resulting message will likely include unicode
                // replacement characters.

                if settings.detect_encoding {
                    if let Some(data_bytes) = &settings.data_bytes {
                        let norm_settings = NormalizerSettings {
                            include_encodings: settings.include_encodings.clone(),
                            exclude_encodings: settings.exclude_encodings.clone(),
                            ..Default::default()
                        };

                        let guess =
                            charset_normalizer_rs::from_bytes(&*data_bytes, Some(norm_settings))
                                .map_err(|err| MailParsingError::CharsetDetectionFailed(err))?;
                        if let Some(best) = guess.get_best() {
                            if let Some(decoded) = best.decoded_payload() {
                                msg = MimePart::parse(decoded.to_string())?;
                            }
                        }
                    }
                }
            }

            msg = msg.rebuild(Some(&settings))?;
        }

        if to_fix.contains(MessageConformance::MISSING_DATE_HEADER) {
            msg.headers_mut().set_date(DateTime::now())?;
        }

        if to_fix.contains(MessageConformance::MISSING_MIME_VERSION) {
            msg.headers_mut().set_mime_version("1.0")?;
        }

        if to_fix.contains(MessageConformance::MISSING_MESSAGE_ID_HEADER) {
            if let Some(message_id) = &settings.message_id {
                msg.headers_mut()
                    .set_message_id(MessageID(message_id.clone().into()))?;
            }
        }

        Ok(Some(msg))
    }
}

#[derive(Default, Debug, Clone, Deserialize)]
pub struct CheckFixSettings {
    #[serde(default)]
    pub detect_encoding: bool,
    #[serde(default)]
    pub include_encodings: Vec<String>,
    #[serde(default)]
    pub exclude_encodings: Vec<String>,
    #[serde(default)]
    pub message_id: Option<String>,
    #[serde(skip)]
    pub data_bytes: Option<Arc<Box<[u8]>>>,
}

/// References the position of a MimePart by encoding the steps in
/// a tree walking operation. The encoding of PartPointer is a
/// sequence of integers that identify the index of a child part
/// by its level within the mime tree, selecting the current node
/// when no more indices remain. eg: `[]` indicates the
/// root part, while `[0]` is the 0th child of the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartPointer(Vec<u8>);

impl PartPointer {
    /// Construct a PartPointer that references the root node
    pub fn root() -> Self {
        Self(vec![])
    }

    /// Construct a PartPointer that references either the nth
    /// or the root node depending upon the passed parameter
    pub fn root_or_nth(n: Option<u8>) -> Self {
        match n {
            Some(n) => Self::nth(n),
            None => Self::root(),
        }
    }

    /// Construct a PartPointer that references the nth child
    pub fn nth(n: u8) -> Self {
        Self(vec![n])
    }

    /// Join other onto self, consuming self and producing
    /// a pointer that makes other relative to self
    pub fn append(mut self, mut other: Self) -> Self {
        self.0.append(&mut other.0);
        Self(self.0)
    }

    pub fn id_string(&self) -> String {
        let mut id = String::new();
        for p in &self.0 {
            if !id.is_empty() {
                id.push('.');
            }
            id.push_str(&p.to_string());
        }
        id
    }
}

#[derive(Debug, Clone)]
pub struct SimplifiedStructurePointers {
    /// The primary text/plain part
    pub text_part: Option<PartPointer>,
    /// The primary text/html part
    pub html_part: Option<PartPointer>,
    /// The primary text/x-amp-html part
    pub amp_html_part: Option<PartPointer>,
    /// The "top level" set of headers for the message
    pub header_part: PartPointer,
    /// all other (terminal) parts are attachments
    pub attachments: Vec<PartPointer>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SimplifiedStructure<'a> {
    pub text: Option<SharedString<'a>>,
    pub html: Option<SharedString<'a>>,
    pub amp_html: Option<SharedString<'a>>,
    pub headers: &'a HeaderMap<'a>,
    pub attachments: Vec<MimePart<'a>>,
}

#[serde_as]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachmentOptions {
    #[serde_as(as = "Option<BStringUtf8>")]
    #[serde(default)]
    pub file_name: Option<BString>,
    #[serde(default)]
    pub inline: bool,
    #[serde_as(as = "Option<BStringUtf8>")]
    #[serde(default)]
    pub content_id: Option<BString>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContentTransferEncoding {
    SevenBit,
    EightBit,
    Binary,
    QuotedPrintable,
    Base64,
}

impl FromStr for ContentTransferEncoding {
    type Err = MailParsingError;

    fn from_str(s: &str) -> Result<Self> {
        if s.eq_ignore_ascii_case("7bit") {
            Ok(Self::SevenBit)
        } else if s.eq_ignore_ascii_case("8bit") {
            Ok(Self::EightBit)
        } else if s.eq_ignore_ascii_case("binary") {
            Ok(Self::Binary)
        } else if s.eq_ignore_ascii_case("quoted-printable") {
            Ok(Self::QuotedPrintable)
        } else if s.eq_ignore_ascii_case("base64") {
            Ok(Self::Base64)
        } else {
            Err(MailParsingError::InvalidContentTransferEncoding(
                s.to_string(),
            ))
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum DecodedBody<'a> {
    Text(SharedString<'a>),
    Binary(Vec<u8>),
}

impl<'a> DecodedBody<'a> {
    pub fn to_string_lossy(&'a self) -> Cow<'a, str> {
        match self {
            Self::Text(s) => s.to_str_lossy(),
            Self::Binary(b) => String::from_utf8_lossy(b),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use std::fmt::Write;

    #[test]
    fn header_presence_conformance_cases() {
        let hp = |s: &str| {
            Header::parse_headers(s)
                .unwrap()
                .headers()
                .header_presence_conformance()
        };
        let three = MessageConformance::MISSING_DATE_HEADER
            | MessageConformance::MISSING_MESSAGE_ID_HEADER
            | MessageConformance::MISSING_MIME_VERSION;

        let all_present =
            "Date: Tue, 1 Jul 2003 10:52:37 +0200\r\nMessage-ID: <a@b.com>\r\nMIME-Version: 1.0\r\n\r\nx";
        let no_date = "Message-ID: <a@b.com>\r\nMIME-Version: 1.0\r\n\r\nx";
        let no_msgid = "Date: Tue, 1 Jul 2003 10:52:37 +0200\r\nMIME-Version: 1.0\r\n\r\nx";
        let no_mime = "Date: Tue, 1 Jul 2003 10:52:37 +0200\r\nMessage-ID: <a@b.com>\r\n\r\nx";
        let wrong_mime =
            "Date: Tue, 1 Jul 2003 10:52:37 +0200\r\nMessage-ID: <a@b.com>\r\nMIME-Version: 2.0\r\n\r\nx";
        let malformed = "Date: bogus\r\nMessage-ID: <<a@b.com>>\r\nMIME-Version: 1.0\r\n\r\nx";

        assert_eq!(hp(all_present), MessageConformance::empty());
        assert_eq!(hp(no_date), MessageConformance::MISSING_DATE_HEADER);
        assert_eq!(hp(no_msgid), MessageConformance::MISSING_MESSAGE_ID_HEADER);
        assert_eq!(hp(no_mime), MessageConformance::MISSING_MIME_VERSION);
        assert_eq!(hp(wrong_mime), MessageConformance::MISSING_MIME_VERSION);
        assert_eq!(
            hp(malformed),
            MessageConformance::MISSING_DATE_HEADER | MessageConformance::MISSING_MESSAGE_ID_HEADER
        );

        // A full parse must agree with the helper on these bits.
        for case in [
            all_present,
            no_date,
            no_msgid,
            no_mime,
            wrong_mime,
            malformed,
        ] {
            assert_eq!(
                hp(case),
                MimePart::parse(case).unwrap().conformance() & three,
                "case: {case:?}"
            );
        }
    }

    fn nested_multipart(depth: usize) -> String {
        let mut message = "Subject: outer header\r\n".to_string();

        for level in 0..depth {
            write!(
                message,
                "Content-Type: multipart/mixed; boundary=\"boundary-{level:04}\"\r\nX-Level: {level}\r\nContent-ID: <part-{level:04}>\r\n\r\n--boundary-{level:04}\r\n"
            )
            .expect("writing to a String cannot fail");
        }

        message.push_str("Content-Type: text/plain\r\n\r\nleaf");
        for level in (0..depth).rev() {
            write!(message, "\r\n--boundary-{level:04}--\r\n")
                .expect("writing to a String cannot fail");
        }

        message
    }

    #[test]
    fn deeply_nested_multipart_becomes_an_opaque_part() {
        let message = nested_multipart(5_000);
        let root = MimePart::parse(message.as_bytes()).unwrap();

        k9::assert_equal!(root.headers().subject().unwrap().unwrap(), "outer header");
        k9::assert_equal!(
            root.conformance(),
            MessageConformance::MIME_NESTING_LIMIT_EXCEEDED
                | MessageConformance::MISSING_DATE_HEADER
                | MessageConformance::MISSING_MESSAGE_ID_HEADER
                | MessageConformance::MISSING_MIME_VERSION
        );

        let mut cutoff = &root;
        let mut parsed_depth = 0;
        while let [child] = cutoff.child_parts() {
            cutoff = child;
            parsed_depth += 1;
        }

        k9::assert_equal!(parsed_depth, MAX_MIME_NESTING_DEPTH);
        k9::assert_equal!(cutoff.child_parts().len(), 0);
        k9::assert_equal!(
            cutoff.conformance(),
            MessageConformance::MIME_NESTING_LIMIT_EXCEEDED
        );
        k9::assert_equal!(message.as_bytes(), root.to_message_bytes().unwrap());

        let rebuilt = root.rebuild(None).unwrap();
        let mut rebuilt_cutoff = &rebuilt;
        while let [child] = rebuilt_cutoff.child_parts() {
            rebuilt_cutoff = child;
        }
        k9::assert_equal!(rebuilt_cutoff.child_parts().len(), 0);
        k9::assert_equal!(
            rebuilt_cutoff.conformance(),
            MessageConformance::MIME_NESTING_LIMIT_EXCEEDED
        );
        // Header formatting changes during rebuild, but the opaque body must not.
        k9::assert_equal!(cutoff.raw_body(), rebuilt_cutoff.raw_body());
        // Content-ID is omitted when rebuilding every other kind of part.
        k9::assert_equal!(rebuilt_cutoff.headers().content_id().unwrap(), None);
        // Other headers must appear exactly once.
        k9::assert_equal!(
            rebuilt_cutoff.headers().iter().count(),
            cutoff.headers().iter().count() - 1
        );
    }

    fn max_tree_depth(part: &MimePart) -> usize {
        part.child_parts()
            .iter()
            .map(|child| 1 + max_tree_depth(child))
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn multipart_nesting_at_the_limit_parses_in_full() {
        let message = nested_multipart(MAX_MIME_NESTING_DEPTH);
        let root = MimePart::parse(message.as_bytes()).unwrap();

        k9::assert_equal!(
            root.conformance()
                .contains(MessageConformance::MIME_NESTING_LIMIT_EXCEEDED),
            false
        );
        k9::assert_equal!(max_tree_depth(&root), MAX_MIME_NESTING_DEPTH);
        k9::assert_equal!(message.as_bytes(), root.to_message_bytes().unwrap());
    }

    #[test]
    fn multipart_nesting_one_over_the_limit_cuts_off_at_the_limit() {
        let message = nested_multipart(MAX_MIME_NESTING_DEPTH + 1);
        let root = MimePart::parse(message.as_bytes()).unwrap();

        k9::assert_equal!(
            root.conformance()
                .contains(MessageConformance::MIME_NESTING_LIMIT_EXCEEDED),
            true
        );
        k9::assert_equal!(max_tree_depth(&root), MAX_MIME_NESTING_DEPTH);
        k9::assert_equal!(message.as_bytes(), root.to_message_bytes().unwrap());
    }

    #[test]
    fn msg_parsing() {
        let message = concat!(
            "Subject: hello there\n",
            "From:  Someone <someone@example.com>\n",
            "\n",
            "I am the body"
        );

        let part = MimePart::parse(message).unwrap();
        k9::assert_equal!(message.as_bytes(), part.to_message_bytes().unwrap());
        assert_eq!(part.raw_body(), "I am the body");
        k9::snapshot!(
            part.body(),
            r#"
Ok(
    Text(
        "I am the body",
    ),
)
"#
        );

        k9::snapshot!(
            BString::from(part.rebuild(None).unwrap().to_message_bytes().unwrap()),
            r#"
Content-Type: text/plain;\r
\tcharset="us-ascii"\r
Subject: hello there\r
From: Someone <someone@example.com>\r
\r
I am the body\r

"#
        );
    }

    #[test]
    fn mime_bogus_body() {
        let message = concat!(
            "Subject: hello there\n",
            "From: Someone <someone@example.com>\n",
            "Mime-Version: 1.0\n",
            "Content-Type: text/plain\n",
            "Content-Transfer-Encoding: base64\n",
            "\n",
            "hello\n"
        );

        let part = MimePart::parse(message).unwrap();
        assert_eq!(
            part.body().unwrap_err(),
            MailParsingError::BodyParse(
                "base64 decode: invalid length at 4 b='o' in hello\n".to_string()
            )
        );
    }

    #[test]
    fn mime_encoded_body() {
        let message = concat!(
            "Subject: hello there\n",
            "From: Someone <someone@example.com>\n",
            "Mime-Version: 1.0\n",
            "Content-Type: text/plain\n",
            "Content-Transfer-Encoding: base64\n",
            "\n",
            "aGVsbG8K\n"
        );

        let part = MimePart::parse(message).unwrap();
        k9::assert_equal!(message.as_bytes(), part.to_message_bytes().unwrap());
        assert_eq!(part.raw_body(), "aGVsbG8K\n");
        k9::snapshot!(
            part.body(),
            r#"
Ok(
    Text(
        "hello
",
    ),
)
"#
        );

        k9::snapshot!(
            BString::from(part.rebuild(None).unwrap().to_message_bytes().unwrap()),
            r#"
Content-Type: text/plain;\r
\tcharset="us-ascii"\r
Content-Transfer-Encoding: quoted-printable\r
Subject: hello there\r
From: Someone <someone@example.com>\r
MIME-Version: 1.0\r
\r
hello=0A\r

"#
        );
    }

    #[test]
    fn mime_multipart_1() {
        let message = concat!(
            "Subject: This is a test email\n",
            "Content-Type: multipart/alternative; boundary=foobar\n",
            "Mime-Version: 1.0\n",
            "Date: Sun, 02 Oct 2016 07:06:22 -0700 (PDT)\n",
            "\n",
            "--foobar\n",
            "Content-Type: text/plain; charset=utf-8\n",
            "Content-Transfer-Encoding: quoted-printable\n",
            "\n",
            "This is the plaintext version, in utf-8. Proof by Euro: =E2=82=AC\n",
            "--foobar\n",
            "Content-Type: text/html\n",
            "Content-Transfer-Encoding: base64\n",
            "\n",
            "PGh0bWw+PGJvZHk+VGhpcyBpcyB0aGUgPGI+SFRNTDwvYj4gdmVyc2lvbiwgaW4g \n",
            "dXMtYXNjaWkuIFByb29mIGJ5IEV1cm86ICZldXJvOzwvYm9keT48L2h0bWw+Cg== \n",
            "--foobar--\n",
            "After the final boundary stuff gets ignored.\n"
        );

        let part = MimePart::parse(message).unwrap();

        k9::assert_equal!(message.as_bytes(), part.to_message_bytes().unwrap());

        let children = part.child_parts();
        k9::assert_equal!(children.len(), 2);

        k9::snapshot!(
            children[0].body(),
            r#"
Ok(
    Text(
        "This is the plaintext version, in utf-8. Proof by Euro: €\r
",
    ),
)
"#
        );
        k9::snapshot!(
            children[1].body(),
            r#"
Ok(
    Text(
        "<html><body>This is the <b>HTML</b> version, in us-ascii. Proof by Euro: &euro;</body></html>
",
    ),
)
"#
        );
    }

    #[test]
    fn mutate_1() {
        let message = concat!(
            "Subject: This is a test email\r\n",
            "Content-Type: multipart/alternative; boundary=foobar\r\n",
            "Mime-Version: 1.0\r\n",
            "Date: Sun, 02 Oct 2016 07:06:22 -0700 (PDT)\r\n",
            "\r\n",
            "--foobar\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n",
            "\r\n",
            "This is the plaintext version, in utf-8. Proof by Euro: =E2=82=AC\r\n",
            "--foobar\r\n",
            "Content-Type: text/html\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "PGh0bWw+PGJvZHk+VGhpcyBpcyB0aGUgPGI+SFRNTDwvYj4gdmVyc2lvbiwgaW4g \r\n",
            "dXMtYXNjaWkuIFByb29mIGJ5IEV1cm86ICZldXJvOzwvYm9keT48L2h0bWw+Cg== \r\n",
            "--foobar--\r\n",
            "After the final boundary stuff gets ignored.\r\n"
        );

        let mut part = MimePart::parse(message).unwrap();
        k9::assert_equal!(message.as_bytes(), part.to_message_bytes().unwrap());
        fn munge(part: &mut MimePart) {
            let headers = part.headers_mut();
            headers.push(Header::with_name_value("X-Woot", "Hello"));
            headers.insert(0, Header::with_name_value("X-First", "at the top"));
            headers.retain(|hdr| !hdr.get_name().eq_ignore_ascii_case(b"date"));
        }
        munge(&mut part);

        let re_encoded = BString::from(part.to_message_bytes().unwrap());
        k9::snapshot!(
            re_encoded,
            r#"
X-First: at the top\r
Subject: This is a test email\r
Content-Type: multipart/alternative; boundary=foobar\r
Mime-Version: 1.0\r
X-Woot: Hello\r
\r
--foobar\r
Content-Type: text/plain; charset=utf-8\r
Content-Transfer-Encoding: quoted-printable\r
\r
This is the plaintext version, in utf-8. Proof by Euro: =E2=82=AC\r
--foobar\r
Content-Type: text/html\r
Content-Transfer-Encoding: base64\r
\r
PGh0bWw+PGJvZHk+VGhpcyBpcyB0aGUgPGI+SFRNTDwvYj4gdmVyc2lvbiwgaW4g \r
dXMtYXNjaWkuIFByb29mIGJ5IEV1cm86ICZldXJvOzwvYm9keT48L2h0bWw+Cg== \r
--foobar--\r
After the final boundary stuff gets ignored.\r

"#
        );

        eprintln!("part before mutate:\n{part:#?}");

        part.child_parts_mut().retain(|part| {
            let ct = part.headers().content_type().unwrap().unwrap();
            ct.value == "text/html"
        });

        eprintln!("part with html removed is:\n{part:#?}");

        let re_encoded = BString::from(part.to_message_bytes().unwrap());
        k9::snapshot!(
            re_encoded,
            r#"
X-First: at the top\r
Subject: This is a test email\r
Content-Type: multipart/alternative; boundary=foobar\r
Mime-Version: 1.0\r
X-Woot: Hello\r
\r
--foobar\r
Content-Type: text/html\r
Content-Transfer-Encoding: base64\r
\r
PGh0bWw+PGJvZHk+VGhpcyBpcyB0aGUgPGI+SFRNTDwvYj4gdmVyc2lvbiwgaW4g \r
dXMtYXNjaWkuIFByb29mIGJ5IEV1cm86ICZldXJvOzwvYm9keT48L2h0bWw+Cg== \r
--foobar--\r
After the final boundary stuff gets ignored.\r

"#
        );
    }

    #[test]
    fn replace_text_body() {
        let mut part = MimePart::new_text_plain("Hello 👻\r\n").unwrap();
        let encoded = BString::from(part.to_message_bytes().unwrap());
        k9::snapshot!(
            &encoded,
            r#"
Content-Type: text/plain;\r
\tcharset="utf-8"\r
Content-Transfer-Encoding: base64\r
\r
SGVsbG8g8J+Ruw0K\r

"#
        );

        part.replace_text_body("text/plain", "Hello 🚀\r\n")
            .unwrap();
        let encoded = BString::from(part.to_message_bytes().unwrap());
        k9::snapshot!(
            &encoded,
            r#"
Content-Type: text/plain;\r
\tcharset="utf-8"\r
Content-Transfer-Encoding: base64\r
\r
SGVsbG8g8J+agA0K\r

"#
        );
    }

    #[test]
    fn transfer_decoded_body_preserves_octets() {
        // A quoted-printable text part whose declared charset differs from the
        // octets it contains. transfer_decoded_body must undo the QP but leave
        // the raw bytes untouched.
        let input = concat!(
            "Content-Type: text/rfc822-headers; charset=\"shift_jis\"\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n",
            "\r\n",
            "Subject: =93=FA=96=7B=8C=EA\r\n",
        );
        let part = MimePart::parse(input).unwrap();
        k9::assert_equal!(
            part.transfer_decoded_body().unwrap(),
            b"Subject: \x93\xFA\x96\x7B\x8C\xEA\r\n".to_vec()
        );
    }

    #[test]
    fn construct_1() {
        let input_text = "Well, hello there! This is the plaintext version, in utf-8. Here's a Euro: €, and here are some emoji 👻 🍉 💩 and this long should be long enough that we wrap it in the returned part, let's see how that turns out!\r\n";

        let part = MimePart::new_text_plain(input_text).unwrap();

        let encoded = BString::from(part.to_message_bytes().unwrap());
        k9::snapshot!(
            &encoded,
            r#"
Content-Type: text/plain;\r
\tcharset="utf-8"\r
Content-Transfer-Encoding: quoted-printable\r
\r
Well, hello there! This is the plaintext version, in utf-8. Here's a Euro: =\r
=E2=82=AC, and here are some emoji =F0=9F=91=BB =F0=9F=8D=89 =F0=9F=92=A9 a=\r
nd this long should be long enough that we wrap it in the returned part, le=\r
t's see how that turns out!\r

"#
        );

        let parsed_part = MimePart::parse(encoded.clone()).unwrap();
        k9::assert_equal!(encoded, parsed_part.to_message_bytes().unwrap());
        k9::assert_equal!(part.body().unwrap(), DecodedBody::Text(input_text.into()));
        k9::snapshot!(
            parsed_part.simplified_structure_pointers(),
            "
Ok(
    SimplifiedStructurePointers {
        text_part: Some(
            PartPointer(
                [],
            ),
        ),
        html_part: None,
        amp_html_part: None,
        header_part: PartPointer(
            [],
        ),
        attachments: [],
    },
)
"
        );
    }

    #[test]
    fn construct_2() {
        let msg = MimePart::new_multipart(
            "multipart/mixed",
            vec![
                MimePart::new_text_plain("plain text").unwrap(),
                MimePart::new_html("<b>rich</b> text").unwrap(),
                MimePart::new_binary(
                    "application/octet-stream",
                    &[0, 1, 2, 3],
                    Some(&AttachmentOptions {
                        file_name: Some("woot.bin".into()),
                        inline: false,
                        content_id: Some("woot.id".into()),
                    }),
                )
                .unwrap(),
            ],
            Some(b"my-boundary"),
        )
        .unwrap();
        k9::snapshot!(
            BString::from(msg.to_message_bytes().unwrap()),
            r#"
Content-Type: multipart/mixed;\r
\tboundary="my-boundary"\r
\r
--my-boundary\r
Content-Type: text/plain;\r
\tcharset="us-ascii"\r
\r
plain text\r
--my-boundary\r
Content-Type: text/html;\r
\tcharset="us-ascii"\r
\r
<b>rich</b> text\r
--my-boundary\r
Content-Disposition: attachment;\r
\tfilename="woot.bin"\r
Content-ID: <woot.id>\r
Content-Type: application/octet-stream;\r
\tname="woot.bin"\r
Content-Transfer-Encoding: base64\r
\r
AAECAw==\r
--my-boundary--\r

"#
        );

        k9::snapshot!(
            msg.simplified_structure_pointers(),
            "
Ok(
    SimplifiedStructurePointers {
        text_part: Some(
            PartPointer(
                [
                    0,
                ],
            ),
        ),
        html_part: Some(
            PartPointer(
                [
                    1,
                ],
            ),
        ),
        amp_html_part: None,
        header_part: PartPointer(
            [],
        ),
        attachments: [
            PartPointer(
                [
                    2,
                ],
            ),
        ],
    },
)
"
        );
    }

    #[test]
    fn simplified_structure_body_with_content_id() {
        for (content_type, body) in [
            ("text/plain", "Plain text body with a Content-ID"),
            ("text/html", "<p>HTML body with a Content-ID</p>"),
            ("text/x-amp-html", "<p>AMP body with a Content-ID</p>"),
        ] {
            for disposition in [
                "",
                "Content-Disposition: inline\r\n",
                "Content-Disposition: Inline\r\n",
            ] {
                let message = format!(
                    "Content-Type: {content_type}; charset=us-ascii\r\n\
                     Content-ID: <body@example.com>\r\n\
                     Content-Transfer-Encoding: quoted-printable\r\n\
                     {disposition}\r\n{body}"
                );
                let part = MimePart::parse(message).unwrap();
                let structure = part.simplified_structure_pointers().unwrap();
                let body_ptr = match content_type {
                    "text/plain" => structure.text_part,
                    "text/html" => structure.html_part,
                    _ => structure.amp_html_part,
                };
                let body_part = part
                    .resolve_ptr(body_ptr.expect("expected message body"))
                    .unwrap();
                assert_eq!(body_part.body().unwrap(), DecodedBody::Text(body.into()));
                assert_eq!(
                    body_part.headers().content_id().unwrap().unwrap().0,
                    "body@example.com"
                );
                assert!(structure.attachments.is_empty());
            }
        }
    }

    #[test]
    fn simplified_structure_content_id_body_with_text_attachment() {
        for attachment_headers in [
            "Content-Type: text/plain\r\nContent-Disposition: attachment\r\n",
            "Content-Type: text/plain\r\nContent-Disposition: attachment; filename=notes.txt\r\n",
            "Content-Type: text/plain; name=notes.txt\r\n",
        ] {
            let message = format!(
                "Content-Type: multipart/mixed; boundary=parts\r\n\r\n\
                 --parts\r\n\
                 Content-Type: text/plain; charset=us-ascii\r\n\
                 Content-ID: <body@example.com>\r\n\
                 Content-Transfer-Encoding: quoted-printable\r\n\r\n\
                 Message body=21\r\n\
                 --parts\r\n\
                 Content-ID: <attachment@example.com>\r\n\
                 {attachment_headers}\r\n\
                 Attachment contents\r\n\
                 --parts--\r\n"
            );
            let part = MimePart::parse(message).unwrap();
            let structure = part.simplified_structure().unwrap();
            assert_eq!(structure.text.unwrap(), "Message body!\r\n");
            assert_eq!(structure.attachments.len(), 1);
            assert_eq!(
                structure.attachments[0].body().unwrap(),
                DecodedBody::Text("Attachment contents\r\n".into())
            );
        }
    }

    #[test]
    fn attachment_name_order_prefers_content_disposition() {
        let message = concat!(
            "Content-Type: multipart/mixed;\r\n",
            "	boundary=\"woot\"\r\n",
            "\r\n",
            "--woot\r\n",
            "Content-Type: text/plain;\r\n",
            "	charset=\"us-ascii\"\r\n",
            "\r\n",
            "Hello, I am the main message content\r\n",
            "--woot\r\n",
            "Content-Disposition: attachment;\r\n",
            "	filename=cdname\r\n",
            "Content-Type: application/octet-stream;\r\n",
            "	name=ctname\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "u6o=\r\n",
            "--woot--\r\n"
        );
        let part = MimePart::parse(message).unwrap();
        let structure = part.simplified_structure().unwrap();

        k9::assert_equal!(
            structure.attachments[0].rfc2045_info().attachment_options,
            Some(AttachmentOptions {
                content_id: None,
                inline: false,
                file_name: Some("cdname".into()),
            })
        );
    }

    #[test]
    fn attachment_name_accepts_content_type_name() {
        let message = concat!(
            "Content-Type: multipart/mixed;\r\n",
            "	boundary=\"woot\"\r\n",
            "\r\n",
            "--woot\r\n",
            "Content-Type: text/plain;\r\n",
            "	charset=\"us-ascii\"\r\n",
            "\r\n",
            "Hello, I am the main message content\r\n",
            "--woot\r\n",
            "Content-Disposition: attachment\r\n",
            "Content-Type: application/octet-stream;\r\n",
            "	name=ctname\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "\r\n",
            "u6o=\r\n",
            "--woot--\r\n"
        );
        let part = MimePart::parse(message).unwrap();
        let structure = part.simplified_structure().unwrap();

        k9::assert_equal!(
            structure.attachments[0].rfc2045_info().attachment_options,
            Some(AttachmentOptions {
                content_id: None,
                inline: false,
                file_name: Some("ctname".into()),
            })
        );
    }

    #[test]
    fn funky_headers() {
        let message = concat!(
            "Subject\r\n",
            "Other:\r\n",
            "Content-Type: multipart/alternative; boundary=foobar\r\n",
            "Mime-Version: 1.0\r\n",
            "Date: Sun, 02 Oct 2016 07:06:22 -0700 (PDT)\r\n",
            "\r\n",
            "The body.\r\n"
        );

        let part = MimePart::parse(message).unwrap();
        assert!(part
            .conformance()
            .contains(MessageConformance::MISSING_COLON_VALUE));
    }

    /// This is a regression test for an issue where we'd interpret the
    /// binary bytes as default windows-1252 codepage charset, and mangle them.
    /// The high byte is sufficient to trigger the offending code prior
    /// to the fix
    #[test]
    fn rebuild_binary() {
        let expect = &[0, 1, 2, 3, 0xbe, 4, 5];
        let part = MimePart::new_binary("applicat/octet-stream", expect, None).unwrap();

        let rebuilt = part.rebuild(None).unwrap();
        let body = rebuilt.body().unwrap();

        assert_eq!(body, DecodedBody::Binary(expect.to_vec()));
    }

    /// Validate that we don't lose supplemental mime parameters like:
    /// `Content-Type: text/calendar; method=REQUEST`
    #[test]
    fn rebuild_invitation() {
        let message = concat!(
            "Subject: Test for events 2\r\n",
            "Content-Type: multipart/mixed;\r\n",
            " boundary=8a54d64d7ad7c04a084478052b36cbe1609b33bf3a41203aaee8dd642cd3\r\n",
            "\r\n",
            "--8a54d64d7ad7c04a084478052b36cbe1609b33bf3a41203aaee8dd642cd3\r\n",
            "Content-Type: multipart/alternative;\r\n",
            " boundary=a4e0aff9e05c7d94e2e13bd5590302f7802daac1e952c065207790d15a9f\r\n",
            "\r\n",
            "--a4e0aff9e05c7d94e2e13bd5590302f7802daac1e952c065207790d15a9f\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n",
            "Content-Type: text/plain; charset=UTF-8\r\n",
            "\r\n",
            "This is a test for calendar event invitation\r\n",
            "--a4e0aff9e05c7d94e2e13bd5590302f7802daac1e952c065207790d15a9f\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n",
            "Content-Type: text/html; charset=UTF-8\r\n",
            "\r\n",
            "<p>This is a test for calendar event invitation</p>\r\n",
            "--a4e0aff9e05c7d94e2e13bd5590302f7802daac1e952c065207790d15a9f--\r\n",
            "\r\n",
            "--8a54d64d7ad7c04a084478052b36cbe1609b33bf3a41203aaee8dd642cd3\r\n",
            "Content-Disposition: inline; name=\"Invitation.ics\"\r\n",
            "Content-Type: text/calendar; method=REQUEST; name=\"Invitation.ics\"\r\n",
            "\r\n",
            "Invitation\r\n",
            "--8a54d64d7ad7c04a084478052b36cbe1609b33bf3a41203aaee8dd642cd3\r\n",
            "Content-Disposition: attachment; filename=\"event.ics\"\r\n",
            "Content-Type: application/ics\r\n",
            "\r\n",
            "Event\r\n",
            "--8a54d64d7ad7c04a084478052b36cbe1609b33bf3a41203aaee8dd642cd3--\r\n",
            "\r\n"
        );

        let part = MimePart::parse(message).unwrap();
        let rebuilt = part.rebuild(None).unwrap();

        k9::snapshot!(
            BString::from(rebuilt.to_message_bytes().unwrap()),
            r#"
Content-Type: multipart/mixed;\r
\tboundary="8a54d64d7ad7c04a084478052b36cbe1609b33bf3a41203aaee8dd642cd3"\r
Subject: Test for events 2\r
\r
--8a54d64d7ad7c04a084478052b36cbe1609b33bf3a41203aaee8dd642cd3\r
Content-Type: multipart/alternative;\r
\tboundary="a4e0aff9e05c7d94e2e13bd5590302f7802daac1e952c065207790d15a9f"\r
\r
--a4e0aff9e05c7d94e2e13bd5590302f7802daac1e952c065207790d15a9f\r
Content-Type: text/plain;\r
\tcharset="us-ascii"\r
\r
This is a test for calendar event invitation\r
--a4e0aff9e05c7d94e2e13bd5590302f7802daac1e952c065207790d15a9f\r
Content-Type: text/html;\r
\tcharset="us-ascii"\r
\r
<p>This is a test for calendar event invitation</p>\r
--a4e0aff9e05c7d94e2e13bd5590302f7802daac1e952c065207790d15a9f--\r
--8a54d64d7ad7c04a084478052b36cbe1609b33bf3a41203aaee8dd642cd3\r
Content-Type: text/calendar;\r
\tcharset="us-ascii";\r
\tmethod="REQUEST";\r
\tname="Invitation.ics"\r
Content-Disposition: inline;\r
\tname="Invitation.ics"\r
\r
Invitation\r
--8a54d64d7ad7c04a084478052b36cbe1609b33bf3a41203aaee8dd642cd3\r
Content-Disposition: attachment;\r
\tfilename="event.ics"\r
Content-Type: application/ics;\r
\tname="event.ics"\r
Content-Transfer-Encoding: base64\r
\r
RXZlbnQNCg==\r
--8a54d64d7ad7c04a084478052b36cbe1609b33bf3a41203aaee8dd642cd3--\r

"#
        );
    }

    /// Verify that a text part with an explicit
    /// `Content-Disposition: attachment; filename="invite.ics"` retains that
    /// disposition after a rebuild.
    #[test]
    fn rebuild_preserves_content_disposition_for_text_calendar_attachment() {
        let long_description = format!("DESCRIPTION:{}", "x".repeat(1100));
        let message = format!(
            "Content-Type: multipart/mixed; boundary=cal-boundary\r\n\
             \r\n\
             --cal-boundary\r\n\
             Content-Type: text/plain; charset=us-ascii\r\n\
             \r\n\
             Please confirm.\r\n\
             --cal-boundary\r\n\
             Content-Disposition: attachment; filename=\"invite.ics\"\r\n\
             Content-Type: text/calendar; charset=utf-8; method=REQUEST\r\n\
             \r\n\
             BEGIN:VCALENDAR\r\n\
             VERSION:2.0\r\n\
             PRODID:-//Example//EN\r\n\
             BEGIN:VEVENT\r\n\
             UID:12345@example.com\r\n\
             {long_description}\r\n\
             END:VEVENT\r\n\
             END:VCALENDAR\r\n\
             --cal-boundary--\r\n"
        );

        let part = MimePart::parse(message.as_str()).unwrap();
        let rebuilt = part.rebuild(None).unwrap();

        k9::snapshot!(
            BString::from(rebuilt.to_message_bytes().unwrap()),
            r#"
Content-Type: multipart/mixed;\r
\tboundary="cal-boundary"\r
\r
--cal-boundary\r
Content-Type: text/plain;\r
\tcharset="us-ascii"\r
\r
Please confirm.\r
--cal-boundary\r
Content-Type: text/calendar;\r
\tcharset="us-ascii";\r
\tmethod="REQUEST"\r
Content-Transfer-Encoding: quoted-printable\r
Content-Disposition: attachment;\r
\tfilename="invite.ics"\r
\r
BEGIN:VCALENDAR\r
VERSION:2.0\r
PRODID:-//Example//EN\r
BEGIN:VEVENT\r
UID:12345@example.com\r
DESCRIPTION:xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx=\r
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx=\r
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx=\r
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx=\r
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx=\r
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx=\r
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx=\r
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx=\r
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx=\r
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx=\r
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx=\r
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx=\r
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx=\r
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx=\r
xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\r
END:VEVENT\r
END:VCALENDAR\r
--cal-boundary--\r

"#
        );
    }

    // https://github.com/KumoCorp/kumomta/issues/584
    // A text/calendar part declares 7bit but contains a UTF-8 byte
    // sequence (the `ä` in the DESCRIPTION). Fixing NEEDS_TRANSFER_ENCODING
    // re-encodes the part, and its Content-Disposition must survive.
    #[test]
    fn check_fix_preserves_content_disposition_on_reencoded_calendar() {
        let message = concat!(
            "Content-Type: multipart/mixed; boundary=\"mixed-boundary\"\r\n",
            "MIME-Version: 1.0\r\n",
            "Subject: Test\r\n",
            "From: test-from@example.com\r\n",
            "To: test-to@example.com\r\n",
            "Date: Thu, 13 Aug 2026 14:46:19 -0000\r\n",
            "Message-ID: <178601317973@localhost>\r\n",
            "\r\n",
            "--mixed-boundary\r\n",
            "Content-Type: text/calendar; charset=\"utf-8\"\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Transfer-Encoding: 7bit\r\n",
            "Content-Disposition: attachment; filename=\"Calendar invite.ics\"\r\n",
            "\r\n",
            "BEGIN:VCALENDAR\r\n",
            "VERSION:2.0\r\n",
            "BEGIN:VEVENT\r\n",
            "UID:test-uid@example.com\r\n",
            "DESCRIPTION:Organizer: T\u{00e4}st\r\n",
            "SUMMARY:Mailtest\r\n",
            "END:VEVENT\r\n",
            "END:VCALENDAR\r\n",
            "--mixed-boundary--\r\n",
        );

        let msg = MimePart::parse(message).unwrap();
        let rebuilt = msg
            .check_fix_conformance(
                MessageConformance::default(),
                MessageConformance::NEEDS_TRANSFER_ENCODING,
                CheckFixSettings::default(),
            )
            .unwrap()
            .unwrap();

        k9::snapshot!(
            BString::from(rebuilt.to_message_bytes().unwrap()),
            r#"
Content-Type: multipart/mixed;\r
\tboundary="mixed-boundary"\r
MIME-Version: 1.0\r
Subject: Test\r
From: <test-from@example.com>\r
To: <test-to@example.com>\r
Date: Thu, 13 Aug 2026 14:46:19 +0000\r
Message-ID: <178601317973@localhost>\r
\r
--mixed-boundary\r
Content-Type: text/calendar;\r
\tcharset="utf-8"\r
Content-Transfer-Encoding: quoted-printable\r
MIME-Version: 1.0\r
Content-Disposition: attachment;\r
\tfilename="Calendar invite.ics"\r
\r
BEGIN:VCALENDAR\r
VERSION:2.0\r
BEGIN:VEVENT\r
UID:test-uid@example.com\r
DESCRIPTION:Organizer: T=C3=A4st\r
SUMMARY:Mailtest\r
END:VEVENT\r
END:VCALENDAR\r
--mixed-boundary--\r

"#
        );
    }

    #[test]
    fn check_conformance_angle_msg_id() {
        const DOUBLE_ANGLE_ONLY: &str = "Subject: hello\r
Message-ID: <<1234@example.com>>\r
\r
Hello";
        let msg = MimePart::parse(DOUBLE_ANGLE_ONLY).unwrap();
        k9::snapshot!(
            msg.check_fix_conformance(
                MessageConformance::MISSING_MESSAGE_ID_HEADER,
                MessageConformance::empty(),
                CheckFixSettings::default(),
            )
            .unwrap_err()
            .to_string(),
            "Message has conformance issues: MISSING_MESSAGE_ID_HEADER"
        );

        let rebuilt = BString::from(
            msg.check_fix_conformance(
                MessageConformance::MISSING_MESSAGE_ID_HEADER,
                MessageConformance::MISSING_MESSAGE_ID_HEADER,
                CheckFixSettings {
                    message_id: Some("id@example.com".to_string()),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap()
            .to_message_bytes()
            .unwrap(),
        );

        k9::snapshot!(
            rebuilt,
            r#"
Subject: hello\r
Message-ID: <id@example.com>\r
\r
Hello
"#
        );

        const DOUBLE_ANGLE_AND_LONG_LINE: &str = "Subject: hello\r
Message-ID: <<1234@example.com>>\r
\r
Hello this is a really long line Hello this is a really long line \
Hello this is a really long line Hello this is a really long line \
Hello this is a really long line Hello this is a really long line \
Hello this is a really long line Hello this is a really long line \
Hello this is a really long line Hello this is a really long line \
Hello this is a really long line Hello this is a really long line \
Hello this is a really long line Hello this is a really long line
";
        let msg = MimePart::parse(DOUBLE_ANGLE_AND_LONG_LINE).unwrap();
        let rebuilt = BString::from(
            msg.check_fix_conformance(
                MessageConformance::MISSING_COLON_VALUE,
                MessageConformance::MISSING_MESSAGE_ID_HEADER | MessageConformance::LINE_TOO_LONG,
                CheckFixSettings {
                    message_id: Some("id@example.com".to_string()),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap()
            .to_message_bytes()
            .unwrap(),
        );

        k9::snapshot!(
            rebuilt,
            r#"
Content-Type: text/plain;\r
\tcharset="us-ascii"\r
Content-Transfer-Encoding: quoted-printable\r
Subject: hello\r
Message-ID: <id@example.com>\r
\r
Hello this is a really long line Hello this is a really long line Hello thi=\r
s is a really long line Hello this is a really long line Hello this is a re=\r
ally long line Hello this is a really long line Hello this is a really long=\r
 line Hello this is a really long line Hello this is a really long line Hel=\r
lo this is a really long line Hello this is a really long line Hello this i=\r
s a really long line Hello this is a really long line Hello this is a reall=\r
y long line=0A\r

"#
        );
    }

    // https://github.com/KumoCorp/kumomta/issues/607
    // Adding a missing Date/Message-ID header to a multipart message whose
    // body begins with a blank line before the first boundary must not
    // disturb the body. Previously the leading `\r\n` was rewritten as
    // `\n\r`, moving the boundary off the start of its line and altering
    // the bytes covered by a DKIM signature.
    #[test]
    fn check_fix_missing_headers_preserves_leading_blank_line() {
        const CONTENT: &str = concat!(
            "From: sender@example.com\r\n",
            "To: recipient@example.com\r\n",
            "Subject: test\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/alternative; boundary=b1\r\n",
            "\r\n",
            "\r\n",
            "--b1\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "hello\r\n",
            "--b1--\r\n",
        );
        let msg = MimePart::parse(CONTENT).unwrap();
        let rebuilt = BString::from(
            msg.check_fix_conformance(
                MessageConformance::default(),
                MessageConformance::MISSING_DATE_HEADER
                    | MessageConformance::MISSING_MESSAGE_ID_HEADER,
                CheckFixSettings {
                    message_id: Some("id@example.com".to_string()),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap()
            .to_message_bytes()
            .unwrap(),
        );

        // The header/body separator is followed by the untouched body: a
        // blank line and then the boundary at the start of its own line.
        k9::assert_equal!(
            rebuilt.find("\r\n\r\n").map(|pos| &rebuilt[pos..]),
            Some(&b"\r\n\r\n\r\n--b1\r\nContent-Type: text/plain\r\n\r\nhello\r\n--b1--\r\n"[..])
        );
    }

    // The intro (the preamble before the first boundary) must survive a
    // parse/serialize round-trip unchanged, whether it is a blank line or
    // textual preamble text. The fixed slicing had previously shifted every
    // nonempty intro by one byte; this covers the textual-preamble case,
    // not just the blank-line variant checked above.
    #[test]
    fn multipart_preamble_round_trip() {
        const CONTENT: &str = concat!(
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/alternative; boundary=b1\r\n",
            "\r\n",
            "This is a multi-part message in MIME format.\r\n",
            "--b1\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "hello\r\n",
            "--b1--\r\n",
        );
        let msg = MimePart::parse(CONTENT).unwrap();
        k9::assert_equal!(
            BString::from(msg.to_message_bytes().unwrap()),
            BString::from(CONTENT)
        );
    }

    // The epilogue (the text after the closing boundary) must survive a
    // parse/serialize round-trip unchanged, alongside a leading preamble.
    #[test]
    fn multipart_epilogue_round_trip() {
        const CONTENT: &str = concat!(
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/alternative; boundary=b1\r\n",
            "\r\n",
            "This is a multi-part message in MIME format.\r\n",
            "--b1\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "hello\r\n",
            "--b1--\r\n",
            "This is the epilogue, ignored by conformant readers.\r\n",
        );
        let msg = MimePart::parse(CONTENT).unwrap();
        k9::assert_equal!(
            BString::from(msg.to_message_bytes().unwrap()),
            BString::from(CONTENT)
        );
    }

    // A message using bare LF line endings throughout, with a preamble and an
    // epilogue, must round-trip byte-identical. The LF-only line ending is
    // preserved rather than canonicalized to CRLF.
    #[test]
    fn multipart_lf_only_round_trip() {
        const CONTENT: &str = concat!(
            "MIME-Version: 1.0\n",
            "Content-Type: multipart/alternative; boundary=b1\n",
            "\n",
            "This is a multi-part message in MIME format.\n",
            "--b1\n",
            "Content-Type: text/plain\n",
            "\n",
            "hello\n",
            "--b1--\n",
            "epilogue\n",
        );
        let msg = MimePart::parse(CONTENT).unwrap();
        k9::assert_equal!(
            BString::from(msg.to_message_bytes().unwrap()),
            BString::from(CONTENT)
        );
    }

    #[test]
    fn check_conformance() {
        const MULTI_HEADER_CONTENT: &str =
        "X-Hello: there\r\nX-Header: value\r\nSubject: Hello\r\nX-Header: another value\r\nFrom :Someone@somewhere\r\n\r\nBody";

        let msg = MimePart::parse(MULTI_HEADER_CONTENT).unwrap();
        let rebuilt = BString::from(
            msg.check_fix_conformance(
                MessageConformance::default(),
                MessageConformance::MISSING_MIME_VERSION,
                CheckFixSettings::default(),
            )
            .unwrap()
            .unwrap()
            .to_message_bytes()
            .unwrap(),
        );
        k9::snapshot!(
            rebuilt,
            r#"
X-Hello: there\r
X-Header: value\r
Subject: Hello\r
X-Header: another value\r
From :Someone@somewhere\r
MIME-Version: 1.0\r
\r
Body
"#
        );

        let msg = MimePart::parse(MULTI_HEADER_CONTENT).unwrap();
        let rebuilt = BString::from(
            msg.check_fix_conformance(
                MessageConformance::default(),
                MessageConformance::MISSING_MIME_VERSION | MessageConformance::NAME_ENDS_WITH_SPACE,
                CheckFixSettings::default(),
            )
            .unwrap()
            .unwrap()
            .to_message_bytes()
            .unwrap(),
        );
        k9::snapshot!(
            rebuilt,
            r#"
Content-Type: text/plain;\r
\tcharset="us-ascii"\r
X-Hello: there\r
X-Header: value\r
Subject: Hello\r
X-Header: another value\r
From: <Someone@somewhere>\r
MIME-Version: 1.0\r
\r
Body\r

"#
        );
    }

    #[test]
    fn check_fix_latin_input() {
        const POUNDS: &[u8] = b"Subject: \xa3\r\n\r\nGBP\r\n";
        let msg = MimePart::parse(POUNDS).unwrap();
        assert_eq!(
            msg.conformance(),
            MessageConformance::NEEDS_TRANSFER_ENCODING
                | MessageConformance::MISSING_DATE_HEADER
                | MessageConformance::MISSING_MESSAGE_ID_HEADER
                | MessageConformance::MISSING_MIME_VERSION
        );
        let rebuilt = msg
            .check_fix_conformance(
                MessageConformance::default(),
                MessageConformance::NEEDS_TRANSFER_ENCODING,
                CheckFixSettings {
                    detect_encoding: true,
                    include_encodings: vec!["iso-8859-1".to_string()],
                    data_bytes: Some(Arc::new(POUNDS.into())),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();

        let subject = rebuilt.headers.subject().unwrap().unwrap();
        assert_eq!(subject, "£");
    }

    // The issue here is that the message is text/plain with no explicit
    // charset, and is thus implicitly us-ascii.  But the part is actually
    // utf-8 content inside base64. Since the transfer encoding is 7-bit
    // it doesn't get flagged as improper encoding during the initial
    // parse.
    // We want to ensure that it is found during check-fix, and is corrected.
    #[test]
    fn check_fix_utf8_inside_transfer_encoding() {
        const CONTENT: &str = "Subject: hello\r\nContent-Type: text/plain\r\nContent-Transfer-Encoding: base64\r\n\r\n2KrYs9iqDQoNCg==\r\n";

        let msg = MimePart::parse(CONTENT).unwrap();

        // Initial parse cannot see that the content is actually utf-8,
        // which conflicts with the implicit us-ascii charset for a text/ part.
        assert_eq!(
            msg.conformance(),
            MessageConformance::MISSING_DATE_HEADER
                | MessageConformance::MISSING_MESSAGE_ID_HEADER
                | MessageConformance::MISSING_MIME_VERSION
        );

        // Deep check flags the invalid charset and sets NEEDS_TRANSFER_ENCODING
        assert_eq!(
            msg.deep_conformance_check(),
            MessageConformance::NEEDS_TRANSFER_ENCODING
                | MessageConformance::MISSING_DATE_HEADER
                | MessageConformance::MISSING_MESSAGE_ID_HEADER
                | MessageConformance::MISSING_MIME_VERSION
        );
        let rebuilt = msg
            .check_fix_conformance(
                MessageConformance::default(),
                MessageConformance::NEEDS_TRANSFER_ENCODING,
                CheckFixSettings::default(),
            )
            .unwrap()
            .unwrap();

        eprintln!("{rebuilt:?}");
        assert_eq!(rebuilt.body().unwrap().to_string_lossy().trim(), "تست");
    }

    #[test]
    fn check_fix_latin1_inside_transfer_encoding() {
        const CONTENT: &str = "Subject: hello\r\nContent-Type: text/plain\r\nContent-Transfer-Encoding: base64\r\n\r\nVGhlIGNvc3QgaXMgozQyLjAwCg==\r\n";

        let msg = MimePart::parse(CONTENT).unwrap();

        // Initial parse cannot see that the content is actually utf-8,
        // which conflicts with the implicit us-ascii charset for a text/ part.
        assert_eq!(
            msg.conformance(),
            MessageConformance::MISSING_DATE_HEADER
                | MessageConformance::MISSING_MESSAGE_ID_HEADER
                | MessageConformance::MISSING_MIME_VERSION
        );

        // Deep check flags the invalid charset and sets NEEDS_TRANSFER_ENCODING
        assert_eq!(
            msg.deep_conformance_check(),
            MessageConformance::NEEDS_TRANSFER_ENCODING
                | MessageConformance::MISSING_DATE_HEADER
                | MessageConformance::MISSING_MESSAGE_ID_HEADER
                | MessageConformance::MISSING_MIME_VERSION
        );
        let rebuilt = msg
            .check_fix_conformance(
                MessageConformance::default(),
                MessageConformance::NEEDS_TRANSFER_ENCODING,
                CheckFixSettings {
                    detect_encoding: true,
                    include_encodings: vec!["iso-8859-1".to_string()],
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();

        eprintln!("{rebuilt:?}");
        assert_eq!(
            rebuilt.body().unwrap().to_string_lossy().trim(),
            "The cost is £42.00"
        );
    }

    #[test]
    fn check_fix_unknown_inside_transfer_encoding() {
        // `owo=` is 0xa3 (a UK Sterling/Pound sign in latin-1.
        // The length of the data passed to the charset detector
        // is insufficient for it to decide the charset, so we
        // should not expect to see a valid text part emitted.
        const CONTENT: &str = "Subject: hello\r\nContent-Type: text/plain\r\nContent-Transfer-Encoding: base64\r\n\r\nowo=\r\n";

        let msg = MimePart::parse(CONTENT).unwrap();

        // Initial parse cannot see that the content is actually utf-8,
        // which conflicts with the implicit us-ascii charset for a text/ part.
        assert_eq!(
            msg.conformance(),
            MessageConformance::MISSING_DATE_HEADER
                | MessageConformance::MISSING_MESSAGE_ID_HEADER
                | MessageConformance::MISSING_MIME_VERSION
        );

        // Deep check flags the invalid charset and sets NEEDS_TRANSFER_ENCODING
        assert_eq!(
            msg.deep_conformance_check(),
            MessageConformance::NEEDS_TRANSFER_ENCODING
                | MessageConformance::MISSING_DATE_HEADER
                | MessageConformance::MISSING_MESSAGE_ID_HEADER
                | MessageConformance::MISSING_MIME_VERSION
        );
        let rebuilt = msg
            .check_fix_conformance(
                MessageConformance::default(),
                MessageConformance::NEEDS_TRANSFER_ENCODING,
                CheckFixSettings {
                    detect_encoding: true,
                    include_encodings: vec!["iso-8859-1".to_string()],
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();

        eprintln!("{rebuilt:?}");
        assert_eq!(rebuilt.body().unwrap().to_string_lossy().trim(), "�");
    }

    #[test]
    fn nested_multipart_mixed_related() {
        // Reproduces the structure: multipart/mixed -> multipart/related -> [text/html, image/png]
        let message = concat!(
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed;\r\n",
            "\tboundary=\"----=_Part_602641_1899404624.1775349148919\"\r\n",
            "\r\n",
            "------=_Part_602641_1899404624.1775349148919\r\n",
            "Content-Type: multipart/related;\r\n",
            "\tboundary=\"----=_Part_602642_1070442961.1775349148920\"\r\n",
            "\r\n",
            "------=_Part_602642_1070442961.1775349148920\r\n",
            "Content-Type: text/html;charset=UTF-8\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n",
            "\r\n",
            "<html><body>Test HTML</body></html>\r\n",
            "------=_Part_602642_1070442961.1775349148920\r\n",
            "Content-Type: image/png; name=inline\r\n",
            "Content-Transfer-Encoding: base64\r\n",
            "Content-Disposition: inline; filename=inline\r\n",
            "Content-ID: <dell-aiops>\r\n",
            "\r\n",
            "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==\r\n",
            "------=_Part_602642_1070442961.1775349148920--\r\n",
            "------=_Part_602641_1899404624.1775349148919--\r\n"
        );

        let root = MimePart::parse(message).unwrap();

        /// Extract content-type from part
        fn ct(p: &MimePart) -> String {
            p.headers()
                .content_type()
                .unwrap()
                .unwrap()
                .value
                .to_string()
        }

        assert_eq!(ct(&root), "multipart/mixed");

        // Structure check: root should have 1 part (multipart/related)
        let [related_part] = root.child_parts() else {
            panic!("root must have one child")
        };
        assert_eq!(ct(related_part), "multipart/related");

        // multipart/related should have 2 parts (text/html and image)
        let [html_part, image_part] = related_part.child_parts() else {
            panic!("related part must have two children")
        };

        // Check content types
        assert_eq!(ct(html_part), "text/html");
        assert_eq!(ct(image_part), "image/png");

        // Verify simplified structure can be retrieved (this tests the PartRef resolution path)
        let simplified = root.simplified_structure().unwrap();
        let DecodedBody::Text(html) = html_part.body().unwrap() else {
            panic!("must be text")
        };
        assert_eq!(
            simplified,
            SimplifiedStructure {
                text: None,
                html: Some(html),
                amp_html: None,
                headers: &root.headers(),
                attachments: vec![image_part.clone()],
            }
        );
    }

    /// Test the use case of check_trailing_bits being false.
    /// This accepts a final quantum whose discarded padding bits are non-zero,
    /// which a strict base64 decoder would reject.
    /// For reference, valid base64 is aHRtbD4NCg==
    #[test]
    fn check_trailing_bits_test() {
        // The low 4 trailing bits before `==` are non-zero in this sample.
        // With check_trailing_bits=false we should still accept and decode it.
        let decoded = BASE64_RFC2045.decode(b"aHRtbD4NCi==").unwrap();
        assert_eq!(decoded, b"html>\r\n");
    }

    // Assert that an empty boundary doesn't parse into nonsense parts and
    // instead is represented as an opaque leaf that can be successfully
    // rendered and rebuilt.
    #[test]
    fn multipart_empty_boundary_becomes_opaque_leaf() {
        const CONTENT: &[u8] = b"Content-Type:multipart/0 boundary=\n\n--\n\n";

        let part = MimePart::parse(CONTENT).unwrap();
        assert!(part
            .conformance()
            .contains(MessageConformance::MIME_INVALID_BOUNDARY));
        assert!(part.child_parts().is_empty());
        k9::assert_equal!(part.to_message_bytes().unwrap(), CONTENT.to_vec());

        let rebuilt = part.rebuild(None).unwrap();
        rebuilt.to_message_bytes().unwrap();
    }

    // Assert that a boundary containing whitespace is represented as
    // an opaque leaf.
    #[test]
    fn multipart_whitespace_boundary_becomes_opaque_leaf() {
        const CONTENT: &[u8] = concat!(
            "Content-Type: multipart/mixed; boundary=\"bad boundary\"\r\n",
            "\r\n",
            "--bad boundary\r\n",
            "Content-Type: text/plain\r\n",
            "\r\n",
            "hi\r\n",
            "--bad boundary--\r\n",
        )
        .as_bytes();

        let part = MimePart::parse(CONTENT).unwrap();
        assert!(part
            .conformance()
            .contains(MessageConformance::MIME_INVALID_BOUNDARY));
        assert!(part.child_parts().is_empty());
        k9::assert_equal!(part.to_message_bytes().unwrap(), CONTENT.to_vec());
    }

    #[test]
    fn new_multipart_rejects_invalid_boundary() {
        let child = MimePart::new_text_plain("hi\r\n").unwrap();
        let err = MimePart::new_multipart("multipart/mixed", vec![child], Some(b"")).unwrap_err();
        k9::assert_equal!(
            err.to_string(),
            "Error building message: invalid multipart boundary"
        );
    }
}
