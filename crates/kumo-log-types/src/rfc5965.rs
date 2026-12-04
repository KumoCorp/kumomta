//! ARF reports
use crate::rfc3464::{content_type, decode_returned_content, RemoteMta};
use anyhow::anyhow;
use bstr::{BStr, BString, ByteSlice};
use chrono::Utc;
use kumo_chrono_helper::DateTime;
use mailparsing::{BStringUtf8, Header, HeaderParseResult, MimePart};
use rfc5321::parser::EnvelopeAddress;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use std::collections::BTreeMap;
use std::str::FromStr;

#[serde_as]
#[derive(Debug, Serialize, Deserialize, Clone, Eq, PartialEq)]
pub struct ARFReport {
    pub feedback_type: String,
    pub user_agent: String,
    pub version: String,

    #[serde(default)]
    pub arrival_date: Option<DateTime<Utc>>,
    #[serde(default)]
    pub incidents: Option<u32>,
    #[serde(default)]
    pub original_envelope_id: Option<String>,
    #[serde(default)]
    pub original_mail_from: Option<String>,
    #[serde(default)]
    pub reporting_mta: Option<RemoteMta>,
    #[serde(default)]
    pub source_ip: Option<String>,

    #[serde(default)]
    pub authentication_results: Vec<String>,
    #[serde(default)]
    pub original_rcpto_to: Vec<String>,
    #[serde(default)]
    pub reported_domain: Vec<String>,
    #[serde(default)]
    pub reported_uri: Vec<String>,

    #[serde_as(as = "BTreeMap<_, Vec<BStringUtf8>>")]
    pub extensions: BTreeMap<String, Vec<BString>>,

    #[serde_as(as = "Option<BStringUtf8>")]
    pub original_message: Option<BString>,
    pub supplemental_trace: Option<serde_json::Value>,
}

impl ARFReport {
    pub fn parse(input: &[u8]) -> anyhow::Result<Option<Self>> {
        let mail = MimePart::parse(input)?;
        let ct = mail.headers().content_type()?;
        let ct = match ct {
            None => return Ok(None),
            Some(ct) => ct,
        };

        if ct.value != "multipart/report" {
            return Ok(None);
        }

        if ct.get("report-type").as_ref().map(|b| b.as_bstr()) != Some(BStr::new("feedback-report"))
        {
            return Ok(None);
        }

        let mut original_message = None;
        let mut supplemental_trace = None;

        for part in mail.child_parts() {
            let ct = content_type(part);
            let ct = ct.as_ref().map(|b| b.as_bstr());
            // A returned-content part may be quoted-printable or base64
            // encoded. Decode before inspecting or storing it, and skip parts
            // that are not returned content or that cannot be decoded.
            let Some(returned) = decode_returned_content(part, ct) else {
                continue;
            };

            if let Ok(HeaderParseResult { headers, .. }) =
                Header::parse_headers(returned.as_slice())
            {
                // Look for x-headers that might be our supplemental trace headers
                for hdr in headers.iter() {
                    if !(hdr.get_name().starts_with_str("X-")
                        || hdr.get_name().starts_with_str("x-"))
                    {
                        continue;
                    }
                    // The header value may be folded across continuation lines.
                    // Remove the folding whitespace before decoding because it
                    // is not part of the base64 payload.
                    let encoded: Vec<u8> = hdr
                        .get_raw_value()
                        .iter()
                        .copied()
                        .filter(|b| !b.is_ascii_whitespace())
                        .collect();
                    if let Ok(decoded) = data_encoding::BASE64.decode(&encoded) {
                        #[derive(Deserialize)]
                        struct Wrap {
                            #[serde(rename = "_@_")]
                            marker: String,
                            #[serde(flatten)]
                            payload: serde_json::Value,
                        }
                        if let Ok(obj) = serde_json::from_slice::<Wrap>(&decoded) {
                            // Sanity check that it is our encoded data, rather
                            // than some other random header that may have been
                            // inserted earlier in the stream
                            if obj.marker == "\\_/" {
                                supplemental_trace.replace(obj.payload);
                                break;
                            }
                        }
                    }
                }
            }

            original_message = Some(BString::new(returned.replace(b"\r\n", b"\n")));
        }

        for part in mail.child_parts() {
            let ct = content_type(part);
            let ct = ct.as_ref().map(|b| b.as_bstr());
            if ct == Some(BStr::new("message/feedback-report")) {
                return Ok(Some(Self::parse_inner(
                    part,
                    original_message,
                    supplemental_trace,
                )?));
            }
        }

        anyhow::bail!("feedback-report part missing");
    }

