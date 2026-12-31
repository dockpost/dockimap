//! Finding out what changed on the server, and telling the core.

use std::collections::{HashMap, HashSet};

use mail_parser::MessageParser;

use crate::Error;
use crate::exports::dockpost::provider::mail_find::Query;
use crate::exports::dockpost::provider::mail_store::{
    Account, Address, Changes, Email, Flags, Role, States,
};
use crate::folders::{self, Status};
use crate::parse::{self, Part, Value, field};
use crate::session::{Session, quote};
use crate::store::{ANSWERED, DRAFT, FLAGGED, Folder, Found, Place, SEEN, Store, hash};

/// Emails per round, as for the other providers.
const PAGE: usize = 500;
/// New messages taken in before the core hears of them.
const MAX_NEWS: usize = 2000;
/// UIDs asked for at once when all flags of a folder are compared.
const FLAG_RANGE: u32 = 20_000;
const MINUTE: i64 = 60_000;
const DAY: i64 = 24 * 60 * MINUTE;
/// Of recent mail the list shows the first words, though they cost a request of their own.
const PREVIEWS: i64 = 30 * DAY;
const PREVIEW_BYTES: usize = 2048;
const PREVIEW_CHARS: usize = 200;

const HEADERS: &str =
    "BODY.PEEK[HEADER.FIELDS (FROM TO SUBJECT MESSAGE-ID IN-REPLY-TO REFERENCES)]";

/// What the core shows of a message in a list, and what the store keeps of it.
pub struct Details {
    pub found: Found,
    from: Vec<Address>,
    to: Vec<Address>,
    subject: String,
    preview: String,
    has_attachment: bool,
}

pub fn now() -> i64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |d| d.as_millis() as i64)
}

/// The core's state: which database it is from, and up to where its changes are known.
struct Cursor {
    news: i64,
    older: i64,
}

impl Cursor {
    fn parse(state: Option<&str>, epoch: &str) -> Option<Self> {
        let mut parts = state?.split(':');
        (parts.next()? == epoch).then_some(())?;
        Some(Self {
            news: parts.next()?.parse().ok()?,
            older: parts.next()?.parse().ok()?,
        })
    }
}

pub fn sync(account: &Account, states: &States) -> Result<Changes, Error> {
    let store = Store::open(account)?;
    let mut session = Session::open()?;
    let listed = folders::list(&mut session)?;
    let paths: Vec<_> = listed.iter().map(|f| f.path.as_str()).collect();
    let known = store.keep_folders(&paths)?;

    let mut round = Round {
        store: &store,
        session: &mut session,
        cache: HashMap::new(),
        new: Vec::new(),
        taken: 0,
        more: false,
    };
    let mut open = Vec::new();
    for listed in &listed {
        let folder = known.iter().find(|k| k.path == listed.path);
        if let (Some(status), Some(folder)) = (&listed.status, folder) {
            let mut folder = folder.clone();
            match round.news(&mut folder, status, listed.role == Some(Role::Inbox)) {
                Ok(()) => open.push(folder),
                // One that just went away, or that the server cannot read, keeps none of the
                // others from their news.
                Err(Error::Failed(_)) => {}
                Err(error) => return Err(error),
            }
        }
    }
    store.rejoin(&round.new)?;

    let kept = Cursor::parse(states.emails.as_deref(), &store.epoch);
    let reset = kept.is_none();
    let mut cursor = kept.unwrap_or(Cursor { news: 0, older: 0 });
    let page = PAGE as i64;
    let mut changed = store.changed(cursor.news, cursor.older, page)?;
    if changed.len() < PAGE {
        round.new.clear();
        round.older(&mut open)?;
        store.rejoin(&round.new)?;
        changed = store.changed(cursor.news, cursor.older, page)?;
    }
    let more = round.more || changed.len() == PAGE || open.iter().any(|f| f.low > 1);

    let (mut live, mut removed) = (Vec::new(), Vec::new());
    for (id, change, dead) in changed {
        cursor.news = cursor.news.max(change);
        cursor.older = cursor.older.min(change);
        if dead {
            removed.push(id.to_string());
        } else {
            live.push(id);
        }
    }
    let cache = round.cache;
    let emails = emails(&store, &mut session, &live, cache)?;
    if !reset {
        store.forget(cursor.news)?;
    }
    Ok(Changes {
        mailboxes_complete: true,
        mailboxes: folders::mailboxes(&listed, &known),
        removed_mailboxes: Vec::new(),
        emails_reset: reset,
        emails,
        removed_emails: removed,
        states: States {
            mailboxes: Some("all".to_owned()),
            emails: Some(format!("{}:{}:{}", store.epoch, cursor.news, cursor.older)),
        },
        more,
    })
}

