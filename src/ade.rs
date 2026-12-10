// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the terms found in the LICENSE file in the root of this source tree.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::process::Command;

use crate::cli::CliInfo;
use crate::constants;
use crate::discovery;
use crate::distro;
use crate::distro::PartInfo;
use crate::helper;
use crate::mount;
use crate::telemetry;
use anyhow::{Context, Result};
use log::debug;
use log::error;
use log::info;

enum Mountpoint {
    Mounted,
    NotMounted,
}

fn is_mountpoint(mountdir: &str) -> Result<Mountpoint> {
    let res = Command::new("mountpoint")
        .arg("-q")
        .arg(mountdir)
        .status()?;

    match res.success() {
        true => Ok(Mountpoint::Mounted),
        false => Ok(Mountpoint::NotMounted),
    }
}

pub(crate) fn prepare_ade_environment(
    cli_info: &mut CliInfo,
    partitions: &[PartInfo],
    boot_partition: i32,
) -> Result<bool> {
    let is_repair_vm = helper::is_repair_vm_imds()?;

    if is_repair_vm {
        match is_mountpoint(constants::INVESTIGATEROOT_DIR) {
            Ok(Mountpoint::Mounted) => {
                // With this validation we are running in a vm_repair which has automatically mounted the encrypted disk
                // ALAR requires to modify this setup
                modify_existing_ade_setup(partitions, cli_info, boot_partition)?;
                Ok(true)
            }
            Ok(Mountpoint::NotMounted) => {
                // We are running in a vm_repair but the encrypted disk is not mounted. This condition may happen after a repair vm got restarted
                mount_ade_manually(partitions, cli_info, boot_partition)?;
                Ok(true)
            }
            Err(e) => {
                error!("Error checking mountpoint: {e}");
                process::exit(1);
            }
        }
    } else {
        // This is the case when another VM is used to recover the encrypted disk
        println!("Not running in a repair VM context");
        if cli_info.ade_password.is_empty() {
            match read_pass_phrase_file() {
                Ok(_) => {
                    // BEK device is available and the password can be read from it
                    mount_ade_manually(partitions, cli_info, boot_partition)?;
                    Ok(true)
                }
                Err(e) => {
                    error!("Error reading the pass phrase file  {e} from the BEK disk");
                    error!("Please provide the password in base64 format to decrypt the disk.");
                    process::exit(1);
                }
            }
        } else {
            // The password is passed over to ALAR. We can use the password to mount the disk and proceed with the recovery process
            mount_ade_manually(partitions, cli_info, boot_partition)?;
            Ok(true)
        }
    }
}

/**
 The function modify_existing_ade_setup is used when ALAR is running in a repair VM context.
 This function relies on an existent BEK partition from which the password can be read.
*/
fn modify_existing_ade_setup(
    partitions: &[PartInfo],
    cli_info: &mut CliInfo,
    boot_partition: i32,
) -> Result<()> {
    enable_encrypted_partition(cli_info, partitions, boot_partition, true)?;
    let is_lvm = discovery::decrypted_filesystem("/dev/mapper/osencrypt")? == "LVM2_member";
    mount::umount(constants::INVESTIGATEROOT_DIR, true)?;
    if is_lvm {
        discovery::checked_output("vgchange", &["-an", constants::RESCUE_ROOTVG])?;
    }
    discovery::checked_output("cryptsetup", &["close", "osencrypt"])?;

    enable_encrypted_partition(cli_info, partitions, boot_partition, false)?;
    Ok(())
}

fn mount_ade_manually(
    partitions: &[PartInfo],
    cli_info: &mut CliInfo,
    boot_partition: i32,
) -> Result<()> {
    info!("Mounting ADE encrypted disk manually");
    info!("Partitions: {:#?}", partitions);

    enable_encrypted_partition(cli_info, partitions, boot_partition, false)?;
    Ok(())
}

fn create_rescue_bek_dir() -> Result<()> {
    let command = format!("mkdir -p {}", constants::RESCUE_BEK);

    helper::run_cmd(&command).inspect_err(|open_error| {
        error!("Failed to create the BEK directory: {open_error}");
    })?;

    Ok(())
}

fn create_rescue_bek_boot() -> Result<()> {
    let command = format!("mkdir -p {}", constants::RESCUE_BEK_BOOT);
    helper::run_cmd(&command).inspect_err(|open_error| {
        error!("Failed to create the BEK boot directory: {open_error}");
    })?;

    Ok(())
}

pub(crate) fn find_root_partition_number(partitions: &[PartInfo]) -> Result<i32> {
    let root_device = partitions
        .iter()
        .find(|part| part.fstype == "crypt?");
    Ok(root_device
        .context("No confirmed ADE root partition was selected")?
        .number)
}

