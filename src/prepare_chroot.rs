// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the terms found in the LICENSE file in the root of this source tree.

use crate::cli;
use crate::constants;
use crate::distro;
use crate::distro::LogicalVolumesType;
use crate::distro::PartInfo;
use crate::helper;
use crate::mount;
use crate::telemetry;
use anyhow::{Context, Result};
use log::debug;
use std::collections::HashMap;
use std::env;
use std::fs;

pub(crate) fn prepare_chroot(distro: &distro::Distro, cli: &cli::CliInfo) -> Result<()> {
    let mut partition_details: HashMap<&str, &PartInfo> = HashMap::new();

    mount_required_partitions(distro, cli, &mut partition_details)?;
    mkdir_support_filesystems()?;
    mount_support_filesystems()?;
    set_environment(distro, cli, partition_details);
    Ok(())
}

fn convert_bool(state: bool) -> String {
    if state {
        "true".to_string()
    } else {
        "false".to_string()
    }
}

fn get_distro_kind(distro: &distro::Distro) -> distro::DistroKind {
    match distro.distro_name_version.name.as_str() {
        s if s.contains("Ubuntu") => distro::DistroKind {
            distro_type: distro::DistroType::Ubuntu,
            distro_subtype: distro::DistroSubType::None,
        },
        s if s.contains("Debian") => distro::DistroKind {
            distro_type: distro::DistroType::Debian,
            distro_subtype: distro::DistroSubType::None,
        },
        s if s.contains("Red Hat") => distro::DistroKind {
            distro_type: distro::DistroType::RedHat,
            distro_subtype: distro::DistroSubType::None,
        },
        s if s.contains("Oracle Linux") => distro::DistroKind {
            distro_type: distro::DistroType::RedHat,
            distro_subtype: distro::DistroSubType::OracleLinux,
        },
        s if s.contains("SLES") => distro::DistroKind {
            distro_type: distro::DistroType::Suse,
            distro_subtype: distro::DistroSubType::None,
        },
        s if s.contains("Azure Linux") => distro::DistroKind {
            distro_type: distro::DistroType::AzureLinux,
            distro_subtype: distro::DistroSubType::None,
        },
        s if s.contains("Linux Mariner") => distro::DistroKind {
            distro_type: distro::DistroType::AzureLinux,
            distro_subtype: distro::DistroSubType::None,
        },
        s if s.contains("AlmaLinux") => distro::DistroKind {
            distro_type: distro::DistroType::RedHat,
            distro_subtype: distro::DistroSubType::AlmaLinux,
        },
        s if s.contains("Rocky Linux") => distro::DistroKind {
            distro_type: distro::DistroType::RedHat,
            distro_subtype: distro::DistroSubType::RockyLinux,
        },
        s if s.contains("CentOS") => distro::DistroKind {
            distro_type: distro::DistroType::RedHat,
            distro_subtype: distro::DistroSubType::CentOS,
        },
        _ => distro::DistroKind {
            distro_type: distro::DistroType::Undefined,
            distro_subtype: distro::DistroSubType::None,
        },
    }
}

