// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The server side of IPC.
//!
//! If a client doesn't follow the transport's rules, such as by sending the
//! wrong leases, the server faults it. If the client follows the rules, but
//! sends a request that the server can't serve, the server replies with a
//! response code instead (see the [crate docs](crate)).

use ringbuf::{ringbuf, ringbuf_entry};
use temperance::{
    RequestRaw, ServerError,
    io::{Storage, StorageView, server::FromMeta},
    wire::{HeaderError, Operation, WireError},
};
use userlib::{
    BorrowInfo, DEFECT, LeaseAttributes, NotificationBits, RecvMessage,
    ReplyFaultReason, TaskId, sys_borrow_info, sys_borrow_read,
    sys_borrow_write, sys_recv_open, sys_reply, sys_reply_fault,
};

use crate::{
    FLAG_RESP_LEASED, FLAG_RQST_LEASED, LEASE_THRESHOLD, LEASES, REPLY_OK,
    RESP_LEN_SIZE, decode_operation,
};

#[derive(Copy, Clone, Debug, PartialEq)]
enum Trace {
    None,
    /// We replied with this [`WireError`]'s code.
    Rejected(u8),
    /// The client was gone before we could reply.
    ClientDied,
    /// The client broke the IPC protocol, so we faulted it.
    Faulted(Fault),
}

ringbuf!(Trace, 4, Trace::None);

#[derive(Copy, Clone, Debug, PartialEq)]
enum Fault {
    UndefinedOperation,
    BadMessageSize,
    BadLeases,
    ReplyBufferTooSmall,
}

/// Metadata needed to reply to a request.
struct IpcMeta {
    sender: TaskId,
    response_capacity: usize,
    response_lease: Option<usize>,
}

/// The task that sent a request.
///
/// A server that needs this implements its interface's `Server<Sender>` trait,
/// and gets it as `rqst.meta`. For a request that came through a gateway, this
/// is the TaskId of the gateway.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct Sender(pub TaskId);

impl FromMeta<TaskId> for Sender {
    #[inline]
    fn from_meta(id: &TaskId) -> Self {
        Self(*id)
    }
}

/// Receives requests and notifications, and sends replies.
pub struct IpcServer {
    notification_mask: u32,
}

/// Why we couldn't receive a request or send a response.
enum TransportError {
    Fault(Fault),
    ClientDied,
}

impl From<Fault> for TransportError {
    fn from(f: Fault) -> Self {
        Self::Fault(f)
    }
}

impl IpcServer {
    /// Makes a server that's also woken by the notifications in
    /// `notification_mask`.
    pub fn new(notification_mask: u32) -> Self {
        Self { notification_mask }
    }
}

fn fault(sender: TaskId, reason: Fault) {
    ringbuf_entry!(Trace::Faulted(reason));
    let reason = match reason {
        Fault::UndefinedOperation => ReplyFaultReason::UndefinedOperation,
        Fault::BadMessageSize => ReplyFaultReason::BadMessageSize,
        Fault::BadLeases => ReplyFaultReason::BadLeases,
        Fault::ReplyBufferTooSmall => ReplyFaultReason::ReplyBufferTooSmall,
    };
    sys_reply_fault(sender, reason);
}

// Leases are always in a fixed order: 0/1 request lease, and then 0/1 response
// lease. We use the opcode to map the lease index as appropriate.
fn accept(
    msg: &RecvMessage,
    incoming: &mut [u8],
) -> Result<(IpcMeta, usize), TransportError> {
    let flags =
        decode_operation(msg.operation).ok_or(Fault::UndefinedOperation)?;
    let rqst_leased = LEASES && flags & FLAG_RQST_LEASED != 0;
    let resp_leased = LEASES && flags & FLAG_RESP_LEASED != 0;

    let lease_count = usize::from(rqst_leased) + usize::from(resp_leased);
    if msg.lease_count != lease_count {
        return Err(Fault::BadLeases.into());
    }

    let len = if rqst_leased {
        if msg.message_len != 0 {
            return Err(Fault::BadMessageSize.into());
        }
        let info = borrow_info(msg.sender, 0, LeaseAttributes::READ)?;
        let dest = incoming.get_mut(..info.len).ok_or(Fault::BadMessageSize)?;
        let (rc, n) = sys_borrow_read(msg.sender, 0, 0, dest);
        check_borrow(rc, n, info.len)?;
        info.len
    } else {
        if msg.message_len > incoming.len() {
            return Err(Fault::BadMessageSize.into());
        }
        msg.message_len
    };

    let (response_capacity, response_lease) = if resp_leased {
        let idx = usize::from(rqst_leased);
        let info = borrow_info(msg.sender, idx, LeaseAttributes::WRITE)?;
        if msg.response_capacity < RESP_LEN_SIZE {
            return Err(Fault::ReplyBufferTooSmall.into());
        }
        (info.len, Some(idx))
    } else {
        (msg.response_capacity, None)
    };

    let meta = IpcMeta {
        sender: msg.sender,
        response_capacity,
        response_lease,
    };
    Ok((meta, len))
}

fn reply(meta: IpcMeta, raw: &[u8]) {
    if raw.len() > meta.response_capacity {
        fault(meta.sender, Fault::ReplyBufferTooSmall);
        return;
    }
    // Without the `leases` feature, `response_lease` is always `None`, but the
    // optimizer may not see that. Checking against a constant makes this
    // removal much more reliable.
    match meta.response_lease {
        Some(idx) if LEASES => {
            let (rc, n) = sys_borrow_write(meta.sender, idx, 0, raw);
            match check_borrow(rc, n, raw.len()) {
                Ok(()) => {
                    let len = raw.len() as u32;
                    sys_reply(meta.sender, REPLY_OK, &len.to_le_bytes());
                }
                Err(TransportError::ClientDied) => {
                    ringbuf_entry!(Trace::ClientDied)
                }
                Err(TransportError::Fault(f)) => fault(meta.sender, f),
            }
        }
        _ => sys_reply(meta.sender, REPLY_OK, raw),
    }
}

