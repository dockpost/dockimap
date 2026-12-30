//! A conversation with an IMAP server over a connection the core signed in.

use std::collections::HashSet;

use crate::dockpost::provider::connections::{self, Connection, Part};
use crate::parse::{self, Value, code, literal_size, values};
use crate::{Error, broken, unreachable};

/// The longest answer to wait for; the core stops the whole call after five minutes.
const PATIENCE: u32 = 60_000;
/// The largest single answer, such as one part of a message.
const MAX_ANSWER: usize = 80 << 20;

pub struct Session {
    connection: Connection,
    /// Received and not read yet, from `at` on.
    buffer: Vec<u8>,
    at: usize,
    tag: u32,
    capabilities: HashSet<String>,
    /// The open folder, and whether it may be changed.
    selected: Option<(String, bool)>,
}

/// The server's answer to one command.
pub struct Answer {
    /// What came before the last line: each the values after `*`.
    pub data: Vec<Vec<Value>>,
    /// The text of the last line, and of `* OK` lines, with their codes.
    pub texts: Vec<String>,
}

impl Answer {
    /// The words of the code that begins with `name`, such as `COPYUID`.
    pub fn code(&self, name: &str) -> Option<Vec<String>> {
        let codes = self.texts.iter().map(|t| code(t));
        codes.into_iter().find(|c| c[0].eq_ignore_ascii_case(name))
    }

    /// The messages of a `FETCH`, each its names and values.
    pub fn messages(&self) -> impl Iterator<Item = &[Value]> {
        self.data.iter().filter_map(|line| {
            let kind = line.get(1)?.bytes()?;
            kind.eq_ignore_ascii_case(b"FETCH")
                .then(|| line.get(2))??
                .list()
                .into()
        })
    }

    /// The UIDs a `UID SEARCH` found.
    pub fn found(&self) -> Vec<u32> {
        self.of("SEARCH")
            .flat_map(|line| line.iter().filter_map(Value::number))
            .filter_map(|n| u32::try_from(n).ok())
            .collect()
    }

    /// The lines that begin with `name`, without it.
    pub fn of<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a [Value]> {
        self.data.iter().filter_map(move |line| {
            let kind = line.first()?.bytes()?;
            kind.eq_ignore_ascii_case(name.as_bytes())
                .then(|| &line[1..])
        })
    }
}

impl Session {
    pub fn open() -> Result<Self, Error> {
        let mut session = Self {
            connection: connections::open("imap").map_err(broken)?,
            buffer: Vec::new(),
            at: 0,
            tag: 0,
            capabilities: HashSet::new(),
            selected: None,
        };
        let answer = session.command("CAPABILITY")?;
        session.capabilities = answer
            .of("CAPABILITY")
            .flatten()
            .filter_map(Value::text)
            .map(|c| c.to_ascii_uppercase())
            .collect();
        if session.can("QRESYNC") {
            session.command("ENABLE QRESYNC")?;
        }
        Ok(session)
    }

    pub fn can(&self, capability: &str) -> bool {
        self.capabilities.contains(capability)
    }

    pub fn gmail(&self) -> bool {
        self.can("X-GM-EXT-1")
    }

    pub fn command(&mut self, command: &str) -> Result<Answer, Error> {
        let mut answers = self.commands(&[command.to_owned()])?;
        answers.remove(0)
    }

    /// Runs a command on a range of UIDs, given as `7:20` or `7:*`. A server may cover only the
    /// end of a large one (RFC 9738), so it is repeated until all is covered.
    pub fn ranged(
        &mut self,
        from: i64,
        to: Option<i64>,
        command: impl Fn(&str) -> String,
    ) -> Result<Vec<Answer>, Error> {
        let mut end = to.map_or("*".to_owned(), |to| to.to_string());
        let mut answers = Vec::new();
        loop {
            let answer = self.command(&command(&format!("{from}:{end}")))?;
            let lowest = answer
                .code("MESSAGELIMIT")
                .and_then(|c| c.get(2)?.parse::<i64>().ok());
            answers.push(answer);
            match lowest {
                Some(lowest) if lowest > from && end != (lowest - 1).to_string() => {
                    end = (lowest - 1).to_string();
                }
                _ => return Ok(answers),
            }
        }
    }

    /// The UIDs in a range that fit `criteria`.
    pub fn search(
        &mut self,
        from: i64,
        to: Option<i64>,
        criteria: &str,
    ) -> Result<Vec<u32>, Error> {
        let answers = self.ranged(from, to, |range| {
            format!("UID SEARCH UID {range}{criteria}")
        })?;
        Ok(answers.iter().flat_map(Answer::found).collect())
    }

