// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Host-only test driver, standing in for humility and hiffy used in on-target
//! testing.
//!
//! Performs a system reset (kernel exit 0) if every case passed.
//! Performs a `halt()` (kernel exit 1) if any case failed.

use test_api::{RunnerOp, SuiteOp, TestResult};
use userlib::{hl, kipc, sys_get_timer, sys_send, task_slot};
use zerocopy::IntoBytes;

task_slot!(SUITE, suite);
task_slot!(RUNNER, runner);

/// Ticks a case may run before we count it as hung. Ideally lower than
/// `--timeout`, and reports better errors on which case was the problem vs a
/// whole-suite hang.
const CASE_TIMEOUT: u64 = 10_000;

fn main() -> ! {
    let mut count = 0u32;
    let (rc, _) = sys_send(
        SUITE.get_task_id(),
        SuiteOp::CaseCount as u16,
        &[],
        count.as_mut_bytes(),
        &[],
    );
    assert_eq!(rc, 0);

    let mut failed = 0;
    for idx in 0..count as usize {
        let ok = run_case(idx);
        eprintln!("driver: case {idx}: {}", if ok { "ok" } else { "FAILED" });
        failed += usize::from(!ok);
    }
    if failed == 0 {
        eprintln!("driver: all {count} cases passed");
        kipc::system_restart()
    } else {
        eprintln!("driver: {failed} of {count} cases failed");
        hl::halt()
    }
}

/// Runs one case, returning whether it passed.
fn run_case(idx: usize) -> bool {
    kipc::reinit_task(SUITE.get_task_index().into(), true);
    let (rc, _) = sys_send(
        SUITE.get_task_id(),
        SuiteOp::RunCase as u16,
        (idx as u32).as_bytes(),
        &mut [],
        &[],
    );
    if rc != 0 {
        return false;
    }

    let deadline = sys_get_timer().now + CASE_TIMEOUT;
    loop {
        let mut result = 0u32;
        let (rc, _) = sys_send(
            RUNNER.get_task_id(),
            RunnerOp::TestResult as u16,
            &[],
            result.as_mut_bytes(),
            &[],
        );
        match TestResult::try_from(result) {
            _ if rc != 0 => return false,
            Ok(TestResult::Success) => return true,
            Ok(TestResult::NotDone) if sys_get_timer().now < deadline => {
                hl::sleep_for(1)
            }
            _ => return false,
        }
    }
}
