//! Invitations to meetings: found in a message, answered by mail (RFC 6047), and kept in the
//! calendar over CalDAV, which takes iCalendar objects as they are.

use crate::content::Block;
use crate::dav::{self, Kind};
use crate::exports::dockpost::provider::calendar_files as objects;
use crate::exports::dockpost::provider::mail_answers::{self as answers, Answer};
use crate::exports::dockpost::provider::mail_invitations::{self as invitations, Invitation};
use crate::exports::dockpost::provider::mail_meetings as meetings;
use crate::exports::dockpost::provider::mail_store::{Account, Error, Outgoing};
use crate::send::{self, Message};
use crate::{Imap, ical, read, served};

impl invitations::Guest for Imap {
    fn find(account: Account, email: String) -> Result<Option<Invitation>, Error> {
        Ok(read::calendar(&account, &email)?.map(|data| Invitation {
            data,
            aliases: Vec::new(),
            served: None,
        }))
    }
}

impl answers::Guest for Imap {
    fn send(
        account: Account,
        _email: String,
        _answer: Answer,
        message: Outgoing,
        reply: String,
    ) -> Result<(), Error> {
        let mut message = Message::new(&account, &message, None, &[])?;
        message.calendar = Some(&reply);
        send::submit(&message)
    }
}

impl meetings::Guest for Imap {
    fn send(account: Account, message: Outgoing, calendar: String) -> Result<(), Error> {
        let mut message = Message::new(&account, &message, None, &[])?;
        message.calendar = Some(&calendar);
        send::submit(&message)
    }
}

/// The object with this UID: its address, its text and its ETag.
fn held(uid: &str) -> Result<Option<(String, String, Option<String>)>, Error> {
    for collection in served(Kind::Calendars)? {
        if collection.read_only || !collection.takes("VEVENT") {
            continue;
        }
        // The filter finds parts of a UID as well, and some servers find everything.
        let found = dav::with_uid(&collection, uid)?;
        if let Some((href, _)) = found.into_iter().find(|(_, data)| has_uid(data, uid)) {
            return Ok(dav::get(&href)?.map(|(data, etag)| (href, data, etag)));
        }
    }
    Ok(None)
}

fn has_uid(data: &str, uid: &str) -> bool {
    Block::parse(data).is_some_and(|file| file.blocks("VEVENT").any(|e| e.text("UID") == uid))
}

impl objects::Guest for Imap {
    fn get(_: Account, uid: String) -> Result<Option<String>, Error> {
        Ok(held(&uid)?.map(|(_, data, _)| data))
    }

    fn put(_: Account, calendar: String, uid: String, data: String) -> Result<(), Error> {
        // A UID from elsewhere may hold anything, so the address has a name of our own.
        let create = |collection: &str, data| {
            dav::create(Kind::Calendars, collection, &ical::uid(), data).map(drop)
        };
        let Some((href, _, etag)) = held(&uid)? else {
            return create(&calendar, data);
        };
        // A server that took the invitation in by itself does not let go of answering it
        // (RFC 6638, section 3.2.4.3): a copy of our own takes its place.
        if dav::put_unless_kept(&href, data.clone(), etag.as_deref())? {
            return Ok(());
        }
        dav::delete_quietly(&href)?;
        create(href.rsplit_once('/').map_or("", |(folder, _)| folder), data)
    }

    fn remove(_: Account, uid: String) -> Result<(), Error> {
        match held(&uid)? {
            Some((href, ..)) => dav::delete_quietly(&href),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_uid_is_the_whole_one() {
        let data = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:meeting-1\r\n 23\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        assert!(has_uid(data, "meeting-123") && !has_uid(data, "meeting-1"));
    }
}
