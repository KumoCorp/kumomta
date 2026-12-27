use crate::parser::{Command, CommandVerb, MaybePartialCommand};
use kumo_chrono_helper::SaturatingSum;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Serialize, Deserialize, Copy, Clone, Debug, PartialEq)]
pub struct SmtpClientTimeouts {
    #[serde(
        default = "SmtpClientTimeouts::default_connect_timeout",
        with = "duration_serde"
    )]
    pub connect_timeout: Duration,

    #[serde(
        default = "SmtpClientTimeouts::default_banner_timeout",
        with = "duration_serde"
    )]
    pub banner_timeout: Duration,

    #[serde(
        default = "SmtpClientTimeouts::default_ehlo_timeout",
        with = "duration_serde"
    )]
    pub ehlo_timeout: Duration,

    #[serde(
        default = "SmtpClientTimeouts::default_mail_from_timeout",
        with = "duration_serde"
    )]
    pub mail_from_timeout: Duration,

    #[serde(
        default = "SmtpClientTimeouts::default_rcpt_to_timeout",
        with = "duration_serde"
    )]
    pub rcpt_to_timeout: Duration,

    #[serde(
        default = "SmtpClientTimeouts::default_data_timeout",
        with = "duration_serde"
    )]
    pub data_timeout: Duration,
    #[serde(
        default = "SmtpClientTimeouts::default_data_dot_timeout",
        with = "duration_serde"
    )]
    pub data_dot_timeout: Duration,
    #[serde(
        default = "SmtpClientTimeouts::default_rset_timeout",
        with = "duration_serde"
    )]
    pub rset_timeout: Duration,

    #[serde(
        default = "SmtpClientTimeouts::default_idle_timeout",
        with = "duration_serde"
    )]
    pub idle_timeout: Duration,

    #[serde(
        default = "SmtpClientTimeouts::default_starttls_timeout",
        with = "duration_serde"
    )]
    pub starttls_timeout: Duration,

    #[serde(
        default = "SmtpClientTimeouts::default_auth_timeout",
        with = "duration_serde"
    )]
    pub auth_timeout: Duration,
}

impl Default for SmtpClientTimeouts {
    fn default() -> Self {
        Self {
            connect_timeout: Self::default_connect_timeout(),
            banner_timeout: Self::default_banner_timeout(),
            ehlo_timeout: Self::default_ehlo_timeout(),
            mail_from_timeout: Self::default_mail_from_timeout(),
            rcpt_to_timeout: Self::default_rcpt_to_timeout(),
            data_timeout: Self::default_data_timeout(),
            data_dot_timeout: Self::default_data_dot_timeout(),
            rset_timeout: Self::default_rset_timeout(),
            idle_timeout: Self::default_idle_timeout(),
            starttls_timeout: Self::default_starttls_timeout(),
            auth_timeout: Self::default_auth_timeout(),
        }
    }
}

impl SmtpClientTimeouts {
    fn default_connect_timeout() -> Duration {
        Duration::from_secs(60)
    }
    fn default_banner_timeout() -> Duration {
        Duration::from_secs(60)
    }
    fn default_auth_timeout() -> Duration {
        Duration::from_secs(60)
    }
    fn default_ehlo_timeout() -> Duration {
        Duration::from_secs(300)
    }
    fn default_mail_from_timeout() -> Duration {
        Duration::from_secs(300)
    }
    fn default_rcpt_to_timeout() -> Duration {
        Duration::from_secs(300)
    }
    fn default_data_timeout() -> Duration {
        Duration::from_secs(300)
    }
    fn default_data_dot_timeout() -> Duration {
        Duration::from_secs(300)
    }
    fn default_rset_timeout() -> Duration {
        Duration::from_secs(5)
    }
    fn default_idle_timeout() -> Duration {
        Duration::from_secs(5)
    }
    fn default_starttls_timeout() -> Duration {
        Duration::from_secs(5)
    }

    pub fn short_timeouts() -> Self {
        let short = Duration::from_secs(20);
        Self {
            connect_timeout: short,
            banner_timeout: short,
            ehlo_timeout: short,
            mail_from_timeout: short,
            rcpt_to_timeout: short,
            data_timeout: short,
            data_dot_timeout: short,
            rset_timeout: short,
            idle_timeout: short,
            starttls_timeout: short,
            auth_timeout: short,
        }
    }

