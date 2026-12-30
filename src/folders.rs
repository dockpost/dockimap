//! The account's folders: their names, their places in the tree and what they are for.

use crate::exports::dockpost::provider::mail_store::{Mailbox, Role};
use crate::parse::{Value, decode_name, encode_name, field};
use crate::session::{Session, quote};
use crate::store::Store;
use crate::{Error, store};

pub const ROLES: [Role; 6] = [
    Role::Inbox,
    Role::Sent,
    Role::Drafts,
    Role::Archive,
    Role::Junk,
    Role::Trash,
];

#[derive(Debug, Clone, Default)]
pub struct Status {
    pub messages: i64,
    pub unseen: i64,
    pub next: i64,
    pub validity: i64,
    pub modseq: i64,
}

#[derive(Debug, Clone)]
pub struct Folder {
    /// As the server names it.
    pub path: String,
    pub delimiter: Option<String>,
    flags: Vec<String>,
    pub role: Option<Role>,
    /// Missing for a folder that only holds others.
    pub status: Option<Status>,
}

impl Folder {
    fn is(&self, flag: &str) -> bool {
        self.flags.iter().any(|f| f.eq_ignore_ascii_case(flag))
    }

    pub fn selectable(&self) -> bool {
        !self.is("\\Noselect") && !self.is("\\NonExistent")
    }

    fn parent(&self) -> Option<&str> {
        let delimiter = self.delimiter.as_deref().filter(|d| !d.is_empty())?;
        self.path.rsplit_once(delimiter).map(|(parent, _)| parent)
    }

    fn name(&self) -> String {
        if self.role == Some(Role::Inbox) {
            return "Inbox".to_owned();
        }
        let name = match self.delimiter.as_deref().filter(|d| !d.is_empty()) {
            Some(delimiter) => self.path.rsplit(delimiter).next().unwrap_or(&self.path),
            None => &self.path,
        };
        decode_name(name)
    }
}

/// Names of folders on servers that do not say what they are for.
const NAMES: [(Role, &[&str]); 5] = [
    (
        Role::Sent,
        &[
            "sent",
            "sent mail",
            "sent messages",
            "sent items",
            "gesendet",
            "gesendete objekte",
            "gesendete elemente",
            "envoyés",
            "enviados",
            "inviati",
            "verzonden",
            "outbox",
        ],
    ),
    (
        Role::Drafts,
        &[
            "drafts",
            "draft",
            "entwürfe",
            "entwurf",
            "brouillons",
            "borradores",
            "bozze",
            "concepten",
        ],
    ),
    (
        Role::Archive,
        &[
            "archive", "archives", "archiv", "archivo", "archivio", "archief",
        ],
    ),
    (
        Role::Junk,
        &[
            "junk",
            "spam",
            "junk e-mail",
            "junk mail",
            "bulk mail",
            "spamverdacht",
            "unbekannt",
            "indésirables",
        ],
    ),
    (
        Role::Trash,
        &[
            "trash",
            "deleted messages",
            "deleted items",
            "deleted",
            "papierkorb",
            "gelöscht",
            "gelöschte objekte",
            "gelöschte elemente",
            "corbeille",
            "papelera",
            "cestino",
            "prullenbak",
        ],
    ),
];

