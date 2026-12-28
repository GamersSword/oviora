// Oviora: glue to the Rust subtitle core (crates/oviora-subtitle through crates/oviora-ffi), only with
// OVIORA_ENABLE_RUST. The C ABI speaks UTF-8; every returned char* is the caller's and freed here.
#pragma once

#if OVIORA_ENABLE_RUST
#include "oviora_rs.h"

#include <QByteArray>
#include <QString>

namespace oviora::subtitle {

// A string returned by the Rust core as a QString; frees it (NULL, a failed call, reads as "")
inline QString rs(char *s)
{
    const QString out = QString::fromUtf8(s);
    oviora_string_free(s);
    return out;
}

} // namespace oviora::subtitle
#endif
