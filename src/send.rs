//! Writing messages, sending them by SMTP and keeping copies.

use mail_builder::MessageBuilder;
use mail_builder::headers::address::Address as Header;
use mail_builder::headers::content_type::ContentType;
use mail_builder::mime::MimePart;

use crate::content::Block;
use crate::dockpost::provider::connections::{self, Connection, Part, Range};
use crate::exports::dockpost::provider::mail_files::File;
use crate::exports::dockpost::provider::mail_store::{Account, Address, Outgoing, Role};
use crate::parse::{self, Value, field};
use crate::session::Session;
use crate::store::{ANSWERED, SEEN, Store, hash};
use crate::{Error, broken, folders, read, sync, unreachable};

/// How long the server may take to accept a message; many scan it for viruses first.
const PATIENCE: u32 = 240_000;

/// A message to send, with what the core left out.
pub struct Message<'a> {
    account: &'a Account,
    outgoing: &'a Outgoing,
    html: Option<&'a str>,
    files: &'a [File],
    /// An invitation or an answer to one, which goes along with the text (RFC 6047).
    pub calendar: Option<&'a str>,
    /// The message it answers and those before, without angle brackets.
    answers: Option<String>,
    references: Vec<String>,
}

impl<'a> Message<'a> {
    pub fn new(
        account: &'a Account,
        outgoing: &'a Outgoing,
        html: Option<&'a str>,
        files: &'a [File],
    ) -> Result<Self, Error> {
        let mut message = Self {
            account,
            outgoing,
            html,
            files,
            calendar: None,
            answers: None,
            references: Vec::new(),
        };
        if let Some(email) = &outgoing.reply_to_email {
            let names = ["Message-ID", "References"];
            let ids = read::parsed_headers(account, email, &names, |headers| {
                let earlier = sync::ids(headers.references());
                (headers.message_id().map(str::to_owned), earlier)
            })?;
            if let Some((Some(id), mut references)) = ids {
                references.push(id.clone());
                message.answers = Some(id);
                message.references = references;
            }
        }
        Ok(message)
    }

    fn sender(&self) -> &str {
        match &self.outgoing.from {
            Some(from) => &from.email,
            None => &self.account.remote_id,
        }
    }

    /// The message as it goes out. Only the user's own copies name who got it in secret.
    fn parts(&self, own: bool, date: i64) -> Result<Vec<Part>, Error> {
        let outgoing = self.outgoing;
        let name = outgoing.from.as_ref().and_then(|f| f.name.clone());
        let mut message = MessageBuilder::new()
            .message_id(outgoing.message_id.as_str())
            .date(date / 1000)
            .from(Header::new_address(name, self.sender()))
            .subject(outgoing.subject.as_str());
        if let Some(id) = &self.answers {
            message = message
                .in_reply_to(id.as_str())
                .references(self.references.clone());
        }
        if !outgoing.to.is_empty() {
            message = message.to(header(&outgoing.to));
        }
        if !outgoing.cc.is_empty() {
            message = message.cc(header(&outgoing.cc));
        }
        if own && !outgoing.bcc.is_empty() {
            message = message.bcc(header(&outgoing.bcc));
        }
        let text = MimePart::new("text/plain", outgoing.text.as_str());
        let html = self.html.map(|html| MimePart::new("text/html", html));
        let calendar = self.calendar.map(|reply| {
            let method = Block::parse(reply).map(|file| file.text("METHOD"));
            let method = match method.as_deref() {
                Some("REQUEST") => "REQUEST",
                Some("CANCEL") => "CANCEL",
                _ => "REPLY",
            };
            let kind = ContentType::new("text/calendar")
                .attribute("method", method)
                .attribute("charset", "utf-8");
            MimePart::new(kind, reply)
        });
        let others: Vec<_> = html.into_iter().chain(calendar).collect();
        let mut body = if others.is_empty() {
            text
        } else {
            let all = std::iter::once(text).chain(others).collect::<Vec<_>>();
            MimePart::new("multipart/alternative", all)
        };
        // The core puts the files in: each has a mark here in place of its bytes.
        let mark = format!("dockpost-file-{:x}-", crate::store::random());
        if !self.files.is_empty() {
            let mut parts = vec![body];
            for (i, file) in self.files.iter().enumerate() {
                let part = MimePart::new(media_type(&file.media_type), format!("{mark}{i};"))
                    .attachment(file.name.as_str())
                    .transfer_encoding("base64");
                parts.push(part);
            }
            body = MimePart::new("multipart/mixed", parts);
        }
        let bytes = message.body(body).write_to_vec();
        let bytes = bytes.map_err(|e| Error::Failed(e.to_string()))?;
        Ok(split(&bytes, &mark, self.files))
    }
}