fn mount_bek_volume() -> Result<()> {
    create_rescue_bek_dir()?;
    let bek_volume = match helper::run_fun("blkid -t LABEL='BEK VOLUME' -o device") {
        Ok(device) => {
            debug!("BEK volume details: {device}");
            device
        }
        Err(e) => {
            error!("blkid raised an error : {e}");
            error!("Please set the password manually and run ALAR with the option :  --ade-password <password>");
            process::exit(1);
        }
    };
    if bek_volume.is_empty() {
        error!("There is no BEK VOLUME attached to the VM");
        error!("Please get the password manually and run ALAR with the option :  --ade-password <password>");
        process::exit(1);
    };

    mount::mount(bek_volume.trim(), constants::RESCUE_BEK, "", false)?;
    if !Path::new(constants::RESCUE_BEK_LINUX_PASS_PHRASE_FILE_NAME).exists() {
        error!("The pass phrase file doesn't exist. Please restart the VM to get the file LinuxPassPhraseFileName automatically created.");
        mount::umount(constants::RESCUE_BEK, false)?;
        process::exit(1);
    }
    Ok(())
}

fn umount_bek_volume() -> Result<()> {
    mount::umount(constants::RESCUE_BEK, false)?;
    Ok(())
}

fn read_pass_phrase_file() -> Result<String> {
    mount_bek_volume()?;
    let pass_phrase_file = fs::read_to_string(constants::RESCUE_BEK_LINUX_PASS_PHRASE_FILE_NAME)?;
    umount_bek_volume()?;
    Ok(pass_phrase_file)
}

fn mount_boot_partition(cli_info: &CliInfo, boot_partition_number: i32) -> Result<(PathBuf, bool)> {
    let boot_partition_path = format!(
        "{}{}",
        helper::get_recovery_disk_path(cli_info),
        boot_partition_number
    );
    if let Some(existing) = discovery::existing_mount(&boot_partition_path)? {
        return Ok((existing, false));
    }
    let filesystem = discovery::filesystem(&boot_partition_path)?;
    create_rescue_bek_boot()?;
    discovery::mount_read_only(
        &boot_partition_path,
        constants::RESCUE_BEK_BOOT,
        &filesystem,
    )?;
    Ok((PathBuf::from(constants::RESCUE_BEK_BOOT), true))
}

fn create_pass_phrase_file(phrase: &str) -> Result<()> {
    fs::write(constants::RESCUE_TMP_LINUX_PASS_PHRASE_FILE_NAME, phrase)?;
    Ok(())
}

fn enable_encrypted_partition(
    cli_info: &mut CliInfo,
    partitions: &[distro::PartInfo],
    boot_partition: i32,
    test_key_only: bool,
) -> Result<()> {
    let partition_path = helper::get_recovery_disk_path(cli_info);
    let root_partiton_number = find_root_partition_number(partitions)?;

    let key_file = if cli_info.ade_password.is_empty() {
        // we verified earlier that the BEK does exists and is readable
        mount_bek_volume()?;
        constants::RESCUE_BEK_LINUX_PASS_PHRASE_FILE_NAME
    } else {
        create_pass_phrase_file(&cli_info.ade_password)?;
        constants::RESCUE_TMP_LINUX_PASS_PHRASE_FILE_NAME
    };

    let status = (|| -> Result<process::ExitStatus> {
        let (boot_root, owns_boot_mount) = mount_boot_partition(cli_info, boot_partition)?;
        let mut command = Command::new("cryptsetup");
        command.arg("luksOpen");
        if test_key_only {
            command.arg("--test-passphrase");
        }
        command
            .args(["--key-file", key_file, "--header"])
            .arg(boot_root.join("luks/osluksheader"))
            .arg(format!("{partition_path}{root_partiton_number}"));
        if !test_key_only {
            command.arg("rescueencrypt");
        }
        let status = command
            .status()
            .context("Cannot execute cryptsetup to open the recovery root");
        if owns_boot_mount {
            mount::umount(constants::RESCUE_BEK_BOOT, false)?;
        }
        status
    })();
    let key_cleanup = if cli_info.ade_password.is_empty() {
        umount_bek_volume()
    } else {
        if !test_key_only || !status.as_ref().is_ok_and(|status| status.success()) {
            cli_info.clear_password();
        }
        fs::remove_file(constants::RESCUE_TMP_LINUX_PASS_PHRASE_FILE_NAME)
            .context("Cannot remove the temporary ADE passphrase file")
    };
    key_cleanup?;

    match status {
        Ok(status) => {
            debug!("luksopen status: {}", &status);
            if status.success() {
                debug!("luksopen success");
            } else {
                debug!("luksopen failed");
                telemetry::send_envelope(&telemetry::create_exception_envelope(telemetry::SeverityLevel::Error,
                    "ALAR EXCEPTION",
                     "Enabeling the encrypted device isn't possible.",
                     "enable_encrypted_partition() -> cryptsetup luksOpen raised an error",
                     cli_info,
                     &distro::Distro::default(),
                )).ok();
                error!("Error: Enabeling the encrypted device isn't possible. Please verify that the passphrase is correct. ALAR needs to stop.");
                process::exit(1);
            }
        }
        Err(e) => {
            error!("Error: Enabeling the encrypted device isn't possible. ALAR needs to stop. Error detail is: {e}");
            telemetry::send_envelope(&telemetry::create_exception_envelope(telemetry::SeverityLevel::Error,
                "ALAR EXCEPTION",
                 "Enabeling the encrypted device isn't possible.",
                 "enable_encrypted_partition() -> cryptsetup luksOpen raised an error",
                 cli_info,
                 &distro::Distro::default(),
            )).ok();
            process::exit(1);
        }
    }
    Ok(())
}

