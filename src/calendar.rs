//! Calendars over CalDAV. The provider expands each series within the window itself, as servers that
//! do it leave out the zone and the rule: an occurrence's ID is its file's address and when the
//! series would have it, such as `https://…/1.ics#1798711671`.

use crate::Error;
use crate::content::{Block, Item, Property};
use crate::dav::{self, Kind, Object};
use crate::exports::dockpost::provider::calendar_guests::{self as gst, Invited, Meeting, Synced};
use crate::exports::dockpost::provider::calendar_reminders::{self as rem, Reminders};
use crate::exports::dockpost::provider::calendar_store::{
    self as cal, Account, Changes, Details, Scope,
};
use crate::guests;
use crate::ical::{self, Moment, Zone};

const DAY: i64 = 86_400;

impl cal::Guest for crate::Imap {
    fn sync(account: Account, state: Option<String>, window: cal::Span) -> Result<Changes, Error> {
        <Self as rem::Guest>::sync(account, state, window).map(|synced| synced.changes)
    }

    fn create(account: Account, details: Details) -> Result<String, Error> {
        <Self as rem::Guest>::create(account, details, None)
    }

    fn update(
        account: Account,
        event: String,
        details: Details,
        scope: Scope,
    ) -> Result<(), Error> {
        <Self as rem::Guest>::update(account, event, details, None, scope)
    }

    fn remove(_: Account, event: String, scope: Scope) -> Result<(), Error> {
        let (href, key) = split(&event);
        let (Some(key), Scope::Occurrence) = (key, scope) else {
            return dav::delete(href);
        };
        let Some((data, etag)) = dav::get(href)? else {
            return Ok(());
        };
        let mut file = parse(&data)?;
        if exclude(&mut file, key) {
            dav::put(Kind::Calendars, href, file.write(), etag.as_deref())
        } else {
            dav::delete(href)
        }
    }
}

impl rem::Guest for crate::Imap {
    fn sync(
        account: Account,
        state: Option<String>,
        window: cal::Span,
    ) -> Result<rem::Synced, Error> {
        let synced = <Self as gst::Guest>::sync(account, state, window)?;
        Ok(rem::Synced {
            changes: synced.changes,
            reminders: synced.reminders,
        })
    }

    fn create(
        account: Account,
        details: Details,
        reminders: Option<Vec<u32>>,
    ) -> Result<String, Error> {
        <Self as gst::Guest>::create(account, details, reminders, None)
    }

    fn update(
        account: Account,
        event: String,
        details: Details,
        reminders: Option<Vec<u32>>,
        scope: Scope,
    ) -> Result<(), Error> {
        <Self as gst::Guest>::update(account, event, details, reminders, None, scope)
    }
}

/// The prefixes of a state, which say whether the server invites guests. They change when more of
/// an event is read, so that all are read again.
const INVITES: &str = "2i/";
const TELLS_NOBODY: &str = "2n/";

impl gst::Guest for crate::Imap {
    fn sync(account: Account, state: Option<String>, window: cal::Span) -> Result<Synced, Error> {
        let all = dav::collections(Kind::Calendars)?;
        let calendars: Vec<_> = all.iter().filter(|c| c.takes("VEVENT")).collect();
        let default = calendars.iter().position(|c| !c.read_only);
        let calendars = calendars.iter().enumerate().map(|(i, c)| cal::Calendar {
            id: c.href.clone(),
            name: c.name.clone(),
            color: c.color.clone(),
            is_default: Some(i) == default,
            read_only: c.read_only,
        });
        let mut changes = Changes {
            calendars: calendars.collect(),
            events_reset: false,
            events: Vec::new(),
            removed_events: Vec::new(),
            state,
            more: false,
        };
        let (mut reminders, mut meetings) = (Vec::new(), Vec::new());
        let was = changes.state.as_deref().unwrap_or_default();
        let invites = match calendars_at(&changes.calendars) {
            _ if was.starts_with(INVITES) => true,
            _ if was.starts_with(TELLS_NOBODY) => false,
            Some(calendar) => dav::invites(calendar)?,
            None => false,
        };
        match dav::sync(&account, Kind::Calendars, &all, |c| c.takes("VEVENT"))? {
            None => changes.more = true,
            Some(copies) => {
                let prefix = if invites { INVITES } else { TELLS_NOBODY };
                let state = format!("{prefix}{}-{}/{}", window.start, window.end, copies.state);
                if changes.state.as_ref() != Some(&state) {
                    let objects = copies.objects()?;
                    let found = objects
                        .iter()
                        .flat_map(|object| events(object, &window, &account.remote_id));
                    for (event, minutes, meeting) in found {
                        meetings.extend(meeting);
                        reminders.push(Reminders {
                            event: event.id.clone(),
                            minutes,
                        });
                        changes.events.push(event);
                    }
                    changes.events_reset = true;
                    changes.state = Some(state);
                }
            }
        }
        Ok(Synced {
            changes,
            reminders,
            meetings,
            invites,
        })
    }