fn header(addresses: &[Address]) -> Header<'_> {
    let one = |a: &Address| Header::new_address(a.name.clone(), a.email.clone());
    Header::new_list(addresses.iter().map(one).collect())
}

fn media_type(given: &str) -> &str {
    let token = |s: &str| {
        let good = |b: u8| b.is_ascii_alphanumeric() || b"!#$&-^_.+".contains(&b);
        !s.is_empty() && s.bytes().all(good)
    };
    match given.split_once('/') {
        Some((a, b)) if token(a) && token(b) && a != "multipart" && a != "message" => given,
        _ => "application/octet-stream",
    }
}

/// Puts the files in place of their marks.
fn split(message: &[u8], mark: &str, files: &[File]) -> Vec<Part> {
    let mut parts = Vec::new();
    let mut rest = message;
    for (i, file) in files.iter().enumerate() {
        let mark = format!("{mark}{i};");
        let at = rest.windows(mark.len()).position(|w| w == mark.as_bytes());
        let at = at.expect("the builder writes bodies with an encoding as they are");
        parts.push(Part::Bytes(rest[..at].to_vec()));
        parts.push(Part::File(Range {
            index: i as u32,
            start: 0,
            end: file.size,
        }));
        rest = &rest[at + mark.len()..];
    }
    parts.push(Part::Bytes(rest.to_vec()));
    parts
}

fn size(parts: &[Part]) -> u64 {
    let one = |part: &Part| match part {
        Part::Bytes(bytes) => bytes.len() as u64,
        Part::File(range) => {
            let encoded = (range.end - range.start).div_ceil(3) * 4;
            encoded + encoded.div_ceil(76).saturating_sub(1) * 2
        }
    };
    parts.iter().map(one).sum()
}

/// A line that begins with a dot would end the message (RFC 5321, section 4.5.2). Base64 has none.
fn stuffed(parts: Vec<Part>) -> Vec<Part> {
    let mut start = true;
    parts
        .into_iter()
        .map(|part| match part {
            Part::Bytes(bytes) => {
                let mut out = Vec::with_capacity(bytes.len() + 16);
                for byte in bytes {
                    if start && byte == b'.' {
                        out.push(b'.');
                    }
                    out.push(byte);
                    start = byte == b'\n';
                }
                Part::Bytes(out)
            }
            file => {
                start = false;
                file
            }
        })
        .collect()
}

struct Smtp {
    connection: Connection,
    buffer: Vec<u8>,
}

impl Smtp {
    fn say(&mut self, line: &str) -> Result<(u32, String), Error> {
        let bytes = format!("{line}\r\n").into_bytes();
        self.write(vec![Part::Bytes(bytes)])?;
        self.reply()
    }

    fn write(&self, parts: Vec<Part>) -> Result<(), Error> {
        self.connection.write(&parts).map_err(broken)
    }

