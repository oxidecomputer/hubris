// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! The interfaces between `task-temperance-demo-client` and
//! `task-temperance-demo-server`, which exercise `temperance-ipc`.

#![no_std]

use postcard_schema::Schema;
pub use postcard_schema::max_len::MaxLenByteSlice;
use serde::{Deserialize, Serialize};
use temperance::{compose_interfaces, interface};

/// The numbers for `demo/add` to add together.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, Schema)]
pub struct AddRequest {
    pub a: u32,
    pub b: u32,
}

/// Why `demo/add` failed.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, Schema)]
pub enum AddError {
    /// The sum doesn't fit in a `u32`.
    Overflow,
}

/// The most bytes that `demo/checksum` accepts. Small enough that its requests
/// are always inline.
pub const CHECKSUM_MAX_LEN: usize = 32;

/// The most bytes in the messages of [`demo_upload`] and [`demo_bulk`].
/// Large enough that they can need leases.
pub const BULK_MAX_LEN: usize = 512;

/// What `demo_bulk/fill` should respond with.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, Schema)]
pub struct FillRequest {
    /// The value to set every byte to.
    pub byte: u8,
    /// How many bytes, up to [`BULK_MAX_LEN`].
    pub len: u16,
}

interface! {
    /// Methods with small requests and responses, which are always inline.
    mod demo {
        /// Adds two numbers.
        fn add(AddRequest) -> Result<u32, AddError>;
        /// Adds to a running total, and returns the new total.
        fn bump(u32) -> u64;
        /// Returns a simple checksum of the bytes.
        fn checksum(MaxLenByteSlice<'rqst, CHECKSUM_MAX_LEN>) -> u32;
        /// Returns the index of the task that sent the request.
        fn sender(()) -> u16;
    }
}

interface! {
    /// Large requests with small responses.
    mod demo_upload {
        /// Returns the sum of the bytes, wrapping on overflow.
        fn sum(MaxLenByteSlice<'rqst, BULK_MAX_LEN>) -> u32;
    }
}

interface! {
    /// Large responses, with small or large requests.
    mod demo_bulk {
        /// Returns `len` copies of `byte`.
        fn fill(FillRequest) -> MaxLenByteSlice<'resp, BULK_MAX_LEN>;
        /// Returns the bytes it was sent.
        fn echo(MaxLenByteSlice<'rqst, BULK_MAX_LEN>)
            -> MaxLenByteSlice<'resp, BULK_MAX_LEN>;
    }
}

compose_interfaces! {
    mod: all_rpcs,
    interfaces: [
        crate::demo,
        crate::demo_upload,
        crate::demo_bulk,
    ]
}
