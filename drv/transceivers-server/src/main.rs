// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

#![no_std]
#![no_main]

use core::mem::MaybeUninit;

use counters::Count;
use idol_runtime::{NotificationHandler, RequestError};
use multitimer::{Multitimer, Repeat};
use ringbuf::*;
use static_cell::ClaimOnceCell;
use userlib::{sys_get_timer, task_slot, units::Celsius};

use drv_fpga_api::FpgaError;
use drv_front_io_api::{
    FrontIO, FrontIOError, Reg,
    leds::{FullErrorSummary, Leds},
    transceivers::{
        FpgaI2CFailure, LogicalPort, LogicalPortMask, Transceivers,
    },
};
use drv_i2c_devices::pca9956b::Error;
use drv_sidecar_seq_api::{SeqError, Sequencer, TofinoSeqState};
use drv_transceivers_api::{
    ModuleStatus, NUM_PORTS, TRANSCEIVER_TEMPERATURE_SENSORS, TransceiversError,
};
use enum_map::Enum;
use task_sensor_api::{NoData, Sensor};
#[allow(unused_imports)]
use task_thermal_api::{Thermal, ThermalError, ThermalProperties};
use transceiver_messages::{
    MAX_PACKET_SIZE, message::LedState, mgmt::ManagementInterface,
};

use zerocopy::{FromBytes, FromZeros, IntoBytes};

mod udp; // UDP API is implemented in a separate file

task_slot!(I2C, i2c_driver);
// front-io-server, which does not yet own the fpga
task_slot!(FRONT_IO, front_io);
task_slot!(FRONT_IO_FPGA, front_io_fpga);
task_slot!(NET, net);
task_slot!(SENSOR, sensor);
task_slot!(SEQ, seq);

#[cfg(feature = "thermal-control")]
task_slot!(THERMAL, thermal);

/// We store the ServerImpl as a static so we can pull information about it
/// in a dump.
#[unsafe(no_mangle)]
static XCVR_SERVER_IMPL: ClaimOnceCell<MaybeUninit<ServerImpl>> =
    ClaimOnceCell::new(MaybeUninit::uninit());

include!(concat!(env!("OUT_DIR"), "/i2c_config.rs"));