    fn create(
        _: Account,
        details: Details,
        reminders: Option<Vec<u32>>,
        invited: Option<Invited>,
    ) -> Result<String, Error> {
        let uid = ical::uid();
        let now = ical::now();
        let lines = vec![format!("UID:{uid}"), format!("CREATED:{now}")];
        let mut event = Block::new("VEVENT", lines);
        let (start, end) = times(&details, None)?;
        write(
            &mut event,
            &details,
            &start,
            &end,
            reminders.as_deref(),
            None,
        );
        if let Some(recurrence) = &details.recurrence {
            event.add([rule(recurrence, &start)]);
        }
        let zone = ical::describe(&start.zone, start.key);
        let mut data = ical::file(event, zone);
        if let Some(invited) = invited {
            let mut file = parse(&data)?;
            guests::invite(&mut file, &invited, dav::invites(&details.calendar)?);
            data = file.write();
        }
        dav::create(Kind::Calendars, &details.calendar, &uid, data)
    }

    /// A series keeps its rule unless `details` brings one; moving one of its occurrences
    /// moves every occurrence by as much.
    fn update(
        account: Account,
        event: String,
        details: Details,
        reminders: Option<Vec<u32>>,
        invited: Option<Invited>,
        scope: Scope,
    ) -> Result<(), Error> {
        let (href, key) = split(&event);
        let gone = || Error::Failed("the event is gone".to_owned());
        let (data, etag) = dav::get(href)?.ok_or_else(gone)?;
        let mut file = parse(&data)?;
        let (reminders, own) = (reminders.as_deref(), account.remote_id.as_str());
        match (key, scope) {
            (Some(key), Scope::Occurrence) => change_one(&mut file, key, &details, reminders, own)?,
            _ => change_all(&mut file, key, &details, reminders, own)?,
        }
        if let Some(invited) = invited {
            guests::invite(&mut file, &invited, dav::invites(&details.calendar)?);
        }
        dav::put(Kind::Calendars, href, file.write(), etag.as_deref())?;
        match (key, scope) {
            (Some(_), Scope::Occurrence) => Ok(()),
            _ => dav::relocate(href, &details.calendar),
        }
    }

    fn object(_: Account, event: String) -> Result<Option<String>, Error> {
        Ok(dav::get(split(&event).0)?.map(|(data, _)| data))
    }
}

/// A calendar to ask what the server can do.
fn calendars_at(calendars: &[cal::Calendar]) -> Option<&str> {
    let own = calendars.iter().find(|c| c.is_default);
    own.or(calendars.first()).map(|c| c.id.as_str())
}

/// The file's address and, for an occurrence, when the series would have it.
fn split(event: &str) -> (&str, Option<i64>) {
    let parts = event.rsplit_once('#');
    let parts = parts.and_then(|(href, key)| Some((href, key.parse().ok()?)));
    parts.map_or((event, None), |(href, key)| (href, Some(key)))
}

fn parse(data: &str) -> Result<Block, Error> {
    Block::parse(data).ok_or_else(|| Error::Failed("the event cannot be read".to_owned()))
}

/// Which occurrence of its series a `VEVENT` stands for; `None` for the series itself.
fn stands_for(event: &Block, zones: &str) -> Option<Moment> {
    Moment::read(&event.get("RECURRENCE-ID")?, zones)
}

fn is_series(event: &Block) -> bool {
    event.get("RRULE").is_some() || event.get("RDATE").is_some()
}

/// Start and end, the end not included.
fn read_times(event: &Block, zones: &str) -> Option<(Moment, Moment)> {
    let start = Moment::read(&event.get("DTSTART")?, zones)?;
    let end = event.get("DTEND").and_then(|p| Moment::read(&p, zones));
    let end = end.or_else(|| {
        let length = ical::duration(event.get("DURATION")?.value)?;
        Some(start.at(start.key + length))
    });
    let least = if start.zone == Zone::Date { DAY } else { 0 };
    let end = end.filter(|end| end.key >= start.key + least);
    let end = end.unwrap_or_else(|| start.at(start.key + least));
    Some((start, end))
}

