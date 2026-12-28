// SPDX-License-Identifier: GPL-3.0-only
// The C ABI of Oviora's Rust core (crates/oviora-ffi). Kept by hand for now; every function here is implemented
// in crates/oviora-ffi/src/ and never lets a panic cross into C/C++.
#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// The Rust core's version, a static NUL-terminated string (never freed)
const char* oviora_rs_version(void);

// a + b (wrapping); used to prove the Rust link works end to end
int32_t oviora_rs_add(int32_t a, int32_t b);

// ---- End-to-end message encryption (crates/oviora-crypto) ----
// A one-to-one replacement for chiaki_e2e_* (chiaki/e2e.h): same parameters, same buffer sizes, and the return
// values are the ChiakiErrorCode numbers the C module returned: 0 success, 1 CHIAKI_ERR_UNKNOWN (also: random
// source failed, NULL pointer, a low-order key giving an all-zero shared secret), 11 CHIAKI_ERR_INVALID_DATA
// (ct_len < tag size), 17 CHIAKI_ERR_INVALID_MAC (not made by that sender for us, or changed).
// Beyond the C version: a NULL data pointer with length 0 is an empty buffer, out may equal plain/ct (in place),
// and on failure out is zeroed. eph_pub and nonce must not overlap out.
#define OVIORA_E2E_KEY_SIZE 32
#define OVIORA_E2E_NONCE_SIZE 12
#define OVIORA_E2E_TAG_SIZE 16
#define OVIORA_E2E_FINGERPRINT_SIZE 32

#define OVIORA_E2E_OK 0
#define OVIORA_E2E_ERR_UNKNOWN 1
#define OVIORA_E2E_ERR_INVALID_DATA 11
#define OVIORA_E2E_ERR_INVALID_MAC 17

// A new X25519 identity key pair
int32_t oviora_e2e_keygen(uint8_t priv[OVIORA_E2E_KEY_SIZE], uint8_t pub[OVIORA_E2E_KEY_SIZE]);

// The public key of a private key
int32_t oviora_e2e_public(const uint8_t priv[OVIORA_E2E_KEY_SIZE], uint8_t pub[OVIORA_E2E_KEY_SIZE]);

// Encrypts for one recipient device. out must hold plain_len + OVIORA_E2E_TAG_SIZE bytes (ciphertext, then tag);
// eph_pub and nonce are written and travel with the message.
int32_t oviora_e2e_encrypt(
	const uint8_t sender_priv[OVIORA_E2E_KEY_SIZE], const uint8_t recipient_pub[OVIORA_E2E_KEY_SIZE],
	const uint8_t* aad, size_t aad_len, const uint8_t* plain, size_t plain_len,
	uint8_t eph_pub[OVIORA_E2E_KEY_SIZE], uint8_t nonce[OVIORA_E2E_NONCE_SIZE], uint8_t* out);

// Opens a message for this device. ct_len includes the tag; out must hold ct_len - OVIORA_E2E_TAG_SIZE bytes.
int32_t oviora_e2e_decrypt(
	const uint8_t recipient_priv[OVIORA_E2E_KEY_SIZE], const uint8_t sender_pub[OVIORA_E2E_KEY_SIZE],
	const uint8_t eph_pub[OVIORA_E2E_KEY_SIZE], const uint8_t nonce[OVIORA_E2E_NONCE_SIZE],
	const uint8_t* aad, size_t aad_len, const uint8_t* ct, size_t ct_len, uint8_t* out);

// The safety code of two public keys (order-independent): SHA-256 over the two keys sorted. Nothing on NULL.
void oviora_e2e_fingerprint(const uint8_t a_pub[OVIORA_E2E_KEY_SIZE], const uint8_t b_pub[OVIORA_E2E_KEY_SIZE],
	uint8_t out[OVIORA_E2E_FINGERPRINT_SIZE]);

// Ed25519 check as OvioraServer::verifySignatureWith does it (after base64 decoding the key): 1 when sig is a
// valid signature of msg by pub, else 0. pub_len must be 32 and sig_len 64; anything else gives 0.
int32_t oviora_ed25519_verify(const uint8_t* pub, size_t pub_len, const uint8_t* msg, size_t msg_len,
	const uint8_t* sig, size_t sig_len);

// ---- Subtitle text (crates/oviora-subtitle) ----
// The pure logic of src/platform/subtitle/ with identical results (golden vectors from the C++ code).
// Strings are UTF-8 and NUL-terminated both ways; a NULL argument reads as "". Every returned char* belongs to the
// caller and is released with oviora_string_free; NULL comes back only if the call failed internally (treat as "").
// Only difference from the C++: a lone UTF-16 surrogate the C++ could produce (htmlUnescaped of "&#55357;", the
// 64-unit cut of a game name) comes back as U+FFFD, since UTF-8 cannot carry it.

