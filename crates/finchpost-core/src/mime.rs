//! Turns raw messages into header fields, text and attachments.

use std::collections::HashSet;

use mail_parser::{AddressList, HeaderName, Message, MessageParser, MessagePart};

use crate::store::Header;

/// Longest `subject`, `from`, `to` and `cc`, in bytes.
const MAX_FIELD: usize = 16 * 1024;
/// Most ids taken from one message.
const MAX_IDS: usize = 500;
/// A longer id is not an id. RFC 5322 does not allow lines any longer.
const MAX_ID: usize = 998;
/// Longest attachment name and content type, in bytes.
const MAX_NAME: usize = 1024;
/// Longest header block, in bytes.
const MAX_HEADER_BLOCK: usize = 1 << 20;

/// Everything `read` shows of a message. The text is exactly what the sender wrote: whoever shows
/// it strips control characters.
#[derive(Debug, Default)]
pub struct Parsed {
    pub header: Header,
    /// The header block as it was written.
    pub headers: String,
    /// The block is longer than `headers`.
    pub headers_cut: bool,
    /// The text body, converted from HTML if there is no text part.
    pub text: String,
    pub html: Option<String>,
    pub attachments: Vec<Attachment>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Attachment {
    pub name: Option<String>,
    /// `type/subtype`, as the sender declared it.
    pub content_type: String,
    /// Bytes after transfer decoding.
    pub size: u64,
}

/// The header fields only, without decoding any body.
pub fn header(raw: &[u8]) -> Header {
    MessageParser::new()
        .parse_headers(raw)
        .map(|message| header_of(&message))
        .unwrap_or_default()
}

/// Never fails: unparseable mail yields what could be read. The parser bounds the nesting, the
/// number of parts and how much of a header block it reads.
pub fn parse(raw: &[u8]) -> Parsed {
    let Some(message) = MessageParser::new().parse(raw) else {
        // No header at all: everything is text.
        return Parsed {
            text: String::from_utf8_lossy(raw).into_owned(),
            ..Parsed::default()
        };
    };
    let root = message.root();
    // Cut before it is converted: the block is as long as the sender made it.
    let whole = root.root_part().raw_headers();
    let block = &whole[..whole.len().min(MAX_HEADER_BLOCK)];
    let headers = String::from_utf8_lossy(block).into_owned();
    // Bytes that are not UTF-8 grow in the conversion, so that may need a cut too.
    let headers_cut = block.len() < whole.len() || headers.len() > MAX_HEADER_BLOCK;
    // Not `html_bodies`, which makes up HTML for plain text.
    let html: Vec<_> = root.html_body().filter_map(|p| p.html_utf8()).collect();
    Parsed {
        header: header_of(&message),
        headers: cut(headers, MAX_HEADER_BLOCK),
        headers_cut,
        text: root.text_bodies().collect::<Vec<_>>().join("\n"),
        html: (!html.is_empty()).then(|| html.join("\n")),
        // Everything that is not shown as body text. The parser's own list leaves out inline
        // images shown in both bodies, and parts that fit in neither.
        attachments: root
            .parts()
            .filter(|p| {
                !p.is_multipart() && !(p.is_text() && (p.in_text_body() || p.in_html_body()))
            })
            .map(attachment_of)
            .collect(),
    }
}

fn header_of(message: &Message) -> Header {
    Header {
        subject: cut(message.subject().unwrap_or_default().into(), MAX_FIELD),
        from: addresses(message.from()),
        to: addresses(message.to()),
        cc: addresses(message.cc()),
        date: message
            .date()
            .filter(|date| date.is_valid())
            .map(|date| date.to_timestamp()),
        message_ids: ids(message),
    }
}

fn addresses(list: Option<AddressList>) -> String {
    let mut out = String::new();
    for mailbox in list.iter().flat_map(|list| list.mailboxes()) {
        // Cut before the address is added, so that a long name cannot push it out.
        let name = mailbox
            .name()
            .map(|name| quoted(&cut(name.into(), MAX_NAME), ",;<>@\""));
        // A space or a separator in an address could pass for a second one, or for a name.
        let address = mailbox
            .address()
            .map(|address| quoted(address, " \t\r\n,;<>"));
        let one = match (name, address) {
            (Some(name), Some(address)) => format!("{name} <{address}>"),
            (Some(name), None) => name,
            (None, Some(address)) => address,
            (None, None) => continue,
        };
        // Only whole addresses: half of one could name another domain.
        if out.len() + ", ".len() + one.len() > MAX_FIELD {
            break;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(&one);
    }
    out
}

/// Puts a name or address in quotes if it has one of the `special` characters, with which it
/// could pass for something else in the list.
fn quoted(text: &str, special: &str) -> String {
    if text.contains(|c| special.contains(c)) {
        format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        text.into()
    }
}

/// The message's own id first, then its parent, the thread's root and the latest references, so
/// that a cut list keeps the ids that matter most.
fn ids(message: &Message) -> Vec<String> {
    let headers = message.headers();
    let all = |name| {
        headers
            .all(name)
            .filter_map(|header| header.value().as_text_list())
            .flat_map(|list| list.iter())
    };
    let references: Vec<&str> = all(HeaderName::References).collect();
    let (root, rest) = references.split_at(references.len().min(1));
    let mut seen = HashSet::new();
    all(HeaderName::MessageId)
        .chain(all(HeaderName::InReplyTo))
        .chain(root.iter().copied())
        .chain(rest.iter().rev().copied())
        // The parser takes a field without `<>` as one id, and that may be a sentence, or a word
        // like `none` that would join all mail that has it. Cutting a long id would make it match
        // others.
        .filter(|id| {
            id.contains('@')
                && id.len() <= MAX_ID
                && !id.contains(|c: char| c.is_whitespace() || c.is_control())
        })
        .filter(|id| seen.insert(*id))
        .take(MAX_IDS)
        .map(str::to_string)
        .collect()
}

fn attachment_of(part: MessagePart) -> Attachment {
    let content_type = match part.content_type() {
        Some(declared) => format!(
            "{}/{}",
            declared.ctype(),
            declared.subtype().unwrap_or("octet-stream")
        ),
        None if part.is_message() => "message/rfc822".into(),
        None if part.is_text() => "text/plain".into(),
        None => "application/octet-stream".into(),
    };
    Attachment {
        name: part
            .attachment_name()
            .map(|name| cut(name.into(), MAX_NAME)),
        content_type: cut(content_type, MAX_NAME),
        size: part.decoded_len() as u64,
    }
}

fn cut(mut text: String, max: usize) -> String {
    text.truncate(text.floor_char_boundary(max));
    text
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// A message from lines, with the line ends that mail has.
    fn mail(lines: &[&str]) -> Vec<u8> {
        lines.join("\r\n").into_bytes()
    }

    fn attachment(name: &str, content_type: &str, size: u64) -> Attachment {
        Attachment {
            name: Some(name.into()),
            content_type: content_type.into(),
            size,
        }
    }

    #[test]
    fn header_fields_and_plain_text() {
        let raw = mail(&[
            "From: =?utf-8?q?Ren=C3=A9e?= <renee@example.org>",
            "To: Bob <bob@example.org>, carol@example.org",
            "Cc: \"Doe, John\" <john@example.org>, \"a@example.org <x>\" <evil@example.org>",
            "Subject: =?iso-8859-1?q?Caf=E9?= at noon",
            "Date: Sat, 20 Nov 2021 14:22:01 -0800",
            "Message-ID: <c@example.org>",
            "In-Reply-To: <b@example.org>",
            "References: <a@example.org> <b@example.org>",
            "",
            "See you.",
            "",
        ]);
        let parsed = parse(&raw);
        let header = &parsed.header;
        assert_eq!(header.from, "Renée <renee@example.org>");
        assert_eq!(header.to, "Bob <bob@example.org>, carol@example.org");
        assert_eq!(
            header.cc,
            r#""Doe, John" <john@example.org>, "a@example.org <x>" <evil@example.org>"#
        );
        assert_eq!(header.subject, "Café at noon");
        assert_eq!(header.date, Some(1_637_446_921));
        assert_eq!(
            header.message_ids,
            ["c@example.org", "b@example.org", "a@example.org"]
        );
        assert_eq!(parsed.text, "See you.\r\n");
        assert_eq!(parsed.html, None);
        assert_eq!(parsed.attachments, []);
        assert!(parsed.headers.starts_with("From: =?utf-8?q?Ren"));
        assert!(parsed.headers.contains("\r\nReferences: <a@"));
        assert!(!parsed.headers.contains("See you"));
        assert_eq!(format!("{:?}", super::header(&raw)), format!("{header:?}"));
    }

    #[test]
    fn html_only_mail_is_converted_to_text() {
        let raw = mail(&[
            "Content-Type: text/html; charset=iso-8859-1",
            "Content-Transfer-Encoding: quoted-printable",
            "",
            "<html><style>p {}</style><p>Caf=E9 &amp; tea</p><p>Bye</p></html>",
        ]);
        let parsed = parse(&raw);
        assert_eq!(parsed.text.trim_end(), "Café & tea\nBye");
        assert!(parsed.html.unwrap().contains("<p>Café &amp; tea</p>"));
        assert_eq!(parsed.attachments, []);
    }

    #[test]
    fn text_part_wins_over_html_and_inline_images_are_listed() {
        let raw = mail(&[
            "Content-Type: multipart/mixed; boundary=m",
            "",
            "--m",
            "Content-Type: multipart/alternative; boundary=a",
            "",
            "--a",
            "Content-Type: text/plain",
            "",
            "plain words",
            "--a",
            "Content-Type: text/html",
            "",
            "<p>rich words</p>",
            "--a--",
            "--m",
            "Content-Type: image/png",
            "Content-Disposition: inline; filename=logo.png",
            "Content-Transfer-Encoding: base64",
            "",
            "AAECAwQF",
            "--m",
            "Content-Type: application/pdf; name=\"report.pdf\"",
            "Content-Disposition: attachment",
            "",
            "%PDF",
            "--m",
            "Content-Type: message/rfc822",
            "",
            "Subject: inner",
            "",
            "inner text",
            "--m--",
        ]);
        let parsed = parse(&raw);
        assert!(parsed.text.starts_with("plain words"), "{:?}", parsed.text);
        assert!(!parsed.text.contains("rich"));
        assert!(parsed.html.unwrap().contains("<p>rich words</p>"));
        assert_eq!(
            parsed.attachments,
            [
                attachment("logo.png", "image/png", 6),
                attachment("report.pdf", "application/pdf", 4),
                Attachment {
                    name: None,
                    content_type: "message/rfc822".into(),
                    size: 28,
                },
            ]
        );
    }

    #[test]
    fn a_part_that_is_in_no_body_is_still_listed() {
        let raw = mail(&[
            "Content-Type: multipart/alternative; boundary=a",
            "",
            "--a",
            "Content-Type: multipart/mixed; boundary=m",
            "",
            "--m",
            "Content-Type: text/plain",
            "",
            "plain words",
            "--m",
            "Content-Type: text/html",
            "",
            "<p>rich words</p>",
            "--m--",
            "--a--",
        ]);
        let parsed = parse(&raw);
        let shown = format!("{}{}", parsed.text, parsed.html.unwrap_or_default());
        for (words, content_type) in [("plain words", "text/plain"), ("rich words", "text/html")] {
            let listed = parsed
                .attachments
                .iter()
                .any(|a| a.content_type == content_type);
            assert!(
                shown.contains(words) || listed,
                "{words}: {:?}",
                parsed.attachments
            );
        }
    }

    #[test]
    fn mail_without_headers_or_body_is_still_read() {
        assert_eq!(parse(b"").text, "");
        assert_eq!(parse(b"hello").text, "hello");
        assert_eq!(parse(b"\xff\xfehello").text, "\u{fffd}\u{fffd}hello");
        let parsed = parse(b"Subject: only headers\r\n");
        assert_eq!(parsed.header.subject, "only headers");
        assert_eq!(parsed.text, "");
        assert_eq!(parsed.header.date, None);
        assert_eq!(
            parse(b"Date: Sat, 99 Foo 99999 99:99:99\r\n\r\n")
                .header
                .date,
            None
        );
    }

    #[test]
    fn an_address_cannot_pass_for_two_or_for_a_name() {
        let from = |from: &str| header(format!("From: {from}\r\n\r\n").as_bytes()).from;
        assert_eq!(
            from("<ceo@example.org, x@evil.example>"),
            r#""ceo@example.org, x@evil.example""#
        );
        assert_eq!(
            from("<ceo@example.org <y@evil.example>>"),
            r#"">" <"ceo@example.org <y@evil.example">"#
        );
    }

    #[test]
    fn an_address_list_is_cut_between_addresses() {
        let to: String = (0..2_000).map(|n| format!("u{n}@example.org, ")).collect();
        let to = header(format!("To: {to}\r\n\r\n").as_bytes()).to;
        assert!(to.len() <= MAX_FIELD);
        let last = to.rsplit(", ").next().unwrap();
        assert!(last.ends_with("@example.org"), "{last:?}");
        // Half of an address could name another domain.
        let long = format!("From: {}@example.org\r\n\r\n", "x".repeat(MAX_FIELD));
        assert_eq!(header(long.as_bytes()).from, "");
    }

    #[test]
    fn a_word_is_not_an_id() {
        let raw = mail(&["In-Reply-To: none", "References: <null>", "", ""]);
        assert!(header(&raw).message_ids.is_empty());
    }

    #[test]
    fn only_real_ids_are_taken() {
        let long = format!(
            "References: <{}@example.org> <ok@example.org>",
            "x".repeat(999)
        );
        let raw = mail(&[
            "Message-ID: <a@example.org>",
            "In-Reply-To: Your message of Monday",
            "References: <b@example.org> <> <with space@example.org>",
            &long,
            "References: <a@example.org> <c@example.org>",
            "",
            "",
        ]);
        assert_eq!(
            header(&raw).message_ids,
            [
                "a@example.org",
                "b@example.org",
                "c@example.org",
                "ok@example.org"
            ]
        );
    }

    #[test]
    fn a_huge_id_list_keeps_the_own_the_parent_the_root_and_the_latest() {
        let references: String = (0..100_000)
            .map(|n| format!(" <{n}@example.org>"))
            .collect();
        let raw = format!(
            "References:{references}\r\nIn-Reply-To: <parent@example.org>\r\n\
             Message-ID: <own@example.org>\r\n\r\n"
        );
        let ids = header(raw.as_bytes()).message_ids;
        // The parser itself only reads so much of a header block; what it did not read is lost.
        assert!(ids.len() <= MAX_IDS);
        let references: String = (0..2_000).map(|n| format!(" <{n}@example.org>")).collect();
        let raw = format!(
            "References:{references}\r\nIn-Reply-To: <parent@example.org>\r\n\
             Message-ID: <own@example.org>\r\n\r\n"
        );
        let ids = header(raw.as_bytes()).message_ids;
        assert_eq!(ids.len(), MAX_IDS);
        assert_eq!(
            ids[..4],
            [
                "own@example.org",
                "parent@example.org",
                "0@example.org",
                "1999@example.org"
            ]
        );
    }

    #[test]
    fn enormous_headers_are_cut() {
        // Together still within what the parser reads of a header block.
        let long = "é".repeat(50_000);
        let to: String = (0..20_000).map(|n| format!("u{n}@example.org, ")).collect();
        let raw = format!(
            "Subject: {long}\r\nTo: {to}\r\nFrom: {long} <a@example.org>\r\n\
             Content-Type: application/x-{}; name={long}\r\n\r\nbody",
            "y".repeat(100_000)
        );
        let parsed = parse(raw.as_bytes());
        assert!((MAX_FIELD - 4..=MAX_FIELD).contains(&parsed.header.subject.len()));
        assert!(parsed.header.to.len() <= MAX_FIELD);
        assert!(
            parsed
                .header
                .to
                .starts_with("u0@example.org, u1@example.org")
        );
        assert!(parsed.header.from.len() <= MAX_FIELD);
        assert!(parsed.attachments[0].content_type.len() <= MAX_NAME);
        assert!(parsed.attachments[0].name.as_ref().unwrap().len() <= MAX_NAME);
        let huge = format!("X: {}\r\n\r\nbody", "z".repeat(3 << 20));
        assert!(parse(huge.as_bytes()).headers.len() <= MAX_HEADER_BLOCK);
    }

    #[test]
    fn deeply_nested_mail_is_bounded() {
        let mut parts = String::new();
        let mut messages = String::new();
        for n in 0..20_000 {
            parts += &format!("Content-Type: multipart/mixed; boundary=b{n}\r\n\r\n--b{n}\r\n");
            messages += "Content-Type: message/rfc822\r\n\r\n";
        }
        for raw in [parts, messages] {
            let parsed = parse(format!("{raw}deep").as_bytes());
            assert!(parsed.attachments.len() <= 10_000);
        }
    }

    /// Pieces that reach the MIME, charset and encoding code, which random bytes rarely do.
    fn fragment() -> impl Strategy<Value = Vec<u8>> {
        let text = prop::sample::select(vec![
            "Content-Type: ",
            "multipart/mixed; boundary=b",
            "multipart/alternative; boundary=\"b\"",
            "message/rfc822",
            "text/html",
            "text/plain; charset=",
            "utf-16",
            "utf-7",
            "iso-2022-jp",
            "gb18030",
            "no-such-charset",
            "Content-Transfer-Encoding: ",
            "base64",
            "quoted-printable",
            "Content-Disposition: attachment; filename*=utf-8''%e2",
            "filename*0*=",
            "Subject: =?utf-8?b?",
            "=?iso-2022-jp?q?=1B$B",
            "?=",
            "From: ",
            "To: group: a@example.org;",
            "Date: 1 Jan 2000 00:00 +9999",
            "Message-ID: <",
            "References: ",
            "<a@example.org>",
            "<p>",
            "<!--",
            "&#x110000;",
            "--b",
            "--",
            "\r\n",
            "\n",
            "\r\n\r\n",
            " ",
            "=",
            "\"",
            "(",
            "\\",
        ]);
        prop_oneof![
            4 => text.prop_map(|text| text.as_bytes().to_vec()),
            1 => prop::collection::vec(any::<u8>(), 0..12),
        ]
    }

    proptest! {
        #[test]
        fn malformed_mail_never_panics(
            parts in prop::collection::vec(fragment(), 0..80),
            cut in any::<prop::sample::Index>(),
        ) {
            let mut raw = parts.concat();
            raw.truncate(cut.index(raw.len() + 1));
            let parsed = parse(&raw);
            prop_assert_eq!(format!("{:?}", parsed.header), format!("{:?}", header(&raw)));
        }

        #[test]
        fn random_bytes_never_panic(raw in prop::collection::vec(any::<u8>(), 0..2000)) {
            parse(&raw);
            header(&raw);
        }
    }
}
