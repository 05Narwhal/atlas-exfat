// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (C) 2026 Julian A. Loy.

//! Writing exFAT volumes (work in progress: the pieces, not yet the writer).

pub mod bitmap;
pub mod dirs;
pub mod entries;
pub mod names;
pub mod upcase;