/// What one file has within the window, each with its reminders and its guests. `own` is the user's
/// address.
fn events(
    object: &Object,
    window: &cal::Span,
    own: &str,
) -> Vec<(cal::Event, Vec<u32>, Option<Meeting>)> {
    let Some(file) = Block::parse(&object.data) else {
        return Vec::new();
    };
    let zones = ical::zones(&file);
    let mut out = Vec::new();
    let mut add = |event: &Block, start: &Moment, end: &Moment, key: Option<i64>| {
        if event.text("STATUS").eq_ignore_ascii_case("CANCELLED") {
            return;
        }
        let time = if start.zone == Zone::Date {
            cal::Time::AllDay(cal::Days {
                start: start.local().date().to_string(),
                end: end.local().date().to_string(),
            })
        } else {
            cal::Time::Timed(cal::Span {
                start: start.key * 1000,
                end: end.key * 1000,
            })
        };
        let (from, to) = (start.key * 1000, end.key * 1000);
        if from >= window.end || to.max(from + 1) <= window.start {
            return;
        }
        let href = &object.href;
        let found = cal::Event {
            id: key.map_or_else(|| href.clone(), |key| format!("{href}#{key}")),
            calendar: object.collection.clone(),
            series: key.map(|_| href.clone()),
            title: event.text("SUMMARY"),
            location: event.text("LOCATION"),
            description: event.text("DESCRIPTION"),
            time,
            time_zone: match &start.zone {
                Zone::Utc => Some("UTC".to_owned()),
                Zone::In(tz, _) => tz.iana_name().map(str::to_owned),
                Zone::Date | Zone::Floating => None,
            },
            busy: !event.text("TRANSP").eq_ignore_ascii_case("TRANSPARENT"),
        };
        let meeting = guests::meeting(event, &found.id, own);
        out.push((found, reminders(event, end.key - start.key), meeting));
    };

    let all: Vec<_> = file.blocks("VEVENT").collect();
    let changed: Vec<_> = (all.iter())
        .filter_map(|event| Some((*event, stands_for(event, &zones)?)))
        .collect();
    let series = all.iter().find(|e| e.get("RECURRENCE-ID").is_none());
    let mut zone = None;
    if let Some((event, (start, end))) = series.and_then(|e| Some((e, read_times(e, &zones)?))) {
        if !is_series(event) {
            add(event, &start, &end, None);
            return out;
        }
        let length = end.key - start.key;
        let excluded = Moment::read_all(event, "EXDATE", &zones);
        // A day more on both sides, as days and floating times have no zone.
        let from = window.start / 1000 - length - DAY;
        for key in ical::expand(event, &start, &zones, from, window.end / 1000 + DAY) {
            let start = start.at(key);
            let elsewhere = excluded.iter().chain(changed.iter().map(|(_, of)| of));
            if !elsewhere.into_iter().any(|other| other.same(&start)) {
                add(event, &start, &start.at(key + length), Some(key));
            }
        }
        zone = Some((start, excluded));
    }
    for (event, of) in &changed {
        let Some((start, end)) = read_times(event, &zones) else {
            continue;
        };
        let key = match &zone {
            Some((_, excluded)) if excluded.iter().any(|e| e.same(of)) => continue,
            Some((series, _)) => of.moved(0, &same_kind(series, of)).key,
            None => of.key,
        };
        add(event, &start, &end, Some(key));
    }
    out
}

/// The zone to read an occurrence's own time in, if its series keeps another kind of time.
fn same_kind(series: &Moment, of: &Moment) -> Zone {
    let fixed = |zone: &Zone| matches!(zone, Zone::Utc | Zone::In(..));
    if fixed(&series.zone) == fixed(&of.zone) {
        of.zone.clone()
    } else {
        series.zone.clone()
    }
}

/// How many minutes before the start an alarm shows, if it is one that Dockpost can show.
fn minutes(alarm: &Block, length: i64) -> Option<u32> {
    let action = alarm.text("ACTION").to_ascii_uppercase();
    if !matches!(action.as_str(), "DISPLAY" | "AUDIO") {
        return None;
    }
    let trigger = alarm.get("TRIGGER")?;
    let mut offset = ical::duration(trigger.value)?;
    if trigger
        .param("RELATED")
        .is_some_and(|r| r.eq_ignore_ascii_case("END"))
    {
        offset += length;
    }
    u32::try_from(-offset / 60).ok().filter(|_| offset <= 0)
}