    /// The status and the text of the next answer, all its lines.
    fn reply(&mut self) -> Result<(u32, String), Error> {
        let mut text = String::new();
        loop {
            while let Some(end) = self.buffer.windows(2).position(|w| w == b"\r\n") {
                let line: Vec<u8> = self.buffer.drain(..end + 2).collect();
                let line = String::from_utf8_lossy(&line[..end]).into_owned();
                let code = line.get(..3).and_then(|c| c.parse().ok());
                let code =
                    code.ok_or_else(|| unreachable("the mail server does not speak SMTP"))?;
                text.push_str(line.get(4..).unwrap_or_default());
                text.push('\n');
                if line.as_bytes().get(3) != Some(&b'-') {
                    return Ok((code, text));
                }
            }
            if self.buffer.len() > 1 << 20 {
                return Err(unreachable("the mail server does not speak SMTP"));
            }
            match self.connection.read(PATIENCE).map_err(broken)? {
                None => return Err(unreachable("the server went quiet")),
                Some(bytes) if bytes.is_empty() => {
                    return Err(unreachable("the server closed the connection"));
                }
                Some(bytes) => self.buffer.extend(bytes),
            }
        }
    }
}

/// `4..` passes, says RFC 5321; everything else is a no.
fn accepted(what: &str, (code, text): (u32, String)) -> Result<String, Error> {
    let said = format!("{what}: {}", text.trim().replace('\n', " "));
    match code {
        200..400 => Ok(text),
        400..500 => Err(Error::Unreachable(said)),
        _ => Err(Error::Failed(said)),
    }
}

/// An address as SMTP takes it, which must not end the command it is in.
fn path(address: &str) -> Result<String, Error> {
    let bad = |c: char| c.is_control() || c.is_whitespace() || matches!(c, '<' | '>');
    if address.is_empty() || address.contains(bad) {
        return Err(Error::Failed(format!("{address:?} is not a mail address")));
    }
    Ok(format!("<{address}>"))
}

/// Hands the message to the server; `before` runs right before the server may accept it.
fn transmit(
    message: &Message,
    date: i64,
    before: impl Fn() -> Result<(), Error>,
) -> Result<(), Error> {
    let outgoing = message.outgoing;
    let from = path(message.sender())?;
    let mut to: Vec<_> = [&outgoing.to, &outgoing.cc, &outgoing.bcc]
        .into_iter()
        .flatten()
        .map(|a| path(&a.email))
        .collect::<Result<_, _>>()?;
    to.sort();
    to.dedup();
    if to.is_empty() {
        return Err(Error::Failed("the message has no recipients".to_owned()));
    }
    let parts = stuffed(message.parts(false, date)?);
    let size = size(&parts);

    let mut smtp = Smtp {
        connection: connections::open("smtp").map_err(broken)?,
        buffer: Vec::new(),
    };
    let hello = accepted("the mail server refused", smtp.say("EHLO [127.0.0.1]")?)?;
    let can = |name: &str| {
        let line = hello.lines().find(|l| {
            let word = l.split(' ').next().unwrap_or_default();
            word.eq_ignore_ascii_case(name)
        });
        line.map(|l| {
            l.split_whitespace()
                .nth(1)
                .and_then(|n| n.parse::<u64>().ok())
        })
    };
    let mut options = String::new();
    if let Some(limit) = can("SIZE") {
        if let Some(limit) = limit.filter(|limit| *limit > 0 && *limit < size) {
            return Err(Error::Failed(format!(
                "the message has {} MB, and the server takes {} MB",
                size.div_ceil(1_000_000),
                limit / 1_000_000
            )));
        }
        options.push_str(&format!(" SIZE={size}"));
    }
    if !(from.is_ascii() && to.iter().all(|a| a.is_ascii())) {
        if can("SMTPUTF8").is_none() {
            let reason = "the server takes no addresses with other than plain letters";
            return Err(Error::Failed(reason.to_owned()));
        }
        options.push_str(" SMTPUTF8 BODY=8BITMIME");
    }
    let answer = smtp.say(&format!("MAIL FROM:{from}{options}"))?;
    accepted("the server refused the sender", answer)?;
    for to in &to {
        let answer = smtp.say(&format!("RCPT TO:{to}"))?;
        accepted(
            &format!("the server refused {}", to.trim_matches(['<', '>'])),
            answer,
        )?;
    }
    accepted("the server refused the message", smtp.say("DATA")?)?;
    let ended = matches!(parts.last(), Some(Part::Bytes(b)) if b.ends_with(b"\r\n"));
    smtp.write(parts)?;
    before()?;
    let end = if ended { ".\r\n" } else { "\r\n.\r\n" };
    smtp.write(vec![Part::Bytes(end.as_bytes().to_vec())])?;
    let answer = smtp.reply()?;
    accepted("the server refused the message", answer).map_err(|error| match error {
        // An answer came, so it was surely not sent.
        Error::Unreachable(reason) => Error::Unreachable(format!("{REFUSED}{reason}")),
        error => error,
    })?;
    let _ = smtp.say("QUIT");
    Ok(())
}

