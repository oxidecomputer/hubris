// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The client side of IPC.
//!
//! There are two kinds of clients here: [`IpcClient`] and [`IpcGatewayIo`].
//!
//! Tasks use [`IpcClient`] to call servers over IPC.
//!
//! Gateways forward requests from outside the image, with an [`IpcGatewayIo`]
//! in a `ProxyLink`.
//!
//! The messages are the same, but gateways check responses more carefully, and
//! don't panic on malformed/invalid responses.

use core::{convert::Infallible, marker::PhantomData};

use temperance::{
    ClientError,
    io::{
        Storage,
        client::{Backend, ClientIoError, ClientPolicy, Io},
    },
    wire::{HEADER_LEN, Header, Operation, WireError},
};
use userlib::{
    Lease, TaskId, extract_new_generation, sys_refresh_task_id, sys_send,
};

use crate::{
    FLAG_RESP_LEASED, FLAG_RQST_LEASED, LEASE_THRESHOLD, LEASES, REPLY_OK,
    RESP_LEN_SIZE, operation,
};

/// The server restarted, either during the call or since the previous one.
/// The call may or may not have done anything, and the server has lost any
/// state from before. The next call goes to the new instance.
#[derive(Copy, Clone, Debug, PartialEq)]
pub struct ServerDeath;

/// What an [`IpcClient`] does if the server restarts.
///
/// This is either [`Retry`] (retry automatically on server death) or [`Once`]
/// (return an error to the caller).
pub trait OnServerDeath {
    /// The error type of the client's calls.
    type Error;

    /// Returns the error to fail the call with, or `None` to send the request
    /// again.
    fn error() -> Option<Self::Error>;
}

/// Sends the request again, so calls can't fail. Only use this for calls that
/// are idempotent.
pub struct Retry;

impl OnServerDeath for Retry {
    type Error = Infallible;

    #[inline]
    fn error() -> Option<Infallible> {
        None
    }
}

/// Only sends the request once, so calls can fail with [`ServerDeath`].
pub struct Once;

impl OnServerDeath for Once {
    type Error = ServerDeath;

    #[inline]
    fn error() -> Option<ServerDeath> {
        Some(ServerDeath)
    }
}

/// A client for calling one server in the same image. To make a call, use the
/// methods of the interface's generated `Client` trait.
///
/// There are two constructors, which choose what calls do if the server
/// restarts:
///
/// - [`IpcClient::new_retry`] makes a client that sends the request again, so
///   calls can't fail. Use [`IpcClient::once`] for any calls that aren't
///   idempotent.
/// - [`IpcClient::new_once`] makes a client that only sends the request once, so
///   calls can fail with [`ServerDeath`]. Use [`IpcClient::retry`] for any calls
///   that are idempotent.
///
/// Calls panic if the client and the server disagree about the interface, like
/// an Idol client's do. A gateway can't use this, because then a bad request
/// from outside the image could make it panic. For gateways, use
/// [`IpcGatewayIo`] instead.
pub struct IpcClient<S, D> {
    io: IpcCallIo,
    storage: S,
    on_death: PhantomData<D>,
}

impl<S: Storage> IpcClient<S, Retry> {
    /// Returns a client of the task `server`, which sends requests again if
    /// the server restarts.
    ///
    /// `storage` has to fit the largest request and response of the methods
    /// that get called, and is usually made by `temperance::autobuffer!`. It
    /// can also be a `&mut` reference, such as to buffers in a `static`.
    pub fn new_retry(server: TaskId, storage: S) -> Self {
        Self::with_mode(server, storage)
    }
}

impl<S: Storage> IpcClient<S, Once> {
    /// Returns a client of the task `server`, which only sends each request
    /// once.
    ///
    /// `storage` is the same as for [`IpcClient::new_retry`].
    pub fn new_once(server: TaskId, storage: S) -> Self {
        Self::with_mode(server, storage)
    }
}

impl<S: Storage, D: OnServerDeath> IpcClient<S, D> {
    fn with_mode(server: TaskId, storage: S) -> Self {
        Self {
            io: IpcCallIo {
                server,
                // This is set before each call, by `Backend::parts`.
                retry: false,
            },
            storage,
            on_death: PhantomData,
        }
    }

    /// Borrows this client to make a call that's only sent once.
    #[inline]
    pub fn once(&mut self) -> IpcClientRef<'_, S, Once> {
        self.borrow_with_mode()
    }

    /// Borrows this client to make a call that's sent again if the server
    /// restarts.
    #[inline]
    pub fn retry(&mut self) -> IpcClientRef<'_, S, Retry> {
        self.borrow_with_mode()
    }

    #[inline]
    fn borrow_with_mode<M>(&mut self) -> IpcClientRef<'_, S, M> {
        IpcClientRef {
            io: &mut self.io,
            storage: &mut self.storage,
            on_death: PhantomData,
        }
    }
}