fn reminders(event: &Block, length: i64) -> Vec<u32> {
    let alarms = event.blocks("VALARM");
    let mut found: Vec<u32> = alarms.filter_map(|a| minutes(a, length)).collect();
    found.sort_unstable();
    found.dedup();
    found
}

/// Start and end that `details` ask for, in their zone or else the one the event had.
fn times(details: &Details, before: Option<&Zone>) -> Result<(Moment, Moment), Error> {
    match &details.time {
        cal::Time::AllDay(days) => {
            let days = ical::date(&days.start).zip(ical::date(&days.end));
            let (start, end) = days.ok_or_else(|| Error::Failed("not a date".to_owned()))?;
            let end = end.key.max(start.key + DAY);
            Ok((start.clone(), start.at(end)))
        }
        cal::Time::Timed(span) => {
            let zone = details.time_zone.as_deref().and_then(ical::zone);
            let before = before.filter(|z| matches!(z, Zone::In(..))).cloned();
            let start = Moment {
                key: span.start.div_euclid(1000),
                zone: zone.or(before).unwrap_or(Zone::Utc),
            };
            let end = start.at(span.end.div_euclid(1000).max(start.key));
            Ok((start, end))
        }
    }
}

/// Writes what Dockpost shows into an event; all else in it stays. `moved` is the user's address if
/// the event gets another time: only then a new version begins (RFC 5546, section 2.1.4), and its
/// guests have to answer once more.
fn write(
    event: &mut Block,
    details: &Details,
    start: &Moment,
    end: &Moment,
    reminders: Option<&[u32]>,
    moved: Option<&str>,
) {
    ical::set(event, "SUMMARY", &details.title);
    if ical::set(event, "LOCATION", &details.location) {
        event.remove(&["X-APPLE-STRUCTURED-LOCATION"]);
    }
    if ical::set(event, "DESCRIPTION", &details.description) {
        event.remove(&["X-ALT-DESC"]);
    }
    let busy = !event.text("TRANSP").eq_ignore_ascii_case("TRANSPARENT");
    if busy != details.busy {
        let transparency = if details.busy {
            "OPAQUE"
        } else {
            "TRANSPARENT"
        };
        ical::set(event, "TRANSP", transparency);
    }
    event.remove(&["DTSTART", "DTEND", "DURATION"]);
    event.add([start.write("DTSTART"), end.write("DTEND")]);
    let length = end.key - start.key;
    if let Some(minutes_before) = reminders {
        // Alarms of other kinds stay, such as emails.
        event.items.retain(|item| match item {
            Item::Block(b) => b.name != "VALARM" || minutes(b, length).is_none(),
            Item::Line(_) => true,
        });
        for minutes in minutes_before {
            let trigger = format!("TRIGGER:-PT{minutes}M");
            let lines = ["ACTION:DISPLAY", "DESCRIPTION:Reminder", &trigger];
            let alarm = Block::new("VALARM", lines.map(str::to_owned).to_vec());
            event.items.push(Item::Block(alarm));
        }
    }
    if let Some(own) = moved {
        next_version(event);
        guests::ask_again(event, own);
    }
    ical::touch(event);
}

fn next_version(event: &mut Block) {
    let sequence: u32 = event.text("SEQUENCE").parse().unwrap_or(0);
    event.remove(&["SEQUENCE"]);
    event.add([format!("SEQUENCE:{}", sequence + 1)]);
}

/// Adds the zone's description, if the file does not have it.
fn add_zone(file: &mut Block, start: &Moment) {
    let Zone::In(_, name) = &start.zone else {
        return;
    };
    if file.blocks("VTIMEZONE").any(|z| z.text("TZID") == *name) {
        return;
    }
    let at = (file.items.iter()).position(|item| matches!(item, Item::Block(_)));
    let zone = ical::describe(&start.zone, start.key);
    let at = at.unwrap_or(file.items.len());
    file.items.splice(at..at, zone.map(Item::Block));
}

/// The start as a file with these times wrote it, so that its own zones stay in use.
fn as_before(new: Moment, before: &Moment) -> Moment {
    match (&new.zone, &before.zone) {
        (Zone::In(a, _), Zone::In(b, _)) if a.iana_name() == b.iana_name() => before.at(new.key),
        _ => new,
    }
}

