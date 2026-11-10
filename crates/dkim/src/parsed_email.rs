use crate::DKIMError;
use mailparsing::{Header, HeaderMap, HeaderParseResult, MessageConformance, SharedString};

/// A message parsed for DKIM signing and verification. Its headers and body
/// are always in canonical CRLF form, the form DKIM's signature hash is
/// computed over.
pub struct ParsedEmail<'a> {
    parsed: HeaderParseResult<'a>,
}

impl<'a> ParsedEmail<'a> {
    pub fn parse<S: Into<SharedString<'a>>>(bytes: S) -> Result<Self, DKIMError> {
        let bytes: SharedString = bytes.into();
        let parsed = Header::parse_headers(bytes)?;
        Self::from_header_parse(parsed)
    }

    /// Builds a `ParsedEmail` from an existing header parse. Returns
    /// `DKIMError::CanonicalLineEndingsRequired` if the message uses
    /// non-canonical line endings, since a signature over those bytes would
    /// never verify.
    pub fn from_header_parse(parsed: HeaderParseResult<'a>) -> Result<Self, DKIMError> {
        if parsed
            .overall_conformance()
            .contains(MessageConformance::NON_CANONICAL_LINE_ENDINGS)
        {
            return Err(DKIMError::CanonicalLineEndingsRequired);
        }
        Ok(Self { parsed })
    }

    pub fn get_body(&'a self) -> SharedString<'a> {
        self.parsed.raw_body()
    }

    pub fn get_headers(&'a self) -> &'a HeaderMap<'a> {
        self.parsed.headers()
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn from_header_parse_rejects_lf_only() {
        let parsed =
            Header::parse_headers("Subject: hello\nFrom: a@example.com\n\nbody".as_bytes())
                .expect("header block parses");
        assert!(matches!(
            ParsedEmail::from_header_parse(parsed),
            Err(DKIMError::CanonicalLineEndingsRequired)
        ));
    }
}
