//! The pure text logic of Oviora's in-game subtitle translation (src/platform/subtitle/), ported with identical
//! behaviour: OCR text cleanup and the subtitle-likeness checks (SubtitleText.cpp), the shared translation
//! memory's line and game keys (TranslationMemory.cpp), the per-game term lists (GameGlossary.cpp), and the pure
//! helpers of SubtitleTranslator.cpp (dictionary near matches, the partial-read test, HTML unescaping, the local
//! model's `<think>` block). No network, UI or OCR runtime here.
//!
//! Strings follow Qt's model: the `*16` functions take and return UTF-16 (`&[u16]`, like a QString) and are
//! exact, including the odd lone surrogate the C++ can produce; the `&str` wrappers convert at the edges.
//! Golden vectors from the C++ code are in tests/vectors/ (see tests/golden.rs).
#![forbid(unsafe_code)]

mod glossary;
mod memory;
#[rustfmt::skip]
mod tables;
mod text;
mod translator;
pub mod uni;

pub use glossary::{
    Glossary, ProtectedText, harmonize_suffix, harmonize_suffix16, restore_terms, restore_terms16,
};
pub use memory::{game_key, game_key16, line_sha, line_sha16};
pub use text::{
    Rect, Words, clean_ocr_text, clean_ocr_text16, height_keep, levenshtein, levenshtein16,
    normalize_for_compare, normalize_for_compare16, partial_read, partial_read16, row_noise,
    row_noise16, same_place, sentence_words, sentence_words16, set_extra_words, submit_reason,
    submit_reason_with, submit_reason_with16, text_reason, text_reason_with, text_reason_with16,
    text_similarity, text_similarity16, texts_similar,
};
pub use translator::{Dictionary, html_unescaped, html_unescaped16, strip_think, strip_think16};