    fn parse_inner(
        part: &MimePart,
        original_message: Option<BString>,
        supplemental_trace: Option<serde_json::Value>,
    ) -> anyhow::Result<Self> {
        let body = part.raw_body();
        let mut extensions = extract_headers(body.as_bytes())?;

        let feedback_type = extract_single_req("feedback-type", &mut extensions)?;
        let user_agent = extract_single_req("user-agent", &mut extensions)?;
        let version = extract_single_req("version", &mut extensions)?;
        let arrival_date = extract_single_conv_fallback::<DateTimeRfc2822, DateTime<Utc>>(
            "arrival-date",
            "received-date",
            &mut extensions,
        );
        let incidents = extract_single("incidents", &mut extensions)?;
        let original_envelope_id = extract_single("original-envelope-id", &mut extensions)?;
        let original_mail_from =
            extract_single::<EnvelopeAddress>("original-mail-from", &mut extensions)?
                .map(|a| a.to_string());
        let reporting_mta = extract_single("reporting-mta", &mut extensions)?;
        let source_ip = extract_single("source-ip", &mut extensions)?;
        let authentication_results = extract_multiple("authentication-results", &mut extensions)?;
        let original_rcpto_to =
            extract_multiple::<EnvelopeAddress>("original-rcpt-to", &mut extensions)?
                .into_iter()
                .map(|a| a.to_string())
                .collect();
        let reported_domain = extract_multiple("reported-domain", &mut extensions)?;
        let reported_uri = extract_multiple("reported-uri", &mut extensions)?;

        Ok(Self {
            feedback_type,
            user_agent,
            version,
            arrival_date,
            incidents,
            original_envelope_id,
            original_mail_from,
            reporting_mta,
            source_ip,
            authentication_results,
            original_rcpto_to,
            reported_domain,
            reported_uri,
            extensions,
            original_message,
            supplemental_trace,
        })
    }
}

pub(crate) fn extract_headers(part: &[u8]) -> anyhow::Result<BTreeMap<String, Vec<BString>>> {
    let HeaderParseResult { headers, .. } = Header::parse_headers(part)?;

    let mut extensions = BTreeMap::new();

    for hdr in headers.iter() {
        let name = String::from_utf8_lossy(&hdr.get_name()).to_ascii_lowercase();
        extensions
            .entry(name)
            .or_insert_with(std::vec::Vec::new)
            .push(hdr.as_unstructured()?);
    }
    Ok(extensions)
}

#[derive(Debug)]
pub(crate) struct DateTimeRfc2822(pub DateTime<Utc>);

impl FromStr for DateTimeRfc2822 {
    type Err = anyhow::Error;
    fn from_str(input: &str) -> anyhow::Result<Self> {
        let date = mailparsing::parse_rfc2822_date(input)?;
        Ok(Self(date.into()))
    }
}

impl From<DateTimeRfc2822> for DateTime<Utc> {
    fn from(val: DateTimeRfc2822) -> Self {
        val.0
    }
}

pub(crate) fn extract_single_req<R>(
    name: &str,
    extensions: &mut BTreeMap<String, Vec<BString>>,
) -> anyhow::Result<R>
where
    R: FromStr,
    <R as FromStr>::Err: std::fmt::Display,
{
    extract_single(name, extensions)?
        .ok_or_else(|| anyhow!("required header {name} is not present"))
}

