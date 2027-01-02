//! The rows of a file with devices, as JSON Lines or CSV (RFC 4180). A row never appears in an error,
//! because it has an address.

use std::io::{self, BufRead, Read};

use anyhow::{Context, bail, ensure};
use serde_json::{Map, Value, value::RawValue};

/// What a row can have in the file, and as JSON.
pub const MAX_ROW_BYTES: usize = 1024 * 1024;

const TEXT_COLUMNS: &[&str] = &[
    "token",
    "fid",
    "user",
    "platform",
    "language",
    "time_zone",
    "app_version",
];

/// Has all topics of a device, with this between them.
const TOPICS_COLUMN: &str = "topics";
const TOPIC_SEPARATOR: char = ';';

/// How the name of a column with an attribute begins.
const ATTRIBUTE_PREFIX: &str = "attributes.";

pub struct Row {
    /// The one in which it begins, from 1.
    pub line: u64,
    /// The row as the API takes it, or what is wrong.
    pub json: Result<Box<RawValue>, String>,
}

enum Format {
    JsonLines,
    Csv(Vec<Column>),
}

enum Column {
    Text(&'static str),
    Topics,
    Attribute(Box<str>),
}

/// Reads rows one after the other, so that a file can be larger than the memory.
pub struct Rows<R> {
    input: R,
    format: Format,
    /// How many lines were read.
    lines: u64,
    /// A row that was read to find out the format.
    first: Option<Line>,
}

struct Line {
    text: Vec<u8>,
    is_too_long: bool,
}

impl Line {
    fn is_blank(&self) -> bool {
        self.text.trim_ascii().is_empty()
    }
}

impl<R: BufRead> Rows<R> {
    /// Finds out the format from the first line that has something.
    pub fn new(input: R) -> anyhow::Result<Self> {
        let mut rows = Self {
            input,
            format: Format::JsonLines,
            lines: 0,
            first: None,
        };
        let mut first = loop {
            let line =
                read_line(&mut rows.input, &mut rows.lines)?.context("the file has no rows")?;
            if !line.is_blank() {
                break line;
            }
        };
        if let Some(text) = first.text.strip_prefix(b"\xef\xbb\xbf") {
            first.text = text.to_vec();
        }
        if first.text.trim_ascii_start().starts_with(b"{") {
            rows.first = Some(first);
        } else {
            let names = str::from_utf8(&first.text).ok().and_then(split);
            let names = names.context("the first line is neither JSON nor the header of CSV")?;
            rows.format = Format::Csv(columns(&names)?);
        }
        Ok(rows)
    }

    /// How many lines were read, with those of the last row.
    pub fn lines(&self) -> u64 {
        self.lines
    }