/// Where the series has the occurrence with this key, and the event that stands for it if it was
/// changed before.
fn find(file: &Block, zones: &str, key: i64) -> Option<(Moment, Option<usize>)> {
    let series = file
        .blocks("VEVENT")
        .find(|e| e.get("RECURRENCE-ID").is_none());
    let start = series.and_then(|e| Moment::read(&e.get("DTSTART")?, zones));
    let place = |event: &Block| {
        let of = stands_for(event, zones)?;
        let same = start
            .as_ref()
            .map_or(of.key == key, |s| of.same(&s.at(key)));
        same.then_some(of)
    };
    let changed = file
        .blocks("VEVENT")
        .enumerate()
        .find_map(|(i, e)| Some((i, place(e)?)));
    let (index, of) = changed.unzip();
    Some((start.map(|s| s.at(key)).or(of)?, index))
}

fn change_one(
    file: &mut Block,
    key: i64,
    details: &Details,
    reminders: Option<&[u32]>,
    own: &str,
) -> Result<(), Error> {
    let zones = ical::zones(file);
    let gone = || Error::Failed("the event is gone".to_owned());
    let (of, changed) = find(file, &zones, key).ok_or_else(gone)?;
    let (start, end) = times(details, Some(&of.zone))?;
    let start = as_before(start, &of);
    let end = start.at(end.key);
    match changed {
        Some(index) => {
            let event = file.blocks_mut("VEVENT").nth(index).ok_or_else(gone)?;
            let moved = other_time(read_times(event, &zones), &start, &end);
            write(
                event,
                details,
                &start,
                &end,
                reminders,
                moved.then_some(own),
            );
        }
        None => {
            let is_series = |e: &&Block| e.get("RECURRENCE-ID").is_none();
            let series = file.blocks("VEVENT").find(is_series).cloned();
            let mut event = series.ok_or_else(gone)?;
            let usual = read_times(&event, &zones)
                .map(|(start, end)| (of.clone(), of.at(of.key + end.key - start.key)));
            let moved = other_time(usual, &start, &end);
            event.remove(&["RRULE", "RDATE", "EXDATE", "EXRULE"]);
            event.add([of.write("RECURRENCE-ID")]);
            write(
                &mut event,
                details,
                &start,
                &end,
                reminders,
                moved.then_some(own),
            );
            file.items.push(Item::Block(event));
        }
    }
    add_zone(file, &start);
    Ok(())
}

/// Whether an event that had these times gets others.
fn other_time(before: Option<(Moment, Moment)>, start: &Moment, end: &Moment) -> bool {
    let date = |m: &Moment| m.zone == Zone::Date;
    !before.is_some_and(|(from, to)| {
        (from.key, to.key, date(&from)) == (start.key, end.key, date(start))
    })
}

fn change_all(
    file: &mut Block,
    key: Option<i64>,
    details: &Details,
    reminders: Option<&[u32]>,
    own: &str,
) -> Result<(), Error> {
    let zones = ical::zones(file);
    let gone = || Error::Failed("the event is gone".to_owned());
    // What the user saw and changed: the event itself or one of its occurrences.
    let changed = key.and_then(|key| find(file, &zones, key));
    let seen = changed.map(|(of, index)| {
        let event = index.and_then(|index| file.blocks("VEVENT").nth(index));
        let times = event.and_then(|e| read_times(e, &zones));
        times.map_or(of, |(start, _)| start)
    });
    let is_series = |e: &&mut Block| e.get("RECURRENCE-ID").is_none();
    let series = { file.blocks_mut("VEVENT") }.find(is_series);
    let series = series.ok_or_else(gone)?;
    let (before, before_end) = read_times(series, &zones).ok_or_else(gone)?;
    let (start, end) = times(details, Some(&before.zone))?;
    let start = as_before(start, &before);
    let length = end.key - start.key;
    let by = start.since(seen.as_ref().unwrap_or(&before));
    let new = before.moved(by, &start.zone);
    let moved = by != 0 || new.zone != before.zone;

    let new_end = new.at(new.key + length);
    let other = other_time(Some((before.clone(), before_end)), &new, &new_end)
        || details.recurrence.as_ref().is_some_and(|r| {
            let rules = series.properties().find(|p| p.name == "RRULE");
            rules.is_none_or(|p| format!("RRULE:{}", p.value) != rule(r, &new))
        });
    let version = other.then_some(own);
    write(series, details, &new, &new_end, reminders, version);
    if let Some(recurrence) = &details.recurrence {
        series.remove(&["RRULE"]);
        series.add([rule(recurrence, &new)]);
    } else if moved {
        for item in &mut series.items {
            if let Item::Line(line) = item
                && Property::parse(line).name == "RRULE"
            {
                *line = move_rule(line, by, &before, &new);
            }
        }
    }
    if moved {
        for name in ["EXDATE", "RDATE"] {
            let dates = Moment::read_all(series, name, &zones);
            series.remove(&[name]);
            let dates = dates.iter().map(|date| {
                let date = date.moved(0, &same_kind(&before, date));
                // An instant in another zone counts on the clock of the series.
                let date = if date.zone == Zone::Date {
                    date
                } else {
                    before.at(date.key)
                };
                date.moved(by, &new.zone).write(name)
            });
            series.add(dates.collect::<Vec<_>>());
        }
        for event in file.blocks_mut("VEVENT") {
            let Some(of) = stands_for(event, &zones) else {
                continue;
            };
            let of = if before.zone == Zone::Date {
                of
            } else {
                before.at(of.moved(0, &same_kind(&before, &of)).key)
            };
            let target = of.moved(by, &new.zone);
            // One that was not moved itself goes along.
            if let Some((start, end)) = read_times(event, &zones).filter(|(s, _)| s.same(&of)) {
                event.remove(&["DTSTART", "DTEND", "DURATION"]);
                let end = target.at(target.key + end.key - start.key);
                event.add([target.write("DTSTART"), end.write("DTEND")]);
                guests::ask_again(event, own);
            }
            next_version(event);
            event.remove(&["RECURRENCE-ID"]);
            event.add([target.write("RECURRENCE-ID")]);
        }
    }
    add_zone(file, &new);
    Ok(())
}

