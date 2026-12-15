//! C ABI of oviora-subtitle: the pure text logic of the subtitle translation (SubtitleText.cpp, GameGlossary.cpp,
//! TranslationMemory::lineSha / setGame, the dictionary lookup and helpers of SubtitleTranslator.cpp).
//!
//! Strings are UTF-8 and NUL-terminated both ways. A NULL argument reads as "" (invalid UTF-8 is replaced with
//! U+FFFD, as QString::fromUtf8 does). Every returned `char*` belongs to the caller and is released with
//! `oviora_string_free`; NULL comes back only if the call failed internally (treat it as ""). A text holding a NUL
//! is cut there. Handles (`OvioraGlossary`, `OvioraProtected`, `OvioraDictionary`) are freed with their own free
//! function; a glossary and a filled dictionary are read-only and may be used from several threads at once.

use crate::guard;
use oviora_subtitle::{self as sub, Dictionary, Glossary, ProtectedText, Rect};
use std::borrow::Cow;
use std::ffi::{CStr, CString, c_char};
use std::path::Path;
use std::ptr;

/// Reads a C string argument
///
/// # Safety
/// `p` is NULL or a NUL-terminated string that stays valid during the call.
unsafe fn arg<'a>(p: *const c_char) -> Cow<'a, str> {
    if p.is_null() {
        return Cow::Borrowed("");
    }
    // SAFETY: see the function contract
    unsafe { CStr::from_ptr(p) }.to_string_lossy()
}

/// Hands a string to the caller (freed with oviora_string_free)
fn out(s: String) -> *mut c_char {
    let c = CString::new(s).unwrap_or_else(|e| {
        let at = e.nul_position();
        let mut v = e.into_vec();
        v.truncate(at);
        CString::new(v).unwrap_or_default()
    });
    c.into_raw()
}

/// Frees a string returned by any oviora_* function of this module. NULL is ignored.
///
/// # Safety
/// `s` is NULL or a string returned by this module, not freed before.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_string_free(s: *mut c_char) {
    guard((), || {
        if !s.is_null() {
            // SAFETY: made by CString::into_raw in `out` (contract)
            drop(unsafe { CString::from_raw(s) });
        }
    })
}

macro_rules! text_fn {
    ($(#[$doc:meta])* $name:ident => $f:path) => {
        $(#[$doc])*
        ///
        /// # Safety
        /// `s` is NULL or a NUL-terminated string.
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $name(s: *const c_char) -> *mut c_char {
            guard(ptr::null_mut(), || {
                // SAFETY: see the function contract
                let s = unsafe { arg(s) };
                out($f(&s))
            })
        }
    };
}

text_fn!(
    /// normalizeForCompare
    oviora_subtitle_normalize => sub::normalize_for_compare
);
text_fn!(
    /// cleanOcrText ("" when the read is not text)
    oviora_subtitle_clean_ocr => sub::clean_ocr_text
);
text_fn!(
    /// rowNoise ("" = the row may be part of a subtitle)
    oviora_subtitle_row_noise => sub::row_noise
);
text_fn!(
    /// textReason with the process-wide word lists ("" = a subtitle line)
    oviora_subtitle_text_reason => sub::text_reason
);
text_fn!(
    /// submitReason with the process-wide word lists ("" = clean enough to share)
    oviora_subtitle_submit_reason => sub::submit_reason
);
text_fn!(
    /// TranslationMemory::lineSha ("" = too short to share)
    oviora_tm_line_sha => sub::line_sha
);
text_fn!(
    /// The game key of TranslationMemory::setGame
    oviora_tm_game_key => sub::game_key
);
text_fn!(
    /// htmlUnescaped (Chrome's page translation)
    oviora_subtitle_html_unescape => sub::html_unescaped
);
text_fn!(
    /// The local model's answer without its `<think>...</think>` block
    oviora_subtitle_strip_think => sub::strip_think
);

/// levenshtein (over UTF-16 units, as the C++)
///
/// # Safety
/// `a` and `b` are NULL or NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_subtitle_levenshtein(a: *const c_char, b: *const c_char) -> i32 {
    guard(0, || {
        // SAFETY: see the function contract
        let (a, b) = unsafe { (arg(a), arg(b)) };
        i32::try_from(sub::levenshtein(&a, &b)).unwrap_or(i32::MAX)
    })
}

/// textSimilarity, 0..1
///
/// # Safety
/// `a` and `b` are NULL or NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_subtitle_similarity(a: *const c_char, b: *const c_char) -> f64 {
    guard(0.0, || {
        // SAFETY: see the function contract
        let (a, b) = unsafe { (arg(a), arg(b)) };
        sub::text_similarity(&a, &b)
    })
}

