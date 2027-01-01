//! JSON objects read one level deep. What is not looked at stays as it was
//! written, to the byte: numbers of any size, spacing, and the order of names.

use std::borrow::Cow;
use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde::ser::{Serialize, SerializeMap as _, Serializer};
use serde_json::value::{RawValue, to_raw_value};

/// An object whose members are still JSON text.
#[derive(Clone, Debug, Default)]
pub struct Object<'a>(Vec<(String, Cow<'a, RawValue>)>);

impl<'a> Object<'a> {
    /// Reads an object, or nothing when `text` is anything else.
    pub fn parse(text: &'a str) -> Option<Self> {
        serde_json::from_str(text).ok()
    }

    /// A member, as it was written.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.get())
    }

    /// A member that is an object.
    pub fn object(&self, name: &str) -> Option<Object<'_>> {
        self.get(name).and_then(Object::parse)
    }

    /// A member that is a string.
    pub fn text(&self, name: &str) -> Option<String> {
        self.get(name)
            .and_then(|value| serde_json::from_str(value).ok())
    }

    /// Sets a member, where it was or at the end.
    pub fn set(&mut self, name: &str, value: &impl Serialize) {
        // Only a map whose names are not strings cannot be written.
        if let Ok(value) = to_raw_value(value) {
            self.put(name.to_owned(), Cow::Owned(value));
        }
    }

    /// Takes a member out.
    pub fn remove(&mut self, name: &str) {
        self.0.retain(|(key, _)| key != name);
    }

    /// Whether it has no members.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn put(&mut self, name: String, value: Cow<'a, RawValue>) {
        match self.0.iter_mut().find(|(key, _)| *key == name) {
            Some((_, old)) => *old = value,
            None => self.0.push((name, value)),
        }
    }
}

impl<'de: 'a, 'a> Deserialize<'de> for Object<'a> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Members;
        impl<'de> Visitor<'de> for Members {
            type Value = Object<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Object<'de>, A::Error> {
                let mut object = Object::default();
                while let Some((name, value)) = map.next_entry::<String, &'de RawValue>()? {
                    object.put(name, Cow::Borrowed(value));
                }
                Ok(object)
            }
        }
        deserializer.deserialize_map(Members)
    }
}

impl Serialize for Object<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (name, value) in &self.0 {
            map.serialize_entry(name, value)?;
        }
        map.end()
    }
}

impl fmt::Display for Object<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&serde_json::to_string(self).map_err(|_| fmt::Error)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_not_touched_stays_as_it_was_written() {
        let text = r#"{"z":1e400,"a":{ "n" : 12345678901234567890123 },"u":"\u00e9é","t":1.0}"#;
        let mut object = Object::parse(text).unwrap();
        assert_eq!(object.to_string(), text);
        object.set("a", &"new");
        object.set("last", &[1]);
        object.remove("t");
        assert_eq!(
            object.to_string(),
            r#"{"z":1e400,"a":"new","u":"\u00e9é","last":[1]}"#
        );
    }

    #[test]
    fn members_are_read_by_name() {
        let object = Object::parse(r#" {"s":"a\"b","o":{"x":[1]},"n":null,"s":"last"} "#).unwrap();
        assert_eq!(object.text("s").as_deref(), Some("last"));
        assert_eq!(object.object("o").unwrap().get("x"), Some("[1]"));
        assert_eq!(
            (object.text("n"), object.text("gone"), object.get("n")),
            (None, None, Some("null"))
        );
        assert!(object.object("s").is_none());
        assert!(!object.is_empty() && Object::parse("{}").unwrap().is_empty());
        for other in ["", "[1]", "null", "{", "{} {}", "{1:2}"] {
            assert!(Object::parse(other).is_none(), "{other}");
        }
    }

    #[test]
    fn nesting_has_no_limit() {
        let deep = format!("{{\"a\":{}{}}}", "[".repeat(100_000), "]".repeat(100_000));
        assert_eq!(Object::parse(&deep).unwrap().to_string(), deep);
    }

    #[test]
    fn what_cannot_be_written_changes_nothing() {
        let mut object = Object::parse("{}").unwrap();
        object.set("a", &std::collections::HashMap::from([(vec![1], 1)]));
        assert!(object.is_empty());
    }
}
