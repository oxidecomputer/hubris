// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Static storage for async tasks.

use core::cell::{Cell, UnsafeCell};
use core::future::Future;
use core::mem::MaybeUninit;
use core::pin::Pin;
use core::task::{Context, Poll};

/// Maximum alignment supported for a task's future.
const MAX_ALIGN: usize = 8;

type PollFn = unsafe fn(&'static TaskHeader, &mut Context<'_>) -> Poll<()>;

/// Type-erased bookkeeping for a single async task.
///
/// Every spawned task's header is linked into the executor's intrusive task
/// list through `next`.
///
/// Headers live in `static`s, so they can be read with `humility readvar`
/// (by the storage's fully qualified name, e.g.
/// `task_foo::my_task::__HUBRIS_ASYNC_TASK_STORAGE`) or from a dump, to see
/// what each async task is waiting on. See the crate's "Debugging" docs.
///
/// Read by `humility async`: `spawned`, `poll_fn`, `index`, `ready`, `wake_at`,
/// `notif_mask`, `notif_pending` and `last_poll`, by name.
pub(crate) struct TaskHeader {
    /// The name of the task's `async fn`. Set when the task is spawned.
    ///
    /// This is an `Option`, rather than starting out as `""`, so that a
    /// header's initial value is all zeroes. A non-null pointer here would
    /// put the whole `TaskStorage`, future buffer included, in `.data`
    /// instead of `.bss`, costing its full size in flash too.
    #[allow(dead_code)] // Only read by debuggers.
    name: Cell<Option<&'static str>>,
    /// The task's position in spawn order, starting from 0, which identifies
    /// it in the executor's ringbuf. Set by `Executor::spawn`.
    pub(crate) index: Cell<u8>,
    /// Set once the task has been spawned; never cleared.
    spawned: Cell<bool>,
    /// Polls the task's future. `None` if the task isn't spawned or has
    /// already completed.
    pub(crate) poll_fn: Cell<Option<PollFn>>,
    /// Pointer to the future's storage.
    future: Cell<*mut ()>,
    /// Whether the task should be polled on the next executor pass.
    pub(crate) ready: Cell<bool>,
    /// Next task in the executor's task list.
    pub(crate) next: Cell<Option<&'static TaskHeader>>,

    // The fields below record what the task is waiting on. They're cleared
    // just before each poll, and leaf futures (`Timer`, `Notification`)
    // re-register whatever they still need as they're polled. That
    // way a future that has been dropped can't leave a stale registration
    // behind.
    /// The earliest time this task has asked to be woken at, if any.
    pub(crate) wake_at: Cell<Option<u64>>,
    /// Notification bits this task is waiting for.
    pub(crate) notif_mask: Cell<u32>,

    /// Notification bits delivered to this task but not yet consumed by a
    /// `Notification` future. Unlike the fields above, this survives across
    /// polls, so bits aren't lost if the future that asked for them is
    /// dropped before it sees them.
    pub(crate) notif_pending: Cell<u32>,

    /// The kernel time at which the task was last polled, or `None` if it
    /// hasn't been yet. Compare it with `wake_at` and the current time: a
    /// task that hasn't been polled in a long time, with no deadline coming
    /// up, is waiting on a notification or a `Watch`.
    pub(crate) last_poll: Cell<Option<u64>>,
}

impl TaskHeader {
    const fn new() -> Self {
        Self {
            name: Cell::new(None),
            index: Cell::new(0),
            spawned: Cell::new(false),
            poll_fn: Cell::new(None),
            future: Cell::new(core::ptr::null_mut()),
            ready: Cell::new(false),
            next: Cell::new(None),
            wake_at: Cell::new(None),
            notif_mask: Cell::new(0),
            notif_pending: Cell::new(0),
            last_poll: Cell::new(None),
        }
    }

    /// Requests that the task be woken no later than `deadline`.
    pub(crate) fn schedule_wake(&self, deadline: u64) {
        match self.wake_at.get() {
            Some(cur) if cur <= deadline => {}
            _ => self.wake_at.set(Some(deadline)),
        }
    }

    /// Forgets everything this task was waiting on, ahead of a poll that
    /// will re-register it.
    pub(crate) fn clear_interest(&self) {
        self.wake_at.set(None);
        self.notif_mask.set(0);
    }
}

#[repr(C, align(8))]
struct FutureBuf<const N: usize>([MaybeUninit<u8>; N]);

/// Statically-allocated storage for one async task whose future fits in `N`
/// bytes.
///
/// You normally don't use this directly; the [`#[task]`](crate::task) macro
/// declares one sized for your `async fn`.
///
/// Read by `humility async`, which finds `header` and `future` by name.
pub struct TaskStorage<const N: usize> {
    header: TaskHeader,
    future: UnsafeCell<FutureBuf<N>>,
}

// Safety: Hubris tasks are single-threaded with no user-level interrupt
// handlers, so a `TaskStorage` can never actually be accessed concurrently.
unsafe impl<const N: usize> Sync for TaskStorage<N> {}

