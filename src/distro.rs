// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the terms found in the LICENSE file in the root of this source tree.

use crate::ade;
use crate::cli;
use crate::cli::CliInfo;
use crate::constants;
use crate::helper;
use crate::mount;
use crate::telemetry;
use anyhow::{Context, Result, bail};
use log::debug;
use log::error;
use log::info;
use std::collections::HashMap;
use std::fmt::Display;
use std::{
    fs,
    path::Path,
    process::{self},
};

#[derive(Debug, Default, Clone)]
pub(crate) struct PartInfo {
    pub(crate) number: i32,
    pub(crate) part_type: String,
    pub(crate) fstype: String,
    pub(crate) contains_os: bool,
    pub(crate) logical_volumes: LogicalVolumesType,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LogicalVolume {
    pub(crate) name: String,
    pub(crate) fstype: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) enum LogicalVolumesType {
    Some(Vec<LogicalVolume>),
    #[default]
    None,
}

#[derive(Debug, Default)]
pub(crate) struct DistroNameVersion {
    pub(crate) name: String,
    pub(crate) version_id: String,
}

#[derive(Debug, Default)]
pub(crate) struct Distro {
    pub(crate) partitions: Vec<PartInfo>,
    pub(crate) distro_name_version: DistroNameVersion,
    pub(crate) cli_info: CliInfo,
    pub(crate) is_ade: bool,
    pub(crate) is_lvm: bool,
    pub(crate) architecture: Architecture,
}

#[derive(Debug, PartialEq, Default)]
pub enum DistroType {
    Debian,
    Suse,
    RedHat,
    Ubuntu,
    AzureLinux,
    #[default]
    Undefined,
}

#[derive(Debug, Default, Copy, Clone)]
pub(crate) enum Architecture {
    #[default]
    X86_64,
    Aarch64,
}

impl AsRef<std::ffi::OsStr> for Architecture {
    fn as_ref(&self) -> &std::ffi::OsStr {
        match self {
            Architecture::X86_64 => std::ffi::OsStr::new("x86_64"),
            Architecture::Aarch64 => std::ffi::OsStr::new("aarch64"),
        }
    }
}

impl Display for Architecture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Architecture::X86_64 => write!(f, "x86_64"),
            Architecture::Aarch64 => write!(f, "aarch64"),
        }
    }
}

impl Display for DistroType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DistroType::Debian => write!(f, "Debian"),
            DistroType::Suse => write!(f, "Suse"),
            DistroType::RedHat => write!(f, "RedHat"),
            DistroType::Ubuntu => write!(f, "Ubuntu"),
            DistroType::AzureLinux => write!(f, "AzureLinux"),
            DistroType::Undefined => write!(f, "Undefined"),
        }
    }
}

#[derive(Debug, PartialEq, Default)]
pub enum DistroSubType {
    CentOS,
    AlmaLinux,
    RockyLinux,
    OracleLinux,
    #[default]
    None,
}

impl Display for DistroSubType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DistroSubType::CentOS => write!(f, "CentOS"),
            DistroSubType::AlmaLinux => write!(f, "AlmaLinux"),
            DistroSubType::RockyLinux => write!(f, "RockyLinux"),
            DistroSubType::OracleLinux => write!(f, "OracleLinux"),
            DistroSubType::None => write!(f, "None"),
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct DistroKind {
    pub(crate) distro_type: DistroType,
    pub(crate) distro_subtype: DistroSubType,
}

impl PartInfo {
    fn activate_is_os(&mut self) {
        self.contains_os = true;
    }
}

impl Distro {
    fn split_fields(line: &str) -> Vec<String> {
        line.split_whitespace().map(|s| s.to_string()).collect()
    }

