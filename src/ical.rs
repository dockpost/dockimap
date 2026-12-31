//! iCalendar's times: reading them in any zone a file brings along, and writing them back.

use occur::jiff::civil::{Date, DateTime};
use occur::jiff::tz::{Offset, TimeZone};
use occur::jiff::{Span, Timestamp};
use occur::options::{Compat, ExrulePolicy, MultipleRrules, Options, UntilPolicy};
use occur::sets::{RecurrenceSet, Stamp};

use crate::content::{Block, Property};

const DAY: i64 = 86_400;

#[derive(Debug, Clone, PartialEq)]
pub enum Zone {
    /// A whole day.
    Date,
    /// The same time on the clock everywhere.
    Floating,
    Utc,
    /// With the name the file uses.
    In(TimeZone, String),
}

/// A point in time as an event names it.
#[derive(Debug, Clone, PartialEq)]
pub struct Moment {
    /// Seconds since 1970: of the instant with a zone, of the clock's time without.
    pub key: i64,
    pub zone: Zone,
}

fn on_clock(key: i64) -> DateTime {
    let at = Timestamp::from_second(key).unwrap_or(Timestamp::UNIX_EPOCH);
    at.to_zoned_datetime(TimeZone::UTC).datetime()
}

fn clock(local: DateTime) -> i64 {
    let zoned = local.to_zoned_datetime(TimeZone::UTC);
    zoned.map_or(0, |z| z.timestamp().as_second())
}

impl Moment {
    /// `local` on the clock of `zone`; a time that a clock change skips moves on by the gap.
    pub fn new(local: DateTime, zone: Zone) -> Self {
        let key = match &zone {
            Zone::Date => clock(local).div_euclid(DAY) * DAY,
            Zone::Floating | Zone::Utc => clock(local),
            Zone::In(tz, _) => {
                let zoned = local.to_zoned_datetime(tz.clone());
                zoned.map_or_else(|_| clock(local), |z| z.timestamp().as_second())
            }
        };
        Self { key, zone }
    }

    /// The value of a property such as `DTSTART`; `zones` are the file's own.
    pub fn read(property: &Property, zones: &str) -> Option<Self> {
        let value = property.value.trim();
        let line = match property.param("TZID") {
            _ if value.len() == 8 => format!("DTSTART;VALUE=DATE:{value}"),
            Some(zone) if !value.ends_with('Z') => format!("DTSTART;TZID=\"{zone}\":{value}"),
            _ => format!("DTSTART:{value}"),
        };
        let set = RecurrenceSet::parse(&format!("{zones}{line}"));
        // A zone that nobody knows: better the time on the clock than no event.
        let set = set.or_else(|_| RecurrenceSet::parse(&format!("DTSTART:{value}")));
        Some(match set.ok()?.dtstart() {
            Stamp::Date(date) => Self {
                key: date.days() * DAY,
                zone: Zone::Date,
            },
            Stamp::Floating(at) => Self {
                key: at.civil_seconds(),
                zone: Zone::Floating,
            },
            Stamp::Utc(at) => Self {
                key: at.civil_seconds(),
                zone: Zone::Utc,
            },
            Stamp::Zoned(at, tz) => {
                let name = property.param("TZID").unwrap_or_default().to_owned();
                Self::new(on_clock(at.civil_seconds()), Zone::In(tz.clone(), name))
            }
            _ => return None,
        })
    }

    /// Every value of properties such as `EXDATE`.
    pub fn read_all(block: &Block, name: &str, zones: &str) -> Vec<Self> {
        let mut out = Vec::new();
        for property in block.properties().filter(|p| p.name == name) {
            for value in property.value.split(',') {
                // A period, which only `RDATE` may have, starts like a time.
                let value = value.split('/').next().unwrap_or_default();
                let zone = property.param("TZID");
                let zone = zone.map(|z| format!(";TZID=\"{z}\"")).unwrap_or_default();
                let line = format!("{name}{zone}:{value}");
                out.extend(Self::read(&Property::parse(&line), zones));
            }
        }
        out
    }

