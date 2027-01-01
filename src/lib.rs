//! Dockpost's provider for mail over IMAP and SMTP, and for calendars, tasks and contacts over
//! CalDAV and CardDAV: a WebAssembly component (`wasm32-wasip2`) that the core runs in its add-on
//! host. The core connects to the account's servers and signs in; the provider speaks the
//! protocols from there and never sees a password.

use std::cell::RefCell;
use std::time::Instant;

wit_bindgen::generate!({
    inline: "
        package dockpost:imap;
        world imap {
            include dockpost:provider/mail-html-provider@1.15.0;
            export dockpost:provider/mail-attachments@1.15.0;
            export dockpost:provider/mail-attachment-data@1.15.0;
            export dockpost:provider/mail-files@1.15.0;
            export dockpost:provider/mail-recipients@1.15.0;
            export dockpost:provider/mail-headers@1.15.0;
            export dockpost:provider/mail-bodies@1.15.0;
            export dockpost:provider/mail-search@1.15.0;
            export dockpost:provider/mail-embedded@1.15.0;
            export dockpost:provider/mail-folders@1.15.0;
            export dockpost:provider/mail-watch@1.15.0;
            export dockpost:provider/mail-headers-many@1.15.0;
            export dockpost:provider/calendar-store@1.15.0;
            export dockpost:provider/calendar-reminders@1.15.0;
            export dockpost:provider/tasks-store@1.15.0;
            export dockpost:provider/contacts-store@1.15.0;
            export dockpost:provider/mail-find@1.15.0;
            export dockpost:provider/mail-source@1.15.0;
            export dockpost:provider/mail-invitations@1.15.0;
            export dockpost:provider/mail-answers@1.15.0;
            export dockpost:provider/calendar-files@1.15.0;
            export dockpost:provider/calendar-guests@1.15.0;
            export dockpost:provider/mail-meetings@1.15.0;
            import dockpost:provider/http@1.15.0;
            import dockpost:provider/servers@1.15.0;
        }
    ",
    path: "wit",
    world: "dockpost:imap/imap",
    generate_all,
});

mod calendar;
mod contacts;
mod content;
mod dav;
mod folders;
mod guests;
mod ical;
mod invitations;
mod parse;
mod read;
mod send;
mod session;
mod store;
mod sync;
mod tasks;

use dav::Kind;
use dockpost::provider::connections;
use exports::dockpost::provider::account::{self, SignedIn};
use exports::dockpost::provider::mail_attachment_data as data;
use exports::dockpost::provider::mail_attachments::{self as attachments, Attachment};
use exports::dockpost::provider::mail_embedded::{self as embedded, Image};
use exports::dockpost::provider::mail_files as files;
use exports::dockpost::provider::mail_recipients::{self as recipients, Addressees};
use exports::dockpost::provider::mail_store::{
    self as mail, Account, Changes, Email, EmailUpdate, Error, MessageBody, Outgoing, Role, States,
};
use exports::dockpost::provider::mail_watch::{self as watch, News};
use exports::dockpost::provider::{
    mail_bodies, mail_find, mail_folders, mail_headers, mail_headers_many, mail_html, mail_search,
    mail_source,
};
use send::Message;
use session::Session;
use store::{FLAGGED, Place, SEEN, Store};

struct Imap;

export!(Imap);

fn broken(error: connections::Error) -> Error {
    match error {
        connections::Error::Unauthorized => Error::Unauthorized,
        connections::Error::NotPermitted(reason) => Error::NotPermitted(reason),
        connections::Error::Failed(reason) => Error::Unreachable(reason),
    }
}

fn unreachable(reason: &str) -> Error {
    Error::Unreachable(reason.to_owned())
}

/// What the account has of this kind; nothing if it has no server for it.
fn served(kind: Kind) -> Result<Vec<dav::Collection>, Error> {
    match dockpost::provider::servers::url(kind.service()) {
        Some(_) => dav::collections(kind),
        None => Ok(Vec::new()),
    }
}

