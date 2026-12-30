// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Calls every method of `task-temperance-demo-server`, both directly and
//! through `task-temperance-demo-gateway`, and panics if a response is wrong.
//! The messages are of different sizes, to cover each combination of inline
//! and leased requests and responses.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

use static_cell::ClaimOnceCell;
use task_temperance_demo_api::{
    AddError, AddRequest, FillRequest, MaxLenByteSlice, all_rpcs,
    demo::{self, Client as _},
    demo_bulk::Client as _,
    demo_upload::Client as _,
};
use temperance::{
    autobuffer,
    interface::Method,
    io::client::Io,
    wire::{HEADER_LEN, Header, Operation, WireError, WireVersion},
};
use temperance_ipc::{IpcClient, IpcClientError, IpcGatewayIo, Retry};
use userlib::{hl::sleep_for, task_slot};

task_slot!(SERVER, server);
task_slot!(GATEWAY, gateway);

// Logging only for `host-run` cases
macro_rules! log {
    ($($arg:tt)*) => {
        #[cfg(not(target_os = "none"))]
        eprintln!("demo-client: {}", format_args!($($arg)*));
        #[cfg(target_os = "none")]
        let _ = format_args!($($arg)*);
    };
}

autobuffer!(AllBufs, all_rpcs);

const SMALL_LEN: usize = 16;
const LARGE_LEN: usize = 400;

const PERIOD: u64 = 100;
const LOG_EVERY: u32 = 10;

//
// Silly helpers
//

fn checksum(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .fold(0u32, |acc, &b| acc.rotate_left(5) ^ u32::from(b))
}

static LARGE: ClaimOnceCell<[u8; LARGE_LEN]> =
    ClaimOnceCell::new([0; LARGE_LEN]);

fn fill_pattern(buf: &mut [u8], round: u32) {
    for (i, b) in buf.iter_mut().enumerate() {
        *b = (i as u32).wrapping_add(round) as u8;
    }
}

fn byte_sum(bytes: &[u8]) -> u32 {
    bytes
        .iter()
        .fold(0u32, |acc, &b| acc.wrapping_add(u32::from(b)))
}

//
// Test scenarios
//

/// Checks exercising (potentially) large requests with always-small responses.
fn upload_checks(
    client: &mut IpcClient<AllBufs, Retry>,
    large: &mut [u8; LARGE_LEN],
    round: u32,
) {
    // A small request is sent inline. The most data that fits is 242 bytes,
    // after the 12-byte header and the slice's 2-byte length.
    let mut small = [0u8; SMALL_LEN];
    fill_pattern(&mut small, round);
    let rqst = MaxLenByteSlice::try_from(&small).unwrap();
    let Ok(sum) = client.sum(&rqst);
    assert_eq!(sum.body, byte_sum(&small));

    // A large request is sent with a lease.
    fill_pattern(large, round);
    let rqst = MaxLenByteSlice::try_from(&*large).unwrap();
    let Ok(sum) = client.sum(&rqst);
    assert_eq!(sum.body, byte_sum(&large[..]));
}

/// Checks exercising large requests/responses
fn bulk_checks(
    client: &mut IpcClient<AllBufs, Retry>,
    large: &mut [u8; LARGE_LEN],
    round: u32,
) {
    // The response is leased, as `fill` can return more than fits inline.
    // That's decided by the most it can return, not by `len`.
    let byte = round as u8;
    let fill = FillRequest {
        byte,
        len: LARGE_LEN as u16,
    };
    let Ok(resp) = client.fill(&fill);
    assert_eq!(resp.body.len(), LARGE_LEN);
    assert!(resp.body.iter().all(|&b| b == byte));

    // With a small buffer, the request is inline. The response is still leased,
    // for the same reason as above.
    let mut small = [0u8; SMALL_LEN];
    fill_pattern(&mut small, round);
    let rqst = MaxLenByteSlice::try_from(&small).unwrap();
    let Ok(echo) = client.echo(&rqst);
    assert_eq!(&*echo.body, &small[..]);

    // Echo with a large buffer will use leases for both the request and the
    // response.
    fill_pattern(large, round);
    let rqst = MaxLenByteSlice::try_from(&*large).unwrap();
    let Ok(echo) = client.echo(&rqst);
    assert_eq!(&*echo.body, &large[..]);
}

/// Basic client API usage tests
fn demo_checks(
    client: &mut IpcClient<AllBufs, Retry>,
    round: u32,
    expected_total: &mut u64,
) {
    let Ok(sum) = client.add(&AddRequest { a: 2, b: round });
    assert_eq!(sum.body, Ok(2 + round));

    let rqst = AddRequest {
        a: u32::MAX,
        b: round,
    };
    let Ok(sum) = client.add(&rqst);
    assert_eq!(sum.body, Err(AddError::Overflow));

    // Not idempotent, so this is only sent once.
    let total = client.once().bump(&round).unwrap().body;
    *expected_total += u64::from(round);
    assert_eq!(total, *expected_total);

    let data = round.to_le_bytes();
    let rqst = MaxLenByteSlice::try_from(&data).unwrap();
    let Ok(resp) = client.checksum(&rqst);
    assert_eq!(resp.body, checksum(&data));
}

