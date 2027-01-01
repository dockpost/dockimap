//! The people of an event: its organizer and its guests (RFC 5545, section 3.8.4).

use crate::content::{Block, Item, Property};
use crate::exports::dockpost::provider::calendar_guests::{
    Attendee, Invited, Meeting, Person, Response,
};

/// The address of an organizer or a guest, in small letters.
fn address(property: &Property) -> Option<String> {
    let value = property.value.trim();
    let scheme = value.get(..7).filter(|s| s.eq_ignore_ascii_case("mailto:"));
    let address = scheme.map(|_| &value[7..]).or(property.param("EMAIL"))?;
    address.contains('@').then(|| address.to_lowercase())
}

fn person(property: &Property) -> Option<Person> {
    Some(Person {
        name: property
            .param("CN")
            .filter(|n| !n.is_empty())
            .map(str::to_owned),
        email: address(property)?,
    })
}

/// Who takes part in an event; `None` without guests. `own` is the user's address.
pub fn meeting(event: &Block, id: &str, own: &str) -> Option<Meeting> {
    let organizer = event.get("ORGANIZER").as_ref().and_then(person);
    let host = organizer.as_ref().map(|o| o.email.clone());
    let guests = event.properties().filter(|p| p.name == "ATTENDEE");
    let guests: Vec<Attendee> = guests
        .filter_map(|guest| {
            let answer = guest.param("PARTSTAT").unwrap_or_default();
            Some(Attendee {
                person: person(&guest).filter(|p| Some(&p.email) != host.as_ref())?,
                response: match answer.to_ascii_uppercase().as_str() {
                    "ACCEPTED" => Response::Accepted,
                    "TENTATIVE" => Response::Tentative,
                    "DECLINED" => Response::Declined,
                    _ => Response::None,
                },
            })
        })
        .collect();
    (!guests.is_empty()).then(|| Meeting {
        event: id.to_owned(),
        mine: host.is_none_or(|host| host.eq_ignore_ascii_case(own)),
        organizer,
        guests,
    })
}

fn line(name: &str, person: &Person, params: &str) -> String {
    let called = person.name.as_ref().filter(|n| !n.is_empty());
    let called = called.map(|n| format!(";CN=\"{}\"", n.replace('"', "'")));
    format!(
        "{name}{}{params}:mailto:{}",
        called.unwrap_or_default(),
        person.email
    )
}

/// Gives every event of a file these guests. Those who stay keep their answers. If the server does
/// not invite them, it is asked to leave them alone (RFC 6638, section 7.1).
pub fn invite(file: &mut Block, invited: &Invited, server_invites: bool) {
    let host = invited.organizer.email.to_lowercase();
    let wanted: Vec<String> = (invited.guests.iter())
        .map(|g| g.email.to_lowercase())
        .collect();
    let agent = if server_invites {
        ""
    } else {
        ";SCHEDULE-AGENT=CLIENT"
    };
    for event in file.blocks_mut("VEVENT") {
        if wanted.is_empty() {
            event.remove(&["ORGANIZER", "ATTENDEE"]);
            continue;
        }
        let mut known = Vec::new();
        event.items.retain(|item| {
            let Item::Line(line) = item else { return true };
            let property = Property::parse(line);
            if property.name != "ATTENDEE" {
                return true;
            }
            let email = address(&property).unwrap_or_default();
            let stays = (email == host || wanted.contains(&email)) && !known.contains(&email);
            known.push(email);
            stays
        });
        if event.get("ORGANIZER").is_none() {
            event.add([line("ORGANIZER", &invited.organizer, "")]);
        }
        if !known.contains(&host) {
            event.add([line("ATTENDEE", &invited.organizer, ";PARTSTAT=ACCEPTED")]);
        }
        let asks = format!(";PARTSTAT=NEEDS-ACTION;RSVP=TRUE{agent}");
        let new = (invited.guests.iter()).filter(|g| !known.contains(&g.email.to_lowercase()));
        event.add(new.map(|g| line("ATTENDEE", g, &asks)).collect::<Vec<_>>());
    }
}

/// Takes the guests' answers back, as they were to another time, if the event is the user's.
pub fn ask_again(event: &mut Block, own: &str) {
    let host = event.get("ORGANIZER").as_ref().and_then(address);
    if !host.is_some_and(|host| host.eq_ignore_ascii_case(own)) {
        return;
    }
    for item in &mut event.items {
        let Item::Line(line) = item else { continue };
        let property = Property::parse(line);
        if property.name == "ATTENDEE"
            && address(&property).is_some_and(|a| !a.eq_ignore_ascii_case(own))
        {
            let set = property.with_param("PARTSTAT", "NEEDS-ACTION");
            *line = Property::parse(&set).with_param("RSVP", "TRUE");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(name: &str, email: &str) -> Person {
        Person {
            name: Some(name.to_owned()).filter(|n| !n.is_empty()),
            email: email.to_owned(),
        }
    }

    fn invited(guests: &[&str]) -> Invited {
        Invited {
            organizer: person("Jane: \"J\"", "Jane@example.com"),
            guests: guests.iter().map(|g| person("", g)).collect(),
        }
    }

    fn event(file: &Block) -> &Block {
        file.blocks("VEVENT").next().unwrap()
    }

    #[test]
    fn guests_come_stay_with_their_answers_and_go() {
        let text = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:1\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let mut file = Block::parse(text).unwrap();
        assert!(meeting(event(&file), "1", "jane@example.com").is_none());

        invite(&mut file, &invited(&["Sam@example.com"]), false);
        let text = file.write().replace("\r\n ", "");
        assert!(text.contains(
            "ATTENDEE;PARTSTAT=NEEDS-ACTION;RSVP=TRUE;SCHEDULE-AGENT=CLIENT:mailto:Sam@example.com"
        ));
        assert!(text.contains("ORGANIZER;CN=\"Jane: 'J'\":mailto:Jane@example.com"));

        let answered = text.replace("NEEDS-ACTION", "ACCEPTED");
        let mut file = Block::parse(&answered).unwrap();
        let more = invited(&["sam@example.com", "alex@example.com"]);
        invite(&mut file, &more, true);
        let found = meeting(event(&file), "1", "jane@example.com").unwrap();
        let answers: Vec<_> = (found.guests.iter())
            .map(|g| (g.person.email.as_str(), g.response == Response::Accepted))
            .collect();
        assert_eq!(
            answers,
            [("sam@example.com", true), ("alex@example.com", false)]
        );
        assert!(found.mine && !meeting(event(&file), "1", "alex@example.com").unwrap().mine);

        let id = file.blocks_mut("VEVENT").next().unwrap();
        ask_again(id, "sam@example.com");
        assert!(
            file.write()
                .replace("\r\n ", "")
                .contains("PARTSTAT=ACCEPTED;RSVP")
        );
        ask_again(
            file.blocks_mut("VEVENT").next().unwrap(),
            "jane@example.com",
        );
        let found = meeting(event(&file), "1", "jane@example.com").unwrap();
        assert!(found.guests.iter().all(|g| g.response == Response::None));

        invite(&mut file, &invited(&[]), true);
        assert!(!file.write().contains("mailto"));
    }
}
