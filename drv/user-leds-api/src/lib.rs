// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Client API for the User LEDs driver.

#![no_std]

use derive_idol_err::IdolError;
use userlib::{FromPrimitive, sys_send};

#[derive(Copy, Clone, Debug, FromPrimitive, IdolError, counters::Count)]
#[cfg_attr(
    feature = "temperance",
    derive(serde::Serialize, serde::Deserialize, postcard_schema::Schema)
)]
pub enum LedError {
    NotPresent = 1,
}

#[cfg(feature = "temperance")]
temperance::interface! {
    /// robo: The temperance version of `idl/user-leds.idol`. LEDs are indexed
    /// by `u32`, since `usize` has no fixed wire size.
    mod user_leds_rpc {
        fn led_on(u32) -> Result<(), LedError>;
        fn led_off(u32) -> Result<(), LedError>;
        fn led_toggle(u32) -> Result<(), LedError>;
        /// robo: Blinks the LED at a fixed speed.
        fn led_blink(u32) -> Result<(), LedError>;
    }
}

include!(concat!(env!("OUT_DIR"), "/client_stub.rs"));
