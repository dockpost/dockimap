//! Opening messages: their texts, attachments and headers.

use std::cell::RefCell;
use std::collections::HashMap;

use base64::Engine as _;
use mail_parser::MessageParser;

use crate::Error;
use crate::exports::dockpost::provider::mail_attachments::Attachment;
use crate::exports::dockpost::provider::mail_embedded::Image;
use crate::exports::dockpost::provider::mail_store::{Account, MessageBody};
use crate::parse::{Contents, Part, Value, field};
use crate::session::Session;
use crate::store::{Place, Store};

/// The most of one text, as for the other providers.
const MAX_BODY_BYTES: u64 = 4 << 20;
/// How much of an attachment comes at once.
const CHUNK: u64 = 1 << 20;

/// Where an email is, with its folder open.
fn find(account: &Account, email: &str) -> Result<Option<(Session, Place)>, Error> {
    let store = Store::open(account)?;
    let Some(place) = place(&store, email)? else {
        return Ok(None);
    };
    let mut session = Session::open()?;
    session.select(&place.path, false)?;
    Ok(Some((session, place)))
}

pub fn place(store: &Store, email: &str) -> Result<Option<Place>, Error> {
    let Ok(id) = email.parse::<i64>() else {
        return Ok(None);
    };
    let places = store.places(&[id])?.remove(&id);
    Ok(places.and_then(|places| places.into_iter().next()))
}

/// A text as it was meant: `mail-parser` undoes its encoding and its charset.
pub fn text(part: &Part, bytes: &[u8]) -> String {
    let token = |text: &str| -> String {
        let good = |c: &char| c.is_ascii_alphanumeric() || "-_.:+".contains(*c);
        text.chars().filter(good).collect()
    };
    let charset = part.charset.as_deref().map(token).unwrap_or_default();
    let charset = if charset.is_empty() {
        "utf-8"
    } else {
        &charset
    };
    // Every text goes as a plain one, so that nothing converts it.
    let mut message = format!(
        "Content-Type: text/plain; charset={charset}\r\nContent-Transfer-Encoding: {}\r\n\r\n",
        token(&part.encoding)
    )
    .into_bytes();
    message.extend(bytes);
    let message = MessageParser::default().parse(&message);
    message
        .and_then(|m| m.body_text(0).map(|text| text.into_owned()))
        .unwrap_or_default()
}

/// Emails with their UIDs in a folder.
type Uids = Vec<(i64, u32)>;
type Headers = Vec<(String, String)>;

/// Emails by the folder to read them in, each with its UID there.
fn folders(account: &Account, emails: &[String]) -> Result<HashMap<String, Uids>, Error> {
    let store = Store::open(account)?;
    let ids: Vec<i64> = emails.iter().filter_map(|id| id.parse().ok()).collect();
    let mut folders: HashMap<String, Uids> = HashMap::new();
    for (id, places) in store.places(&ids)? {
        if let Some(place) = places.into_iter().next() {
            folders.entry(place.path).or_default().push((id, place.uid));
        }
    }
    Ok(folders)
}

pub fn bodies(account: &Account, emails: &[String]) -> Result<Vec<(String, MessageBody)>, Error> {
    let folders = folders(account, emails)?;
    let mut out = Vec::new();
    if folders.is_empty() {
        return Ok(out);
    }
    let mut session = Session::open()?;
    for (path, messages) in folders {
        session.select(&path, false)?;
        let uids: Vec<_> = messages.iter().map(|(_, uid)| *uid).collect();
        let contents = contents(&mut session, &uids)?;
        let commands: Vec<_> = contents
            .iter()
            .map(|(uid, contents)| {
                let mut numbers: Vec<_> = contents.html.iter().chain(&contents.text).collect();
                numbers.sort_by(|a, b| a.number.cmp(&b.number));
                numbers.dedup_by(|a, b| a.number == b.number);
                let texts: Vec<_> = numbers
                    .iter()
                    .filter(|p| p.media_type.starts_with("text/"))
                    .map(|p| format!("BODY.PEEK[{}]<0.{MAX_BODY_BYTES}>", p.number))
                    .collect();
                format!("UID FETCH {uid} (UID {})", texts.join(" "))
            })
            .collect();
        for (answer, (uid, contents)) in session.commands(&commands)?.into_iter().zip(contents) {
            let answer = answer?;
            let id = messages.iter().find(|(_, u)| *u == uid).map(|(id, _)| *id);
            let mine = |m: &&[Value]| field(m, "UID").and_then(Value::number) == Some(uid.into());
            let (Some(id), Some(message)) = (id, answer.messages().find(mine)) else {
                continue;
            };
            out.push((id.to_string(), body(&contents, message)));
        }
    }
    Ok(out)
}

