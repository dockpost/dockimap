//! Contacts over CardDAV: vCards 3.0 and 4.0 are read and changed as they are, new ones are 3.0,
//! which every server takes.

use crate::Error;
use crate::content::{Block, Item, Property, escape, parts, unescape};
use crate::dav::{self, Kind, Object};
use crate::exports::dockpost::provider::contacts_store::{
    self, Account, AddressBook, Changes, Contact, Entry, Fields, Label, Person, Postal,
};
use crate::ical;
use crate::store::hash;

impl contacts_store::Guest for crate::Imap {
    fn sync(account: Account, state: Option<String>) -> Result<Changes, Error> {
        let all = dav::collections(Kind::Contacts)?;
        let default = all.iter().position(|c| !c.read_only);
        let books = all.iter().enumerate().map(|(i, c)| AddressBook {
            id: c.href.clone(),
            name: c.name.clone(),
            is_default: Some(i) == default,
            read_only: c.read_only,
        });
        let mut changes = Changes {
            books: books.collect(),
            contacts_reset: false,
            contacts: Vec::new(),
            removed_contacts: Vec::new(),
            state,
            more: false,
        };
        match dav::sync(&account, Kind::Contacts, &all, |_| true)? {
            None => changes.more = true,
            Some(copies) if changes.state.as_ref() != Some(&copies.state) => {
                changes.contacts = copies.objects()?.iter().filter_map(read).collect();
                changes.contacts_reset = true;
                changes.state = Some(copies.state);
            }
            Some(_) => {}
        }
        Ok(changes)
    }

    fn create(_: Account, book: String, person: Person) -> Result<String, Error> {
        let uid = ical::uid();
        let card = new(&uid, &person);
        dav::create(Kind::Contacts, &book, &uid, card.write())
    }

    fn update(_: Account, contact: String, person: Person, changed: Fields) -> Result<(), Error> {
        let gone = || Error::Failed("the contact is gone".to_owned());
        let (data, etag) = dav::get(&contact)?.ok_or_else(gone)?;
        let mut card = Block::parse(&data).ok_or_else(gone)?;
        write(&mut card, &person, changed);
        dav::put(Kind::Contacts, &contact, card.write(), etag.as_deref())
    }

    fn remove(_: Account, contact: String) -> Result<(), Error> {
        dav::delete(&contact)
    }
}

/// What Dockpost shows, and what says nothing about the person.
const SHOWN: [&str; 14] = [
    "VERSION", "PRODID", "UID", "REV", "FN", "N", "ORG", "TITLE", "EMAIL", "TEL", "ADR", "BDAY",
    "NOTE", "X-ABUID",
];

fn new(uid: &str, person: &Person) -> Block {
    let lines = [
        "VERSION:3.0",
        "PRODID:-//Dockpost//Dockpost//EN",
        &format!("UID:{uid}"),
    ];
    let mut card = Block::new("VCARD", lines.map(str::to_owned).to_vec());
    write(&mut card, person, Fields::all());
    card
}

/// Part `at` of a value such as a name, as people read it.
fn part(value: &str, at: usize) -> String {
    parts(value)
        .get(at)
        .map(|p| unescape(p).trim().to_owned())
        .unwrap_or_default()
}

fn label(property: &Property) -> Label {
    let types = property.types();
    let is = |name: &str| types.iter().any(|t| t == name);
    if property.name == "TEL" && (is("cell") || is("mobile") || is("iphone")) {
        Label::Mobile
    } else if is("work") {
        Label::Work
    } else if is("home") {
        Label::Home
    } else {
        Label::Other
    }
}

/// What a line for a mail address, a phone or a postal address holds, in the contract's order.
fn values(property: &Property) -> Vec<String> {
    match property.name.as_str() {
        // Street, postcode, town, region, country.
        "ADR" => [2, 5, 3, 4, 6].map(|at| part(property.value, at)).to_vec(),
        "TEL" => vec![property.text().trim_start_matches("tel:").trim().to_owned()],
        _ => vec![property.text().trim().to_owned()],
    }
}

/// The names a line had when it was read, by which a change finds it.
fn id(line: &str) -> String {
    format!("{:x}", hash(line))
}