/// All folders with their counts, those with a role first.
pub fn list(session: &mut Session) -> Result<Vec<Folder>, Error> {
    let items = if session.can("CONDSTORE") || session.can("QRESYNC") {
        "(MESSAGES UNSEEN UIDNEXT UIDVALIDITY HIGHESTMODSEQ)"
    } else {
        "(MESSAGES UNSEEN UIDNEXT UIDVALIDITY)"
    };
    let at_once = session.can("LIST-EXTENDED") && session.can("LIST-STATUS");
    let command = match (at_once, session.can("SPECIAL-USE")) {
        (true, true) => format!("LIST \"\" \"*\" RETURN (SPECIAL-USE STATUS {items})"),
        (true, false) => format!("LIST \"\" \"*\" RETURN (STATUS {items})"),
        _ => "LIST \"\" \"*\"".to_owned(),
    };
    let answer = session.command(&command)?;
    let mut folders: Vec<_> = answer.of("LIST").filter_map(listed).collect();
    let mut statuses: Vec<_> = answer.of("STATUS").filter_map(status).collect();
    if !at_once {
        let commands: Vec<_> = folders
            .iter()
            .filter(|f| f.selectable())
            .map(|f| format!("STATUS {} {items}", quote(&f.path)))
            .collect();
        for commands in commands.chunks(50) {
            // One that went away in the meantime is no reason to give up on the others.
            for answer in session.commands(commands)?.into_iter().flatten() {
                statuses.extend(answer.of("STATUS").filter_map(status));
            }
        }
    }
    let gmail = session.gmail();
    // Views of other folders' messages, which would show each of them twice.
    folders.retain(|f| !f.is("\\Flagged") && !f.is("\\Important") && (gmail || !f.is("\\All")));
    for folder in &mut folders {
        let status = statuses.iter().find(|(path, _)| *path == folder.path);
        folder.status = status
            .map(|(_, s)| s.clone())
            .filter(|_| folder.selectable());
    }
    assign_roles(&mut folders);
    folders.sort_by_key(|f| {
        let role = ROLES.iter().position(|r| Some(*r) == f.role);
        (role.unwrap_or(ROLES.len()), f.path.clone())
    });
    folders.dedup_by(|a, b| a.path == b.path);
    Ok(folders)
}

fn listed(line: &[Value]) -> Option<Folder> {
    let path = line.get(2)?.text()?;
    let inbox = path.eq_ignore_ascii_case("INBOX");
    Some(Folder {
        path: if inbox { "INBOX".to_owned() } else { path },
        delimiter: line.get(1)?.text(),
        flags: line
            .first()?
            .list()
            .iter()
            .filter_map(Value::text)
            .collect(),
        role: inbox.then_some(Role::Inbox),
        status: None,
    })
}

fn status(line: &[Value]) -> Option<(String, Status)> {
    let path = line.first()?.text()?;
    let counts = line.get(1)?.list();
    let count = |name| field(counts, name).and_then(Value::number).unwrap_or(0) as i64;
    let path = if path.eq_ignore_ascii_case("INBOX") {
        "INBOX".to_owned()
    } else {
        path
    };
    Some((
        path,
        Status {
            messages: count("MESSAGES"),
            unseen: count("UNSEEN"),
            next: count("UIDNEXT"),
            validity: count("UIDVALIDITY"),
            modseq: count("HIGHESTMODSEQ"),
        },
    ))
}

fn assign_roles(folders: &mut [Folder]) {
    let flags = [
        (Role::Sent, "\\Sent"),
        (Role::Drafts, "\\Drafts"),
        (Role::Archive, "\\Archive"),
        (Role::Junk, "\\Junk"),
        (Role::Trash, "\\Trash"),
        // Gmail's archive is everything that is not in the inbox.
        (Role::Archive, "\\All"),
    ];
    let give = |folders: &mut [Folder], role: Role, fits: &dyn Fn(&Folder) -> bool| {
        if folders.iter().any(|f| f.role == Some(role)) {
            return;
        }
        let free = |f: &&mut Folder| f.role.is_none() && f.selectable() && fits(f);
        if let Some(folder) = folders.iter_mut().find(free) {
            folder.role = Some(role);
        }
    };
    for (role, flag) in flags {
        give(folders, role, &|f| f.is(flag));
    }
    for (role, names) in NAMES {
        for name in names {
            give(folders, role, &|f| f.name().to_lowercase() == *name);
        }
    }
}

/// What every folder's path begins with on servers that keep all of them inside the inbox.
pub fn prefix(folders: &[Folder]) -> String {
    let delimiter = folders.iter().find_map(|f| f.delimiter.clone());
    let prefix = format!("INBOX{}", delimiter.unwrap_or_default());
    let mut others = folders
        .iter()
        .filter(|f| f.role != Some(Role::Inbox))
        .peekable();
    if prefix.len() > 5 && others.peek().is_some() && others.all(|f| f.path.starts_with(&prefix)) {
        prefix
    } else {
        String::new()
    }
}