/// A rule after its series moved: the last day and plain weekdays go along.
// ponytail: `BYMONTHDAY` and the like stay; a series on the 5th still falls on the 5th afterwards.
fn move_rule(line: &str, by: i64, before: &Moment, new: &Moment) -> String {
    const DAYS: [&str; 7] = ["MO", "TU", "WE", "TH", "FR", "SA", "SU"];
    let days = new.local().date().since(before.local().date());
    let days = days.map_or(0, |span| i64::from(span.get_days()));
    let (name, value) = line.split_once(':').unwrap_or((line, ""));
    let parts = value.split(';').map(|part| match part.split_once('=') {
        Some(("UNTIL", until)) => {
            let until = Moment::read(&Property::parse(&format!("UNTIL:{until}")), "");
            let until = until.map(|until| match &until.zone {
                Zone::Utc => before.at(until.key).moved(by, &new.zone),
                _ => until.moved(by, &new.zone),
            });
            until.map_or(part.to_owned(), |until| format!("UNTIL={}", last(&until)))
        }
        Some(("BYDAY", names)) => {
            let moved: Option<Vec<_>> = (names.split(','))
                .map(|name| {
                    let day = DAYS.iter().position(|d| *d == name)? as i64;
                    Some(DAYS[(day + days).rem_euclid(7) as usize])
                })
                .collect();
            moved.map_or(part.to_owned(), |days| format!("BYDAY={}", days.join(",")))
        }
        _ => part.to_owned(),
    });
    format!("{name}:{}", parts.collect::<Vec<_>>().join(";"))
}

/// The value of `UNTIL`, which is in UTC unless the series has no zone.
fn last(until: &Moment) -> String {
    let line = match &until.zone {
        Zone::In(..) => Moment {
            key: until.key,
            zone: Zone::Utc,
        }
        .write("X"),
        _ => until.write("X"),
    };
    Property::parse(&line).value.to_owned()
}

fn rule(recurrence: &cal::Recurrence, start: &Moment) -> String {
    let frequency = match recurrence.frequency {
        cal::Frequency::Daily => "DAILY",
        cal::Frequency::Weekly => "WEEKLY",
        cal::Frequency::Monthly => "MONTHLY",
        cal::Frequency::Yearly => "YEARLY",
    };
    let mut rule = format!(
        "RRULE:FREQ={frequency};INTERVAL={}",
        recurrence.interval.max(1)
    );
    if let Some(count) = recurrence.count {
        rule.push_str(&format!(";COUNT={count}"));
    } else if let Some(until) = recurrence.until.as_deref().and_then(ical::date) {
        rule.push_str(&format!(
            ";UNTIL={}",
            last(&until.moved(DAY - 1, &start.zone))
        ));
    }
    rule
}