    fn get_partitions_and_types(disk_path: &str) -> Vec<(String, String)> {
        let mut partition_numbers_types: Vec<(String, String)> = Vec::with_capacity(6);
        let uuid_type_map = HashMap::from([
            (
                "4f68bce3-e8cd-4db1-96e7-fbcaf984b709",
                "Linux Root Partition 0x8304",
            ),
            (
                "c12a7328-f81f-11d2-ba4b-00a0c93ec93b",
                "EFI System Partition 0xEF00",
            ),
            ("0657fd6d-a4ab-43c4-84e5-0933c84b4f4f", "Linux Swap 0x8200"),
            (
                "21686148-6449-6e6f-744e-656564454649",
                "Basic Boot Partition 0xEF02",
            ),
            (
                "0fc63daf-8483-4772-8e79-3d69d8477de4",
                "Linux Filesystem Data 0x8300",
            ),
            (
                "e6d6d379-f507-44c2-a23c-238f2a3df928",
                "Logical Volume Manager 0x8E00",
            ),
        ]);

        // Need to remove the partition suffix for NVMe or NBD disks as the partition type detection commands expect the disk path without the suffix
        let disk_path = if let Some(suffix_stripped) = disk_path.strip_suffix('p') {
            debug!(
                "Detected NVMe or NBD disk. Removing 'p' suffix for partition type detection commands."
            );
            suffix_stripped
        } else {
            disk_path
        };

        match Path::new("/usr/sbin/sgdisk").try_exists() {
            Ok(_is_present @ true) => {
                debug!("sgdisk is present on the system.");
                let command = format!(
                    "sgdisk {disk_path} -p | tail -n6 | grep -E \"^ *[1,2,3,4,5,6]\" | grep -v EF02 | sed 's/[ ]\\+/ /g;s/^[ \t]*//' "
                );
                match helper::run_fun(&command) {
                    Ok(partitions) => {
                        for line in partitions.lines() {
                            let fields = Self::split_fields(line);
                            let partition_number = fields[0].to_string();
                            let partition_type = fields[5].to_string();
                            partition_numbers_types.push((partition_number, partition_type));
                        }
                        debug!(
                            "Partition numbers and types collected via sgdisk: {:#?}",
                            &partition_numbers_types
                        );
                        partition_numbers_types
                    }
                    Err(e) => {
                        error!(
                            "Error getting disk info for disk {} with the help of sgdisk : {}. ALAR is not able to proceed. Exiting.",
                            disk_path, e
                        );
                        process::exit(1);
                    }
                }
            }
            Ok(_is_present @ false) => {
                debug!("sgdisk is not present on the system. Falling back to partx.");
                // The command constucted below will list partition numbers and types excluding the BOOT partition
                let command = format!(
                    "partx {disk_path} -gs -o NR,TYPE | grep -v 21686148-6449-6e6f-744e-656564454649"
                );
                match helper::run_fun(&command) {
                    Ok(partitions) => {
                        for line in partitions.lines() {
                            let fields: Vec<String> = Self::split_fields(line);
                            let partition_number = fields[0].to_string();
                            let partition_type = fields[1].to_string();
                            partition_numbers_types.push((
                                partition_number,
                                uuid_type_map
                                    .get(partition_type.as_str())
                                    .to_owned()
                                    .unwrap_or(&"Unknown")
                                    .to_string(),
                            ));
                        }
                        debug!(
                            "Partition numbers and types collected via partx: {:#?}",
                            &partition_numbers_types
                        );
                        partition_numbers_types
                    }
                    Err(e) => {
                        error!(
                            "Error getting disk info for disk {} with the help of parted : {}. ALAR is not able to proceed. Exiting.",
                            disk_path, e
                        );
                        process::exit(1);
                    }
                }
            }
            Err(e) => {
                error!(
                    "Error checking for sgdisk presence: {} A general error occured. ALAR is not able to proceed. Exiting.",
                    e
                );
                process::exit(1);
            }
        }
    }

    fn get_relevant_recover_partition_information(cli_info: &CliInfo) -> Vec<(String, String)> {
        let recover_disk = helper::get_recovery_disk_path(cli_info);
        Self::get_partitions_and_types(&recover_disk)
    }

    // Check whether LVM is in use on the repair VM
    fn is_lvm_on_repair_disk() -> bool {
        match helper::run_fun("findmnt | grep mapper | grep usr") {
            Ok(output) => !output.trim().is_empty(),
            Err(_) => false,
        }
    }

    // The logic in this function is intended to verify whther the repair VM is a RHEL 7.x or 8.x version
    // Only they can be used. With newer versions the functionality is broken to repair a LVM on a LVM based repair VM
    fn is_repairvm_with_lvm_allowed() -> bool {
        if Self::is_lvm_on_repair_disk() {
            match helper::get_repair_os_version() {
                Ok(version) => {
                    let local_os_version = version.trim();
                    debug!("Repair VM OS version detected as: {}", local_os_version);
                    if local_os_version.starts_with("7.") || local_os_version.starts_with("8.") {
                        // allowed
                        info!(
                            "LVM detected on the recovery VM disk. ALAR is able to handle LVM based recovery disks."
                        );
                        true
                    } else {
                        error!(
                            "LVM detected on the recovery VM disk. However, the repair VM OS version is {}. Only RHEL 7.x and 8.x are supported for LVM based recovery disks. Exiting.",
                            local_os_version
                        );
                        false
                    }
                }
                Err(e) => {
                    error!("Error getting repair VM OS version: {}. Exiting.", e);
                    // We are cautious here and don't allow LVM based recovery disks if we can't determine the OS version
                    false
                }
            }
        } else {
            // no LVM in use on repair disk
            true
        }
    }

    pub(crate) fn get_partition_filesystem(partition_path: &str) -> Result<String> {
        // Need to remove the partition suffix for NVMe or NBD disks as the partition type detection commands expect the disk path without the suffix
        let partition_path = if let Some(suffix_stripped) = partition_path.strip_suffix('p') {
            debug!(
                "Detected NVMe or NBD disk. Removing 'p' suffix for partition type detection commands."
            );
            suffix_stripped
        } else {
            partition_path
        };

        let command = format!("file -sL {}", partition_path);
        let command_output_string = helper::run_fun(&command)?.to_lowercase();

        match command_output_string.as_str() {
            s if s.contains("xfs") => Ok("xfs".to_string()),
            s if s.contains("ext4") => Ok("ext4".to_string()),
            s if s.contains("ext2") => Ok("ext2".to_string()),
            s if s.contains("ext3") => Ok("ext3".to_string()),
            s if s.contains("lvm2") => Ok("LVM2_member".to_string()),
            s if s.contains("btrfs") => Ok("btrfs".to_string()),
            s if s.contains("zfs") => Ok("zfs".to_string()),
            s if s.contains("crypt") => Ok("crypt".to_string()),
            s if s.contains("fat") => Ok("vfat".to_string()),
            _ => Ok("".to_string()),
        }
    }

