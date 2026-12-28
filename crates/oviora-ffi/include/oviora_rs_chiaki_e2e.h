// SPDX-License-Identifier: GPL-3.0-only
// Rust migration, phase 1: routes the chiaki_e2e_* calls of a file to the Rust implementation (crates/oviora-crypto,
// C ABI in oviora_rs.h). Include it after <chiaki/e2e.h>, which still provides the size constants; the Rust
// functions take the same arguments and return the same ChiakiErrorCode numbers (cross-checked against e2e.c).
#pragma once

#include "oviora_rs.h"

#define chiaki_e2e_keygen oviora_e2e_keygen
#define chiaki_e2e_public oviora_e2e_public
#define chiaki_e2e_encrypt oviora_e2e_encrypt
#define chiaki_e2e_decrypt oviora_e2e_decrypt
#define chiaki_e2e_fingerprint oviora_e2e_fingerprint
