//! What the provider remembers: which message on the server each of its own IDs stands for.
//!
//! IMAP numbers messages per folder, so a moved message gets a new number. The provider gives
//! each email an ID that stays, and keeps its places: the folders it is in, and its UID there.
//! Every change to an email takes the next number in `change`, so a sync can say what the core
//! has not seen yet. Older mail, which is taken in page by page, counts downwards from zero.
//!
//! The core may run several calls at once on this database, so each statement stands alone.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher as _, RandomState};

use serde_json::json;

use crate::Error;
use crate::dockpost::provider::database::{self, Value};
use crate::exports::dockpost::provider::mail_store::Account;

/// Raised when the tables change: the provider then starts over.
const VERSION: i64 = 1;

const TABLES: [&str; 13] = [
    // `top` and `bottom`: the outermost change numbers ever given. None is given twice, even once
    // no email has it any more: the core would take the second one for known.
    "CREATE TABLE account (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, epoch TEXT NOT NULL,
        top INTEGER NOT NULL DEFAULT 0, bottom INTEGER NOT NULL DEFAULT 0)",
    // `low`: every UID from there on is taken in. `reached`: the date of the oldest one.
    "CREATE TABLE folder (id INTEGER PRIMARY KEY, account INTEGER NOT NULL, path TEXT NOT NULL,
        validity INTEGER NOT NULL DEFAULT 0, next INTEGER NOT NULL DEFAULT 0,
        modseq INTEGER NOT NULL DEFAULT 0, messages INTEGER NOT NULL DEFAULT 0,
        unseen INTEGER NOT NULL DEFAULT 0, low INTEGER NOT NULL DEFAULT 1,
        reached INTEGER, checked INTEGER NOT NULL DEFAULT 0, counted INTEGER NOT NULL DEFAULT 0,
        UNIQUE (account, path))",
    // `server`: the server's own ID for it, if it has one. `mid`: its Message-ID, hashed.
    "CREATE TABLE email (id INTEGER PRIMARY KEY, account INTEGER NOT NULL, server TEXT,
        mid INTEGER NOT NULL, size INTEGER NOT NULL, date INTEGER NOT NULL,
        flags INTEGER NOT NULL, thread TEXT NOT NULL, change INTEGER NOT NULL,
        dead INTEGER NOT NULL DEFAULT 0)",
    "CREATE INDEX email_change ON email (account, change)",
    "CREATE TRIGGER email_added AFTER INSERT ON email BEGIN
        UPDATE account SET top = max(top, new.change), bottom = min(bottom, new.change)
        WHERE id = new.account; END",
    "CREATE TRIGGER email_changed AFTER UPDATE OF change ON email BEGIN
        UPDATE account SET top = max(top, new.change) WHERE id = new.account; END",
    "CREATE INDEX email_server ON email (account, server) WHERE server IS NOT NULL",
    "CREATE INDEX email_mid ON email (account, mid)",
    "CREATE TABLE place (folder INTEGER NOT NULL, uid INTEGER NOT NULL, email INTEGER NOT NULL,
        PRIMARY KEY (folder, uid)) WITHOUT ROWID",
    "CREATE INDEX place_email ON place (email)",
    // The conversation of every Message-ID that was seen or referred to.
    "CREATE TABLE reference (account INTEGER NOT NULL, mid INTEGER NOT NULL, thread TEXT NOT NULL,
        PRIMARY KEY (account, mid)) WITHOUT ROWID",
    "CREATE TABLE sent (account INTEGER NOT NULL, mid INTEGER NOT NULL, state TEXT NOT NULL,
        PRIMARY KEY (account, mid)) WITHOUT ROWID",
    "CREATE TABLE version (number INTEGER NOT NULL)",
];

pub const SEEN: i64 = 1;
pub const FLAGGED: i64 = 2;
pub const ANSWERED: i64 = 4;
pub const DRAFT: i64 = 8;

/// Rows per statement; the core allows 10,000 in an answer.
const CHUNK: usize = 5000;

pub struct Store {
    pub account: i64,
    /// New with every new database: what the core kept from another one means nothing here.
    pub epoch: String,
}

