#![forbid(unsafe_code)]
//! Reads the objects of JSON sources, and looks up columns in them.

#![expect(
    clippy::redundant_pub_crate,
    reason = "pub(crate) satisfies rustc unreachable_pub inside private module json"
)]

use std::borrow::Cow;
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Lines};
use std::iter;
use std::path::Path;

use serde::Deserialize;
use serde_json::{Map, Value};
use silt_engine::text::LIST_SEPARATOR;

use crate::{BuildError, Result};

const BYTE_ORDER_MARK: &str = "\u{feff}";

/// Where an object is in its source, to tell which one is wrong.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Place {
    /// Line of a JSONL file, counted from 1.
    Line(usize),
    /// Item of a JSON array, counted from 1.
    Item(usize),
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Line(line) => write!(f, "JSONL line {line}"),
            Self::Item(item) => write!(f, "item {item} of the JSON array"),
        }
    }
}

fn not_an_object(place: Place) -> BuildError {
    BuildError::InvalidSchema(format!("{place} is not a JSON object"))
}

/// Returns the objects of a file with one per line.
pub(crate) fn read_lines(path: &Path) -> Result<impl Iterator<Item = ObjectResult> + use<>> {
    let mut lines: iter::Enumerate<Lines<_>> =
        BufReader::new(File::open(path)?).lines().enumerate();
    Ok(iter::from_fn(move || {
        loop {
            let (line_idx, line) = lines.next()?;
            let raw_line = match line {
                Ok(raw_line) => raw_line,
                Err(err) => return Some(Err(err.into())),
            };
            let line = if line_idx == 0 {
                raw_line.strip_prefix(BYTE_ORDER_MARK).unwrap_or(&raw_line)
            } else {
                &raw_line
            };
            if line.trim().is_empty() {
                continue;
            }
            let place = Place::Line(line_idx.saturating_add(1));
            return Some(match serde_json::from_str(line) {
                Ok(Value::Object(object)) => Ok((place, object)),
                Ok(_) => Err(not_an_object(place)),
                Err(err) => Err(err.into()),
            });
        }
    }))
}

/// Returns the objects of a file that is an array of them. Only one is in memory at a time.
pub(crate) fn read_array(path: &Path) -> Result<impl Iterator<Item = ObjectResult> + use<>> {
    let mut array = ArrayReader {
        input: BufReader::new(File::open(path)?),
        items: 0,
    };
    array.open()?;
    Ok(iter::from_fn(move || array.next_object().transpose()))
}

/// An object of a source with its place.
pub(crate) type ObjectResult = Result<(Place, Map<String, Value>)>;

struct ArrayReader<R> {
    input: R,
    /// How many items were read.
    items: usize,
}

impl<R: BufRead> ArrayReader<R> {
    /// Reads up to the first item.
    fn open(&mut self) -> Result<()> {
        if self
            .input
            .fill_buf()?
            .starts_with(BYTE_ORDER_MARK.as_bytes())
        {
            self.input.consume(BYTE_ORDER_MARK.len());
        }
        if self.next_byte()? == Some(b'[') {
            self.input.consume(1);
            return Ok(());
        }
        Err(BuildError::InvalidSchema(
            "a .json source has to be an array of objects, such as [{\"id\": 1}, {\"id\": 2}]. Name a file with one object per line .jsonl"
                .to_owned(),
        ))
    }

    /// Returns the next byte that is not white space, without going on.
    fn next_byte(&mut self) -> io::Result<Option<u8>> {
        loop {
            let buffered = self.input.fill_buf()?;
            if buffered.is_empty() {
                return Ok(None);
            }
            let space = |byte: &u8| matches!(byte, b' ' | b'\n' | b'\r' | b'\t');
            let spaces = buffered.iter().take_while(|byte| space(byte)).count();
            let found = buffered.get(spaces).copied();
            self.input.consume(spaces);
            if found.is_some() {
                return Ok(found);
            }
        }
    }

    fn next_object(&mut self) -> Result<Option<(Place, Map<String, Value>)>> {
        let place = Place::Item(self.items.saturating_add(1));
        let mut next = self.next_byte()?;
        if next == Some(b']') {
            self.input.consume(1);
            return match self.next_byte()? {
                None => Ok(None),
                Some(_) => Err(BuildError::InvalidSchema(
                    "the .json source goes on after its array".to_owned(),
                )),
            };
        }
        if self.items > 0 {
            if next != Some(b',') {
                return Err(BuildError::InvalidSchema(format!(
                    "expected a comma or the end of the array before {place}"
                )));
            }
            self.input.consume(1);
            next = self.next_byte()?;
        }
        if next != Some(b'{') {
            return Err(not_an_object(place));
        }
        // Nothing after the closing brace is read, so the next item starts where this one ends.
        let mut deserializer = serde_json::Deserializer::from_reader(&mut self.input);
        let object = Map::deserialize(&mut deserializer)
            .map_err(|err| BuildError::InvalidSchema(format!("{place}, from its start: {err}")))?;
        self.items = self.items.saturating_add(1);
        Ok(Some((place, object)))
    }
}

/// Returns the value of `column` in `object`. A name with dots also finds nested values. For those in a
/// list of objects, this is a list of the values that the objects have.
pub(crate) fn look_up<'a>(object: &'a Map<String, Value>, column: &str) -> Option<Cow<'a, Value>> {
    if let Some(direct) = object.get(column) {
        return Some(Cow::Borrowed(direct));
    }
    let (first, rest) = column.split_once('.')?;
    look_up_in_value(object.get(first)?, rest)
}

