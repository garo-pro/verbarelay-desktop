//! Transcripts and AI results as files or text for the clipboard.

use serde_json::json;

use crate::server::Transcript;
use crate::store::{AiResult, Recording};
use crate::text::{paragraphs, spoken_duration, subtitle_time};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Markdown,
    Srt,
    Vtt,
    Json,
}

impl Format {
    pub const ALL: [Self; 5] = [Self::Text, Self::Markdown, Self::Srt, Self::Vtt, Self::Json];

    pub fn extension(self) -> &'static str {
        match self {
            Self::Text => "txt",
            Self::Markdown => "md",
            Self::Srt => "srt",
            Self::Vtt => "vtt",
            Self::Json => "json",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "Text",
            Self::Markdown => "Markdown",
            Self::Srt => "SubRip subtitles",
            Self::Vtt => "WebVTT subtitles",
            Self::Json => "JSON",
        }
    }

    /// Subtitles only make sense for one recording.
    pub fn is_subtitle(self) -> bool {
        matches!(self, Self::Srt | Self::Vtt)
    }

    pub fn from_extension(extension: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|format| format.extension().eq_ignore_ascii_case(extension))
    }
}

/// One recording with everything known about it.
pub struct Entry {
    pub recording: Recording,
    pub transcript: Transcript,
    pub results: Vec<AiResult>,
}

pub fn date(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0)
        .map(|time| time.with_timezone(&chrono::Local).format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// Entries as one file. Results about several of them appear once.
pub fn export(entries: &[Entry], format: Format) -> String {
    match format {
        Format::Text | Format::Markdown => document(entries, format == Format::Markdown),
        Format::Srt | Format::Vtt => entries.first().map(|entry| subtitles(&entry.transcript, format)).unwrap_or_default(),
        Format::Json => {
            let list: Vec<_> = entries
                .iter()
                .map(|entry| {
                    json!({
                        "name": entry.recording.name,
                        "file": entry.recording.path,
                        "added": date(entry.recording.added),
                        "transcript": entry.transcript,
                        "ai_results": entry.results.iter().map(|result| json!({
                            "task": result.task, "title": result.title, "text": result.text,
                            "origin": result.origin, "created": date(result.created),
                        })).collect::<Vec<_>>(),
                    })
                })
                .collect();
            serde_json::to_string_pretty(&list).unwrap_or_default()
        }
    }
}

fn document(entries: &[Entry], markdown: bool) -> String {
    let heading = |level: usize, text: &str| if markdown { format!("{} {text}", "#".repeat(level)) } else { text.to_owned() };
    let mut blocks = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut shared = Vec::new();
    for entry in entries {
        blocks.push(heading(1, &entry.recording.name));
        blocks.push(format!("{}, {}", date(entry.recording.added), spoken_duration(entry.transcript.duration_ms)));
        for result in entry.results.iter().rev() {
            if !seen.insert(result.id) {
                continue;
            }
            let block = format!("{}\n\n{}\n\n{}", heading(2, &result.title), result.text.trim(), result.origin);
            if result.sources.len() > 1 { shared.push(block) } else { blocks.push(block) }
        }
        blocks.push(heading(2, "Transcript"));
        blocks.extend(paragraphs(&entry.transcript.text));
    }
    shared.extend(blocks);
    shared.join("\n\n") + "\n"
}

fn subtitles(transcript: &Transcript, format: Format) -> String {
    let separator = if format == Format::Vtt { '.' } else { ',' };
    let mut text = String::from(if format == Format::Vtt { "WEBVTT\n\n" } else { "" });
    for (index, segment) in transcript.segments.iter().enumerate() {
        if format == Format::Srt {
            text += &format!("{}\n", index + 1);
        }
        text += &format!(
            "{} --> {}\n{}\n\n",
            subtitle_time(segment.start_ms, separator),
            subtitle_time(segment.end_ms, separator),
            // An arrow in the text would read as another time line.
            segment.text.trim().replace("-->", "->")
        );
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Segment;
    use crate::store::State;

    fn entry(id: i64, results: Vec<AiResult>) -> Entry {
        Entry {
            recording: Recording {
                id,
                path: "a.mp3".into(),
                name: format!("a{id}.mp3"),
                state: State::Done,
                error: String::new(),
                attempts: 1,
                next_try: 0,
                added: 0,
                duration_ms: 2000,
                language: "en".into(),
                preview: String::new(),
            },
            transcript: Transcript {
                text: "Hello there.".into(),
                duration_ms: 2000,
                segments: vec![Segment { start_ms: 0, end_ms: 1500, text: " Hello there.".into() }],
                ..Transcript::default()
            },
            results,
        }
    }

    #[test]
    fn subtitles_have_times() {
        assert_eq!(export(&[entry(1, vec![])], Format::Srt), "1\n00:00:00,000 --> 00:00:01,500\nHello there.\n\n");
        assert!(export(&[entry(1, vec![])], Format::Vtt).starts_with("WEBVTT\n\n00:00:00.000 -->"));
    }

    #[test]
    fn shared_results_appear_once_and_first() {
        let shared = AiResult {
            id: 9,
            task: "summary".into(),
            title: "Summary of 2".into(),
            text: "Both".into(),
            origin: "m".into(),
            created: 0,
            sources: vec![1, 2],
        };
        let text = export(&[entry(1, vec![shared.clone()]), entry(2, vec![shared])], Format::Markdown);
        assert!(text.starts_with("## Summary of 2\n\nBoth"));
        assert_eq!(text.matches("Both").count(), 1);
        assert_eq!(text.matches("Hello there.").count(), 2);
    }
}
