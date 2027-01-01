//! CalDAV and CardDAV (ADR 24): finding what the account has, and keeping a copy of every object with
//! its ETag, so that a sync fetches only what changed.

use std::collections::{HashMap, HashSet};

use roxmltree::{Document, Node};
use serde_json::json;
use url::Url;

use crate::Error;
use crate::dockpost::provider::database::Value;
use crate::dockpost::provider::{http, servers};
use crate::exports::dockpost::provider::mail_store::Account;
use crate::store::{Store, execute, hash, list, query, text};

const DAV: &str = "DAV:";
const CALDAV: &str = "urn:ietf:params:xml:ns:caldav";
const CARDDAV: &str = "urn:ietf:params:xml:ns:carddav";
const APPLE: &str = "http://apple.com/ns/ical/";
const SERVER: &str = "http://calendarserver.org/ns/";
const NAMESPACES: &str = r#"xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav" xmlns:a="urn:ietf:params:xml:ns:carddav" xmlns:i="http://apple.com/ns/ical/" xmlns:s="http://calendarserver.org/ns/""#;

/// What a server says that does not let a guest change its own copy of a meeting.
const KEPT: &str = "allowed-attendee-scheduling-object-change";

const MAX_REDIRECTS: usize = 5;
/// Objects asked for at once, and at most in one round of a sync.
const TOGETHER: usize = 50;
const ROUNDS: usize = 8;
/// Rows per statement; the core allows 10,000 in an answer.
const ROWS: usize = 1000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Calendars,
    Contacts,
}

impl Kind {
    pub fn service(self) -> &'static str {
        match self {
            Self::Calendars => "caldav",
            Self::Contacts => "carddav",
        }
    }

    fn home(self) -> (&'static str, &'static str) {
        match self {
            Self::Calendars => (CALDAV, "calendar-home-set"),
            Self::Contacts => (CARDDAV, "addressbook-home-set"),
        }
    }

    fn collection(self) -> (&'static str, &'static str) {
        match self {
            Self::Calendars => (CALDAV, "calendar"),
            Self::Contacts => (CARDDAV, "addressbook"),
        }
    }

    fn data(self) -> (&'static str, &'static str) {
        match self {
            Self::Calendars => (CALDAV, "calendar-data"),
            Self::Contacts => (CARDDAV, "address-data"),
        }
    }

    fn media_type(self) -> &'static str {
        match self {
            Self::Calendars => "text/calendar; charset=utf-8",
            Self::Contacts => "text/vcard; charset=utf-8",
        }
    }
}

/// A calendar or an address book.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Collection {
    pub href: String,
    pub name: String,
    pub color: Option<String>,
    /// Such as `VEVENT`; empty if it takes everything.
    pub components: Vec<String>,
    pub read_only: bool,
    /// Moves on with every change inside, if the server has one of the two.
    token: Option<String>,
    ctag: Option<String>,
}

impl Collection {
    pub fn takes(&self, component: &str) -> bool {
        self.components.is_empty() || self.components.iter().any(|c| c == component)
    }
}

pub struct Object {
    pub href: String,
    pub collection: String,
    pub data: String,
}

fn failed(reason: impl ToString) -> Error {
    Error::Failed(reason.to_string())
}

/// What a server's own words are worth in an error: its status.
fn status(reply: &http::Response) -> Error {
    failed(format!("the server answered HTTP {}", reply.status))
}

fn send(
    method: http::Method,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<String>,
) -> Result<http::Response, Error> {
    let headers = headers.iter().map(|(n, v)| ((*n).into(), (*v).into()));
    let request = http::Request {
        method,
        url: url.to_owned(),
        headers: headers.collect(),
        body,
    };
    let reply = http::send(&request).map_err(|error| match error {
        http::Error::NotPermitted(url) => Error::NotPermitted(url),
        http::Error::Failed(reason) => Error::Unreachable(reason),
    })?;
    match reply.status {
        401 => Err(Error::Unauthorized),
        403 if reply.body.contains(KEPT) => Ok(reply),
        403 => Err(failed("the server does not allow this")),
        429 | 500.. => Err(Error::Unreachable(format!(
            "the server answered HTTP {}",
            reply.status
        ))),
        _ => Ok(reply),
    }
}