fn read(object: &Object) -> Option<Contact> {
    let card = Block::parse(&object.data).filter(|card| card.name == "VCARD")?;
    let kind = card.text("KIND") + &card.text("X-ADDRESSBOOKSERVER-KIND");
    if kind.eq_ignore_ascii_case("group") {
        return None;
    }
    let mut person = Person {
        name: card.text("FN").trim().to_owned(),
        given: String::new(),
        surname: String::new(),
        company: String::new(),
        job_title: card.text("TITLE"),
        emails: Vec::new(),
        phones: Vec::new(),
        addresses: Vec::new(),
        birthday: card
            .get("BDAY")
            .and_then(|p| birthday(&p))
            .unwrap_or_default(),
        notes: card.text("NOTE"),
    };
    let mut more = card.get("BDAY").is_some() && person.birthday.is_empty();
    let rest = |value: &str, from: usize| parts(value).iter().skip(from).any(|p| !p.is_empty());
    for item in &card.items {
        let Item::Line(line) = item else {
            continue;
        };
        let property = Property::parse(line);
        match property.name.as_str() {
            "N" => {
                person.surname = part(property.value, 0);
                person.given = part(property.value, 1);
                more |= rest(property.value, 2);
            }
            "ORG" => {
                person.company = part(property.value, 0);
                more |= rest(property.value, 1);
            }
            "EMAIL" | "TEL" => {
                let entry = Entry {
                    id: id(line),
                    label: label(&property),
                    value: values(&property).remove(0),
                };
                if property.name == "TEL" {
                    person.phones.push(entry);
                } else {
                    person.emails.push(entry);
                }
            }
            "ADR" => {
                let [street, postcode, town, region, country] =
                    values(&property).try_into().ok()?;
                more |= parts(property.value).iter().take(2).any(|p| !p.is_empty());
                person.addresses.push(Postal {
                    id: id(line),
                    label: label(&property),
                    street,
                    postcode,
                    town,
                    region,
                    country,
                });
            }
            name => more |= !SHOWN.contains(&name) && !property.value.is_empty() || large(name),
        }
    }
    if person.name.is_empty() {
        let full = format!("{} {}", person.given, person.surname);
        let mail = || person.emails.first().map(|e| e.value.clone());
        let named = [full.trim().to_owned(), person.company.clone()];
        let named = named.into_iter().find(|n| !n.is_empty());
        person.name = named.or_else(mail).unwrap_or_default();
    }
    Some(Contact {
        id: object.href.clone(),
        book: object.collection.clone(),
        person,
        more,
    })
}

/// Pictures and sounds, of which the copy has only the name.
fn large(name: &str) -> bool {
    matches!(name, "PHOTO" | "LOGO" | "SOUND")
}

/// `1980-02-29`, or `--02-29` without the year, from any way to write it.
fn birthday(property: &Property) -> Option<String> {
    let value = property.value.split('T').next()?.trim();
    let (year, rest) = match value.strip_prefix("--") {
        Some(rest) => (None, rest),
        None => (Some(value.get(..4)?), value.get(4..)?),
    };
    let digits: String = rest.chars().filter(|c| *c != '-').collect();
    let number = |text: &str| text.bytes().all(|b| b.is_ascii_digit());
    if digits.len() != 4 || !number(&digits) || !year.is_none_or(number) {
        return None;
    }
    // How Apple says that the year is unknown.
    let omitted = property.param("X-APPLE-OMIT-YEAR");
    let year = year.filter(|y| *y != "1604" && Some(*y) != omitted);
    Some(format!(
        "{}-{}-{}",
        year.unwrap_or("-"),
        &digits[..2],
        &digits[2..]
    ))
}

fn write_birthday(card: &Block, birthday: &str) -> String {
    let new = card.text("VERSION").starts_with('4');
    match (birthday.strip_prefix("--"), new) {
        (_, true) => match birthday.strip_prefix("--") {
            Some(day) => format!("BDAY:--{}", day.replace('-', "")),
            None => format!("BDAY:{}", birthday.replace('-', "")),
        },
        (Some(day), false) => format!("BDAY;X-APPLE-OMIT-YEAR=1604:1604-{day}"),
        (None, false) => format!("BDAY:{birthday}"),
    }
}