impl account::Guest for Imap {
    fn sign_in(server: String) -> Result<SignedIn, account::Error> {
        let error = |error| match error {
            Error::Unauthorized => account::Error::Unauthorized,
            Error::NotPermitted(reason) => account::Error::NotPermitted(reason),
            Error::Unreachable(reason) => account::Error::Unreachable(reason),
            Error::Failed(reason) => account::Error::Failed(reason),
        };
        let mut contracts = Vec::new();
        if server.starts_with("imap") {
            Session::open().map_err(error)?;
            // An account that cannot send is better noticed now than with the first message.
            connections::open("smtp").map_err(broken).map_err(error)?;
            contracts.push("mail.store");
        }
        // These may be refused where mail works; the core tells the user what is missing.
        let mut refused = None;
        match served(Kind::Calendars) {
            Ok(calendars) => {
                let has = |component| calendars.iter().any(|c| c.takes(component));
                contracts.extend(has("VEVENT").then_some("calendar.store"));
                contracts.extend(has("VTODO").then_some("tasks.store"));
            }
            Err(reason) => refused = Some(reason),
        }
        match served(Kind::Contacts) {
            Ok(books) => contracts.extend((!books.is_empty()).then_some("contacts.store")),
            Err(reason) => refused = refused.or(Some(reason)),
        }
        if contracts.is_empty() {
            let nothing = || Error::Failed("the server has nothing for Dockpost".to_owned());
            return Err(error(refused.unwrap_or_else(nothing)));
        }
        let address = connections::address();
        Ok(SignedIn {
            remote_id: address.clone(),
            name: address,
            server,
            contracts: contracts.into_iter().map(str::to_owned).collect(),
        })
    }
}

impl mail::Guest for Imap {
    fn sync(account: Account, states: States) -> Result<Changes, Error> {
        sync::sync(&account, &states)
    }

    fn body(account: Account, email: String) -> Result<Option<MessageBody>, Error> {
        let bodies = read::bodies(&account, &[email])?;
        Ok(bodies.into_iter().next().map(|(_, body)| body))
    }

    fn update(account: Account, email: String, update: EmailUpdate) -> Result<(), Error> {
        let store = Store::open(&account)?;
        let id = email.parse::<i64>().unwrap_or_default();
        let places = store.places(&[id])?.remove(&id).unwrap_or_default();
        if places.is_empty() {
            return Err(Error::Failed("the email is no longer there".to_owned()));
        }
        let mut session = Session::open()?;
        let (mut set, mut clear) = (0, 0);
        for (bit, value) in [(SEEN, update.seen), (FLAGGED, update.flagged)] {
            match value {
                Some(true) => set |= bit,
                Some(false) => clear |= bit,
                None => {}
            }
        }
        if set | clear != 0 {
            send::flag(&store, &mut session, &email, set, clear)?;
        }
        match update.mailboxes {
            Some(mailboxes) => relocate(&store, &mut session, id, places, &mailboxes),
            None => Ok(()),
        }
    }

    fn save_draft(account: Account, message: Outgoing) -> Result<String, Error> {
        send::save_draft(&Message::new(&account, &message, None, &[])?)
    }

    fn submit(account: Account, message: Outgoing) -> Result<(), Error> {
        send::submit(&Message::new(&account, &message, None, &[])?)
    }

    fn remove(account: Account, email: String) -> Result<(), Error> {
        let store = Store::open(&account)?;
        if read::place(&store, &email)?.is_none() {
            return Ok(());
        }
        send::remove(&store, &mut Session::open()?, &email)
    }

    fn push_url(_: Account) -> Result<Option<String>, Error> {
        Ok(None)
    }

    fn is_change(_: Account, _: String, _: String) -> bool {
        false
    }
}