fn header<'a>(reply: &'a http::Response, name: &str) -> Option<&'a str> {
    let found = reply.headers.iter().find(|(n, _)| n == name);
    found.map(|(_, value)| value.as_str())
}

fn xml(method: &str, url: &str, depth: &str, body: String) -> Result<http::Response, Error> {
    let headers = [
        ("depth", depth),
        ("content-type", "application/xml; charset=utf-8"),
    ];
    let body = format!(r#"<?xml version="1.0" encoding="utf-8"?>{body}"#);
    send(
        http::Method::Other(method.into()),
        url,
        &headers,
        Some(body),
    )
}

fn propfind(url: &str, depth: &str, properties: &str) -> Result<http::Response, Error> {
    let body = format!("<d:propfind {NAMESPACES}><d:prop>{properties}</d:prop></d:propfind>");
    xml("PROPFIND", url, depth, body)
}

/// A server's XML without characters that XML forbids: some events have them, and one must not hide
/// the others.
fn clean(body: &str) -> String {
    let good = |c: &char| !c.is_control() || matches!(c, '\t' | '\n' | '\r');
    body.chars().filter(good).collect()
}

fn child<'a>(node: Node<'a, 'a>, name: (&str, &str)) -> Option<String> {
    let found = node.children().find(|n| n.has_tag_name(name))?;
    let text = found.text().unwrap_or_default().trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// The first property of a response with this name and its text; servers name missing ones too,
/// empty.
fn property(response: Node, name: (&str, &str)) -> Option<String> {
    let mut found = response.descendants().filter(|n| n.has_tag_name(name));
    found.find_map(|n| Some(n.text()?.trim().to_owned()).filter(|t| !t.is_empty()))
}

fn responses<'a>(document: &'a Document) -> impl Iterator<Item = Node<'a, 'a>> {
    let all = document.root_element().children();
    all.filter(|n| n.has_tag_name((DAV, "response")))
}

fn join(base: &str, href: &str) -> Result<String, Error> {
    let url = Url::parse(base)
        .and_then(|b| b.join(href))
        .map_err(failed)?;
    Ok(url.into())
}

/// Where the account's calendars or address books are, asking from the server's address onwards.
fn home(kind: Kind) -> Result<String, Error> {
    let service = kind.service();
    let start = servers::url(service)
        .ok_or_else(|| failed(format!("the account has no {service} server")))?;
    let known = join(&start, &format!("/.well-known/{service}"))?;
    let root = join(&start, "/")?;
    let mut tried: Vec<String> = Vec::new();
    let mut last = failed(format!("the {service} server names no home"));
    for url in [start, known, root] {
        if tried.contains(&url) {
            continue;
        }
        match home_from(kind, &url) {
            Ok(home) => return Ok(home),
            Err(Error::Failed(reason)) => last = Error::Failed(reason),
            Err(error) => return Err(error),
        }
        tried.push(url);
    }
    Err(last)
}

fn home_from(kind: Kind, url: &str) -> Result<String, Error> {
    let mut url = url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        let wanted = "<d:current-user-principal/><c:calendar-home-set/><a:addressbook-home-set/>";
        let reply = propfind(&url, "0", wanted)?;
        if matches!(reply.status, 301 | 302 | 303 | 307 | 308) {
            let next = header(&reply, "location");
            url = join(
                &url,
                next.ok_or_else(|| failed("a redirect without a target"))?,
            )?;
            continue;
        }
        if reply.status != 207 {
            return Err(status(&reply));
        }
        let body = clean(&reply.body);
        let document = Document::parse(&body).map_err(failed)?;
        let href = |name: (&str, &str)| {
            let mut found = document.descendants().filter(|n| n.has_tag_name(name));
            found.find_map(|n| child(n, (DAV, "href")))
        };
        if let Some(home) = href(kind.home()) {
            return join(&url, &home);
        }
        match href((DAV, "current-user-principal")).map(|p| join(&url, &p)) {
            Some(principal) if principal.as_ref().is_ok_and(|p| *p != url) => url = principal?,
            _ => return Err(failed("the server names no home")),
        }
    }
    Err(failed("the server redirected too many times"))
}