#[derive(Debug, Clone, Default)]
pub struct Folder {
    pub id: i64,
    pub path: String,
    pub validity: i64,
    pub next: i64,
    pub modseq: i64,
    pub messages: i64,
    pub unseen: i64,
    pub low: i64,
    pub reached: Option<i64>,
    /// When the newest messages' flags were last looked at, and all of them.
    pub checked: i64,
    pub counted: i64,
}

/// A message as a sync finds it in a folder.
#[derive(Debug, Clone, Default)]
pub struct Found {
    pub uid: u32,
    pub flags: i64,
    pub deleted: bool,
    pub date: i64,
    pub size: i64,
    pub mid: i64,
    /// The messages it refers to.
    pub references: Vec<i64>,
    pub server: Option<String>,
    pub thread: Option<String>,
}

/// Where an email is.
#[derive(Debug, Clone)]
pub struct Place {
    pub folder: i64,
    pub path: String,
    pub uid: u32,
}

pub fn execute(sql: &str, params: &[Value]) -> Result<u64, Error> {
    database::execute(sql, params).map_err(|e| Error::Failed(format!("the provider's data: {e}")))
}

pub fn query(sql: &str, params: &[Value]) -> Result<Vec<Vec<Value>>, Error> {
    let rows = database::query(sql, params);
    rows.map(|r| r.rows)
        .map_err(|e| Error::Failed(format!("the provider's data: {e}")))
}

pub fn int(value: &Value) -> i64 {
    match value {
        Value::Integer(i) => *i,
        _ => 0,
    }
}

pub fn text(value: &Value) -> Option<String> {
    match value {
        Value::Text(t) => Some(t.clone()),
        _ => None,
    }
}

pub fn list(values: impl serde::Serialize) -> Value {
    Value::Text(serde_json::to_string(&values).expect("numbers and strings"))
}

/// A number no other row has, for all practical purposes.
pub fn random() -> i64 {
    (RandomState::new().hash_one(std::time::SystemTime::now()) >> 1) as i64
}

/// FNV-1a: the same in every version of this provider. Zero stands for no ID.
pub fn hash(id: &str) -> i64 {
    let id = id.trim();
    if id.is_empty() {
        return 0;
    }
    let hash = id.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    (hash >> 1) as i64
}

impl Store {
    pub fn open(account: &Account) -> Result<Self, Error> {
        let version = database::query("SELECT number FROM version", &[]);
        if !version.is_ok_and(|v| v.rows.first().map(|r| int(&r[0])) == Some(VERSION)) {
            Self::create()?;
        }
        let name = Value::Text(format!("{} {}", account.server, account.remote_id));
        execute(
            "INSERT OR IGNORE INTO account (id, name, epoch) VALUES (?1, ?2, ?3)",
            &[
                Value::Integer(random()),
                name.clone(),
                Value::Text(format!("{:x}", random())),
            ],
        )?;
        let rows = query("SELECT id, epoch FROM account WHERE name = ?1", &[name])?;
        let row = rows
            .first()
            .ok_or_else(|| Error::Failed("no account".into()))?;
        Ok(Self {
            account: int(&row[0]),
            epoch: text(&row[1]).unwrap_or_default(),
        })
    }

    fn create() -> Result<(), Error> {
        for table in [
            "version",
            "account",
            "folder",
            "email",
            "place",
            "reference",
            "sent",
        ]
        .into_iter()
        .chain(crate::dav::TABLES.map(|(name, _)| name))
        {
            execute(&format!("DROP TABLE IF EXISTS {table}"), &[])?;
        }
        for sql in TABLES {
            execute(sql, &[])?;
        }
        execute(
            "INSERT INTO version VALUES (?1)",
            &[Value::Integer(VERSION)],
        )?;
        Ok(())
    }

    fn id(&self) -> Value {
        Value::Integer(self.account)
    }