pub fn set_environment(
    distro: &distro::Distro,
    cli_info: &cli::CliInfo,
    partitions: HashMap<&str, &PartInfo>,
) {
    let distroname = &distro.distro_name_version.name;
    let distroversion = &distro.distro_name_version.version_id;
    let distrokind = get_distro_kind(distro);
    debug!("Distro kind: {:?}", distrokind);

    unsafe {
        // some default values which can be always of help
        env::set_var("DISTRONAME", format!("'{}'", distroname.as_str()));
        env::set_var("DISTROVERSION", distroversion.as_str());
        env::set_var("isLVM", convert_bool(distro.is_lvm));
        env::set_var("ACTION_DIR", constants::ACTION_IMPL_DIR);
        env::set_var("ARCHITECTURE", distro.architecture);

        let disk_type = helper::what_disk_type(&helper::get_recovery_disk_path(cli_info))
            .unwrap_or(helper::DiskType::Scsi);
        let mut recovery_disk_path = helper::get_recovery_disk_path(cli_info);
        if matches!(disk_type, helper::DiskType::Nvme | helper::DiskType::Nbd) {
            let _ = recovery_disk_path.pop(); // remove the last character, we need the device name only.
            env::set_var("RECOVER_DISK_PATH", recovery_disk_path);
        } else {
            env::set_var("RECOVER_DISK_PATH", recovery_disk_path);
        }

        env::set_var(
            "OS_PARTITION",
            partitions.get("os").unwrap().number.to_string(),
        );

        if partitions.contains_key("boot") {
            env::set_var(
                "BOOT_PARTITION",
                partitions.get("boot").unwrap().number.to_string(),
            );
            env::set_var(
                "boot_part_path",
                format!(
                    "{}{}",
                    helper::get_recovery_disk_path(cli_info),
                    partitions.get("boot").unwrap().number
                ),
            );
        }

        if partitions.contains_key("efi") {
            env::set_var(
                "EFI_PARTITION",
                partitions.get("efi").unwrap().number.to_string(),
            );
            env::set_var(
                "efi_part_path",
                format!(
                    "{}{}",
                    helper::get_recovery_disk_path(cli_info),
                    partitions.get("efi").unwrap().number
                ),
            );
        }

        // Remove this variable because of security reasons
        env::remove_var("SUDO_COMMAND");
    }
    debug!("Distro name: {distroname}");
    debug!("Distro version: {distroversion}");

    fn set_script_vars(distro_type: &str, dkind: &distro::DistroKind) {
        debug!("Type {} detected", dkind.distro_type);
        unsafe {
            env::set_var(distro_type, convert_bool(true));
        }
        debug!("Subtype: {}", dkind.distro_subtype);
        unsafe {
            env::set_var("DISTROSUBTYPE", format!("{}", dkind.distro_subtype));
        }
    }

    match distrokind {
        dkind if dkind.distro_type == distro::DistroType::RedHat => {
            set_script_vars("isRedHat", &dkind);
        }
        dkind if dkind.distro_type == distro::DistroType::Ubuntu => {
            set_script_vars("isUbuntu", &dkind);
        }
        dkind if dkind.distro_type == distro::DistroType::Suse => {
            set_script_vars("isSuse", &dkind);
        }
        dkind if dkind.distro_type == distro::DistroType::AzureLinux => {
            set_script_vars("isAzureLinux", &dkind);
        }
        dkind if dkind.distro_type == distro::DistroType::Debian => {
            set_script_vars("isDebian", &dkind);
        }
        _ => unsafe {
            env::set_var("DISTROTYPE", "UNKNOWN");
            env::set_var("DISTROSUBTYPE", "UNKNOWN");
        },
    }
}

fn boot_partition(distro: &distro::Distro) -> Result<Option<&PartInfo>> {
    if let Some(number) = distro.ade_boot_partition {
        return Ok(Some(
            distro
                .partitions
                .iter()
                .find(|part| part.number == number)
                .context("The confirmed ADE boot partition is missing from recovery")?,
        ));
    }
    Ok(distro
        .partitions
        .iter()
        .find(|part| !part.contains_os && part.part_type != "EF00"))
}

