// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A gateway demo: serves one method itself, and forwards the interfaces of
//! `task-temperance-demo-server` to it over IPC.
//!
//! A real gateway gets its requests from outside the image, such as over UDP,
//! and would use a different backend. This one gets them over IPC, so that
//! the demo doesn't need a network.

#![cfg_attr(target_os = "none", no_std)]
#![cfg_attr(target_os = "none", no_main)]

use static_cell::ClaimOnceCell;
use temperance::{ProxyLink, Request, autobuffer, interface, route_interfaces};
use temperance_ipc::{IpcBackend, IpcGatewayIo, IpcServer};
use userlib::task_slot;

task_slot!(SERVER, server);

interface! {
    /// Served by the gateway itself.
    mod gateway {
        /// Returns how many times it's been called.
        fn pings(()) -> u32;
    }
}

struct Gateway {
    pings: u32,
    server_link: ProxyLink<IpcGatewayIo>,
}

route_interfaces! {
    mod: gateway_rpcs,
    server: Gateway,
    routes: [
        crate::gateway => local,
        task_temperance_demo_api::demo => proxy(server_link),
        task_temperance_demo_api::demo_upload => proxy(server_link),
        task_temperance_demo_api::demo_bulk => proxy(server_link),
    ]
}

autobuffer!(GatewayBufs, gateway_rpcs);

temperance_ipc::expose_interface!(gateway_rpcs);

static BUFS: ClaimOnceCell<GatewayBufs> =
    ClaimOnceCell::new(GatewayBufs::new());

impl gateway::Server for Gateway {
    fn pings(&mut self, _rqst: Request<'_, ()>) -> u32 {
        self.pings = self.pings.wrapping_add(1);
        self.pings
    }
}

#[cfg_attr(target_os = "none", unsafe(export_name = "main"))]
fn main() -> ! {
    let mut gateway = Gateway {
        pings: 0,
        server_link: ProxyLink::new(IpcGatewayIo::new(SERVER.get_task_id())),
    };
    // The gateway doesn't use any notifications.
    let mut backend = IpcBackend::new(IpcServer::new(0), BUFS.claim());
    backend.serve_forever(
        &mut gateway,
        gateway_rpcs::Server::dispatch_one,
        |_, _| {},
    )
}
