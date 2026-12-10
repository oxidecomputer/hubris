// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! robo: A temperance gateway: serves a small interface of its own over UDP,
//! and forwards `user_leds_rpc` requests to the `user_leds` task over IPC.
//!
//! robo: The forwarded frames aren't decoded or re-encoded here, so the
//! gateway doesn't depend on the shape of `user_leds_rpc`'s types, only on its
//! method keys and size limits.

#![no_std]
#![no_main]

use static_cell::ClaimOnceCell;
use task_net_api::SocketName;
use temperance::{ProxyLink, Request, autobuffer, route_interfaces};
use temperance_ipc::IpcClientIo;
use temperance_net::{NetBackend, UdpSocket};
use userlib::{sys_get_timer, task_slot};

task_slot!(NET, net);
task_slot!(USER_LEDS, user_leds);

temperance::interface! {
    /// robo: Methods the gateway serves itself.
    mod gateway {
        /// robo: Returns its argument.
        fn ping(u32) -> u32;
        /// robo: Milliseconds since the SP booted.
        fn uptime_ms(()) -> u64;
    }
}

struct Gateway {
    leds_link: ProxyLink<IpcClientIo>,
}

route_interfaces! {
    mod: gateway_rpcs,
    server: Gateway,
    routes: [
        crate::gateway => local,
        drv_user_leds_api::user_leds_rpc => proxy(leds_link),
    ]
}

autobuffer!(GatewayBufs, gateway_rpcs);

temperance_net::expose_interface!(gateway_rpcs);

// robo: The socket's buffers must hold the largest request and response.
const _: () = {
    let socket_idx = SocketName::temperance as usize;
    assert!(
        GatewayBufs::_RQST_SIZE <= task_net_api::SOCKET_RX_SIZE[socket_idx]
    );
    assert!(
        GatewayBufs::_RESP_SIZE <= task_net_api::SOCKET_TX_SIZE[socket_idx]
    );
};

static BUFS: ClaimOnceCell<GatewayBufs> =
    ClaimOnceCell::new(GatewayBufs::new());

impl gateway::Server for Gateway {
    fn ping(&mut self, rqst: Request<'_, u32>) -> u32 {
        *rqst.body
    }

    fn uptime_ms(&mut self, _rqst: Request<'_, ()>) -> u64 {
        sys_get_timer().now
    }
}

#[unsafe(export_name = "main")]
fn main() -> ! {
    let net = task_net_api::Net::from(NET.get_task_id());
    let socket =
        UdpSocket::new(net, SocketName::temperance, notifications::SOCKET_MASK);
    let mut backend = NetBackend::new(socket, BUFS.claim());
    let mut gateway = Gateway {
        leds_link: ProxyLink::new(IpcClientIo::new(USER_LEDS.get_task_id())),
    };

    backend.serve_forever(|b| gateway_rpcs::Server::serve_one(&mut gateway, b))
}

include!(concat!(env!("OUT_DIR"), "/notifications.rs"));
