// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Accounting of CPU time spent in each task, and in the kernel.
//!
//! With the `ptime` feature active, the board passes a precision timer to
//! [`crate::startup::start_kernel_with_ptime`]. The kernel samples it whenever
//! control passes between a task and the kernel, and charges the time since
//! the previous sample to whoever was running: the task (see
//! [`crate::task::Task::account_active_time`]) or the kernel (see
//! [`account_kernel`]). Without the feature, the hooks here are no-ops.
//!
//! Time spent in interrupt handlers that don't switch tasks is currently
//! charged to the interrupted task, as hubris' interrupt handlers are short
//! and typically only send a notification.

#[cfg(feature = "ptime")]
pub use enabled::*;

#[cfg(not(feature = "ptime"))]
pub(crate) use disabled::*;

#[cfg(feature = "ptime")]
mod enabled {
    pub use hubris_ptime::{Duration, Instant, PTimeVTable};

    /// The timer passed to `start_kernel_with_ptime`. If PTIMER is never set,
    /// time will stay at 0.
    static mut PTIMER: &PTimeVTable = &PTimeVTable {
        now: || Instant::ZERO,
        timekeep: || {},
        tickrate: || 0,
    };

    /// The last time the kernel stored off the "now", which is used to
    /// calculate time-deltas spent servicing a syscall or within a task
    /// itself.
    ///
    /// no-mangle'd to allow humility to read this
    #[unsafe(no_mangle)]
    static mut PTIME_LAST_SWITCH: Instant = Instant::ZERO;

    /// Time spent in the kernel: booting, servicing syscalls, and switching
    /// tasks (from PendSV or a fault).
    ///
    /// no-mangle'd to allow humility to read this
    #[unsafe(no_mangle)]
    static mut KERNEL_PTIME: Duration = Duration::ZERO;

    /// Ticks per second of the precision timer.
    ///
    /// no-mangle'd to allow humility to read this, as `PTIME_LAST_SWITCH`,
    /// `KERNEL_PTIME` and each task's active time are in these ticks.
    #[unsafe(no_mangle)]
    static mut PTIME_TICKRATE: u32 = 0;

    /// Installs the kernel's precision timer.
    ///
    /// # Safety
    ///
    /// This should be called once, at the start of kernel startup, before
    /// any other ptime methods are called.
    pub(crate) unsafe fn set_timer(ptimer: &'static PTimeVTable) {
        // SAFETY: we are free to write this before it is read by anything else.
        unsafe {
            (&raw mut PTIMER).write(ptimer);
            (&raw mut PTIME_TICKRATE).write((ptimer.tickrate)());
        }
    }

    fn ptimer() -> &'static PTimeVTable {
        // SAFETY: only written by `set_timer`, before the kernel does anything
        // else.
        unsafe { (&raw const PTIMER).read() }
    }

    /// Samples the timer, and returns the time since the last sample.
    pub(crate) fn take_elapsed() -> Duration {
        let now = (ptimer().now)();
        // SAFETY: Only the kernel has access to PTIME_LAST_SWITCH, and
        // we only access it long enough here to update with a new value.
        let last =
            unsafe { core::ptr::replace(&raw mut PTIME_LAST_SWITCH, now) };
        // Time *should* never flow backwards, but if it does, just truncate
        now.saturating_duration_since(last)
    }

    /// Charges the time since the last sample to the kernel.
    pub(crate) fn account_kernel() {
        let elapsed = take_elapsed();
        // SAFETY: Only the kernel has access to KERNEL_PTIME, and we only
        // access it long enough here to update with a new value.
        unsafe {
            let total = &raw mut KERNEL_PTIME;
            total.write(total.read().wrapping_add(elapsed));
        }
    }

    /// Allows for a shorter-than-64-bit timer to extend its count. This should
    /// be called at least once every half of the underlying timer's hardware
    /// wrap period. Currently, this is called in every 1ms SysTick interrupt
    /// on Cortex-M targets.
    pub(crate) fn timekeep() {
        (ptimer().timekeep)();
    }
}

/// Without the `ptime` feature, these are no-ops.
#[cfg(not(feature = "ptime"))]
mod disabled {
    #[inline(always)]
    pub(crate) fn account_kernel() {}

    #[inline(always)]
    pub(crate) fn timekeep() {}
}
