//! Writes JSON by hand from parts that `serde_json` escaped, because a payload is copied for each
//! device.

use serde_json::value::RawValue;

/// Appends a string with its quotes.
pub fn push_string(buffer: &mut Vec<u8>, text: &str) {
    serde_json::to_writer(buffer, text).expect("a buffer in memory cannot fail");
}

/// Appends `"name":"text"`, and a comma before it when the object has a field already.
pub fn push_field(buffer: &mut Vec<u8>, name: &str, text: &str) {
    push_name(buffer, name);
    push_string(buffer, text);
}

/// Appends `"name":123`, and a comma before it when the object has a field already.
pub fn push_number(buffer: &mut Vec<u8>, name: &str, value: u32) {
    push_name(buffer, name);
    buffer.extend_from_slice(value.to_string().as_bytes());
}

/// Appends `"name":1234567890` for signed 64-bit numbers (such as Unix timestamps in seconds).
pub fn push_i64(buffer: &mut Vec<u8>, name: &str, value: i64) {
    push_name(buffer, name);
    buffer.extend_from_slice(value.to_string().as_bytes());
}

/// Appends `"name":true` or `"name":false`, and a comma before it when the object has a field
/// already.
pub fn push_bool(buffer: &mut Vec<u8>, name: &str, value: bool) {
    push_name(buffer, name);
    buffer.extend_from_slice(if value { b"true" } else { b"false" });
}

/// Appends `"name":`, and a comma before it when the object has a field already.
pub fn push_name(buffer: &mut Vec<u8>, name: &str) {
    push_comma(buffer);
    push_string(buffer, name);
    buffer.push(b':');
}

/// Appends the fields of an object as they are written, and a comma before them when the object has a
/// field already.
pub fn push_fields(buffer: &mut Vec<u8>, object: &RawValue) {
    let fields = object.get().strip_prefix('{');
    let fields = fields.and_then(|text| text.strip_suffix('}'));
    let fields = fields.unwrap_or_default().trim();
    if !fields.is_empty() {
        push_comma(buffer);
        buffer.extend_from_slice(fields.as_bytes());
    }
}

/// Appends a comma when the object has a field already.
pub fn push_comma(buffer: &mut Vec<u8>) {
    if buffer.last().is_some_and(|last| *last != b'{') {
        buffer.push(b',');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn puts_commas_between_fields() {
        let mut buffer = b"{".to_vec();
        push_field(&mut buffer, "title", "a \"b\"\n");
        push_name(&mut buffer, "aps");
        buffer.push(b'{');
        push_field(&mut buffer, "sound", "default");
        buffer.push(b'}');
        push_field(&mut buffer, "id", "1");
        buffer.push(b'}');
        let expected = r#"{"title":"a \"b\"\n","aps":{"sound":"default"},"id":"1"}"#;
        assert_eq!(String::from_utf8(buffer).unwrap(), expected);
    }

    #[test]
    fn copies_the_fields_of_an_object() {
        let copy = |start: &str, object: &str| {
            let mut buffer = start.as_bytes().to_vec();
            push_fields(&mut buffer, &RawValue::from_string(object.into()).unwrap());
            String::from_utf8(buffer).unwrap()
        };
        let object = r#"{ "a": "{}", "b": "\u00fc" }"#;
        assert_eq!(copy("{", object), r#"{"a": "{}", "b": "\u00fc""#);
        assert_eq!(
            copy(r#"{"id":"1""#, object),
            r#"{"id":"1","a": "{}", "b": "\u00fc""#
        );
        for empty in ["{}", "{ }", "null"] {
            assert_eq!(copy(r#"{"id":"1""#, empty), r#"{"id":"1""#);
        }
    }
}