fn borrow_info(
    sender: TaskId,
    idx: usize,
    needs: LeaseAttributes,
) -> Result<BorrowInfo, TransportError> {
    // We've already checked that the client sent this many leases, so the
    // kernel only fails this if the client is no longer waiting for our reply,
    // or was faulted for having a bad lease table. Either way: there's nobody
    // to reply to.
    let info =
        sys_borrow_info(sender, idx).ok_or(TransportError::ClientDied)?;
    if !info.attributes.contains(needs) {
        return Err(Fault::BadLeases.into());
    }
    Ok(info)
}

fn check_borrow(
    rc: u32,
    n: usize,
    expected: usize,
) -> Result<(), TransportError> {
    // We've checked the lease's attributes, so `DEFECT` can only mean that the
    // client stopped waiting for our reply, or that the kernel faulted it
    // because it can't access the memory it leased us.
    if rc == DEFECT {
        return Err(TransportError::ClientDied);
    }
    if rc != 0 || n != expected {
        return Err(Fault::BadLeases.into());
    }
    Ok(())
}

/// An [`IpcServer`] and the buffers that it uses.
///
/// Unlike `temperance_net::NetBackend`, this doesn't implement `temperance`'s
/// `Backend` trait. That's only needed for `serve_one`, which
/// [`IpcBackend::serve_forever`] doesn't use.
pub struct IpcBackend<S: 'static> {
    io: IpcServer,
    storage: &'static mut S,
}

impl<S: Storage> IpcBackend<S> {
    /// Makes a backend with `storage` for its buffers, which has to fit the
    /// largest request and response of the interface, typically made by
    /// `temperance::autobuffer!`.
    ///
    /// # Panics
    ///
    /// If the buffers are larger than [`LEASE_THRESHOLD`], but the `leases`
    /// feature is off.
    pub fn new(io: IpcServer, storage: &'static mut S) -> Self {
        // Buffers this large mean that the interface has messages that may need
        // a lease. We'd fault any client that sent one, so it's better to find
        // out when the server starts.
        if !LEASES {
            let StorageView { rqst_buf, resp_buf } = storage.buffers();
            assert!(
                rqst_buf.len() <= LEASE_THRESHOLD
                    && resp_buf.len() <= LEASE_THRESHOLD,
                "temperance-ipc: buffers over LEASE_THRESHOLD need `leases`",
            );
        }
        Self { io, storage }
    }

    /// Serves incoming requests.
    ///
    /// On receiving a message, `dispatch` is called. This should be the
    /// `dispatch_one` of the interface's `Server` trait.
    ///
    /// On receiving a notification, `on_notification` is called.
    ///
    /// We are re-implementing temperance's `serve_one` here, to allow for IPC
    /// specific behaviors that net us a lot of code size savings.
    #[inline(always)]
    pub fn serve_forever<T, M, F, N>(
        &mut self,
        server: &mut T,
        mut dispatch: F,
        mut on_notification: N,
    ) -> !
    where
        M: FromMeta<TaskId>,
        F: for<'out> FnMut(
            &mut T,
            &mut RequestRaw<'_, M>,
            &'out mut [u8],
        ) -> Result<&'out [u8], ServerError>,
        N: FnMut(&mut T, NotificationBits),
    {
        let Self { io, storage } = self;
        let StorageView { rqst_buf, resp_buf } = storage.buffers();
        loop {
            let msg = sys_recv_open(rqst_buf, io.notification_mask);
            if msg.sender == TaskId::KERNEL {
                on_notification(server, NotificationBits::new(msg.operation));
                continue;
            }

            // Every request that we receive has to get exactly one reply, or
            // fault, as the client is blocked until then. The only exception
            // is a client that's already gone.
            let (meta, len) = match accept(&msg, rqst_buf) {
                Ok(accepted) => accepted,
                Err(TransportError::Fault(f)) => {
                    fault(msg.sender, f);
                    continue;
                }
                Err(TransportError::ClientDied) => {
                    ringbuf_entry!(Trace::ClientDied);
                    continue;
                }
            };

            // `accept` has already checked that `len` fits in the buffer.
            let frame = rqst_buf.get_mut(..len).unwrap_or_default();
            let rqst_meta = M::from_meta(&msg.sender);
            let result = match RequestRaw::with_meta(frame, rqst_meta) {
                // `dispatch_one` leaves this check to its caller.
                Ok(rqst) if rqst.hedr().op != Operation::Request => {
                    Err(ServerError::RequestWrongOperation)
                }
                Ok(mut rqst) => dispatch(server, &mut rqst, resp_buf),
                Err(HeaderError::UnsupportedVersion(_)) => {
                    Err(ServerError::RequestVersionMismatch)
                }
                Err(e) => Err(ServerError::RequestHeaderDeserialize(e)),
            };
            match result {
                Ok(resp) => reply(meta, resp),
                Err(e) => {
                    let WireError(code) = WireError::from(&e);
                    ringbuf_entry!(Trace::Rejected(code));
                    sys_reply(meta.sender, code.into(), &[]);
                }
            }
        }
    }
}
