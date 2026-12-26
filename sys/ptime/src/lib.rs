// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Precise time
//!
//! Types for a board-provided, high resolution, and monotonic timer that
//! the kernel uses (with its `ptime` feature) to account the CPU time spent
//! in each task. The board passes a [`PTimeVTable`] to
//! `kern::startup::start_kernel_with_ptime`.
//!
//! This lives outside of the kernel so that board support crates can provide a
//! timer without depending on `kern`.

#![no_std]

/// A point in time, in ticks at the timer's [`PTimeVTable::tickrate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Instant(pub u64);

/// A span of time, in ticks at the timer's [`PTimeVTable::tickrate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Duration(pub u64);

impl Instant {
    pub const ZERO: Self = Self(0);

    /// Time elapsed from `earlier` to `self`, or zero if `earlier` is later
    /// than `self`.
    pub const fn saturating_duration_since(self, earlier: Self) -> Duration {
        Duration(self.0.saturating_sub(earlier.0))
    }
}

impl Duration {
    pub const ZERO: Self = Self(0);

    /// Adds `other`, wrapping on overflow. At any plausible tick rate this
    /// takes far longer than the system will be alive for.
    pub const fn wrapping_add(self, other: Self) -> Self {
        Self(self.0.wrapping_add(other.0))
    }
}

/// "Now" Function, returns the current time in ticks as an [`Instant`].
pub type NowFunc = fn() -> Instant;
/// "Timekeep" function, called periodically to keep the coarse time up to date.
pub type TimeKeepFunc = fn();
/// "Tickrate" function, returns the number of timer ticks per second.
pub type TickRateFunc = fn() -> u32;

/// VTable of functions for precision timer.
///
/// The kernel calls these from its own context only (never from tasks), and
/// never concurrently with each other.
pub struct PTimeVTable {
    pub now: NowFunc,
    pub timekeep: TimeKeepFunc,
    pub tickrate: TickRateFunc,
}
