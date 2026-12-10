// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! A driver for some basic dev board User LEDs.
//!
//! We assume that there are some board-specific number of user LEDs available.
//! The precise assignment of these to a particular dev board varies.
//!
//! # IPC protocol
//!
//! ## `led_on` (1)
//!
//! Turns an LED on by index.
//!
//! Request message format: single `u32` giving LED index.
//!
//! ## `led_off` (2)
//!
//! Turns an LED off by index.
//!
//! Request message format: single `u32` giving LED index.
//!
//! ## `led_toggle` (3)
//!
//! Toggles an LED by index.
//!
//! Request message format: single `u32` giving LED index.
//!
//! ## `led_blink` (4)
//!
//! Sets an LED to blink, specifying the LED by index
//!
//! Request message format: single `u32` giving LED index.

#![no_std]
#![no_main]

#[cfg(not(feature = "temperance"))]
use drv_user_leds_api::LedError;
use enum_map::EnumMap;
#[cfg(not(feature = "temperance"))]
use idol_runtime::RequestError;
use userlib::set_timer_relative;
#[cfg(not(feature = "temperance"))]
use userlib::{FromPrimitive, RecvMessage};

pub mod bsp;
use bsp::{Bsp, BspImpl};

pub type Led = <BspImpl as Bsp>::Led;
task_config::optional_task_config! {
    blink_at_start: &'static [Led],
}

const BLINK_INTERVAL: u32 = 500;

struct ServerImpl<B: Bsp> {
    bsp: B,
    blinking: EnumMap<B::Led, bool>,
}

#[cfg(not(feature = "temperance"))]
impl<B: Bsp> idl::InOrderUserLedsImpl for ServerImpl<B> {
    fn led_on(
        &mut self,
        _: &RecvMessage,
        index: usize,
    ) -> Result<(), RequestError<LedError>> {
        let led = B::Led::from_usize(index).ok_or(LedError::NotPresent)?;
        self.blinking[led] = false;
        self.bsp.led_on(led);
        Ok(())
    }

    fn led_off(
        &mut self,
        _: &RecvMessage,
        index: usize,
    ) -> Result<(), RequestError<LedError>> {
        let led = B::Led::from_usize(index).ok_or(LedError::NotPresent)?;
        self.blinking[led] = false;
        self.bsp.led_off(led);
        Ok(())
    }

    fn led_toggle(
        &mut self,
        _: &RecvMessage,
        index: usize,
    ) -> Result<(), RequestError<LedError>> {
        let led = B::Led::from_usize(index).ok_or(LedError::NotPresent)?;
        self.blinking[led] = false;
        self.bsp.led_toggle(led);
        Ok(())
    }

    fn led_blink(
        &mut self,
        _: &RecvMessage,
        index: usize,
    ) -> Result<(), RequestError<LedError>> {
        let led = B::Led::from_usize(index).ok_or(LedError::NotPresent)?;
        let any_blinking = self.blinking.values().any(|b| *b);
        self.blinking[led] = true;

        if !any_blinking {
            set_timer_relative(BLINK_INTERVAL, notifications::TIMER_MASK);
        }
        Ok(())
    }
}

#[cfg(not(feature = "temperance"))]
impl<B: Bsp> idol_runtime::NotificationHandler for ServerImpl<B> {
    fn current_notification_mask(&self) -> u32 {
        notifications::TIMER_MASK
    }

    fn handle_notification(&mut self, bits: userlib::NotificationBits) {
        if bits.has_timer_fired(notifications::TIMER_MASK) {
            let mut any_blinking = false;
            for (led, blinking) in &self.blinking {
                if *blinking {
                    any_blinking = true;
                    self.bsp.led_toggle(led);
                }
            }
            if any_blinking {
                set_timer_relative(BLINK_INTERVAL, notifications::TIMER_MASK);
            }
        }
    }
}