fn body(contents: &Contents, message: &[Value]) -> MessageBody {
    let read = |part: &Part| {
        let whole = format!("BODY[{}]", part.number);
        let start = format!("{whole}<0>");
        let bytes = field(message, &start).or_else(|| field(message, &whole));
        text(part, bytes.and_then(Value::bytes).unwrap_or_default())
    };
    let html = |p: &&Part| p.media_type == "text/html";
    let texts: Vec<_> = contents
        .text
        .iter()
        .filter(|p| !html(p))
        .map(read)
        .collect();
    let html = contents.html.iter().any(|p| html(&p)).then(|| {
        let parts = contents
            .html
            .iter()
            .filter(|p| p.media_type.starts_with("text/"));
        let parts: Vec<_> = parts
            .map(|part| match part.media_type.as_str() {
                "text/html" => read(part),
                _ => mail_parser::decoders::html::text_to_html(&read(part)),
            })
            .collect();
        parts.join("\n")
    });
    MessageBody {
        html,
        text: (!texts.is_empty()).then(|| texts.join("\n")),
    }
}

/// What messages of the open folder are made of, by their UIDs.
fn contents(session: &mut Session, uids: &[u32]) -> Result<Vec<(u32, Contents)>, Error> {
    let set = crate::parse::set(uids.iter().copied());
    let answer = session.command(&format!("UID FETCH {set} (UID BODYSTRUCTURE)"))?;
    let one = |message: &[Value]| {
        let uid = u32::try_from(field(message, "UID")?.number()?).ok()?;
        let structure = field(message, "BODYSTRUCTURE")?;
        Some((uid, Part::parse(structure).contents()))
    };
    Ok(answer.messages().filter_map(one).collect())
}

fn contents_of(account: &Account, email: &str) -> Result<Contents, Error> {
    let Some((mut session, place)) = find(account, email)? else {
        return Ok(Contents::default());
    };
    let found = contents(&mut session, &[place.uid])?;
    Ok(found.into_iter().next().map(|(_, c)| c).unwrap_or_default())
}

fn attachment(part: &Part) -> Attachment {
    Attachment {
        id: part.number.clone(),
        name: part.name.clone(),
        media_type: part.media_type.clone(),
        size: part.decoded_size(),
        url: String::new(),
    }
}

pub fn attachments(account: &Account, email: &str) -> Result<Vec<Attachment>, Error> {
    let contents = contents_of(account, email)?;
    Ok(contents.attachments.iter().map(attachment).collect())
}

/// The invitation in a message: the part calendars send, or else a file of that kind.
pub fn calendar(account: &Account, email: &str) -> Result<Option<String>, Error> {
    /// Far more than any meeting takes.
    const MAX_SIZE: u64 = 1 << 20;
    let Some((mut session, place)) = find(account, email)? else {
        return Ok(None);
    };
    let found = contents(&mut session, &[place.uid])?;
    let parts = || found.iter().flat_map(|(_, c)| &c.attachments);
    let first = |kind| parts().find(|p| p.media_type == kind && p.size <= MAX_SIZE);
    let Some(part) = first("text/calendar").or_else(|| first("application/ics")) else {
        return Ok(None);
    };
    let (uid, number) = (place.uid, &part.number);
    let answer = session.command(&format!("UID FETCH {uid} (UID BODY.PEEK[{number}])"))?;
    let bytes = answer.messages().find_map(|m| field(m, "BODY["));
    Ok(bytes.and_then(Value::bytes).map(|bytes| text(part, bytes)))
}

