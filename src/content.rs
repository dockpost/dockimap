//! Content lines, which iCalendar (RFC 5545) and vCard (RFC 6350) share: read into blocks, changed
//! there and written back with everything this provider does not know.

/// Deeper than any calendar goes; what a server sends must not exhaust the stack.
const MAX_DEPTH: usize = 8;

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// An unfolded line.
    Line(String),
    Block(Block),
}

/// What stands between a `BEGIN` and its `END`.
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    /// In capitals.
    pub name: String,
    pub items: Vec<Item>,
}

/// A content line, taken apart.
#[derive(Debug, PartialEq)]
pub struct Property<'a> {
    /// What binds lines to each other in vCards, such as `item1`.
    pub group: Option<&'a str>,
    /// In capitals.
    pub name: String,
    params: Vec<(String, String)>,
    /// Still escaped.
    pub value: &'a str,
}

impl<'a> Property<'a> {
    pub fn parse(line: &'a str) -> Self {
        let mut quoted = false;
        let mut outside = |c: char| {
            quoted ^= c == '"';
            !quoted
        };
        let mut cuts = Vec::new();
        let mut colon = line.len();
        for (i, c) in line.char_indices() {
            if outside(c) && c == ':' {
                colon = i;
                break;
            }
            if c == ';' && !quoted_before(line, i) {
                cuts.push(i);
            }
        }
        let mut parts = Vec::new();
        let mut start = 0;
        for cut in cuts.into_iter().chain([colon]) {
            parts.push(&line[start..cut]);
            start = cut + 1;
        }
        let full = parts.remove(0);
        let (group, name) = match full.split_once('.') {
            Some((group, name)) => (Some(group), name),
            None => (None, full),
        };
        let params = parts.into_iter().map(|p| match p.split_once('=') {
            Some((name, value)) => (name.trim().to_ascii_uppercase(), value.to_owned()),
            // As old vCards say it: `TEL;HOME:`.
            None => ("TYPE".to_owned(), p.to_owned()),
        });
        Self {
            group,
            name: name.trim().to_ascii_uppercase(),
            params: params.collect(),
            value: line.get(colon + 1..).unwrap_or_default(),
        }
    }

    /// The first value of a parameter, without quotes.
    pub fn param(&self, name: &str) -> Option<&str> {
        let found = self.params.iter().find(|(n, _)| n == name)?;
        Some(found.1.trim_matches('"'))
    }

    /// All its types, in small letters.
    pub fn types(&self) -> Vec<String> {
        (self.params.iter().filter(|(n, _)| n == "TYPE"))
            .flat_map(|(_, v)| v.trim_matches('"').split(','))
            .map(|t| t.trim().to_ascii_lowercase())
            .collect()
    }

    /// The line with other types and another value, still in its group and with its other
    /// parameters.
    pub fn with(&self, types: &[String], value: &str) -> String {
        let mut line = self.group.map(|g| format!("{g}.")).unwrap_or_default();
        line.push_str(&self.name);
        for (name, value) in self.params.iter().filter(|(n, _)| n != "TYPE") {
            line.push_str(&format!(";{name}={value}"));
        }
        for t in types {
            line.push_str(&format!(";TYPE={t}"));
        }
        format!("{line}:{value}")
    }

    /// The line with this parameter set, as the last one.
    pub fn with_param(&self, name: &str, value: &str) -> String {
        let mut line = self.group.map(|g| format!("{g}.")).unwrap_or_default();
        line.push_str(&self.name);
        for (name, value) in self.params.iter().filter(|(n, _)| n != name) {
            line.push_str(&format!(";{name}={value}"));
        }
        format!("{line};{name}={value}:{}", self.value)
    }

    pub fn text(&self) -> String {
        unescape(self.value)
    }
}

fn quoted_before(line: &str, at: usize) -> bool {
    line[..at].bytes().filter(|b| *b == b'"').count() % 2 == 1
}

impl Block {
    pub fn new(name: &str, lines: Vec<String>) -> Self {
        Self {
            name: name.to_owned(),
            items: lines.into_iter().map(Item::Line).collect(),
        }
    }

    /// The first block of a text, such as a whole `VCALENDAR`.
    pub fn parse(text: &str) -> Option<Self> {
        let mut open: Vec<Self> = Vec::new();
        for line in unfold(text) {
            let property = Property::parse(&line);
            match property.name.as_str() {
                "BEGIN" if open.len() == MAX_DEPTH => return None,
                "BEGIN" => {
                    let name = property.value.trim().to_ascii_uppercase();
                    open.push(Self::new(&name, Vec::new()));
                }
                "END" => {
                    let done = open.pop()?;
                    match open.last_mut() {
                        Some(outer) => outer.items.push(Item::Block(done)),
                        None => return Some(done),
                    }
                }
                _ => {
                    if let Some(block) = open.last_mut() {
                        block.items.push(Item::Line(line));
                    }
                }
            }
        }
        None
    }

    pub fn write(&self) -> String {
        let mut text = String::new();
        self.write_to(&mut text);
        text
    }

    fn write_to(&self, text: &mut String) {
        fold(&format!("BEGIN:{}", self.name), text);
        for item in &self.items {
            match item {
                Item::Line(line) => fold(line, text),
                Item::Block(block) => block.write_to(text),
            }
        }
        fold(&format!("END:{}", self.name), text);
    }