#[unsafe(export_name = "main")]
fn main() -> ! {
    let bsp = BspImpl::new();
    bsp.enable_led_pins();

    // Handle messages.
    #[cfg(not(feature = "temperance"))]
    let mut incoming = [0u8; idl::INCOMING_SIZE];
    let mut blinking: EnumMap<<BspImpl as Bsp>::Led, bool> = Default::default();
    if let Some(config) = TASK_CONFIG {
        for &led in config.blink_at_start {
            blinking[led] = true;
        }
        if !config.blink_at_start.is_empty() {
            set_timer_relative(BLINK_INTERVAL, notifications::TIMER_MASK);
        }
    }
    let mut server: ServerImpl<BspImpl> = ServerImpl { blinking, bsp };
    #[cfg(not(feature = "temperance"))]
    loop {
        idol_runtime::dispatch(&mut incoming, &mut server);
    }
    #[cfg(feature = "temperance")]
    tp::serve(&mut server);
}

/// robo: The temperance version of the UserLeds server, enabled by the
/// `temperance` feature in place of the idol one.
#[cfg(feature = "temperance")]
mod tp {
    use super::{BLINK_INTERVAL, Bsp, ServerImpl, notifications};
    use drv_user_leds_api::{LedError, user_leds_rpc};
    use static_cell::ClaimOnceCell;
    use temperance::{Request, autobuffer};
    use temperance_ipc::{IpcBackend, IpcServer};
    use userlib::{FromPrimitive, set_timer_relative};

    autobuffer!(Bufs, user_leds_rpc);

    temperance_ipc::expose_interface!(user_leds_rpc);

    static BUFS: ClaimOnceCell<Bufs> = ClaimOnceCell::new(Bufs::new());

    pub(super) fn serve<B: Bsp>(server: &mut ServerImpl<B>) -> ! {
        let mut backend = IpcBackend::new(
            IpcServer::new(notifications::TIMER_MASK),
            BUFS.claim(),
        );
        backend.serve_forever(
            server,
            user_leds_rpc::Server::serve_one,
            |s, bits| {
                if bits & notifications::TIMER_MASK != 0 {
                    let mut any_blinking = false;
                    for (led, blinking) in &s.blinking {
                        if *blinking {
                            any_blinking = true;
                            s.bsp.led_toggle(led);
                        }
                    }
                    if any_blinking {
                        set_timer_relative(
                            BLINK_INTERVAL,
                            notifications::TIMER_MASK,
                        );
                    }
                }
            },
        )
    }

    impl<B: Bsp> user_leds_rpc::Server for ServerImpl<B> {
        fn led_on<'rqst>(
            &mut self,
            rqst: Request<'_, u32>,
        ) -> Result<(), LedError> {
            let led =
                B::Led::from_u32(*rqst.body).ok_or(LedError::NotPresent)?;
            self.blinking[led] = false;
            self.bsp.led_on(led);
            Ok(())
        }

        fn led_off<'rqst>(
            &mut self,
            rqst: Request<'_, u32>,
        ) -> Result<(), LedError> {
            let led =
                B::Led::from_u32(*rqst.body).ok_or(LedError::NotPresent)?;
            self.blinking[led] = false;
            self.bsp.led_off(led);
            Ok(())
        }

        fn led_toggle<'rqst>(
            &mut self,
            rqst: Request<'_, u32>,
        ) -> Result<(), LedError> {
            let led =
                B::Led::from_u32(*rqst.body).ok_or(LedError::NotPresent)?;
            self.blinking[led] = false;
            self.bsp.led_toggle(led);
            Ok(())
        }

        fn led_blink<'rqst>(
            &mut self,
            rqst: Request<'_, u32>,
        ) -> Result<(), LedError> {
            let led =
                B::Led::from_u32(*rqst.body).ok_or(LedError::NotPresent)?;
            let any_blinking = self.blinking.values().any(|b| *b);
            self.blinking[led] = true;

            if !any_blinking {
                set_timer_relative(BLINK_INTERVAL, notifications::TIMER_MASK);
            }
            Ok(())
        }
    }
}

#[cfg(not(feature = "temperance"))]
mod idl {
    use super::LedError;

    include!(concat!(env!("OUT_DIR"), "/server_stub.rs"));
}

include!(concat!(env!("OUT_DIR"), "/notifications.rs"));