    pub fn folders(&self) -> Result<Vec<Folder>, Error> {
        let rows = query(
            "SELECT id, path, validity, next, modseq, messages, unseen, low, reached, checked, counted
             FROM folder WHERE account = ?1",
            &[self.id()],
        )?;
        let folder = |row: Vec<Value>| Folder {
            id: int(&row[0]),
            path: text(&row[1]).unwrap_or_default(),
            validity: int(&row[2]),
            next: int(&row[3]),
            modseq: int(&row[4]),
            messages: int(&row[5]),
            unseen: int(&row[6]),
            low: int(&row[7]),
            reached: matches!(row[8], Value::Integer(_)).then(|| int(&row[8])),
            checked: int(&row[9]),
            counted: int(&row[10]),
        };
        Ok(rows.into_iter().map(folder).collect())
    }

    /// Takes in the folders the server lists, and forgets the others with what was in them.
    pub fn keep_folders(&self, paths: &[&str]) -> Result<Vec<Folder>, Error> {
        let known = self.folders()?;
        let listed: HashSet<_> = paths.iter().copied().collect();
        for folder in known.iter().filter(|f| !listed.contains(f.path.as_str())) {
            self.lose_all(folder.id)?;
            execute(
                "DELETE FROM folder WHERE id = ?1",
                &[Value::Integer(folder.id)],
            )?;
        }
        let known: HashSet<_> = known.iter().map(|f| f.path.as_str()).collect();
        for path in listed.iter().filter(|p| !known.contains(**p)) {
            self.add_folder(path)?;
        }
        self.folders()
    }

    pub fn add_folder(&self, path: &str) -> Result<i64, Error> {
        let path = Value::Text(path.to_owned());
        execute(
            "INSERT OR IGNORE INTO folder (id, account, path) VALUES (?1, ?2, ?3)",
            &[Value::Integer(random()), self.id(), path.clone()],
        )?;
        let rows = query(
            "SELECT id FROM folder WHERE account = ?1 AND path = ?2",
            &[self.id(), path],
        )?;
        Ok(rows.first().map_or(0, |r| int(&r[0])))
    }

    pub fn folder(&self, id: &str) -> Result<Option<Folder>, Error> {
        let id = id.parse::<i64>().ok();
        Ok(self.folders()?.into_iter().find(|f| Some(f.id) == id))
    }

    pub fn rename_folder(&self, id: i64, path: &str) -> Result<(), Error> {
        let path = Value::Text(path.to_owned());
        execute(
            "UPDATE OR REPLACE folder SET path = ?2 WHERE id = ?1",
            &[Value::Integer(id), path],
        )?;
        Ok(())
    }

    pub fn save_folder(&self, f: &Folder) -> Result<(), Error> {
        let mut params: Vec<_> = [
            f.id, f.validity, f.next, f.modseq, f.messages, f.unseen, f.low, f.checked, f.counted,
        ]
        .map(Value::Integer)
        .into();
        params.push(f.reached.map_or(Value::Null, Value::Integer));
        execute(
            "UPDATE folder SET validity = ?2, next = ?3, modseq = ?4, messages = ?5, unseen = ?6,
                low = ?7, checked = ?8, counted = ?9, reached = ?10 WHERE id = ?1",
            &params,
        )?;
        Ok(())
    }

    /// Gives these emails the next change numbers. One that is nowhere any more is dead.
    pub fn settle(&self, emails: &[i64]) -> Result<(), Error> {
        for emails in emails.chunks(CHUNK) {
            execute(
                "UPDATE email SET
                    change = (SELECT top FROM account WHERE id = ?1)
                        + 1 + j.key,
                    dead = NOT EXISTS (SELECT 1 FROM place WHERE place.email = email.id)
                 FROM json_each(?2) AS j WHERE email.id = j.value AND email.account = ?1",
                &[self.id(), list(emails)],
            )?;
        }
        Ok(())
    }

    /// These messages are no longer in the folder.
    pub fn lose(&self, folder: i64, uids: &[u32]) -> Result<(), Error> {
        for uids in uids.chunks(CHUNK) {
            let params = [Value::Integer(folder), list(uids)];
            let rows = query(
                "SELECT DISTINCT email FROM place
                 WHERE folder = ?1 AND uid IN (SELECT value FROM json_each(?2))",
                &params,
            )?;
            if rows.is_empty() {
                continue;
            }
            execute(
                "DELETE FROM place WHERE folder = ?1 AND uid IN (SELECT value FROM json_each(?2))",
                &params,
            )?;
            self.settle(&rows.iter().map(|r| int(&r[0])).collect::<Vec<_>>())?;
        }
        Ok(())
    }

