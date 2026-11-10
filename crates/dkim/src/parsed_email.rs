use crate::DKIMError;
use mailparsing::{
    Header, HeaderMap, HeaderParseResult, MessageConformance, MimePart, SharedString,
};

pub enum ParsedEmail<'a> {
    FullyParsed(MimePart<'a>),
    HeaderOnlyParse { parsed: HeaderParseResult<'a> },
}

impl<'a> TryFrom<MimePart<'a>> for ParsedEmail<'a> {
    type Error = DKIMError;
    fn try_from(mail: MimePart<'a>) -> Result<Self, DKIMError> {
        if mail
            .conformance()
            .contains(MessageConformance::NON_CANONICAL_LINE_ENDINGS)
        {
            return Err(DKIMError::CanonicalLineEndingsRequired);
        }
        Ok(Self::FullyParsed(mail))
    }
}

impl<'a> ParsedEmail<'a> {
    pub fn parse<S: Into<SharedString<'a>>>(bytes: S) -> Result<Self, DKIMError> {
        let bytes: SharedString = bytes.into();
        let parsed = Header::parse_headers(bytes)?;
        Self::from_header_parse(parsed)
    }

    /// Builds a header-only `ParsedEmail` from a `HeaderParseResult`.
    /// Returns `DKIMError::CanonicalLineEndingsRequired` if the message uses
    /// non-canonical line endings, since DKIM signs and verifies over
    /// canonical CRLF bytes.
    pub fn from_header_parse(parsed: HeaderParseResult<'a>) -> Result<Self, DKIMError> {
        if parsed
            .overall_conformance()
            .contains(MessageConformance::NON_CANONICAL_LINE_ENDINGS)
        {
            return Err(DKIMError::CanonicalLineEndingsRequired);
        }
        Ok(Self::HeaderOnlyParse { parsed })
    }

    pub fn get_body(&'a self) -> SharedString<'a> {
        match self {
            Self::FullyParsed(email) => email.raw_body(),
            Self::HeaderOnlyParse { parsed } => parsed.raw_body(),
        }
    }

    pub fn get_headers(&'a self) -> &'a HeaderMap<'a> {
        match self {
            Self::FullyParsed(email) => email.headers(),
            Self::HeaderOnlyParse { parsed } => parsed.headers(),
        }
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
