// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the terms found in the LICENSE file in the root of this source tree.

use crate::{constants, helper};
use anyhow::{Result, anyhow};
use log::debug;
use std::io::Write;
use std::{env, fs, io, process};

// TODO requires validation on any supported Linux distro (endorsed distros)
// If TMUX isn't available install it. If installation isn't possible make the user aware that tmux is required if the action 'chroot-cli' is selected
pub(crate) fn is_tmux_installed() -> Result<bool> {
    match helper::run_fun("tmux -V") {
        Ok(value) => { if value.is_empty() { Ok(false) } else { Ok(true) } },
        Err(_) => Ok(false),
    }
}

pub(crate) fn execute_chroot_cli() -> Result<()> {
    debug!("Executing chroot-cli");

    match env::set_current_dir(constants::RESCUE_ROOT) {
        Ok(_) => {}
        Err(e) => println!("Error in set current dir : {e}"),
    }

    // create a TMUX session which is used while one works directly in the chroot environment
    process::Command::new("tmux")
        .arg("new-session")
        .arg("-d")
        .arg("-s")
        .arg("rescue")
        .arg("chroot")
        .arg(constants::RESCUE_ROOT)
        .arg("/bin/bash")
        .spawn()?
        .wait()?;

    // Need to prepare the environment to make chroot a bit more safer
    process::Command::new("tmux")
        .arg("send-keys")
        .arg("-t")
        .arg("rescue")
        .arg(format!(". {}/safe-exit.sh", constants::ACTION_IMPL_DIR))
        .arg("Enter")
        .spawn()?
        .wait()?;

    process::Command::new("tmux")
        .arg("attach")
        .arg("-t")
        .arg("rescue")
        .spawn()?
        .wait()?;

    // Get out of constants::RESCUE_ROOT, otherwise umount isn't possible for RESCUE_ROOT
    match env::set_current_dir("/") {
        Ok(_) => {}
        Err(e) => println!("Error in set current dir : {e}"),
    }

    Ok(())
}

fn is_action_python_script(action_name: &str) -> bool {
    let file_name = format!("{}/{}-impl.py", constants::ACTION_IMPL_DIR, action_name);
    fs::metadata(file_name).is_ok()
}

pub(crate) fn requires_success(action_name: &str) -> bool {
    let action_name = action_name.trim();
    action_name.eq_ignore_ascii_case("nvme") || action_name.eq_ignore_ascii_case("initrd")
}

pub(crate) fn run_repair_script(action_name: &str) -> Result<()> {
    let require_success = requires_success(action_name);
    match env::set_current_dir(constants::RESCUE_ROOT) {
        Ok(_) => {}
        Err(e) if require_success => return Err(e.into()),
        Err(e) => println!("Error in set current dir : {e}"),
    }

    let file_name = if is_action_python_script(action_name) {
        format!("{}/{}-impl.py", constants::ACTION_IMPL_DIR, action_name)
    } else {
        format!("{}/{}-impl.sh", constants::ACTION_IMPL_DIR, action_name)
    };

    let command = format!("chmod 500 {}", file_name);
    let permission_result = helper::run_cmd(&command);
    if require_success && permission_result.is_err() {
        env::set_current_dir("/")?;
    }
    permission_result?;

    println!("--- Action script output start ---");
    io::stdout().flush().unwrap();
    io::stderr().flush().unwrap();

    let status = process::Command::new("chroot")
        .arg(constants::RESCUE_ROOT)
        .arg("/bin/bash")
        .arg("-c")
        .arg(format!("{} 2>&1", file_name))
        .stdout(process::Stdio::inherit())
        .stderr(process::Stdio::inherit())
        .status();

    // Get out of constants::RESCUE_ROOT, otherwise umount isn't possible for RESCUE_ROOT
    match env::set_current_dir("/") {
        Ok(_) => {}
        Err(e) if require_success => return Err(e.into()),
        Err(e) => println!("Error in set current dir : {e}"),
    }

    let status = status?;
    io::stdout().flush().unwrap();
    io::stderr().flush().unwrap();
    println!("--- Action script output end (exit code: {}) ---", status.code().unwrap_or(-1));
    io::stdout().flush().unwrap();

    if require_success && !status.success() {
        let label = if action_name.trim().eq_ignore_ascii_case("nvme") { "NVMe" } else { "Initrd" };
        return Err(anyhow!(
            "{label} action failed with exit code {}",
            status.code().unwrap_or(-1)
        ));
    }
    Ok(())
}

pub(crate) fn is_action_available(action_name: &str) -> Result<bool> {
    let action_name = action_name.to_lowercase();
    if action_name == constants::CHROOT_CLI {
        return Ok(true);
    }

    let dircontent = fs::read_dir(constants::ACTION_IMPL_DIR)?;
    for item in dircontent {
        let dir_item = item?.path().display().to_string();
        let dir_item = dir_item.strip_prefix(&format!("{}/", constants::ACTION_IMPL_DIR)).unwrap_or_default().to_string();
        if dir_item == format!("{action_name}-impl.sh") || dir_item == format!("{action_name}-impl.py") {
            return Ok(true);
        }
    }
    Ok(false)
}
