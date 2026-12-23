// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Server for managing the Cosmo sequencer FPGA.

#![no_std]
#![no_main]

use drv_cpu_seq_api::{
    PowerState, SeqError as CpuSeqError, StateChangeReason, Transition,
};
use drv_ice40_spi_program as ice40;
use drv_packrat_vpd_loader::{Packrat, read_vpd_and_load_packrat};
use drv_spartan7_loader_api::Spartan7Loader;
use drv_spi_api::{SpiDevice, SpiServer};
use drv_stm32xx_sys_api::{self as sys_api, Sys};
use fixedstr::FixedStr;
use fmc_sequencer::{nic_api_status, seq_api_status};
use idol_runtime::{NotificationHandler, RequestError};
use task_jefe_api::Jefe;
use userlib::{RecvMessage, hl, set_timer_relative, sys_get_timer, task_slot};

use crate::i2c_config::MAX_COMPONENT_ID_LEN as REFDES_LEN;
use drv_hf_api::HostFlash;
use ringbuf::{Count, counted_ringbuf, ringbuf_entry};

include!(concat!(env!("OUT_DIR"), "/i2c_config.rs"));

mod vcore;
use vcore::VCore;
mod diagnose;

task_slot!(JEFE, jefe);
task_slot!(LOADER, spartan7_loader);
task_slot!(HF, hf);
task_slot!(SYS, sys);
task_slot!(SPI_FRONT, spi_front);
task_slot!(AUXFLASH, auxflash);
task_slot!(I2C, i2c_driver);
task_slot!(PACKRAT, packrat);

////////////////////////////////////////////////////////////////////////////////