/// Puts an email into exactly these folders.
fn relocate(
    store: &Store,
    session: &mut Session,
    email: i64,
    mut from: Vec<Place>,
    mailboxes: &[String],
) -> Result<(), Error> {
    let folders = store.folders()?;
    let mut to = Vec::new();
    for id in mailboxes {
        let folder = folders.iter().find(|f| f.id.to_string() == *id);
        let gone = || Error::Failed("the folder is no longer there".to_owned());
        to.push(folder.ok_or_else(gone)?);
    }
    if to.is_empty() {
        return Err(Error::Failed("an email has to be in a folder".to_owned()));
    }
    if session.gmail() {
        // Everything stays in the archive of Gmail until it is in the trash or among the spam,
        // and going there takes it out of all other folders.
        let listed = folders::list(session)?;
        let role = |path: &str| listed.iter().find(|f| f.path == path).and_then(|f| f.role);
        let ends = |path: &str| matches!(role(path), Some(Role::Trash | Role::Junk));
        if !to.iter().any(|f| ends(&f.path)) && from.len() > 1 {
            from.retain(|p| role(&p.path) != Some(Role::Archive));
        }
    }
    to.retain(|f| {
        let there = from.iter().position(|p| p.folder == f.id);
        there.map(|i| from.remove(i)).is_none()
    });

    // `from` is now what it leaves, `to` what it enters.
    let mut entered = Vec::new();
    let last = to.pop();
    let everywhere = store.places(&[email])?.remove(&email).unwrap_or_default();
    let source = from.first().or(everywhere.first()).cloned();
    let Some(source) = source else {
        return Ok(());
    };
    for folder in &to {
        session.select(&source.path, false)?;
        let new = session.copy_to(&[source.uid], &folder.path)?;
        entered.extend(new.first().map(|(_, uid)| (folder.id, *uid)));
    }
    if let Some(folder) = last {
        let new = if from.is_empty() {
            session.select(&source.path, false)?;
            session.copy_to(&[source.uid], &folder.path)?
        } else {
            session.select(&source.path, true)?;
            session.move_to(&[source.uid], &folder.path)?
        };
        entered.extend(new.first().map(|(_, uid)| (folder.id, *uid)));
    }
    let moved = usize::from(last.is_some());
    for place in from.iter().skip(moved) {
        session.select(&place.path, true)?;
        session.expunge(&[place.uid])?;
    }
    store.moved(email, &from, &entered)
}

impl mail_html::Guest for Imap {
    fn save_draft(account: Account, message: Outgoing, html: String) -> Result<String, Error> {
        send::save_draft(&Message::new(&account, &message, Some(&html), &[])?)
    }

    fn submit(account: Account, message: Outgoing, html: String) -> Result<(), Error> {
        send::submit(&Message::new(&account, &message, Some(&html), &[])?)
    }
}

impl files::Guest for Imap {
    /// The core writes the files into the connections itself, so one call does it all.
    fn submit(
        account: Account,
        message: Outgoing,
        html: Option<String>,
        files: Vec<files::File>,
        _: Option<files::Answer>,
    ) -> Result<files::Step, Error> {
        send::submit(&Message::new(&account, &message, html.as_deref(), &files)?)?;
        Ok(files::Step::Sent)
    }
}

impl mail_bodies::Guest for Imap {
    fn bodies(account: Account, emails: Vec<String>) -> Result<Vec<(String, MessageBody)>, Error> {
        read::bodies(&account, &emails)
    }
}

impl attachments::Guest for Imap {
    fn attachments(account: Account, email: String) -> Result<Vec<Attachment>, Error> {
        read::attachments(&account, &email)
    }
}

impl embedded::Guest for Imap {
    fn images(account: Account, email: String) -> Result<Vec<Image>, Error> {
        read::images(&account, &email)
    }
}

impl data::Guest for Imap {
    type Reader = read::Reader;

    fn open(account: Account, email: String, attachment: String) -> Result<data::Reader, Error> {
        read::open(&account, &email, &attachment).map(data::Reader::new)
    }
}

impl data::GuestReader for read::Reader {
    fn next(&self) -> Result<Vec<u8>, Error> {
        self.next()
    }
}