    pub fn properties(&self) -> impl Iterator<Item = Property<'_>> {
        self.items.iter().filter_map(|item| match item {
            Item::Line(line) => Some(Property::parse(line)),
            Item::Block(_) => None,
        })
    }

    pub fn get(&self, name: &str) -> Option<Property<'_>> {
        self.properties().find(|p| p.name == name)
    }

    /// The text of a property, empty if it is missing.
    pub fn text(&self, name: &str) -> String {
        self.get(name).map(|p| p.text()).unwrap_or_default()
    }

    pub fn blocks<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Self> {
        self.items.iter().filter_map(move |item| match item {
            Item::Block(block) if block.name == name => Some(block),
            _ => None,
        })
    }

    pub fn blocks_mut<'a>(&'a mut self, name: &'a str) -> impl Iterator<Item = &'a mut Self> {
        self.items.iter_mut().filter_map(move |item| match item {
            Item::Block(block) if block.name == name => Some(block),
            _ => None,
        })
    }

    pub fn remove(&mut self, names: &[&str]) {
        self.items.retain(|item| match item {
            Item::Line(line) => !names.contains(&Property::parse(line).name.as_str()),
            Item::Block(_) => true,
        });
    }

    /// Adds lines before the blocks inside, where they belong.
    pub fn add(&mut self, lines: impl IntoIterator<Item = String>) {
        let is_block = |item: &Item| matches!(item, Item::Block(_));
        let at = self.items.iter().position(is_block);
        let at = at.unwrap_or(self.items.len());
        self.items.splice(at..at, lines.into_iter().map(Item::Line));
    }
}

/// The lines of a text, with those that go on joined.
fn unfold(text: &str) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for line in text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)) {
        match (line.strip_prefix([' ', '\t']), lines.last_mut()) {
            (Some(more), Some(last)) => last.push_str(more),
            _ if line.is_empty() => {}
            _ => lines.push(line.to_owned()),
        }
    }
    lines
}

/// Writes a line in pieces of 75 octets at most.
fn fold(line: &str, text: &mut String) {
    let mut width = 0;
    for c in line.chars() {
        if width + c.len_utf8() > 75 {
            text.push_str("\r\n ");
            width = 1;
        }
        text.push(c);
        width += c.len_utf8();
    }
    text.push_str("\r\n");
}

pub fn escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace(';', "\\;")
        .replace(',', "\\,")
        .replace("\r\n", "\\n")
        .replace(['\n', '\r'], "\\n")
}

pub fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match (c, c == '\\') {
            (_, true) => match chars.next() {
                Some('n' | 'N') => out.push('\n'),
                Some(other) => out.push(other),
                None => {}
            },
            (c, _) => out.push(c),
        }
    }
    out
}

/// The parts of a value such as a name or an address, still escaped.
pub fn parts(value: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut escaped) = (0, false);
    for (i, c) in value.char_indices() {
        if c == ';' && !escaped {
            out.push(&value[start..i]);
            start = i + 1;
        }
        escaped = c == '\\' && !escaped;
    }
    out.push(&value[start..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_comes_apart_and_together() {
        let line = r#"item1.TEL;TYPE="home,voice";X-A="a;b:c";CELL:+49;1"#;
        let property = Property::parse(line);

        assert_eq!(
            (property.group, property.name.as_str()),
            (Some("item1"), "TEL")
        );
        assert_eq!(property.types(), ["home", "voice", "cell"]);
        assert_eq!(property.param("X-A"), Some("a;b:c"));
        assert_eq!(property.value, "+49;1");
        assert_eq!(
            property.with(&["work".into()], "1"),
            r#"item1.TEL;X-A="a;b:c";TYPE=work:1"#
        );
        assert_eq!(Property::parse("nonsense").value, "");
    }

    #[test]
    fn blocks_are_written_back_as_they_were() {
        let long = format!("X-LONG:{}", "ä".repeat(80));
        let text = format!(
            "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n{long}\r\nBEGIN:VEVENT\r\nUID:1\r\nBEGIN:VALARM\r\nACTION:DISPLAY\r\nEND:VALARM\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n"
        );
        let mut block = Block::parse(&text).unwrap();
        let written = block.write();

        assert!(written.lines().all(|l| l.len() <= 75), "{written}");
        assert_eq!(Block::parse(&written).as_ref(), Some(&block));
        let event = block.blocks_mut("VEVENT").next().unwrap();
        event.remove(&["UID"]);
        event.add(["UID:2".to_owned()]);
        assert!(
            block
                .write()
                .contains("BEGIN:VEVENT\r\nUID:2\r\nBEGIN:VALARM")
        );
        assert_eq!(Block::parse(&"BEGIN:A\r\n".repeat(100_000)), None);
        assert_eq!(Block::parse("BEGIN:A\r\nUID:1"), None);
    }

    #[test]
    fn texts_keep_their_special_characters() {
        let text = "a, b; c\\n\nd";
        assert_eq!(unescape(&escape(text)), text);
        assert_eq!(parts(r"Do\;e;Jane;;"), [r"Do\;e", "Jane", "", ""]);
    }
}