    /// Compute theoretical maximum lifetime of a connection when sending one
    /// message. Saturates at `Duration::MAX` when a timeout is configured as
    /// effectively infinite.
    pub fn total_connection_lifetime_duration(&self) -> Duration {
        [
            self.connect_timeout,
            self.banner_timeout,
            self.ehlo_timeout,
            self.auth_timeout,
            self.mail_from_timeout,
            self.rcpt_to_timeout,
            self.data_timeout,
            self.data_dot_timeout,
            self.starttls_timeout,
            self.idle_timeout,
        ]
        .into_iter()
        .saturating_sum()
    }

    /// Compute theoretical maximum lifetime of a message send on an
    /// established connection. Saturates at `Duration::MAX` when a timeout is
    /// configured as effectively infinite.
    pub fn total_message_send_duration(&self) -> Duration {
        [
            self.mail_from_timeout,
            self.rcpt_to_timeout,
            self.data_timeout,
            self.data_dot_timeout,
        ]
        .into_iter()
        .saturating_sum()
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, Clone, Copy, Hash)]
pub enum IsTooManyRecipients {
    Yes,
    No,
    Maybe,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, Clone, Hash)]
pub struct Response {
    pub code: u16,
    pub enhanced_code: Option<EnhancedStatusCode>,
    #[serde(serialize_with = "as_single_line")]
    pub content: String,
    pub command: Option<String>,
}

impl Response {
    /// Parses a complete SMTP reply as it appears on the wire: one or
    /// more lines, separated by either LF or CRLF, where every line
    /// except the last is a `NNN-` continuation line.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut lines = text.lines();
        let first = lines.next().ok_or_else(|| "empty response".to_string())?;
        let mut parsed = parse_response_line(first)
            .map_err(|line| format!("malformed response line: {line:?}"))?;
        let mut builder = ResponseBuilder::new(&parsed);

        for line in lines {
            if parsed.is_final {
                return Err(format!("response line {line:?} follows the final line"));
            }
            parsed = parse_response_line(line)
                .map_err(|line| format!("malformed response line: {line:?}"))?;
            builder
                .add_line(&parsed)
                .map_err(|line| format!("response line {line:?} has a different code"))?;
        }

        if !parsed.is_final {
            return Err("response has no final line".to_string());
        }

