// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the terms found in the LICENSE file in the root of this source tree.

use crate::ade;
use crate::cli;
use crate::cli::CliInfo;
use crate::constants;
use crate::discovery::{self, RecoveryKind};
use crate::helper;
use crate::mount;
use crate::telemetry;
use anyhow::{Result, bail};
use log::debug;
use log::error;
use log::info;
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
    pub(crate) ade_boot_partition: Option<i32>,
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
        let disk_path = disk_path.strip_suffix('p').unwrap_or(disk_path);
        let result = (|| -> Result<Vec<(String, String)>> {
            if Path::new("/usr/sbin/sgdisk").try_exists()? {
                let output = discovery::checked_output("sgdisk", &[disk_path, "-p"])?;
                discovery::sgdisk_partitions(&output)
            } else {
                let output = discovery::checked_output(
                    "partx",
                    &[
                        "--show",
                        "--raw",
                        "--noheadings",
                        "--output",
                        "NR,TYPE",
                        disk_path,
                    ],
                )?;
                let mut partitions = Vec::new();
                for line in output.lines() {
                    let fields = Self::split_fields(line);
                    if fields.len() != 2 || !fields[0].parse::<i32>().is_ok_and(|number| number > 0)
                    {
                        bail!("Invalid partx partition row: {line}");
                    }
                    let kind = discovery::partition_type(&fields[1]);
                    if !matches!(kind.as_str(), "extended" | "EF02" | "0C01") {
                        partitions.push((fields[0].clone(), kind));
                    }
                }
                Ok(partitions)
            }
        })();
        result.unwrap_or_else(|error| {
            error!("Cannot inspect recovery partition table: {error:#}");
            process::exit(1);
        })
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
        discovery::filesystem(partition_path.strip_suffix('p').unwrap_or(partition_path))
    }

    fn get_partition_details(cli_info: &CliInfo) -> Vec<PartInfo> {
        let mut recover_partitions: Vec<PartInfo> = Vec::new();
        let partition_numbers_types = Self::get_relevant_recover_partition_information(cli_info);

        for (partition_number, partition_type) in partition_numbers_types.iter() {
            let number = partition_number.to_string().parse::<i32>().unwrap();
            let part_type = partition_type.to_string();

            let partition_path = format!("{}{}", helper::get_recovery_disk_path(cli_info), number);
            let partition_fstype = Self::get_partition_filesystem(&partition_path).unwrap_or_else(|error| {
                error!("Cannot identify recovery partition filesystem: {error:#}");
                let _ = telemetry::send_envelope(&telemetry::create_exception_envelope(
                    telemetry::SeverityLevel::Error,
                    "ALAR EXCEPTION",
                    "Not able to determine the partition filesystem.",
                    "Distro::get_partition_details() -> get_partition_filesystem() returned error",
                    cli_info,
                    &Distro::default(),
                ));
                process::exit(1);
            });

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
            .filter(|lvm| lvm.part_type.contains("8E00") && lvm.fstype == "LVM2_member")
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
            // Non-filesystem entries remain unknown until a real guest OS is found.
            if discovery::non_filesystem(partition) || partition.part_type.contains("EF00") {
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
                    let fstype = Self::decrypted_filesystem().unwrap_or_else(|error| {
                        error!("Cannot identify decrypted root filesystem: {error:#}");
                        process::exit(1);
                    });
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

    fn decrypted_filesystem() -> Result<String> {
        let kind = Self::get_partition_filesystem(constants::ADE_OSENCRYPT_PATH)?;
        if kind.is_empty() || kind.starts_with("crypto_") || kind == "swap" {
            bail!("Decrypted recovery root has no supported filesystem signature");
        }
        Ok(kind)
    }

    fn ade_set_no_lvm_partiton_fs(partitions: &mut [PartInfo]) -> Result<()> {
        for part in partitions.iter_mut().filter(|part| part.fstype == "crypt?") {
            part.fstype = Self::decrypted_filesystem()?;
        }
        Ok(())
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

    fn enable_ade(
        cli_info: &mut CliInfo,
        partition_details: &mut [PartInfo],
        distro: &mut Distro,
        boot_partition: i32,
    ) {
        match ade::prepare_ade_environment(cli_info, partition_details, boot_partition).is_err() {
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
                        "8300" | "8304" => {}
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

        let recovery =
            discovery::recovery_kind(&mut partition_details, cli_info).unwrap_or_else(|error| {
                error!("Cannot classify recovery disk: {error:#}");
                process::exit(1);
            });
        match recovery {
            RecoveryKind::Ade { boot_partition } => {
                distro.ade_boot_partition = Some(boot_partition);
                Self::enable_ade(
                    cli_info,
                    &mut partition_details,
                    &mut distro,
                    boot_partition,
                );
                Self::ade_prepare_lv(&mut partition_details, &mut distro);
            }
            RecoveryKind::DiscoverOs => {
                if partition_details
                    .iter()
                    .any(|part| part.part_type == "8E00" && part.fstype == "LVM2_member")
                {
                    let _ = helper::run_cmd("vgchange -ay");
                }
                Self::build_logical_volume_details(&mut partition_details, cli_info, &mut distro);
            }
        }

        let distro_name = match Self::what_distro_name_version(
            &mut partition_details,
            cli_info,
            &mut distro,
        ) {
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
        Self::ade_set_no_lvm_partiton_fs(&mut partition_details).unwrap_or_else(|error| {
            error!("Cannot identify decrypted root filesystem: {error:#}");
            process::exit(1);
        });
        partition_details.retain(|part| !discovery::non_filesystem(part));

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