fn mount_required_partitions<'a>(
    distro: &'a distro::Distro,
    cli: &cli::CliInfo,
    partitions: &mut HashMap<&str, &'a PartInfo>,
) -> Result<()> {
    let os_part = distro
        .partitions
        .iter()
        .find(|partition| partition.contains_os)
        .unwrap(); // unwrap is safe as we have always an OS partition
    partitions.insert("os", os_part);

    let efi_part = distro
        .partitions
        .iter()
        .find(|partition| partition.part_type == "EF00");
    if let Some(efi_part) = efi_part {
        partitions.insert("efi", efi_part);
    }

    let boot_part = boot_partition(distro)?;
    if let Some(boot_part) = boot_part {
        partitions.insert("boot", boot_part);
    }

    // A closure is required to build the correct path for the rescue disk
    let cl_get_rescue_disk_path = || -> String {
        if distro.is_ade {
            constants::ADE_OSENCRYPT_PATH.to_string()
        } else {
            format!(
                "{}{}",
                helper::get_recovery_disk_path(cli),
                partitions.get("os").unwrap().number
            )
        }
    };

    debug!("rescue_disk_path : {}", cl_get_rescue_disk_path());
    debug!("os_partition : {:?}", partitions.get("os"));
    debug!("efi_partition : {:?}", partitions.get("efi"));
    debug!("boot_partition : {:?}", partitions.get("boot"));

    // Create the rescue root directory
    mount::mkdir_rescue_root()?;

    // Mount each lv if we have them available
    // This does mount ADE and non ADE partitions/lvs
    if let LogicalVolumesType::Some(lv_set) = &partitions.get("os").unwrap().logical_volumes {
        // First mount the rootlv, otherwise we get mount errors if we continue with the wrong order
        lv_set
            .iter()
            .filter(|root_lv| root_lv.name == "rootvg-rootlv")
            .for_each(|root_lv| {
                let options = if root_lv.fstype == "xfs" {
                    "nouuid"
                } else {
                    ""
                };
                match mount::mount(
                    &format!("{}{}", "/dev/mapper/", root_lv.name),
                    constants::RESCUE_ROOT,
                    options,
                    false,
                ) {
                    Ok(()) => {}
                    Err(e) => {
                        let _ = helper::cleanup(distro, cli);
                        eprintln!(
                            "Unable to mount the logical volume : {} Error is: {}",
                            root_lv.name, e
                        );
                        std::process::exit(1);
                    }
                }
            });
        lv_set
            .iter()
            .filter(|volume| {
                volume.name == "rootvg-usrlv"
                    || volume.name == "rootvg-varlv"
                    || volume.name == "rootvg-tmplv"
            })
            .for_each(|lv| {
                let options = if lv.fstype == "xfs" { "nouuid" } else { "" };
                match mount::mount(
                    &format!("{}{}", "/dev/mapper/", lv.name),
                    &format!(
                        "{}{}",
                        constants::RESCUE_ROOT,
                        lv.name
                            .strip_prefix("rootvg-")
                            .unwrap()
                            .strip_suffix("lv")
                            .unwrap()
                    ),
                    options,
                    false,
                ) {
                    Ok(()) => {}
                    Err(e) => {
                        telemetry::send_envelope(&telemetry::create_exception_envelope(
                            telemetry::SeverityLevel::Error,
                            "ALAR EXCEPTION",
                            &format!("Unable to mount the logical volume : {}", lv.name),
                            "prepare_chroot() -> mount() raised an error",
                            cli,
                            distro,
                        ))
                        .ok();
                        eprintln!(
                            "Unable to mount the logical volume : {} Error is: {}",
                            lv.name, e
                        );
                        std::process::exit(1);
                    }
                }
            });
    } else {
        // RAW disks gets mounted here
        // mind the XFS double UUID issue
        let command = format!("lsblk -nf -o FSTYPE {}", cl_get_rescue_disk_path());
        let filesystem = helper::run_fun(&command)?;
        if filesystem.trim() == "xfs" {
            mount::mount(
                &cl_get_rescue_disk_path(),
                constants::RESCUE_ROOT,
                "nouuid",
                false,
            )?;
        } else {
            mount::mount(
                &cl_get_rescue_disk_path(),
                constants::RESCUE_ROOT,
                "",
                false,
            )?;
        }
    }

    // Even if we have an ADE encrpted disk the boot partition and the efi partition are not encrypted
    let rescue_disk_path = helper::get_recovery_disk_path(cli);

    // The order is again important. First /boot then /boot/efi
    // Verify also if we have a boot partition, Ubuntu doesn't have one for example
    if partitions.get("boot").is_some() {
        // mind the XFS double UUID issue
        if let Some(boot_partition) = partitions.get("boot") {
            if partitions.get("boot").unwrap().fstype == "xfs" {
                mount::mount(
                    &format!("{}{}", rescue_disk_path, boot_partition.number),
                    constants::RESCUE_ROOT_BOOT,
                    "nouuid",
                    false,
                )?;
            } else {
                mount::mount(
                    &format!("{}{}", rescue_disk_path, boot_partition.number),
                    constants::RESCUE_ROOT_BOOT,
                    "",
                    false,
                )?;
            }
        }
    }

    // Also be carefull with the efi partition, not all distros have one
    if partitions.get("efi").is_some()
        && let Some(efi_partition) = partitions.get("efi")
    {
        mount::mount(
            &format!("{}{}", rescue_disk_path, efi_partition.number),
            constants::RESCUE_ROOT_BOOT_EFI,
            "",
            false,
        )?;
    }

    Ok(())
}

fn mount_support_filesystems() -> Result<()> {
    for fs in constants::SUPPORT_FILESYSTEMS.split(' ') {
        mount::bind_mount(
            format!("/{fs}/").as_str(),
            format!("{}{fs}", constants::RESCUE_ROOT).as_str(),
        )?;
    }

    Ok(())
}

fn mkdir_support_filesystems() -> Result<()> {
    for fs in constants::SUPPORT_FILESYSTEMS.split(' ') {
        fs::create_dir_all(format!("{}/{}", constants::RESCUE_ROOT, fs))?;
    }
    Ok(())
}

#[cfg(test)]
mod discovery_tests {
    use super::*;

    #[test]
    fn confirmed_ade_boot_is_not_reselected_from_partition_order() {
        let mut distro = distro::Distro {
            ade_boot_partition: Some(7),
            is_ade: true,
            partitions: vec![
                PartInfo {
                    number: 1,
                    part_type: "8300".into(),
                    fstype: "ext4".into(),
                    ..PartInfo::default()
                },
                PartInfo {
                    number: 7,
                    part_type: "8300".into(),
                    fstype: "xfs".into(),
                    ..PartInfo::default()
                },
                PartInfo {
                    number: 9,
                    part_type: "8300".into(),
                    fstype: "ext4".into(),
                    contains_os: true,
                    ..PartInfo::default()
                },
            ],
            ..distro::Distro::default()
        };
        assert_eq!(boot_partition(&distro).unwrap().unwrap().number, 7);
        distro.partitions.reverse();
        assert_eq!(boot_partition(&distro).unwrap().unwrap().number, 7);
        distro.partitions.retain(|part| part.number != 7);
        assert!(boot_partition(&distro).is_err());
        distro.ade_boot_partition = None;
        distro.is_ade = false;
        assert_eq!(boot_partition(&distro).unwrap().unwrap().number, 1);
    }
}