pub fn images(account: &Account, email: &str) -> Result<Vec<Image>, Error> {
    let contents = contents_of(account, email)?;
    let mut out: Vec<Image> = Vec::new();
    for part in contents.images() {
        let Some(content_id) = part.content_id.clone() else {
            continue;
        };
        if out.iter().all(|known| known.content_id != content_id) {
            let file = attachment(part);
            out.push(Image { content_id, file });
        }
    }
    Ok(out)
}

/// What to fetch for these headers, if any of them can be one.
fn wanted(names: &[String]) -> Option<String> {
    let token = |name: &&String| {
        let good = |b: u8| b.is_ascii_alphanumeric() || b"-_".contains(&b);
        !name.is_empty() && name.bytes().all(good)
    };
    let names: Vec<_> = names.iter().filter(token).map(String::as_str).collect();
    let fields = names.join(" ");
    (!names.is_empty()).then(|| format!("(UID BODY.PEEK[HEADER.FIELDS ({fields})])"))
}

/// The raw lines of these headers; `None` if the message is gone.
fn header_bytes(
    account: &Account,
    email: &str,
    names: &[String],
) -> Result<Option<Vec<u8>>, Error> {
    let Some(wanted) = wanted(names) else {
        return Ok(Some(Vec::new()));
    };
    let Some((mut session, place)) = find(account, email)? else {
        return Ok(None);
    };
    let command = format!("UID FETCH {} {wanted}", place.uid);
    let answer = session.command(&command)?;
    let bytes = answer.messages().find_map(|m| field(m, "BODY[")?.bytes());
    Ok(bytes.map(<[u8]>::to_vec))
}

pub fn headers(
    account: &Account,
    email: &str,
    names: &[String],
) -> Result<Vec<(String, String)>, Error> {
    let bytes = header_bytes(account, email, names)?.unwrap_or_default();
    Ok(split(&bytes, names))
}

/// The headers of several emails, with one command for each folder they are in.
pub fn headers_many(
    account: &Account,
    emails: &[String],
    names: &[String],
) -> Result<Vec<(String, Headers)>, Error> {
    let mut out = Vec::new();
    let folders = folders(account, emails)?;
    let Some(wanted) = wanted(names).filter(|_| !folders.is_empty()) else {
        return Ok(out);
    };
    let mut session = Session::open()?;
    for (path, messages) in folders {
        session.select(&path, false)?;
        let set = crate::parse::set(messages.iter().map(|(_, uid)| *uid));
        let answer = session.command(&format!("UID FETCH {set} {wanted}"))?;
        for message in answer.messages() {
            let uid = field(message, "UID").and_then(Value::number);
            let id = messages.iter().find(|(_, u)| Some((*u).into()) == uid);
            let bytes = field(message, "BODY[").and_then(Value::bytes);
            if let (Some((id, _)), Some(bytes)) = (id, bytes) {
                out.push((id.to_string(), split(bytes, names)));
            }
        }
    }
    Ok(out)
}

/// Headers as name and raw value, the names as they were asked for.
fn split(bytes: &[u8], names: &[String]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(bytes);
    let mut out: Vec<(String, String)> = Vec::new();
    for line in text.split_inclusive("\r\n") {
        if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = out.last_mut() {
                value.push_str(line);
            }
        } else if let Some((name, value)) = line.split_once(':') {
            let asked = names.iter().find(|n| n.eq_ignore_ascii_case(name.trim()));
            out.push((asked.map_or(name, |n| n).to_owned(), value.to_owned()));
        }
    }
    for (_, value) in &mut out {
        value.truncate(value.trim_end().len());
    }
    out
}

