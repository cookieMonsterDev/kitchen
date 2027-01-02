use serde::Serialize;

use crate::model::MessageId;

/// Message, user and device of a delivery. The device is empty for a whole user.
pub type DeliveryId = (MessageId, Box<str>, Box<str>);

/// Limit of a statement, and so of a transaction, which others wait for.
pub const MAX_ROWS: usize = 1000;

/// Rows that are all there already, as one JSON text for a statement.
pub fn to_json<T: Serialize + ?Sized>(rows: &T) -> String {
    serde_json::to_string(rows).expect("rows have only text, numbers and JSON")
}

/// The rows of a batch as one JSON text, which is the parameter of a statement.
#[derive(Default)]
pub struct Rows {
    /// Empty without rows, otherwise a list.
    json: Vec<u8>,
    count: usize,
}

const START: u8 = b'[';
const END: u8 = b']';

impl Rows {
    pub fn of<T: Serialize>(rows: impl IntoIterator<Item = T>) -> Self {
        let mut all = Self::default();
        for row in rows {
            all.push(&row);
        }
        all
    }

    /// Message, user and device of rows in `waiting`.
    pub fn of_waits<'a, T: Serialize + 'a>(
        waits: impl IntoIterator<Item = &'a (MessageId, T, T)>,
    ) -> Self {
        let waits = waits.into_iter();
        Self::of(waits.map(|(id, user, device)| (id.hex(), user, device)))
    }

    pub fn join<'a>(parts: impl Iterator<Item = &'a Self> + Clone) -> Self {
        let size = parts.clone().map(Self::size).sum();
        let mut all = Self {
            json: Vec::with_capacity(size),
            count: 0,
        };
        for part in parts.filter(|part| !part.is_empty()) {
            all.begin(part.count);
            all.json.extend_from_slice(&part.json[1..]);
        }
        all
    }

    pub fn push(&mut self, row: &impl Serialize) {
        self.begin(1);
        serde_json::to_writer(&mut self.json, row).expect("rows serialize to JSON");
        self.json.push(END);
    }

    /// Replaces the end of the list with the separator before the next element.
    fn begin(&mut self, count: usize) {
        self.json.pop();
        let separator = if self.count == 0 { START } else { b',' };
        self.json.push(separator);
        self.count += count;
    }

    pub fn count(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// In bytes.
    pub fn size(&self) -> usize {
        self.json.len()
    }

    pub fn text(&self) -> &str {
        if self.is_empty() {
            return "[]";
        }
        str::from_utf8(&self.json).expect("JSON is UTF-8")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_are_one_list() {
        assert_eq!(Rows::default().text(), "[]");
        let first = Rows::of([(1, "a"), (2, "\"")]);
        assert_eq!(first.text(), r#"[[1,"a"],[2,"\""]]"#);
        let second = Rows::of([(3, "c")]);
        assert_eq!(second.text(), r#"[[3,"c"]]"#);
        let none = Rows::default();
        let all = Rows::join([&none, &first, &none, &second].into_iter());
        assert_eq!(all.text(), r#"[[1,"a"],[2,"\""],[3,"c"]]"#);
        assert_eq!(all.count(), 3);
        assert_eq!(Rows::join([&none].into_iter()).text(), "[]");
    }
}