impl<const N: usize> TaskStorage<N> {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        Self {
            header: TaskHeader::new(),
            future: UnsafeCell::new(FutureBuf([MaybeUninit::uninit(); N])),
        }
    }

    /// Moves `future` into this storage and returns a token that can be
    /// passed to [`Executor::spawn`](crate::Executor::spawn).
    ///
    /// `name` should be the name of the task's `async fn`. It's only used
    /// for debugging.
    ///
    /// # Panics
    ///
    /// If this storage has already been used to spawn a task.
    pub fn spawn<F>(&'static self, name: &'static str, future: F) -> SpawnToken
    where
        F: Future<Output = ()> + 'static,
    {
        const {
            assert!(core::mem::size_of::<F>() <= N);
            assert!(core::mem::align_of::<F>() <= MAX_ALIGN);
        }

        if self.header.spawned.replace(true) {
            panic!("async task spawned twice");
        }
        self.header.name.set(Some(name));

        let ptr = self.future.get().cast::<F>();
        // Safety: the buffer is large and aligned enough for `F` (checked
        // above), and the `spawned` flag guarantees nothing else has a
        // reference into it.
        unsafe { ptr.write(future) };

        self.header.future.set(ptr.cast());
        self.header.poll_fn.set(Some(poll_task::<F>));
        self.header.ready.set(true);

        SpawnToken {
            header: &self.header,
        }
    }
}

/// Statically-allocated storage for up to `POOL` async tasks running the same
/// `async fn`, each of whose futures fits in `N` bytes.
///
/// You normally don't use this directly; the [`#[task]`](crate::task) macro
/// declares one sized for your `async fn`, with `POOL` set by its `pool_size`
/// argument (1 by default).
///
/// Read by `humility async`, which finds `tasks` by name.
pub struct TaskPool<const N: usize, const POOL: usize> {
    tasks: [TaskStorage<N>; POOL],
}

impl<const N: usize, const POOL: usize> TaskPool<N, POOL> {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        const { assert!(POOL > 0, "pool_size must be at least 1") };
        Self {
            tasks: [const { TaskStorage::new() }; POOL],
        }
    }

    /// Moves `future` into the first storage in the pool that hasn't been
    /// used yet, and returns a token that can be passed to
    /// [`Executor::spawn`](crate::Executor::spawn).
    ///
    /// Storage isn't reused once its task completes, so a pool spawns at
    /// most `POOL` tasks over the life of the program.
    ///
    /// `name` should be the name of the task's `async fn`. It's only used
    /// for debugging.
    ///
    /// # Panics
    ///
    /// If all `POOL` storages have already been used to spawn a task.
    pub fn spawn<F>(&'static self, name: &'static str, future: F) -> SpawnToken
    where
        F: Future<Output = ()> + 'static,
    {
        match self.tasks.iter().find(|t| !t.header.spawned.get()) {
            Some(storage) => storage.spawn(name, future),
            None => panic!("async task spawned more times than its pool_size"),
        }
    }
}

/// Polls a task's future, dropping it in place once it completes.
///
/// # Safety
///
/// `header.future` must point to a live, pinned `F`.
unsafe fn poll_task<F: Future<Output = ()>>(
    header: &'static TaskHeader,
    cx: &mut Context<'_>,
) -> Poll<()> {
    let fut = header.future.get().cast::<F>();
    // Safety: the future lives in a `static`, so it never moves.
    let r = unsafe { Pin::new_unchecked(&mut *fut) }.poll(cx);
    if r.is_ready() {
        // Safety: the executor never polls this task again once it has
        // returned `Ready`.
        unsafe { core::ptr::drop_in_place(fut) };
    }
    r
}

/// A spawned-but-not-yet-running async task, to be handed to
/// [`Executor::spawn`](crate::Executor::spawn).
#[must_use = "async tasks do nothing unless passed to `Executor::spawn`"]
pub struct SpawnToken {
    pub(crate) header: &'static TaskHeader,
}

/// Helper trait used by [`#[task]`](crate::task) to name the future type
/// returned by an `async fn` with arguments `Args`.
pub trait TaskFn<Args> {
    type Fut: Future<Output = ()>;
}

macro_rules! impl_task_fn {
    ($($arg:ident),*) => {
        impl<F, Fut, $($arg),*> TaskFn<($($arg,)*)> for F
        where
            F: Fn($($arg),*) -> Fut,
            Fut: Future<Output = ()>,
        {
            type Fut = Fut;
        }
    };
}

impl_task_fn!();
impl_task_fn!(A);
impl_task_fn!(A, B);
impl_task_fn!(A, B, C);
impl_task_fn!(A, B, C, D);

/// Returns the size of the future produced by `f`. Used by
/// [`#[task]`](crate::task) to size a task's static storage.
#[doc(hidden)]
pub const fn __future_size<F: TaskFn<Args>, Args>(_f: &F) -> usize {
    core::mem::size_of::<F::Fut>()
}