/// Tells an answer that says no from a connection that broke before the answer.
const REFUSED: &str = "not sent: ";

/// How far sending got. `SENDING`: the server may have taken it, but its answer never came.
const SENDING: &str = "sending";
const SENT: &str = "sent";
const DONE: &str = "done";

pub fn submit(message: &Message) -> Result<(), Error> {
    let store = Store::open(message.account)?;
    let id = message.outgoing.message_id.as_str();
    let mid = hash(id);
    let date = sync::now();
    let state = store.sent(mid)?;
    match state.as_deref() {
        Some(DONE) => return Ok(()),
        Some(SENDING) => {
            let mut session = Session::open()?;
            let sent = folders::with_role(&mut session, Role::Sent)?;
            if find(&mut session, &sent, id)?.is_none() {
                // Sending again on its own could send it twice: that is for the user to decide.
                store.set_sent(mid, None)?;
                return Err(Error::Failed(
                    "the connection broke while sending, so the message may have arrived. \
                     Send it again if it did not."
                        .to_owned(),
                ));
            }
        }
        Some(_) => {}
        None => {
            let begun = || store.set_sent(mid, Some(SENDING));
            if let Err(error) = transmit(message, date, begun) {
                let refused = match &error {
                    Error::Unreachable(reason) => reason.starts_with(REFUSED),
                    _ => true,
                };
                if refused {
                    store.set_sent(mid, None)?;
                }
                return Err(error);
            }
        }
    }
    store.set_sent(mid, Some(SENT))?;
    // It is sent. What follows is worth another try, but no reason to call it a failure.
    if let Err(error @ (Error::Unreachable(_) | Error::Unauthorized)) = tidy(&store, message, date)
    {
        return Err(error);
    }
    store.set_sent(mid, Some(DONE))
}

/// Keeps a copy, marks what was answered and drops the draft.
fn tidy(store: &Store, message: &Message, date: i64) -> Result<(), Error> {
    let mut session = Session::open()?;
    // Gmail keeps a copy itself, and so do others.
    let sent = folders::with_role(&mut session, Role::Sent)?;
    if !session.gmail() && find(&mut session, &sent, &message.outgoing.message_id)?.is_none() {
        let parts = message.parts(true, date)?;
        let size = size(&parts);
        session.append(&sent, "\\Seen", parts, size)?;
    }
    if let Some(answered) = &message.outgoing.reply_to_email {
        flag(store, &mut session, answered, ANSWERED, 0)?;
    }
    if let Some(draft) = &message.outgoing.draft {
        remove(store, &mut session, draft)?;
    }
    Ok(())
}

/// How many of a folder's newest messages may hide one that was just put there.
const NEWEST: usize = 50;

/// The UID of the message with this ID, if it is among the newest of a folder. Looks at them
/// itself: some servers, such as GMX, search in an index that learns of new messages late.
fn find(session: &mut Session, path: &str, id: &str) -> Result<Option<u32>, Error> {
    session.select(path, false)?;
    let mut uids = session.search(1, None, "")?;
    uids.sort_unstable();
    let newest = &uids[uids.len().saturating_sub(NEWEST)..];
    if newest.is_empty() {
        return Ok(None);
    }
    let answer = session.command(&format!(
        "UID FETCH {} (UID BODY.PEEK[HEADER.FIELDS (MESSAGE-ID)])",
        parse::set(newest.iter().copied())
    ))?;
    let id = format!("<{id}>");
    let found = answer.messages().filter_map(|message| {
        let header = field(message, "BODY[").and_then(Value::bytes)?;
        header.windows(id.len()).find(|w| *w == id.as_bytes())?;
        u32::try_from(field(message, "UID").and_then(Value::number)?).ok()
    });
    Ok(found.max())
}