    pub fn lose_all(&self, folder: i64) -> Result<(), Error> {
        loop {
            let uids = query(
                "SELECT uid FROM place WHERE folder = ?1 LIMIT ?2",
                &[Value::Integer(folder), Value::Integer(CHUNK as i64)],
            )?;
            if uids.is_empty() {
                return Ok(());
            }
            let uids: Vec<_> = uids.iter().map(|r| int(&r[0]) as u32).collect();
            self.lose(folder, &uids)?;
        }
    }

    /// The UIDs known in the folder that are not among `there`.
    pub fn missing(&self, folder: i64, there: &[u32]) -> Result<Vec<u32>, Error> {
        let rows = query(
            "SELECT uid FROM place WHERE folder = ?1
             AND uid NOT IN (SELECT value FROM json_each(?2)) LIMIT 10000",
            &[Value::Integer(folder), list(there)],
        )?;
        Ok(rows.iter().map(|r| int(&r[0]) as u32).collect())
    }

    /// Those of these UIDs that are not known in the folder.
    pub fn absent(&self, folder: i64, uids: &[u32]) -> Result<HashSet<u32>, Error> {
        let rows = query(
            "SELECT value FROM json_each(?2)
             WHERE value NOT IN (SELECT uid FROM place WHERE folder = ?1)",
            &[Value::Integer(folder), list(uids)],
        )?;
        Ok(rows.iter().map(|r| int(&r[0]) as u32).collect())
    }

    /// Takes in new flags, given as UID and flags; returns the UIDs that are not known yet.
    pub fn flag(&self, folder: i64, flags: &[(u32, i64)]) -> Result<Vec<u32>, Error> {
        let mut unknown = Vec::new();
        for flags in flags.chunks(CHUNK) {
            let uids: Vec<_> = flags.iter().map(|(uid, _)| uid).collect();
            let rows = query(
                "SELECT place.uid, email.id, email.flags FROM place JOIN email ON email.id = place.email
                 WHERE place.folder = ?1 AND place.uid IN (SELECT value FROM json_each(?2))",
                &[Value::Integer(folder), list(uids)],
            )?;
            let known: HashMap<u32, (i64, i64)> = rows
                .iter()
                .map(|r| (int(&r[0]) as u32, (int(&r[1]), int(&r[2]))))
                .collect();
            let mut changed = Vec::new();
            for (uid, flags) in flags {
                match known.get(uid) {
                    Some((email, before)) if before != flags => changed.push((*email, *flags)),
                    Some(_) => {}
                    None => unknown.push(*uid),
                }
            }
            self.set_flags(&changed)?;
        }
        Ok(unknown)
    }

    pub fn set_flags(&self, flags: &[(i64, i64)]) -> Result<(), Error> {
        if flags.is_empty() {
            return Ok(());
        }
        execute(
            "UPDATE email SET flags = json_extract(j.value, '$[1]') FROM json_each(?1) AS j
             WHERE email.id = json_extract(j.value, '$[0]')",
            &[list(flags)],
        )?;
        self.settle(&flags.iter().map(|(id, _)| *id).collect::<Vec<_>>())
    }