#[allow(dead_code)]
#[derive(Copy, Clone, PartialEq, Count)]
enum Trace {
    #[count(skip)]
    None,
    FrontIOBoardReady(#[count(children)] bool),
    FrontIOErr(FrontIOError),
    LEDInit,
    LEDInitComplete,
    LEDInitError(Error),
    LEDErrorSummary(FullErrorSummary),
    LEDUninitialized,
    LEDEnableError(FpgaError),
    LEDReadError(Error),
    LEDUpdateError(Error),
    ModulePresenceUpdate(LogicalPortMask),
    TransceiversError(#[count(children)] TransceiversError),
    GotInterface(u8, ManagementInterface),
    UnknownInterface(u8, ManagementInterface),
    UnpluggedModule {
        #[count(children)]
        port: LogicalPort,
    },
    RemovedDisabledModuleThermalModel {
        #[count(children)]
        port: LogicalPort,
    },
    TemperatureReadError {
        #[count(children)]
        port: LogicalPort,
        err: Reg::QSFP::PORT0_STATUS::ErrorEncoded,
    },
    PotentialRemovalError {
        #[count(children)]
        port: LogicalPort,
        err: Reg::QSFP::PORT0_STATUS::ErrorEncoded,
    },
    TemperatureReadUnexpectedError {
        #[count(children)]
        port: LogicalPort,
        err: FpgaError,
    },
    ThermalError {
        #[count(children)]
        port: LogicalPort,
        err: ThermalError,
    },
    GetInterfaceError {
        #[count(children)]
        port: LogicalPort,
        err: Reg::QSFP::PORT0_STATUS::ErrorEncoded,
    },
    GetInterfaceUnexpectedError {
        #[count(children)]
        port: LogicalPort,
        err: FpgaError,
    },
    InvalidPortStatusError {
        #[count(children)]
        port: LogicalPort,
        raw_err: u8,
    },
    DisablingPorts(LogicalPortMask),
    DisableFailed {
        step: usize,
        mask: LogicalPortMask,
    },
    ClearDisabledPorts(LogicalPortMask),
    SeqError(SeqError),
    TemperatureGlitch {
        #[count(children)]
        port: LogicalPort,
        variance: Celsius,
    },
}

counted_ringbuf!(Trace, 16, Trace::None);

/// A record of a "temperature glitch" event where two subsequent samples
/// disagreed by more than `MAX_RESAMPLE_VARIANCE_CELSIUS`.
#[derive(PartialEq, Debug, Clone, Copy)]
struct TempGlitch {
    /// The port this was observed on
    port: LogicalPort,
    /// The first temperature reading
    first: Celsius,
    /// The second temperature reading
    second: Celsius,
    /// The system time in millis that this glitch was observed (sampled after
    /// detection occurred)
    timestamp_ms: u64,
}

impl TempGlitch {
    /// Okay so ringbuf requires an initializer, and this value is actually
    /// somewhat obnoxious because it *is* a plausible value to observe.
    /// However, "all zeroes" lets us put the initializer in .bss and not .data,
    /// and since this is just for debugging, we hope that a reasonable person
    /// would realize that the delta between the two entries is zero. I really
    /// didn't feel like making this an Option, or using u8::MAX as the index,
    /// or even adding 1 to the port and then using NonZero or something.
    const RINGBUF_INIT: Self = Self {
        port: LogicalPort(0),
        first: Celsius(0.0),
        second: Celsius(0.0),
        timestamp_ms: 0,
    };
}

/// Keep counters for how often each port has experienced temperature glitches.
///
/// This *does not* reset when ports are disabled or qsfp xcvrs are removed or
/// re-added. We just pass-through to the existing LogicalPort impl of Count.
impl Count for TempGlitch {
    type Counters = <LogicalPort as Count>::Counters;

    #[allow(clippy::declare_interior_mutable_const)]
    const NEW_COUNTERS: Self::Counters = <LogicalPort as Count>::NEW_COUNTERS;

    #[inline]
    fn count(&self, counters: &Self::Counters) {
        self.port.count(counters);
    }
}

// Keep a record of the last 32 times the delta between two samples exceeded
// the value of `MAX_RESAMPLE_VARIANCE_CELSIUS`. This also counts the total
// number of times it has happened on a per-port basis.
//
// This augments the per-port info kept in [`PortData`].
//
// We hope to observe the reported values differing in a way that can be
// explained by data bits being flipped or shifted, which would be consistent
// with "I2C weather" as opposed to a complete hiccup of the transceiver
// itself.
counted_ringbuf!(
    TEMP_GLITCH_RINGBUF,
    TempGlitch,
    32,
    TempGlitch::RINGBUF_INIT
);

////////////////////////////////////////////////////////////////////////////////

/// After seeing this many NACKs or timeouts, we disable the port by policy.
///
/// This should be **very rare**: it requires a transceiver to correctly report
/// its type (SFF vs CMIS) over I2C when it's first plugged in, but then begin
/// NACKing or timing out while still physically present (according to the
/// `modprsl` pin).
///
/// Despite the weirdness of these pre-requisites, we've seen this happen once
/// already; without handling it, the thermal loop will eventually shut down the
/// whole system (because the transceiver stops reporting its temperature).
const MAX_CONSECUTIVE_ERRORS: u8 = 3;

/// We have potentially observed transceivers reporting temperature values that
/// do not make sense, and in some cases reporting an unbelievably high value
/// that causes the sidecar's thermal protection loop to shut down immediately.
///
/// For this reason, we double-sample each transceiver, and if the two readings
/// taken in short succession vary by more than this amount, we discard the
/// reading entirely, trying again on the next tick.
///
/// This number is a "wild guess", but across two readings a few milliseconds
/// apart, we expect very little difference (probably <1.0C), even factoring in
/// potential sample noise and precision limitations.
///
/// In initial testing, we observed up to ~1.0C variance between subsequent
/// samples, still, we'll use a very conservative "glitch" threshold here before
/// discarding temperature samples.
const MAX_RESAMPLE_VARIANCE_CELSIUS: f32 = 5.0f32;

////////////////////////////////////////////////////////////////////////////////

#[derive(Copy, Clone)]
struct LedStates([LedState; NUM_PORTS as usize]);

#[derive(Copy, Clone, PartialEq)]
enum FrontIOStatus {
    NotReady,
    NotPresent,
    Ready,
}

struct PortData {
    /// Number of consecutive NACKS seen on a given port
    consecutive_errors: u8,
    /// Largest observed temperature drift between two samples
    peak_temp_diff: f32,
    /// Number of times the temperature has been discarded, saturates
    discarded_temps: u32,
    /// Number of times the temperature has been samples. This counts resample
    /// times, not individul i2c queries
    total_temp_samples: u32,
    /// Thermal models for the given transceiver. Currently this is fixed to
    /// a single basic model.
    ///
    /// See https://github.com/oxidecomputer/hubris/issues/2670.
    model: Option<ThermalModel>,
}

impl PortData {
    /// New port data with no model and zeroed counters/stats
    const fn new() -> Self {
        Self {
            consecutive_errors: 0,
            peak_temp_diff: 0.0,
            discarded_temps: 0,
            total_temp_samples: 0,
            model: None,
        }
    }

    /// Like [`Self::new()`] but with the given model.
    fn init(&mut self, model: Option<ThermalModel>) {
        *self = Self::new();
        self.model = model;
    }
}

struct ServerImpl {
    xcvr_api: XcvrApi,
    leds: Leds,
    net: task_net_api::Net,

    /// The Front IO board is not guaranteed to be present and ready
    front_io_board_present: FrontIOStatus,

    /// State around LED management
    led_error: FullErrorSummary,
    leds_initialized: bool,
    led_states: LedStates,
    blink_on: bool,
    system_led_state: LedState,

    // TODO(AJM): move these two into port data? It's less efficient than
    // a pair of bitmasks, but might be easier to keep all the per-port state
    // in a single place, maybe with a more explicit state machine. It would
    // require some rework, as the logic is currently very bitmask-set oriented
    //
    /// Modules that are physically present
    modules_present: LogicalPortMask,
    /// Modules that are physically present but disabled by Hubris
    disabled: LogicalPortMask,

    ports: [PortData; NUM_PORTS as usize],

    /// Handle to write thermal models and presence to the `thermal` task
    #[cfg(feature = "thermal-control")]
    thermal_api: Thermal,

    /// Handle to write temperatures to the `sensors` task
    sensor_api: Sensor,
}

#[derive(Copy, Clone)]
struct ThermalModel {
    /// What kind of transceiver is this?
    interface: ManagementInterface,

    /// What are its thermal properties, e.g. critical temperature?
    #[allow(dead_code)]
    model: ThermalProperties,
}

/// Controls how often we poll the transceivers (in milliseconds).
///
/// For transceivers that are present and include a thermal model, we measure
/// their temperature and send it to the `thermal` task.
const SPI_INTERVAL: u64 = 500;

/// Controls how often we update the LED controllers (in milliseconds).
const I2C_INTERVAL: u64 = 100;

/// Blink LEDs at a 50% duty cycle (in milliseconds)
const BLINK_INTERVAL: u64 = 500;

impl ServerImpl {
    fn led_init(&mut self) {
        match self.leds.initialize_current() {
            Ok(_) => {
                self.set_system_led_state(LedState::On);
                self.leds_initialized = true;
                ringbuf_entry!(Trace::LEDInitComplete);
            }
            Err(e) => ringbuf_entry!(Trace::LEDInitError(e)),
        };
    }

    fn set_led_state(&mut self, mask: LogicalPortMask, state: LedState) {
        for index in mask.to_indices() {
            self.led_states.0[index.0 as usize] = state;
        }
    }

    fn get_led_state(&self, port: LogicalPort) -> LedState {
        self.led_states.0[port.0 as usize]
    }

    fn set_system_led_state(&mut self, state: LedState) {
        self.system_led_state = state;
    }

    #[allow(dead_code)]
    fn get_system_led_state(&self) -> LedState {
        self.system_led_state
    }

    fn update_leds(&mut self, seq_state: TofinoSeqState) {
        let mut next_state = LogicalPortMask(0);

        // We only turn transceiver LEDs on when Sidecar is in A0, since that is when there can be
        // meaningful link activity happening. When outside of A0, we default the LEDs to off.
        if seq_state == TofinoSeqState::A0 {
            for (i, state) in self.led_states.0.into_iter().enumerate() {
                let i = LogicalPort(i as u8);
                match state {
                    LedState::On => next_state.set(i),
                    LedState::Blink => {
                        if self.blink_on {
                            next_state.set(i)
                        }
                    }
                    LedState::Off => (),
                }
            }
        }

        if let Err(e) = self.leds.update_led_state(next_state) {
            ringbuf_entry!(Trace::LEDUpdateError(e));
        }
        // handle system LED
        let system_led_on = match self.system_led_state {
            LedState::On => true,
            LedState::Blink => self.blink_on,
            LedState::Off => false,
        };
        if let Err(e) = self.leds.update_system_led_state(system_led_on) {
            ringbuf_entry!(Trace::LEDUpdateError(e));
        }
    }
}

/// Wrapper struct that encapsulates logic that only uses Transceivers
///
/// This exists to make it easier to split the borrows of the ServerImpl.
struct XcvrApi {
    transceivers: Transceivers,
}

impl XcvrApi {
    /// Determine if the given port is stuck-busy, or if it is in the idle
    /// state, as expected.
    fn check_port_idle(&self, port: LogicalPort) -> Result<(), FpgaError> {
        let result = self.transceivers.check_i2c_idle(port.as_mask());
        if !result.error().is_empty() {
            Err(FpgaError::CommsError)
        } else if !result.failure().is_empty() {
            Err(FpgaError::BusyTimeout)
        } else {
            Ok(())
        }
    }

    /// Returns the temperature from a CMIS transceiver.
    ///
    /// `port` is a logical port index, i.e. 0-31.
    fn read_cmis_temperature(
        &self,
        port: LogicalPort,
    ) -> Result<Celsius, FpgaError> {
        const CMIS_TEMPERATURE_MSB: u8 = 14; // CMIS, Table 8-9
        self.read_temperature_from_i16(port, CMIS_TEMPERATURE_MSB)
    }

    /// Returns the temperature from a SFF-8636 transceiver.
    ///
    /// `port` is a logical port index, i.e. 0-31.
    fn read_sff8636_temperature(
        &self,
        port: LogicalPort,
    ) -> Result<Celsius, FpgaError> {
        const SFF8636_TEMPERATURE_MSB: u8 = 22; // SFF-8636, Table 6-7
        self.read_temperature_from_i16(port, SFF8636_TEMPERATURE_MSB)
    }

    /// Trigger a read from the given port's given register, which is assumed to
    /// be an `i16` containing 1/256 °C.
    fn read_temperature_from_i16(
        &self,
        port: LogicalPort,
        reg: u8,
    ) -> Result<Celsius, FpgaError> {
        // Bail if port is still busy
        self.check_port_idle(port)?;
        let result = self.transceivers.setup_i2c_read(reg, 2, port.as_mask());
        if !result.error().is_empty() {
            return Err(FpgaError::CommsError);
        }

        #[derive(Copy, Clone, FromBytes, IntoBytes)]
        #[repr(C)]
        struct Temperature {
            temperature: zerocopy::I16<zerocopy::BigEndian>,
        }

        let mut out = Temperature::new_zeroed();
        let status = self
            .transceivers
            .get_i2c_status_and_read_buffer(port, out.as_mut_bytes())?;

        if status.error == FpgaI2CFailure::NoError {
            // "Internally measured free side device temperatures are
            // represented as a 16-bit signed twos complement value in
            // increments of 1/256 degrees Celsius"
            //
            // - SFF-8636 rev 2.10a, Section 6.2.4
            Ok(Celsius(out.temperature.get() as f32 / 256.0))
        } else {
            Err(FpgaError::ImplError(status.error as u8))
        }
    }

    fn get_transceiver_interface(
        &mut self,
        port: LogicalPort,
    ) -> Result<ManagementInterface, FpgaError> {
        // Bail if port is still busy
        self.check_port_idle(port)?;
        let result = self.transceivers.setup_i2c_read(0, 1, port.as_mask());
        if !result.error().is_empty() {
            return Err(FpgaError::CommsError);
        }

        let mut out = [0u8; 1]; // [SFF8024Identifier]

        // Wait for the I2C transaction to complete
        let status = self
            .transceivers
            .get_i2c_status_and_read_buffer(port, &mut out)?;

        if status.error == FpgaI2CFailure::NoError {
            match out[0] {
                0x1E => Ok(ManagementInterface::Cmis),
                0x0D | 0x11 => Ok(ManagementInterface::Sff8636),
                i => Ok(ManagementInterface::Unknown(i)),
            }
        } else {
            // TODO: how should we handle this?
            // Right now, we'll retry on the next pass through the loop.
            Err(FpgaError::ImplError(status.error as u8))
        }
    }

    /// Converts from a `ManagementInterface` to a `ThermalModel`
    ///
    /// If the management interface is unknown, returns `None` instead
    ///
    /// Logs debug information to our ringbuf, tagged with the logical port.
    fn decode_interface(
        &mut self,
        p: LogicalPort,
        interface: ManagementInterface,
    ) -> Option<ThermalModel> {
        match interface {
            ManagementInterface::Sff8636 | ManagementInterface::Cmis => {
                ringbuf_entry!(Trace::GotInterface(p.0, interface));
                // TODO: this is made up
                //
                // See: https://github.com/oxidecomputer/hubris/issues/2670
                Some(ThermalModel {
                    interface,
                    model: ThermalProperties {
                        target_temperature: Celsius(65.0),
                        critical_temperature: Celsius(70.0),
                        power_down_temperature: Celsius(80.0),
                        temperature_slew_deg_per_sec: 0.5,
                    },
                })
            }
            ManagementInterface::Unknown(..) => {
                // We won't load Unknown transceivers into the thermal loop;
                // otherwise, the fans would spin up.
                ringbuf_entry!(Trace::UnknownInterface(p.0, interface));
                None
            }
        }
    }

    fn get_temperature_resample(
        &self,
        port: LogicalPort,
        m: &ThermalModel,
    ) -> Result<(Celsius, f32), TempReadError> {
        // Decide which function we will use for reading temperature
        let read_temp = match m.interface {
            ManagementInterface::Cmis => Self::read_cmis_temperature,
            ManagementInterface::Sff8636 => Self::read_sff8636_temperature,
            ManagementInterface::Unknown(..) => {
                // We should never get here, because we only assign
                // `self.thermal_models[i]` if the management interface is
                // known.
                return Err(TempReadError::UnknownInterface);
            }
        };

        // Attempt to get the temperature twice to determine if we get a stable
        // temperature. If either attempt fails, just return the error.
        let a = read_temp(self, port)?;
        let b = read_temp(self, port)?;

        let diff = (a.0 - b.0).abs();

        // It has probably been milliseconds, we don't expect the temperature
        // to change significantly in this time.
        if diff >= MAX_RESAMPLE_VARIANCE_CELSIUS {
            // Record glitches specifically in the ringbuf
            ringbuf_entry!(
                TEMP_GLITCH_RINGBUF,
                TempGlitch {
                    port,
                    first: a,
                    second: b,
                    timestamp_ms: sys_get_timer().now,
                }
            );
            Err(TempReadError::UnexpectedVariance(diff))
        } else {
            Ok((a, diff))
        }
    }
}

impl ServerImpl {
    fn update_thermal_loop(&mut self, status: ModuleStatus) {
        // Break up the borrows so we can hold multiple items mutably at the
        // same time.
        let ServerImpl {
            xcvr_api,
            ports,
            sensor_api,
            #[cfg(feature = "thermal-control")]
            thermal_api,
            disabled,
            ..
        } = self;

        // Accumulate ports to disable (but don't disable them in the loop), to
        // avoid issues with the borrow checker.
        let mut to_disable = LogicalPortMask(0);
        for (i, data) in ports.iter_mut().enumerate() {
            let port_idx = i as u8;
            let port = LogicalPort(port_idx);
            let mask = 1 << i;
            let operational = (!status.modprsl & mask) != 0
                && (status.power_good & mask) != 0
                && (status.resetl & mask) != 0
                && (*disabled & port).is_empty();

            // A wild transceiver just appeared!  Read it to decide whether it's
            // using SFF-8636 or CMIS.
            if operational && data.model.is_none() {
                match xcvr_api.get_transceiver_interface(port) {
                    Ok(interface) => {
                        data.init(xcvr_api.decode_interface(port, interface));
                    }
                    Err(FpgaError::ImplError(e)) => {
                        match Reg::QSFP::PORT0_STATUS::ErrorEncoded::try_from(e)
                        {
                            Ok(err) => {
                                ringbuf_entry!(Trace::GetInterfaceError {
                                    port,
                                    err
                                })
                            }
                            Err(_) => {
                                // Error code cannot be decoded
                                ringbuf_entry!(Trace::InvalidPortStatusError {
                                    port,
                                    raw_err: e
                                })
                            }
                        }
                    }
                    Err(err) => {
                        // Not much we can do here if reading failed
                        ringbuf_entry!(Trace::GetInterfaceUnexpectedError {
                            port,
                            err
                        });
                        // If we are unable to get information due to a
                        // timeout, then we count it towards disabling this
                        // port. We repeat the check done below, because it is
                        // only handled by xcvrs with established models.
                        if err == FpgaError::BusyTimeout {
                            data.consecutive_errors =
                                data.consecutive_errors.saturating_add(1);
                            if data.consecutive_errors >= MAX_CONSECUTIVE_ERRORS
                            {
                                to_disable.set(port);
                            }
                        }
                    }
                }
            } else if !operational && data.model.is_some() {
                #[cfg(feature = "thermal-control")]
                {
                    // This transceiver went away; remove it from the thermal loop
                    if let Err(err) = thermal_api.remove_dynamic_input(i) {
                        ringbuf_entry!(Trace::ThermalError { port, err });
                    }
                }

                // Tell the `sensor` task that this device is no longer present
                sensor_api.nodata_now(
                    TRANSCEIVER_TEMPERATURE_SENSORS[i],
                    NoData::DeviceNotPresent,
                );

                if (*disabled & port).is_empty() {
                    ringbuf_entry!(Trace::UnpluggedModule { port });
                } else {
                    ringbuf_entry!(Trace::RemovedDisabledModuleThermalModel {
                        port
                    });
                }
                data.model = None;
            }
        }

        // Checks made for xcvrs that already have defined models (from
        // the loop above)
        for (i, data) in ports.iter_mut().enumerate() {
            let port = LogicalPort(i as u8);
            let Some(m) = data.model.as_ref() else {
                continue;
            };

            #[cfg(feature = "thermal-control")]
            {
                // *Always* post the thermal model over to the thermal task, so
                // that the thermal task still has it in case of restart.  This
                // will return a `NotInAutoMode` error if the thermal loop is in
                // manual mode; this is harmless and will be ignored (instead of
                // cluttering up the logs).
                match thermal_api.update_dynamic_input(i, m.model) {
                    Ok(()) | Err(ThermalError::NotInAutoMode) => (),
                    Err(err) => {
                        ringbuf_entry!(Trace::ThermalError { port, err })
                    }
                }
            }

            // Sample the transceiver temperature multiple times, seeing if
            // we are successful and the samples are steady enough to report.
            let res = xcvr_api.get_temperature_resample(port, m);
            data.total_temp_samples = data.total_temp_samples.saturating_add(1);
            match res {
                Ok((reading, diff)) => {
                    sensor_api.post_now(
                        TRANSCEIVER_TEMPERATURE_SENSORS[i],
                        reading.0,
                    );
                    data.peak_temp_diff = data.peak_temp_diff.max(diff);
                    data.consecutive_errors = 0;
                }
                Err(e) => {
                    // Log error to ringbuf
                    e.ringbuf(port);

                    match e {
                        // Check for hubris#2070 timeouts declared by the SP
                        TempReadError::UnexpectedFpgaErr(
                            FpgaError::BusyTimeout,
                        ) => {
                            data.consecutive_errors =
                                data.consecutive_errors.saturating_add(1);
                        }
                        // Failure to read neither increments nor resets the
                        // counter of errors
                        TempReadError::UnknownInterface
                        | TempReadError::BadTempRead(_)
                        | TempReadError::BadPortStatus(_)
                        | TempReadError::UnexpectedFpgaErr(_) => {}
                        // This would *increment* consecutive errors
                        TempReadError::PotentialRemoval(_) => {
                            data.consecutive_errors =
                                data.consecutive_errors.saturating_add(1);
                        }
                        // We probably don't want to count this against the
                        // device, since it could have been a momentary I2C
                        // glitch.
                        TempReadError::UnexpectedVariance(diff) => {
                            data.peak_temp_diff = data.peak_temp_diff.max(diff);
                            data.discarded_temps =
                                data.discarded_temps.saturating_add(1);
                        }
                    }
                }
            }

            if data.consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                to_disable.set(port);
            }
        }
        if !to_disable.is_empty() {
            self.disable_ports(to_disable);
        }
    }

    fn disable_ports(&mut self, mask: LogicalPortMask) {
        ringbuf_entry!(Trace::DisablingPorts(mask));
        for (step, f) in [
            Transceivers::assert_reset,
            Transceivers::deassert_lpmode,
            Transceivers::disable_power,
        ]
        .iter()
        .enumerate()
        {
            let err = f(self.transceivers(), mask).error();
            if !err.is_empty() {
                ringbuf_entry!(Trace::DisableFailed { step, mask: err });
            }
        }
        self.disabled |= mask;
    
        // Start the error count over so a port that is re-enabled
        // (by reinsertion or `ClearDisableLatch`) gets the full number of
        // retries before it is disabled again.
        for port in mask.to_indices() {
            self.ports[port.0 as usize].consecutive_errors = 0;
        }
        // We don't modify self.thermal_models here; that's left to
        // `update_thermal_loop`, which is in charge of communicating with
        // the `sensors` and `thermal` tasks.
    }

    fn handle_i2c_loop(&mut self, seq_state: TofinoSeqState) {
        if self.leds_initialized {
            self.update_leds(seq_state);
            let errors = match self.leds.error_summary() {
                Ok(errs) => errs,
                Err(e) => {
                    ringbuf_entry!(Trace::LEDReadError(e));
                    Default::default()
                }
            };
            if errors != self.led_error {
                self.led_error = errors;
                ringbuf_entry!(Trace::LEDErrorSummary(errors));
            }
        } else {
            ringbuf_entry!(Trace::LEDUninitialized);
        }
    }

    fn handle_spi_loop(&mut self) {
        // Query module presence as this drives other state
        let (status, _) = self.transceivers().get_module_status();

        let modules_present = LogicalPortMask(!status.modprsl);
        if modules_present != self.modules_present {
            // check to see if any disabled ports had their modules removed and
            // allow their power to be turned on when a module is reinserted
            let disabled_ports_removed =
                self.modules_present & !modules_present & self.disabled;
            if !disabled_ports_removed.is_empty() {
                self.disabled &= !disabled_ports_removed;
                self.transceivers().enable_power(disabled_ports_removed);
                ringbuf_entry!(Trace::ClearDisabledPorts(
                    disabled_ports_removed
                ));
            }

            self.modules_present = modules_present;
            ringbuf_entry!(Trace::ModulePresenceUpdate(modules_present));
        }

        self.update_thermal_loop(status);
    }

    pub(crate) fn transceivers(&mut self) -> &mut Transceivers {
        &mut self.xcvr_api.transceivers
    }
}

/// Error while reading temperature from QSFP transceiver
enum TempReadError {
    /// Tried to read a transceiver that had no assigned thermal model
    /// This is a programming error.
    UnknownInterface,
    /// We failed to read, and the FPGA reported an error code that makes us
    /// suspicious that the xcvr is not present or operating correctly in a
    /// way that might lead us to disable it.
    PotentialRemoval(Reg::QSFP::PORT0_STATUS::ErrorEncoded),
    /// We failed to read, but in some kind of forgivable way that *doesn't*
    /// make us suspect that the xcvr should be disabled.
    BadTempRead(Reg::QSFP::PORT0_STATUS::ErrorEncoded),
    /// The FPGA gave us back a status code that we were unable to decode. This
    /// is probably a pretty serious mismatch in FPGA and SP versioning.
    BadPortStatus(u8),
    /// The FPGA gave us back an FpgaError that we didn't expect at all when
    /// reading I2C.
    UnexpectedFpgaErr(FpgaError),
    /// We read the sensor multiple times, and the difference between samples
    /// exceeded a reasonable threshold.
    UnexpectedVariance(f32),
}

impl From<FpgaError> for TempReadError {
    fn from(err: FpgaError) -> Self {
        // We only expect an ImplError here
        let FpgaError::ImplError(code) = err else {
            return Self::UnexpectedFpgaErr(err);
        };

        // We failed to read a temperature :(
        //
        // This could be because someone unplugged the transceiver
        // at exactly the right time, in which case, the error will
        // be transient (and we'll remove the transceiver on the
        // next pass through `update_thermal_loop()`).

        use Reg::QSFP::PORT0_STATUS::ErrorEncoded;
        let res = ErrorEncoded::try_from(code);
        let Ok(decoded) = res else {
            // Error code cannot be decoded
            return Self::BadPortStatus(code);
        };

        let is_removal = match decoded {
            // We consider these errors as potentially worth invalidating the
            // QSFP over.
            ErrorEncoded::I2CAddressNack => true,
            ErrorEncoded::I2CSclStretchTimeout => true,

            // We expect these are transient errors, and will likely be resolved
            // in short order, either by waiting to detect the QSFP device has
            // been removed, or obtaining some other kind of error.
            ErrorEncoded::NoError => false,
            ErrorEncoded::NoModule => false,
            ErrorEncoded::NoPower => false,
            ErrorEncoded::PowerFault => false,
            ErrorEncoded::NotInitialized => false,
            ErrorEncoded::I2CByteNack => false,
            ErrorEncoded::I2CTransactionTimeout => false,
        };

        if is_removal {
            Self::PotentialRemoval(decoded)
        } else {
            Self::BadTempRead(decoded)
        }
    }
}

impl TempReadError {
    fn ringbuf(&self, port: LogicalPort) {
        let trace = match self {
            // We don't ringbuf for this, should never happen
            Self::UnknownInterface => return,
            Self::PotentialRemoval(e) => {
                Trace::PotentialRemovalError { port, err: *e }
            }
            Self::BadTempRead(e) => {
                Trace::TemperatureReadError { port, err: *e }
            }
            Self::BadPortStatus(r) => {
                Trace::InvalidPortStatusError { port, raw_err: *r }
            }
            Self::UnexpectedFpgaErr(e) => {
                Trace::TemperatureReadUnexpectedError { port, err: *e }
            }
            Self::UnexpectedVariance(diff) => Trace::TemperatureGlitch {
                port,
                variance: Celsius(*diff),
            },
        };
        ringbuf_entry!(trace);
    }
}

////////////////////////////////////////////////////////////////////////////////

impl idl::InOrderTransceiversImpl for ServerImpl {
    fn get_module_status(
        &mut self,
        _msg: &userlib::RecvMessage,
    ) -> Result<ModuleStatus, idol_runtime::RequestError<TransceiversError>>
    {
        let (mod_status, result) = self.transceivers().get_module_status();
        if result.error().is_empty() {
            Ok(mod_status)
        } else {
            Err(RequestError::from(TransceiversError::FpgaError))
        }
    }