impl<S: Storage, D: OnServerDeath> Backend for IpcClient<S, D> {
    type Storage = S;
    type Io = IpcCallIo;
    type Policy = PanicOnMismatch<D>;

    // Sequence numbers match replies to requests. The kernel already does that
    // for us, so they can all be the same.
    #[inline]
    fn next_sequence_number(&mut self) -> u16 {
        0
    }

    // Every call uses this to get its `Io`. The previous call may have used
    // `once` or `retry`, so this is where we set the mode for this one.
    #[inline]
    fn parts(&mut self) -> (&mut S, &mut IpcCallIo) {
        self.io.retry = D::error().is_none();
        (&mut self.storage, &mut self.io)
    }
}

/// An [`IpcClient`] that's borrowed to make a call with a different `D`. See
/// [`IpcClient::once`] and [`IpcClient::retry`].
pub struct IpcClientRef<'a, S, D> {
    io: &'a mut IpcCallIo,
    storage: &'a mut S,
    on_death: PhantomData<D>,
}

// This is the same as the impl for `IpcClient`.
impl<S: Storage, D: OnServerDeath> Backend for IpcClientRef<'_, S, D> {
    type Storage = S;
    type Io = IpcCallIo;
    type Policy = PanicOnMismatch<D>;

    #[inline]
    fn next_sequence_number(&mut self) -> u16 {
        0
    }

    #[inline]
    fn parts(&mut self) -> (&mut S, &mut IpcCallIo) {
        self.io.retry = D::error().is_none();
        (self.storage, self.io)
    }
}

/// The [`ClientPolicy`] of an [`IpcClient`]. It returns an error if the server
/// restarted and `D` doesn't retry, and panics for anything else.
pub struct PanicOnMismatch<D>(PhantomData<D>);

impl<D: OnServerDeath> ClientPolicy<ServerDeath> for PanicOnMismatch<D> {
    type Error = D::Error;

    #[inline]
    fn convert_error(err: ClientIoError<ServerDeath>) -> D::Error {
        // If `D` retries, then `IpcCallIo` never returns `ServerDeath`, so any
        // error is a mismatch. Checking this first saves a lot of flash: the
        // compiler can see that every error panics, whatever it is.
        let Some(server_death) = D::error() else {
            panic!("bad temperance IPC")
        };
        match err {
            ClientIoError::Io(ServerDeath) => server_death,
            _ => panic!("bad temperance IPC"),
        }
    }

    // We don't check the version, sequence number or key. The kernel makes sure
    // that this is the reply to our request, and the server has already checked
    // the request's header.
    //
    // Our servers send errors as reply codes instead of frames. But a gateway
    // passes on the frames that it gets from other servers, and those can be
    // error responses, so we do have to check the operation.
    #[inline]
    fn check_response(_: &Header, frame: &[u8]) -> Result<(), ClientError> {
        // The operation is the header's second byte.
        match frame.get(1) {
            Some(&op) if op == Operation::Response.to_u8() => Ok(()),
            _ => panic!("bad temperance IPC"),
        }
    }
}

/// The transport of an [`IpcClient`].
pub struct IpcCallIo {
    server: TaskId,
    retry: bool,
}

// Without this, the compiler suggests `IpcCallIo` when a `ProxyLink` has the
// wrong type of `Io`.
#[diagnostic::do_not_recommend]
impl Io for IpcCallIo {
    type Error = ServerDeath;

    fn send_then_receive_raw_frames(
        &mut self,
        outgoing: &[u8],
        incoming: &mut [u8],
        max_resp_frame: Option<usize>,
    ) -> Result<usize, ServerDeath> {
        loop {
            match exchange(&mut self.server, outgoing, incoming, max_resp_frame)
            {
                Ok(len) => return Ok(len),
                // `exchange` has updated the server's ID, so this sends the
                // request to the new instance.
                Err(IpcClientError::ServerDied) if self.retry => {}
                Err(IpcClientError::ServerDied) => return Err(ServerDeath),
                Err(_) => panic!("bad temperance IPC"),
            }
        }
    }

    #[inline]
    fn receive_raw_frame(
        &mut self,
        _incoming: &mut [u8],
        _max_resp_frame: Option<usize>,
    ) -> Result<Option<usize>, ServerDeath> {
        Ok(None)
    }
}

/// Why a call failed, when there's no response to decode.
#[derive(Copy, Clone, Debug, PartialEq)]
pub enum IpcClientError {
    /// The server restarted during the call, so it may or may not have done
    /// what was asked. The next call goes to the new instance.
    ServerDied,
    /// The server replied with this code instead of a response.
    Rejected(u32),
    /// The length of the response doesn't fit the buffer, or the server didn't
    /// send the length of a leased response correctly.
    BadReplyLength,
}