    /// Another time in the same zone.
    pub fn at(&self, key: i64) -> Self {
        Self {
            key,
            zone: self.zone.clone(),
        }
    }

    pub fn local(&self) -> DateTime {
        match &self.zone {
            Zone::In(tz, _) => match Timestamp::from_second(self.key) {
                Ok(at) => at.to_zoned_datetime(tz.clone()).datetime(),
                Err(_) => on_clock(self.key),
            },
            _ => on_clock(self.key),
        }
    }

    /// The same clock time and day later, or earlier, by so much.
    pub fn moved(&self, by: i64, zone: &Zone) -> Self {
        Self::new(on_clock(clock(self.local()) + by), zone.clone())
    }

    /// How much later than `other` it is on their clocks.
    pub fn since(&self, other: &Self) -> i64 {
        clock(self.local()) - clock(other.local())
    }

    /// Whether both mean the same occurrence, however each file writes it.
    pub fn same(&self, other: &Self) -> bool {
        let fixed = |m: &Self| matches!(m.zone, Zone::Utc | Zone::In(..));
        if self.zone == Zone::Date || other.zone == Zone::Date {
            self.local().date() == other.local().date()
        } else if fixed(self) && fixed(other) {
            self.key == other.key
        } else {
            self.local() == other.local()
        }
    }

    /// The property that says it, such as `DTSTART;TZID=Europe/Berlin:20261224T170000`.
    pub fn write(&self, name: &str) -> String {
        let local = self.local();
        let time = local.strftime("%Y%m%dT%H%M%S");
        match &self.zone {
            Zone::Date => format!("{name};VALUE=DATE:{}", local.strftime("%Y%m%d")),
            Zone::Floating => format!("{name}:{time}"),
            Zone::Utc => format!("{name}:{time}Z"),
            Zone::In(_, zone) if zone.contains([':', ';', ',']) => {
                format!("{name};TZID=\"{zone}\":{time}")
            }
            Zone::In(_, zone) => format!("{name};TZID={zone}:{time}"),
        }
    }
}

/// The starts of a series between two keys, as keys. Those left out by `EXDATE` are still there.
pub fn expand(event: &Block, start: &Moment, zones: &str, from: i64, to: i64) -> Vec<i64> {
    let rules = event.properties().filter(|p| p.name.ends_with("RULE"));
    let mut lines: String = rules
        .map(|p| format!("{}:{}\r\n", p.name, p.value))
        .collect();
    // Written anew: the parser wants all of one kind.
    for date in Moment::read_all(event, "RDATE", zones) {
        let date = date.moved(
            0,
            if date.zone == start.zone {
                &date.zone
            } else {
                &start.zone
            },
        );
        lines.push_str(&format!("{}\r\n", date.write("RDATE")));
    }
    let compat = Compat::strict()
        .with_until(UntilPolicy::Lenient)
        .with_exrule(ExrulePolicy::Exclude);
    let options = Options::default()
        .with_compat(compat)
        .with_multiple_rrules(MultipleRrules::Union);
    let text = format!("{zones}{}\r\n{lines}", start.write("DTSTART"));
    let set = RecurrenceSet::parse_with(&text, &options);
    match set.and_then(|set| set.between_keys(from, to)) {
        Ok(found) => found.iter().map(|o| o.key()).collect(),
        // A rule that cannot be read: at least the first one shows.
        Err(_) => vec![start.key],
    }
}

/// Seconds in a duration such as `-P1DT15M`.
// ponytail: a day is 24 hours, also when the clocks change.
pub fn duration(text: &str) -> Option<i64> {
    let span: Span = text.trim().parse().ok()?;
    let days = i64::from(span.get_weeks()) * 7 + i64::from(span.get_days());
    let hours = days * 24 + i64::from(span.get_hours());
    Some((hours * 60 + span.get_minutes()) * 60 + span.get_seconds())
}

pub fn date(text: &str) -> Option<Moment> {
    let date: Date = text.parse().ok()?;
    Some(Moment::new(
        date.to_datetime(Default::default()),
        Zone::Date,
    ))
}