    /// Sends all commands at once and reads all answers: one round trip.
    pub fn commands(&mut self, commands: &[String]) -> Result<Vec<Result<Answer, Error>>, Error> {
        let first = self.tag + 1;
        let mut lines = String::new();
        for command in commands {
            self.tag += 1;
            lines.push_str(&format!("a{} {command}\r\n", self.tag));
        }
        self.write(vec![Part::Bytes(lines.into_bytes())])?;
        (first..=self.tag).map(|tag| self.answer(tag)).collect()
    }

    fn write(&self, parts: Vec<Part>) -> Result<(), Error> {
        self.connection.write(&parts).map_err(broken)
    }

    /// Reads up to the end of the command `tag`. The outer error is a lost connection, the inner
    /// one a refusal.
    fn answer(&mut self, tag: u32) -> Result<Result<Answer, Error>, Error> {
        let tag = format!("a{tag} ");
        let mut answer = Answer {
            data: Vec::new(),
            texts: Vec::new(),
        };
        loop {
            let line = self
                .line(PATIENCE)?
                .ok_or_else(|| unreachable("the server went quiet"))?;
            if let Some(end) = line.strip_prefix(tag.as_bytes()) {
                let end = String::from_utf8_lossy(end).trim_end().to_owned();
                let (status, text) = end.split_once(' ').unwrap_or((&end, ""));
                answer.texts.insert(0, text.to_owned());
                if status.eq_ignore_ascii_case("OK") {
                    return Ok(Ok(answer));
                }
                return Ok(Err(refusal(text)));
            }
            let Some(rest) = line.strip_prefix(b"* ") else {
                continue;
            };
            let word = rest.split(|b| *b == b' ').next().unwrap_or_default();
            match word.to_ascii_uppercase().as_slice() {
                b"OK" | b"NO" | b"BAD" => {
                    let text = String::from_utf8_lossy(&rest[word.len()..]);
                    answer.texts.push(text.trim().to_owned());
                }
                b"BYE" => return Err(unreachable("the server ended the connection")),
                _ => answer.data.push(values(rest)),
            }
        }
    }

    /// One whole line of the server with the literals in it; `None` if none comes within `wait`.
    pub fn line(&mut self, wait: u32) -> Result<Option<Vec<u8>>, Error> {
        // Up to here the line is complete, and up to there searched for its end.
        let (mut whole, mut searched) = (self.at, self.at);
        loop {
            let end = self.buffer[searched..]
                .windows(2)
                .position(|w| w == b"\r\n");
            if let Some(end) = end.map(|e| searched + e + 2) {
                let text = &self.buffer[whole..end];
                // The text of a status is for people, whatever it ends with.
                let status = [&b"* OK"[..], b"* NO", b"* BAD", b"* BYE", b"a"]
                    .iter()
                    .any(|s| whole == self.at && text.starts_with(s));
                match literal_size(text).filter(|_| !status) {
                    Some(size) if size > MAX_ANSWER || end - self.at > MAX_ANSWER => {
                        return Err(Error::Failed("the server's answer is too large".into()));
                    }
                    Some(size) => {
                        whole = end + size;
                        while self.buffer.len() < whole {
                            if !self.receive(PATIENCE)? {
                                return Err(unreachable("the server went quiet"));
                            }
                        }
                        searched = whole;
                        continue;
                    }
                    None => {
                        let line = self.buffer[self.at..end].to_vec();
                        self.at = end;
                        if self.at == self.buffer.len() {
                            self.buffer.clear();
                            self.at = 0;
                        }
                        return Ok(Some(line));
                    }
                }
            }
            searched = self.buffer.len().saturating_sub(1).max(searched);
            if self.buffer.len() - self.at > MAX_ANSWER {
                return Err(Error::Failed("the server's answer is too large".into()));
            }
            if !self.receive(wait)? {
                return Ok(None);
            }
        }
    }

    /// Whether something came within `wait`.
    fn receive(&mut self, wait: u32) -> Result<bool, Error> {
        match self.connection.read(wait).map_err(broken)? {
            None => Ok(false),
            Some(bytes) if bytes.is_empty() => Err(unreachable("the server closed the connection")),
            Some(bytes) => {
                self.buffer.extend(bytes);
                Ok(true)
            }
        }
    }

    /// Opens a folder for reading, or also for changing.
    pub fn select(&mut self, path: &str, change: bool) -> Result<(), Error> {
        let open = |(p, c): &(String, bool)| p == path && (*c || !change);
        if self.selected.as_ref().is_some_and(open) {
            return Ok(());
        }
        self.selected = None;
        let command = if change { "SELECT" } else { "EXAMINE" };
        self.command(&format!("{command} {}", quote(path)))?;
        self.selected = Some((path.to_owned(), change));
        Ok(())
    }

    /// Commands need no folder that may just be gone.
    pub fn deselect(&mut self) {
        if self.selected.take().is_some() && self.can("UNSELECT") {
            let _ = self.command("UNSELECT");
        }
    }