/// Whether a folder is worth showing: it holds messages, or others that need a place in the tree.
/// Gmail's `[Gmail]` only holds folders with a role, which have places of their own.
fn shown(folders: &[Folder], folder: &Folder) -> bool {
    let mut inside = folders
        .iter()
        .filter(|f| f.role.is_none() && f.parent() == Some(&folder.path));
    folder.selectable() || inside.any(|f| shown(folders, f))
}

/// The folders as the core knows them, by the provider's IDs.
pub fn mailboxes(folders: &[Folder], known: &[store::Folder]) -> Vec<Mailbox> {
    let id = |path: &str| {
        known
            .iter()
            .find(|k| k.path == path)
            .map(|k| k.id.to_string())
    };
    let prefix = prefix(folders);
    let folders: Vec<_> = folders.iter().filter(|f| shown(folders, f)).collect();
    let inside = |parent: &&str| {
        (prefix.is_empty() || *parent != "INBOX") && folders.iter().any(|f| f.path == *parent)
    };
    folders
        .iter()
        .enumerate()
        .filter_map(|(i, f)| {
            let status = f.status.clone().unwrap_or_default();
            Some(Mailbox {
                id: id(&f.path)?,
                name: f.name(),
                parent: f.parent().filter(inside).and_then(id),
                role: f.role,
                sort_order: i as u32,
                total: status.messages.max(0) as u64,
                unread: status.unseen.max(0) as u64,
            })
        })
        .collect()
}

/// The path of the folder with this role; creates one if there is none.
pub fn with_role(session: &mut Session, role: Role) -> Result<String, Error> {
    let folders = list(session)?;
    if let Some(folder) = folders.iter().find(|f| f.role == Some(role)) {
        return Ok(folder.path.clone());
    }
    let name = match role {
        Role::Drafts => "Drafts",
        Role::Trash => "Trash",
        _ => "Sent",
    };
    let path = format!("{}{name}", prefix(&folders));
    make(session, &path)?;
    Ok(path)
}

fn make(session: &mut Session, path: &str) -> Result<(), Error> {
    session.command(&format!("CREATE {}", quote(path)))?;
    // Other clients show only what is subscribed.
    let _ = session.command(&format!("SUBSCRIBE {}", quote(path)));
    Ok(())
}

/// The path `name` has inside `parent`, or at the top.
fn path(
    folders: &[Folder],
    store: &Store,
    name: &str,
    parent: Option<&str>,
) -> Result<String, Error> {
    let delimiter = folders
        .iter()
        .find_map(|f| f.delimiter.clone())
        .unwrap_or_default();
    if name.trim().is_empty() || (!delimiter.is_empty() && name.contains(&delimiter)) {
        return Err(Error::Failed(format!(
            "a folder's name cannot be empty or contain {delimiter:?} on this server"
        )));
    }
    let name = encode_name(name.trim());
    let Some(parent) = parent else {
        return Ok(format!("{}{name}", prefix(folders)));
    };
    let parent = known(store, parent)?;
    if delimiter.is_empty() {
        return Err(Error::Failed(
            "this server has no folders in folders".into(),
        ));
    }
    Ok(format!("{}{delimiter}{name}", parent.path))
}

fn known(store: &Store, id: &str) -> Result<store::Folder, Error> {
    let gone = || Error::Failed("the folder is no longer there".into());
    store.folder(id)?.ok_or_else(gone)
}

pub fn create(store: &Store, name: &str, parent: Option<&str>) -> Result<String, Error> {
    let mut session = Session::open()?;
    let folders = list(&mut session)?;
    let path = path(&folders, store, name, parent)?;
    make(&mut session, &path)?;
    Ok(store.add_folder(&path)?.to_string())
}

pub fn rename(store: &Store, id: &str, name: &str) -> Result<(), Error> {
    let mut session = Session::open()?;
    let folders = list(&mut session)?;
    let old = known(store, id)?.path;
    let parent = folders
        .iter()
        .find(|f| f.path == old)
        .and_then(Folder::parent);
    let delimiter = folders
        .iter()
        .find_map(|f| f.delimiter.clone())
        .unwrap_or_default();
    // Checked and encoded at the top, then put where it was.
    let leaf = path(&folders, store, name, None)?;
    let leaf = leaf.strip_prefix(&prefix(&folders)).unwrap_or(&leaf);
    let new = match parent {
        Some(parent) => format!("{parent}{delimiter}{leaf}"),
        None => leaf.to_owned(),
    };
    relocate(&mut session, store, &folders, &old, &new)
}