impl recipients::Guest for Imap {
    fn recipients(account: Account, email: String) -> Result<Option<Addressees>, Error> {
        let names = ["To", "Cc", "Bcc", "Reply-To"];
        read::parsed_headers(&account, &email, &names, |headers| Addressees {
            to: sync::addresses(headers.to()),
            cc: sync::addresses(headers.cc()),
            bcc: sync::addresses(headers.bcc()),
            reply_to: sync::addresses(headers.reply_to()),
        })
    }
}

impl mail_headers::Guest for Imap {
    fn headers(
        account: Account,
        email: String,
        names: Vec<String>,
    ) -> Result<Vec<(String, String)>, Error> {
        read::headers(&account, &email, &names)
    }
}

impl mail_headers_many::Guest for Imap {
    fn headers(
        account: Account,
        emails: Vec<String>,
        names: Vec<String>,
    ) -> Result<Vec<(String, Vec<(String, String)>)>, Error> {
        read::headers_many(&account, &emails, &names)
    }
}

impl mail_search::Guest for Imap {
    fn search(account: Account, words: Vec<String>, limit: u32) -> Result<Vec<Email>, Error> {
        let words = words.iter().map(|w| (sync::Key::Text, w.clone())).collect();
        let query = sync::Wanted {
            words,
            ..sync::Wanted::default()
        };
        sync::search(&account, &query, limit)
    }
}

impl mail_find::Guest for Imap {
    fn find(account: Account, query: mail_find::Query, limit: u32) -> Result<Vec<Email>, Error> {
        sync::search(&account, &sync::Wanted::from(query), limit)
    }
}

impl mail_source::Guest for Imap {
    fn source(account: Account, email: String) -> Result<Option<mail_source::Location>, Error> {
        Ok(read::whole(&account, &email)?.map(mail_source::Location::Data))
    }
}

impl mail_folders::Guest for Imap {
    fn create(account: Account, name: String, parent: Option<String>) -> Result<String, Error> {
        folders::create(&Store::open(&account)?, &name, parent.as_deref())
    }

    fn rename(account: Account, mailbox: String, name: String) -> Result<(), Error> {
        folders::rename(&Store::open(&account)?, &mailbox, &name)
    }

    fn reparent(
        account: Account,
        mailbox: String,
        parent: Option<String>,
    ) -> Result<String, Error> {
        folders::reparent(&Store::open(&account)?, &mailbox, parent.as_deref())
    }

    fn remove(account: Account, mailbox: String) -> Result<(), Error> {
        folders::remove(&Store::open(&account)?, &mailbox)
    }
}

thread_local! {
    /// The connection that listens, and since when; kept between calls.
    static LISTENING: RefCell<Option<(Session, Instant)>> = const { RefCell::new(None) };
}

/// Servers may hang up after 29 minutes, and routers forget quiet connections long before.
const LISTEN_MILLIS: u128 = 10 * 60_000;

impl watch::Guest for Imap {
    fn wait(_: Account) -> Result<News, Error> {
        LISTENING.with_borrow_mut(|kept| {
            let Some((mut session, mut since)) = kept.take() else {
                let mut session = Session::open()?;
                if !session.can("IDLE") {
                    return Ok(News::Unsupported);
                }
                session.select("INBOX", false)?;
                session.idle()?;
                *kept = Some((session, Instant::now()));
                return Ok(News::Listening);
            };
            let mut news = News::Nothing;
            loop {
                let left = LISTEN_MILLIS.saturating_sub(since.elapsed().as_millis());
                let line = match left {
                    0 => None,
                    _ => session.line(left as u32)?,
                };
                match line {
                    // Some servers say now and then that they are still there.
                    Some(line) if line.starts_with(b"* OK") => continue,
                    Some(line) if line.starts_with(b"* BYE") => {
                        return Err(unreachable("the server ended the connection"));
                    }
                    Some(_) => news = News::Changed,
                    None => {
                        let before = !session.end_idle()?.data.is_empty();
                        if session.idle()? || before {
                            news = News::Changed;
                        }
                        since = Instant::now();
                    }
                }
                break;
            }
            *kept = Some((session, since));
            Ok(news)
        })
    }
}