/// The header lines of the message, for its people or for an answer to it.
pub fn parsed_headers<T>(
    account: &Account,
    email: &str,
    names: &[&str],
    read: impl FnOnce(&mail_parser::Message) -> T,
) -> Result<Option<T>, Error> {
    let names: Vec<_> = names.iter().map(|n| (*n).to_owned()).collect();
    let bytes = header_bytes(account, email, &names)?;
    let parsed = bytes
        .as_deref()
        .map(|b| MessageParser::default().parse_headers(b));
    Ok(parsed.flatten().map(|message| read(&message)))
}

/// An attachment on its way, decoded as it comes.
pub struct Reader(RefCell<State>);

struct State {
    session: Session,
    uid: u32,
    number: String,
    decoder: Decoder,
    at: u64,
    done: bool,
}

pub fn open(account: &Account, email: &str, number: &str) -> Result<Reader, Error> {
    let gone = || Error::Failed("the attachment is no longer there".to_owned());
    let (mut session, place) = find(account, email)?.ok_or_else(gone)?;
    let found = contents(&mut session, &[place.uid])?;
    let mut parts = found.iter().flat_map(|(_, c)| &c.attachments);
    let part = parts.find(|p| p.number == number).ok_or_else(gone)?;
    let decoder = Decoder::new(&part.encoding);
    Ok(Reader(RefCell::new(State {
        session,
        uid: place.uid,
        number: number.to_owned(),
        decoder,
        at: 0,
        done: false,
    })))
}

/// The message as the server has it; `None` if it is gone.
pub fn whole(account: &Account, email: &str) -> Result<Option<Vec<u8>>, Error> {
    let Some((session, place)) = find(account, email)? else {
        return Ok(None);
    };
    let reader = Reader(RefCell::new(State {
        session,
        uid: place.uid,
        number: String::new(),
        decoder: Decoder::new(""),
        at: 0,
        done: false,
    }));
    let mut all = Vec::new();
    loop {
        match reader.next()? {
            piece if piece.is_empty() => return Ok(Some(all)),
            piece => all.extend(piece),
        }
    }
}

impl Reader {
    pub fn next(&self) -> Result<Vec<u8>, Error> {
        let state = &mut *self.0.borrow_mut();
        while !state.done {
            let answer = state.session.command(&format!(
                "UID FETCH {} (UID BODY.PEEK[{}]<{}.{CHUNK}>)",
                state.uid, state.number, state.at
            ))?;
            let bytes = answer.messages().find_map(|m| field(m, "BODY["));
            let bytes = match bytes {
                Some(Value::Text(bytes)) => bytes.as_slice(),
                Some(_) => &[],
                // An end that is none would leave half a file behind.
                None => return Err(Error::Failed("the email is no longer there".to_owned())),
            };
            state.at += bytes.len() as u64;
            state.done = (bytes.len() as u64) < CHUNK;
            let decoded = state.decoder.decode(bytes, state.done);
            if !decoded.is_empty() {
                return Ok(decoded);
            }
        }
        Ok(Vec::new())
    }
}

/// Undoes a transfer encoding piece by piece.
struct Decoder {
    encoding: Encoding,
    /// What cannot be decoded before more comes.
    rest: Vec<u8>,
}

#[derive(PartialEq)]
enum Encoding {
    Base64,
    Quoted,
    None,
}

const LENIENT: base64::engine::GeneralPurpose = base64::engine::GeneralPurpose::new(
    &base64::alphabet::STANDARD,
    base64::engine::GeneralPurposeConfig::new()
        .with_decode_allow_trailing_bits(true)
        .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
);

impl Decoder {
    fn new(encoding: &str) -> Self {
        let encoding = match encoding {
            "base64" => Encoding::Base64,
            "quoted-printable" => Encoding::Quoted,
            _ => Encoding::None,
        };
        let rest = Vec::new();
        Self { encoding, rest }
    }