/// Checks that the server rejects malformed frames, which a debugger or a buggy
/// task could send. An `IpcClient` always sends valid frames, so this writes
/// them by hand.
fn malformed_frame_checks(io: &mut IpcGatewayIo) {
    // Makes a valid `demo/bump` request, calls `edit` to change it, sends it,
    // and checks the result. `edit` returns the length of the frame to send.
    let mut check = |edit: fn(&mut [u8; 32]) -> usize, expected| {
        let mut rqst = [0; 32];
        Header {
            version: WireVersion::CURRENT,
            op: Operation::Request,
            seqno: 0,
            key: <demo::methods::bump as Method>::KEY,
        }
        .write_to(&mut rqst)
        .unwrap();
        let len = edit(&mut rqst);

        let mut resp = [0; 32];
        let result = match io.send_then_receive_raw_frames(
            &rqst[..len],
            &mut resp,
            None,
        ) {
            Ok(_) if resp[1] == Operation::Response.to_u8() => Ok(()),
            Ok(_) => Err(WireError(resp[HEADER_LEN])),
            // The request's header was too broken to make an error frame from.
            Err(IpcClientError::Rejected(code)) => Err(WireError(code as u8)),
            Err(e) => panic!("{e:?}"),
        };
        assert_eq!(result, expected);
    };
    // A header, and a body of one zero byte.
    const LEN: usize = HEADER_LEN + 1;

    check(|_| LEN, Ok(()));

    // Headers: empty, cut short, or with a bad version, operation or key.
    let bad_header = Err(WireError::SERVER_BAD_HEADER);
    check(|_| 0, bad_header.clone());
    check(|_| HEADER_LEN - 1, bad_header.clone());
    check(
        |f| {
            f[0] = 0x55;
            LEN
        },
        Err(WireError::SERVER_VERSION_MISMATCH),
    );
    check(
        |f| {
            f[1] = 0x55;
            LEN
        },
        bad_header,
    );
    check(
        |f| {
            f[HEADER_LEN - 1] ^= 0xFF;
            LEN
        },
        Err(WireError::SERVER_UNKNOWN_METHOD),
    );

    // Valid operations, but not for a request.
    let wrong_op = Err(WireError::SERVER_UNEXPECTED_OPERATION);
    check(
        |f| {
            f[1] = Operation::Response.to_u8();
            LEN
        },
        wrong_op.clone(),
    );
    check(
        |f| {
            f[1] = Operation::ErrorResponse.to_u8();
            LEN
        },
        wrong_op,
    );

    // Bodies: missing, cut short, too large for a `u32`, or followed by another
    // byte.
    let bad_body = Err(WireError::SERVER_BAD_BODY);
    check(|_| HEADER_LEN, bad_body.clone());
    check(
        |f| {
            f[HEADER_LEN] = 0x80;
            LEN
        },
        bad_body.clone(),
    );
    check(
        |f| {
            f[HEADER_LEN..HEADER_LEN + 5].fill(0xFF);
            HEADER_LEN + 5
        },
        bad_body.clone(),
    );
    check(|_| LEN + 1, bad_body);
}

//
// Main client driver logic
//

#[cfg_attr(target_os = "none", unsafe(export_name = "main"))]
fn main() -> ! {
    let large = LARGE.claim();
    let mut expected_total = 0u64;
    let mut round = 0u32;
    // Run the same checks on the server and the gateway. The gateway forwards
    // everything to that server, so the results should be the same.
    let mut servers = [SERVER.get_task_id(), GATEWAY.get_task_id()].map(|id| {
        (
            IpcClient::new_retry(id, AllBufs::new()),
            IpcGatewayIo::new(id),
        )
    });

    log!("started");
    loop {
        round = round.wrapping_add(1);
        for (client, io) in &mut servers {
            demo_checks(client, round, &mut expected_total);
            upload_checks(client, large, round);
            bulk_checks(client, large, round);
            malformed_frame_checks(io);
        }

        // The server should see the gateway as the sender of the requests
        // that it forwards, but not of the ones that we send directly.
        let [(direct, _), (forwarded, _)] = &mut servers;
        let gateway = GATEWAY.get_task_id().index() as u16;
        let Ok(resp) = direct.sender(&());
        assert_ne!(resp.body, gateway);
        let Ok(resp) = forwarded.sender(&());
        assert_eq!(resp.body, gateway);

        if round % LOG_EVERY == 1 {
            log!("round {round} ok, total {expected_total}");
        }
        sleep_for(PERIOD);
    }
}