    fn get_partition_details(cli_info: &CliInfo) -> Vec<PartInfo> {
        let mut recover_partitions: Vec<PartInfo> = Vec::new();
        let partition_numbers_types = Self::get_relevant_recover_partition_information(cli_info);

        for (partition_number, partition_type) in partition_numbers_types.iter() {
            let number = partition_number.to_string().parse::<i32>().unwrap();
            let part_type = partition_type.to_string();

            let partition_path = format!("{}{}", helper::get_recovery_disk_path(cli_info), number);
            let mut partition_fstype = if let Ok(pfs) =
                Self::get_partition_filesystem(&partition_path)
            {
                pfs
            } else {
                error!(
                    "Not able to determine the partition filesystem. ALAR is not able to proceed. Exiting."
                );
                let _ = telemetry::send_envelope(&telemetry::create_exception_envelope(
                    telemetry::SeverityLevel::Error,
                    "ALAR EXCEPTION",
                    "Not able to determine the partition filesystem.",
                    "Distro::get_partition_details() -> get_partition_filesystem() returned error",
                    cli_info,
                    &Distro::default(),
                ));
                process::exit(1);
            };

            // An empty filesystem info is a hint that the partition is usual encrypted if ADE is in use
            if partition_fstype.is_empty() {
                partition_fstype = "crypt?".to_string();
            } else {
                partition_fstype = partition_fstype.trim().to_string();
            }

            recover_partitions.push(PartInfo {
                number,
                part_type,
                fstype: partition_fstype,
                contains_os: false,
                logical_volumes: LogicalVolumesType::None,
            });
        }
        recover_partitions
    }

    fn build_logical_volume_details(
        part: &mut [PartInfo],
        cli_info: &CliInfo,
        distro: &mut Distro,
    ) {
        let mut lv: Vec<LogicalVolume> = Vec::new();

        part.iter_mut()
            .filter(|lvm| lvm.part_type.contains("8E00"))
            .for_each(|part| {
                let lvm_partition = format!(
                    "{}{}",
                    helper::get_recovery_disk_path(cli_info),
                    part.number
                );

                match mount::importvg(cli_info, part.number) {
                    Ok(_) => {}
                    Err(e) => {
                        error!("Error importing VG: {e}");
                        process::exit(1);
                    }
                }

                if log::log_enabled!(log::Level::Debug) {
                    let lvscan = helper::run_fun("lvscan").unwrap();
                    debug!("lvscan after running importvg ");
                    let _ = &lvscan.lines().for_each(|line| debug!("{:#?}", line));
                }

                let lv_detail = helper::run_fun(&format!(
                    "lsblk -ln {} -o NAME,FSTYPE | sed '1d'",
                    lvm_partition
                ));

                let lv_detail_string =
                    lv_detail.expect("lsblk shouldn't raise an error when getting fs information");
                debug!(
                    "build_logical_volume_details: lv_detail_string: {:#?}",
                    &lv_detail_string
                );

                let recovery_disk_name = helper::get_recovery_disk_path(cli_info).split_off(5);
                for line in lv_detail_string.lines() {
                    if line.contains(&recovery_disk_name) {
                        continue;
                    }
                    let mut v: Vec<&str> = line.trim().split(' ').collect();
                    v.retain(|&x| !x.is_empty());

                    lv.push(LogicalVolume {
                        name: v[0].to_string(),
                        fstype: v[1].to_string(),
                    });
                }
                part.logical_volumes = LogicalVolumesType::Some(lv.clone());
                distro.is_lvm = true;
            });
    }