/// Writes the fields that changed; all else in the card stays.
fn write(card: &mut Block, person: &Person, changed: Fields) {
    // Changes the first parts of a value such as a name.
    let compose = |card: &Block, name: &str, first: &[&str], least: usize| {
        let old = card.get(name).map_or("", |p| p.value).to_owned();
        let mut all: Vec<String> = parts(&old).iter().map(|p| (*p).to_owned()).collect();
        all.resize(all.len().max(least), String::new());
        for (part, new) in all.iter_mut().zip(first) {
            *part = escape(new);
        }
        all.join(";")
    };
    if changed.contains(Fields::NAME) {
        let value = compose(card, "N", &[&person.surname, &person.given], 5);
        card.remove(&["N"]);
        card.add([format!("N:{value}")]);
        ical::set(card, "FN", &person.name);
    }
    if changed.contains(Fields::COMPANY) {
        let value = compose(card, "ORG", &[&person.company], 1);
        card.remove(&["ORG"]);
        card.add((!value.is_empty()).then(|| format!("ORG:{value}")));
    }
    if changed.contains(Fields::JOB_TITLE) {
        ical::set(card, "TITLE", &person.job_title);
    }
    if changed.contains(Fields::NOTES) {
        ical::set(card, "NOTE", &person.notes);
    }
    if changed.contains(Fields::BIRTHDAY) {
        card.remove(&["BDAY"]);
        let line = (!person.birthday.is_empty()).then(|| write_birthday(card, &person.birthday));
        card.add(line);
    }
    let entries = |entries: &[Entry]| {
        let line = |e: &Entry| (e.id.clone(), e.label, vec![e.value.clone()]);
        entries.iter().map(line).collect()
    };
    if changed.contains(Fields::EMAILS) {
        replace(card, "EMAIL", entries(&person.emails));
    }
    if changed.contains(Fields::PHONES) {
        replace(card, "TEL", entries(&person.phones));
    }
    if changed.contains(Fields::ADDRESSES) {
        let line = |a: &Postal| {
            let values = [&a.street, &a.postcode, &a.town, &a.region, &a.country];
            (a.id.clone(), a.label, values.map(String::clone).to_vec())
        };
        replace(card, "ADR", person.addresses.iter().map(line).collect());
    }
    card.remove(&["REV"]);
    card.add([format!("REV:{}", ical::now())]);
}

/// Makes the lines with this name say what `wanted` says. A line that stays keeps its place and
/// what else belongs to it.
fn replace(card: &mut Block, name: &str, mut wanted: Vec<(String, Label, Vec<String>)>) {
    let mut lost = Vec::new();
    card.items.retain_mut(|item| {
        let Item::Line(line) = item else {
            return true;
        };
        let property = Property::parse(line);
        if property.name != name {
            return true;
        }
        let group = property.group.map(str::to_owned);
        let known = id(line);
        let Some(at) = wanted.iter().position(|(id, ..)| *id == known) else {
            lost.extend(group);
            return false;
        };
        let (_, new, values) = wanted.remove(at);
        let same = self::values(&property) == values;
        if new != label(&property) {
            // The label that someone wrote themselves is no longer true.
            lost.extend(group);
        } else if same {
            return true;
        }
        let value = if same {
            property.value.to_owned()
        } else {
            compose(&property, &values)
        };
        let mut types = property.types();
        if new != label(&property) {
            types.retain(|t| !["home", "work", "cell", "mobile", "iphone"].contains(&t.as_str()));
            types.extend(type_of(new));
        }
        *line = property.with(&types, &value);
        true
    });
    card.items.retain(|item| match item {
        Item::Line(line) => {
            let property = Property::parse(line);
            let group = property.group.is_some_and(|g| lost.iter().any(|l| l == g));
            !(group && property.name == "X-ABLABEL")
        }
        Item::Block(_) => true,
    });
    let empty = Property::parse(name);
    card.add(wanted.into_iter().map(|(_, label, values)| {
        empty.with(
            &type_of(label).into_iter().collect::<Vec<_>>(),
            &compose(&empty, &values),
        )
    }));
}

fn type_of(label: Label) -> Option<String> {
    let name = match label {
        Label::Home => "home",
        Label::Work => "work",
        Label::Mobile => "cell",
        Label::Other => return None,
    };
    Some(name.to_owned())
}

