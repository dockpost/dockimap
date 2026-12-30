//! What an IMAP server says, taken apart: responses, message structure, folder names and dates.
//! Everything here is untrusted input.

use std::fmt::Write as _;

use base64::Engine as _;
use base64::alphabet::IMAP_MUTF7;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};

/// How deep lists may nest; real messages stay far below.
const MAX_DEPTH: usize = 60;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Nil,
    /// An atom or a string: what they mean is the same nearly everywhere.
    Text(Vec<u8>),
    List(Vec<Value>),
}

impl Value {
    pub fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    pub fn text(&self) -> Option<String> {
        self.bytes()
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }

    pub fn number(&self) -> Option<u64> {
        std::str::from_utf8(self.bytes()?).ok()?.parse().ok()
    }

    pub fn list(&self) -> &[Value] {
        match self {
            Self::List(list) => list,
            _ => &[],
        }
    }
}

/// The values of a response, up to its end or to what cannot be read.
pub fn values(input: &[u8]) -> Vec<Value> {
    let mut at = 0;
    list(input, &mut at, 0)
}

fn list(input: &[u8], at: &mut usize, depth: usize) -> Vec<Value> {
    let mut out = Vec::new();
    while let Some(&byte) = input.get(*at) {
        match byte {
            b')' => {
                *at += 1;
                if depth > 0 {
                    return out;
                }
            }
            b'(' if depth < MAX_DEPTH => {
                *at += 1;
                out.push(Value::List(list(input, at, depth + 1)));
            }
            b'(' => {
                *at = input.len();
            }
            b'"' => {
                *at += 1;
                out.push(Value::Text(quoted(input, at)));
            }
            b' ' | b'\r' | b'\n' => *at += 1,
            b'{' | b'~' => match literal(input, *at) {
                Some((start, end)) => {
                    out.push(Value::Text(input[start..end].to_vec()));
                    *at = end;
                }
                None => out.push(atom(input, at)),
            },
            _ => out.push(atom(input, at)),
        }
    }
    out
}

fn quoted(input: &[u8], at: &mut usize) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(&byte) = input.get(*at) {
        *at += 1;
        match byte {
            b'"' => break,
            b'\\' => {
                out.extend(input.get(*at));
                *at += 1;
            }
            _ => out.push(byte),
        }
    }
    out
}

/// Where the literal that begins `at` has its bytes: `{5}` or `~{5}`, a line's end, then them.
fn literal(input: &[u8], at: usize) -> Option<(usize, usize)> {
    let line = at + input[at..].iter().position(|b| *b == b'\n')?;
    let size = literal_size(&input[at..=line])?;
    let start = line + 1;
    let end = start.checked_add(size)?;
    (end <= input.len()).then_some((start, end))
}

/// The size of the literal a line ends with, if it does.
pub fn literal_size(line: &[u8]) -> Option<usize> {
    let line = line.strip_suffix(b"\r\n")?.strip_suffix(b"}")?;
    let open = line.iter().rposition(|b| *b == b'{')?;
    let digits = std::str::from_utf8(&line[open + 1..]).ok()?;
    digits.trim_end_matches('+').parse().ok()
}

/// An atom, with a section such as `BODY[HEADER.FIELDS (DATE)]` as a part of it.
fn atom(input: &[u8], at: &mut usize) -> Value {
    let start = *at;
    let mut inside = false;
    while let Some(&byte) = input.get(*at) {
        match byte {
            b'[' => inside = true,
            b']' => inside = false,
            b' ' | b'(' | b')' | b'"' if !inside => break,
            b'\r' | b'\n' => break,
            _ => {}
        }
        *at += 1;
    }
    // Never stands still, whatever comes.
    *at = (*at).max(start + 1).min(input.len());
    let text = &input[start..*at];
    if text.eq_ignore_ascii_case(b"NIL") {
        return Value::Nil;
    }
    Value::Text(text.to_vec())
}

/// What stands behind `name` in a list of names and values, such as a `FETCH` answer. A section's
/// name stands for whatever it asks for: `BODY[` finds `BODY[1.2]<0>`.
pub fn field<'a>(pairs: &'a [Value], name: &str) -> Option<&'a Value> {
    pairs.as_chunks::<2>().0.iter().find_map(|pair| {
        let key = pair[0].bytes()?;
        let same = match name.strip_suffix('[') {
            Some(_) => key
                .get(..name.len())
                .is_some_and(|k| k.eq_ignore_ascii_case(name.as_bytes())),
            None => key.eq_ignore_ascii_case(name.as_bytes()),
        };
        same.then_some(&pair[1])
    })
}

