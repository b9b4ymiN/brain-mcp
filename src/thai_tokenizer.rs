//! Thai-aware page tokenizer (design v2 P1.2, option A: n-grams).
//!
//! Thai is written without spaces between words, so the stock `en_stem`
//! tokenizer either glues a whole Thai sentence into one token or splits it
//! at tone marks (which are not alphanumeric). A query for `ค้นหา` then never
//! matches a page that says `ผลค้นหา`.
//!
//! `en_stem_th` keeps `en_stem` exactly for every non-Thai word (split on
//! non-alphanumeric characters, drop tokens over 40 bytes, lowercase, English
//! Snowball stemmer) and turns every run of Thai characters into overlapping
//! character bigrams with consecutive positions. Because the same tokenizer
//! runs on the query, the query parser turns a Thai word into a phrase query
//! over its bigrams, which is a substring match: `ค้นหา` → `ค้ ้น นห หา` is
//! found inside `ผลค้นหา`. A one-character Thai run is kept as a unigram.
//!
//! Registered on every Tantivy index the engine opens or creates
//! ([`register`]); an index built with a different tokenizer is rebuilt at
//! mount ([`crate::index_manager::SpaceIndexManager::tokenizer_on_disk`]).

use tantivy::Index;
use tantivy::tokenizer::{
    Language, LowerCaser, RemoveLongFilter, Stemmer, TextAnalyzer, Token, TokenStream, Tokenizer,
};

/// Name under which the analyzer is registered and referenced from schemas.
pub const NAME: &str = "en_stem_th";

/// True for characters in the Thai Unicode block (U+0E00–U+0E7F): letters,
/// vowel signs, tone marks, Thai digits and Thai punctuation.
pub fn is_thai(c: char) -> bool {
    ('\u{0E00}'..='\u{0E7F}').contains(&c)
}

/// Splits text into non-Thai alphanumeric words and Thai character bigrams.
#[derive(Clone, Default)]
pub struct ThaiBigramTokenizer;

/// Token stream over a pre-computed token list.
pub struct ThaiTokenStream {
    tokens: Vec<Token>,
    /// Index of the current token + 1 (0 = before the first `advance`).
    cursor: usize,
}

impl Tokenizer for ThaiBigramTokenizer {
    type TokenStream<'a> = ThaiTokenStream;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> ThaiTokenStream {
        ThaiTokenStream {
            tokens: tokenize(text),
            cursor: 0,
        }
    }
}

impl TokenStream for ThaiTokenStream {
    fn advance(&mut self) -> bool {
        if self.cursor < self.tokens.len() {
            self.cursor += 1;
            true
        } else {
            false
        }
    }

    fn token(&self) -> &Token {
        &self.tokens[self.cursor.saturating_sub(1)]
    }

    fn token_mut(&mut self) -> &mut Token {
        let i = self.cursor.saturating_sub(1);
        &mut self.tokens[i]
    }
}

fn push(tokens: &mut Vec<Token>, text: &str, from: usize, to: usize) {
    tokens.push(Token {
        offset_from: from,
        offset_to: to,
        position: tokens.len(),
        text: text[from..to].to_owned(),
        position_length: 1,
    });
}

/// Raw tokens (before lowercasing / stemming), positions 0, 1, 2, …
pub fn tokenize(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let end_of = |i: usize| chars.get(i).map(|(o, _)| *o).unwrap_or(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i].1;
        if is_thai(c) {
            let start = i;
            while i < chars.len() && is_thai(chars[i].1) {
                i += 1;
            }
            let run = i - start;
            if run == 1 {
                push(&mut tokens, text, chars[start].0, end_of(start + 1));
            } else {
                for k in start..i - 1 {
                    push(&mut tokens, text, chars[k].0, end_of(k + 2));
                }
            }
        } else if c.is_alphanumeric() {
            let start = i;
            while i < chars.len() && chars[i].1.is_alphanumeric() && !is_thai(chars[i].1) {
                i += 1;
            }
            push(&mut tokens, text, chars[start].0, end_of(i));
        } else {
            i += 1;
        }
    }
    tokens
}

/// The full analyzer: Thai bigrams + the `en_stem` filter chain.
pub fn analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(ThaiBigramTokenizer)
        .filter(RemoveLongFilter::limit(40))
        .filter(LowerCaser)
        .filter(Stemmer::new(Language::English))
        .build()
}

/// Register [`NAME`] on `index` (idempotent; call after every open/create).
pub fn register(index: &Index) {
    index.tokenizers().register(NAME, analyzer());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(s: &str) -> Vec<String> {
        let mut a = analyzer();
        let mut stream = a.token_stream(s);
        let mut out = Vec::new();
        while stream.advance() {
            out.push(stream.token().text.clone());
        }
        out
    }

    fn en_stem(s: &str) -> Vec<String> {
        let mut a = TextAnalyzer::builder(tantivy::tokenizer::SimpleTokenizer::default())
            .filter(RemoveLongFilter::limit(40))
            .filter(LowerCaser)
            .filter(Stemmer::new(Language::English))
            .build();
        let mut stream = a.token_stream(s);
        let mut out = Vec::new();
        while stream.advance() {
            out.push(stream.token().text.clone());
        }
        out
    }

    #[test]
    fn thai_runs_become_bigrams() {
        assert_eq!(texts("ค้นหา"), vec!["ค้", "้น", "นห", "หา"]);
        // the query's bigrams appear, in order, inside the longer word
        let doc = texts("ผลค้นหา");
        let q = texts("ค้นหา");
        assert!(doc.windows(q.len()).any(|w| w == q.as_slice()));
    }

    #[test]
    fn single_thai_char_is_a_unigram() {
        assert_eq!(texts("ก"), vec!["ก"]);
    }

    #[test]
    fn english_is_unchanged_from_en_stem() {
        for s in [
            "Hello, happy tax payers! Running searches over 2026 reports.",
            "brain-mcp v2: token registry & per-space policy",
            "Volatility Contraction Pattern (VCP) scanner",
        ] {
            assert_eq!(texts(s), en_stem(s), "{s}");
        }
    }

    #[test]
    fn mixed_scripts_split_at_the_script_boundary() {
        assert_eq!(texts("AIช่วย plan"), vec!["ai", "ช่", "่ว", "วย", "plan"]);
    }

    #[test]
    fn positions_are_consecutive() {
        let toks = tokenize("ทดสอบ test");
        let pos: Vec<usize> = toks.iter().map(|t| t.position).collect();
        assert_eq!(pos, (0..toks.len()).collect::<Vec<_>>());
        assert_eq!(toks.last().unwrap().text, "test");
    }
}
