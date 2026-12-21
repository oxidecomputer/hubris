// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::path::PathBuf;

use anyhow::{Result, bail};
use clap::Parser;
use xtask::cli;

fn main() -> Result<()> {
    // Check whether we're running from the right directory
    if let Ok(root_path) = std::env::var("CARGO_MANIFEST_DIR") {
        // This is $HUBRIS_DIR/build/xtask/, so we pop twice to get the Hubris
        // root directory, then compare against our working directory.
        let root_path = PathBuf::from(root_path);
        let hubris_dir = root_path.parent().unwrap().parent().unwrap();
        let current_dir = std::env::current_dir()?;
        if hubris_dir.canonicalize()? != current_dir.canonicalize()? {
            bail!(
                "`cargo xtask` must be run from root directory of Hubris repo"
            );
        }
    }

    cli::run(cli::Xtask::parse())
}