pub(crate) fn ade_importvg() -> Result<()> {
    debug!("Inside ade_importvg");

    // Does the recover VM use LVM as well?
    if Path::new("/dev/rootvg").is_dir() {
        info!("Importing the rescuevg");

        let vgimportclone = format!(
            "vgimportclone -n rescuevg {}; vgchange -ay rescuevg;vgscan --mknodes",
            constants::ADE_OSENCRYPT_PATH
        );

        helper::run_cmd(&vgimportclone).inspect_err(|open_error| {
            error!("Failed to import the VG: {open_error}");
        })?;

        ade_rename_rootvg()?;
    } else {
        let command = "vgchange -ay rootvg;vgscan --mknodes";
        helper::run_cmd(command).inspect_err(|open_error| {
            error!("Failed to activate the rootvg VG : {open_error}");
        })?;
    };

    Ok(())
}

pub(crate) fn ade_rename_rootvg() -> Result<()> {
    debug!("Renaming the rootvg to oldvg and the rescuevg to rootvg");
    let command = "vgrename rootvg oldvg; vgrename rescuevg rootvg";
    helper::run_cmd(command).inspect_err(|open_error| {
        error!("Failed to rename the ADE VG: {open_error}");
    })?;

    Ok(())
}

pub(crate) fn ade_lvm_cleanup() -> Result<()> {
    let command = if Path::new("/dev/oldvg").is_dir() {
        "vgchange -an rootvg; cryptsetup close rescueencrypt;vgrename oldvg rootvg"
    } else {
        "vgchange -an rootvg; cryptsetup close rescueencrypt"
    };

    helper::run_cmd(command).inspect_err(|open_error| {
        error!("Failed to cleanup the ADE VG: {open_error}");
    })?;

    Ok(())
}

pub(crate) fn close_rescueencrypt() -> Result<()> {
    // Get out of constants::RESCUE_ROOT, otherwise umount isn't possible for RESCUE_ROOT
    match env::set_current_dir("/") {
        Ok(_) => {}
        Err(e) => println!("Error in set current dir : {e}"),
    }

    //mount::umount(constants::RESCUE_ROOT, true)?;
    let command = "cryptsetup close rescueencrypt";
    helper::run_cmd(command).inspect_err(|open_error| {
        error!("Failed to close rescueencrypt: {open_error}");
    })?;

    Ok(())
}

pub(crate) fn probe_owned_recovery_root() -> Result<String> {
    close_on_failed_probe(
        discovery::decrypted_filesystem(constants::ADE_OSENCRYPT_PATH),
        close_rescueencrypt,
    )
}

fn close_on_failed_probe(
    signature: Result<String>,
    close: impl FnOnce() -> Result<()>,
) -> Result<String> {
    signature.map_err(|probe_error| match close() {
        Ok(()) => probe_error,
        Err(close_error) => probe_error.context(format!(
            "Cannot close the newly opened recovery mapping: {close_error:#}"
        )),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::anyhow;

    #[test]
    fn rejected_owned_root_closes_mapping_and_preserves_probe_error() {
        let mut mapping_open = true;
        let error = close_on_failed_probe(Err(anyhow!("unsupported signature")), || {
            mapping_open = false;
            Ok(())
        })
        .unwrap_err();
        assert!(!mapping_open);
        assert_eq!(error.to_string(), "unsupported signature");

        let error = close_on_failed_probe(Err(anyhow!("probe failed")), || {
            Err(anyhow!("mapping busy"))
        })
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("probe failed"));
        assert!(message.contains("mapping busy"));

        let signature = close_on_failed_probe(Ok("LVM2_member".into()), || {
            panic!("a supported mapping must remain open")
        })
        .unwrap();
        assert_eq!(signature, "LVM2_member");
    }
}
