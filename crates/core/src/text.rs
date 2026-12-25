//! Text helpers: paragraphs, pieces that fit a model, durations, times.

use crate::server::Segment;

/// Ends of sentences in the scripts Whisper writes.
fn ends_sentence(text: &str) -> bool {
    text.trim_end_matches(['"', '\'', '”', '“', '’', '»', '«', ')', ']']).ends_with(['.', '!', '?', '…', '。', '！', '？'])
}

/// Splits a transcript into paragraphs of a few sentences, each a line of its own in the
/// text field, so the arrow keys move through it in useful steps.
pub fn paragraphs(text: &str) -> Vec<String> {
    const TARGET: usize = 300;
    const LIMIT: usize = 700;
    let mut result = Vec::new();
    for block in text.lines() {
        let mut current = String::new();
        let mut length = 0;
        for word in block.split_whitespace() {
            let added = word.chars().count() + usize::from(length > 0);
            if length > 0 && length + added > LIMIT {
                result.push(std::mem::take(&mut current));
                length = 0;
            }
            if length > 0 {
                current.push(' ');
            }
            current.push_str(word);
            length += added;
            if length >= TARGET && ends_sentence(word) {
                result.push(std::mem::take(&mut current));
                length = 0;
            }
        }
        if !current.is_empty() {
            result.push(current);
        }
    }
    result
}

/// A cautious guess at how many tokens a text takes: three ASCII characters or one other
/// character per token. Guessing high only means smaller pieces.
pub fn estimate_tokens(text: &str) -> usize {
    let ascii = text.bytes().filter(u8::is_ascii).count();
    let other = text.chars().filter(|c| !c.is_ascii()).count();
    ascii.div_ceil(3) + other
}

/// Cuts text into pieces of at most `limit` estimated tokens, at line ends or sentence ends
/// where possible. Nothing but white space is lost.
pub fn pieces(text: &str, limit: usize) -> Vec<String> {
    let limit = limit.max(16);
    let mut units: Vec<(String, bool)> = Vec::new();
    for line in text.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        for (index, word) in words.iter().enumerate() {
            let last = index + 1 == words.len();
            // A "word" longer than a piece happens in scripts without spaces.
            let mut rest = *word;
            while estimate_tokens(rest) > limit {
                let mut cut = 0;
                for (at, c) in rest.char_indices() {
                    let next = at + c.len_utf8();
                    if estimate_tokens(&rest[..next]) > limit {
                        break;
                    }
                    cut = next;
                }
                units.push((rest[..cut].into(), true));
                rest = &rest[cut..];
            }
            let separator = if last { "\n" } else { " " };
            units.push((format!("{rest}{separator}"), last || ends_sentence(rest)));
        }
    }
    let mut result = Vec::new();
    let mut start = 0;
    while start < units.len() {
        let mut size = 0;
        let mut end = start;
        let mut good = None;
        while end < units.len() {
            let added = estimate_tokens(&units[end].0);
            if end > start && size + added > limit {
                break;
            }
            size += added;
            end += 1;
            if units[end - 1].1 {
                good = Some(end);
            }
        }
        if end < units.len() {
            end = good.unwrap_or(end);
        }
        let piece: String = units[start..end].iter().map(|unit| unit.0.as_str()).collect();
        let piece = piece.trim();
        if !piece.is_empty() {
            result.push(piece.to_owned());
        }
        start = end;
    }
    result
}

fn count(number: u64, unit: &str) -> String {
    if number == 1 { format!("1 {unit}") } else { format!("{number} {unit}s") }
}

/// "3 minutes 5 seconds".
pub fn spoken_duration(ms: u64) -> String {
    let total = (ms + 500) / 1000;
    let (hours, minutes, seconds) = (total / 3600, total % 3600 / 60, total % 60);
    let mut parts = Vec::new();
    if hours > 0 {
        parts.push(count(hours, "hour"));
    }
    if minutes > 0 {
        parts.push(count(minutes, "minute"));
    }
    if seconds > 0 || parts.is_empty() {
        parts.push(count(seconds, "second"));
    }
    parts.join(" ")
}

/// `01:02:03,004` for subtitles; `separator` is a comma in SRT and a point in VTT.
pub fn subtitle_time(ms: u64, separator: char) -> String {
    format!("{:02}:{:02}:{:02}{separator}{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
}

/// The transcript with the start time before each segment.
pub fn with_times(segments: &[Segment]) -> String {
    segments
        .iter()
        .map(|segment| {
            let total = segment.start_ms / 1000;
            let time = if total >= 3600 {
                format!("{}:{:02}:{:02}", total / 3600, total / 60 % 60, total % 60)
            } else {
                format!("{}:{:02}", total / 60, total % 60)
            };
            format!("{time} {}", segment.text.trim())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Turns the short phrases servers send into a sentence.
pub fn sentence(text: &str) -> String {
    let text = text.trim();
    let mut chars = text.chars();
    let Some(first) = chars.next() else { return "Something went wrong.".into() };
    let mut result: String = first.to_uppercase().chain(chars).collect();
    if !result.ends_with(['.', '!', '?']) {
        result.push('.');
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_keep_every_word_and_the_limit() {
        let text = "Ein Satz über Straßen. Noch einer! ".repeat(200) + "\n" + &"漢字".repeat(300);
        let cut = pieces(&text, 100);
        assert!(cut.len() > 5);
        assert!(cut.iter().all(|piece| estimate_tokens(piece) <= 101), "{:?}", cut.iter().map(|p| estimate_tokens(p)).max());
        let squeeze = |text: &str| text.split_whitespace().collect::<String>();
        assert_eq!(squeeze(&cut.join(" ")), squeeze(&text));
        assert!(cut[0].ends_with(['.', '!']));
        assert!(pieces("  \n ", 100).is_empty());
    }

    #[test]
    fn paragraphs_end_with_sentences() {
        let text = "This is a sentence of a transcript. ".repeat(40);
        let split = paragraphs(&text);
        assert!(split.len() > 2);
        assert!(split.iter().all(|p| p.ends_with('.') && p.len() <= 700));
        assert_eq!(paragraphs(&"word ".repeat(500)).join(" "), "word ".repeat(500).trim());
    }

    #[test]
    fn times_read_well() {
        assert_eq!(spoken_duration(3_661_000), "1 hour 1 minute 1 second");
        assert_eq!(spoken_duration(0), "0 seconds");
        assert_eq!(subtitle_time(3_723_004, ','), "01:02:03,004");
        assert_eq!(sentence("no peer could finish the job"), "No peer could finish the job.");
    }
}