/// The partial-read test of SubtitleTranslator::onOcrResult: 1 when `text` is a part of `whole`
///
/// # Safety
/// `text` and `whole` are NULL or NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_subtitle_partial_read(
    text: *const c_char,
    whole: *const c_char,
) -> i32 {
    guard(0, || {
        // SAFETY: see the function contract
        let (t, w) = unsafe { (arg(text), arg(whole)) };
        i32::from(sub::partial_read(&t, &w))
    })
}

/// setExtraWords: replaces the extra English words the text checks accept (`count` strings; NULL entries skipped)
///
/// # Safety
/// `words` is NULL (with any count: no words) or points to `count` string pointers, each NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_subtitle_set_extra_words(
    words: *const *const c_char,
    count: usize,
) {
    guard((), || {
        let mut list = Vec::new();
        if !words.is_null() {
            for i in 0..count {
                // SAFETY: `words` holds `count` pointers (contract)
                let p = unsafe { *words.add(i) };
                if !p.is_null() {
                    // SAFETY: each non-NULL entry is a NUL-terminated string (contract)
                    list.push(unsafe { arg(p) }.into_owned());
                }
            }
        }
        sub::set_extra_words(list);
    })
}

/// heightKeep: keep[i] = 1 when row i has the subtitle's text height
///
/// # Safety
/// `heights`, `letters` (read) and `keep` (written) each hold `count` elements; any may be NULL when count is 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_subtitle_height_keep(
    heights: *const i32,
    letters: *const i32,
    count: usize,
    keep: *mut u8,
) {
    guard((), || {
        if count == 0 || heights.is_null() || letters.is_null() || keep.is_null() {
            return;
        }
        // SAFETY: each holds `count` elements (contract); keep is not read through another reference
        let (h, l) = unsafe {
            (
                std::slice::from_raw_parts(heights, count),
                std::slice::from_raw_parts(letters, count),
            )
        };
        let k = sub::height_keep(h, l);
        // SAFETY: `keep` holds `count` writable bytes (contract)
        let dst = unsafe { std::slice::from_raw_parts_mut(keep, count) };
        for (d, s) in dst.iter_mut().zip(k) {
            *d = u8::from(s);
        }
    })
}

/// samePlace (normalized frame rects: x, y, width, height); 1 when the two reads are at about the same place
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "C" fn oviora_subtitle_same_place(
    ax: f64,
    ay: f64,
    aw: f64,
    ah: f64,
    a_lines: i32,
    bx: f64,
    by: f64,
    bw: f64,
    bh: f64,
    b_lines: i32,
) -> i32 {
    guard(1, || {
        let a = Rect {
            x: ax,
            y: ay,
            w: aw,
            h: ah,
        };
        let b = Rect {
            x: bx,
            y: by,
            w: bw,
            h: bh,
        };
        i32::from(sub::same_place(a, a_lines, b, b_lines))
    })
}

/// harmonizeSuffix
///
/// # Safety
/// `word` and `suffix` are NULL or NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_subtitle_harmonize_suffix(
    word: *const c_char,
    suffix: *const c_char,
    foreign: i32,
) -> *mut c_char {
    guard(ptr::null_mut(), || {
        // SAFETY: see the function contract
        let (w, s) = unsafe { (arg(word), arg(suffix)) };
        out(sub::harmonize_suffix(&w, &s, foreign != 0))
    })
}

// ---- Glossary ----

/// The term lists of one game (opaque)
pub struct OvioraGlossary(Glossary);
/// A line with its terms swapped for tokens (opaque)
pub struct OvioraProtected(ProtectedText);

/// loadGlossary: genel.json plus every *.json in `dir` listing `title_id`; NULL when there is nothing to use
///
/// # Safety
/// `dir` and `title_id` are NULL or NUL-terminated strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_glossary_load(
    dir: *const c_char,
    title_id: *const c_char,
) -> *mut OvioraGlossary {
    guard(ptr::null_mut(), || {
        // SAFETY: see the function contract
        let (d, t) = unsafe { (arg(dir), arg(title_id)) };
        match Glossary::load_dir(Path::new(d.as_ref()), &t) {
            Some(g) => Box::into_raw(Box::new(OvioraGlossary(g))),
            None => ptr::null_mut(),
        }
    })
}

/// # Safety
/// `g` is NULL or a glossary from oviora_glossary_load, not freed before.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_glossary_free(g: *mut OvioraGlossary) {
    guard((), || {
        if !g.is_null() {
            // SAFETY: made by Box::into_raw (contract)
            drop(unsafe { Box::from_raw(g) });
        }
    })
}

