// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.
//
//
// For the STM32H7xx, see ARMv7-M Architecture Reference Manual
// Part 3 Debug Arch.
// https://developer.arm.com/documentation/ddi0403/d/Debug-Architecture?lang=en

use bitflags::bitflags;
use userlib::FromPrimitive;

pub trait DpAddressable {
    /// Address for accessing a DP Register
    const ADDRESS: u32;
}

// RW   0x00000000    Debug Halting Control and Status Register
// Some DHCSR bits have different read vs. write meanings
// Specifically, the MAGIC value enables writing other control bits
// but some of those bits are status bits when read.
bitflags! {
    #[derive(PartialEq, Eq, Copy, Clone)]
    pub struct Dhcsr: u32 {
        // At least one reset since last DHCSR read. clear on read.
        const S_RESET_ST = 1 << 25;
        const S_RETIRE_ST = 1 << 24;
        const S_LOCKUP = 1 << 19;
        const S_SLEEP = 1 << 18;
        const S_HALT = 1 << 17;
        const S_REGRDY = 1 << 16;

        // Magic number allows setting C_* bits.
        const DBGKEY = 0xA05F << 16;

        const C_SNAPSTALL = 1 << 5;
        const C_MASKINTS = 1 << 3;
        const C_STEP = 1 << 2;
        const C_HALT = 1 << 1;
        const C_DEBUGEN = 1 << 0;
        const _ = !0;
    }
}

impl From<u32> for Dhcsr {
    fn from(v: u32) -> Self {
        Self::from_bits_retain(v)
    }
}

impl DpAddressable for Dhcsr {
    const ADDRESS: u32 = 0xE000EDF0;
}

impl Dhcsr {
    pub const fn halt() -> Self {
        Self::DBGKEY.union(Self::C_HALT).union(Self::C_DEBUGEN)
    }
    /// Clear C_HALT while keeping debug control.
    pub const fn resume() -> Self {
        Self::DBGKEY.union(Self::C_DEBUGEN)
    }
    pub const fn end_debug() -> Self {
        Self::DBGKEY
    }

    /// Checks if the CPU has entered the halt state.
    pub fn is_halted(self) -> bool {
        self & Self::S_HALT == Self::S_HALT
    }
    /// Checks if the CPU has halted AND there has been no sign the
    /// CPU has started running since the CPU last halted. This is
    /// designed to catch potential issues where the CPU started
    /// and then stopped again.
    pub fn is_still_halted(self) -> bool {
        self & (Self::S_HALT | Self::S_RESET_ST | Self::S_RETIRE_ST)
            == Self::S_HALT
    }
    pub fn is_regrdy(self) -> bool {
        self & Self::S_REGRDY == Self::S_REGRDY
    }
    // Just to document the remaining bit:
    // pub fn is_lockup(self) -> bool {
    //     self & Self::S_LOCKUP == Self::S_LOCKUP
    // }
}

// Debug Core Register Selector Register
pub const DCRSR: u32 = 0xE000EDF4;
// Debug Core Register Data Register
pub const DCRDR: u32 = 0xE000EDF8;

// DEMCR RW   0x00000000    Debug Exception and Monitor Control Register
bitflags! {
    #[derive(PartialEq, Eq, Copy, Clone)]
    pub struct Demcr: u32 {
        const TRCENA = 1 << 24;
        const MON_EN = 1 << 16;
        const VC_HARDERR = 1 << 10;
        const VC_INTERR = 1 << 9;
        const VC_BUSERR = 1 << 8;
        const VC_STATERR = 1 << 7;
        const VC_CHKERR = 1 << 6;
        const VC_NOCPERR = 1 << 5;
        const VC_MMERR = 1 << 4;
        const VC_CORERESET = 1 << 0;
    }
}

impl DpAddressable for Demcr {
    const ADDRESS: u32 = 0xE000EDFC;
}

impl Demcr {
    /// Halt on reset, with the DWT's registers accessible.
    pub const fn measuring() -> Self {
        Self::VC_CORERESET.union(Self::TRCENA)
    }
}

// Armv7-M Arch. Ref. Manual - C1.6.1 Debug Fault Status Register
// RW   Init: 0x00000000[on power-on reset only]
bitflags! {
    #[derive(PartialEq, Eq, Copy, Clone)]
    pub struct Dfsr: u32 {
        // Assertion of an external debug request
        const EXTERNAL = 1 << 4;
        // Vector catch triggered
        const VCATCH = 1 << 3;
        // At least one DWT event
        const DWTTRAP = 1 << 2;
        // Breakpoint
        const BKPT = 1 << 1;
        // Halt request debug event.
        // • A C_HALT or C_STEP request, triggered by a write to the DHCSR,
        //   see Debug Halting Control and Status Register, DHCSR.
        // • A step request triggered by setting DEMCR.MON_STEP to 1,
        //   see Debug monitor stepping on page C1-696.
        const HALTED = 1 << 0;
        const _ = !0;
    }
}

impl DpAddressable for Dfsr {
    const ADDRESS: u32 = 0xE000ED30;
}

impl Dfsr {
    pub fn _is_faulted(self) -> bool {
        (self
            & (Self::EXTERNAL
                | Self::VCATCH
                | Self::DWTTRAP
                | Self::BKPT
                | Self::HALTED))
            .bits()
            != 0
    }
    pub const fn events() -> Self {
        Self::EXTERNAL
            .union(Self::VCATCH)
            .union(Self::DWTTRAP)
            .union(Self::BKPT)
            .union(Self::HALTED)
    }
}