    /// Takes in messages of a folder, as news or as a page of older ones. Returns the emails
    /// that are new with them.
    pub fn add(&self, folder: i64, found: &[Found], older: bool) -> Result<Vec<i64>, Error> {
        let known = query(
            "SELECT uid FROM place WHERE folder = ?1 AND uid IN (SELECT value FROM json_each(?2))",
            &[
                Value::Integer(folder),
                list(found.iter().map(|f| f.uid).collect::<Vec<_>>()),
            ],
        )?;
        let known: HashSet<_> = known.iter().map(|r| int(&r[0]) as u32).collect();
        let mut found: Vec<_> = found
            .iter()
            .filter(|f| !f.deleted && !known.contains(&f.uid))
            .collect();
        if found.is_empty() {
            return Ok(Vec::new());
        }
        // Older pages count downwards, so the newest comes first.
        found.sort_by_key(|f| if older { -f.date } else { f.date });
        let threads = self.threads(&found)?;

        let ids: Vec<_> = found.iter().filter_map(|f| f.server.as_deref()).collect();
        let rows = query(
            "SELECT server, id FROM email WHERE account = ?1
             AND server IN (SELECT value FROM json_each(?2))",
            &[self.id(), list(ids)],
        )?;
        let mut same: HashMap<String, i64> = rows
            .iter()
            .filter_map(|r| Some((text(&r[0])?, int(&r[1]))))
            .collect();
        let (mut emails, mut places, mut again) = (Vec::new(), Vec::new(), Vec::new());
        for (f, thread) in found.iter().zip(threads) {
            let existing = f.server.as_ref().and_then(|s| same.get(s)).copied();
            let id = existing.unwrap_or_else(random);
            match existing {
                Some(id) => again.push(id),
                None => {
                    emails.push(json!([
                        id, f.server, f.mid, f.size, f.date, f.flags, thread
                    ]));
                    if let Some(server) = &f.server {
                        same.insert(server.clone(), id);
                    }
                }
            }
            places.push(json!([f.uid, id]));
        }
        let change = if older {
            "(SELECT bottom FROM account WHERE id = ?1) - 1 - j.key"
        } else {
            "(SELECT top FROM account WHERE id = ?1) + 1 + j.key"
        };
        // The places first: an email without one would count as dead.
        execute(
            "INSERT OR IGNORE INTO place (folder, uid, email)
             SELECT ?1, json_extract(value, '$[0]'), json_extract(value, '$[1]') FROM json_each(?2)",
            &[Value::Integer(folder), list(&places)],
        )?;
        let fields = ["0", "1", "2", "3", "4", "5", "6"]
            .map(|i| format!("json_extract(j.value, '$[{i}]')"))
            .join(", ");
        execute(
            &format!(
                "INSERT OR IGNORE INTO email (id, server, mid, size, date, flags, thread, account, change)
                 SELECT {fields}, ?1, {change} FROM json_each(?2) AS j"
            ),
            &[self.id(), list(&emails)],
        )?;
        again.sort_unstable();
        again.dedup();
        // One that is new here and there at once was just written with its first change.
        self.settle(&again)?;
        Ok(emails.iter().filter_map(|e| e[0].as_i64()).collect())
    }

    /// The conversation of each message: the server's, or the one its references belong to.
    fn threads(&self, found: &[&Found]) -> Result<Vec<String>, Error> {
        let mids: HashSet<_> = found
            .iter()
            .filter(|f| f.thread.is_none())
            .flat_map(|f| f.references.iter().chain([&f.mid]))
            .filter(|mid| **mid != 0)
            .collect();
        let mids: Vec<_> = mids.into_iter().collect();
        let mut of: HashMap<i64, String> = HashMap::new();
        for mids in mids.chunks(CHUNK) {
            let rows = query(
                "SELECT mid, thread FROM reference WHERE account = ?1
                 AND mid IN (SELECT value FROM json_each(?2))",
                &[self.id(), list(mids)],
            )?;
            of.extend(rows.iter().filter_map(|r| Some((int(&r[0]), text(&r[1])?))));
        }
        let mut joined: Vec<(String, String)> = Vec::new();
        let mut out = Vec::new();
        for f in found {
            if let Some(thread) = &f.thread {
                out.push(thread.clone());
                continue;
            }
            let related: Vec<_> = f
                .references
                .iter()
                .chain([&f.mid])
                .filter(|m| **m != 0)
                .collect();
            let mut threads: Vec<_> = related.iter().filter_map(|m| of.get(m)).cloned().collect();
            threads.sort();
            threads.dedup();
            let thread = threads
                .first()
                .cloned()
                .unwrap_or_else(|| random().to_string());
            for other in threads.into_iter().skip(1) {
                for known in of.values_mut().filter(|t| **t == other) {
                    known.clone_from(&thread);
                }
                for known in out.iter_mut().filter(|t| **t == other) {
                    known.clone_from(&thread);
                }
                joined.push((other, thread.clone()));
            }
            for mid in related {
                of.insert(*mid, thread.clone());
            }
            out.push(thread);
        }
        let of: Vec<_> = of.iter().collect();
        for of in of.chunks(CHUNK) {
            execute(
                "INSERT OR REPLACE INTO reference (account, mid, thread)
                 SELECT ?1, json_extract(value, '$[0]'), json_extract(value, '$[1]') FROM json_each(?2)",
                &[self.id(), list(of)],
            )?;
        }
        for (old, new) in joined {
            let params = [self.id(), Value::Text(old), Value::Text(new)];
            execute(
                "UPDATE reference SET thread = ?3 WHERE account = ?1 AND thread = ?2",
                &params,
            )?;
            let emails = query(
                "SELECT id FROM email WHERE account = ?1 AND thread = ?2 LIMIT 10000",
                &params[..2],
            )?;
            execute(
                "UPDATE email SET thread = ?3 WHERE account = ?1 AND thread = ?2",
                &params,
            )?;
            self.settle(&emails.iter().map(|r| int(&r[0])).collect::<Vec<_>>())?;
        }
        Ok(out)
    }