    /// Fails only when the rest of the file cannot be read.
    pub fn next(&mut self) -> anyhow::Result<Option<Row>> {
        loop {
            let first = match self.first.take() {
                Some(first) => Some(first),
                None => read_line(&mut self.input, &mut self.lines)?,
            };
            let Some(line) = first else {
                return Ok(None);
            };
            if line.is_blank() {
                continue;
            }
            let number = self.lines;
            let json = match &self.format {
                Format::JsonLines => check_json(&line),
                Format::Csv(columns) => {
                    let record = read_record(&mut self.input, &mut self.lines, line)?;
                    to_json(columns, &record)
                }
            };
            return Ok(Some(Row { line: number, json }));
        }
    }
}

/// Reads the other lines of a record of CSV, which can have line breaks between quotes. Quotes are always
/// in pairs there, so an odd number means that the record goes on.
fn read_record(input: &mut impl BufRead, lines: &mut u64, first: Line) -> anyhow::Result<Vec<u8>> {
    let began_at = *lines;
    let has_open_quote = |text: &[u8]| {
        let quotes = text.iter().filter(|byte| **byte == b'"');
        quotes.count() % 2 == 1
    };
    ensure!(
        !first.is_too_long,
        "line {began_at} has more than {MAX_ROW_BYTES} bytes, so the end of its row is not known"
    );
    let mut record = first.text;
    let mut is_open = has_open_quote(&record);
    while is_open {
        let line = read_line(input, lines)?;
        let line = line.filter(|line| record.len() + line.text.len() <= MAX_ROW_BYTES);
        let line = line.with_context(|| {
            format!("a quote in the row that begins at line {began_at} has no end")
        })?;
        is_open ^= has_open_quote(&line.text);
        record.extend(line.text);
    }
    Ok(record)
}

/// A line with its end, or `None` after the last one. Of a line that is too long, only the start.
fn read_line(input: &mut impl BufRead, lines: &mut u64) -> io::Result<Option<Line>> {
    let mut text = Vec::new();
    let mut limited = input.by_ref().take(MAX_ROW_BYTES as u64);
    if limited.read_until(b'\n', &mut text)? == 0 {
        return Ok(None);
    }
    *lines += 1;
    let is_too_long = text.len() == MAX_ROW_BYTES && !text.ends_with(b"\n") && skip_line(input)?;
    Ok(Some(Line { text, is_too_long }))
}

/// Skips the rest of a line. `false` when there is none.
fn skip_line(input: &mut impl BufRead) -> io::Result<bool> {
    let mut has_rest = false;
    loop {
        let rest = input.fill_buf()?;
        if rest.is_empty() {
            return Ok(has_rest);
        }
        has_rest = true;
        let end = rest.iter().position(|byte| *byte == b'\n');
        let count = end.map_or(rest.len(), |end| end + 1);
        input.consume(count);
        if end.is_some() {
            return Ok(true);
        }
    }
}

fn too_long() -> String {
    format!("the row has more than {MAX_ROW_BYTES} bytes")
}

/// The server looks at what is in the row. Here it only must not make the whole request invalid.
fn check_json(line: &Line) -> Result<Box<RawValue>, String> {
    if line.is_too_long {
        return Err(too_long());
    }
    serde_json::from_slice(line.text.trim_ascii()).map_err(|_| "the line is not JSON".into())
}

fn columns(names: &[String]) -> anyhow::Result<Vec<Column>> {
    let mut columns = Vec::new();
    for (index, name) in names.iter().enumerate() {
        let name = name.trim();
        let number = index + 1;
        ensure!(
            !names[..index].iter().any(|other| other.trim() == name),
            "column {number} has the name of an earlier one"
        );
        let text = TEXT_COLUMNS.iter().find(|column| **column == name);
        let attribute = name.strip_prefix(ATTRIBUTE_PREFIX);
        columns.push(match (text, attribute) {
            (Some(text), _) => Column::Text(text),
            (None, Some(attribute)) => Column::Attribute(attribute.into()),
            (None, None) if name == TOPICS_COLUMN => Column::Topics,
            // Not quoted: without a header, this is the first device.
            (None, None) => bail!(
                "the name of column {number} is not known; the first line must have the names {}, \
                 {TOPICS_COLUMN} or {ATTRIBUTE_PREFIX}NAME, with commas between them",
                TEXT_COLUMNS.join(", ")
            ),
        });
    }
    let has = |name| {
        let is_it = |column: &Column| matches!(column, Column::Text(text) if *text == name);
        columns.iter().any(is_it)
    };
    ensure!(
        (has("token") || has("fid")) && has("user") && has("platform"),
        "the columns must have user, platform, and token or fid"
    );
    Ok(columns)
}

fn to_json(columns: &[Column], record: &[u8]) -> Result<Box<RawValue>, String> {
    let text = str::from_utf8(record).map_err(|_| "the row is not UTF-8")?;
    let fields = split(text).ok_or("a quote is not at the start or the end of its field")?;
    if fields.len() != columns.len() {
        let (fields, columns) = (fields.len(), columns.len());
        return Err(format!(
            "the row has {fields} fields, but the header has {columns}"
        ));
    }
    let mut row = Map::new();
    let mut attributes = Map::new();
    for (column, field) in columns.iter().zip(fields) {
        if field.is_empty() {
            continue;
        }
        match column {
            Column::Text(name) => {
                row.insert((*name).into(), field.into());
            }
            Column::Topics => {
                let topics = field.split(TOPIC_SEPARATOR).map(str::trim);
                let topics: Vec<&str> = topics.filter(|topic| !topic.is_empty()).collect();
                row.insert(TOPICS_COLUMN.into(), topics.into());
            }
            Column::Attribute(name) => {
                attributes.insert((**name).into(), field.into());
            }
        }
    }
    if !attributes.is_empty() {
        row.insert("attributes".into(), Value::Object(attributes));
    }
    let json = Value::Object(row).to_string();
    // Characters that JSON escapes can make it longer.
    if json.len() > MAX_ROW_BYTES {
        return Err(too_long());
    }
    Ok(RawValue::from_string(json).expect("it was just made"))
}

/// The fields of a record. `None` when a quote is at a wrong place.
fn split(record: &str) -> Option<Vec<String>> {
    let record = record.strip_suffix('\n').unwrap_or(record);
    let mut rest = record.strip_suffix('\r').unwrap_or(record);
    let mut fields = Vec::new();
    loop {
        let mut field = String::new();
        if let Some(quoted) = rest.strip_prefix('"') {
            rest = quoted;
            loop {
                let (text, after) = rest.split_once('"')?;
                field.push_str(text);
                rest = after;
                // Two quotes stand for one in the text.
                let Some(after) = rest.strip_prefix('"') else {
                    break;
                };
                field.push('"');
                rest = after;
            }
        } else {
            let (text, after) = rest.split_at(rest.find(',').unwrap_or(rest.len()));
            if text.contains('"') {
                return None;
            }
            field.push_str(text);
            rest = after;
        }
        fields.push(field);
        if rest.is_empty() {
            return Some(fields);
        }
        rest = rest.strip_prefix(',')?;
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The rows with their lines. Those that are wrong have only the problem.
    fn read(text: &str) -> anyhow::Result<Vec<(u64, Value)>> {
        let mut rows = Rows::new(text.as_bytes())?;
        let mut all = Vec::new();
        while let Some(row) = rows.next()? {
            let value = match row.json {
                Ok(json) => serde_json::from_str(json.get()).unwrap(),
                Err(problem) => problem.into(),
            };
            all.push((row.line, value));
        }
        Ok(all)
    }

    fn problem(text: &str) -> String {
        let error = read(text).unwrap_err();
        assert!(!format!("{error:#}").contains("hunter2"), "{error:#}");
        format!("{error:#}")
    }

    #[test]
    fn reads_json_lines() {
        let text = "\n{\"token\": \"a\"}\r\n\n  {\"token\": \"b\"}\nhunter2\n{\"token\": \"c\"}";
        let rows = read(text).unwrap();
        assert_eq!(
            rows,
            [
                (2, json!({ "token": "a" })),
                (4, json!({ "token": "b" })),
                (5, json!("the line is not JSON")),
                (6, json!({ "token": "c" })),
            ]
        );
        let marked = read("\u{feff}{\"token\": \"a\"}").unwrap();
        assert_eq!(marked, [(1, json!({ "token": "a" }))]);
    }

    #[test]
    fn reads_csv() {
        let text = "\u{feff}user, token,platform,topics,attributes.plan,language\r\n\
                    ann,a:1,android,news; sport;,pro,de\r\n\
                    \r\n\
                    \"Smith, \"\"Bob\"\"\",b,ios,,,\r\n\
                    \"two\nlines\",c,ios,,,\r\n\
                    eve,d,web,,,";
        assert_eq!(
            read(text).unwrap(),
            [
                (
                    2,
                    json!({
                        "user": "ann",
                        "token": "a:1",
                        "platform": "android",
                        "topics": ["news", "sport"],
                        "attributes": { "plan": "pro" },
                        "language": "de",
                    })
                ),
                (
                    4,
                    json!({ "user": "Smith, \"Bob\"", "token": "b", "platform": "ios" })
                ),
                (
                    5,
                    json!({ "user": "two\nlines", "token": "c", "platform": "ios" })
                ),
                (7, json!({ "user": "eve", "token": "d", "platform": "web" })),
            ]
        );
    }

    #[test]
    fn a_wrong_row_of_csv_does_not_stop_the_others() {
        let rows = read(
            "token,user,platform\n\
             hunter2,ann\n\
             \"hunter\"2,ann,ios\n\
             hun\"\"ter2,ann,ios\n\
             a,ann,ios\n",
        );
        let wrong_quote = json!("a quote is not at the start or the end of its field");
        assert_eq!(
            rows.unwrap(),
            [
                (2, json!("the row has 2 fields, but the header has 3")),
                (3, wrong_quote.clone()),
                (4, wrong_quote),
                (5, json!({ "token": "a", "user": "ann", "platform": "ios" })),
            ]
        );
    }

    #[test]
    fn says_why_a_file_cannot_be_read() {
        assert_eq!(problem(""), "the file has no rows");
        assert_eq!(problem("\n \n"), "the file has no rows");
        let no_header = problem("hunter2,ann,ios\n");
        assert!(no_header.starts_with("the name of column 1 is not known;"));
        assert!(problem("[{\"token\": \"hunter2\"}]").contains("neither JSON nor"));
        assert_eq!(
            problem("token,user,token,platform\n"),
            "column 3 has the name of an earlier one"
        );
        assert_eq!(
            problem("token,user\n"),
            "the columns must have user, platform, and token or fid"
        );
        assert_eq!(
            problem("token,user,platform\na,ann,ios\n\"hunter2,ann,ios\nb,ann,ios\n"),
            "a quote in the row that begins at line 3 has no end"
        );
    }

    #[test]
    fn a_long_row_is_not_kept() {
        let long = "x".repeat(MAX_ROW_BYTES);
        let rows = read(&format!("{{}}\n{{\"token\": \"{long}\"}}\n{{}}\n")).unwrap();
        let problem = json!("the row has more than 1048576 bytes");
        assert_eq!(rows, [(1, json!({})), (2, problem.clone()), (3, json!({}))]);
        // Each of these characters has six in JSON.
        let escaped = "\u{1}".repeat(MAX_ROW_BYTES / 4);
        let rows = read(&format!("token,user,platform\n{escaped},ann,ios\n")).unwrap();
        assert_eq!(rows, [(2, problem)]);
    }
}
