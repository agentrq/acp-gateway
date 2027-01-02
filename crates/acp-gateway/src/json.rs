//! JSON objects read one level deep. What is not looked at stays as it was
//! written, to the byte: numbers of any size, spacing, and the order of names.

use std::borrow::Cow;
use std::fmt;

use serde::de::{Deserialize, DeserializeOwned, Deserializer, MapAccess, Visitor};
use serde::ser::{Serialize, Serializer};
use serde_json::value::{RawValue, to_raw_value};

/// Reads JSON as JavaScript does.
///
/// A string may hold half of a surrogate pair,
/// which a program leaves behind that cuts a text in the middle of an emoji.
/// That half is read as U+FFFD. A number too large for a double is infinite
/// there, which JavaScript itself writes as null.
pub fn read<T: DeserializeOwned>(text: &str) -> Option<T> {
    serde_json::from_str(text)
        .or_else(|_| serde_json::from_str(&without_infinities(&without_halves(text))))
        .ok()
}

/// JSON text with null for every number too large for a double.
fn without_infinities(text: &str) -> String {
    let of_number = |byte: &u8| matches!(byte, b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E');
    let bytes = text.as_bytes();
    let mut finite = String::with_capacity(text.len());
    let (mut copied, mut at, mut quoted) = (0, 0, false);
    while let Some(byte) = bytes.get(at) {
        at += match byte {
            b'\\' => 2,
            b'-' | b'0'..=b'9' if !quoted => {
                let length = bytes[at..]
                    .iter()
                    .take_while(|byte| of_number(byte))
                    .count();
                let number = text[at..at + length].parse();
                if number.is_ok_and(f64::is_infinite) {
                    finite.push_str(&text[copied..at]);
                    finite.push_str("null");
                    copied = at + length;
                }
                length
            }
            byte => {
                quoted ^= *byte == b'"';
                1
            }
        };
    }
    finite.push_str(&text[copied..]);
    finite
}

/// JSON text with every escaped half of a surrogate pair replaced.
fn without_halves(text: &str) -> String {
    let unit = |at: usize| {
        let digits = text.get(at..at + 6)?.strip_prefix("\\u")?;
        u16::from_str_radix(digits, 16).ok()
    };
    let mut whole = String::with_capacity(text.len());
    let (mut copied, mut at) = (0, 0);
    while let Some(found) = text.get(at..).and_then(|rest| rest.find('\\')) {
        at += found;
        at += match (unit(at), unit(at + 6)) {
            (Some(0xD800..=0xDBFF), Some(0xDC00..=0xDFFF)) => 12,
            (Some(0xD800..=0xDFFF), _) => {
                whole.push_str(&text[copied..at]);
                whole.push_str("\\ufffd");
                copied = at + 6;
                6
            }
            // Any other escape; what follows the backslash may be one itself.
            _ => 2,
        };
    }
    whole.push_str(&text[copied..]);
    whole
}

/// An object whose members are still JSON text. Of a name that is there more
/// than once the last one counts, as in JavaScript.
#[derive(Clone, Debug, Default)]
pub struct Object<'a>(Vec<Member<'a>>);

#[derive(Clone, Debug)]
struct Member<'a> {
    name: String,
    /// The name as it was written.
    written: Cow<'a, RawValue>,
    value: Cow<'a, RawValue>,
}

impl<'a> Object<'a> {
    /// Reads an object, or nothing when `text` is anything else.
    pub fn parse(text: &'a str) -> Option<Self> {
        serde_json::from_str(text).ok()
    }