    /**
     * what_distro_name_version requires to mount and umount partitions. This is required to figure out what distro make and version we have to cope with.
     * After those details are collected the partitions are unmounted, so we can get them mounted later again during the recovery process.
     */
    fn what_distro_name_version(
        partitions: &mut Vec<PartInfo>,
        cli_info: &CliInfo,
        distro: &mut Distro,
    ) -> Option<DistroNameVersion> {
        let recovery_disk_path = helper::get_recovery_disk_path(cli_info);

        debug!("recovery_disk_path: {}", recovery_disk_path);
        debug!("what_distro: Partitions to be processed: {:#?}", partitions);

        if mount::mkdir_assert().is_err() {
            error!("Error creating assert dir. ALAR is not able to proceed. Exiting.");
            process::exit(1);
        }

        // cycling through each of the partitions to figure out what sort of partition we do have
        for partition in partitions {
            // EFI part no need to check
            if partition.part_type.contains("EF00") {
                continue;
            }

            if partition.part_type.contains("8E00") && partition.fstype == "LVM2_member" {
                // Due to issues with RHEL above version 9.x we need to check whether the repair VM is allowed to use LVM based recovery disks
                if !Self::is_repairvm_with_lvm_allowed() {
                    let _ = telemetry::send_envelope(&telemetry::create_exception_envelope(
                        telemetry::SeverityLevel::Error,
                        "ALAR EXCEPTION",
                        "LVM based recovery disks are not supported on repair VMs with OS version >= 9.x.",
                        "Distro::is_repairvm_allowed_to_use_lvm() -> get_repair_os_version() returned >= 9.x",
                        cli_info,
                        distro,
                    ));
                    process::exit(1);
                }

                debug!("Found LVM partition. Executing read_distro_name_version_from_lv");
                return Self::read_distro_name_version_from_lv(partition, distro.is_ade, cli_info);
            }

            // Above we handle any kind of LVM partition including an encrypted one.
            // Below we handle the rest of the non-LVM partitions including one which resides on an encrypted device.

            fn error_condition_mount(e: anyhow::Error) {
                error!("Error mounting partition: {e}");
                process::exit(1);
            }

            fn error_condition_umount(e: anyhow::Error) {
                error!("Error umounting partition: {e}, this may cause side effects");
                process::exit(1);
            }

            fn nouuid_option(fstype: &str) -> &str {
                if fstype == "xfs" { "nouuid" } else { "" }
            }

            let mount_path = format!("{}{}", recovery_disk_path, partition.number);

            debug!(
                "Mounting partition number {} to {}",
                partition.number, &mount_path
            );

            match partition.fstype.as_str() {
                fs if fs == "xfs" || fs == "ext4" => {
                    match mount::fsck_partition(&mount_path) {
                        Ok(_) => {}
                        Err(e) => {
                            error!("Error fscking partition: {e}");
                            process::exit(1);
                        }
                    }

                    match mount::mount(
                        &mount_path,
                        constants::ASSERT_PATH,
                        nouuid_option(fs),
                        false,
                    ) {
                        Ok(_) => {}
                        Err(e) => error_condition_mount(e),
                    }
                }
                // If the partition is marked as 'crypt?' the partition path needs to be corrected
                "crypt?" => {
                    let partition_path = constants::ADE_OSENCRYPT_PATH;
                    let fstype =
                        Self::get_partition_filesystem(partition_path).unwrap_or("xfs".to_string());
                    debug!("Filesystem type for the encrypted partition is: {}", fstype);

                    match mount::fsck_partition(partition_path) {
                        Ok(_) => {}
                        Err(e) => {
                            error!("Error fscking partition: {e}");
                            process::exit(1);
                        }
                    }

                    match mount::mount(
                        partition_path,
                        constants::ASSERT_PATH,
                        nouuid_option(&fstype),
                        false,
                    ) {
                        Ok(_) => {}
                        Err(e) => error_condition_mount(e),
                    }
                }
                _ => {
                    match mount::fsck_partition(&mount_path) {
                        Ok(_) => {}
                        Err(e) => {
                            error!("Error fscking partition: {e}");
                            process::exit(1);
                        }
                    }

                    match mount::mount(&mount_path, constants::ASSERT_PATH, "", false) {
                        Ok(_) => {}
                        Err(e) => error_condition_mount(e),
                    }
                }
            }

            if Path::new(constants::OS_RELEASE).is_file() {
                // If we have found this file we can be sure this is the OS partition
                partition.activate_is_os();

                let mut _name = "".to_string();
                let mut _version_id = "".to_string();
                //unwrap is safe here because we checked if the file exists
                for line in fs::read_to_string(constants::OS_RELEASE).unwrap().lines() {
                    let detail = line.trim();
                    if detail.starts_with("NAME=") {
                        _name = detail
                            .strip_prefix("NAME=")
                            .unwrap()
                            .to_string()
                            .replace('"', "");
                    }
                    if detail.starts_with("VERSION_ID=") {
                        _version_id = detail
                            .strip_prefix("VERSION_ID=")
                            .unwrap()
                            .to_string()
                            .replace('"', "");
                    }
                }

                match mount::umount(constants::ASSERT_PATH, false) {
                    Ok(_) => {}
                    Err(e) => error_condition_umount(e),
                }

                if mount::rmdir(constants::ASSERT_PATH).is_ok() {
                    info!("Removed assert path");
                } else {
                    error!("Error removing directory ASSER_PATH");
                }

                return Some(DistroNameVersion {
                    name: _name,
                    //version_id: _version_id.parse::<f32>().unwrap(),
                    version_id: _version_id,
                });
            }
            match mount::umount(constants::ASSERT_PATH, false) {
                Ok(_) => {}
                Err(e) => error_condition_umount(e),
            }
        }

        if mount::rmdir(constants::ASSERT_PATH).is_ok() {
            info!("Removed assert path");
        } else {
            error!("Error removing directory ASSER_PATH");
        }
        // If we reach this point we haven't found the OS partition
        // which could point out to operate on a data disk.
        None
    }

    fn ade_set_no_lvm_partiton_fs(partitions: &mut [PartInfo]) {
        // This will only affect the partitions which are marked as 'crypt?' as this is an indicator for an encrypted partition.
        partitions
            .iter_mut()
            .filter(|partition| partition.fstype == "crypt?")
            .for_each(|part| {
                part.fstype = Self::get_partition_filesystem(constants::ADE_OSENCRYPT_PATH)
                    .unwrap_or("xfs".to_string());
            });
    }