    /// Another client moved a message: one that is gone and one that is new are the same. The
    /// old ID takes the new place.
    pub fn rejoin(&self, new: &[i64]) -> Result<(), Error> {
        if new.is_empty() {
            return Ok(());
        }
        let mut pairs: Vec<(i64, i64, i64)> = Vec::new();
        for new in new.chunks(CHUNK) {
            let rows = query(
                "SELECT new.id, old.id, new.flags FROM email AS new
                 JOIN email AS old ON old.account = new.account AND old.mid = new.mid
                 WHERE new.id IN (SELECT value FROM json_each(?1)) AND new.mid != 0
                   AND new.server IS NULL AND new.dead = 0
                   AND old.dead = 1 AND old.size = new.size LIMIT 10000",
                &[list(new)],
            )?;
            for row in rows {
                let (new, old) = (int(&row[0]), int(&row[1]));
                if !pairs.iter().any(|(n, o, _)| *n == new || *o == old) {
                    pairs.push((new, old, int(&row[2])));
                }
            }
        }
        for (new, old, flags) in pairs {
            let (new, old_value) = (Value::Integer(new), Value::Integer(old));
            execute(
                "UPDATE place SET email = ?2 WHERE email = ?1",
                &[new.clone(), old_value],
            )?;
            execute("DELETE FROM email WHERE id = ?1", &[new])?;
            self.set_flags(&[(old, flags)])?;
        }
        Ok(())
    }

    /// The provider moved a message itself, so it knows both places.
    pub fn moved(&self, email: i64, from: &[Place], to: &[(i64, u32)]) -> Result<(), Error> {
        for place in from {
            execute(
                "DELETE FROM place WHERE folder = ?1 AND uid = ?2 AND email = ?3",
                &[
                    Value::Integer(place.folder),
                    Value::Integer(place.uid.into()),
                    Value::Integer(email),
                ],
            )?;
        }
        let mut settled = vec![email];
        for (folder, uid) in to {
            let place = [Value::Integer(*folder), Value::Integer((*uid).into())];
            // A sync may have found it there already, and taken it for a new one.
            let rows = query(
                "SELECT email FROM place WHERE folder = ?1 AND uid = ?2",
                &place,
            )?;
            settled.extend(rows.iter().map(|r| int(&r[0])));
            let [folder, uid] = place;
            execute(
                "INSERT OR REPLACE INTO place (folder, uid, email) VALUES (?1, ?2, ?3)",
                &[folder, uid, Value::Integer(email)],
            )?;
        }
        settled.sort_unstable();
        settled.dedup();
        self.settle(&settled)
    }