/// Sends request frames to one server, and receives its response frames. This
/// is for a gateway's `ProxyLink`.
///
/// If the server rejects a request, this returns an error response, which the
/// gateway can pass on to whoever sent the request.
pub struct IpcGatewayIo {
    server: TaskId,
}

impl IpcGatewayIo {
    /// Returns a transport for the task `server`.
    pub fn new(server: TaskId) -> Self {
        Self { server }
    }
}

impl Io for IpcGatewayIo {
    type Error = IpcClientError;

    fn send_then_receive_raw_frames(
        &mut self,
        outgoing: &[u8],
        incoming: &mut [u8],
        max_resp_frame: Option<usize>,
    ) -> Result<usize, Self::Error> {
        // The server may have restarted since the last call. That shouldn't
        // make this one fail, so get its current ID first.
        self.server = sys_refresh_task_id(self.server);
        match exchange(&mut self.server, outgoing, incoming, max_resp_frame) {
            Err(IpcClientError::Rejected(code)) => {
                write_error_frame(code, outgoing, incoming)
                    .ok_or(IpcClientError::Rejected(code))
            }
            result => result,
        }
    }

    fn receive_raw_frame(
        &mut self,
        _incoming: &mut [u8],
        _max_resp_frame: Option<usize>,
    ) -> Result<Option<usize>, Self::Error> {
        // A reply always arrives within its own `sys_send`, so there is never a
        // late reply to an earlier request to receive.
        Ok(None)
    }
}

/// Sends the frame `outgoing` to `server`, and receives the response into
/// `incoming`. Returns the response's length.
///
/// If the server has restarted, this updates `server` to its new ID, and
/// returns [`IpcClientError::ServerDied`]. `max_resp_frame` is the length of
/// the longest response that the method can return.
fn exchange(
    server: &mut TaskId,
    outgoing: &[u8],
    incoming: &mut [u8],
    max_resp_frame: Option<usize>,
) -> Result<usize, IpcClientError> {
    // `incoming` may be sized for a method with a larger response than this
    // one. Only use as much of it as this method needs, so that we don't
    // lease it for a response that fits inline.
    let max_resp_len =
        max_resp_frame.map_or(incoming.len(), |l| l.min(incoming.len()));
    let incoming = &mut incoming[..max_resp_len];

    let mut flags = 0;
    let mut leases = [Lease::read_only(&[]), Lease::read_only(&[])];
    let mut lease_count = 0;

    // If the request is leased, then the message is empty.
    let mut message = outgoing;
    if LEASES && outgoing.len() > LEASE_THRESHOLD {
        flags |= FLAG_RQST_LEASED;
        leases[lease_count] = Lease::read_only(outgoing);
        lease_count += 1;
        message = &[];
    }

    // If the response is leased, then the reply is only its length.
    let mut leased_resp_len = [0u8; RESP_LEN_SIZE];
    let resp_leased = LEASES && incoming.len() > LEASE_THRESHOLD;
    let reply = if resp_leased {
        flags |= FLAG_RESP_LEASED;
        leases[lease_count] = Lease::write_only(incoming);
        lease_count += 1;
        &mut leased_resp_len[..]
    } else {
        incoming
    };

    // There's only one `sys_send`, because having one for each combination
    // of leases takes a lot more flash. Checking `LEASES` here lets the
    // compiler remove the lease table if it's not needed.
    let leases = if LEASES { &leases[..lease_count] } else { &[] };
    let (code, reply_len) =
        sys_send(*server, operation(flags), message, reply, leases);

    if code != REPLY_OK {
        if let Some(g) = extract_new_generation(code) {
            *server = TaskId::for_index_and_gen(server.index(), g);
            return Err(IpcClientError::ServerDied);
        }
        return Err(IpcClientError::Rejected(code));
    }

    let resp_len = if resp_leased {
        if reply_len != RESP_LEN_SIZE {
            return Err(IpcClientError::BadReplyLength);
        }
        u32::from_le_bytes(leased_resp_len) as usize
    } else {
        reply_len
    };
    if resp_len > max_resp_len {
        return Err(IpcClientError::BadReplyLength);
    }
    Ok(resp_len)
}

/// Writes the frame that a `temperance` server would have replied to the
/// request `rqst` with, and returns its length.
fn write_error_frame(code: u32, rqst: &[u8], out: &mut [u8]) -> Option<usize> {
    let code = u8::try_from(code).ok()?;
    let (rqst, _) = Header::read_from(rqst).ok()?;
    let hedr = Header {
        op: Operation::ErrorResponse,
        key: WireError::KEY,
        ..rqst
    };
    let body = hedr.write_to(out).ok()?;
    // The body is a `WireError`, which is encoded as one byte.
    *body.first_mut()? = code;
    Some(HEADER_LEN + 1)
}