    fn read_distro_name_version_from_lv(
        partinfo: &mut PartInfo,
        is_ade: bool,
        cli_info: &CliInfo,
    ) -> Option<DistroNameVersion> {
        let volumes = &partinfo.logical_volumes;
        let mut _name = "".to_string();
        let mut _version_id = "".to_string();

        debug!(
            "read_distro_name_version_from_lv :: Detail of the patitions to be processed: {:#?}",
            partinfo
        );

        if let LogicalVolumesType::Some(lv) = volumes {
            if lv.is_empty() {
                error!(
                    "No rootlv found in LVM. This is a not supported LVM setup. ALAR is not able to proceed. Exiting."
                );
                let _ = telemetry::send_envelope(&telemetry::create_exception_envelope(
                    telemetry::SeverityLevel::Error,
                    "ALAR EXCEPTION",
                    "No rootlv found in LVM.",
                    "Distro::read_distro_name_version_from_lv() -> LogicalVolumesType::Some returned empty vector",
                    cli_info,
                    &Distro::default(),
                ));
                process::exit(1);
            }
            // Find the rootlv and mount it
            lv.iter()
                .filter(|volume| volume.name.contains("rootlv"))
                .for_each(|volume| {
                    let mount_option = if volume.fstype == "xfs" { "nouuid" } else { "" };

                    let partition_path = if is_ade {
                        constants::RESCUE_ADE_ROOTLV
                    } else {
                        constants::ROOTVG_ROOTLV
                    };

                    match mount::fsck_partition(partition_path) {
                        Ok(_) => {}
                        Err(e) => {
                            error!("Error fscking rescuevg-rootlv: {e}");
                            process::exit(1);
                        }
                    }
                    if mount::mount(partition_path, constants::ASSERT_PATH, mount_option, false)
                        .is_err()
                    {
                        error!(
                            "Error mounting rescue-rootlv. ALAR is not able to proceed. Exiting."
                        );
                        process::exit(1);
                    }
                });
            // Find the usrlv and mount it
            lv.iter()
                .filter(|volume| volume.name.contains("usrlv"))
                .for_each(|volume| {
                    let mount_option = if volume.fstype == "xfs" { "nouuid" } else { "" };

                    let partition_path = if is_ade {
                        constants::RESCUE_ADE_USRLV
                    } else {
                        constants::ROOTVG_USRLV
                    };

                    match mount::fsck_partition(partition_path) {
                        Ok(_) => {}
                        Err(e) => {
                            error!("Error fscking rescuevg-usrlv: {e}");
                            process::exit(1);
                        }
                    }

                    if mount::mount(
                        partition_path,
                        constants::ASSERT_PATH_USR,
                        mount_option,
                        true,
                    )
                    .is_err()
                    {
                        error!(
                            "Error mounting rescue-usrlv. ALAR is not able to proceed. Exiting."
                        );
                        process::exit(1);
                    }
                });

            if let Ok(file_content) = fs::read_to_string(constants::OS_RELEASE) {
                for line in file_content.lines() {
                    let detail = line.trim();
                    if detail.starts_with("NAME=") {
                        _name = detail
                            .strip_prefix("NAME=")
                            .unwrap()
                            .to_string()
                            .replace('"', "");
                    }
                    if detail.starts_with("VERSION_ID=") {
                        _version_id = detail
                            .strip_prefix("VERSION_ID=")
                            .unwrap()
                            .to_string()
                            .replace('"', "");
                    }
                }
                partinfo.activate_is_os();
            } else {
                error!("Error reading os-release file. ALAR is not able to proceed. Exiting.");
                process::exit(1);
            }

            if mount::umount(constants::ASSERT_PATH, true).is_err() {
                error!(
                    "Error umounting rescue-rootlv. This may cause side effects. ALAR is not able to proceed. Exiting."
                );
                process::exit(1);
            }
            return Some(DistroNameVersion {
                name: _name,
                version_id: _version_id,
            });
        }
        None
    }

    fn is_fs_crypt_detected(partitions: &[PartInfo]) -> bool {
        partitions.iter().any(|part| part.fstype == "crypt?")
    }

    fn can_probe_plaintext_lvm(partitions: &[PartInfo]) -> bool {
        Self::is_fs_crypt_detected(partitions)
            && partitions.iter().all(|part| {
                part.fstype != "crypt" && (part.fstype != "crypt?" || part.part_type == "8300")
            })
            && partitions
                .iter()
                .any(|part| part.part_type == "8E00" && part.fstype == "LVM2_member")
    }

