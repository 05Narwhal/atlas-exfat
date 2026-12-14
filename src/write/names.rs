// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 Julian A. Loy.
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0.
// If a copy of the MPL was not distributed with this file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Checking a name before it goes into a folder.

use atlas_fs_core::error::{Error, Result};

/// Most UTF-16 units in a name.
pub const MAX_UNITS: usize = 255;

/// The UTF-16 form of a valid name.
///
/// Refused: an empty name, `.` and `..`, more than 255 units, a control
/// character, one of `" * / : < > ? \ |`, and a trailing space or period (the
/// Windows API strips those, so such a file could not be opened there).
pub fn validate(name: &str) -> Result<Vec<u16>> {
    let bad = |reason: &'static str| Error::InvalidName {
        reason: reason.into(),
    };
    if name.is_empty() || name == "." || name == ".." {
        return Err(bad("a name cannot be empty, '.' or '..'"));
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return Err(bad("a name cannot end with a space or a period"));
    }
    for c in name.chars() {
        if c < ' ' || matches!(c, '"' | '*' | '/' | ':' | '<' | '>' | '?' | '\\' | '|') {
            return Err(bad(
                "a name cannot contain control characters or any of \" * / : < > ? \\ |",
            ));
        }
    }
    let units: Vec<u16> = name.encode_utf16().collect();
    if units.len() > MAX_UNITS {
        return Err(bad("a name is at most 255 characters"));
    }
    Ok(units)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn good_and_bad_names() {
        for ok in ["a", "hello world.txt", "Ünïcode ✓.txt", ".hidden", "a.b.c"] {
            assert!(validate(ok).is_ok(), "{ok}");
        }
        for bad in [
            "", ".", "..", "a/b", "a:b", "a*", "tab\t", "end.", "end ", "q?",
        ] {
            assert!(validate(bad).is_err(), "{bad:?}");
        }
        assert!(validate(&"x".repeat(255)).is_ok());
        assert!(validate(&"x".repeat(256)).is_err());
        // A character outside the basic plane is two units.
        assert!(validate(&"😀".repeat(128)).is_err());
        assert!(validate(&"😀".repeat(127)).is_ok());
    }
}