// See Armv7-M Architecture Reference Manual - C1.6.3 - REGSEL
#[derive(PartialEq, Copy, Clone, FromPrimitive)]
#[repr(u16)]
pub enum Reg {
    R0 = 0b0000000,
    R1 = 0b0000001,
    R2 = 0b0000010,
    R3 = 0b0000011,
    R4 = 0b0000100,
    R5 = 0b0000101,
    R6 = 0b0000110,
    R7 = 0b0000111,
    R8 = 0b0001000,
    R9 = 0b0001001,
    R10 = 0b0001010,
    R11 = 0b0001011,
    R12 = 0b0001100,
    Sp = 0b0001101,
    Lr = 0b0001110,
    Dr = 0b0001111, // DebugReturnAddress, see C1-704
    Xpsr = 0b0010000,
    Msp = 0b0010001,   // Main stack pointer
    Psp = 0b0010010,   // Process stack pointer
    Cfbp = 0b0010100, // [31:24] CONTROL, [23:15] FAULTMASK, [15:8] BASEPRI, [7:0] PRIMASK
    Fpscr = 0b0100001, // Floating Point Status and Control Register
    S0 = 0b1000000,
    S1 = 0b1000001,
    S2 = 0b1000010,
    S3 = 0b1000011,
    S4 = 0b1000100,
    S5 = 0b1000101,
    S6 = 0b1000110,
    S7 = 0b1000111,
    S8 = 0b1001000,
    S9 = 0b1001001,
    S10 = 0b1001010,
    S11 = 0b1001011,
    S12 = 0b1001100,
    S13 = 0b1001101,
    S14 = 0b1001110,
    S15 = 0b1001111,
    S16 = 0b1010000,
    S17 = 0b1010001,
    S18 = 0b1010010,
    S19 = 0b1010011,
    S20 = 0b1010100,
    S21 = 0b1010101,
    S22 = 0b1010110,
    S23 = 0b1010111,
    S24 = 0b1011000,
    S25 = 0b1011001,
    S26 = 0b1011010,
    S27 = 0b1011011,
    S28 = 0b1011100,
    S29 = 0b1011101,
    S30 = 0b1011110,
    S31 = 0b1011111,
}

pub const _ICSR: u32 = 0xE000ED04;
pub const VTOR: u32 = 0xE000ED08;

// Cortex-M7 TRM (DDI 0489D) Tables 9-7 and 11-1
pub const FP_CTRL: u32 = 0xE0002000;

/// The core's Data Watchpoint and Trace unit
///
/// See the Armv7-M ARM C1.8 ("The Data Watchpoint and Trace unit").
/// The STM32H7 has four comparators.
pub mod dwt {
    pub const COMPARATORS: usize = 4;

    pub const CTRL: u32 = 0xE0001000;
    pub const COMP: [u32; COMPARATORS] =
        [0xE0001020, 0xE0001030, 0xE0001040, 0xE0001050];
    pub const MASK: [u32; COMPARATORS] =
        [0xE0001024, 0xE0001034, 0xE0001044, 0xE0001054];
    pub const FUNCTION: [u32; COMPARATORS] =
        [0xE0001028, 0xE0001038, 0xE0001048, 0xE0001058];

    // `NUMCOMP` is `DWT_CTRL[31:28]`, number of supported comparators.
    pub const CTRL_NUMCOMP_SHIFT: u32 = 28;
    // `FUNCTION` is `DWT_FUNCTIONn[3:0]`.
    pub const FUNCTION_FUNCTION: u32 = 0b1111;
    // DWT_FUNCTIONn[3:0] of `0b0100` generates PC watchpoint debug event,
    // which halts the core when `C_DEBUGEN` is set.
    pub const FUNCTION_PC_MATCH: u32 = 0b0100;
    // `MATCHED` is `DWT_FUNCTIONn[24]`. Set when a comparator match occurs,
    // cleared when read.
    pub const FUNCTION_MATCHED: u32 = 1 << 24;
    // `MASK` is `DWT_MASKn[4:0]`. This is 0..32, as it describes the number of
    // LSBs to ignore.
    pub const MASK_MASK: u32 = 0x1F;
}

/// The core's Cross Trigger Interface, whose outputs can halt and restart it
///
/// See the Cortex-M7 TRM chapter 10 and RM0433 §60.5.3, "Cross trigger interfaces".
pub mod cti {
    // RM0433, "Cortex-M7 processor ROM table".
    const BASE: u32 = 0xE0043000;
    pub const CONTROL: u32 = BASE;
    pub const INTACK: u32 = BASE + 0x010;
    pub const APPCLEAR: u32 = BASE + 0x018;
    pub const TRIGOUTSTATUS: u32 = BASE + 0x134;
    // In integration mode, this drives the outputs directly
    pub const ITTRIGOUT: u32 = BASE + 0xEE8;
    pub const ITCTRL: u32 = BASE + 0xF00;
    pub const DEVTYPE: u32 = BASE + 0xFCC;

    /// Number of trigger inputs and outputs
    pub const TRIGGERS: usize = 8;

    /// `INEN[n]` connects trigger input n to any of the 4 CTI channels, one bit
    /// per channel.
    pub const INEN: [u32; TRIGGERS] = [
        BASE + 0x020,
        BASE + 0x024,
        BASE + 0x028,
        BASE + 0x02C,
        BASE + 0x030,
        BASE + 0x034,
        BASE + 0x038,
        BASE + 0x03C,
    ];

    /// `OUTEN[n]` connects any of the 4 CTI channels to trigger output n, one
    /// bit per channel.
    pub const OUTEN: [u32; TRIGGERS] = [
        BASE + 0x0A0,
        BASE + 0x0A4,
        BASE + 0x0A8,
        BASE + 0x0AC,
        BASE + 0x0B0,
        BASE + 0x0B4,
        BASE + 0x0B8,
        BASE + 0x0BC,
    ];
}