/// The account's calendars or address books.
pub fn collections(kind: Kind) -> Result<Vec<Collection>, Error> {
    let home = home(kind)?;
    let wanted = "<d:displayname/><d:resourcetype/><d:current-user-privilege-set/><d:sync-token/>\
        <c:supported-calendar-component-set/><i:calendar-color/><s:getctag/>";
    let reply = propfind(&home, "1", wanted)?;
    if reply.status != 207 {
        return Err(status(&reply));
    }
    read_collections(kind, &home, &reply.body)
}

fn read_collections(kind: Kind, home: &str, body: &str) -> Result<Vec<Collection>, Error> {
    let body = clean(body);
    let document = Document::parse(&body).map_err(failed)?;
    let read = |response: Node| {
        let types = response
            .descendants()
            .find(|n| n.has_tag_name((DAV, "resourcetype")))?;
        types
            .children()
            .find(|n| n.has_tag_name(kind.collection()))?;
        let href = child(response, (DAV, "href"))?;
        let privileges: Vec<&str> = (response.descendants())
            .filter(|n| n.has_tag_name((DAV, "privilege")))
            .flat_map(|n| n.children().map(|c| c.tag_name().name()))
            .filter(|n| !n.is_empty())
            .collect();
        let writes = ["all", "write", "write-content", "bind"];
        let name = property(response, (DAV, "displayname"));
        Some(Collection {
            name: name.unwrap_or_else(|| {
                let last = href.trim_end_matches('/').rsplit('/').next();
                decoded(last.unwrap_or_default())
            }),
            color: property(response, (APPLE, "calendar-color")).and_then(|c| color(&c)),
            components: (response.descendants())
                .filter(|n| n.has_tag_name((CALDAV, "comp")))
                .filter_map(|n| n.attribute("name").map(str::to_ascii_uppercase))
                .collect(),
            read_only: !privileges.is_empty() && !privileges.iter().any(|p| writes.contains(p)),
            token: property(response, (DAV, "sync-token")),
            ctag: property(response, (SERVER, "getctag")),
            href: join(home, &href).ok()?,
        })
    };
    Ok(responses(&document).filter_map(read).collect())
}

/// `#RRGGBB`, also from Apple's `#RRGGBBAA`.
fn color(text: &str) -> Option<String> {
    let hex = text.strip_prefix('#')?;
    let good = matches!(hex.len(), 3 | 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit());
    good.then(|| format!("#{}", &hex[..hex.len().min(6)]))
}