fn look_up_in_value<'a>(value: &'a Value, column: &str) -> Option<Cow<'a, Value>> {
    match value {
        Value::Object(object) => look_up(object, column),
        Value::Array(items) => {
            let mut found = items
                .iter()
                .filter_map(|item| look_up_in_value(item, column))
                .peekable();
            found.peek()?;
            let mut values = Vec::new();
            for value in found {
                match value.into_owned() {
                    Value::Null => {}
                    Value::Array(nested) => values.extend(nested),
                    value => values.push(value),
                }
            }
            Some(Cow::Owned(Value::Array(values)))
        }
        _ => None,
    }
}

/// Returns the text of a `[[fields.text]]` column. The texts of a list are kept apart.
pub(crate) fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => {
            let texts = items.iter().map(text_of).filter(|text| !text.is_empty());
            let separator = LIST_SEPARATOR.to_string();
            texts.collect::<Vec<_>>().join(&separator)
        }
        _ => String::new(),
    }
}

#[cfg(test)]
#[expect(clippy::panic, reason = "tests stop at the first unexpected result")]
mod tests {
    use std::io::Cursor;

    use serde_json::json;

    use super::*;

    /// Reads `text` through a buffer of `capacity` bytes. Returns the objects and the error after them.
    fn read(text: &str, capacity: usize) -> (Vec<Value>, Option<String>) {
        let mut array = ArrayReader {
            input: BufReader::with_capacity(capacity, Cursor::new(text.to_owned())),
            items: 0,
        };
        let mut objects = Vec::new();
        if let Err(err) = array.open() {
            return (objects, Some(err.to_string()));
        }
        loop {
            match array.next_object() {
                Ok(Some((Place::Item(item), object))) => {
                    objects.push(Value::Object(object));
                    assert_eq!(item, objects.len());
                }
                Ok(Some((place, _))) => panic!("{place}"),
                Ok(None) => return (objects, None),
                Err(err) => return (objects, Some(err.to_string())),
            }
        }
    }

    #[test]
    fn arrays_are_read_object_by_object() {
        let text = "\u{feff} [\n {\"id\": 1, \"tags\": [\"a]\", {\"b\": \"},{\"}]} ,{\"id\":2}\r\n,\t{}\n]\n ";
        let expected = [
            json!({ "id": 1, "tags": ["a]", { "b": "},{" }] }),
            json!({ "id": 2 }),
            json!({}),
        ];
        for capacity in [3, 4, 7, 8_192] {
            let (objects, error) = read(text, capacity);
            assert_eq!(error, None, "{capacity}");
            assert_eq!(objects, expected, "{capacity}");
        }
        assert_eq!(read("[]", 8), (Vec::new(), None));
    }

    #[test]
    fn broken_arrays_tell_which_item_is_wrong() {
        for (text, objects, expected) in [
            ("", 0, "array of objects"),
            ("{\"id\": 1}\n{\"id\": 2}", 0, ".jsonl"),
            ("[1]", 0, "item 1 of the JSON array is not a JSON object"),
            ("[{},]", 1, "item 2 of the JSON array is not a JSON object"),
            (
                "[{},[]]",
                1,
                "item 2 of the JSON array is not a JSON object",
            ),
            ("[{} {}]", 1, "before item 2"),
            ("[{}", 1, "before item 2"),
            ("[", 0, "item 1 of the JSON array is not a JSON object"),
            (
                "[{},{\"id\" 2}]",
                1,
                "item 2 of the JSON array, from its start",
            ),
            ("[{\"id\": 1", 0, "item 1 of the JSON array, from its start"),
            ("[{}] []", 1, "goes on after its array"),
        ] {
            let (found, error) = read(text, 16);
            assert_eq!(found.len(), objects, "{text}");
            let error = error.unwrap();
            assert!(error.contains(expected), "{text}: {error}");
        }
    }

    #[test]
    fn columns_can_be_nested_in_objects_and_lists() {
        let row = json!({
            "title": "set",
            "maker": { "name": "Kinto", "tags": ["jp"] },
            "maker.city": "Tokyo",
            "parts": [
                { "name": "cup", "price": 3, "sizes": ["S", "M"], "box": { "color": "red" } },
                { "name": null, "sizes": [], "box": { "color": "blue" } },
                "loose",
                { "name": "lid", "sizes": "L", "box": [{ "color": "red" }] },
            ],
            "empty": [],
        });
        let object = row.as_object().unwrap();
        for (column, expected) in [
            ("title", Some(json!("set"))),
            ("maker.name", Some(json!("Kinto"))),
            ("maker.city", Some(json!("Tokyo"))),
            ("maker.tags", Some(json!(["jp"]))),
            ("parts.name", Some(json!(["cup", "lid"]))),
            ("parts.price", Some(json!([3]))),
            ("parts.sizes", Some(json!(["S", "M", "L"]))),
            ("parts.box.color", Some(json!(["red", "blue", "red"]))),
            ("parts.weight", None),
            ("title.name", None),
            ("empty", Some(json!([]))),
            ("empty.name", None),
            ("none", None),
        ] {
            let found = look_up(object, column).map(Cow::into_owned);
            assert_eq!(found, expected, "{column}");
        }
    }

    #[test]
    fn the_texts_of_a_list_are_kept_apart() {
        assert_eq!(text_of(&json!("mug")), "mug");
        assert_eq!(
            text_of(&json!(["blue mug", "", 3, null, ["cup"]])),
            "blue mug\u{1E}cup"
        );
        assert_eq!(text_of(&json!(3)), "");
    }
}
