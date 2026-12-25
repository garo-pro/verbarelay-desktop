//! Server-sent events, line by line.

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub name: String,
    pub data: String,
}

/// `event:` and `data:` fields; a blank line ends an event; lines starting with `:` are
/// comments, which servers send to keep the connection open.
#[derive(Default)]
pub struct Parser {
    name: String,
    data: Vec<String>,
}

impl Parser {
    /// Takes one line without its line break. Returns the event it completes, if any.
    pub fn feed(&mut self, line: &str) -> Option<Event> {
        if line.is_empty() {
            let name = std::mem::take(&mut self.name);
            let data = std::mem::take(&mut self.data);
            return (!data.is_empty())
                .then(|| Event { name: if name.is_empty() { "message".into() } else { name }, data: data.join("\n") });
        }
        if line.starts_with(':') {
            return None;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => self.name = value.into(),
            "data" => self.data.push(value.into()),
            _ => {}
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_events_and_skips_comments() {
        let mut parser = Parser::default();
        let events: Vec<_> = [":keep", "event: done", "data: a", "data:b", "", "", "data: c", ""]
            .iter()
            .filter_map(|line| parser.feed(line))
            .collect();
        assert_eq!(
            events,
            [Event { name: "done".into(), data: "a\nb".into() }, Event { name: "message".into(), data: "c".into() }]
        );
    }
}