    /// A member, as it was written.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .rfind(|member| member.name == name)
            .map(|member| member.value.get())
    }

    /// A member that is an object.
    pub fn object(&self, name: &str) -> Option<Object<'_>> {
        self.get(name).and_then(Object::parse)
    }

    /// A member that is a string.
    pub fn text(&self, name: &str) -> Option<String> {
        self.get(name).and_then(read)
    }

    /// Sets a member, where it was or at the end.
    pub fn set(&mut self, name: &str, value: &impl Serialize) {
        // Only a map whose names are not strings cannot be written.
        if let Ok(value) = to_raw_value(value) {
            self.put(name, value);
        }
    }

    /// Sets a member to what is JSON already.
    pub fn set_text(&mut self, name: &str, json: &str) {
        if let Ok(value) = RawValue::from_string(json.to_owned()) {
            self.put(name, value);
        }
    }

    fn put(&mut self, name: &str, value: Box<RawValue>) {
        let written = to_raw_value(name).expect("any text can be written as JSON");
        let member = Member {
            name: name.to_owned(),
            written: Cow::Owned(written),
            value: Cow::Owned(value),
        };
        let place = self.0.iter().position(|member| member.name == name);
        self.remove(name);
        self.0.insert(place.unwrap_or(self.0.len()), member);
    }

    /// Takes a member out.
    pub fn remove(&mut self, name: &str) {
        self.0.retain(|member| member.name != name);
    }

    /// Whether it has no members.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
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
                while let Some((written, value)) = map.next_entry::<&RawValue, &RawValue>()? {
                    object.0.push(Member {
                        name: read(written.get()).unwrap_or_default(),
                        written: Cow::Borrowed(written),
                        value: Cow::Borrowed(value),
                    });
                }
                Ok(object)
            }
        }
        deserializer.deserialize_map(Members)
    }
}

impl Serialize for Object<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let text = RawValue::from_string(self.to_string());
        text.map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

impl fmt::Display for Object<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, member) in self.0.iter().enumerate() {
            f.write_str(if index == 0 { "{" } else { "," })?;
            write!(f, "{}:{}", member.written.get(), member.value.get())?;
        }
        f.write_str(if self.is_empty() { "{}" } else { "}" })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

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
    fn a_number_too_large_does_not_lose_the_rest() {
        let text = r#"{"a":1e400,"b":[-1E+999,2.5,"1e400 \"1e400"],"c":1e-400,"d":1}"#;
        let expected = json!({ "a": null, "b": [null, 2.5, "1e400 \"1e400"], "c": 0.0, "d": 1 });
        assert_eq!(read::<Value>(text), Some(expected));
        assert_eq!(read::<Value>(r#"{"a":1e400"#), None);
    }

    #[test]
    fn half_an_emoji_does_not_lose_the_rest() {
        for (text, expected) in [
            (r#""cut \ud83d""#, "cut \u{fffd}"),
            (
                r#""\ude00 a \ud83d\ude00 \ud83d\n\u00e9 \\ud83d""#,
                "\u{fffd} a 😀 \u{fffd}\né \\ud83d",
            ),
            (r#""\ud83d\ud83d\ude00""#, "\u{fffd}😀"),
        ] {
            assert_eq!(read::<String>(text).as_deref(), Some(expected), "{text}");
        }
        let cut = r#"{"title":"\ud83d"}"#;
        let object = Object::parse(cut).unwrap();
        assert_eq!(object.text("title").as_deref(), Some("\u{fffd}"));
        assert_eq!(object.to_string(), cut, "it goes on as it came");
        let named = r#"{"\ud83d":1,"\u0061":2}"#;
        let object = Object::parse(named).unwrap();
        assert_eq!(
            (object.get("a"), object.to_string().as_str()),
            (Some("2"), named)
        );
        for broken in [r#""\"#, r#""\é"#, r#""\u12"#, "{"] {
            assert_eq!(read::<String>(broken), None, "{broken}");
        }
    }

    #[test]
    fn a_member_written_twice_is_set_once() {
        let mut object = Object::parse(r#"{"a":1,"b":2,"a":3}"#).unwrap();
        assert_eq!(object.get("a"), Some("3"));
        object.set("a", &4);
        assert_eq!(object.to_string(), r#"{"a":4,"b":2}"#);
    }

    #[test]
    fn an_object_with_very_many_members_is_read_at_once() {
        let members: Vec<_> = (0..200_000).map(|n| format!("\"{n}\":{n}")).collect();
        let text = format!("{{{}}}", members.join(","));
        let started = std::time::Instant::now();
        assert_eq!(Object::parse(&text).unwrap().get("199999"), Some("199999"));
        assert!(started.elapsed().as_secs() < 5, "{:?}", started.elapsed());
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
