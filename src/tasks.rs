//! Tasks over CalDAV: the `VTODO`s in the account's calendars.

use crate::Error;
use crate::content::Block;
use crate::dav::{self, Kind, Object};
use crate::exports::dockpost::provider::tasks_store::{
    self, Account, Changes, Details, Task, TaskList,
};
use crate::ical::{self, Moment};

impl tasks_store::Guest for crate::Imap {
    fn sync(account: Account, state: Option<String>) -> Result<Changes, Error> {
        let all = dav::collections(Kind::Calendars)?;
        // The contract knows no lists that are only read, so changes there fail with a message.
        let lists: Vec<_> = all.iter().filter(|c| c.takes("VTODO")).collect();
        let default = lists.iter().position(|c| !c.read_only);
        let lists = lists.iter().enumerate().map(|(i, c)| TaskList {
            id: c.href.clone(),
            name: c.name.clone(),
            is_default: Some(i) == default,
        });
        let mut changes = Changes {
            lists: lists.collect(),
            tasks_reset: false,
            tasks: Vec::new(),
            removed_tasks: Vec::new(),
            state,
            more: false,
        };
        match dav::sync(&account, Kind::Calendars, &all, |c| c.takes("VTODO"))? {
            None => changes.more = true,
            Some(copies) if changes.state.as_ref() != Some(&copies.state) => {
                changes.tasks = copies.objects()?.iter().filter_map(read).collect();
                changes.tasks_reset = true;
                changes.state = Some(copies.state);
            }
            Some(_) => {}
        }
        Ok(changes)
    }

    fn create(_: Account, details: Details) -> Result<String, Error> {
        let uid = ical::uid();
        let lines = vec![format!("UID:{uid}"), format!("CREATED:{}", ical::now())];
        let mut todo = Block::new("VTODO", lines);
        write(&mut todo, &details);
        dav::create(
            Kind::Calendars,
            &details.list_id,
            &uid,
            ical::file(todo, None),
        )
    }

    fn update(_: Account, _: String, task: String, details: Details) -> Result<(), Error> {
        let gone = || Error::Failed("the task is gone".to_owned());
        let (data, etag) = dav::get(&task)?.ok_or_else(gone)?;
        let mut file = Block::parse(&data).ok_or_else(gone)?;
        write(file.blocks_mut("VTODO").next().ok_or_else(gone)?, &details);
        dav::put(Kind::Calendars, &task, file.write(), etag.as_deref())
    }

    fn remove(_: Account, _: String, task: String) -> Result<(), Error> {
        dav::delete(&task)
    }
}

fn is_important(todo: &Block) -> bool {
    matches!(todo.text("PRIORITY").trim().parse::<u8>(), Ok(1..=4))
}

fn is_done(todo: &Block) -> bool {
    todo.text("STATUS").eq_ignore_ascii_case("COMPLETED") || todo.get("COMPLETED").is_some()
}

fn due(todo: &Block, zones: &str) -> Option<String> {
    let due = Moment::read(&todo.get("DUE")?, zones)?;
    Some(due.local().date().to_string())
}

fn read(object: &Object) -> Option<Task> {
    let file = Block::parse(&object.data)?;
    let todo = file.blocks("VTODO").next()?;
    Some(Task {
        id: object.href.clone(),
        list_id: object.collection.clone(),
        title: todo.text("SUMMARY"),
        notes: todo.text("DESCRIPTION"),
        due: due(todo, &ical::zones(&file)),
        done: is_done(todo),
        important: is_important(todo),
    })
}

/// Writes what Dockpost shows into a task; all else in it stays.
fn write(todo: &mut Block, details: &Details) {
    ical::set(todo, "SUMMARY", &details.title);
    ical::set(todo, "DESCRIPTION", &details.notes);
    // The same day keeps its time.
    if due(todo, "") != details.due {
        // A start after the end, or of another kind, would make the task invalid.
        todo.remove(&["DUE", "DURATION", "DTSTART"]);
        let due = details.due.as_deref().and_then(ical::date);
        todo.add(due.map(|due| due.write("DUE")));
    }
    if is_important(todo) != details.important {
        todo.remove(&["PRIORITY"]);
        todo.add(details.important.then(|| "PRIORITY:1".to_owned()));
    }
    if is_done(todo) != details.done || todo.get("STATUS").is_none() {
        todo.remove(&["STATUS", "COMPLETED", "PERCENT-COMPLETE"]);
        if details.done {
            let completed = format!("COMPLETED:{}", ical::now());
            let done = ["STATUS:COMPLETED", "PERCENT-COMPLETE:100", &completed];
            todo.add(done.map(str::to_owned));
        } else {
            todo.add(["STATUS:NEEDS-ACTION".to_owned()]);
        }
    }
    ical::touch(todo);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_keeps_what_dockpost_does_not_know() {
        let data = "BEGIN:VCALENDAR\r\nBEGIN:VTODO\r\nUID:1\r\nDTSTAMP:20261201T080000Z\r\nSUMMARY:Pay\\, today\r\nDUE;TZID=Europe/Berlin:20261224T170000\r\nPRIORITY:9\r\nX-CUSTOM:kept\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nEND:VALARM\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
        let read = |data: String| {
            let object = Object {
                href: "h".into(),
                collection: "c".into(),
                data,
            };
            super::read(&object).unwrap()
        };
        let task = read(data.to_owned());
        assert_eq!(
            (task.title.as_str(), task.due.as_deref()),
            ("Pay, today", Some("2026-12-24"))
        );
        assert!(!task.done && !task.important);

        let mut details = Details {
            list_id: "c".into(),
            title: task.title,
            notes: "Now".into(),
            due: task.due,
            done: true,
            important: false,
            time_zone: None,
        };
        let mut file = Block::parse(data).unwrap();
        write(file.blocks_mut("VTODO").next().unwrap(), &details);
        let text = file.write();
        for kept in [
            "X-CUSTOM:kept",
            "PRIORITY:9",
            "T170000",
            "ACTION:DISPLAY",
            "UID:1",
        ] {
            assert!(text.contains(kept), "{kept} lost in {text}");
        }
        assert_eq!(text.matches("DTSTAMP").count(), 1);
        let task = read(text);
        assert!(task.done && task.notes == "Now");

        (details.done, details.important, details.due) = (false, true, None);
        write(file.blocks_mut("VTODO").next().unwrap(), &details);
        let task = read(file.write());
        assert!(!task.done && task.important && task.due.is_none());
    }
}