/// The value of a line with these `values`, and the rest from the line as it was.
fn compose(property: &Property, values: &[String]) -> String {
    match (property.name.as_str(), values) {
        ("ADR", [street, postcode, town, region, country]) => {
            let old = parts(property.value);
            let kept = |at: usize| old.get(at).copied().unwrap_or_default().to_owned();
            let new = [street, town, region, postcode, country].map(|v| escape(v));
            [kept(0), kept(1)]
                .into_iter()
                .chain(new)
                .collect::<Vec<_>>()
                .join(";")
        }
        ("TEL", [number]) if property.value.starts_with("tel:") => {
            format!("tel:{}", number.replace(char::is_whitespace, "-"))
        }
        _ => escape(&values.concat()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARD: &str = "BEGIN:VCARD\r\nVERSION:3.0\r\nUID:1\r\nN:Doe;Jane;Q.;;\r\nFN:Jane Doe\r\nORG:Example\\; Ltd;Sales\r\nitem1.EMAIL;TYPE=INTERNET;X-KEEP=1:jane@example.com\r\nitem1.X-ABLabel:School\r\nEMAIL;TYPE=WORK:jane@work.example.com\r\nTEL;TYPE=CELL,VOICE:+49 170 1\r\nADR;TYPE=HOME:;Back door;Main St 1;Town;;12345;Germany\r\nBDAY;X-APPLE-OMIT-YEAR=1604:1604-02-29\r\nCATEGORIES:Friends\r\nPHOTO;ENCODING=b:AAAA\r\nEND:VCARD\r\n";

    fn read(card: &Block) -> Contact {
        let object = Object {
            href: "h".into(),
            collection: "c".into(),
            data: card.write(),
        };
        super::read(&object).unwrap()
    }

    #[test]
    fn reads_a_card() {
        let contact = read(&Block::parse(CARD).unwrap());
        let person = &contact.person;

        assert_eq!(
            [
                &person.name,
                &person.given,
                &person.surname,
                &person.company,
                &person.birthday
            ],
            ["Jane Doe", "Jane", "Doe", "Example; Ltd", "--02-29"]
        );
        let labels: Vec<_> = person.emails.iter().map(|e| e.label).collect();
        assert_eq!(labels, [Label::Other, Label::Work]);
        assert_eq!(person.phones[0].label, Label::Mobile);
        let home = &person.addresses[0];
        assert_eq!(
            [&home.street, &home.postcode, &home.town, &home.country],
            ["Main St 1", "12345", "Town", "Germany"]
        );
        assert!(contact.more);
        let group = CARD.replace("UID:1", "X-ADDRESSBOOKSERVER-KIND:group");
        let group = Object {
            href: String::new(),
            collection: String::new(),
            data: group,
        };
        assert!(super::read(&group).is_none());
    }

    #[test]
    fn a_change_touches_only_what_it_names() {
        let mut card = Block::parse(CARD).unwrap();
        let mut person = read(&card).person;
        person.emails[0].value = "jane@example.org".into();
        person.emails.remove(1);
        person.emails.push(Entry {
            id: String::new(),
            label: Label::Home,
            value: "j@example.net".into(),
        });
        person.addresses[0].town = "City, South".into();
        person.notes = "not named, so not written".into();
        write(&mut card, &person, Fields::EMAILS | Fields::ADDRESSES);
        let text = card.write();

        for kept in [
            "N:Doe;Jane;Q.;;",
            "ORG:Example\\; Ltd;Sales",
            "item1.EMAIL;X-KEEP=1;TYPE=internet:jane@example.org",
            "item1.X-ABLabel:School",
            "EMAIL;TYPE=home:j@example.net",
            "TEL;TYPE=CELL,VOICE:+49 170 1",
            "ADR;TYPE=home:;Back door;Main St 1;City\\, South;;12345;Germany",
            "PHOTO;ENCODING=b:AAAA",
            "CATEGORIES:Friends",
        ] {
            assert!(text.contains(kept), "{kept} lost in {text}");
        }
        assert!(!text.contains("work.example.com") && !text.contains("NOTE"));

        let mut person = read(&card).person;
        person.emails[0].label = Label::Work;
        (person.given, person.name) = ("Janet".into(), "Janet Doe".into());
        person.birthday = "1980-02-29".into();
        write(
            &mut card,
            &person,
            Fields::EMAILS | Fields::NAME | Fields::BIRTHDAY,
        );
        let text = card.write();
        assert!(
            text.contains("N:Doe;Janet;Q.;;") && !text.contains("X-ABLabel"),
            "{text}"
        );
        assert_eq!(read(&card).person.emails[0].label, Label::Work);
        assert_eq!(read(&card).person.birthday, "1980-02-29");
    }

    #[test]
    fn a_new_card_reads_as_written() {
        let person = Person {
            name: "Ann, the first".into(),
            given: "Ann".into(),
            surname: String::new(),
            company: String::new(),
            job_title: "Baker".into(),
            emails: Vec::new(),
            phones: vec![Entry {
                id: String::new(),
                label: Label::Mobile,
                value: "+1 5".into(),
            }],
            addresses: Vec::new(),
            birthday: "--12-24".into(),
            notes: "Two\nlines".into(),
        };
        let card = new("2", &person);
        let contact = read(&card);
        assert!(!contact.more);
        let found = contact.person;
        assert_eq!(
            [
                &found.name,
                &found.given,
                &found.job_title,
                &found.birthday,
                &found.notes
            ],
            [
                &person.name,
                &person.given,
                &person.job_title,
                &person.birthday,
                &person.notes
            ]
        );
        assert_eq!(
            (found.phones[0].label, found.phones[0].value.as_str()),
            (Label::Mobile, "+1 5")
        );

        let card = Block::parse(
            "BEGIN:VCARD\nVERSION:4.0\nFN:X\nBDAY:--1224\nTEL;VALUE=uri:tel:+1-5\nEND:VCARD",
        )
        .unwrap();
        let found = read(&card).person;
        assert_eq!(
            (found.birthday.as_str(), found.phones[0].value.as_str()),
            ("--12-24", "+1-5")
        );
    }
}