pub fn save_draft(message: &Message) -> Result<String, Error> {
    let store = Store::open(message.account)?;
    let mut session = Session::open()?;
    let path = folders::with_role(&mut session, Role::Drafts)?;
    let parts = message.parts(true, sync::now())?;
    let size = size(&parts);
    let uid = session.append(&path, "\\Draft \\Seen", parts, size)?;
    let uid = match uid {
        Some(uid) => Some(uid),
        None => find(&mut session, &path, &message.outgoing.message_id)?,
    };
    let lost = || Error::Failed("the server did not keep the draft".to_owned());
    let uid = uid.ok_or_else(lost)?;
    session.deselect();
    session.select(&path, false)?;
    let folder = store.add_folder(&path)?;
    let found: Vec<_> = sync::fetch(&mut session, &[uid])?;
    let found: Vec<_> = found.into_iter().map(|d| d.found).collect();
    store.add(folder, &found, false)?;
    let id = store
        .at(folder, &[uid])?
        .first()
        .copied()
        .ok_or_else(lost)?;
    if let Some(draft) = message
        .outgoing
        .draft
        .as_ref()
        .filter(|d| **d != id.to_string())
    {
        remove(&store, &mut session, draft)?;
    }
    Ok(id.to_string())
}

/// Sets and clears flags of an email, wherever it is. A missing one is not an error.
pub fn flag(
    store: &Store,
    session: &mut Session,
    email: &str,
    set: i64,
    clear: i64,
) -> Result<(), Error> {
    let Ok(id) = email.parse::<i64>() else {
        return Ok(());
    };
    let names = |bits: i64| {
        let all = [
            (SEEN, "\\Seen"),
            (crate::store::FLAGGED, "\\Flagged"),
            (ANSWERED, "\\Answered"),
        ];
        let names = all.into_iter().filter(|(bit, _)| bits & bit != 0);
        names.map(|(_, name)| name).collect::<Vec<_>>().join(" ")
    };
    for place in store.places(&[id])?.remove(&id).unwrap_or_default() {
        session.select(&place.path, true)?;
        for (sign, bits) in [('+', set), ('-', clear)] {
            if bits != 0 {
                let (uid, names) = (place.uid, names(bits));
                session.command(&format!("UID STORE {uid} {sign}FLAGS.SILENT ({names})"))?;
            }
        }
    }
    for (_, _, flags, _, _) in store.emails(&[id])? {
        let new = (flags | set) & !clear;
        if new != flags {
            store.set_flags(&[(id, new)])?;
        }
    }
    Ok(())
}