/// The loaded files' game names joined with ", " (for the log); the counts of fixed translations and kept names
/// go to `terms` / `names` when not NULL
///
/// # Safety
/// `g` is NULL or a live glossary; `terms` and `names` are NULL or writable.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_glossary_info(
    g: *const OvioraGlossary,
    terms: *mut usize,
    names: *mut usize,
) -> *mut c_char {
    guard(ptr::null_mut(), || {
        // SAFETY: NULL or live (contract)
        let Some(g) = (unsafe { g.as_ref() }) else {
            return out(String::new());
        };
        let (t, n) = g.0.counts();
        // SAFETY: NULL or writable (contract)
        unsafe {
            if let Some(p) = terms.as_mut() {
                *p = t;
            }
            if let Some(p) = names.as_mut() {
                *p = n;
            }
        }
        out(g.0.games.join(", "))
    })
}

/// glossaryHint: the local model's prompt addition for the line ("" = none). `g` NULL gives "".
///
/// # Safety
/// `g` is NULL or a live glossary; `source` is NULL or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_glossary_hint(
    g: *const OvioraGlossary,
    source: *const c_char,
    turkish_target: i32,
) -> *mut c_char {
    guard(ptr::null_mut(), || {
        // SAFETY: see the function contract
        let (g, s) = unsafe { (g.as_ref(), arg(source)) };
        out(g
            .map(|g| g.0.hint(&s, turkish_target != 0))
            .unwrap_or_default())
    })
}

/// protectTerms: the line with the glossary's words swapped for tokens. `g` NULL gives the line unchanged
/// (ProtectedText { source }).
///
/// # Safety
/// `g` is NULL or a live glossary; `source` is NULL or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_glossary_protect(
    g: *const OvioraGlossary,
    source: *const c_char,
    turkish_target: i32,
) -> *mut OvioraProtected {
    guard(ptr::null_mut(), || {
        // SAFETY: see the function contract
        let (g, s) = unsafe { (g.as_ref(), arg(source)) };
        let p = match g {
            Some(g) => g.0.protect(&s, turkish_target != 0),
            None => ProtectedText {
                text: s.encode_utf16().collect(),
                ..Default::default()
            },
        };
        Box::into_raw(Box::new(OvioraProtected(p)))
    })
}

/// The text to send to the translator
///
/// # Safety
/// `p` is NULL or a live OvioraProtected.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_protected_text(p: *const OvioraProtected) -> *mut c_char {
    guard(ptr::null_mut(), || {
        // SAFETY: NULL or live (contract)
        out(unsafe { p.as_ref() }
            .map(|p| String::from_utf16_lossy(&p.0.text))
            .unwrap_or_default())
    })
}

/// restoreTerms: the translation with the tokens turned back into the words (suffixes rebuilt)
///
/// # Safety
/// `p` is NULL or a live OvioraProtected (NULL: the translation unchanged); `translated` is NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_protected_restore(
    p: *const OvioraProtected,
    translated: *const c_char,
) -> *mut c_char {
    guard(ptr::null_mut(), || {
        // SAFETY: see the function contract
        let (p, t) = unsafe { (p.as_ref(), arg(translated)) };
        out(match p {
            Some(p) => sub::restore_terms(&t, &p.0),
            None => t.into_owned(),
        })
    })
}

/// # Safety
/// `p` is NULL or from oviora_glossary_protect, not freed before.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_protected_free(p: *mut OvioraProtected) {
    guard((), || {
        if !p.is_null() {
            // SAFETY: made by Box::into_raw (contract)
            drop(unsafe { Box::from_raw(p) });
        }
    })
}

// ---- Dictionary ----

/// The dictionaries' lines (opaque)
pub struct OvioraDictionary(Dictionary);

/// An empty dictionary
#[unsafe(no_mangle)]
pub extern "C" fn oviora_dictionary_new() -> *mut OvioraDictionary {
    guard(ptr::null_mut(), || {
        Box::into_raw(Box::new(OvioraDictionary(Dictionary::new())))
    })
}

/// # Safety
/// `d` is NULL or from oviora_dictionary_new, not freed before.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_dictionary_free(d: *mut OvioraDictionary) {
    guard((), || {
        if !d.is_null() {
            // SAFETY: made by Box::into_raw (contract)
            drop(unsafe { Box::from_raw(d) });
        }
    })
}

/// One "English": "Turkish" pair of a dictionary file, in file order (the first entry of a key wins)
///
/// # Safety
/// `d` is NULL or a live dictionary not used by another thread meanwhile; `key`/`value` NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_dictionary_add(
    d: *mut OvioraDictionary,
    key: *const c_char,
    value: *const c_char,
) {
    guard((), || {
        // SAFETY: see the function contract
        let (d, k, v) = unsafe { (d.as_mut(), arg(key), arg(value)) };
        if let Some(d) = d {
            d.0.add(&k, &v);
        }
    })
}