pub(crate) fn extract_single<R>(
    name: &str,
    extensions: &mut BTreeMap<String, Vec<BString>>,
) -> anyhow::Result<Option<R>>
where
    R: FromStr,
    <R as FromStr>::Err: std::fmt::Display,
{
    match extensions.remove(name) {
        Some(mut hdrs) if hdrs.len() == 1 => {
            let value = hdrs.remove(0);
            let value = value
                .to_str()
                .map_err(|err| anyhow!("{value} could not be converted to UTF-8: {err:#}"))?;
            let converted = value
                .parse::<R>()
                .map_err(|err| anyhow!("failed to convert '{value}': {err:#}"))?;
            Ok(Some(converted))
        }
        Some(_) => anyhow::bail!("header {name} should have only a single value"),
        None => Ok(None),
    }
}

pub(crate) fn extract_single_conv<R, T>(
    name: &str,
    extensions: &mut BTreeMap<String, Vec<BString>>,
) -> anyhow::Result<Option<T>>
where
    R: FromStr,
    <R as FromStr>::Err: std::fmt::Display,
    R: Into<T>,
{
    Ok(extract_single::<R>(name, extensions)?.map(|v| v.into()))
}

pub(crate) fn extract_single_conv_fallback<R, T>(
    name: &str,
    fallback: &str,
    extensions: &mut BTreeMap<String, Vec<BString>>,
) -> Option<T>
where
    R: FromStr,
    <R as FromStr>::Err: std::fmt::Display,
    R: Into<T>,
{
    let maybe = extract_single::<R>(name, extensions).ok()?;
    match maybe {
        Some(value) => Some(value.into()),
        None => extract_single::<R>(fallback, extensions)
            .ok()?
            .map(Into::into),
    }
}