pub fn zone(name: &str) -> Option<Zone> {
    let tz = TimeZone::get(name).ok()?;
    Some(match tz.iana_name() {
        Some("UTC" | "Etc/UTC") | None => Zone::Utc,
        Some(_) => Zone::In(tz, name.to_owned()),
    })
}

pub fn now() -> String {
    Timestamp::now().strftime("%Y%m%dT%H%M%SZ").to_string()
}

/// The `VTIMEZONE` that a file with this zone needs, from its clock changes around `at`.
// ponytail: today's rules for all years; clients know zones with a usual name themselves.
pub fn describe(zone: &Zone, at: i64) -> Option<Block> {
    let Zone::In(tz, name) = zone else {
        return None;
    };
    let at = Timestamp::from_second(at).ok()?;
    let mut block = Block::new("VTIMEZONE", vec![format!("TZID:{name}")]);
    let offset = |offset: Offset| {
        let (sign, minutes) = (offset.seconds() < 0, offset.seconds().abs() / 60);
        let sign = if sign { '-' } else { '+' };
        format!("{sign}{:02}{:02}", minutes / 60, minutes % 60)
    };
    let mut part = |summer: bool, from: Offset, to: Offset, start: &str, rule: Option<String>| {
        let mut lines = vec![
            format!("DTSTART:{start}"),
            format!("TZOFFSETFROM:{}", offset(from)),
            format!("TZOFFSETTO:{}", offset(to)),
        ];
        lines.extend(rule);
        let name = if summer { "DAYLIGHT" } else { "STANDARD" };
        block
            .items
            .push(crate::content::Item::Block(Block::new(name, lines)));
    };
    let year = Span::new().hours(366 * 24);
    let changes: Vec<_> = (tz.following(at))
        .take_while(|change| {
            at.checked_add(year)
                .is_ok_and(|end| change.timestamp() < end)
        })
        .collect();
    if changes.len() != 2 {
        let now = tz.to_offset(at);
        part(false, now, now, "19700101T000000", None);
        return Some(block);
    }
    for (i, change) in changes.iter().enumerate() {
        let from = changes[1 - i].offset();
        let local = from.to_datetime(change.timestamp());
        let (day, last) = (local.day(), local.days_in_month());
        let nth = if day + 7 > last {
            -1
        } else {
            (day - 1) / 7 + 1
        };
        let weekday = local.strftime("%a").to_string()[..2].to_ascii_uppercase();
        let first = local.date().with().year(1970).day(1).build().ok()?;
        let first = first.nth_weekday_of_month(nth, local.weekday()).ok()?;
        let start = format!("{}T{}", first.strftime("%Y%m%d"), local.strftime("%H%M%S"));
        let rule = format!(
            "RRULE:FREQ=YEARLY;BYMONTH={};BYDAY={nth}{weekday}",
            local.month()
        );
        part(
            change.dst().is_dst(),
            from,
            change.offset(),
            &start,
            Some(rule),
        );
    }
    Some(block)
}

/// A calendar file around one entry.
pub fn file(entry: Block, zone: Option<Block>) -> String {
    let lines = ["VERSION:2.0", "PRODID:-//Dockpost//Dockpost//EN"];
    let mut file = Block::new("VCALENDAR", lines.map(str::to_owned).to_vec());
    let blocks = zone.into_iter().chain([entry]);
    file.items.extend(blocks.map(crate::content::Item::Block));
    file.write()
}

/// The file's own zones, as text for `Moment::read`.
pub fn zones(file: &Block) -> String {
    file.blocks("VTIMEZONE").map(Block::write).collect()
}

/// Sets a text and leaves it alone if it says the same already, with all its parameters.
pub fn set(block: &mut Block, name: &str, text: &str) -> bool {
    if block.text(name) == text {
        return false;
    }
    block.remove(&[name]);
    if !text.is_empty() {
        block.add([format!("{name}:{}", crate::content::escape(text))]);
    }
    true
}