/// The code in the brackets of a status text, such as `COPYUID 5 1:2 7:8`, as its words.
pub fn code(text: &str) -> Vec<String> {
    let inside = text
        .strip_prefix('[')
        .and_then(|t| t.split_once(']'))
        .map(|(code, _)| code);
    inside
        .unwrap_or_default()
        .split(' ')
        .map(str::to_owned)
        .collect()
}

/// The numbers of a set such as `3:5,9`; `None` if it is none or absurdly large.
pub fn numbers(set: &str) -> Option<Vec<u32>> {
    let mut out = Vec::new();
    for range in set.split(',').filter(|r| !r.is_empty()) {
        let (a, b) = range.split_once(':').unwrap_or((range, range));
        let (a, b): (u32, u32) = (a.parse().ok()?, b.parse().ok()?);
        let (low, high) = (a.min(b), a.max(b));
        if (high - low) as usize > 2_000_000 - out.len().min(2_000_000) {
            return None;
        }
        out.extend(low..=high);
    }
    Some(out)
}

/// The same the other way round, as short as it gets.
pub fn set(numbers: impl IntoIterator<Item = u32>) -> String {
    let mut numbers: Vec<u32> = numbers.into_iter().collect();
    numbers.sort_unstable();
    numbers.dedup();
    let mut out = String::new();
    let mut i = 0;
    while i < numbers.len() {
        let start = numbers[i];
        while i + 1 < numbers.len() && numbers[i + 1] == numbers[i] + 1 {
            i += 1;
        }
        let comma = if out.is_empty() { "" } else { "," };
        let _ = match numbers[i] {
            end if end == start => write!(out, "{comma}{start}"),
            end => write!(out, "{comma}{start}:{end}"),
        };
        i += 1;
    }
    out
}

/// An `INTERNALDATE` such as `17-Jul-1996 02:44:25 -0700`, as milliseconds since 1970.
pub fn internal_date(text: &str) -> Option<i64> {
    let mut words = text.split_whitespace();
    let (date, time, zone) = (words.next()?, words.next()?, words.next()?);
    let mut date = date.split('-');
    let day: i64 = date.next()?.parse().ok()?;
    let month = date.next()?.to_ascii_lowercase();
    let months = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let month = months.iter().position(|m| *m == month)? as i64 + 1;
    let year: i64 = date.next()?.parse().ok()?;
    let mut time = time.split(':').map(|n| n.parse::<i64>().ok());
    let (hour, minute, second) = (time.next()??, time.next()??, time.next()??);
    if !(1..=31).contains(&day) || !(0..=9999).contains(&year) || hour > 24 || minute > 60 {
        return None;
    }
    let offset: i64 = zone.parse().ok()?;
    let offset = (offset / 100) * 60 + offset % 100;
    // Days since 1970 of a civil date, with years that begin in March.
    let year = if month <= 2 { year - 1 } else { year };
    let of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    let days = 365 * year + year / 4 - year / 100 + year / 400 + of_year - 719_468;
    Some((((days * 24 + hour) * 60 + minute - offset) * 60 + second) * 1000)
}