    /// The emails with changes after `news`, oldest first, and the older ones before `older`,
    /// newest first: ID, change and whether it is gone.
    pub fn changed(
        &self,
        news: i64,
        older: i64,
        limit: i64,
    ) -> Result<Vec<(i64, i64, bool)>, Error> {
        let mut out = Vec::new();
        for (condition, order, from) in
            [("> max(0, ?2)", "", news), ("< min(0, ?2)", "DESC", older)]
        {
            let rows = query(
                &format!(
                    "SELECT id, change, dead FROM email
                     WHERE account = ?1 AND change {condition} ORDER BY change {order} LIMIT ?3"
                ),
                &[
                    self.id(),
                    Value::Integer(from),
                    Value::Integer(limit - out.len() as i64),
                ],
            )?;
            out.extend(
                rows.iter()
                    .map(|r| (int(&r[0]), int(&r[1]), int(&r[2]) != 0)),
            );
        }
        Ok(out)
    }

    /// Forgets emails that have long been gone, once the core knows. Recent ones may turn up
    /// again in another folder.
    pub fn forget(&self, news: i64) -> Result<(), Error> {
        execute(
            "DELETE FROM email WHERE account = ?1 AND dead = 1 AND change > 0 AND change < ?2",
            &[self.id(), Value::Integer(news - 10_000)],
        )?;
        Ok(())
    }

    /// The emails with these IDs that are still there: ID, conversation, flags, date and size.
    #[allow(clippy::type_complexity)]
    pub fn emails(&self, ids: &[i64]) -> Result<Vec<(i64, String, i64, i64, i64)>, Error> {
        let rows = query(
            "SELECT id, thread, flags, date, size FROM email
             WHERE account = ?1 AND dead = 0 AND id IN (SELECT value FROM json_each(?2))",
            &[self.id(), list(ids)],
        )?;
        let email = |r: &Vec<Value>| {
            (
                int(&r[0]),
                text(&r[1]).unwrap_or_default(),
                int(&r[2]),
                int(&r[3]),
                int(&r[4]),
            )
        };
        Ok(rows.iter().map(email).collect())
    }

    pub fn places(&self, ids: &[i64]) -> Result<HashMap<i64, Vec<Place>>, Error> {
        let rows = query(
            "SELECT place.email, folder.id, folder.path, place.uid
             FROM place JOIN folder ON folder.id = place.folder
             WHERE folder.account = ?1 AND place.email IN (SELECT value FROM json_each(?2))
             ORDER BY folder.path LIMIT 10000",
            &[self.id(), list(ids)],
        )?;
        let mut out: HashMap<i64, Vec<Place>> = HashMap::new();
        for row in &rows {
            out.entry(int(&row[0])).or_default().push(Place {
                folder: int(&row[1]),
                path: text(&row[2]).unwrap_or_default(),
                uid: int(&row[3]) as u32,
            });
        }
        Ok(out)
    }

    /// The emails at these UIDs of a folder.
    pub fn at(&self, folder: i64, uids: &[u32]) -> Result<Vec<i64>, Error> {
        let rows = query(
            "SELECT email FROM place WHERE folder = ?1
             AND uid IN (SELECT value FROM json_each(?2)) LIMIT 10000",
            &[Value::Integer(folder), list(uids)],
        )?;
        Ok(rows.iter().map(|r| int(&r[0])).collect())
    }

    /// How far sending the message with this ID got.
    pub fn sent(&self, mid: i64) -> Result<Option<String>, Error> {
        let rows = query(
            "SELECT state FROM sent WHERE account = ?1 AND mid = ?2",
            &[self.id(), Value::Integer(mid)],
        )?;
        Ok(rows.first().and_then(|r| text(&r[0])))
    }

    pub fn set_sent(&self, mid: i64, state: Option<&str>) -> Result<(), Error> {
        let params = [self.id(), Value::Integer(mid)];
        match state {
            Some(state) => {
                let [account, mid] = params;
                execute(
                    "INSERT OR REPLACE INTO sent (account, mid, state) VALUES (?1, ?2, ?3)",
                    &[account, mid, Value::Text(state.to_owned())],
                )?
            }
            None => execute("DELETE FROM sent WHERE account = ?1 AND mid = ?2", &params)?,
        };
        Ok(())
    }
}