#[derive(Copy, Clone, PartialEq, Count)]
enum Trace {
    #[count(skip)]
    None,
    FpgaInit,
    StartFailed(#[count(children)] SeqError),
    ContinueBitstreamLoad(usize),
    WaitForDone,
    Programmed,

    Startup {
        early_power_rdbks: fmc_sequencer::EarlyPowerRdbksView,
    },
    RegStateValues {
        seq_api_status: fmc_sequencer::SeqApiStatusView,
        seq_raw_status: fmc_sequencer::SeqRawStatusView,
        nic_api_status: fmc_sequencer::NicApiStatusView,
        nic_raw_status: fmc_sequencer::NicRawStatusView,
    },
    RegPgValues {
        rail_pgs: fmc_sequencer::RailPgsView,
        rail_pgs_max_hold: fmc_sequencer::RailPgsMaxHoldView,
    },
    SetState {
        prev: Option<PowerState>,
        next: PowerState,
        #[count(children)]
        why: StateChangeReason,
        now: u64,
    },
    UnexpectedPowerOff {
        our_state: PowerState,
        seq_state: Result<seq_api_status::A0Sm, u8>,
        now: u64,
    },
    SequencerInterrupt {
        our_state: PowerState,
        seq_state: Result<seq_api_status::A0Sm, u8>,

        // Whether or not the notification bit for the sequencer IRQ GPIO pin
        // was set.
        //
        // This will generally indicate whether or not this is a new assertion
        // of the IRQ line, or if we are continuing to handle a previous IRQ
        // that hasn't cleared yet for some reason.
        notified: bool,
    },
    #[count(skip)]
    SequencerIrqAsserted(bool),
    // It's not particularly useful to count this...
    #[count(skip)]
    SequencerIfr(fmc_sequencer::IfrView),
    PowerDownError(drv_cpu_seq_api::SeqError),
    Coretype {
        coretype0: bool,
        coretype1: bool,
        coretype2: bool,
        sp5r1: bool,
        sp5r2: bool,
        sp5r3: bool,
        sp5r4: bool,
    },
    ResetCounts {
        rstn: u8,
        pwrokn: u8,
    },
    Thermtrip,
    A0MapoInterrupt {
        now: u64,
    },
    NicMapoInterrupt,
    SmerrInterrupt,
    PmbusAlert {
        now: u64,
    },
    UnexpectedInterrupt,
    CPUNotPresent,
    MeasureStart(u64),
    MeasureTime(u64),
}
counted_ringbuf!(Trace, 128, Trace::None);

////////////////////////////////////////////////////////////////////////////////

#[derive(Copy, Clone, PartialEq, Count)]
enum SeqError {
    AuxFlashError(#[count(children)] drv_auxflash_api::AuxFlashError),
    AuxChecksumMismatch,
    Ice40(#[count(children)] ice40::Ice40Error),
}

impl From<drv_auxflash_api::AuxFlashError> for SeqError {
    fn from(v: drv_auxflash_api::AuxFlashError) -> Self {
        SeqError::AuxFlashError(v)
    }
}

////////////////////////////////////////////////////////////////////////////////

const SP_TO_SP5_NMI_SYNC_FLOOD_L: sys_api::PinSet = sys_api::Port::J.pin(2);
const SP_TO_SP5_PROCHOT_L: sys_api::PinSet = sys_api::Port::H.pin(5);
const SP_CHASSIS_STATUS_LED: sys_api::PinSet = sys_api::Port::C.pin(6);
const SP_TO_FPGA2_SYSTEM_RESET_L: sys_api::PinSet = sys_api::Port::A.pin(5);

// Disabled due to hardware-cosmo#659 (on Cosmo rev A this is PB7, but we need
// to use that pin for FMC).
const SP_TO_IGN_TRGT_FPGA_FAULT_L: Option<sys_api::PinSet> = None;

const SP5_TO_SP_PRESENT_L: sys_api::PinSet = sys_api::Port::C.pin(13);

const SP5_TO_SP_SP5R1: sys_api::PinSet = sys_api::Port::I.pin(4);
const SP5_TO_SP_SP5R2: sys_api::PinSet = sys_api::Port::H.pin(15);
const SP5_TO_SP_SP5R3: sys_api::PinSet = sys_api::Port::F.pin(3);
const SP5_TO_SP_SP5R4: sys_api::PinSet = sys_api::Port::F.pin(4);

const SP5_TO_SP_CORETYPE0: sys_api::PinSet = sys_api::Port::I.pin(5);
const SP5_TO_SP_CORETYPE1: sys_api::PinSet = sys_api::Port::I.pin(10);
const SP5_TO_SP_CORETYPE2: sys_api::PinSet = sys_api::Port::I.pin(11);

// All of these are externally pulled to V3P3_SP5_A1
const CORETYPE_PULL: sys_api::Pull = sys_api::Pull::None;
const CPU_PRESENT_L_PULL: sys_api::Pull = sys_api::Pull::None;
const SP5R1_PULL: sys_api::Pull = sys_api::Pull::None;
const SP5R2_PULL: sys_api::Pull = sys_api::Pull::None;
const SP5R3_PULL: sys_api::Pull = sys_api::Pull::None;
const SP5R4_PULL: sys_api::Pull = sys_api::Pull::None;

use gpio_irq_pins::SEQ_IRQ;

/// Helper type which includes both sequencer and NIC state machine states
struct StateMachineStates {
    seq: Result<seq_api_status::A0Sm, u8>,
    nic: Result<nic_api_status::NicSm, u8>,
}

#[unsafe(export_name = "main")]
fn main() -> ! {
    // Populate packrat with our mac address and identity.
    let packrat = Packrat::from(PACKRAT.get_task_id());
    read_vpd_and_load_packrat(&packrat, I2C.get_task_id());

    let mut ereporter = Ereporter::claim_static_resources(packrat);

    //
    // Apply the configuration mitigation on the BMR491, if required. This
    // is an external device access and may fail. We'll attempt it thrice
    // and then allow boot to continue.
    //
    {
        use drv_i2c_devices::bmr491::{Bmr491, ExternalInputVoltageProtection};

        let dev = i2c_config::devices::bmr491_u80(I2C.get_task_id());
        let driver = Bmr491::new(&dev);

        // Cosmo provides external undervoltage protection that kicks in at a
        // lower voltage than we'd like to tolerate, so, request additional
        // protection from the mitigation code.
        let protection = ExternalInputVoltageProtection::CutoffBelow40V;

        let (failures, last_cause, succeeded) =
            match driver.apply_mitigation_for_rma2402311(protection) {
                Ok(r) => (r.failures, r.last_failure, true),
                Err(e) => (e.retries, Some(e.last_cause), false),
            };

        if let Some(last_cause) = last_cause {
            // Report the failure even if we eventually succeeded.
            let ereport = ereports::pwr::Bmr491MitigationFailure {
                refdes: FixedStr::<{ REFDES_LEN }>::from_str(
                    dev.component_id(),
                ),
                failures,
                last_cause,
                succeeded,
            };
            let _ = ereporter.deliver_ereport(&ereport);
        }
    }

    match init(ereporter) {
        // Set up everything nicely, time to start serving incoming messages.
        Ok(mut server) => {
            // Enable the backplane PCIe clock if requested
            if cfg!(feature = "enable-backplane-pcie-clk") {
                server.seq.pcie_clk_ctrl.modify(|p| p.set_clk_en(true));
            }
            // Power on, unless suppressed by the `stay-in-a2` feature
            if !cfg!(feature = "stay-in-a2") {
                _ = server.set_state_impl(
                    PowerState::A0,
                    StateChangeReason::InitialPowerOn,
                );
            }

            let mut buffer = [0; idl::INCOMING_SIZE];
            loop {
                idol_runtime::dispatch(&mut buffer, &mut server);
            }
        }

        // Initializing the sequencer failed.
        Err(e) => {
            // Tell everyone that something's broken, as loudly as possible.
            ringbuf_entry!(Trace::StartFailed(e));
            // Leave FAULT_PIN_L low (which is done at the start of init)

            // All these moments will be lost in time, like tears in rain...
            // Time to die.
            hl::halt();
        }
    }
}

fn init(ereporter: Ereporter) -> Result<ServerImpl, SeqError> {
    let sys = sys_api::Sys::from(SYS.get_task_id());

    // Pull the fault line low while we're loading
    if let Some(pin) = SP_TO_IGN_TRGT_FPGA_FAULT_L {
        sys.gpio_configure_output(
            pin,
            sys_api::OutputType::OpenDrain,
            sys_api::Speed::Low,
            sys_api::Pull::None,
        );
        sys.gpio_reset(pin);
    }

    // Turn off the chassis LED, in case this is a task restart (and not a
    // full chip restart, which would leave the GPIO unconfigured).
    sys.gpio_configure_output(
        SP_CHASSIS_STATUS_LED,
        sys_api::OutputType::PushPull,
        sys_api::Speed::Low,
        sys_api::Pull::None,
    );
    sys.gpio_reset(SP_CHASSIS_STATUS_LED);

    // Set all of the presence-related pins to be inputs
    sys.gpio_configure_input(SP5_TO_SP_CORETYPE0, CORETYPE_PULL);
    sys.gpio_configure_input(SP5_TO_SP_CORETYPE1, CORETYPE_PULL);
    sys.gpio_configure_input(SP5_TO_SP_CORETYPE2, CORETYPE_PULL);
    sys.gpio_configure_input(SP5_TO_SP_PRESENT_L, CPU_PRESENT_L_PULL);
    sys.gpio_configure_input(SP5_TO_SP_SP5R1, SP5R1_PULL);
    sys.gpio_configure_input(SP5_TO_SP_SP5R2, SP5R2_PULL);
    sys.gpio_configure_input(SP5_TO_SP_SP5R3, SP5R3_PULL);
    sys.gpio_configure_input(SP5_TO_SP_SP5R4, SP5R4_PULL);

    // Sequencer interrupt
    sys.gpio_configure_input(SEQ_IRQ, sys_api::Pull::None);
    sys.gpio_irq_configure(notifications::SEQ_IRQ_MASK, sys_api::Edge::Falling);

    let spi_front = drv_spi_api::Spi::from(SPI_FRONT.get_task_id());
    let aux = drv_auxflash_api::AuxFlash::from(AUXFLASH.get_task_id());

    // Hold the ice40 in reset
    let config = ice40::Config {
        creset: sys_api::Port::A.pin(4),
        cdone: sys_api::Port::A.pin(3),
    };
    preinit_front_fpga(&sys, &config);

    // Wait for the Spartan-7 to be loaded, then update its checksum registers
    let loader = Spartan7Loader::from(LOADER.get_task_id());

    // Set up the checksum registers for the Spartan7 FPGA
    let token = loader.get_token();
    let info = fmc_periph::info::Info::new(token);
    let short_checksum = generated::SPARTAN7_FPGA_BITSTREAM_CHECKSUM[..4]
        .try_into()
        .unwrap();
    info.fpga_checksum
        .modify(|r| r.set_data(u32::from_be_bytes(short_checksum)));

    init_front_fpga(
        &sys,
        &spi_front.device(drv_spi_api::devices::MUX),
        &aux,
        &config,
    )?;

    // Bring up the SP5 NMI and PROCHOT pins
    sys.gpio_set(SP_TO_SP5_NMI_SYNC_FLOOD_L);
    sys.gpio_configure_output(
        SP_TO_SP5_NMI_SYNC_FLOOD_L,
        sys_api::OutputType::PushPull,
        sys_api::Speed::Low,
        sys_api::Pull::None,
    );
    sys.gpio_set(SP_TO_SP5_PROCHOT_L);
    sys.gpio_configure_output(
        SP_TO_SP5_PROCHOT_L,
        sys_api::OutputType::PushPull,
        sys_api::Speed::Low,
        sys_api::Pull::None,
    );

    // Clear the fault pin
    if let Some(pin) = SP_TO_IGN_TRGT_FPGA_FAULT_L {
        sys.gpio_set(pin);
    }

    // Turn on the chassis LED!
    sys.gpio_set(SP_CHASSIS_STATUS_LED);

    Ok(ServerImpl::new(loader, ereporter))
}

/// Configures the front FPGA pins and holds it in reset
fn preinit_front_fpga(sys: &sys_api::Sys, config: &ice40::Config) {
    // Make the user reset pin a low output
    sys.gpio_reset(SP_TO_FPGA2_SYSTEM_RESET_L);
    sys.gpio_configure_output(
        config.creset,
        sys_api::OutputType::PushPull,
        sys_api::Speed::Low,
        sys_api::Pull::None,
    );

    ice40::configure_pins(sys, config);

    // This is also called in `ice40::begin_bitstream_load`, but we're going to
    // wait for the sequencer to be loaded first, and want this to be in reset
    // while we're waiting.
    sys.gpio_reset(config.creset);
}

/// Initialize the front FPGA, which is an ICE40
fn init_front_fpga<S: SpiServer>(
    sys: &sys_api::Sys,
    dev: &SpiDevice<S>,
    aux: &drv_auxflash_api::AuxFlash,
    config: &ice40::Config,
) -> Result<(), SeqError> {
    ringbuf_entry!(Trace::FpgaInit);

    ice40::begin_bitstream_load(dev, sys, config).map_err(SeqError::Ice40)?;

    let r = aux.get_compressed_blob_streaming(
        *b"ICE4",
        |chunk| -> Result<(), SeqError> {
            ice40::continue_bitstream_load(dev, chunk)
                .map_err(|e| SeqError::Ice40(ice40::Ice40Error::Spi(e)))?;
            ringbuf_entry!(Trace::ContinueBitstreamLoad(chunk.len()));
            Ok(())
        },
    );
    let sha_out = match r {
        Ok(s) => s,
        Err(e) => {
            let _ = dev.release();
            return Err(e);
        }
    };

    if sha_out != generated::FRONT_FPGA_BITSTREAM_CHECKSUM {
        // Drop the device into reset and hold it there
        sys.gpio_reset(config.creset);
        hl::sleep_for(1);
        let _ = dev.release();

        return Err(SeqError::AuxChecksumMismatch);
    }

    ringbuf_entry!(Trace::WaitForDone);
    ice40::finish_bitstream_load(dev, sys, config).map_err(SeqError::Ice40)?;
    ringbuf_entry!(Trace::Programmed);

    // Bring the user design out of reset
    sys.gpio_set(SP_TO_FPGA2_SYSTEM_RESET_L);

    Ok(())
}

////////////////////////////////////////////////////////////////////////////////

#[allow(unused)]
struct ServerImpl {
    state: PowerState,
    /// The Hubris tick at which we transitioned to the current state.
    since: u64,
    jefe: Jefe,
    sys: Sys,
    hf: HostFlash,
    seq: fmc_sequencer::Sequencer,
    espi: fmc_periph::espi::Espi,
    debug: fmc_periph::debug_ctrl::DebugCtrl,
    vcore: VCore,
    ereporter: Ereporter,
}

impl ServerImpl {
    fn new(
        loader: drv_spartan7_loader_api::Spartan7Loader,
        ereporter: Ereporter,
    ) -> Self {
        let now = sys_get_timer().now;

        let seq = fmc_sequencer::Sequencer::new(loader.get_token());
        let espi = fmc_periph::espi::Espi::new(loader.get_token());
        let debug = fmc_periph::debug_ctrl::DebugCtrl::new(loader.get_token());

        ringbuf_entry!(Trace::Startup {
            early_power_rdbks: (&seq.early_power_rdbks).into(),
        });
        ringbuf_entry!(Trace::SetState {
            prev: None, // dummy value
            next: PowerState::A2,
            why: StateChangeReason::InitialPowerOn,
            now,
        });
        let jefe = Jefe::from(JEFE.get_task_id());
        jefe.set_state(PowerState::A2 as u32);

        ServerImpl {
            state: PowerState::A2,
            since: now,
            jefe,
            sys: Sys::from(SYS.get_task_id()),
            hf: HostFlash::from(HF.get_task_id()),
            seq,
            espi,
            debug,
            vcore: VCore::new(I2C.get_task_id()),
            ereporter,
        }
    }

    fn get_state_impl(&self) -> PowerState {
        self.state
    }

    /// Logs a set of state registers, returning the state machine states
    fn log_state_registers(&self) -> StateMachineStates {
        let seq_api_status = (&self.seq.seq_api_status).into();
        let nic_api_status = (&self.seq.nic_api_status).into();

        ringbuf_entry!(Trace::RegStateValues {
            seq_api_status,
            seq_raw_status: (&self.seq.seq_raw_status).into(),
            nic_api_status,
            nic_raw_status: (&self.seq.nic_raw_status).into(),
        });
        StateMachineStates {
            seq: seq_api_status.a0_sm,
            nic: nic_api_status.nic_sm,
        }
    }

    /// Logs a set of power good registers
    fn log_pg_registers(&self) {
        ringbuf_entry!(Trace::RegPgValues {
            rail_pgs: (&self.seq.rail_pgs).into(),
            rail_pgs_max_hold: (&self.seq.rail_pgs_max_hold).into(),
        });
    }

    fn set_state_impl(
        &mut self,
        state: PowerState,
        why: StateChangeReason,
    ) -> Result<Transition, CpuSeqError> {
        let now = sys_get_timer().now;
        ringbuf_entry!(Trace::SetState {
            prev: Some(self.state),
            next: state,
            why,
            now,
        });

        use seq_api_status::A0Sm;
        match (self.get_state_impl(), state) {
            (PowerState::A2, PowerState::A0) => {
                // Reset edge counters in the sequencer
                self.seq.amd_reset_fedges.set_counts(0);
                self.seq.amd_pwrok_fedges.set_counts(0);

                // Reset edge interrupts flags
                self.seq.ifr.modify(|h| {
                    h.set_amd_pwrok_fedge(false);
                    h.set_amd_rstn_fedge(false);
                });

                // Take our measurement for attestation purposes. We don't
                // want to block sequencing if there is a measurement error
                // so we ignore it for now (maybe we will make a different
                // choice in the future!)
                //
                // Measurement must happen before we transition to A0 to avoid
                // racing with the PSP for host flash access, AND before we give
                // control to the HostCPU
                let start = sys_get_timer().now;
                ringbuf_entry!(Trace::MeasureStart(start));
                let _ = self.hf.measure();
                let end = sys_get_timer().now;
                ringbuf_entry!(Trace::MeasureTime(end.saturating_sub(start)));

                // Now that measurement is complete, give the mux over to the
                // host, as the host will start accessing the flash as soon as
                // it starts to boot. This is secretly infallible on Cosmo, so
                // we can unwrap it.
                self.hf.set_mux(drv_hf_api::HfMuxState::HostCPU).unwrap();

                // Tell the sequencer to go to A0
                self.seq.power_ctrl.modify(|m| m.set_a0_en(true));

                // Wait 2 seconds for power-up
                let mut okay = false;
                let mut err = CpuSeqError::A0Timeout;
                for _ in 0..200 {
                    let state = self.log_state_registers();
                    match state.seq {
                        Ok(A0Sm::Done) => {
                            okay = true;
                            break;
                        }
                        Ok(A0Sm::Faulted) | Err(_) => {
                            break;
                        }
                        // hardware-cosmo#658 prevents us from checking
                        // `CPU_PRESENT` at `A0Sm::ENABLE_GRP_A` time on rev-a
                        // boards
                        Ok(A0Sm::EnableGrpA)
                            if !cfg!(target_board = "cosmo-a") =>
                        {
                            let present =
                                self.sys.gpio_read(SP5_TO_SP_PRESENT_L) == 0;

                            if !present {
                                ringbuf_entry!(Trace::CPUNotPresent);
                                let _ = self.ereporter.deliver_ereport(
                                    &ereports::cpu::CpuMissing {
                                        cpu: &HOST_CPU_REFDES,
                                    },
                                );
                                err = CpuSeqError::CPUNotPresent;
                                break;
                            }
                        }
                        _ => (),
                    }
                    hl::sleep_for(10);
                }

                if !okay {
                    // Log a fault diagnosis in the ringbuf
                    diagnose::a0_fault(
                        &self.seq,
                        diagnose::DiagnoseReason::FailedToSequence,
                        sys_get_timer().now,
                    );

                    // We'll return to A2, leaving jefe and our local state
                    // unchanged (since they're set after this block).
                    self.log_state_registers();
                    self.log_pg_registers();
                    self.seq.power_ctrl.modify(|m| m.set_a0_en(false));

                    // Take back the mux as we are moving back to A2.
                    self.hf.set_mux(drv_hf_api::HfMuxState::SP).unwrap();

                    return Err(err);
                }

                let coretype0 = self.sys.gpio_read(SP5_TO_SP_CORETYPE0) != 0;
                let coretype1 = self.sys.gpio_read(SP5_TO_SP_CORETYPE1) != 0;
                let coretype2 = self.sys.gpio_read(SP5_TO_SP_CORETYPE2) != 0;
                let sp5r1 = self.sys.gpio_read(SP5_TO_SP_SP5R1) != 0;
                let sp5r2 = self.sys.gpio_read(SP5_TO_SP_SP5R2) != 0;
                let sp5r3 = self.sys.gpio_read(SP5_TO_SP_SP5R3) != 0;
                let sp5r4 = self.sys.gpio_read(SP5_TO_SP_SP5R4) != 0;

                ringbuf_entry!(Trace::Coretype {
                    coretype0,
                    coretype1,
                    coretype2,
                    sp5r1,
                    sp5r2,
                    sp5r3,
                    sp5r4
                });

                // From sp5-mobo-guide-56870_1.1.pdf table 72
                let coretype_ok = match (coretype0, coretype1, coretype2) {
                    // These correspond to Type-2 and Type-3
                    (true, false, true) | (true, false, false) => true,
                    // Reject all other combos and return to A0
                    _ => false,
                };

                // From sp5-mobo-guide-56870_1.1.pdf table 73
                let sp5rx_ok =
                    // There is only combo we accept here
                    (sp5r1, sp5r2, sp5r3, sp5r4) == (true, false, false, false);

                if !(coretype_ok && sp5rx_ok) {
                    self.seq.power_ctrl.modify(|m| m.set_a0_en(false));
                    let ereport = ereports::cpu::UnsupportedCpu {
                        cpu: &HOST_CPU_REFDES,
                        coretype: ereports::cpu::CpuTypeBits {
                            bits: [coretype0, coretype1, coretype2],
                            ok: coretype_ok,
                        },
                        rev: ereports::cpu::CpuTypeBits {
                            bits: [sp5r1, sp5r2, sp5r3, sp5r4],
                            ok: sp5rx_ok,
                        },
                    };
                    let _ = self.ereporter.deliver_ereport(&ereport);

                    // Take back the mux as we are moving back to A2.
                    self.hf.set_mux(drv_hf_api::HfMuxState::SP).unwrap();

                    return Err(CpuSeqError::UnrecognizedCPU);
                }

                // Turn on the voltage regulator undervolt alerts.
                self.enable_sequencer_interrupts();
            }
            (PowerState::A0, PowerState::A2)
            | (PowerState::A0PlusHP, PowerState::A2)
            | (PowerState::A0Thermtrip, PowerState::A2)
            | (PowerState::A0Reset, PowerState::A2) => {
                // Disable our interrupts before we shutdown
                self.disable_sequencer_interrupts();
                self.seq.power_ctrl.modify(|m| m.set_a0_en(false));
                let mut okay = false;
                for _ in 0..200 {
                    let state = self.log_state_registers();
                    match state.seq {
                        Ok(A0Sm::Idle) => {
                            okay = true;
                            break;
                        }
                        Ok(A0Sm::Faulted) | Err(_) => {
                            break;
                        }
                        _ => (),
                    }
                    hl::sleep_for(10);
                }
                if !okay {
                    self.log_state_registers();
                    self.log_pg_registers();
                    // We can't do much else here, since we already cleared the
                    // a0_en flag to disable the sequencer.
                }
                // Flip the host flash mux so the SP can read from it
                // (this is secretly infallible on Cosmo, so we can unwrap it)
                self.hf.set_mux(drv_hf_api::HfMuxState::SP).unwrap();
            }

            // This is purely an accounting change
            (PowerState::A0, PowerState::A0PlusHP) => (),
            // A0PlusHP is a substate of A0; if we are in A0PlusHP and we are
            // asked to go to A0, return `Unchanged`, because `A0PlusHP` means
            // we are already in A0.
            // Similarly, A2PlusFans "counts as" A2 for the purpose of
            // externally-requested transitions.
            (PowerState::A0PlusHP, PowerState::A0)
            | (PowerState::A2PlusFans, PowerState::A2) => {
                return Ok(Transition::Unchanged);
            }
            // If we are already in the requested state, return `Unchanged`.
            (current, requested) if current == requested => {
                return Ok(Transition::Unchanged);
            }

            _ => return Err(CpuSeqError::IllegalTransition),
        }

        self.set_state_internal(state, now);
        Ok(Transition::Changed)
    }

    /// Updates our internal `state` and the global state in `jefe`
    fn set_state_internal(&mut self, state: PowerState, now: u64) {
        self.state = state;
        self.since = now;
        self.jefe.set_state(state as u32);
        self.poke_timer();
    }

    /// Returns the current timer interval, in milliseconds
    ///
    /// If we are in `A0`, then we are waiting for the NIC to come up;
    /// Once we are in `A0PlusHP` we rely on sequencer interrupts for
    /// all our state transitions. We still want to catch an unexpected
    /// case of sequencer failure so poll for that case specifically.
    fn poll_interval(&self) -> Option<u32> {
        match self.state {
            PowerState::A0 => Some(10),
            // The FPGA still wants our attention! Come back soon!
            _ if self.is_seq_irq_asserted() => Some(10),
            // we are hoping that a VRM fault will be clearable soon...
            _ if self.vcore.is_still_faulted() => Some(100),
            PowerState::A0PlusHP => Some(1000),
            _ => None,
        }
    }

    /// Updates the system timer
    fn poke_timer(&self) {
        if let Some(interval) = self.poll_interval() {
            set_timer_relative(interval, notifications::TIMER_MASK);
        }
    }

    /// Powers down to A2, if that fails for some reason just
    /// log an error
    fn emergency_a2(&mut self, reason: StateChangeReason) {
        // Power down to A2, updating our internal state.  We can't
        // handle errors here, so log them and continue.
        if let Err(e) = self.set_state_impl(PowerState::A2, reason) {
            ringbuf_entry!(Trace::PowerDownError(e))
        }
    }

    fn enable_sequencer_interrupts(&mut self) {
        // Clear `ifr` in case spurious flags accumulated while disabled
        self.seq.ifr.modify(|m| {
            // IFR flags are write-1-clear.
            m.set_fanfault(true);
            m.set_thermtrip(true);
            m.set_smerr_assert(true);
            m.set_a0mapo(true);
            m.set_nicmapo(true);
            m.set_amd_pwrok_fedge(true);
            m.set_amd_rstn_fedge(true);
        });

        let _ = self.sys.gpio_irq_control(
            notifications::SEQ_IRQ_MASK,
            sys_api::IrqControl::Enable,
        );
        // Configure PMBus alerts from the Vcore regulators. This will attempt
        // to set a limit for the input undervoltage warning, and mask out the
        // (spurious) output overcurrent warning (which must be set to a
        // threshold that is not indicative of a real fault).
        self.vcore.initialize_pmbus_alerts();
        self.seq.ier.modify(|m| {
            m.set_fanfault(true);
            m.set_thermtrip(true);
            m.set_smerr_assert(true);
            m.set_a0mapo(true);
            m.set_nicmapo(true);
            m.set_amd_pwrok_fedge(true);
            m.set_amd_rstn_fedge(true);
            // PMBus alert bits for Renesas RAA229620A PWM controllers.
            m.set_pwr_cont1_to_fpga1_alert(true);
            m.set_pwr_cont2_to_fpga1_alert(true);
        });
    }

    fn disable_sequencer_interrupts(&mut self) {
        self.seq.ier.modify(|m| {
            m.set_fanfault(false);
            m.set_thermtrip(false);
            m.set_smerr_assert(false);
            m.set_a0mapo(false);
            m.set_nicmapo(false);
            m.set_amd_pwrok_fedge(false);
            m.set_amd_rstn_fedge(false);

            m.set_pwr_cont1_to_fpga1_alert(false);
            m.set_pwr_cont2_to_fpga1_alert(false);
        });
        let _ = self.sys.gpio_irq_control(
            notifications::SEQ_IRQ_MASK,
            sys_api::IrqControl::Disable,
        );
    }

    fn handle_sequencer_interrupt(&mut self) {
        let ifr = self.seq.ifr.view();
        ringbuf_entry!(Trace::SequencerIfr(ifr));
        let now = sys_get_timer().now;

        enum InternalAction {
            Reset,
            NicMapo,
            ThermTrip,
            Smerr,
            Mapo,
            None,
            Unexpected,
        }

        // We check these in lowest to highest priority:
        //
        // 1. PMBus alerts from the VCore voltage regulators are recorded and
        //    produce an ereport, but don't change the power state directly,
        //    as they may just be warnings that don't represent a loss of
        //    power. If a PMBus fault causes the VRM(s) to deassert POWER_GOOD,
        //    that also results in a MAPO from the FPGA, so just seeing the
        //    PMBus alert doesn't transition our state.
        // 2. A NIC MAPO will just transition our state from A0+HP to A0, as
        //    the host is responsible for NIC sequencing. Since other
        //    interrupts we handle will transition us to lower power states,
        //    they have priority over a NIC MAPO that just sends us to A0.
        // 3. We expect the CPU to handle reset nicely, so we just log that.
        // 4. Thermal trip is a terminal state in that we log it but don't
        //    actually make any changes to the sequencer.
        // 5. SMERR is treated as a higher priority than MAPO arbitrarily.
        // we probably(?) won't see multiple of these set at a time but
        // it's important to account for that case;

        let mut action = InternalAction::Unexpected;

        if ifr.pwr_cont1_to_fpga1_alert || ifr.pwr_cont2_to_fpga1_alert {
            // We got a PMBus alert from one of the Vcore regulators.
            //
            // Note that --- unlike other IRQs from the FPGA --- we don't clear
            // the IFR bits for PMALERT interrupts. Unlike the other IRQs, which
            // are either edge-triggered in the FPGA or generated internally by
            // the FPGA, the PMALERT IRQs from the FPGA are level-triggered, and
            // are just passed through from the value of the PMALERT_L pins.
            // They are cleared not by clearing the IFR bits, but by instructing
            // the VRM to clear the PMBus alert, which happens in
            // `self.vcore.handle_pmbus_alert`.
            //
            // See also:
            // https://github.com/oxidecomputer/quartz/blob/bdc5fb31e1905a1b66c19647fe2d156dd1b97b7b/hdl/projects/cosmo_seq/sequencer/sequencer_regs.vhd#L243-L246
            ringbuf_entry!(Trace::PmbusAlert { now });
            let which_vrms = vcore::Vrms {
                pwr_cont1: ifr.pwr_cont1_to_fpga1_alert,
                pwr_cont2: ifr.pwr_cont2_to_fpga1_alert,
            };
            self.vcore
                .handle_pmbus_alert(which_vrms, now, &mut self.ereporter);

            // We need not instruct the sequencer to reset. PMBus alerts from
            // the RAA229620As are divided into two categories, "warnings" and
            // "faults", where "warnings" just pull PMALERT_L and set status
            // bits, and "faults" also cause the VRM to deassert POWER_GOOD. If
            // POWER_GOOD is deasserted, the sequencer FPGA will notice that and
            // generate a subsequent IRQ, which is handled separately. So, all
            // we need to do here is proceed and handle any other interrupts.
            //
            // However, the only way to make the pins deassert (and thus, the
            // IRQ go away) is to clear the faults in the regulator.
            // N.B.: unlike other FPGA sequencer alerts, we cannot clear the
            // IFR bits for these; they are hot as long as the PMALERT pin from
            // the RAA229620As is asserted.
            //
            // Per the RAA229620A datasheet (R16DS0309EU0200 Rev.2.00, page 36),
            // clearing the fault in the regulator will deassert PMALERT_L,
            // releasing the IRQ, but the fault bits to be reset if the fault
            // condition still exists. This means that if the fault condition
            // has not cleared yet, the VRM will just immediately reassert
            // PMALERT_L. Therefore, if we have an ongoing fault condition, we
            // will mask out the IER bits for the whichever VRM(s) are presently
            // asserting PMALERT_L, and continue trying to clear the fault in
            // the timer loop. If the fault clears, we shall then re-enable
            // interrupts for those VRMs.
            //
            // The `vcore` module tells us whether any faults have successfully
            // cleared. Set the IER bits based on that.
            let vcore::Vrms {
                pwr_cont1,
                pwr_cont2,
            } = self.vcore.can_we_unmask_any_vrm_irqs_again();
            self.seq.ier.modify(|ier| {
                ier.set_pwr_cont1_to_fpga1_alert(pwr_cont1);
                ier.set_pwr_cont2_to_fpga1_alert(pwr_cont2);
            });

            // Nothing else need be done unles other IRQs have also fired.
            action = InternalAction::None;
        }

        if ifr.nicmapo {
            self.seq.ifr.modify(|h| h.set_nicmapo(true));
            ringbuf_entry!(Trace::NicMapoInterrupt);
            action = InternalAction::NicMapo;
            // TODO(eliza): ereport!!!
        }

        if ifr.amd_pwrok_fedge || ifr.amd_rstn_fedge {
            let rstn = self.seq.amd_reset_fedges.counts();
            let pwrokn = self.seq.amd_pwrok_fedges.counts();

            // counters are cleared in the A2 -> A0 transition.
            // host_sp_comms will be notified of this change and will
            // call back into this task to reboot the system (going to
            // A2 then back into A0)
            ringbuf_entry!(Trace::ResetCounts { rstn, pwrokn });

            // Clear the IFR bits to ack the IRQ.
            self.seq.ifr.modify(|h| {
                h.set_amd_pwrok_fedge(ifr.amd_pwrok_fedge);
                h.set_amd_rstn_fedge(ifr.amd_rstn_fedge);
            });
            action = InternalAction::Reset;
            // TODO probably want an ereport here too!
        }

        if ifr.thermtrip {
            self.seq.ifr.modify(|h| h.set_thermtrip(true));
            ringbuf_entry!(Trace::Thermtrip);
            action = InternalAction::ThermTrip;
            let _ = self.ereporter.deliver_ereport(&ereports::cpu::Thermtrip {
                cpu: &HOST_CPU_REFDES,
                state: self.ereport_current_state(),
            });
        }

        if ifr.a0mapo {
            diagnose::a0_fault(
                &self.seq,
                diagnose::DiagnoseReason::MapoDetected,
                now,
            );
            self.log_pg_registers();
            self.seq.ifr.modify(|h| h.set_a0mapo(true));
            ringbuf_entry!(Trace::A0MapoInterrupt { now });
            action = InternalAction::Mapo;
            // Great place for an ereport?
        }

        if ifr.smerr_assert {
            self.seq.ifr.modify(|h| h.set_smerr_assert(true));
            ringbuf_entry!(Trace::SmerrInterrupt);
            action = InternalAction::Smerr;
            let _ = self.ereporter.deliver_ereport(&ereports::cpu::Smerr {
                cpu: &HOST_CPU_REFDES,
                state: self.ereport_current_state(),
            });
        }
        // Fan Fault is unconnected

        // `A0Thermtrip` and `A0Reset` are terminal: only an explicit transition
        // to A2 leaves them. Flags may still be latched after the read that took
        // us there (powering the CPU off is itself a falling edge on PWROK and
        // RESET_L), and those must not change our state again.
        let cpu_running =
            matches!(self.state, PowerState::A0 | PowerState::A0PlusHP);

        match action {
            InternalAction::Reset | InternalAction::NicMapo if !cpu_running => {
                // We have already left A0, so there is nothing to do.
            }
            InternalAction::Reset => {
                // host_sp_comms will be notified of this change and will
                // call back into this task to reboot the system (going to
                // A2 then back into A0)
                ringbuf_entry!(Trace::SetState {
                    prev: Some(self.state),
                    next: PowerState::A0Reset,
                    why: StateChangeReason::CpuReset,
                    now,
                });
                self.set_state_internal(PowerState::A0Reset, now);
            }
            InternalAction::NicMapo => {
                // Presumably we are in A0+HP, so send us back to A0 so that the
                // thermal loop will stop trying to talk to the NIC, and hope
                // the host resequences it.
                ringbuf_entry!(Trace::SetState {
                    prev: Some(self.state),
                    next: PowerState::A0,
                    why: StateChangeReason::NicMapo,
                    now,
                });
                self.set_state_internal(PowerState::A0, now);
            }
            InternalAction::ThermTrip => {
                // This is a terminal state; we set our state to `A0Thermtrip`
                // but do not expect any other task to take action right now
                ringbuf_entry!(Trace::SetState {
                    prev: Some(self.state),
                    next: PowerState::A0Thermtrip,
                    why: StateChangeReason::Overheat,
                    now,
                });
                self.set_state_internal(PowerState::A0Thermtrip, now);
            }
            InternalAction::Mapo => {
                // This is a terminal state (for now)
                self.emergency_a2(StateChangeReason::A0Mapo);
            }
            InternalAction::Smerr => {
                // This is a terminal state (for now)
                self.emergency_a2(StateChangeReason::SmerrAssert);
            }
            InternalAction::None => {
                // That's right, just do nothing.
            }
            InternalAction::Unexpected => {
                // This is unexpected, logging is the best we can do
                ringbuf_entry!(Trace::UnexpectedInterrupt);
            }
        };
    }

    fn is_seq_irq_asserted(&self) -> bool {
        self.sys.gpio_read(SEQ_IRQ) == 0
    }

    fn ereport_current_state(&self) -> ereports::pwr::CurrentState {
        ereports::pwr::CurrentState {
            cur: self.state,
            since_ms: self.since,
        }
    }
}

impl idl::InOrderSequencerImpl for ServerImpl {
    fn get_state(
        &mut self,
        _: &RecvMessage,
    ) -> Result<PowerState, RequestError<core::convert::Infallible>> {
        Ok(self.get_state_impl())
    }

    fn set_state(
        &mut self,
        _: &RecvMessage,
        state: PowerState,
    ) -> Result<Transition, RequestError<CpuSeqError>> {
        self.set_state_impl(state, StateChangeReason::Other)
            .map_err(Into::into)
    }

    fn set_state_with_reason(
        &mut self,
        _: &RecvMessage,
        state: PowerState,
        reason: StateChangeReason,
    ) -> Result<Transition, RequestError<CpuSeqError>> {
        self.set_state_impl(state, reason).map_err(Into::into)
    }

    fn send_hardware_nmi(
        &mut self,
        _: &RecvMessage,
    ) -> Result<(), RequestError<core::convert::Infallible>> {
        // The AMD PPRs and SP5 motherboard design guide do not specify a
        // minimum duration for an NMI pulse. On the CPU side, we know the pin
        // enters the FCH GPIO block and from there feeds the IOHC which turns
        // it into an NMI (or SYNCFLOOD depending on configuration).
        //
        // The IOHC re-arms the NMI whenever the host acknowledges it while the
        // pin is still low, so a pulse which outlasts the host's NMI handler
        // would lead to a burst of NMIs being delivered. Empirically, with
        // just the delay from the IPC calls here an NMI is reliably detected.
        self.sys.gpio_reset(SP_TO_SP5_NMI_SYNC_FLOOD_L);
        self.sys.gpio_set(SP_TO_SP5_NMI_SYNC_FLOOD_L);
        Ok(())
    }

    fn read_fpga_regs(
        &mut self,
        _: &RecvMessage,
    ) -> Result<[u8; 64], RequestError<core::convert::Infallible>> {
        Err(RequestError::Fail(
            idol_runtime::ClientError::BadMessageContents,
        ))
    }

    fn last_post_code(
        &mut self,
        _: &RecvMessage,
    ) -> Result<u32, RequestError<core::convert::Infallible>> {
        Ok(self.espi.last_post_code.payload())
    }

    fn post_code_buffer_len(
        &mut self,
        _: &RecvMessage,
    ) -> Result<u32, RequestError<core::convert::Infallible>> {
        Ok(self.espi.post_code_count.count())
    }

    fn get_post_code(
        &mut self,
        _: &RecvMessage,
        index: u32,
    ) -> Result<u32, RequestError<core::convert::Infallible>> {
        self.espi.post_code_buffer.get(index as usize).ok_or(
            RequestError::Fail(idol_runtime::ClientError::BadMessageContents),
        )
    }

    fn gpio_edge_count(
        &mut self,
        _: &RecvMessage,
    ) -> Result<u32, RequestError<core::convert::Infallible>> {
        Ok(self.debug.sp5_dbg2_toggle_counter.cnts())
    }

    fn gpio_cycle_count(
        &mut self,
        _: &RecvMessage,
    ) -> Result<u32, RequestError<core::convert::Infallible>> {
        Ok(self.debug.sp5_dbg2_toggle_timer.cnts())
    }

    fn enable_console_redirect(
        &mut self,
        _: &RecvMessage,
    ) -> Result<(), RequestError<core::convert::Infallible>> {
        self.debug.uart_control.modify(|b| {
            b.set_sp5_to_header(true);
            b.set_use_debug_header(true);
        });
        Ok(())
    }

    fn disable_console_redirect(
        &mut self,
        _: &RecvMessage,
    ) -> Result<(), RequestError<core::convert::Infallible>> {
        self.debug.uart_control.modify(|b| {
            b.set_sp5_to_header(false);
            b.set_use_debug_header(false);
        });
        Ok(())
    }
}

impl NotificationHandler for ServerImpl {
    fn current_notification_mask(&self) -> u32 {
        notifications::TIMER_MASK | notifications::SEQ_IRQ_MASK
    }

    fn handle_notification(&mut self, bits: userlib::NotificationBits) {
        // Check the actual status of the GPIO pin to determine if we must
        // handle the sequencer IRQ, rather than the status of the notification
        // bit.
        //
        // This is necessary because the STM32 external interrupt (EXTI)
        // peripheral, which produces interrupts from GPIO pin states, cannot
        // produce level-triggered interrupts (only edge-triggered). Therefore,
        // we receive a notification when the pin is asserted, but we do not
        // receive a subsequent notification if it *remains* asserted. The
        // `handle_sequencer_interrupts` function will clear (acknowledge) any
        // interrupt flags that it observes to be set in the FPGA's interrupt
        // flags register (IFR), but because these flags are set based on the
        // state of multiple signals routed to the FPGA, it is always possible
        // that additional flags will be set *after* we have read the interrupt
        // flags.
        //
        // To compensate for this, we are about to call
        // `handle_sequencer_interrupt` a few times in a loop, in case any flags
        // are set after we have read the register the first time. Naively, we
        // would loop until the IRQ pin is deasserted. However, in the event
        // that the IRQ pin *never* clears, that would result in an infinite
        // loop, starving other lower-priority tasks. Therefore, we only loop a
        // few times here, even if the IRQ is still asserted. If it remains
        // asserted after a few iterations, we shall set a 10 ms timer to ensure
        // that we are notified again shortly, giving other tasks an opportunity
        // to run. When that timer fires, we will land here again.
        //
        // Therefore, we may arrive here *without* actually having received a
        // notification with `notificatios::SEQ_IRQ_MASK` actually set, but with
        // the IRQ pin still asserted. In that case, we still wish to perform
        // the same interrupt-handling that we would do if the EXTI notification
        // was posted.
        if self.is_seq_irq_asserted() {
            let state = self.log_state_registers();
            ringbuf_entry!(Trace::SequencerInterrupt {
                our_state: self.state,
                seq_state: state.seq,
                // Were we notified for the first time, or are we continuing to
                // handle an ongoing assertion of the IRQ pin?
                notified: bits
                    .check_notification_mask(notifications::SEQ_IRQ_MASK),
            });

            // Read the IFR register and handle any pending interrupts. We will
            // loop a few times here in case additional bits are set whilst we
            // were handling previous ones, but only do this a few times to
            // avoid an infinite loop. In the (unlikely!) case that the IRQ is
            // still asserted after three iterations of this, we will be back in
            // 10ms to continue handling any additional interrupt flags, so
            // don't worry.
            //
            // N.B. that 3 is chosen completely arbitrarily
            for _ in 0..3 {
                self.handle_sequencer_interrupt();
                if !self.is_seq_irq_asserted() {
                    // We're done here!
                    break;
                }
            }

            // Record whether or not our antics have cleared the IRQ.
            ringbuf_entry!(Trace::SequencerIrqAsserted(
                self.is_seq_irq_asserted()
            ));
        }

        if !bits.has_timer_fired(notifications::TIMER_MASK) {
            return;
        }
        let state = self.log_state_registers();
        use fmc_sequencer::{nic_api_status::NicSm, seq_api_status::A0Sm};

        // Detect when the NIC comes online
        // TODO: should we handle the NIC powering down while the main CPU
        // power remains up?
        if self.state == PowerState::A0 && state.nic == Ok(NicSm::Done) {
            self.set_state_impl(
                PowerState::A0PlusHP,
                StateChangeReason::InitialPowerOn,
            )
            .unwrap(); // this should be infallible
        }

        if self.vcore.is_still_faulted() {
            let vcore::Vrms {
                pwr_cont1,
                pwr_cont2,
            } = self.vcore.can_we_unmask_any_vrm_irqs_again(); // ...please?

            // okay, great!
            self.seq.ier.modify(|ier| {
                ier.set_pwr_cont1_to_fpga1_alert(pwr_cont1);
                ier.set_pwr_cont2_to_fpga1_alert(pwr_cont2);
            });
        }

        // If Hubris thinks the system is up, do some basic checks
        if matches!(self.state, PowerState::A0 | PowerState::A0PlusHP) {
            // Detect the FPGA powering off without us
            if state.seq != Ok(A0Sm::Done) {
                let now = sys_get_timer().now;
                ringbuf_entry!(Trace::UnexpectedPowerOff {
                    our_state: self.state,
                    seq_state: state.seq,
                    now,
                });
                self.log_pg_registers();
                diagnose::a0_fault(
                    &self.seq,
                    diagnose::DiagnoseReason::UnexpectedPowerOff,
                    now,
                );

                self.emergency_a2(StateChangeReason::Unknown);
            }
        }

        self.poke_timer();
    }
}

////////////////////////////////////////////////////////////////////////////////

ereports::declare_ereporter! {
    pub(crate) struct Ereporter<SeqEreport> {
        PmbusAlert(ereports::pwr::PmbusAlert<vcore::Rail, { REFDES_LEN }>),
        Bmr491MitigationFailure(
            ereports::pwr::Bmr491MitigationFailure<{ REFDES_LEN }>
        ),
        Thermtrip(ereports::cpu::Thermtrip),
        Smerr(ereports::cpu::Smerr),
        UnsupportedCpu(ereports::cpu::UnsupportedCpu<3, 4>),
        CpuMissing(ereports::cpu::CpuMissing),
    }
}

static HOST_CPU_REFDES: ereports::cpu::HostCpuRefdes =
    ereports::cpu::HostCpuRefdes {
        refdes: fixedstr::FixedString::from_str("P0"),
        dev_id: fixedstr::FixedString::from_str("sp5-host-cpu"),
    };

////////////////////////////////////////////////////////////////////////////////

mod idl {
    use drv_cpu_seq_api::StateChangeReason;
    include!(concat!(env!("OUT_DIR"), "/server_stub.rs"));
}

mod generated {
    include!(concat!(env!("OUT_DIR"), "/cosmo_metro_fpga.rs"));
}

mod fmc_periph {
    include!(concat!(env!("OUT_DIR"), "/fmc_periph.rs"));
}
use fmc_periph::sequencer as fmc_sequencer;

include!(concat!(env!("OUT_DIR"), "/notifications.rs"));
include!(concat!(env!("OUT_DIR"), "/gpio_irq_pins.rs"));