pub(crate) fn extract_multiple<R>(
    name: &str,
    extensions: &mut BTreeMap<String, Vec<BString>>,
) -> anyhow::Result<Vec<R>>
where
    R: FromStr,
    <R as FromStr>::Err: std::fmt::Display,
{
    match extensions.remove(name) {
        Some(hdrs) => {
            let mut results = vec![];
            for h in hdrs {
                let value = h
                    .to_str()
                    .map_err(|err| anyhow!("{h} could not be converted to UTF-8: {err:#}"))?;
                let converted = value
                    .parse::<R>()
                    .map_err(|err| anyhow!("failed to convert {h}: {err:#}"))?;
                results.push(converted);
            }
            Ok(results)
        }
        None => Ok(vec![]),
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn datetime_rfc2822_obsolete_utc_zone() {
        // Amazon SES emits dates with the non-standard alphabetic zone "UTC".
        let expected: DateTime<Utc> =
            kumo_chrono_helper::DateTime::with_ymd_and_hms(&Utc, 2026, 7, 2, 18, 55, 38).unwrap();

        let parsed: DateTime<Utc> = "Thu, 02 Jul 26 18:55:38 UTC"
            .parse::<DateTimeRfc2822>()
            .expect("SES obsolete UTC zone should parse")
            .into();
        k9::assert_equal!(parsed, expected);

        // The canonical numeric form parses to the same instant.
        let canonical: DateTime<Utc> = "Thu, 02 Jul 2026 18:55:38 +0000"
            .parse::<DateTimeRfc2822>()
            .unwrap()
            .into();
        k9::assert_equal!(canonical, expected);

        // A genuinely unparseable value still errors.
        "not a date".parse::<DateTimeRfc2822>().unwrap_err();
    }

    #[test]
    fn rfc5965_1() {
        let result = ARFReport::parse(include_bytes!("../data/rfc5965/1.eml")).unwrap();
        k9::snapshot!(
            result,
            r#"
Some(
    ARFReport {
        feedback_type: "abuse",
        user_agent: "SomeGenerator/1.0",
        version: "1",
        arrival_date: None,
        incidents: None,
        original_envelope_id: None,
        original_mail_from: None,
        reporting_mta: None,
        source_ip: None,
        authentication_results: [],
        original_rcpto_to: [],
        reported_domain: [],
        reported_uri: [],
        extensions: {},
        original_message: Some(
            "Received: from mailserver.example.net
    (mailserver.example.net [192.0.2.1])
    by example.com with ESMTP id M63d4137594e46;
    Thu, 08 Mar 2005 14:00:00 -0400
From: <somespammer@example.net>
To: <Undisclosed Recipients>
Subject: Earn money
MIME-Version: 1.0
Content-type: text/plain
Message-ID: 8787KJKJ3K4J3K4J3K4J3.mail@example.net
Date: Thu, 02 Sep 2004 12:31:03 -0500

Spam Spam Spam
Spam Spam Spam
Spam Spam Spam
Spam Spam Spam
",
        ),
        supplemental_trace: None,
    },
)
"#
        );
    }

    #[test]
    fn rfc5965_2() {
        let result = ARFReport::parse(include_bytes!("../data/rfc5965/2.eml")).unwrap();
        k9::snapshot!(
            result,
            r#"
Some(
    ARFReport {
        feedback_type: "abuse",
        user_agent: "SomeGenerator/1.0",
        version: "1",
        arrival_date: None,
        incidents: None,
        original_envelope_id: None,
        original_mail_from: Some(
            "somespammer@example.net",
        ),
        reporting_mta: Some(
            RemoteMta {
                mta_type: "dns",
                name: "mail.example.com",
            },
        ),
        source_ip: Some(
            "192.0.2.1",
        ),
        authentication_results: [
            "mail.example.com; spf=fail smtp.mail=somespammer@example.com",
        ],
        original_rcpto_to: [
            "user@example.com",
        ],
        reported_domain: [
            "example.net",
        ],
        reported_uri: [
            "http://example.net/earn_money.html",
            "mailto:user@example.com",
        ],
        extensions: {
            "removal-recipient": [
                "user@example.com",
            ],
        },
        original_message: Some(
            "From: <somespammer@example.net>
Received: from mailserver.example.net (mailserver.example.net
    [192.0.2.1]) by example.com with ESMTP id M63d4137594e46;
    Tue, 08 Mar 2005 14:00:00 -0400
X-KumoRef: eyJfQF8iOiJcXF8vIiwicmVjaXBpZW50IjoidGVzdEBleGFtcGxlLmNvbSJ9
To: <Undisclosed Recipients>
Subject: Earn money
MIME-Version: 1.0
Content-type: text/plain
Message-ID: 8787KJKJ3K4J3K4J3K4J3.mail@example.net
Date: Thu, 02 Sep 2004 12:31:03 -0500

Spam Spam Spam
Spam Spam Spam
Spam Spam Spam
Spam Spam Spam
",
        ),
        supplemental_trace: Some(
            Object {
                "recipient": String("test@example.com"),
            },
        ),
    },
)
"#
        );
    }

    /// A supplemental trace header folded across continuation lines still
    /// decodes back to its metadata.
    #[test]
    fn supplemental_trace_folded_header() {
        let report = concat!(
            "Content-Type: multipart/report; report-type=feedback-report;\r\n",
            "    boundary=\"b\"\r\n",
            "\r\n",
            "--b\r\n",
            "Content-Type: message/feedback-report\r\n",
            "\r\n",
            "Feedback-Type: abuse\r\n",
            "User-Agent: SomeGenerator/1.0\r\n",
            "Version: 1\r\n",
            "\r\n",
            "--b\r\n",
            "Content-Type: message/rfc822\r\n",
            "\r\n",
            "From: <somespammer@example.net>\r\n",
            // The base64 value is split with a CRLF + TAB fold.
            "X-KumoRef: eyJfQF8iOiJcXF8vIiwicmVjaXBpZW50Ijoi\r\n",
            "\tdGVzdEBleGFtcGxlLmNvbSJ9\r\n",
            "Subject: Earn money\r\n",
            "\r\n",
            "Spam\r\n",
            "--b--\r\n",
        );

        let result = ARFReport::parse(report.as_bytes()).unwrap().unwrap();
        k9::assert_equal!(
            result.supplemental_trace,
            Some(serde_json::json!({ "recipient": "test@example.com" }))
        );
    }

    #[test]
    fn quoted_printable_rfc822_headers_are_decoded() {
        // A quoted-printable text/rfc822-headers part must be transfer decoded
        // while preserving its raw octets, here a Subject holding shift_jis bytes.
        let report = concat!(
            "Content-Type: multipart/report; report-type=feedback-report;\r\n",
            "    boundary=\"b\"\r\n",
            "\r\n",
            "--b\r\n",
            "Content-Type: message/feedback-report\r\n",
            "\r\n",
            "Feedback-Type: abuse\r\n",
            "User-Agent: SomeGenerator/1.0\r\n",
            "Version: 1\r\n",
            "\r\n",
            "--b\r\n",
            "Content-Type: text/rfc822-headers; charset=\"shift_jis\"\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n",
            "\r\n",
            "Subject: =93=FA=96=7B=8C=EA\r\n",
            "--b--\r\n",
        );

        let result = ARFReport::parse(report.as_bytes()).unwrap().unwrap();
        k9::assert_equal!(
            result.original_message.unwrap(),
            BString::from(b"Subject: \x93\xFA\x96\x7B\x8C\xEA\n")
        );
    }

    #[test]
    fn rfc5965_3() {
        let result = ARFReport::parse(include_bytes!("../data/rfc5965/3.eml")).unwrap();
        k9::snapshot!(
            result,
            r#"
Some(
    ARFReport {
        feedback_type: "abuse",
        user_agent: "Yahoo!-Mail-Feedback/2.0",
        version: "0.1",
        arrival_date: Some(
            2023-12-14T16:16:15Z,
        ),
        incidents: None,
        original_envelope_id: None,
        original_mail_from: Some(
            "test1@example.com",
        ),
        reporting_mta: None,
        source_ip: None,
        authentication_results: [
            "authentication result string is not available",
        ],
        original_rcpto_to: [
            "user@example.com",
        ],
        reported_domain: [
            "bounce.kumo.example.com",
        ],
        reported_uri: [],
        extensions: {},
        original_message: Some(
            "Date: Thu, 14 Dec 2023 16:16:14 +0000
To: user@example.com
Subject: test Thu, 14 Dec 2023 16:16:14 +0000

This is a test mailing

",
        ),
        supplemental_trace: None,
    },
)
"#
        );
    }

    #[test]
    fn rfc5965_4() {
        let result = ARFReport::parse(include_bytes!("../data/rfc5965/4.eml")).unwrap();
        k9::snapshot!(
            result,
            r#"
Some(
    ARFReport {
        feedback_type: "abuse",
        user_agent: "ReturnPathFBL/2.0",
        version: "1",
        arrival_date: Some(
            2023-12-13T19:03:30Z,
        ),
        incidents: None,
        original_envelope_id: None,
        original_mail_from: Some(
            "foo@bounce.example.com",
        ),
        reporting_mta: None,
        source_ip: Some(
            "x.x.x.x",
        ),
        authentication_results: [],
        original_rcpto_to: [
            "cb4a01a48251d4765f489076aa81e2a4@comcast.net",
        ],
        reported_domain: [
            "bounce.example.com",
        ],
        reported_uri: [],
        extensions: {
            "abuse-type": [
                "complaint",
            ],
            "source": [
                "Comcast",
            ],
            "subscription-link": [
                "https://fbl.returnpath.net/manage/subscriptions/xxxx",
            ],
        },
        original_message: Some(
            "Date: Thu, 14 Dec 2023 16:16:14 +0000
To: user@example.com
Subject: test Thu, 14 Dec 2023 16:16:14 +0000

This is a test mailing

",
        ),
        supplemental_trace: None,
    },
)
"#
        );
    }
}