        Ok(builder.build(None))
    }

    pub fn to_single_line(&self) -> String {
        let mut line = format!("{} ", self.code);

        if let Some(enh) = &self.enhanced_code {
            line.push_str(&format!("{}.{}.{} ", enh.class, enh.subject, enh.detail));
        }

        line.push_str(&remove_line_break(&self.content));

        line
    }

    pub fn is_transient(&self) -> bool {
        self.code >= 400 && self.code < 500
    }

    pub fn is_permanent(&self) -> bool {
        self.code >= 500 && self.code < 600
    }

    pub fn is_too_many_recipients(&self) -> IsTooManyRecipients {
        // RFC 5321 4.5.3.1.10: RFC 821 incorrectly ... "too many recipients" ..
        // as having reply code 552 ... the correct reply ... is 452.
        // Clients should treat 552 ... as a temporary (for RCPT TO)
        if !self
            .command
            .as_deref()
            .map(|c| c.starts_with("RCPT"))
            .unwrap_or(false)
        {
            return IsTooManyRecipients::No;
        }

        match (self.code, &self.enhanced_code) {
            (452 | 552, None) => IsTooManyRecipients::Maybe,
            (
                _,
                // <https://www.iana.org/assignments/smtp-enhanced-status-codes/smtp-enhanced-status-codes.xhtml>
                // indicates that a 451 4.5.3 means "too many recipients".
                // Interestingly, that conflicts with RFC 5321 which says
                // that 451 means "local error in processing". It's likely a typo
                // and 452 was intended to be used there.
                // When matching the enhanced status code, we'll ignore the
                // base SMTP response code for the purposes of this check:
                // we're already scoped to RCPT TO so this feels reasonable.
                Some(EnhancedStatusCode {
                    class: 4,
                    subject: 5,
                    detail: 3,
                }),
            ) => IsTooManyRecipients::Yes,
            _ => IsTooManyRecipients::No,
        }
    }

    pub fn with_code_and_message(code: u16, message: &str) -> Self {
        let lines: Vec<&str> = message.lines().collect();

        let mut builder = ResponseBuilder::new(&ResponseLine {
            code,
            content: lines[0],
            is_final: lines.len() == 1,
        });

        for (n, line) in lines.iter().enumerate().skip(1) {
            builder
                .add_line(&ResponseLine {
                    code,
                    content: line,
                    is_final: n == lines.len() - 1,
                })
                .ok();
        }

        builder.build(None)
    }

    /// If the error contents were likely caused by something
    /// about the mostly recently attempted message, rather than
    /// a transport issue, or a carry-over from a prior message
    /// (eg: previous message was rejected and destination chose
    /// to drop the connection, which we detect later in RSET
    /// on the next message), then we return true.
    /// The expectation is that the caller will transiently
    /// fail the message for later retry.
    /// If we return false then the caller might decide to
    /// try that same message again more immediately on
    /// a separate connection
    pub fn was_due_to_message(&self) -> bool {
        if let Some(command) = &self.command {
            match Command::parse(command) {
                Ok(MaybePartialCommand::Full(cmd)) => {
                    return match cmd {
                        Command::MailFrom { .. }
                        | Command::RcptTo { .. }
                        | Command::Data
                        | Command::DataDot => true,
                        Command::Ehlo(_)
                        | Command::Helo(_)
                        | Command::Lhlo(_)
                        | Command::Rset
                        | Command::Quit
                        | Command::StartTls
                        | Command::Vrfy(_)
                        | Command::Expn(_)
                        | Command::Noop(_)
                        | Command::Help(_)
                        | Command::Auth { .. }
                        | Command::Unknown(_)
                        | Command::XClient(_) => false,
                    };
                }
                Ok(MaybePartialCommand::Partial { verb, .. }) => {
                    return matches!(
                        verb,
                        CommandVerb::Mail | CommandVerb::Rcpt | CommandVerb::Data
                    );
                }
                Err(_) => {}
            }
        }

        true
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize, Clone, Copy, Hash)]
pub struct EnhancedStatusCode {
    pub class: u8,
    pub subject: u16,
    pub detail: u16,
}

fn parse_enhanced_status_code(line: &str) -> Option<(EnhancedStatusCode, &str)> {
    let mut fields = line.splitn(3, '.');
    let class = fields.next()?.parse::<u8>().ok()?;
    if !matches!(class, 2 | 4 | 5) {
        // No other classes are defined
        return None;
    }
    let subject = fields.next()?.parse::<u16>().ok()?;

    let remainder = fields.next()?;
    let mut fields = remainder.splitn(2, ' ');
    let detail = fields.next()?.parse::<u16>().ok()?;
    let remainder = fields.next()?;

    Some((
        EnhancedStatusCode {
            class,
            subject,
            detail,
        },
        remainder,
    ))
}

fn remove_line_break(data: &str) -> String {
    let data = data.as_bytes();
    let mut normalized = Vec::with_capacity(data.len());
    let mut last_idx = 0;

    for i in memchr::memchr2_iter(b'\r', b'\n', data) {
        match data[i] {
            b'\r' => {
                normalized.extend_from_slice(&data[last_idx..i]);
                if data.get(i + 1).copied() != Some(b'\n') {
                    normalized.push(b' ');
                }
            }
            b'\n' => {
                normalized.extend_from_slice(&data[last_idx..i]);
                normalized.push(b' ');
            }
            _ => unreachable!(),
        }
        last_idx = i + 1;
    }

    normalized.extend_from_slice(&data[last_idx..]);
    // This is safe because data comes from str, which is
    // guaranteed to be valid utf8, and all we're manipulating
    // above is whitespace which won't invalidate the utf8
    // byte sequences in the data byte array
    unsafe { String::from_utf8_unchecked(normalized) }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ResponseLine<'a> {
    pub code: u16,
    pub is_final: bool,
    pub content: &'a str,
}

impl ResponseLine<'_> {
    /// Reconsitute the original line that we parsed
    fn to_original_line(&self) -> String {
        format!(
            "{}{}{}",
            self.code,
            if self.is_final { " " } else { "-" },
            self.content
        )
    }
}