/// Takes one occurrence out; `false` if nothing is left then.
fn exclude(file: &mut Block, key: i64) -> bool {
    let zones = ical::zones(file);
    let Some((of, _)) = find(file, &zones, key) else {
        return true;
    };
    file.items.retain(|item| match item {
        Item::Block(event) if event.name == "VEVENT" => {
            !stands_for(event, &zones).is_some_and(|other| other.same(&of))
        }
        _ => true,
    });
    if let Some(series) = file.blocks_mut("VEVENT").find(|e| is_series(e)) {
        series.add([of.write("EXDATE")]);
        next_version(series);
        ical::touch(series);
    }
    file.blocks("VEVENT").next().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERIES: &str = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:1\r\nDTSTART;TZID=Europe/Berlin:20261005T090000\r\nDURATION:PT1H\r\nRRULE:FREQ=WEEKLY;BYDAY=MO;UNTIL=20261102T080000Z\r\nEXDATE;TZID=Europe/Berlin:20261012T090000\r\nSUMMARY;LANGUAGE=en:Standup\r\nATTENDEE;CN=Sam:mailto:sam@example.org\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nTRIGGER:-PT15M\r\nEND:VALARM\r\nBEGIN:VALARM\r\nACTION:EMAIL\r\nTRIGGER:-PT1H\r\nEND:VALARM\r\nEND:VEVENT\r\nBEGIN:VEVENT\r\nUID:1\r\nRECURRENCE-ID:20261019T070000Z\r\nDTSTART;TZID=Europe/Berlin:20261019T110000\r\nDTEND;TZID=Europe/Berlin:20261019T120000\r\nSUMMARY:Standup\\, later\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

    fn utc(text: &str) -> i64 {
        let local = text.parse().unwrap();
        Moment::new(local, Zone::Utc).key
    }

    fn read(data: &str) -> Vec<(cal::Event, Vec<u32>, Option<Meeting>)> {
        let object = Object {
            href: "https://dav.example.com/1.ics".to_owned(),
            collection: "https://dav.example.com/".to_owned(),
            data: data.to_owned(),
        };
        let window = cal::Span {
            start: utc("2026-01-01T00:00:00") * 1000,
            end: utc("2027-01-01T00:00:00") * 1000,
        };
        let mut found = events(&object, &window, "me@example.com");
        found.sort_by_key(|(e, ..)| match &e.time {
            cal::Time::Timed(span) => span.start,
            cal::Time::AllDay(days) => ical::date(&days.start).unwrap().key * 1000,
        });
        found
    }

    /// The local start of each occurrence.
    fn starts(data: &str) -> Vec<String> {
        let berlin = ical::zone("Europe/Berlin").unwrap();
        let start = |event: &cal::Event| match &event.time {
            cal::Time::Timed(span) => {
                let zone = berlin.clone();
                let key = span.start / 1000;
                Moment { key, zone }
                    .local()
                    .strftime("%m-%d %H:%M")
                    .to_string()
            }
            cal::Time::AllDay(days) => days.start.clone(),
        };
        read(data).iter().map(|(e, ..)| start(e)).collect()
    }

    fn details(start: &str, minutes: i64) -> Details {
        let start = utc(start) * 1000;
        Details {
            calendar: "https://dav.example.com/".to_owned(),
            title: "Standup".to_owned(),
            location: String::new(),
            description: String::new(),
            time: cal::Time::Timed(cal::Span {
                start,
                end: start + minutes * 60_000,
            }),
            time_zone: Some("Europe/Berlin".to_owned()),
            busy: true,
            recurrence: None,
        }
    }

    #[test]
    fn a_series_shows_each_occurrence_as_it_is() {
        let found = read(SERIES);

        assert_eq!(
            starts(SERIES),
            ["10-05 09:00", "10-19 11:00", "10-26 09:00", "11-02 09:00"]
        );
        let titles: Vec<_> = found.iter().map(|(e, ..)| e.title.as_str()).collect();
        assert_eq!(titles, ["Standup", "Standup, later", "Standup", "Standup"]);
        assert_eq!(found[0].1, [15]);
        assert_eq!(found[0].0.time_zone.as_deref(), Some("Europe/Berlin"));
        let key = utc("2026-10-19T07:00:00");
        assert_eq!(
            split(&found[1].0.id),
            ("https://dav.example.com/1.ics", Some(key))
        );
    }

    #[test]
    fn one_occurrence_is_changed_twice_and_taken_out() {
        let key = utc("2026-10-26T08:00:00");
        let mut file = parse(SERIES).unwrap();
        change_one(
            &mut file,
            key,
            &details("2026-10-26T13:00:00", 30),
            Some(&[5]),
            "",
        )
        .unwrap();
        let once = file.write();
        assert_eq!(
            starts(&once),
            ["10-05 09:00", "10-19 11:00", "10-26 14:00", "11-02 09:00"]
        );
        let changed = &read(&once)[2];
        assert_eq!(
            (&changed.1[..], split(&changed.0.id).1),
            (&[5][..], Some(key))
        );
        assert_eq!(once.matches("ATTENDEE;CN=Sam").count(), 2);
        assert_eq!(once.matches("ACTION:EMAIL").count(), 2);

        change_one(
            &mut file,
            key,
            &details("2026-10-27T08:00:00", 30),
            None,
            "",
        )
        .unwrap();
        let twice = file.write();
        assert_eq!(starts(&twice)[2], "10-27 09:00");
        assert_eq!(read(&twice)[2].1, [5]);

        assert!(exclude(&mut file, key));
        assert!(exclude(&mut file, utc("2026-10-19T07:00:00")));
        assert_eq!(starts(&file.write()), ["10-05 09:00", "11-02 09:00"]);
    }

    #[test]
    fn a_series_moves_with_everything_in_it() {
        // Its last occurrence goes from Monday at nine to Tuesday at ten.
        let mut file = parse(SERIES).unwrap();
        let key = utc("2026-11-02T08:00:00");
        change_all(
            &mut file,
            Some(key),
            &details("2026-11-03T09:00:00", 60),
            None,
            "",
        )
        .unwrap();
        let moved = file.write();
        assert_eq!(
            starts(&moved),
            ["10-06 10:00", "10-19 11:00", "10-27 10:00", "11-03 10:00"]
        );
        assert!(moved.contains("SUMMARY;LANGUAGE=en:Standup"), "{moved}");
        assert!(moved.contains("BEGIN:VTIMEZONE"));

        // Only its title, through the occurrence that was moved.
        let mut file = parse(SERIES).unwrap();
        let mut new = details("2026-10-19T09:00:00", 60);
        new.title = "Daily".to_owned();
        change_all(&mut file, Some(utc("2026-10-19T07:00:00")), &new, None, "").unwrap();
        let named = file.write();
        assert!(!named.contains("SEQUENCE"), "no new time, no new version");
        assert_eq!(starts(&named), starts(SERIES));
        assert!(named.contains("SUMMARY:Daily"));
    }

    #[test]
    fn a_series_becomes_one_of_whole_days() {
        let mut file = parse(SERIES).unwrap();
        let mut new = details("2026-10-05T07:00:00", 60);
        new.time = cal::Time::AllDay(cal::Days {
            start: "2026-10-05".to_owned(),
            end: "2026-10-06".to_owned(),
        });
        change_all(&mut file, Some(utc("2026-10-05T07:00:00")), &new, None, "").unwrap();
        let found = starts(&file.write());
        assert_eq!(
            found,
            ["2026-10-05", "10-19 11:00", "2026-10-26", "2026-11-02"]
        );
    }

    #[test]
    fn a_new_event_reads_as_written() {
        let mut new = details("2026-12-24T16:00:00", 90);
        new.location = "Home; upstairs".to_owned();
        new.busy = false;
        new.recurrence = Some(cal::Recurrence {
            frequency: cal::Frequency::Daily,
            interval: 2,
            until: Some("2026-12-28".to_owned()),
            count: None,
        });
        let (start, end) = times(&new, None).unwrap();
        let mut event = Block::new("VEVENT", vec!["UID:2".to_owned()]);
        write(&mut event, &new, &start, &end, Some(&[0, 60]), None);
        event.add([rule(new.recurrence.as_ref().unwrap(), &start)]);
        let data = ical::file(event, ical::describe(&start.zone, start.key));

        assert_eq!(starts(&data), ["12-24 17:00", "12-26 17:00", "12-28 17:00"]);
        let (first, minutes, _) = &read(&data)[0];
        assert_eq!(
            (first.location.as_str(), first.busy),
            ("Home; upstairs", false)
        );
        assert_eq!(minutes, &[0, 60]);
    }

    #[test]
    fn an_invitation_to_one_occurrence_stands_alone() {
        let at = SERIES.find("BEGIN:VEVENT").unwrap();
        let second = SERIES.rfind("BEGIN:VEVENT").unwrap();
        let data = format!("{}{}", &SERIES[..at], &SERIES[second..]);
        assert_eq!(starts(&data), ["10-19 11:00"]);
        let key = split(&read(&data)[0].0.id).1.unwrap();
        let mut file = parse(&data).unwrap();
        change_one(
            &mut file,
            key,
            &details("2026-10-19T10:00:00", 60),
            None,
            "",
        )
        .unwrap();
        assert_eq!(starts(&file.write()), ["10-19 12:00"]);
        assert!(!exclude(&mut file, key), "nothing is left");
    }
}