const MUTF7: GeneralPurpose = GeneralPurpose::new(
    &IMAP_MUTF7,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// A folder name as people read it (RFC 3501, section 5.1.3); as it is if it is not encoded well.
pub fn decode_name(name: &str) -> String {
    let mut out = String::new();
    let mut rest = name;
    while let Some((plain, encoded)) = rest.split_once('&') {
        out.push_str(plain);
        let Some((encoded, after)) = encoded.split_once('-') else {
            return name.to_owned();
        };
        if encoded.is_empty() {
            out.push('&');
        } else {
            let Ok(bytes) = MUTF7.decode(encoded) else {
                return name.to_owned();
            };
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                .collect();
            out.push_str(&String::from_utf16_lossy(&units));
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

pub fn encode_name(name: &str) -> String {
    let mut out = String::new();
    let mut pending = Vec::new();
    let flush = |pending: &mut Vec<u8>, out: &mut String| {
        if !pending.is_empty() {
            let _ = write!(out, "&{}-", MUTF7.encode(&pending));
            pending.clear();
        }
    };
    for c in name.chars() {
        if matches!(c, ' '..='~') {
            flush(&mut pending, &mut out);
            out.push(c);
            if c == '&' {
                out.push('-');
            }
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                pending.extend(unit.to_be_bytes());
            }
        }
    }
    flush(&mut pending, &mut out);
    out
}

/// One part of a message, as `BODYSTRUCTURE` tells it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Part {
    /// Such as `1.2`.
    pub number: String,
    /// Such as `text/html`, in lowercase.
    pub media_type: String,
    pub charset: Option<String>,
    pub name: Option<String>,
    pub content_id: Option<String>,
    pub encoding: String,
    /// In bytes, as it is encoded.
    pub size: u64,
    pub attachment: bool,
    pub children: Vec<Part>,
}

/// What a message is made of, for reading it (RFC 8621, section 4.1.4).
#[derive(Debug, Default, PartialEq)]
pub struct Contents {
    pub html: Vec<Part>,
    pub text: Vec<Part>,
    pub attachments: Vec<Part>,
}

impl Contents {
    /// Whether there is something to save besides the images the text shows.
    pub fn has_attachment(&self) -> bool {
        let shown = |p: &Part| {
            p.content_id.is_some() && p.media_type.starts_with("image/") && !p.attachment
        };
        self.attachments.iter().any(|p| !shown(p))
    }

    pub fn images(&self) -> impl Iterator<Item = &Part> {
        self.attachments
            .iter()
            .filter(|p| p.content_id.is_some() && p.media_type.starts_with("image/"))
    }
}

impl Part {
    pub fn parse(structure: &Value) -> Self {
        Self::build(structure.list(), "")
    }

    fn build(values: &[Value], number: &str) -> Self {
        let within = |i: usize| match number {
            "" => i.to_string(),
            _ => format!("{number}.{i}"),
        };
        let text = |i: usize| values.get(i).and_then(Value::text).unwrap_or_default();
        if let Some(Value::List(_)) = values.first() {
            let children: Vec<_> = values
                .iter()
                .map_while(|v| match v {
                    Value::List(child) => Some(child),
                    _ => None,
                })
                .enumerate()
                .map(|(i, child)| Self::build(child, &within(i + 1)))
                .collect();
            let subtype = text(children.len()).to_ascii_lowercase();
            return Self {
                number: number.to_owned(),
                media_type: format!("multipart/{subtype}"),
                children,
                ..Self::default()
            };
        }
        let media_type = format!("{}/{}", text(0), text(1)).to_ascii_lowercase();
        let parameters = values.get(2).map(Value::list).unwrap_or_default();
        // The disposition follows the MD5 sum, and that the fields only some types have.
        let own_fields = match media_type.as_str() {
            "message/rfc822" | "message/global" => 3,
            t if t.starts_with("text/") => 1,
            _ => 0,
        };
        let disposition = values.get(8 + own_fields).map(Value::list);
        let disposition = disposition.unwrap_or_default();
        let kind = disposition.first().and_then(Value::text);
        let details = disposition.get(1).map(Value::list).unwrap_or_default();
        let id = text(3);
        let id = id.trim().trim_start_matches('<').trim_end_matches('>');
        Self {
            number: if number.is_empty() { "1" } else { number }.to_owned(),
            charset: field(parameters, "charset").and_then(Value::text),
            name: parameter(details, "filename").or_else(|| parameter(parameters, "name")),
            content_id: (!id.is_empty()).then(|| id.to_owned()),
            encoding: text(5).to_ascii_lowercase(),
            size: values.get(6).and_then(Value::number).unwrap_or(0),
            attachment: kind.is_some_and(|k| k.eq_ignore_ascii_case("attachment")),
            media_type,
            children: Vec::new(),
        }
    }

    /// About how many bytes it has once decoded.
    pub fn decoded_size(&self) -> u64 {
        match self.encoding.as_str() {
            // Lines of 76 characters and their ends.
            "base64" => self.size * 57 / 78,
            _ => self.size,
        }
    }

    /// Sorts the parts into what is read and what is attached.
    pub fn contents(self) -> Contents {
        let mut out = Contents::default();
        sort(vec![self], "mixed", false, &mut out);
        out
    }
}

/// `chosen`: inside a `multipart/alternative`, where each kind of text goes to its own list.
fn sort(parts: Vec<Part>, within: &str, chosen: bool, out: &mut Contents) {
    let before = (out.html.len(), out.text.len());
    let alternative = within == "alternative";
    let chosen = chosen || alternative;
    for (i, part) in parts.into_iter().enumerate() {
        if let Some(kind) = part.media_type.strip_prefix("multipart/") {
            let kind = kind.to_owned();
            sort(part.children, &kind, chosen, out);
            continue;
        }
        let html = part.media_type == "text/html";
        let readable = html || part.media_type == "text/plain";
        // A text with a name is a file, unless it comes first.
        let shown = i == 0 || (within != "related" && part.name.is_none());
        if !readable || part.attachment || !shown {
            out.attachments.push(part);
        } else if chosen {
            if html { &mut out.html } else { &mut out.text }.push(part);
        } else {
            out.html.push(part.clone());
            out.text.push(part);
        }
    }
    // Only one of the two: it stands for both.
    if alternative && out.html.len() == before.0 {
        out.html.extend_from_slice(&out.text[before.1..]);
    } else if alternative && out.text.len() == before.1 {
        out.text.extend_from_slice(&out.html[before.0..]);
    }
}

/// A parameter that may be encoded and split up (RFC 2231), or encoded as in a header (RFC 2047).
/// `mail-parser` knows both, so it gets them as the header they were.
fn parameter(parameters: &[Value], name: &str) -> Option<String> {
    let mut header = b"Content-Type: x/x".to_vec();
    let mut any = false;
    for pair in parameters.as_chunks::<2>().0 {
        let (Some(key), Some(value)) = (pair[0].text(), pair[1].bytes()) else {
            continue;
        };
        let base = key.split('*').next().unwrap_or(&key);
        if !base.eq_ignore_ascii_case(name) || key.bytes().any(|b| b.is_ascii_control()) {
            continue;
        }
        any = true;
        let value: Vec<u8> = value
            .iter()
            .copied()
            .filter(|b| !b.is_ascii_control())
            .collect();
        header.extend(b"; ");
        header.extend(
            key.to_ascii_lowercase()
                .replacen(&name.to_ascii_lowercase(), "name", 1)
                .bytes(),
        );
        header.push(b'=');
        if key.ends_with('*') {
            header.extend(value);
        } else {
            header.push(b'"');
            for byte in value {
                if matches!(byte, b'"' | b'\\') {
                    header.push(b'\\');
                }
                header.push(byte);
            }
            header.push(b'"');
        }
    }
    if !any {
        return None;
    }
    header.extend(b"\r\n\r\n");
    let message = mail_parser::MessageParser::default().parse(&header)?;
    message.attachment_name().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn structure(text: &str) -> Contents {
        Part::parse(&values(text.as_bytes())[0]).contents()
    }

    fn list(parts: &[Part]) -> Vec<&str> {
        parts.iter().map(|p| p.number.as_str()).collect()
    }

    #[test]
    fn reads_a_fetch_answer_with_literals_and_sections() {
        let answer = b"12 FETCH (UID 7 FLAGS (\\Seen $x) BODY[HEADER.FIELDS (DATE TO)] {5}\r\na)\r\nb BODY[1]<0> \"q\\\"\" X NIL)\r\n";
        let values = values(answer);
        let pairs = values[2].list();

        assert_eq!(values[0].number(), Some(12));
        assert_eq!(field(pairs, "uid").unwrap().number(), Some(7));
        assert_eq!(field(pairs, "FLAGS").unwrap().list().len(), 2);
        assert_eq!(
            field(pairs, "BODY[HEADER").unwrap_or(&Value::Nil),
            &Value::Nil
        );
        assert_eq!(
            field(pairs, "BODY[").unwrap().bytes(),
            Some(&b"a)\r\nb"[..])
        );
        assert_eq!(
            field(pairs, "BODY[1]<0>").unwrap().bytes(),
            Some(&b"q\""[..])
        );
        assert_eq!(field(pairs, "X"), Some(&Value::Nil));
    }

    #[test]
    fn survives_whatever_a_server_sends() {
        for input in [
            &b"(((("[..],
            b"))))",
            b"\"open",
            b"\"\\",
            b"{99999999999999999999}\r\n",
            b"{5}\r\nab",
            b"~{",
            b"BODY[",
            b"]",
            b"",
        ] {
            let read = values(input);
            Part::parse(read.first().unwrap_or(&Value::Nil)).contents();
        }
        let deep = b"(".repeat(100_000);
        values(&deep);
        assert_eq!(numbers("1:4294967295"), None);
        assert_eq!(internal_date("99-Foo-1 1:2"), None);
    }

    #[test]
    fn number_sets_go_both_ways() {
        assert_eq!(numbers("3:5,9,8:7"), Some(vec![3, 4, 5, 9, 7, 8]));
        assert_eq!(set([9, 4, 3, 5, 5]), "3:5,9");
        assert_eq!(set([]), "");
    }

    #[test]
    fn dates_and_names() {
        assert_eq!(
            internal_date("17-Jul-1996 02:44:25 -0700"),
            Some(837_596_665_000)
        );
        assert_eq!(internal_date(" 1-Jan-1970 00:00:00 +0000"), Some(0));
        assert_eq!(
            internal_date("29-Feb-2024 23:59:59 +0130"),
            Some(1_709_245_799_000)
        );
        for (encoded, name) in [
            ("Entw&APw-rfe", "Entwürfe"),
            ("R&-D", "R&D"),
            ("&U,BTFw-", "台北"),
            ("&2D3eAA-", "😀"),
        ] {
            assert_eq!(decode_name(encoded), name);
            assert_eq!(encode_name(name), encoded);
        }
        assert_eq!(decode_name("Tom & Jerry"), "Tom & Jerry");
    }

    #[test]
    fn finds_the_text_the_images_and_the_files() {
        let mail = structure(
            "((((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"utf-8\") NIL NIL \"7BIT\" 10 1 NIL NIL NIL)\
             ((\"TEXT\" \"HTML\" (\"CHARSET\" \"utf-8\") NIL NIL \"BASE64\" 780 9 NIL NIL NIL)\
             (\"IMAGE\" \"PNG\" (\"NAME\" \"logo.png\") \"<logo@x>\" NIL \"BASE64\" 100 NIL (\"INLINE\" NIL) NIL)\
             \"RELATED\" NIL NIL NIL) \"ALTERNATIVE\" NIL NIL NIL)\
             (\"APPLICATION\" \"PDF\" NIL NIL NIL \"BASE64\" 7800 NIL (\"ATTACHMENT\" \
             (\"FILENAME*\" \"UTF-8''%C3%9Cbersicht%201.pdf\")) NIL) \"MIXED\" NIL NIL NIL))",
        );

        assert_eq!(list(&mail.html), ["1.1.2.1"]);
        assert_eq!(list(&mail.text), ["1.1.1"]);
        assert_eq!(list(&mail.attachments), ["1.1.2.2", "1.2"]);
        assert_eq!(mail.attachments[1].name.as_deref(), Some("Übersicht 1.pdf"));
        assert_eq!(mail.attachments[1].decoded_size(), 5700);
        assert_eq!(
            mail.images().next().unwrap().content_id.as_deref(),
            Some("logo@x")
        );
        assert!(mail.has_attachment());
    }

    #[test]
    fn a_single_part_and_a_forwarded_message() {
        let plain = structure("(\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" 10 1 NIL NIL NIL)");
        assert_eq!(list(&plain.text), ["1"]);
        assert!(!plain.has_attachment());

        let forwarded = structure(
            "((\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" 10 1 NIL NIL NIL)\
             (\"MESSAGE\" \"RFC822\" (\"NAME\" \"=?utf-8?q?Gr=C3=BC=C3=9Fe=2Eeml?=\") NIL NIL \"7BIT\" 99 \
             (NIL NIL) (\"TEXT\" \"PLAIN\" NIL NIL NIL \"7BIT\" 1 1) 5 NIL (\"ATTACHMENT\" NIL) NIL) \"MIXED\")",
        );
        assert_eq!(list(&forwarded.attachments), ["2"]);
        assert!(forwarded.attachments[0].attachment);
        assert_eq!(forwarded.attachments[0].name.as_deref(), Some("Grüße.eml"));
    }
}