    fn decode(&mut self, bytes: &[u8], last: bool) -> Vec<u8> {
        match self.encoding {
            Encoding::None => bytes.to_vec(),
            Encoding::Base64 => {
                let good = |b: &u8| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/');
                self.rest.extend(bytes.iter().copied().filter(good));
                let mut whole = self.rest.len();
                if !last {
                    whole -= whole % 4;
                } else if whole % 4 == 1 {
                    // A single character says nothing.
                    whole -= 1;
                }
                let decoded = LENIENT.decode(&self.rest[..whole]).unwrap_or_default();
                self.rest.drain(..whole);
                decoded
            }
            Encoding::Quoted => {
                self.rest.extend(bytes);
                let mut out = Vec::with_capacity(self.rest.len());
                let mut i = 0;
                while i < self.rest.len() {
                    let ahead = &self.rest[i..];
                    if ahead[0] != b'=' {
                        out.push(ahead[0]);
                        i += 1;
                        continue;
                    }
                    if ahead.len() < 3 && !last {
                        break;
                    }
                    let hex = ahead.get(1..3).and_then(|h| std::str::from_utf8(h).ok());
                    let byte = hex.and_then(|h| u8::from_str_radix(h, 16).ok());
                    match (byte, ahead.get(1..3)) {
                        (Some(byte), _) => {
                            out.push(byte);
                            i += 3;
                        }
                        (None, Some(b"\r\n")) => i += 3,
                        // As it stands: not encoded well.
                        _ => {
                            out.push(b'=');
                            i += 1;
                        }
                    }
                }
                self.rest.drain(..i);
                out
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_pieces(encoding: &str, text: &[u8], size: usize) -> Vec<u8> {
        let mut decoder = Decoder::new(encoding);
        let mut out = Vec::new();
        for piece in text.chunks(size) {
            out.extend(decoder.decode(piece, false));
        }
        out.extend(decoder.decode(&[], true));
        out
    }

    #[test]
    fn attachments_decode_the_same_in_any_pieces() {
        for size in 1..12 {
            assert_eq!(
                in_pieces("base64", b"SGVs\r\nbG8g\r\nd29ybGQ=\r\n", size),
                b"Hello world"
            );
            let quoted = b"Gr=C3=BC=C3=9Fe=\r\n 1=3D1 =zz";
            assert_eq!(
                in_pieces("quoted-printable", quoted, size),
                "Grüße 1=1 =zz".as_bytes()
            );
            assert_eq!(in_pieces("7bit", b"a=20", size), b"a=20");
        }
    }

    #[test]
    fn texts_lose_their_encoding_and_charset() {
        let part = |charset: &str, encoding: &str| Part {
            charset: Some(charset.to_owned()),
            encoding: encoding.to_owned(),
            ..Part::default()
        };
        assert_eq!(
            text(&part("iso-8859-1", "quoted-printable"), b"Gr=FC=DFe"),
            "Grüße"
        );
        assert_eq!(text(&part("windows-1252", "base64"), b"gA=="), "€");
        assert_eq!(
            text(&part("utf-8", "8bit"), "日本\r\n--x\r\n".as_bytes()).trim(),
            "日本\r\n--x"
        );
        assert_eq!(text(&Part::default(), b"plain"), "plain");
    }

    #[test]
    fn headers_keep_their_folds() {
        let raw = b"List-Unsubscribe: <https://a>,\r\n <mailto:b>\r\nX-A: 1\r\n\r\n";
        let names = ["list-unsubscribe".to_owned(), "X-A".to_owned()];
        let headers = split(raw, &names);
        assert_eq!(headers[0].0, "list-unsubscribe");
        assert_eq!(headers[0].1, " <https://a>,\r\n <mailto:b>");
        assert_eq!(headers[1], ("X-A".to_owned(), " 1".to_owned()));
    }
}