    fn set_system_led_on(
        &mut self,
        _msg: &userlib::RecvMessage,
    ) -> Result<(), idol_runtime::RequestError<TransceiversError>> {
        self.set_system_led_state(LedState::On);
        Ok(())
    }

    fn set_system_led_off(
        &mut self,
        _msg: &userlib::RecvMessage,
    ) -> Result<(), idol_runtime::RequestError<TransceiversError>> {
        self.set_system_led_state(LedState::Off);
        Ok(())
    }

    fn set_system_led_blink(
        &mut self,
        _msg: &userlib::RecvMessage,
    ) -> Result<(), idol_runtime::RequestError<TransceiversError>> {
        self.set_system_led_state(LedState::Blink);
        Ok(())
    }
}

impl NotificationHandler for ServerImpl {
    fn current_notification_mask(&self) -> u32 {
        notifications::SOCKET_MASK | notifications::TIMER_MASK
    }

    fn handle_notification(&mut self, _bits: userlib::NotificationBits) {
        // Nothing to do here; notifications are just to wake up this task, and
        // all of the actual work is handled in the main loop
    }
}

#[unsafe(export_name = "main")]
fn main() -> ! {
    // This is a temporary workaround that makes sure the FPGAs are up
    // before we start doing things with them. A more sophisticated
    // notification system will be put in place.
    let seq = Sequencer::from(SEQ.get_task_id());
    let front_io = FrontIO::from(FRONT_IO.get_task_id());

    let transceivers = Transceivers::new(FRONT_IO_FPGA.get_task_id());
    let leds = Leds::new(
        &i2c_config::devices::pca9956b_front_leds_left(I2C.get_task_id()),
        &i2c_config::devices::pca9956b_front_leds_right(I2C.get_task_id()),
    );

    let net = task_net_api::Net::from(NET.get_task_id());
    let sensor_api = Sensor::from(SENSOR.get_task_id());

    let (tx_data_buf, rx_data_buf) = {
        static BUFS: ClaimOnceCell<(
            [u8; MAX_PACKET_SIZE],
            [u8; MAX_PACKET_SIZE],
        )> = ClaimOnceCell::new(([0; MAX_PACKET_SIZE], [0; MAX_PACKET_SIZE]));
        BUFS.claim()
    };

    #[cfg(feature = "thermal-control")]
    let thermal_api = Thermal::from(THERMAL.get_task_id());

    let server = XCVR_SERVER_IMPL.claim();
    let server = server.write(ServerImpl {
        xcvr_api: XcvrApi { transceivers },
        leds,
        net,
        modules_present: LogicalPortMask(0),
        front_io_board_present: FrontIOStatus::NotReady,
        led_error: Default::default(),
        leds_initialized: false,
        led_states: LedStates([LedState::Off; NUM_PORTS as usize]),
        blink_on: false,
        system_led_state: LedState::Off,
        disabled: LogicalPortMask(0),
        #[cfg(feature = "thermal-control")]
        thermal_api,
        sensor_api,
        ports: [const { PortData::new() }; NUM_PORTS as usize],
    });

    // There are two timers, one for each communication bus:
    #[derive(Copy, Clone, Enum)]
    #[allow(clippy::upper_case_acronyms)]
    enum Timers {
        I2C,
        SPI,
        Blink,
    }
    let mut multitimer = Multitimer::<Timers>::new(notifications::TIMER_BIT);
    // Immediately fire each timer, then begin to service regularly
    let now = sys_get_timer().now;
    multitimer.set_timer(
        Timers::I2C,
        now,
        Some(Repeat::AfterDeadline(I2C_INTERVAL)),
    );
    multitimer.set_timer(
        Timers::SPI,
        now,
        Some(Repeat::AfterDeadline(SPI_INTERVAL)),
    );
    multitimer.set_timer(
        Timers::Blink,
        now,
        Some(Repeat::AfterDeadline(BLINK_INTERVAL)),
    );

    let mut buffer = [0; idl::INCOMING_SIZE];
    loop {
        if server.front_io_board_present == FrontIOStatus::NotReady {
            server.front_io_board_present = match front_io.board_ready() {
                Ok(true) => {
                    ringbuf_entry!(Trace::FrontIOBoardReady(true));
                    FrontIOStatus::Ready
                }
                Err(FrontIOError::NotPresent) => {
                    ringbuf_entry!(Trace::FrontIOErr(FrontIOError::NotPresent));
                    FrontIOStatus::NotPresent
                }
                _ => {
                    ringbuf_entry!(Trace::FrontIOBoardReady(false));
                    FrontIOStatus::NotReady
                }
            };

            // If a board is present, attempt to initialize its
            // LED drivers
            if server.front_io_board_present == FrontIOStatus::Ready {
                ringbuf_entry!(Trace::LEDInit);
                match server.transceivers().enable_led_controllers() {
                    Ok(_) => server.led_init(),
                    Err(e) => {
                        ringbuf_entry!(Trace::LEDEnableError(e))
                    }
                };
            }
        }

        multitimer.poll_now();
        for t in multitimer.iter_fired() {
            match t {
                Timers::I2C => {
                    // Check what power state we are in since that can impact LED state which is
                    // part of the I2C loop.
                    let seq_state =
                        seq.tofino_seq_state().unwrap_or_else(|e| {
                            // The failure path here is that we cannot get the state from the FPGA.
                            // If we cannot communicate with the FPGA then something has likely went
                            // rather wrong, and we are probably not in A0. For handling the error
                            // we will assume to be in the Init state, since that is what the main
                            // sequencer does as well.
                            ringbuf_entry!(Trace::SeqError(e));
                            TofinoSeqState::Init
                        });

                    // Handle the Front IO status checking as part of this
                    // loop because the frequency is what we had before and
                    // the server itself has no knowledge of the sequencer.
                    server.handle_i2c_loop(seq_state);
                }
                Timers::SPI => {
                    if server.front_io_board_present == FrontIOStatus::Ready {
                        server.handle_spi_loop();
                    }
                }
                Timers::Blink => {
                    server.blink_on = !server.blink_on;
                }
            }
        }

        server
            .check_net(tx_data_buf.as_mut_slice(), rx_data_buf.as_mut_slice());
        idol_runtime::dispatch(&mut buffer, server);
    }
}

mod idl {
    use super::{ModuleStatus, TransceiversError};

    include!(concat!(env!("OUT_DIR"), "/server_stub.rs"));
}

include!(concat!(env!("OUT_DIR"), "/notifications.rs"));