struct Round<'a> {
    store: &'a Store,
    session: &'a mut Session,
    /// What was fetched to take a message in is told to the core in the same round.
    cache: HashMap<(i64, u32), Details>,
    new: Vec<i64>,
    taken: usize,
    more: bool,
}

impl Round<'_> {
    /// What is new, changed or gone in a folder since the last look.
    fn news(&mut self, folder: &mut Folder, status: &Status, inbox: bool) -> Result<(), Error> {
        if folder.validity != status.validity {
            // The server numbered the folder's messages anew: everything known of it is void.
            self.store.lose_all(folder.id)?;
            *folder = Folder {
                id: folder.id,
                path: folder.path.clone(),
                validity: status.validity,
                next: status.next,
                modseq: status.modseq,
                messages: status.messages,
                unseen: status.unseen,
                low: status.next.max(1),
                reached: None,
                checked: now(),
                counted: now(),
            };
            return self.store.save_folder(folder);
        }
        let mut arrived = 0;
        if status.next > folder.next {
            if self.taken >= MAX_NEWS {
                self.more = true;
                return Ok(());
            }
            self.session.select(&folder.path, false)?;
            let mut uids = self.session.search(folder.next, None, "")?;
            // `*` stands for the last message, even if that is an older one.
            uids.retain(|uid| i64::from(*uid) >= folder.next);
            uids.sort_unstable();
            for page in uids.chunks(PAGE) {
                if self.taken >= MAX_NEWS {
                    self.more = true;
                    // The rest of this folder waits for the next round, its counts too.
                    return Ok(());
                }
                self.take(folder, page, false)?;
                arrived += page.len() as i64;
                folder.next = page.last().map_or(folder.next, |last| i64::from(*last) + 1);
                folder.messages += page.len() as i64;
                self.store.save_folder(folder)?;
            }
            folder.next = folder.next.max(status.next);
        }

        let told = self.flags(folder, status, inbox || arrived > 0)?;
        // Messages went away if the count does not add up.
        if !told && folder.messages != status.messages {
            self.session.select(&folder.path, false)?;
            let there = self.session.search(folder.low, None, " NOT DELETED")?;
            let gone = self.store.missing(folder.id, &there)?;
            self.store.lose(folder.id, &gone)?;
        }
        let before = (folder.messages, folder.unseen, folder.next, folder.modseq);
        let after = (status.messages, status.unseen, folder.next, status.modseq);
        if before != after || arrived > 0 || folder.checked >= now() - MINUTE {
            (folder.messages, folder.unseen, folder.modseq) =
                (status.messages, status.unseen, status.modseq);
            self.store.save_folder(folder)?;
        }
        Ok(())
    }

    /// Compares flags; whether the server also told which messages are gone.
    fn flags(&mut self, folder: &mut Folder, status: &Status, busy: bool) -> Result<bool, Error> {
        let known = folder.low..folder.next;
        if known.is_empty() {
            return Ok(false);
        }
        if status.modseq > 0 && folder.modseq > 0 {
            if status.modseq <= folder.modseq {
                return Ok(false);
            }
            self.session.select(&folder.path, false)?;
            let quick = self.session.can("QRESYNC");
            let vanished = if quick { " VANISHED" } else { "" };
            let since = folder.modseq;
            let answers = self
                .session
                .ranged(known.start, Some(known.end - 1), |range| {
                    format!("UID FETCH {range} (UID FLAGS) (CHANGEDSINCE {since}{vanished})")
                })?;
            let mut told = quick;
            for answer in &answers {
                for line in answer.of("VANISHED") {
                    match line
                        .last()
                        .and_then(Value::text)
                        .map(|s| parse::numbers(&s))
                    {
                        Some(Some(uids)) => self.store.lose(folder.id, &uids)?,
                        _ => told = false,
                    }
                }
                self.compare(folder, answer.messages())?;
            }
            return Ok(told);
        }

        // Without `CONDSTORE` nothing tells which flags changed. The inbox and folders with other
        // counts are looked at each time, the rest now and then, and everything once a day.
        let time = now();
        let other = status.unseen != folder.unseen || status.messages != folder.messages;
        if time - folder.counted > DAY {
            self.session.select(&folder.path, false)?;
            let mut from = known.start as u32;
            while i64::from(from) < known.end {
                let to = from.saturating_add(FLAG_RANGE).min(known.end as u32) - 1;
                let range = (from.into(), Some(to.into()));
                let answers = self.session.ranged(range.0, range.1, |range| {
                    format!("UID FETCH {range} (UID FLAGS)")
                })?;
                for answer in &answers {
                    self.compare(folder, answer.messages())?;
                }
                from = to + 1;
            }
            (folder.checked, folder.counted) = (time, time);
        } else if busy || other || time - folder.checked > 30 * MINUTE {
            self.session.select(&folder.path, false)?;
            // By their place in the folder, as UIDs may have large gaps.
            let first = (status.messages - PAGE as i64 + 1).max(1);
            if status.messages > 0 {
                let command = format!("FETCH {first}:* (UID FLAGS)");
                let answer = self.session.command(&command)?;
                self.compare(folder, answer.messages())?;
            }
            folder.checked = time;
        }
        Ok(false)
    }

    fn compare<'v>(
        &mut self,
        folder: &Folder,
        messages: impl Iterator<Item = &'v [Value]>,
    ) -> Result<(), Error> {
        let (mut flags, mut deleted) = (Vec::new(), Vec::new());
        for message in messages {
            let Some((uid, bits, gone)) = flags_of(message) else {
                continue;
            };
            // What is outside is not taken in yet.
            if (folder.low..folder.next).contains(&i64::from(uid)) {
                match gone {
                    true => deleted.push(uid),
                    false => flags.push((uid, bits)),
                }
            }
        }
        self.store.lose(folder.id, &deleted)?;
        // Not known though it should be: another client took back that it was deleted.
        let back = self.store.flag(folder.id, &flags)?;
        for page in back.chunks(PAGE) {
            self.take(folder, page, false)?;
        }
        Ok(())
    }

    /// Fetches these messages and takes them in; returns the date of the oldest.
    fn take(&mut self, folder: &Folder, uids: &[u32], older: bool) -> Result<Option<i64>, Error> {
        self.session.select(&folder.path, false)?;
        let details = fetch(self.session, uids)?;
        let found: Vec<_> = details.iter().map(|d| d.found.clone()).collect();
        self.new.extend(self.store.add(folder.id, &found, older)?);
        self.taken += uids.len();
        let oldest = found.iter().map(|f| f.date).min();
        let keyed = details.into_iter().map(|d| ((folder.id, d.found.uid), d));
        self.cache.extend(keyed);
        Ok(oldest)
    }

    /// Takes in a page of older mail, from the folder that has got the least far back.
    fn older(&mut self, folders: &mut Vec<Folder>) -> Result<(), Error> {
        let mut taken = 0;
        while taken < PAGE {
            let waiting = folders.iter().enumerate().filter(|(_, f)| f.low > 1);
            let next = waiting
                .rev()
                .max_by_key(|(_, f)| f.reached.unwrap_or(i64::MAX));
            let Some((i, folder)) = next else {
                break;
            };
            let mut folder = folder.clone();
            match self.page(&mut folder) {
                Ok(count) => {
                    taken += count;
                    folders[i] = folder;
                }
                Err(Error::Failed(_)) => drop(folders.remove(i)),
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// The next older page of a folder; how many messages it had.
    fn page(&mut self, folder: &mut Folder) -> Result<usize, Error> {
        let mut uids = Vec::new();
        let mut from = folder.low;
        let mut window = 10 * PAGE as i64;
        if folder.messages > 0 {
            self.session.select(&folder.path, false)?;
            // Most folders have large gaps, but nobody needs all UIDs of a huge one each time.
            while uids.len() < PAGE && from > 1 {
                let to = from - 1;
                from = (folder.low - window).max(1);
                window *= 20;
                uids.extend(self.session.search(from, Some(to), " NOT DELETED")?);
            }
        }
        uids.sort_unstable_by(|a, b| b.cmp(a));
        uids.dedup();
        let all = uids.len() <= PAGE && (from == 1 || folder.messages == 0);
        uids.truncate(PAGE);
        if !uids.is_empty() {
            let oldest = self.take(folder, &uids, true)?;
            folder.reached = oldest.or(folder.reached);
        }
        let lowest = uids.last().map_or(from, |uid| i64::from(*uid));
        folder.low = if all { 1 } else { lowest };
        self.store.save_folder(folder)?;
        Ok(uids.len())
    }
}

/// UID, flags and whether it is marked for removal.
fn flags_of(message: &[Value]) -> Option<(u32, i64, bool)> {
    let uid = u32::try_from(field(message, "UID")?.number()?).ok()?;
    let (mut bits, mut deleted) = (0, false);
    for flag in field(message, "FLAGS")?
        .list()
        .iter()
        .filter_map(Value::text)
    {
        match flag.to_ascii_lowercase().as_str() {
            "\\seen" => bits |= SEEN,
            "\\flagged" => bits |= FLAGGED,
            "\\answered" => bits |= ANSWERED,
            "\\draft" => bits |= DRAFT,
            "\\deleted" => deleted = true,
            _ => {}
        }
    }
    Some((uid, bits, deleted))
}

/// Everything about these messages of the open folder.
pub fn fetch(session: &mut Session, uids: &[u32]) -> Result<Vec<Details>, Error> {
    if uids.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = format!("UID FLAGS INTERNALDATE RFC822.SIZE BODYSTRUCTURE {HEADERS}");
    let previews = session.can("PREVIEW");
    if previews {
        items.push_str(" PREVIEW");
    }
    if session.gmail() {
        items.push_str(" X-GM-MSGID X-GM-THRID");
    } else if session.can("OBJECTID") {
        items.push_str(" EMAILID THREADID");
    }
    let set = parse::set(uids.iter().copied());
    let answer = session.command(&format!("UID FETCH {set} ({items})"))?;
    let mut details = Vec::new();
    let mut texts: HashMap<String, Vec<(u32, Part)>> = HashMap::new();
    for message in answer.messages() {
        let Some((one, text)) = read(message) else {
            continue;
        };
        if let Some(text) = text.filter(|_| !previews && one.found.date > now() - PREVIEWS) {
            let same = texts.entry(text.number.clone()).or_default();
            same.push((one.found.uid, text));
        }
        details.push(one);
    }
    // The texts that are the same part of their messages come with one command.
    let texts: Vec<_> = texts.into_iter().collect();
    let commands: Vec<_> = texts
        .iter()
        .map(|(number, messages)| {
            let set = parse::set(messages.iter().map(|(uid, _)| *uid));
            format!("UID FETCH {set} (UID BODY.PEEK[{number}]<0.{PREVIEW_BYTES}>)")
        })
        .collect();
    if commands.is_empty() {
        return Ok(details);
    }
    for (answer, (_, parts)) in session.commands(&commands)?.into_iter().zip(&texts) {
        // A preview is a nicety.
        let Ok(answer) = answer else { continue };
        for message in answer.messages() {
            let uid = field(message, "UID").and_then(Value::number);
            let part = parts.iter().find(|(u, _)| Some(u64::from(*u)) == uid);
            let of = details
                .iter_mut()
                .find(|d| Some(u64::from(d.found.uid)) == uid);
            let bytes = field(message, "BODY[").and_then(Value::bytes);
            if let (Some((_, part)), Some(of), Some(bytes)) = (part, of, bytes) {
                of.preview = preview(&crate::read::text(part, bytes), &part.media_type);
            }
        }
    }
    Ok(details)
}

/// The beginning of a text in one line.
fn preview(text: &str, media_type: &str) -> String {
    let text = if media_type == "text/html" {
        // The part is cut off, perhaps inside a tag.
        let whole = text.rfind('<').filter(|open| !text[*open..].contains('>'));
        mail_parser::decoders::html::html_to_text(&text[..whole.unwrap_or(text.len())])
    } else {
        text.to_owned()
    };
    let visible = |c: &char| {
        !matches!(
            c,
            '\u{200b}'..='\u{200f}' | '\u{34f}' | '\u{feff}' | '\u{ad}'
        )
    };
    let text: String = text.chars().filter(visible).collect();
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    words.chars().take(PREVIEW_CHARS).collect()
}

/// A message of a `FETCH` answer, and the part to take its preview from.
fn read(message: &[Value]) -> Option<(Details, Option<Part>)> {
    let (uid, flags, deleted) = flags_of(message)?;
    let headers = field(message, "BODY[").and_then(Value::bytes)?;
    let headers = MessageParser::default().parse_headers(headers);
    let mut found = Found {
        uid,
        flags,
        deleted,
        date: field(message, "INTERNALDATE")
            .and_then(Value::text)
            .and_then(|date| parse::internal_date(&date))
            .unwrap_or(0),
        size: field(message, "RFC822.SIZE")
            .and_then(Value::number)
            .unwrap_or(0) as i64,
        ..Found::default()
    };
    let id = |name| match field(message, name)? {
        Value::List(list) => list.first()?.text(),
        value => value.text(),
    };
    found.server = id("X-GM-MSGID").or_else(|| id("EMAILID"));
    found.thread = id("X-GM-THRID").or_else(|| id("THREADID"));
    let structure = field(message, "BODYSTRUCTURE").map(Part::parse);
    let contents = structure.map(Part::contents).unwrap_or_default();
    let mut details = Details {
        found,
        from: Vec::new(),
        to: Vec::new(),
        subject: String::new(),
        preview: field(message, "PREVIEW")
            .and_then(Value::text)
            .map(|text| preview(&text, "text/plain"))
            .unwrap_or_default(),
        has_attachment: contents.has_attachment(),
    };
    if let Some(headers) = headers {
        details.from = addresses(headers.from());
        details.to = addresses(headers.to());
        details.subject = headers.subject().unwrap_or_default().to_owned();
        details.found.mid = headers.message_id().map_or(0, hash);
        let mut related = ids(headers.references());
        related.extend(ids(headers.in_reply_to()));
        details.found.references = related.iter().map(|id| hash(id)).collect();
    }
    Some((details, contents.text.into_iter().next()))
}

pub fn ids(list: Option<mail_parser::TextList>) -> Vec<String> {
    let ids = list.iter().flat_map(|list| list.iter());
    ids.map(str::to_owned).collect()
}

pub fn addresses(list: Option<mail_parser::AddressList>) -> Vec<Address> {
    list.iter()
        .flat_map(|list| list.mailboxes())
        .filter_map(|mailbox| {
            Some(Address {
                name: mailbox.name().map(str::to_owned),
                email: mailbox.address()?.to_owned(),
            })
        })
        .collect()
}

/// These emails as the core shows them, in this order.
fn emails(
    store: &Store,
    session: &mut Session,
    ids: &[i64],
    mut cache: HashMap<(i64, u32), Details>,
) -> Result<Vec<Email>, Error> {
    let rows = store.emails(ids)?;
    let places = store.places(ids)?;
    let mut missing: HashMap<&str, (i64, Vec<u32>)> = HashMap::new();
    for places in places.values() {
        let cached = places
            .iter()
            .any(|p| cache.contains_key(&(p.folder, p.uid)));
        if let (false, Some(place)) = (cached, places.first()) {
            let folder = missing
                .entry(&place.path)
                .or_insert((place.folder, Vec::new()));
            folder.1.push(place.uid);
        }
    }
    for (path, (folder, uids)) in missing {
        session.select(path, false)?;
        let details = fetch(session, &uids)?;
        cache.extend(details.into_iter().map(|d| ((folder, d.found.uid), d)));
    }
    let mut out = HashMap::new();
    for (id, thread, flags, date, size) in rows {
        let places: &[Place] = places.get(&id).map_or(&[], |p| p);
        // One that went away since then is told in the next round.
        let details = places.iter().find_map(|p| cache.get(&(p.folder, p.uid)));
        let Some(details) = details else { continue };
        let mut mailboxes: Vec<_> = places.iter().map(|p| p.folder.to_string()).collect();
        mailboxes.dedup();
        let email = Email {
            id: id.to_string(),
            thread,
            mailboxes,
            flags: Flags {
                seen: flags & SEEN != 0,
                flagged: flags & FLAGGED != 0,
                answered: flags & ANSWERED != 0,
                draft: flags & DRAFT != 0,
            },
            from: details.from.clone(),
            to: details.to.clone(),
            subject: details.subject.clone(),
            received_at: date,
            preview: details.preview.clone(),
            size: size.max(0) as u64,
            has_attachment: details.has_attachment,
        };
        out.insert(id, email);
    }
    Ok(ids.iter().filter_map(|id| out.remove(id)).collect())
}

/// Where a word is looked for.
#[derive(Clone, Copy)]
pub enum Key {
    Text,
    From,
    To,
    Subject,
}

/// What a search asks for.
#[derive(Default)]
pub struct Wanted {
    pub words: Vec<(Key, String)>,
    pub folder: Option<String>,
    pub since: Option<i64>,
    pub before: Option<i64>,
    pub has_attachment: bool,
}

impl From<Query> for Wanted {
    fn from(query: Query) -> Self {
        let keyed = |key, words: Vec<String>| words.into_iter().map(move |w| (key, w));
        Self {
            words: keyed(Key::Text, query.words)
                .chain(keyed(Key::From, query.from))
                .chain(keyed(Key::To, query.to))
                .chain(keyed(Key::Subject, query.subject))
                .collect(),
            folder: query.mailbox,
            since: query.since,
            before: query.before,
            has_attachment: query.has_attachment,
        }
    }
}

impl Wanted {
    /// The criteria of a `SEARCH`, each with a space before it. IMAP compares days only, in a
    /// zone of the server's choice, so a day more is asked for on both sides.
    fn criteria(&self, literals: bool) -> String {
        let mut all = String::new();
        for (key, word) in &self.words {
            // A literal is the right way for other than ASCII, if it needs no round trip.
            let word = if !word.is_ascii() && literals {
                format!("{{{}+}}\r\n{word}", word.len())
            } else {
                quote(word)
            };
            all.push_str(&match key {
                Key::Text => format!(" TEXT {word}"),
                Key::From => format!(" FROM {word}"),
                Key::To => format!(" OR TO {word} CC {word}"),
                Key::Subject => format!(" SUBJECT {word}"),
            });
        }
        let day = |ms: i64, days: i64| {
            let at = ms.saturating_add(days * 86_400_000);
            let at = occur::jiff::Timestamp::from_millisecond(at).ok()?;
            Some(at.strftime("%-d-%b-%Y").to_string())
        };
        if let Some(day) = self.since.and_then(|ms| day(ms, -1)) {
            all.push_str(&format!(" SINCE {day}"));
        }
        if let Some(day) = self.before.and_then(|ms| day(ms, 2)) {
            all.push_str(&format!(" BEFORE {day}"));
        }
        all
    }
}

pub fn search(account: &Account, wanted: &Wanted, limit: u32) -> Result<Vec<Email>, Error> {
    let store = Store::open(account)?;
    let mut session = Session::open()?;
    let listed = folders::list(&mut session)?;
    let known = store.folders()?;
    // Gmail has everything but spam and trash in one folder, and a quicker search.
    let everything = |f: &&folders::Folder| !session.gmail() || f.role == Some(Role::Archive);
    let folders: Vec<_> = listed
        .iter()
        .filter(|f| f.status.as_ref().is_some_and(|s| s.messages > 0))
        .filter(|f| wanted.folder.is_some() || everything(f))
        .filter_map(|f| known.iter().find(|k| k.path == f.path))
        .filter(|k| (wanted.folder.as_ref()).is_none_or(|id| *id == k.id.to_string()))
        .collect();
    let criteria = wanted.criteria(session.can("LITERAL+") || session.can("LITERAL-"));
    let commands: Vec<_> = folders
        .iter()
        .flat_map(|f| {
            [
                format!("EXAMINE {}", quote(&f.path)),
                format!("UID SEARCH CHARSET UTF-8 NOT DELETED{criteria}"),
            ]
        })
        .collect();
    session.deselect();
    let mut answers = Vec::new();
    for commands in commands.chunks(20) {
        answers.extend(session.commands(commands)?);
    }
    // IMAP has no search for attachments, and servers differ on `HEADER Content-Type`.
    // ponytail: looks at ten times as many emails instead; page through them if too few are found.
    let limit = limit as usize * if wanted.has_attachment { 10 } else { 1 };
    let mut cache = HashMap::new();
    let mut ids = Vec::new();
    for (folder, answers) in folders.iter().zip(answers.chunks(2)) {
        let Some(Ok(answer)) = answers.get(1) else {
            continue;
        };
        let mut uids = answer.found();
        uids.sort_unstable_by(|a, b| b.cmp(a));
        uids.truncate(limit);
        // Older mail may not be taken in yet.
        let taken: HashSet<_> = {
            let gone = store.absent(folder.id, &uids)?;
            uids.iter().copied().filter(|u| !gone.contains(u)).collect()
        };
        let unknown: Vec<_> = uids
            .iter()
            .copied()
            .filter(|u| !taken.contains(u))
            .collect();
        if !unknown.is_empty() {
            session.select(&folder.path, false)?;
            let details = fetch(&mut session, &unknown)?;
            let found: Vec<_> = details.iter().map(|d| d.found.clone()).collect();
            store.add(folder.id, &found, true)?;
            cache.extend(details.into_iter().map(|d| ((folder.id, d.found.uid), d)));
        }
        ids.extend(store.at(folder.id, &uids)?);
    }
    ids.sort_unstable();
    ids.dedup();
    let mut rows = store.emails(&ids)?;
    rows.sort_by_key(|(_, _, _, date, _)| -date);
    let newest: Vec<_> = rows.iter().take(limit).map(|row| row.0).collect();
    let mut found = emails(&store, &mut session, &newest, cache)?;
    if wanted.has_attachment {
        found.retain(|email| email.has_attachment);
        found.truncate(limit / 10);
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_query_becomes_search_criteria() {
        let wanted = Wanted {
            words: vec![
                (Key::Text, "budget".to_owned()),
                (Key::From, "J\u{fc}rgen".to_owned()),
                (Key::To, "a \"b\"".to_owned()),
            ],
            since: Some(1_790_812_800_000),
            before: Some(1_793_491_200_000),
            ..Wanted::default()
        };
        assert_eq!(
            wanted.criteria(true),
            " TEXT \"budget\" FROM {7+}\r\nJ\u{fc}rgen OR TO \"a \\\"b\\\"\" CC \"a \\\"b\\\"\" \
             SINCE 30-Sep-2026 BEFORE 3-Nov-2026"
        );
    }

    #[test]
    fn a_state_only_counts_for_the_database_it_is_from() {
        let cursor = Cursor::parse(Some("ab:7:-3"), "ab").unwrap();
        assert_eq!((cursor.news, cursor.older), (7, -3));
        assert!(Cursor::parse(Some("ab:7:-3"), "cd").is_none());
        assert!(Cursor::parse(Some("nonsense"), "ab").is_none());
        assert!(Cursor::parse(None, "ab").is_none());
    }

    #[test]
    fn reads_a_message_for_the_list() {
        let headers = "From: =?utf-8?q?J=C3=BCrgen?= <j@example.com>\r\nTo: a@example.com, B <b@example.com>\r\n\
            Subject: Hello\r\nMessage-ID: <2@x>\r\nReferences: <0@x>\r\n <1@x>\r\nIn-Reply-To: <1@x>\r\n\r\n";
        let answer = format!(
            "3 FETCH (UID 9 FLAGS (\\Seen \\Flagged) INTERNALDATE \" 1-Jan-1970 00:00:01 +0000\" \
             RFC822.SIZE 1234 EMAILID (M1) THREADID NIL BODYSTRUCTURE (\"TEXT\" \"PLAIN\" NIL NIL NIL \
             \"7BIT\" 3 1) BODY[HEADER.FIELDS (FROM TO)] {{{}}}\r\n{headers})",
            headers.len()
        );
        let values = parse::values(answer.as_bytes());

        let (details, text) = read(values[2].list()).unwrap();

        assert_eq!(details.from[0].name.as_deref(), Some("Jürgen"));
        assert_eq!(details.to.len(), 2);
        assert_eq!(details.subject, "Hello");
        let found = details.found;
        assert_eq!(
            (found.uid, found.flags, found.date),
            (9, SEEN | FLAGGED, 1000)
        );
        assert_eq!(found.mid, hash("2@x"));
        assert_eq!(found.references[..2], [hash("0@x"), hash("1@x")]);
        assert_eq!(found.server.as_deref(), Some("M1"));
        assert_eq!(found.thread, None);
        assert_eq!(text.unwrap().number, "1");
    }

    #[test]
    fn a_preview_is_one_line_without_markup() {
        assert_eq!(preview("  a\r\n\r\n b\u{200b} ", "text/plain"), "a b");
        assert_eq!(
            preview("<p>Hello <b>you</b></p><a href=\"htt", "text/html"),
            "Hello you"
        );
    }
}