/// A path as people read it: servers do not always encode the same way.
fn decoded(path: &str) -> String {
    let bytes = path.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%')
            .then(|| bytes.get(i + 1..i + 3))
            .flatten();
        let hex = hex.and_then(|h| std::str::from_utf8(h).ok());
        let value = hex.and_then(|h| u8::from_str_radix(h, 16).ok());
        out.push(value.unwrap_or(bytes[i]));
        i += if value.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What a collection lists: its objects with their ETags.
#[derive(Debug, Default, PartialEq)]
struct Listing {
    found: Vec<(String, String)>,
    gone: Vec<String>,
    /// `found` is all there is.
    whole: bool,
    token: String,
}

/// What changed since `known`, or everything.
fn listing(collection: &Collection, known: &str) -> Result<Listing, Error> {
    if collection.token.is_some() {
        let since = known.strip_prefix("s:").unwrap_or_default();
        let mut found = changes(collection, since)?;
        // The server no longer knows the token.
        if found.is_none() && !since.is_empty() {
            found = changes(collection, "")?;
        }
        if let Some(found) = found {
            return Ok(found);
        }
    }
    let reply = propfind(&collection.href, "1", "<d:getetag/>")?;
    if reply.status != 207 {
        return Err(status(&reply));
    }
    let mut listing = read_listing(&collection.href, &reply.body)?;
    listing.whole = true;
    listing.token = version(collection);
    Ok(listing)
}

/// `sync-collection` (RFC 6578); `None` if the server does not want it this way.
fn changes(collection: &Collection, since: &str) -> Result<Option<Listing>, Error> {
    let mut all = Listing {
        whole: since.is_empty(),
        ..Listing::default()
    };
    let mut token = since.to_owned();
    // A server may tell in pieces.
    for _ in 0..100 {
        let body = format!(
            "<d:sync-collection {NAMESPACES}><d:sync-token>{}</d:sync-token>\
             <d:sync-level>1</d:sync-level><d:prop><d:getetag/></d:prop></d:sync-collection>",
            escaped(&token)
        );
        let reply = match xml("REPORT", &collection.href, "0", body) {
            Ok(reply) if reply.status == 207 => reply,
            Ok(_) | Err(Error::Failed(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        let page = read_listing(&collection.href, &reply.body)?;
        let Some(next) = page.token.strip_prefix("s:").map(str::to_owned) else {
            return Ok(None);
        };
        all.found.extend(page.found);
        all.gone.extend(page.gone);
        all.token = page.token;
        let more = page.whole && next != token;
        token = next;
        if !more {
            break;
        }
    }
    Ok(Some(all))
}

/// The objects a multistatus names. `whole` says here that the server has more to tell.
fn read_listing(collection: &str, body: &str) -> Result<Listing, Error> {
    let body = clean(body);
    let document = Document::parse(&body).map_err(failed)?;
    let mut listing = Listing::default();
    let here = decoded(collection.trim_end_matches('/'));
    for response in responses(&document) {
        let Some(href) = child(response, (DAV, "href")) else {
            continue;
        };
        let Ok(href) = join(collection, &href) else {
            continue;
        };
        let code = child(response, (DAV, "status")).unwrap_or_default();
        let is = |wanted: &str| code.split(' ').nth(1) == Some(wanted);
        if decoded(href.trim_end_matches('/')) == here {
            listing.whole |= is("507");
        } else if is("404") {
            listing.gone.push(href);
        } else if !href.ends_with('/') {
            let etag = property(response, (DAV, "getetag"));
            listing.found.push((href, etag.unwrap_or_default()));
        }
    }
    if let Some(token) = child(document.root_element(), (DAV, "sync-token")) {
        listing.token = format!("s:{token}");
    }
    Ok(listing)
}

/// What tells whether a collection changed; empty if its server has nothing for that.
fn version(collection: &Collection) -> String {
    match (&collection.token, &collection.ctag) {
        (Some(token), _) => format!("s:{token}"),
        (None, Some(ctag)) => format!("c:{ctag}"),
        (None, None) => String::new(),
    }
}

fn escaped(text: &str) -> String {
    let text = text.replace('&', "&amp;");
    text.replace('<', "&lt;").replace('>', "&gt;")
}

/// The account's copies.
pub struct Copies {
    account: i64,
    /// Different whenever one of them is.
    pub state: String,
    collections: Vec<Collection>,
}

pub const TABLES: [(&str, &str); 2] = [
    (
        "dav_collection",
        "CREATE TABLE IF NOT EXISTS dav_collection (account INTEGER NOT NULL, href TEXT NOT NULL,
            kind TEXT NOT NULL, version TEXT NOT NULL, PRIMARY KEY (account, href)) WITHOUT ROWID",
    ),
    // `data` is missing until the object is fetched.
    (
        "dav_object",
        "CREATE TABLE IF NOT EXISTS dav_object (account INTEGER NOT NULL, collection TEXT NOT NULL,
            href TEXT NOT NULL, etag TEXT NOT NULL, data TEXT, PRIMARY KEY (account, href))",
    ),
];

/// Brings the copies of these collections up to date; `None` if a call was not enough for it.
///
/// Calendars and tasks may sync the same calendar at once: each statement stands alone, and doing
/// one twice does no harm.
pub fn sync(
    account: &Account,
    kind: Kind,
    all: &[Collection],
    wanted: impl Fn(&Collection) -> bool,
) -> Result<Option<Copies>, Error> {
    // First: it drops every table that another version of the provider left.
    let account = Store::open(account)?.account;
    for (_, create) in TABLES {
        execute(create, &[])?;
    }
    let id = || Value::Integer(account);
    let of = |collection: &Collection| Value::Text(collection.href.clone());

    let hrefs: Vec<_> = all.iter().map(|c| &c.href).collect();
    let known = query(
        "SELECT href, version FROM dav_collection WHERE account = ?1 AND kind = ?2",
        &[id(), Value::Text(kind.service().into())],
    )?;
    let known: HashMap<String, String> = (known.iter())
        .filter_map(|row| Some((text(&row[0])?, text(&row[1])?)))
        .collect();
    let lost: Vec<_> = known.keys().filter(|h| !hrefs.contains(h)).collect();
    if !lost.is_empty() {
        for (table, column) in [("dav_object", "collection"), ("dav_collection", "href")] {
            let sql = format!(
                "DELETE FROM {table} WHERE account = ?1 AND {column} IN (SELECT value FROM json_each(?2))"
            );
            execute(&sql, &[id(), list(&lost)])?;
        }
    }

    let mut rounds = 0;
    let collections: Vec<_> = all.iter().filter(|c| wanted(c)).cloned().collect();
    for collection in &collections {
        let before = known.get(&collection.href).map_or("", String::as_str);
        let version = version(collection);
        if version.is_empty() || version != before {
            let mut listing = listing(collection, before)?;
            if listing.whole {
                let found: HashSet<_> = listing.found.iter().map(|(href, _)| href).collect();
                let rows = objects(account, &collection.href, "NULL")?;
                let gone = rows.into_iter().map(|row| row.0);
                let gone: Vec<_> = gone.filter(|href| !found.contains(href)).collect();
                listing.gone.extend(gone);
            }
            for found in listing.found.chunks(ROWS) {
                execute(
                    "INSERT INTO dav_object (account, collection, href, etag)
                     SELECT ?1, ?2, json_extract(value, '$[0]'), json_extract(value, '$[1]')
                     FROM json_each(?3) WHERE true
                     ON CONFLICT (account, href) DO UPDATE SET collection = excluded.collection,
                        data = CASE WHEN etag = excluded.etag AND etag <> '' THEN data END,
                        etag = excluded.etag",
                    &[id(), of(collection), list(found)],
                )?;
            }
            forget(account, &listing.gone)?;
            execute(
                "INSERT OR REPLACE INTO dav_collection VALUES (?1, ?2, ?3, ?4)",
                &[
                    id(),
                    of(collection),
                    Value::Text(kind.service().into()),
                    Value::Text(listing.token),
                ],
            )?;
        }
        loop {
            let missing = query(
                "SELECT href FROM dav_object WHERE account = ?1 AND collection = ?2 AND data IS NULL
                 LIMIT ?3",
                &[id(), of(collection), Value::Integer(TOGETHER as i64)],
            )?;
            let missing: Vec<_> = missing.iter().filter_map(|row| text(&row[0])).collect();
            if missing.is_empty() {
                break;
            }
            if rounds == ROUNDS {
                return Ok(None);
            }
            rounds += 1;
            fetch(account, kind, &collection.href, &missing)?;
        }
    }

    let mut seen = String::new();
    for collection in &collections {
        let (name, color) = (&collection.name, &collection.color);
        seen.push_str(&json!([collection.href, name, color, collection.read_only]).to_string());
        for (href, etag) in objects(account, &collection.href, "etag")? {
            seen.push_str(&json!([href, etag]).to_string());
        }
    }
    Ok(Some(Copies {
        account,
        state: format!("{:x}", hash(&seen)),
        collections,
    }))
}

impl Copies {
    pub fn objects(&self) -> Result<Vec<Object>, Error> {
        let mut out = Vec::new();
        for collection in &self.collections {
            let rows = objects(self.account, &collection.href, "data")?;
            out.extend(rows.into_iter().map(|(href, data)| Object {
                href,
                data,
                collection: collection.href.clone(),
            }));
        }
        Ok(out)
    }
}

/// The objects of a collection by their addresses, each with one of its columns.
fn objects(account: i64, collection: &str, column: &str) -> Result<Vec<(String, String)>, Error> {
    let mut out: Vec<(String, String)> = Vec::new();
    loop {
        let after = out
            .last()
            .map(|(href, ..)| href.clone())
            .unwrap_or_default();
        let sql = format!(
            "SELECT href, {column} FROM dav_object
             WHERE account = ?1 AND collection = ?2 AND href > ?3 ORDER BY href LIMIT ?4"
        );
        let rows = query(
            &sql,
            &[
                Value::Integer(account),
                Value::Text(collection.to_owned()),
                Value::Text(after),
                Value::Integer(ROWS as i64),
            ],
        )?;
        let last = rows.len() < ROWS;
        let row = |r: &Vec<Value>| Some((text(&r[0])?, text(&r[1]).unwrap_or_default()));
        out.extend(rows.iter().filter_map(row));
        if last {
            return Ok(out);
        }
    }
}

fn forget(account: i64, hrefs: &[String]) -> Result<(), Error> {
    for hrefs in hrefs.chunks(ROWS) {
        execute(
            "DELETE FROM dav_object WHERE account = ?1 AND href IN (SELECT value FROM json_each(?2))",
            &[Value::Integer(account), list(hrefs)],
        )?;
    }
    Ok(())
}

/// Fetches objects into their copies; one the server no longer has is forgotten.
fn fetch(account: i64, kind: Kind, collection: &str, hrefs: &[String]) -> Result<(), Error> {
    let (tag, data) = match kind {
        Kind::Calendars => ("c:calendar-multiget", "<c:calendar-data/>"),
        Kind::Contacts => ("a:addressbook-multiget", "<a:address-data/>"),
    };
    let path = |href: &String| Url::parse(href).map(|url| escaped(url.path()));
    let wanted: String = (hrefs.iter().filter_map(|href| path(href).ok()))
        .map(|path| format!("<d:href>{path}</d:href>"))
        .collect();
    let body = format!("<{tag} {NAMESPACES}><d:prop><d:getetag/>{data}</d:prop>{wanted}</{tag}>");
    let reply = xml("REPORT", collection, "1", body)?;
    if reply.status != 207 {
        return Err(status(&reply));
    }
    let found = read_objects(kind, collection, &reply.body)?;
    let asked: HashMap<String, &String> = hrefs.iter().map(|h| (decoded(h), h)).collect();
    let rows: Vec<_> = (found.iter())
        .filter_map(|(href, etag, data)| Some((asked.get(&decoded(href))?, etag, data)))
        .collect();
    execute(
        "UPDATE dav_object SET data = json_extract(j.value, '$[2]'),
            etag = CASE WHEN json_extract(j.value, '$[1]') <> '' THEN json_extract(j.value, '$[1]')
                ELSE etag END
         FROM json_each(?2) AS j WHERE account = ?1 AND href = json_extract(j.value, '$[0]')",
        &[Value::Integer(account), list(&rows)],
    )?;
    let there: HashSet<_> = rows.iter().map(|(href, ..)| **href).collect();
    let gone: Vec<_> = hrefs
        .iter()
        .filter(|h| !there.contains(h))
        .cloned()
        .collect();
    forget(account, &gone)
}

/// Address, ETag and text of every object in a multistatus.
fn read_objects(
    kind: Kind,
    collection: &str,
    body: &str,
) -> Result<Vec<(String, String, String)>, Error> {
    let body = clean(body);
    let document = Document::parse(&body).map_err(failed)?;
    let read = |response: Node| {
        let href = join(collection, &child(response, (DAV, "href"))?).ok()?;
        let data = response
            .descendants()
            .find(|n| n.has_tag_name(kind.data()))?;
        let etag = property(response, (DAV, "getetag")).unwrap_or_default();
        Some((href, etag, slim(data.text()?)))
    };
    Ok(responses(&document).filter_map(read).collect())
}

/// Without pictures and sounds: they are large, and the copy is only read.
fn slim(data: &str) -> String {
    let mut out = String::with_capacity(data.len().min(1 << 16));
    let mut skipping = false;
    for line in data.split_inclusive('\n') {
        let goes_on = line.starts_with([' ', '\t']);
        if goes_on && skipping {
            continue;
        }
        let name = line.split([':', ';']).next().unwrap_or_default();
        let name = name.rsplit('.').next().unwrap_or_default();
        let large = ["PHOTO", "LOGO", "SOUND", "ATTACH"];
        skipping = !goes_on && large.iter().any(|n| name.eq_ignore_ascii_case(n));
        // Only the name, which says that there is more.
        out.push_str(if skipping { name } else { line });
        if skipping {
            out.push_str(":\r\n");
        }
    }
    out
}

/// Whether the server writes to the guests of events by itself (RFC 6638, section 2).
pub fn invites(collection: &str) -> Result<bool, Error> {
    let reply = send(http::Method::Other("OPTIONS".into()), collection, &[], None)?;
    // A server may list what it can in one header or in several.
    let can = (reply.headers.iter())
        .filter(|(name, _)| name.eq_ignore_ascii_case("dav"))
        .any(|(_, can)| can.split(',').any(|c| c.trim() == "calendar-auto-schedule"));
    Ok(can)
}

/// An object as the server has it now, and its ETag; `None` if it is gone.
pub fn get(href: &str) -> Result<Option<(String, Option<String>)>, Error> {
    let reply = send(http::Method::Get, href, &[], None)?;
    match reply.status {
        200 => {
            // A weak one cannot be named in a condition.
            let etag = header(&reply, "etag").filter(|tag| !tag.starts_with("W/"));
            let etag = etag.map(str::to_owned);
            Ok(Some((reply.body, etag)))
        }
        404 | 410 => Ok(None),
        _ => Err(status(&reply)),
    }
}

/// The events that have this in their UID, as their addresses and texts.
pub fn with_uid(collection: &Collection, uid: &str) -> Result<Vec<(String, String)>, Error> {
    let body = format!(
        r#"<c:calendar-query {NAMESPACES}><d:prop><c:calendar-data/></d:prop><c:filter><c:comp-filter name="VCALENDAR"><c:comp-filter name="VEVENT"><c:prop-filter name="UID"><c:text-match collation="i;octet">{}</c:text-match></c:prop-filter></c:comp-filter></c:comp-filter></c:filter></c:calendar-query>"#,
        escaped(uid)
    );
    let reply = xml("REPORT", &collection.href, "1", body)?;
    if reply.status != 207 {
        return Err(status(&reply));
    }
    let found = read_objects(Kind::Calendars, &collection.href, &reply.body)?;
    Ok(found
        .into_iter()
        .map(|(href, _, data)| (href, data))
        .collect())
}

/// Writes an object that is still as `etag` says.
pub fn put(kind: Kind, href: &str, data: String, etag: Option<&str>) -> Result<(), Error> {
    written(replace(kind, href, data, etag)?)
}

/// Writes an event like `put`; `false` if the server keeps its own copy of the meeting.
pub fn put_unless_kept(href: &str, data: String, etag: Option<&str>) -> Result<bool, Error> {
    let reply = replace(Kind::Calendars, href, data, etag)?;
    if reply.body.contains(KEPT) {
        return Ok(false);
    }
    written(reply).map(|()| true)
}

fn replace(
    kind: Kind,
    href: &str,
    data: String,
    etag: Option<&str>,
) -> Result<http::Response, Error> {
    let headers = [
        ("content-type", kind.media_type()),
        ("if-match", etag.unwrap_or("*")),
    ];
    send(http::Method::Put, href, &headers, Some(data))
}

/// Writes a new object into a collection and returns its address.
pub fn create(kind: Kind, collection: &str, uid: &str, data: String) -> Result<String, Error> {
    let ending = match kind {
        Kind::Calendars => "ics",
        Kind::Contacts => "vcf",
    };
    let href = join(
        &format!("{}/", collection.trim_end_matches('/')),
        &format!("{uid}.{ending}"),
    )?;
    let headers = [("content-type", kind.media_type()), ("if-none-match", "*")];
    written(send(http::Method::Put, &href, &headers, Some(data))?)?;
    Ok(href)
}

fn written(reply: http::Response) -> Result<(), Error> {
    match reply.status {
        200..300 => Ok(()),
        412 => Err(failed("it changed on another device; sync and try again")),
        _ => Err(status(&reply)),
    }
}

/// Moves an object into another collection, unless it is there.
pub fn relocate(href: &str, collection: &str) -> Result<(), Error> {
    let collection = format!("{}/", collection.trim_end_matches('/'));
    let name = href.rsplit('/').next().unwrap_or_default();
    let target = join(&collection, name)?;
    if target == href {
        return Ok(());
    }
    let headers = [("destination", target.as_str()), ("overwrite", "F")];
    written(send(
        http::Method::Other("MOVE".into()),
        href,
        &headers,
        None,
    )?)
}

pub fn delete(href: &str) -> Result<(), Error> {
    delete_with(href, &[])
}

/// Deletes an event and keeps the server from answering for the user (RFC 6638, section 8.1).
pub fn delete_quietly(href: &str) -> Result<(), Error> {
    delete_with(href, &[("schedule-reply", "F")])
}

fn delete_with(href: &str, headers: &[(&str, &str)]) -> Result<(), Error> {
    let reply = send(http::Method::Delete, href, headers, None)?;
    match reply.status {
        404 | 410 => Ok(()),
        _ => written(reply),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOME: &str = "https://dav.example.com/cal/jane/";

    #[test]
    fn reads_calendars_with_their_colours_and_rights() {
        let body = r##"<?xml version="1.0"?><D:multistatus xmlns:D="DAV:" xmlns:C="urn:ietf:params:xml:ns:caldav" xmlns:I="http://apple.com/ns/ical/">
<D:response><D:href>/cal/jane/</D:href><D:propstat><D:prop><D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat></D:response>
<D:response><D:href>/cal/jane/work%20things/</D:href><D:propstat><D:prop><D:displayname/><D:resourcetype><D:collection/><C:calendar/></D:resourcetype>
<C:supported-calendar-component-set><C:comp name="VEVENT"/></C:supported-calendar-component-set><I:calendar-color>#3555E0FF</I:calendar-color><D:sync-token>t&amp;1</D:sync-token>
<D:current-user-privilege-set><D:privilege><D:read/></D:privilege></D:current-user-privilege-set></D:prop></D:propstat></D:response>
<D:response><D:href>/cal/jane/inbox/</D:href><D:propstat><D:prop><D:resourcetype><D:collection/><C:schedule-inbox/></D:resourcetype></D:prop></D:propstat></D:response></D:multistatus>"##;

        let found = read_collections(Kind::Calendars, HOME, body).unwrap();

        assert_eq!(found.len(), 1);
        let work = &found[0];
        assert_eq!(work.href, "https://dav.example.com/cal/jane/work%20things/");
        assert_eq!(work.name, "work things");
        assert_eq!(work.color.as_deref(), Some("#3555E0"));
        assert!(work.read_only && work.takes("VEVENT") && !work.takes("VTODO"));
        assert_eq!(version(work), "s:t&1");
    }

    #[test]
    fn reads_what_changed_and_what_is_gone() {
        let body = r#"<d:multistatus xmlns:d="DAV:">
<d:response><d:href>/cal/jane/work/1.ics</d:href><d:propstat><d:prop><d:getetag>"a"</d:getetag></d:prop><d:status>HTTP/1.1 200 OK</d:status></d:propstat></d:response>
<d:response><d:href>/cal/jane/work/2.ics</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response>
<d:response><d:href>/cal/jane/work/</d:href><d:status>HTTP/1.1 507 Insufficient Storage</d:status></d:response>
<d:sync-token>next</d:sync-token></d:multistatus>"#;

        let listing = read_listing(&format!("{HOME}work/"), body).unwrap();

        assert_eq!(
            listing.found,
            [(format!("{HOME}work/1.ics"), "\"a\"".to_owned())]
        );
        assert_eq!(listing.gone, [format!("{HOME}work/2.ics")]);
        assert!(listing.whole, "the server has more");
        assert_eq!(listing.token, "s:next");
    }

    #[test]
    fn copies_leave_out_pictures_and_bad_characters() {
        let card = "BEGIN:VCARD\r\nitem1.PHOTO;ENCODING=b:AAAA\r\n BBBB\r\nFN:Jane\r\n Doe\r\nEND:VCARD\r\n";
        assert_eq!(
            slim(card),
            "BEGIN:VCARD\r\nPHOTO:\r\nFN:Jane\r\n Doe\r\nEND:VCARD\r\n"
        );
        let body = "<m xmlns=\"DAV:\"><response><href>/x/a%40b.vcf</href><x xmlns=\"urn:ietf:params:xml:ns:carddav\"><address-data>a\u{b}b</address-data></x></response></m>";
        let found = read_objects(Kind::Contacts, HOME, body).unwrap();
        assert_eq!(found[0].2, "ab");
        assert_eq!(decoded(&found[0].0), "https://dav.example.com/x/a@b.vcf");
        assert_eq!(decoded("100%"), "100%");
    }
}