/// Number of lines held
///
/// # Safety
/// `d` is NULL or a live dictionary.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_dictionary_size(d: *const OvioraDictionary) -> usize {
    // SAFETY: NULL or live (contract)
    guard(0, || unsafe { d.as_ref() }.map_or(0, |d| d.0.len()))
}

/// findInDictionary: the translation of the line or its near match ("" = none)
///
/// # Safety
/// `d` is NULL or a live dictionary; `text` is NULL or NUL-terminated.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_dictionary_find(
    d: *const OvioraDictionary,
    text: *const c_char,
) -> *mut c_char {
    guard(ptr::null_mut(), || {
        // SAFETY: see the function contract
        let (d, t) = unsafe { (d.as_ref(), arg(text)) };
        out(d.and_then(|d| d.0.find(&t)).unwrap_or_default())
    })
}

/// The dictionaries' English words for oviora_subtitle_set_extra_words, one per line ('\n'-separated, sorted)
///
/// # Safety
/// `d` is NULL or a live dictionary.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn oviora_dictionary_words(d: *const OvioraDictionary) -> *mut c_char {
    // SAFETY: NULL or live (contract)
    guard(ptr::null_mut(), || {
        out(unsafe { d.as_ref() }
            .map(|d| d.0.words().join("\n"))
            .unwrap_or_default())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(p: *mut c_char) -> String {
        assert!(!p.is_null());
        let s = unsafe { CStr::from_ptr(p) }.to_str().unwrap().to_string();
        unsafe { oviora_string_free(p) };
        s
    }

    #[test]
    fn strings_round_trip() {
        let s = take(unsafe { oviora_subtitle_clean_ocr(c"It's passports, Jay! VYON".as_ptr()) });
        assert_eq!(s, "It's passports, Jay!");
        assert_eq!(take(unsafe { oviora_subtitle_clean_ocr(ptr::null()) }), "");
        assert_eq!(
            take(unsafe { oviora_tm_game_key(c"ppsa03016".as_ptr()) }),
            "PPSA03016"
        );
        assert_eq!(
            take(unsafe { oviora_subtitle_text_reason(c"WANTED".as_ptr()) }),
            "kisa buyuk harf (HUD)"
        );
        assert_eq!(
            unsafe { oviora_subtitle_levenshtein(c"kitten".as_ptr(), c"sitting".as_ptr()) },
            3
        );
        unsafe { oviora_string_free(ptr::null_mut()) };
    }

    #[test]
    fn height_keep_writes_flags() {
        let h = [30, 31, 60];
        let l = [10, 20, 5];
        let mut k = [9u8; 3];
        unsafe { oviora_subtitle_height_keep(h.as_ptr(), l.as_ptr(), 3, k.as_mut_ptr()) };
        assert_eq!(k, [1, 1, 0]);
    }

    #[test]
    fn dictionary_and_glossary_handles() {
        let d = oviora_dictionary_new();
        unsafe {
            oviora_dictionary_add(d, c"Get in the car!".as_ptr(), c" Arabaya bin! ".as_ptr());
            assert_eq!(oviora_dictionary_size(d), 1);
            assert_eq!(
                take(oviora_dictionary_find(d, c"GET IN THE CAR".as_ptr())),
                "Arabaya bin!"
            );
            assert_eq!(take(oviora_dictionary_find(d, c"Nope".as_ptr())), "");
            // "Get" is only seen capitalised: a name for all it knows
            assert_eq!(take(oviora_dictionary_words(d)), "car\nin\nthe");
            oviora_dictionary_free(d);
        }
        let dir = CString::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../oviora-subtitle/tests/vectors/terim"
        ))
        .unwrap();
        let g = unsafe { oviora_glossary_load(dir.as_ptr(), c"CUSA03041".as_ptr()) };
        assert!(!g.is_null());
        unsafe {
            let (mut t, mut n) = (0usize, 0usize);
            assert!(take(oviora_glossary_info(g, &mut t, &mut n)).contains("Red Dead"));
            assert!(t > 0 && n > 0);
            let p = oviora_glossary_protect(g, c"Tell Dutch we found the money.".as_ptr(), 1);
            let sent = take(oviora_protected_text(p));
            assert!(sent.contains("ZQX1"), "{sent}");
            assert_eq!(
                take(oviora_protected_restore(
                    p,
                    c"ZQX1'e paray\xc4\xb1 bulduk de.".as_ptr()
                )),
                "Dutch'a paray\u{131} bulduk de."
            );
            oviora_protected_free(p);
            let p = oviora_glossary_protect(ptr::null(), c"x".as_ptr(), 1);
            assert_eq!(take(oviora_protected_text(p)), "x");
            oviora_protected_free(p);
            oviora_glossary_free(g);
        }
    }
}