    /// Begins to listen for news of the open folder; whether some came right away.
    pub fn idle(&mut self) -> Result<bool, Error> {
        self.tag += 1;
        let mut news = false;
        self.write(vec![Part::Bytes(
            format!("a{} IDLE\r\n", self.tag).into_bytes(),
        )])?;
        loop {
            let line = self
                .line(PATIENCE)?
                .ok_or_else(|| unreachable("the server went quiet"))?;
            if line.starts_with(b"+") {
                return Ok(news);
            }
            news |= line.starts_with(b"* ") && !line.starts_with(b"* OK");
            if line.starts_with(format!("a{} ", self.tag).as_bytes()) {
                return Err(unreachable("the server refused to tell of news"));
            }
        }
    }

    pub fn end_idle(&mut self) -> Result<Answer, Error> {
        self.write(vec![Part::Bytes(b"DONE\r\n".to_vec())])?;
        self.answer(self.tag)?
    }

    /// Stores a message of `size` bytes; the answer may name its UID.
    pub fn append(
        &mut self,
        path: &str,
        flags: &str,
        message: Vec<Part>,
        size: u64,
    ) -> Result<Option<u32>, Error> {
        self.tag += 1;
        let line = format!(
            "a{} APPEND {} ({flags}) {{{size}}}\r\n",
            self.tag,
            quote(path)
        );
        self.write(vec![Part::Bytes(line.into_bytes())])?;
        loop {
            let line = self
                .line(PATIENCE)?
                .ok_or_else(|| unreachable("the server went quiet"))?;
            if line.starts_with(b"+") {
                break;
            }
            let tag = format!("a{} ", self.tag);
            if let Some(end) = line.strip_prefix(tag.as_bytes()) {
                let end = String::from_utf8_lossy(end).trim_end().to_owned();
                return Err(refusal(end.split_once(' ').map_or("", |(_, text)| text)));
            }
        }
        self.write(message)?;
        self.write(vec![Part::Bytes(b"\r\n".to_vec())])?;
        let answer = self.answer(self.tag)??;
        Ok(answer
            .code("APPENDUID")
            .and_then(|c| c.get(2)?.parse().ok()))
    }

    /// Moves messages of the open folder; returns their new UIDs, if the server names them.
    pub fn move_to(&mut self, uids: &[u32], path: &str) -> Result<Vec<(u32, u32)>, Error> {
        let set = parse::set(uids.iter().copied());
        if self.can("MOVE") {
            let answer = self.command(&format!("UID MOVE {set} {}", quote(path)))?;
            return Ok(copied(&answer));
        }
        let new = self.copy_to(uids, path)?;
        self.expunge(uids)?;
        Ok(new)
    }

    pub fn copy_to(&mut self, uids: &[u32], path: &str) -> Result<Vec<(u32, u32)>, Error> {
        let set = parse::set(uids.iter().copied());
        let answer = self.command(&format!("UID COPY {set} {}", quote(path)))?;
        Ok(copied(&answer))
    }

    /// Removes messages of the open folder for good. Without `UIDPLUS` they are only marked: a
    /// plain `EXPUNGE` would also remove what other clients marked. Marked ones never show.
    pub fn expunge(&mut self, uids: &[u32]) -> Result<(), Error> {
        let set = parse::set(uids.iter().copied());
        self.command(&format!("UID STORE {set} +FLAGS.SILENT (\\Deleted)"))?;
        if self.can("UIDPLUS") {
            self.command(&format!("UID EXPUNGE {set}"))?;
        }
        Ok(())
    }
}

/// The pairs of old and new UIDs in a `COPYUID` code.
fn copied(answer: &Answer) -> Vec<(u32, u32)> {
    let pairs = answer.code("COPYUID").and_then(|code| {
        let (old, new) = (parse::numbers(code.get(2)?)?, parse::numbers(code.get(3)?)?);
        (old.len() == new.len()).then(|| old.into_iter().zip(new).collect())
    });
    pairs.unwrap_or_default()
}

/// RFC 5530 names what passes; everything else is a no.
fn refusal(text: &str) -> Error {
    let code = code(text)[0].to_ascii_uppercase();
    let text = format!("the mail server says: {text}");
    match code.as_str() {
        "UNAVAILABLE" | "INUSE" | "LIMIT" | "SERVERBUG" => Error::Unreachable(text),
        _ => Error::Failed(text),
    }
}

/// A quoted string. Folder names come from the server or are encoded, so they are ASCII; what is
/// not goes out as it came.
pub fn quote(text: &str) -> String {
    let clean: String = text.chars().filter(|c| !c.is_control()).collect();
    format!("\"{}\"", clean.replace('\\', "\\\\").replace('"', "\\\""))
}