    fn plaintext_volume_group(device: &str, report: &str) -> Result<Option<String>> {
        let rows: Vec<Vec<&str>> = report
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| line.split_whitespace().collect())
            .collect();
        if rows.iter().any(|row| row.len() != 3) {
            bail!("Incomplete physical-volume metadata while inspecting {device}");
        }
        let targets: Vec<_> = rows.iter().filter(|row| row[0] == device).collect();
        if targets.len() != 1 {
            bail!("Cannot identify exactly one physical-volume record for {device}");
        }
        let target = targets[0];
        if target[1] != "rootvg" {
            return Ok(None);
        }
        let uuid = target[2];
        if !uuid
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || character == '-')
        {
            bail!("Invalid volume-group identity for {device}");
        }
        if rows
            .iter()
            .filter(|row| row[1] == target[1] || row[2] == uuid)
            .count()
            != 1
        {
            bail!("Plaintext discovery requires one unambiguous volume group on {device}");
        }
        Ok(Some(uuid.to_string()))
    }

    fn contains_plaintext_root_lv(details: &str) -> bool {
        details.lines().any(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            fields.len() == 3
                && fields[0] == "rootvg-rootlv"
                && fields[1] == "lvm"
                && matches!(fields[2], "xfs" | "ext4")
        })
    }

    fn discovery_command(program: &str, arguments: &[&str]) -> Result<String> {
        let output = process::Command::new(program)
            .args(arguments)
            .output()
            .with_context(|| format!("Cannot run {program} during plaintext guest discovery"))?;
        if !output.status.success() {
            bail!(
                "{program} failed during plaintext guest discovery: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        String::from_utf8(output.stdout).context("Invalid plaintext discovery command output")
    }

    fn has_plaintext_root_candidate(partitions: &[PartInfo], cli_info: &CliInfo) -> Result<bool> {
        if !Self::can_probe_plaintext_lvm(partitions) {
            return Ok(false);
        }
        let report =
            Self::discovery_command("pvs", &["--noheadings", "-o", "pv_name,vg_name,vg_uuid"])?;
        for partition in partitions
            .iter()
            .filter(|part| part.part_type == "8E00" && part.fstype == "LVM2_member")
        {
            let device = helper::realpath(&format!(
                "{}{}",
                helper::get_recovery_disk_path(cli_info),
                partition.number
            ))?;
            if Self::probe_plaintext_pv(&device, &report, Self::discovery_command)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn probe_plaintext_pv(
        device: &str,
        report: &str,
        run: impl Fn(&str, &[&str]) -> Result<String>,
    ) -> Result<bool> {
        let Some(uuid) = Self::plaintext_volume_group(device, report)? else {
            return Ok(false);
        };
        let selection = format!("vg_uuid={uuid}");
        let names = run(
            "lvs",
            &["--noheadings", "-o", "lv_name", "--select", &selection],
        )?;
        if !names.lines().any(|line| line.trim() == "rootlv") {
            return Ok(false);
        }
        // Metadata remains visible after cleanup deactivates the VG.
        run("vgchange", &["-ay", "--select", &selection])?;
        let details = run("lsblk", &["-ln", device, "-o", "NAME,TYPE,FSTYPE"])?;
        Ok(Self::contains_plaintext_root_lv(&details))
    }

    fn identify_legacy_plaintext_efi(
        partitions: &mut [PartInfo],
        cli_info: &CliInfo,
    ) -> Result<()> {
        if partitions.iter().any(|part| part.part_type == "EF00") {
            return Ok(());
        }
        mount::mkdir_assert()?;
        let status = process::Command::new("mountpoint")
            .args(["-q", constants::ASSERT_PATH])
            .status()
            .context("Cannot check the plaintext discovery mountpoint")?;
        match status.code() {
            Some(32) => {}
            Some(0) => bail!("Plaintext discovery mountpoint is already in use"),
            _ => bail!("Cannot determine whether the plaintext discovery mountpoint is in use"),
        }
        let mut found = false;
        for partition in partitions.iter_mut().filter(|part| part.fstype == "vfat") {
            let device = format!(
                "{}{}",
                helper::get_recovery_disk_path(cli_info),
                partition.number
            );
            Self::discovery_command(
                "mount",
                &["-t", "vfat", "-o", "ro", &device, constants::ASSERT_PATH],
            )?;
            let contains_efi = Path::new(constants::ASSERT_PATH).join("EFI").is_dir();
            Self::discovery_command("umount", &[constants::ASSERT_PATH])?;
            if contains_efi {
                if found {
                    bail!("Multiple legacy FAT partitions contain an EFI directory");
                }
                info!("Confirmed EFI filesystem on legacy FAT partition {device}");
                partition.part_type = "EF00".to_string();
                found = true;
            }
        }
        Ok(())
    }

    fn try_plaintext_lvm_discovery(
        partitions: &[PartInfo],
        cli_info: &CliInfo,
    ) -> Result<Option<(Vec<PartInfo>, Distro)>> {
        if !cli_info.ade_password.is_empty() {
            return Ok(None);
        }
        if !Self::has_plaintext_root_candidate(partitions, cli_info)? {
            return Ok(None);
        }
        let mut known_partitions: Vec<_> = partitions
            .iter()
            .filter(|part| part.fstype != "crypt?")
            .cloned()
            .collect();
        let mut candidate = Distro::default();
        Self::identify_legacy_plaintext_efi(&mut known_partitions, cli_info)?;
        Self::build_logical_volume_details(&mut known_partitions, cli_info, &mut candidate);
        let name = Self::what_distro_name_version(&mut known_partitions, cli_info, &mut candidate)
            .context(
                "Plaintext rootlv did not identify a guest operating system; refusing to guess ADE",
            )?;
        if name.name.is_empty() || name.version_id.is_empty() {
            bail!("Plaintext rootlv has incomplete guest operating-system identity");
        }
        candidate.distro_name_version = name;
        Ok(Some((known_partitions, candidate)))
    }

    fn enable_ade(cli_info: &mut CliInfo, partition_details: &mut [PartInfo], distro: &mut Distro) {
        match ade::prepare_ade_environment(cli_info, partition_details).is_err() {
            true => {
                error!("Error preparing ADE environment. ALAR is not able to proceed. Exiting.");
                let _ = telemetry::send_envelope(&telemetry::create_exception_envelope(
                    telemetry::SeverityLevel::Error,
                    "ALAR EXCEPTION",
                    "Error preparing ADE environment. Probably the ADE key secret isn't correct.",
                    "Distro::enable_ade() -> ade::prepare_ade_environment() returned error",
                    cli_info,
                    distro,
                ));
                process::exit(1);
            }
            false => {
                // No error arm

                distro.set_is_ade(true);
                // if the crypt partition contains a LVM signature we need to import the volumegroup
                partition_details
                    .iter()
                    .filter(|x| x.fstype == "crypt?")
                    .for_each(|part| match part.part_type.as_str() {
                        "8E00" => match ade::ade_importvg() {
                            Ok(_) => {}
                            Err(e) => {
                                error!("Error importing ADE VG: {e}");
                                process::exit(1);
                            }
                        },
                        "8300" => {}
                        _ => {
                            error!("Unknown partition type. ALAR is not able to proceed. Exiting.");
                            process::exit(1);
                        }
                    });
            }
        }
    }

    fn ade_prepare_lv(partition_details: &mut [PartInfo], distro: &mut Distro) {
        info!(
            "ADE is enabled. Collecting LV details from the ADE disk if an LVM signature is found."
        );
        let crypt_partition: &mut PartInfo = partition_details
            .iter_mut()
            .find(|part| part.fstype == "crypt?")
            .unwrap();

        // if the partition is not a LVM partition we don't need to proceed
        if !crypt_partition.part_type.contains("8E00") {
            info!("No LVM partition found on the ADE disk.");
            return;
        } else {
            crypt_partition.fstype = "LVM2_member".to_string();
            distro.is_lvm = true;
        }

        let mut lv: Vec<LogicalVolume> = Vec::new();

        #[allow(unused_assignments)]
        let mut lv_detail_string: String = String::with_capacity(64);
        match helper::run_fun(&format!(
            "lsblk -ln {} -o NAME,FSTYPE | sed '1d'",
            constants::ADE_OSENCRYPT_PATH
        )) {
            Ok(value) => {
                lv_detail_string = value;
            }
            Err(e) => {
                error!("Error getting LV details from ADE disk: {e}");
                process::exit(1);
            }
        };

        debug!(
            " ade_prepare_lv :: lv_detail_string: {:?}",
            &lv_detail_string
        );

        for line in lv_detail_string.lines() {
            let mut v: Vec<&str> = line.trim().split(' ').collect();
            v.retain(|&x| !x.is_empty());

            lv.push(LogicalVolume {
                name: v[0].to_string(),
                fstype: v[1].to_string(),
            });
        }
        crypt_partition.logical_volumes = LogicalVolumesType::Some(lv);

        debug!(
            "LV partition collected on the ADE eneabled disk/partition: {:#?}",
            &partition_details
        );
    }

    fn set_is_ade(&mut self, is_ade: bool) {
        self.is_ade = is_ade;
    }

    pub fn new(cli_info: &mut cli::CliInfo) -> Distro {
        let mut distro = Distro::default();
        let mut partition_details = Self::get_partition_details(cli_info);
        debug!(
            "Partition details of the disk to be recovered: {:?}",
            &partition_details
        );

        let plaintext_guest = Self::try_plaintext_lvm_discovery(&partition_details, cli_info)
            .unwrap_or_else(|discovery_error| {
                error!("Cannot verify plaintext guest discovery: {discovery_error:#}");
                process::exit(1);
            });
        let plaintext_name = if let Some((known_partitions, candidate)) = plaintext_guest {
            info!(
                "Confirmed plaintext guest OS on the recovery PV; excluding unknown ancillary partitions."
            );
            partition_details = known_partitions;
            distro.is_lvm = candidate.is_lvm;
            Some(candidate.distro_name_version)
        } else {
            None
        };

        // Unknown roots without positive plaintext OS proof retain detached-header ADE recovery.
        if plaintext_name.is_none() && Self::is_fs_crypt_detected(&partition_details) {
            /*
               The ADE disk gets decrypted and if we find an LVM signature we need to import the VG.
               Also, the LV on it get determined.
            */
            Self::enable_ade(cli_info, &mut partition_details, &mut distro);
            Self::ade_prepare_lv(&mut partition_details, &mut distro);
        } else if plaintext_name.is_none() {
            /*
               No encrypted disk got detected.
               It is also required to determine the LVs on the disk.
            */
            let _ = helper::run_cmd("vgchange -ay");
            Self::build_logical_volume_details(&mut partition_details, cli_info, &mut distro);
        }

        let distro_name = match plaintext_name.or_else(|| {
            Self::what_distro_name_version(&mut partition_details, cli_info, &mut distro)
        }) {
            Some(distro_name) => distro_name,
            None => {
                error!("No OS partition found.");
                error!("Please make sure the disk isn't a Data-disk.");
                error!(
                    "If you are sure the attached disk is an OS-Disk please report this at: https://github.com/Azure/ALAR/issues."
                );
                error!("ALAR isn't able to proceed. Exiting.");
                let message_details = format!(
                    "No OS partition found during distro detection. Partition details: {:#?}",
                    &partition_details
                );
                let lsblk_info = match helper::run_fun("lsblk -f") {
                    Ok(info) => info,
                    Err(e) => {
                        error!("Error getting lsblk info: {e}");
                        "Error getting lsblk info".to_string()
                    }
                };
                let _ = telemetry::send_envelope(&telemetry::create_exception_envelope(
                    telemetry::SeverityLevel::Error,
                    "ALAR EXCEPTION",
                    &message_details,
                    &format!(
                        "Distro::new() -> what_distro_name_version() returned None. lsblk information: {:#?}",
                        &lsblk_info
                    ),
                    cli_info,
                    &distro,
                ));
                process::exit(1);
            }
        };
        // Correct the filesystem for a non LVM ADE disk
        Self::ade_set_no_lvm_partiton_fs(&mut partition_details);

        // What is the architecture of the system to be recovered?
        match std::env::consts::ARCH {
            "x86_64" => distro.architecture = Architecture::X86_64,
            "aarch64" => distro.architecture = Architecture::Aarch64,
            other => {
                error!(
                    "Unsupported architecture detected: {}. ALAR is not able to proceed. Exiting.",
                    other
                );
                process::exit(1);
            }
        }
        distro.partitions = partition_details;
        distro.distro_name_version = distro_name;
        distro.cli_info = cli_info.clone();

        distro
    }
}

#[cfg(test)]
mod plaintext_discovery_tests {
    use super::{Distro, PartInfo};
    use anyhow::{Result, bail};
    use std::cell::RefCell;

    fn partition(number: i32, part_type: &str, fstype: &str) -> PartInfo {
        PartInfo {
            number,
            part_type: part_type.to_string(),
            fstype: fstype.to_string(),
            ..PartInfo::default()
        }
    }

    fn oracle_layout() -> Vec<PartInfo> {
        vec![
            partition(1, "8300", "crypt?"),
            partition(2, "8300", "xfs"),
            partition(3, "0700", "vfat"),
            partition(5, "8E00", "LVM2_member"),
        ]
    }

    #[test]
    fn plaintext_pv_with_unknown_ancillary_partition_is_probed() {
        assert!(Distro::can_probe_plaintext_lvm(&oracle_layout()));
        assert!(Distro::is_fs_crypt_detected(&oracle_layout()));
    }

    #[test]
    fn unknown_or_encrypted_os_pv_keeps_ade_recovery() {
        for part_type in ["8E00", "8300"] {
            let parts = vec![
                partition(1, "EF00", "vfat"),
                partition(2, "8300", "ext4"),
                partition(3, part_type, "crypt?"),
            ];
            assert!(Distro::is_fs_crypt_detected(&parts));
            assert!(!Distro::can_probe_plaintext_lvm(&parts));
        }
        let mut parts = oracle_layout();
        parts[3].fstype = "crypt?".to_string();
        assert!(!Distro::can_probe_plaintext_lvm(&parts));
        let mut parts = oracle_layout();
        parts.push(partition(6, "8300", "crypt"));
        assert!(!Distro::can_probe_plaintext_lvm(&parts));
    }

    #[test]
    fn ordinary_plaintext_discovery_does_not_need_the_new_probe() {
        let mut parts = oracle_layout();
        parts.remove(0);
        assert!(!Distro::can_probe_plaintext_lvm(&parts));
        let mut parts = oracle_layout();
        parts[0].part_type = "Unknown".to_string();
        assert!(!Distro::can_probe_plaintext_lvm(&parts));
    }

    #[test]
    fn only_the_single_target_bound_rootvg_is_selected() {
        let report = "/dev/sdc5 rootvg target-uuid\n/dev/sda2 datavg host-uuid\n";
        assert_eq!(
            Distro::plaintext_volume_group("/dev/sdc5", report).unwrap(),
            Some("target-uuid".to_string())
        );
        assert_eq!(
            Distro::plaintext_volume_group("/dev/sda2", report).unwrap(),
            None
        );
        for report in [
            "",
            "/dev/sdd5 rootvg other-uuid\n",
            "/dev/sdc5 rootvg\n",
            "/dev/sdc5 rootvg target-uuid\n/dev/sdd5 rootvg host-uuid\n",
            "/dev/sdc5 rootvg target-uuid\n/dev/sdd5 rootvg target-uuid\n",
            "/dev/sdc5 rootvg target-uuid\n/dev/sdc5 rootvg target-uuid\n",
            "/dev/sdc5 rootvg invalid;uuid\n",
        ] {
            assert!(Distro::plaintext_volume_group("/dev/sdc5", report).is_err());
        }
    }

    #[test]
    fn inactive_rootlv_is_activated_by_verified_uuid_before_filesystem_probe() {
        let commands = RefCell::new(Vec::new());
        let ready = Distro::probe_plaintext_pv(
            "/dev/sdc5",
            "/dev/sdc5 rootvg target-uuid\n",
            |program, args| {
                commands
                    .borrow_mut()
                    .push((program.to_string(), args.join(" ")));
                match program {
                    "lvs" => Ok("  crashlv\n  rootlv\n".to_string()),
                    "vgchange" => Ok(String::new()),
                    "lsblk" => Ok("sdc5 part LVM2_member\nrootvg-rootlv lvm xfs\n".to_string()),
                    _ => bail!("Unexpected command"),
                }
            },
        )
        .unwrap();
        assert!(ready);
        assert_eq!(
            *commands.borrow(),
            vec![
                (
                    "lvs".to_string(),
                    "--noheadings -o lv_name --select vg_uuid=target-uuid".to_string()
                ),
                (
                    "vgchange".to_string(),
                    "-ay --select vg_uuid=target-uuid".to_string()
                ),
                (
                    "lsblk".to_string(),
                    "-ln /dev/sdc5 -o NAME,TYPE,FSTYPE".to_string()
                ),
            ]
        );
    }

    #[test]
    fn data_or_similarly_named_lvs_do_not_activate_a_group() {
        for names in ["datalv\n", "rootlv-backup\n", "rootlv extra\n", ""] {
            assert!(
                !Distro::probe_plaintext_pv(
                    "/dev/sdc5",
                    "/dev/sdc5 rootvg target-uuid\n",
                    |program, _| {
                        assert_eq!(program, "lvs");
                        Ok(names.to_string())
                    },
                )
                .unwrap()
            );
        }
    }

    #[test]
    fn unrecognized_or_encrypted_root_is_not_plaintext_proof() {
        assert!(Distro::contains_plaintext_root_lv(
            "rootvg-rootlv lvm ext4\n"
        ));
        for details in [
            "rootvg-rootlv lvm\n",
            "rootvg-rootlv crypt xfs\n",
            "rootvg-rootlv lvm crypto_LUKS\n",
            "rootvg-rootlv lvm btrfs\n",
            "rootvg-rootlv-backup lvm xfs\n",
            "datavg-rootlv lvm xfs\n",
            "",
        ] {
            assert!(!Distro::contains_plaintext_root_lv(details), "{details}");
        }
    }

    #[test]
    fn failed_lvm_or_filesystem_probes_are_not_silent_ade_fallbacks() {
        for failing in ["lvs", "vgchange", "lsblk"] {
            let result = Distro::probe_plaintext_pv(
                "/dev/sdc5",
                "/dev/sdc5 rootvg target-uuid\n",
                |program, _| -> Result<String> {
                    if program == failing {
                        bail!("Probe failure");
                    }
                    Ok("rootlv\n".to_string())
                },
            );
            assert!(result.is_err(), "{failing}");
        }
    }

    #[test]
    fn command_failure_and_missing_tools_are_errors() {
        let failed =
            Distro::discovery_command("sh", &["-c", "echo probe-denied >&2; exit 7"]).unwrap_err();
        assert!(failed.to_string().contains("probe-denied"));
        assert!(Distro::discovery_command("/alar-nonexistent-probe-command", &[]).is_err());
    }

    #[test]
    fn explicit_ade_credentials_keep_existing_recovery_without_plaintext_probes() {
        let cli = crate::cli::CliInfo {
            ade_password: "fixture-passphrase".to_string(),
            ..crate::cli::CliInfo::default()
        };
        assert!(
            Distro::try_plaintext_lvm_discovery(&oracle_layout(), &cli)
                .unwrap()
                .is_none()
        );
    }
}
