// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A minimal, single-task async executor for Hubris.
//!
//! This is a proof-of-concept executor that lets a single Hubris task run
//! several cooperatively-scheduled futures ("async tasks"). It requires no
//! kernel support beyond the ordinary task timer and notifications.
//!
//! Async tasks can wait for:
//!
//! - time to pass, via [`time::Timer`] and [`time::Ticker`],
//! - notifications, via [`notification::wait`], and
//! - other async tasks, via [`watch::Watch`].
//!
//! These compose freely, e.g. with [`select`]. Each of these leaf futures
//! records what it's waiting for on its async task when polled. When no task
//! is ready to run, [`Executor::step`] sets the task timer for the earliest
//! deadline and returns a notification mask covering every bit anyone is
//! waiting on. The caller then blocks in `sys_recv` with that mask, and
//! hands any notifications back to the executor to route to the async tasks
//! waiting on them.
//!
//! IPC messages are *not* received by async tasks. The task's own receive
//! loop handles them synchronously, typically via [`Executor::recv`], which
//! does all of the above around a `sys_recv_open`:
//!
//! ```ignore
//! loop {
//!     if let Some(msg) = executor.recv(&mut buf) {
//!         // handle the message...
//!         msg.reply(0, &response);
//!     }
//! }
//! ```
//!
//! Async tasks are statically allocated, in the style of `embassy-executor`:
//!
//! ```ignore
//! #[hubris_async::task]
//! async fn blinky(period: u64) {
//!     let mut ticker = Ticker::every(period);
//!     loop {
//!         ticker.next().await;
//!         // ...
//!     }
//! }
//!
//! let executor = Executor::new();
//! executor.spawn(blinky(500));
//! executor.run()
//! ```
//!
//! # Declaring an async task in the app.toml
//!
//! A task using this crate must set `async = true` in its app.toml entry,
//! and have a notification named `timer`, which the executor uses for its
//! timer:
//!
//! ```toml
//! [tasks.my_task]
//! name = "task-my-task"
//! async = true
//! notifications = ["timer"]
//! ```
//!
//! The build fails if either is missing.
//!
//! # Syscalls
//!
//! Some syscalls interfere with the executor: receiving behind its back
//! steals messages or notification bits that async tasks are waiting for,
//! setting the timer clobbers the executor's deadline, sleeping stalls every
//! async task, and a raw `sys_reply` sidesteps [`Message`]'s reply tracking.
//!
//! [`sys`] re-exports the parts of `userlib` that are safe to use from an
//! async task; prefer it to using `userlib` directly. [`danger`] re-exports
//! the rest, for the rare case you really need one.
//!
//! This is enforced by `cargo xtask clippy`: for tasks with `async = true`,
//! it denies calls to the dangerous syscalls (whichever path they're named
//! by) in the task *and in every workspace crate it depends on*. A deliberate
//! use needs an explicit `#[allow(clippy::disallowed_methods)]`, which also
//! makes it easy to find. The list lives in this crate's `lint/clippy.toml`.
//!
//! # Debugging
//!
//! To Humility, a task running the executor looks like any other server
//! task blocked in `recv`, however many async tasks it's running. To see
//! what the async tasks are doing:
//!
//! - The executor's ringbuf (`hubris_async::executor::__RINGBUF`) records
//!   each poll, with what the async task was left waiting on, plus the
//!   timer and receive mask the executor blocked with, and the notifications
//!   it got back. Async tasks are identified by their index: their position
//!   in spawn order, starting from 0.
//! - Each async task's header, in its static storage, holds its name and
//!   index, whether it's ready to run, what it's waiting on (`wake_at` and
//!   `notif_mask`), and when it was last polled (`last_poll`). Read it with
//!   `humility readvar` by the storage's fully qualified name, e.g.
//!   `task_foo::my_task::__HUBRIS_ASYNC_TASK_STORAGE`.
//! - Every header is linked into a list, from the `no_mangle` static
//!   `HUBRIS_ASYNC_TASKS` through each header's `next`, for tools that can
//!   follow pointers.
//! - While an async task is being polled, the `no_mangle` static
//!   `HUBRIS_ASYNC_POLLING` points to its header. If the Hubris task panics
//!   or faults inside a poll, this says which async task was running.
//!
//! `humility async` reads the headers and `HUBRIS_ASYNC_POLLING`, and also
//! decodes each task's future to show the `.await` it's suspended at. It reads hubris-async's types
//! and fields by name, so renaming or restructuring them (they're marked
//! "Read by `humility async`") needs a matching change in Humility.
//!
//! All of these are in a task dump too.
//!
//! # Concurrency
//!
//! Hubris tasks are single-threaded and have no user-level interrupt handlers,
//! so nothing in here can ever be accessed concurrently. This is what lets us
//! use plain `Cell`s inside `static`s.

#![no_std]

mod config {
    include!(concat!(env!("OUT_DIR"), "/config.rs"));
}
mod executor;
mod message;
pub mod notification;
mod select;
mod task;
pub mod time;
pub mod watch;

pub use executor::Executor;
pub use hubris_async_macros::task;
pub use message::Message;
pub use select::{Either, Select, select};
pub use task::{__future_size, SpawnToken, TaskFn, TaskPool, TaskStorage};

/// The parts of `userlib` that are safe to use from a task running the
/// executor.
///
/// Blocking calls here (like `sys_send`) stall every async task until they
/// return, but don't otherwise interfere with the executor.
pub mod sys {
    pub use userlib::{
        BorrowInfo, FromPrimitive, IrqStatus, Lease, LeaseAttributes,
        NotificationBits, ReplyFaultReason, TaskId, TimerState, ToPrimitive,
        UnwrapLite, kipc, sys_borrow_info, sys_borrow_read, sys_borrow_write,
        sys_get_timer, sys_irq_control, sys_irq_control_clear_pending,
        sys_irq_status, sys_panic, sys_post, sys_refresh_task_id, sys_send,
        task_slot, units,
    };
}

/// The parts of `userlib` that interfere with the executor.
///
/// Calls to these are denied by `cargo xtask clippy` in async tasks; see the
/// [crate docs](crate#syscalls). They're re-exported here so that a
/// deliberate use stands out, but each call still needs
/// `#[allow(clippy::disallowed_methods)]`, with a comment explaining why
/// it's safe.
pub mod danger {
    pub use userlib::hl::{sleep_for, sleep_until};
    pub use userlib::{
        RecvMessage, set_timer_relative, sys_recv, sys_recv_closed,
        sys_recv_notification, sys_recv_open, sys_reply, sys_reply_fault,
        sys_set_timer,
    };
}