/// Parses a line of an SMTP reply, without its line terminator. On failure,
/// returns the malformed line.
pub(crate) fn parse_response_line(line: &'_ str) -> Result<ResponseLine<'_>, String> {
    let (is_final, content) = match line.as_bytes().get(3) {
        Some(b' ') => (true, &line[4..]),
        Some(b'-') => (false, &line[4..]),
        None if line.len() == 3 => (true, ""),
        _ => return Err(line.to_string()),
    };

    match line[0..3].parse::<u16>() {
        Ok(code) => Ok(ResponseLine {
            code,
            is_final,
            content,
        }),
        Err(_) => Err(line.to_string()),
    }
}

pub(crate) struct ResponseBuilder {
    pub code: u16,
    pub enhanced_code: Option<EnhancedStatusCode>,
    pub content: String,
}

impl ResponseBuilder {
    pub fn new(parsed: &ResponseLine) -> Self {
        let code = parsed.code;
        let (enhanced_code, content) = match parse_enhanced_status_code(parsed.content) {
            Some((enhanced, content)) => (Some(enhanced), content.to_string()),
            None => (None, parsed.content.to_string()),
        };

        Self {
            code,
            enhanced_code,
            content,
        }
    }

    pub fn add_line(&mut self, parsed: &ResponseLine) -> Result<(), String> {
        if parsed.code != self.code {
            return Err(parsed.to_original_line());
        }

        self.content.push('\n');

        let mut content = parsed.content;

        if let Some(enh) = &self.enhanced_code {
            let prefix = format!("{}.{}.{} ", enh.class, enh.subject, enh.detail);
            if let Some(remainder) = parsed.content.strip_prefix(&prefix) {
                content = remainder;
            }
        }

        self.content.push_str(content);
        Ok(())
    }

    pub fn build(self, command: Option<String>) -> Response {
        Response {
            code: self.code,
            content: self.content,
            enhanced_code: self.enhanced_code,
            command,
        }
    }
}

#[allow(clippy::ptr_arg)]
fn as_single_line<S>(content: &String, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&remove_line_break(content))
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn total_durations_saturate() {
        let timeouts = SmtpClientTimeouts {
            data_timeout: Duration::MAX,
            ..Default::default()
        };
        k9::assert_equal!(timeouts.total_connection_lifetime_duration(), Duration::MAX);
        k9::assert_equal!(timeouts.total_message_send_duration(), Duration::MAX);

        let timeouts = SmtpClientTimeouts::default();
        k9::assert_equal!(
            timeouts.total_connection_lifetime_duration(),
            Duration::from_secs(1690)
        );
        k9::assert_equal!(
            timeouts.total_message_send_duration(),
            Duration::from_secs(1200)
        );
    }

    #[test]
    fn remove_crlf() {
        fn remove(s: &str, expect: &str) {
            assert_eq!(remove_line_break(s), expect, "input: {s:?}");
        }

        remove("hello\r\nthere\r\n", "hello there ");
        remove("hello\r", "hello ");
        remove("hello\nthere\r\n", "hello there ");
        remove("hello\r\nthere\n", "hello there ");
        remove("hello\r\r\r\nthere\n", "hello   there ");
    }

    #[test]
    fn response_parsing() {
        assert_eq!(
            parse_enhanced_status_code("2.0.1 w00t"),
            Some((
                EnhancedStatusCode {
                    class: 2,
                    subject: 0,
                    detail: 1
                },
                "w00t"
            ))
        );

        assert_eq!(parse_enhanced_status_code("3.0.0 w00t"), None);

        assert_eq!(parse_enhanced_status_code("2.0.0.1 w00t"), None);

        assert_eq!(parse_enhanced_status_code("2.0.0.1w00t"), None);
    }

    #[test]
    fn due_to_message() {
        fn due(command: &str) -> bool {
            Response {
                code: 535,
                enhanced_code: None,
                content: String::new(),
                command: Some(command.to_string()),
            }
            .was_due_to_message()
        }

        assert!(due("MAIL FROM:<user@example.com>"));
        assert!(due("RCPT TO:<user@example.com>"));
        assert!(!due("EHLO example.com"));
        assert!(!due("AUTH PLAIN dXNlcjpwYXNz"));
        // A rejected AUTH with its base64 redacted parses only as a Partial
        // Auth, and must classify the same as the unredacted form.
        assert!(!due("AUTH PLAIN [REDACTED]"));
    }

    #[test]
    fn response_line_parsing() {
        assert_eq!(
            parse_response_line("220 woot").unwrap(),
            ResponseLine {
                code: 220,
                is_final: true,
                content: "woot"
            }
        );
        assert_eq!(
            parse_response_line("220-woot").unwrap(),
            ResponseLine {
                code: 220,
                is_final: false,
                content: "woot"
            }
        );

        for line in ["220", "220 "] {
            assert_eq!(
                parse_response_line(line).unwrap(),
                ResponseLine {
                    code: 220,
                    is_final: true,
                    content: ""
                }
            );
        }

        k9::assert_equal!(parse_response_line("").unwrap_err(), "");
        k9::assert_equal!(parse_response_line("22").unwrap_err(), "22");
        k9::assert_equal!(parse_response_line("abc").unwrap_err(), "abc");
        k9::assert_equal!(parse_response_line("220_woot").unwrap_err(), "220_woot");
        k9::assert_equal!(parse_response_line("not really").unwrap_err(), "not really");
    }

    #[test]
    fn multi_line_response() {
        assert_eq!(
            Response::parse("220-woot\n220-more\n220 done").unwrap(),
            Response {
                code: 220,
                enhanced_code: None,
                content: "woot\nmore\ndone".to_string(),
                command: None
            }
        );

        assert_eq!(
            Response::parse("220-woot\n220").unwrap(),
            Response {
                code: 220,
                enhanced_code: None,
                content: "woot\n".to_string(),
                command: None
            }
        );

        k9::assert_equal!(
            Response::parse("220-woot\n221-more\n220 done").unwrap_err(),
            "response line \"221-more\" has a different code"
        );

        k9::assert_equal!(
            Response::parse("220-woot\n220-more\n221 done").unwrap_err(),
            "response line \"221 done\" has a different code"
        );

        assert_eq!(
            Response::parse("220-4.1.0 woot\n220-more\n220 done").unwrap(),
            Response {
                code: 220,
                enhanced_code: Some(EnhancedStatusCode {
                    class: 4,
                    subject: 1,
                    detail: 0
                }),
                content: "woot\nmore\ndone".to_string(),
                command: None
            }
        );

        // Stripped from every line here, not just the first
        assert_eq!(
            Response::parse("220-4.1.0 woot\n220-4.1.0 more\n220 done").unwrap(),
            Response {
                code: 220,
                enhanced_code: Some(EnhancedStatusCode {
                    class: 4,
                    subject: 1,
                    detail: 0
                }),
                content: "woot\nmore\ndone".to_string(),
                command: None
            }
        );

        // ... but only if the code matches that of the first line
        assert_eq!(
            Response::parse("220-4.1.0 woot\n220-4.1.0 more\n220 5.5.5 done").unwrap(),
            Response {
                code: 220,
                enhanced_code: Some(EnhancedStatusCode {
                    class: 4,
                    subject: 1,
                    detail: 0
                }),
                content: "woot\nmore\n5.5.5 done".to_string(),
                command: None
            }
        );
    }

    #[test]
    fn response_parse_errors() {
        k9::assert_equal!(Response::parse("").unwrap_err(), "empty response");
        k9::assert_equal!(
            Response::parse("220-woot").unwrap_err(),
            "response has no final line"
        );
        k9::assert_equal!(
            Response::parse("220 woot\r\n220 more").unwrap_err(),
            "response line \"220 more\" follows the final line"
        );
        k9::assert_equal!(
            Response::parse("220-woot\r\nbogus").unwrap_err(),
            "malformed response line: \"bogus\""
        );
        k9::assert_equal!(
            Response::parse("550 5.1.1 no such user\r\n").unwrap(),
            Response {
                code: 550,
                enhanced_code: Some(EnhancedStatusCode {
                    class: 5,
                    subject: 1,
                    detail: 1
                }),
                content: "no such user".to_string(),
                command: None
            }
        );
    }
}