/// Notes that the entry changed just now.
pub fn touch(block: &mut Block) {
    let now = now();
    block.remove(&["DTSTAMP", "LAST-MODIFIED"]);
    block.add([format!("DTSTAMP:{now}"), format!("LAST-MODIFIED:{now}")]);
}

/// A name for something new that nothing else has.
pub fn uid() -> String {
    format!(
        "{:016x}{:016x}@dockpost",
        crate::store::random(),
        crate::store::random()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Outlook's name for the zone, with its rules.
    const OWN: &str = "BEGIN:VTIMEZONE\r\nTZID:W. Europe Standard Time\r\nBEGIN:STANDARD\r\nDTSTART:16010101T030000\r\nTZOFFSETFROM:+0200\r\nTZOFFSETTO:+0100\r\nRRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=10\r\nEND:STANDARD\r\nBEGIN:DAYLIGHT\r\nDTSTART:16010101T020000\r\nTZOFFSETFROM:+0100\r\nTZOFFSETTO:+0200\r\nRRULE:FREQ=YEARLY;BYDAY=-1SU;BYMONTH=3\r\nEND:DAYLIGHT\r\nEND:VTIMEZONE\r\n";

    fn read(line: &str, zones: &str) -> Moment {
        Moment::read(&Property::parse(line), zones).unwrap()
    }

    #[test]
    fn times_are_read_in_any_zone_and_written_back() {
        let utc = read("DTSTART:20260701T100000Z", "");
        for line in [
            "DTSTART;TZID=Europe/Berlin:20260701T120000",
            "DTSTART;TZID=W. Europe Standard Time:20260701T120000",
        ] {
            let moment = read(line, OWN);
            assert_eq!(moment.key, utc.key, "{line}");
            assert_eq!(moment.write("DTSTART"), line);
            assert!(moment.same(&utc));
        }
        let unknown = read("DTSTART;TZID=Nowhere:20260701T100000", "");
        assert_eq!((unknown.key, &unknown.zone), (utc.key, &Zone::Floating));
        let day = read("DTSTART;VALUE=DATE:20260701", "");
        assert!(day.same(&utc) && day.write("X") == "X;VALUE=DATE:20260701");
    }

    #[test]
    fn a_series_keeps_its_time_when_the_clocks_change() {
        let start = read("DTSTART;TZID=W. Europe Standard Time:20261020T090000", OWN);
        let event = Block::new(
            "VEVENT",
            vec!["RRULE:FREQ=WEEKLY;UNTIL=20261103".to_owned()],
        );
        let keys = expand(&event, &start, OWN, 0, i64::MAX / 2);
        let locals: Vec<_> = keys
            .iter()
            .map(|k| start.at(*k).local().to_string())
            .collect();
        assert_eq!(locals, ["2026-10-20T09:00:00", "2026-10-27T09:00:00"]);
        assert_eq!(keys[1] - keys[0], 7 * DAY + 3600);
    }

    #[test]
    fn a_zone_describes_itself() {
        for (name, at) in [
            ("Europe/Berlin", 5),
            ("America/New_York", 4),
            ("Asia/Tokyo", 9),
        ] {
            let zone = zone(name).unwrap();
            let own = Moment::new("2026-07-01T12:00:00".parse().unwrap(), zone.clone());
            let text = describe(&zone, own.key).unwrap().write();
            let text = text.replace(name, "Own");
            for month in ["01", "03", "04", "07", "10", "12"] {
                let value = format!("2027{month}2{at}T120000");
                let ours = read(&format!("DTSTART;TZID=Own:{value}"), &text);
                let real = read(&format!("DTSTART;TZID={name}:{value}"), "");
                assert_eq!(ours.key, real.key, "{value} in {text}");
                assert_ne!(ours.zone, Zone::Floating);
            }
        }
    }

    #[test]
    fn durations_have_a_sign() {
        assert_eq!(duration("-PT15M"), Some(-900));
        assert_eq!(duration("P1W"), Some(7 * DAY));
        assert_eq!(duration("P1DT2H"), Some(DAY + 7200));
        assert_eq!(duration("20260101T000000Z"), None);
    }
}
