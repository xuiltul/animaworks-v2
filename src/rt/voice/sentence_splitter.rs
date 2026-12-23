//! Japanese-aware sentence splitting for streaming TTS.
//! Port of v1 `core/voice/sentence_splitter.py`.

use std::sync::LazyLock;

use fancy_regex::Regex;

// (?!--): don't split after the "!" of "<!--" so emotion-tag HTML comments
// stay in one piece for sanitize_for_tts to strip.
static SPLIT_PATTERN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?<=[。！？!?\n])(?!--)").expect("valid split regex"));
const COMMENT_OPEN: &str = "<!--";

/// Where a streamed buffer may be split: before an HTML comment that is not closed yet.
pub fn splittable_end(buffer: &str) -> usize {
    let mut search_from = 0;
    while let Some(rel) = buffer[search_from..].find(COMMENT_OPEN) {
        let start = search_from + rel;
        let after_open = start + COMMENT_OPEN.len();
        match buffer[after_open..].find("-->") {
            Some(rel_close) => search_from = after_open + rel_close + 3,
            None => return start,
        }
    }
    for size in [3, 2, 1] {
        if buffer.ends_with(&COMMENT_OPEN[..size]) {
            return buffer.len() - size;
        }
    }
    buffer.len()
}

/// Split text into sentences at Japanese/English punctuation.
pub fn split_sentences(text: &str) -> Vec<String> {
    let mut result = Vec::new();
    let mut last = 0;
    for m in SPLIT_PATTERN.find_iter(text) {
        let Ok(m) = m else { continue };
        result.push(text[last..m.start()].to_string());
        last = m.end();
    }
    result.push(text[last..].to_string());
    result
        .into_iter()
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

/// Accumulate text_delta chunks and yield complete sentences.
#[derive(Debug, Default)]
pub struct StreamingSentenceSplitter {
    buffer: String,
}

impl StreamingSentenceSplitter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed text chunk and return complete sentences extracted so far.
    pub fn feed(&mut self, text: &str) -> Vec<String> {
        self.buffer.push_str(text);
        let mut sentences = Vec::new();
        loop {
            let limit = splittable_end(&self.buffer);
            let prefix = &self.buffer[..limit];
            let found = SPLIT_PATTERN.find(prefix).ok().flatten();
            let Some(m) = found else { break };
            let sentence = self.buffer[..m.end()].trim().to_string();
            let rest = self.buffer[m.end()..].to_string();
            self.buffer = rest;
            if !sentence.is_empty() {
                sentences.push(sentence);
            }
        }
        sentences
    }

    /// Flush remaining buffer as final sentence.
    pub fn flush(&mut self) -> Option<String> {
        let remaining = self.buffer.trim().to_string();
        self.buffer.clear();
        if remaining.is_empty() {
            None
        } else {
            Some(remaining)
        }
    }
}
