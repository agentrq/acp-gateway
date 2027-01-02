//! Server-sent events, as MCP servers write them.

/// An event.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Event {
    /// Its kind; nothing for the usual one.
    pub kind: String,
    /// What it says.
    pub data: String,
}

/// Turns what is read of a stream into its events.
#[derive(Debug, Default)]
pub struct Events {
    rest: Vec<u8>,
    /// How much of `rest` is known to hold no line end.
    searched: usize,
    event: Event,
    has_data: bool,
    /// The last event's id, by which a server goes on from there.
    pub last: Option<String>,
    /// The id of the event that is being read; an empty one takes the last away.
    id: Option<String>,
    /// How long the server wants to be left alone before it is asked again, in
    /// milliseconds.
    pub retry: Option<u64>,
}

impl Events {
    /// Takes what was read, and hands over each event that is now complete.
    pub fn push(&mut self, chunk: &[u8], mut event: impl FnMut(Event)) {
        self.rest.extend_from_slice(chunk);
        let rest = std::mem::take(&mut self.rest);
        let mut start = 0;
        let mut from = self.searched;
        while let Some(end) = rest[from..].iter().position(|&byte| byte == b'\n') {
            let line = &rest[start..from + end];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            self.line(&String::from_utf8_lossy(line), &mut event);
            start = from + end + 1;
            from = start;
        }
        // Of a large event every chunk would else copy all there is so far.
        self.rest = if start == 0 {
            rest
        } else {
            rest[start..].to_vec()
        };
        self.searched = self.rest.len();
    }

    /// Hands over what was not finished when the stream ended, if it is whole. If
    /// not, it has to come again.
    pub fn end(&mut self, event: impl FnMut(Event)) {
        if self.rest == b"\r" {
            // Half of a line end.
            self.rest.clear();
            self.searched = 0;
        }
        // The last line may have no end either. An id may be cut short and still
        // look like one: then the event has to come again.
        if self.rest.starts_with(b"id") {
            if self.last.is_some() {
                return self.broke_off();
            }
            self.rest.clear();
            self.searched = 0;
        }
        if !self.rest.is_empty() {
            self.push(b"\n", |_| ());
        }
        if serde_json::from_str::<serde::de::IgnoredAny>(&self.event.data).is_ok() {
            self.push(b"\n", event);
        } else {
            self.broke_off();
        }
    }

    /// Forgets what was not finished when the stream broke off.
    pub fn broke_off(&mut self) {
        *self = Self {
            last: self.last.take(),
            retry: self.retry,
            ..Self::default()
        };
    }

    fn line(&mut self, line: &str, event: &mut impl FnMut(Event)) {
        // Some write a mark before UTF-8.
        let line = line.strip_prefix('\u{feff}').unwrap_or(line);
        if line.is_empty() {
            let complete = std::mem::take(&mut self.event);
            if let Some(id) = self.id.take() {
                self.last = (!id.is_empty()).then_some(id);
            }
            if std::mem::take(&mut self.has_data) {
                event(complete);
            }
            return;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => value.clone_into(&mut self.event.kind),
            "data" => {
                if std::mem::replace(&mut self.has_data, true) {
                    self.event.data.push('\n');
                }
                self.event.data.push_str(value);
            }
            "id" => self.id = Some(value.to_owned()),
            "retry" => self.retry = value.parse().ok().or(self.retry),
            // A comment has no name.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(events: &mut Events, chunks: &[&str]) -> Vec<(String, String)> {
        let mut all = Vec::new();
        for chunk in chunks {
            events.push(chunk.as_bytes(), |event| all.push((event.kind, event.data)));
        }
        all
    }

    fn said(kind: &str, data: &str) -> (String, String) {
        (kind.to_owned(), data.to_owned())
    }

    #[test]
    fn events_are_put_together_from_chunks() {
        let mut events = Events::default();
        let chunks = [
            ": hello\r\nda",
            "ta: a\r",
            "\ndata:b\n\nevent: endpoint\ndata: /x\n\n",
            "event: ping\n\ndata: c\n\n",
        ];
        assert_eq!(
            read(&mut events, &chunks),
            [said("", "a\nb"), said("endpoint", "/x"), said("", "c")]
        );
    }

    #[test]
    fn what_was_not_finished_counts_at_the_end() {
        let mut events = Events::default();
        assert_eq!(read(&mut events, &["data: a\n\ndata: {}"]), [said("", "a")]);
        let mut last = Vec::new();
        events.end(|event| last.push(event.data));
        events.end(|event| last.push(event.data));
        assert_eq!(last, ["{}"]);
    }

    #[test]
    fn a_server_says_where_to_go_on_and_when() {
        let mut events = Events::default();
        let all = read(&mut events, &["id: 7\nretry: 50\ndata\n\nretry: soon\n"]);
        assert_eq!(all, [said("", "")]);
        assert_eq!(
            (events.last.as_deref(), events.retry),
            (Some("7"), Some(50))
        );
        // An event that broke off has to come again.
        assert_eq!(read(&mut events, &["id: 8\ndata: {"]), []);
        events.broke_off();
        assert_eq!(read(&mut events, &["\n\n"]), []);
        assert_eq!(
            (events.last.as_deref(), events.retry),
            (Some("7"), Some(50))
        );
        read(&mut events, &["id\n\n"]);
        assert_eq!(events.last, None);
    }

    #[test]
    fn what_was_cut_off_counts_only_if_it_is_whole() {
        for (cut, whole) in [
            ("id: 2\ndata: {\"a\"", false),
            ("id: 2", false),
            ("id: 2\ndata: {}\n", true),
            ("data: {}\nid: 2\n", true),
        ] {
            let mut events = Events::default();
            let mut ended = Vec::new();
            read(&mut events, &["id: 1\n\n", cut]);
            events.end(|event| ended.push(event.data));
            let last = if whole { "2" } else { "1" };
            assert_eq!(
                (ended.len(), events.last.as_deref()),
                (usize::from(whole), Some(last))
            );
        }
    }

    #[test]
    fn an_event_counts_when_its_last_line_end_is_cut_in_half() {
        let mut events = Events::default();
        let mut ended = Vec::new();
        read(&mut events, &["\u{feff}id: 5\r\ndata: {}\r\n\r"]);
        events.end(|event| ended.push(event.data));
        assert_eq!(
            (&*ended, events.last.as_deref()),
            (&["{}".to_owned()][..], Some("5"))
        );
    }

    #[test]
    fn an_id_that_is_cut_short_is_none() {
        for (before, count, last) in [("id: 1\n\n", 0, Some("1")), ("", 1, None)] {
            let mut events = Events::default();
            let mut ended = Vec::new();
            read(&mut events, &[before, "data: {}\nid: 12"]);
            events.end(|event| ended.push(event.data));
            assert_eq!((ended.len(), events.last.as_deref()), (count, last));
        }
    }
}