/// Removes an email for good. A missing one is not an error.
pub fn remove(store: &Store, session: &mut Session, email: &str) -> Result<(), Error> {
    let Ok(id) = email.parse::<i64>() else {
        return Ok(());
    };
    let places = store.places(&[id])?.remove(&id).unwrap_or_default();
    if session.gmail() {
        // Gmail only drops a label elsewhere: a message is removed from the trash.
        let trash = folders::with_role(session, Role::Trash)?;
        if let Some(place) = places.first() {
            session.select(&place.path, true)?;
            let uid = if place.path == trash {
                Some(place.uid)
            } else {
                let moved = session.move_to(&[place.uid], &trash)?;
                moved.first().map(|(_, new)| *new)
            };
            if let Some(uid) = uid {
                session.select(&trash, true)?;
                session.expunge(&[uid])?;
            }
        }
    } else {
        for place in &places {
            session.select(&place.path, true)?;
            session.expunge(&[place.uid])?;
        }
    }
    for place in &places {
        store.lose(place.folder, &[place.uid])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(email: &str) -> Address {
        Address {
            name: Some("Zoë, \"Z\"\r\nBcc: evil@example.com".to_owned()),
            email: email.to_owned(),
        }
    }

    fn written(parts: &[Part]) -> String {
        let one = |part: &Part| match part {
            Part::Bytes(bytes) => String::from_utf8(bytes.clone()).unwrap(),
            Part::File(range) => format!("[file {} {}]", range.index, range.end),
        };
        parts.iter().map(one).collect()
    }

    #[test]
    fn writes_a_message_with_a_place_for_each_file() {
        let account = Account {
            remote_id: "me@example.com".to_owned(),
            server: String::new(),
        };
        let outgoing = Outgoing {
            message_id: "1@example.com".to_owned(),
            from: None,
            to: vec![address("a@example.com")],
            cc: Vec::new(),
            bcc: vec![address("secret@example.com")],
            subject: "Grüße\r\nX-Evil: 1".to_owned(),
            text: ".dot\n\n.".to_owned(),
            reply_to_email: None,
            draft: None,
        };
        let file = |name: &str, media_type: &str| File {
            name: name.to_owned(),
            media_type: media_type.to_owned(),
            size: 100,
        };
        let files = [
            file("Übersicht.pdf", "application/pdf"),
            file("b", "x\r\ny"),
        ];
        let message = Message {
            account: &account,
            outgoing: &outgoing,
            html: Some("<p>Hi</p>"),
            files: &files,
            calendar: None,
            answers: Some("0@example.com".to_owned()),
            references: vec!["-1@example.com".to_owned(), "0@example.com".to_owned()],
        };

        let sent = written(&message.parts(false, 0).unwrap());
        let own = written(&message.parts(true, 0).unwrap());

        assert!(sent.contains("\r\n\r\n[file 0 100]\r\n"), "{sent}");
        assert!(sent.contains("[file 1 100]"), "{sent}");
        assert!(!sent.contains("dockpost-file-"), "{sent}");
        assert!(
            !sent.contains("secret@") && own.contains("secret@"),
            "{sent}"
        );
        assert!(
            !sent.contains("\nBcc: evil") && !sent.contains("\nX-Evil"),
            "{sent}"
        );
        let parsed = mail_parser::MessageParser::default().parse(sent.as_bytes());
        let parsed = parsed.unwrap();
        assert_eq!(parsed.message_id(), Some("1@example.com"));
        assert_eq!(sync::ids(parsed.in_reply_to()), ["0@example.com"]);
        assert_eq!(sync::ids(parsed.references()).len(), 2);
        assert_eq!(
            parsed.from().unwrap().first().unwrap().address(),
            Some("me@example.com")
        );
        assert_eq!(parsed.body_html(0).unwrap().trim(), "<p>Hi</p>");
        assert_eq!(parsed.attachments().count(), 2);

        let answer = Message {
            html: None,
            files: &[],
            calendar: Some("BEGIN:VCALENDAR\r\n"),
            ..message
        };
        let answer = written(&answer.parts(false, 0).unwrap()).to_lowercase();
        assert!(answer.contains("multipart/alternative"), "{answer}");
        assert!(
            answer.contains("text/calendar") && answer.contains("method=\"reply\""),
            "{answer}"
        );

        let stuffed = written(&stuffed(vec![Part::Bytes(b".a\r\n.\r\nb.".to_vec())]));
        assert_eq!(stuffed, "..a\r\n..\r\nb.");
    }

    #[test]
    fn knows_the_size_of_encoded_files() {
        let file = |end| {
            Part::File(Range {
                index: 0,
                start: 0,
                end,
            })
        };
        assert_eq!(size(&[file(0)]), 0);
        assert_eq!(size(&[file(1)]), 4);
        assert_eq!(size(&[file(57)]), 76);
        assert_eq!(size(&[file(58), Part::Bytes(vec![0; 5])]), 76 + 2 + 4 + 5);
    }

    #[test]
    fn addresses_cannot_carry_commands() {
        assert_eq!(path("a@b").unwrap(), "<a@b>");
        for bad in ["", "a@b> SIZE=1", "a@b\r\nDATA", "<a"] {
            assert!(path(bad).is_err());
        }
    }
}
