// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Serves the interfaces in `task-temperance-demo-api` over IPC. It also uses a
//! timer, to show notifications being handled alongside requests.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

use static_cell::ClaimOnceCell;
use task_temperance_demo_api::{
    AddError, AddRequest, BULK_MAX_LEN, CHECKSUM_MAX_LEN, FillRequest,
    MaxLenByteSlice, all_rpcs, demo, demo_bulk, demo_upload,
};
use temperance::{Request, autobuffer};
use temperance_ipc::{IpcBackend, IpcServer, Sender};
use userlib::{sys_get_timer, sys_set_timer};

// Logging only for `host-run` cases
macro_rules! log {
    ($($arg:tt)*) => {
        #[cfg(not(target_os = "none"))]
        eprintln!("demo-server: {}", format_args!($($arg)*));
        #[cfg(target_os = "none")]
        let _ = format_args!($($arg)*);
    };
}

autobuffer!(ServerBufs, all_rpcs);

temperance_ipc::expose_interface!(all_rpcs);

static BUFS: ClaimOnceCell<ServerBufs> = ClaimOnceCell::new(ServerBufs::new());

const TIMER_INTERVAL: u64 = 500;

static SCRATCH: ClaimOnceCell<[u8; BULK_MAX_LEN]> =
    ClaimOnceCell::new([0; BULK_MAX_LEN]);

struct ServerImpl {
    total: u64,
    served: u32,
    scratch: &'static mut [u8; BULK_MAX_LEN],
}

/// Helper function to go from `&[u8]` -> `MaxLenByteSlice`, used to bound max
/// response lengths.
///
/// TODO(AJM): I should probably make a lot of these helpers part of
/// `MaxLenByteSlice`, not in user libraries.
fn bulk(bytes: &[u8]) -> MaxLenByteSlice<'_, BULK_MAX_LEN> {
    let len = bytes.len().min(BULK_MAX_LEN);
    MaxLenByteSlice::try_from(&bytes[..len]).unwrap()
}

/// Operations that have potentially large requests but always small responses.
impl<M> demo_upload::Server<M> for ServerImpl {
    fn sum<'rqst>(
        &mut self,
        rqst: Request<'_, MaxLenByteSlice<'rqst, BULK_MAX_LEN>, M>,
    ) -> u32 {
        self.served += 1;
        rqst.body
            .iter()
            .fold(0u32, |acc, &b| acc.wrapping_add(u32::from(b)))
    }
}

/// Operations that can have large requests/responses
impl<M> demo_bulk::Server<M> for ServerImpl {
    /// Takes a small request, which is sent inline, and can return a large
    /// response. So the response is always leased, even if it's short.
    fn fill<'rqst, 'resp>(
        &'resp mut self,
        rqst: Request<'_, FillRequest, M>,
    ) -> MaxLenByteSlice<'resp, BULK_MAX_LEN> {
        self.served += 1;
        let len = usize::from(rqst.body.len).min(BULK_MAX_LEN);
        self.scratch[..len].fill(rqst.body.byte);
        bulk(&self.scratch[..len])
    }

    /// Both the request and the response can be large. The request is only
    /// leased if it doesn't fit inline, but the response always is.
    fn echo<'rqst, 'resp>(
        &'resp mut self,
        rqst: Request<'_, MaxLenByteSlice<'rqst, BULK_MAX_LEN>, M>,
    ) -> MaxLenByteSlice<'resp, BULK_MAX_LEN> {
        self.served += 1;
        let len = rqst.body.len().min(BULK_MAX_LEN);
        self.scratch[..len].copy_from_slice(&rqst.body[..len]);
        bulk(&self.scratch[..len])
    }
}

// Generally "normal" functionality.
impl demo::Server<Sender> for ServerImpl {
    fn add<'rqst>(
        &mut self,
        rqst: Request<'_, AddRequest, Sender>,
    ) -> Result<u32, AddError> {
        self.served += 1;
        let AddRequest { a, b } = *rqst.body;
        a.checked_add(b).ok_or(AddError::Overflow)
    }

    fn bump<'rqst>(&mut self, rqst: Request<'_, u32, Sender>) -> u64 {
        self.served += 1;
        self.total += u64::from(*rqst.body);
        self.total
    }

    fn checksum<'rqst>(
        &mut self,
        rqst: Request<'_, MaxLenByteSlice<'rqst, CHECKSUM_MAX_LEN>, Sender>,
    ) -> u32 {
        self.served += 1;
        rqst.body
            .iter()
            .fold(0u32, |acc, &b| acc.rotate_left(5) ^ u32::from(b))
    }

    fn sender(&mut self, rqst: Request<'_, (), Sender>) -> u16 {
        self.served += 1;
        let Sender(task) = *rqst.meta;
        task.index() as u16
    }
}

#[cfg_attr(target_os = "none", unsafe(export_name = "main"))]
fn main() -> ! {
    let mut server = ServerImpl {
        total: 0,
        served: 0,
        scratch: SCRATCH.claim(),
    };
    let mut backend = IpcBackend::new(
        IpcServer::new(notifications::TIMER_MASK),
        BUFS.claim(),
    );

    log!("started");
    sys_set_timer(
        Some(sys_get_timer().now + TIMER_INTERVAL),
        notifications::TIMER_MASK,
    );

    backend.serve_forever(
        &mut server,
        all_rpcs::Server::dispatch_one,
        |s, bits| {
            if bits.has_timer_fired(notifications::TIMER_MASK) {
                log!("served {} requests", s.served);
                sys_set_timer(
                    Some(sys_get_timer().now + TIMER_INTERVAL),
                    notifications::TIMER_MASK,
                );
            }
        },
    )
}

include!(concat!(env!("OUT_DIR"), "/notifications.rs"));