// Frees a string returned by the oviora_subtitle_* / oviora_tm_* / oviora_glossary_* / oviora_protected_* /
// oviora_dictionary_* functions. NULL is ignored.
void oviora_string_free(char* s);

// SubtitleText.h
char* oviora_subtitle_normalize(const char* s);                       // normalizeForCompare
int32_t oviora_subtitle_levenshtein(const char* a, const char* b);    // levenshtein
double oviora_subtitle_similarity(const char* a, const char* b);      // textSimilarity (textsSimilar: >= 0.88)
char* oviora_subtitle_clean_ocr(const char* raw);                     // cleanOcrText
char* oviora_subtitle_row_noise(const char* row);                     // rowNoise ("" = may be a subtitle row)
char* oviora_subtitle_text_reason(const char* text);                  // textReason ("" = a subtitle line)
char* oviora_subtitle_submit_reason(const char* text);                // submitReason ("" = clean enough to share)
// setExtraWords: replaces the extra English words textReason / submitReason accept (process-wide)
void oviora_subtitle_set_extra_words(const char* const* words, size_t count);
// heightKeep: heights, letters and keep each hold count elements; keep[i] = 1 when row i is kept
void oviora_subtitle_height_keep(const int32_t* heights, const int32_t* letters, size_t count, uint8_t* keep);
// samePlace (normalized QRectF x, y, width, height): 1 when the two reads are at about the same place
int32_t oviora_subtitle_same_place(double ax, double ay, double aw, double ah, int32_t a_lines,
	double bx, double by, double bw, double bh, int32_t b_lines);
// SubtitleTranslator::onOcrResult's partial-read test: 1 when text is a part of whole (normalized, 6+ letters)
int32_t oviora_subtitle_partial_read(const char* text, const char* whole);
char* oviora_subtitle_html_unescape(const char* t);                   // htmlUnescaped
char* oviora_subtitle_strip_think(const char* t);                     // removes <think>...</think> (local model)

// TranslationMemory.cpp
char* oviora_tm_line_sha(const char* english);                        // lineSha ("" = too short to share)
char* oviora_tm_game_key(const char* title_id);                       // the key setGame computes

// GameGlossary.h. A glossary is read-only once loaded and may be shared between threads.
typedef struct OvioraGlossary OvioraGlossary;
typedef struct OvioraProtected OvioraProtected;
// loadGlossary(dir, titleId): NULL when there is nothing to use
OvioraGlossary* oviora_glossary_load(const char* dir, const char* title_id);
void oviora_glossary_free(OvioraGlossary* g);
// The game names joined with ", " (for the log); the term / kept-name counts go to terms / names (may be NULL)
char* oviora_glossary_info(const OvioraGlossary* g, size_t* terms, size_t* names);
char* oviora_glossary_hint(const OvioraGlossary* g, const char* source, int32_t turkish_target); // glossaryHint
// protectTerms; g NULL gives the line unchanged. Free with oviora_protected_free.
OvioraProtected* oviora_glossary_protect(const OvioraGlossary* g, const char* source, int32_t turkish_target);
char* oviora_protected_text(const OvioraProtected* p);                // ProtectedText::text
char* oviora_protected_restore(const OvioraProtected* p, const char* translated); // restoreTerms
void oviora_protected_free(OvioraProtected* p);
char* oviora_subtitle_harmonize_suffix(const char* word, const char* suffix, int32_t foreign); // harmonizeSuffix

// SubtitleTranslator's dictionaries (runtime/altyazi/sozluk/*.json) and findInDictionary. Fill from one thread,
// then find from any.
typedef struct OvioraDictionary OvioraDictionary;
OvioraDictionary* oviora_dictionary_new(void);
void oviora_dictionary_free(OvioraDictionary* d);
// One "English": "Turkish" pair in file order (the first entry of a key wins; short keys, empty values skipped)
void oviora_dictionary_add(OvioraDictionary* d, const char* key, const char* value);
size_t oviora_dictionary_size(const OvioraDictionary* d);
char* oviora_dictionary_find(const OvioraDictionary* d, const char* text); // "" = none
// The English words of all added keys for oviora_subtitle_set_extra_words, '\n'-separated, sorted
char* oviora_dictionary_words(const OvioraDictionary* d);

#ifdef __cplusplus
}
#endif