pub fn reparent(store: &Store, id: &str, parent: Option<&str>) -> Result<String, Error> {
    let mut session = Session::open()?;
    let folders = list(&mut session)?;
    let old = known(store, id)?.path;
    let name = folders.iter().find(|f| f.path == old).map(Folder::name);
    let name = name.ok_or_else(|| Error::Failed("the folder is no longer there".into()))?;
    let new = path(&folders, store, &name, parent)?;
    relocate(&mut session, store, &folders, &old, &new)?;
    Ok(id.to_owned())
}

/// Renames on the server and here, with the folders inside, so every ID stays.
fn relocate(
    session: &mut Session,
    store: &Store,
    folders: &[Folder],
    old: &str,
    new: &str,
) -> Result<(), Error> {
    if old == new {
        return Ok(());
    }
    session.command(&format!("RENAME {} {}", quote(old), quote(new)))?;
    for (known, path) in inside(store, folders, old)? {
        let _ = session.command(&format!("UNSUBSCRIBE {}", quote(&path)));
        let path = format!("{new}{}", &path[old.len()..]);
        let _ = session.command(&format!("SUBSCRIBE {}", quote(&path)));
        store.rename_folder(known, &path)?;
    }
    Ok(())
}

/// The folder at `path` and all inside it, by ID, the outer ones first.
fn inside(store: &Store, folders: &[Folder], path: &str) -> Result<Vec<(i64, String)>, Error> {
    let delimiter = folders
        .iter()
        .find_map(|f| f.delimiter.clone())
        .unwrap_or_default();
    let below = format!("{path}{delimiter}");
    let mut found: Vec<_> = store
        .folders()?
        .into_iter()
        .filter(|f| f.path == path || (!delimiter.is_empty() && f.path.starts_with(&below)))
        .map(|f| (f.id, f.path))
        .collect();
    found.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(found)
}

pub fn remove(store: &Store, id: &str) -> Result<(), Error> {
    let Some(folder) = store.folder(id)? else {
        return Ok(());
    };
    let mut session = Session::open()?;
    let folders = list(&mut session)?;
    // Servers keep a folder that has others inside, so those go first.
    for (_, path) in inside(store, &folders, &folder.path)?.into_iter().rev() {
        if !folders.iter().any(|f| f.path == path) {
            continue;
        }
        let _ = session.command(&format!("UNSUBSCRIBE {}", quote(&path)));
        session.command(&format!("DELETE {}", quote(&path)))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leaves_out_folders_that_only_hold_special_ones() {
        let folder = |path: &str, flags: &[&str], role| Folder {
            path: path.to_owned(),
            delimiter: Some("/".to_owned()),
            flags: flags.iter().map(|&f| f.to_owned()).collect(),
            role,
            status: None,
        };
        let folders = [
            folder("INBOX", &[], Some(Role::Inbox)),
            folder("[Gmail]", &["\\Noselect"], None),
            folder("[Gmail]/Trash", &[], Some(Role::Trash)),
            folder("[Gmail]/Trash/Old", &[], None),
            folder("Work", &["\\Noselect"], None),
            folder("Work/2026", &["\\Noselect"], None),
            folder("Work/2026/Bills", &[], None),
        ];
        let known: Vec<_> = (1..)
            .zip(&folders)
            .map(|(id, f)| store::Folder {
                id,
                path: f.path.clone(),
                ..Default::default()
            })
            .collect();
        let told: Vec<_> = mailboxes(&folders, &known)
            .into_iter()
            .map(|m| (m.name, m.parent))
            .collect();
        let parent = |id: &str| Some(id.to_owned());
        assert_eq!(
            told,
            [
                ("Inbox".to_owned(), None),
                ("Trash".to_owned(), None),
                ("Old".to_owned(), parent("3")),
                ("Work".to_owned(), None),
                ("2026".to_owned(), parent("5")),
                ("Bills".to_owned(), parent("6")),
            ]
        );
    }
}
