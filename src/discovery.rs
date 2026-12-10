// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the terms found in the LICENSE file in the root of this source tree.

//! Signature probing and recovery-path selection before guest OS identification.
//!
//! This module inspects filesystem/partition metadata and supported detached
//! headers. It does not identify a distro, activate LVM, decrypt data, repair
//! filesystems or execute actions; those remain in `distro`, `ade` and chroot code.
//! [`RecoveryKind::DiscoverOs`] requests an OS search, not proof of plaintext.
//!
//! Inspection can normalize legacy EFI roles and assign the legacy `crypt?`
//! marker to a uniquely selected ADE candidate. Header structure and candidate
//! selection do not prove that a key works or that decrypted content is an OS.
//!
//! Partition-type normalization is incomplete. ADE does not require a root-type
//! allowlist; the decrypted signature determines filesystem versus LVM handling.
//! Ordinary plaintext LVM and existing volume names retain their constraints.
//!
//! See the repository's `DISCOVERY.md` for the upstream-to-current behavior map,
//! function contracts, inspection side effects, errors and validation boundaries.

use crate::{cli::CliInfo, constants, distro::PartInfo, helper, mount};
use anyhow::{Context, Result, bail};
use log::{info, warn};
use std::{
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Output},
};

/// Workflow choice; neither variant substitutes for subsequent OS validation.
#[derive(Debug, PartialEq)]
pub(crate) enum RecoveryKind {
    /// Continue ordinary OS discovery without claiming the disk is plaintext.
    DiscoverOs,
    /// Use the inspected header-bearing boot partition and the marked root candidate.
    Ade { boot_partition: i32 },
}

/// Require a successful command and UTF-8 stdout; every nonzero exit is an error.
pub(crate) fn checked_output(program: &str, arguments: &[&str]) -> Result<String> {
    let output = Command::new(program)
        .args(arguments)
        .output()
        .with_context(|| format!("Cannot run {program} during disk discovery"))?;
    if !output.status.success() {
        bail!(
            "{program} failed during disk discovery: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    String::from_utf8(output.stdout).context("Invalid disk-discovery command output")
}

fn filesystem_result(output: Output) -> Result<String> {
    match output.status.code() {
        Some(0) => {
            let value =
                String::from_utf8(output.stdout).context("Invalid filesystem probe output")?;
            let fields: Vec<_> = value.split_whitespace().collect();
            // blkid can succeed for partition metadata even when TYPE is absent.
            if fields.is_empty() {
                return Ok(String::new());
            }
            if fields.len() != 1
                || !fields[0]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_+-".contains(c))
            {
                bail!("Filesystem probe returned an ambiguous or invalid type");
            }
            Ok(fields[0].to_string())
        }
        Some(2) if output.stdout.is_empty() && output.stderr.is_empty() => Ok(String::new()),
        _ => bail!(
            "Filesystem probe failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
    }
}

/// Probe uncached filesystem TYPE, keeping absent signatures distinct from errors.
///
/// Empty TYPE with exit 0 can mean partition metadata only; empty stdout/stderr
/// with exit 2 also means unknown. Neither result implies encryption.
pub(crate) fn filesystem(device: &str) -> Result<String> {
    let _readable =
        fs::File::open(device).with_context(|| format!("Cannot read recovery device {device}"))?;
    let output = Command::new("blkid")
        .args(["-p", "-o", "value", "-s", "TYPE", "--", device])
        .output()
        .with_context(|| format!("Cannot probe recovery device {device}"))?;
    filesystem_result(output).with_context(|| format!("Cannot identify filesystem on {device}"))
}

/// Require a mountable root filesystem or an LVM PV after successful decryption.
pub(crate) fn decrypted_filesystem(device: &str) -> Result<String> {
    let kind = filesystem(device)?;
    match kind.as_str() {
        "xfs" | "ext2" | "ext3" | "ext4" | "btrfs" | "LVM2_member" => Ok(kind),
        _ => bail!("Decrypted recovery root has an unknown or unsupported signature: {kind:?}"),
    }
}

/// Normalize known partition-role identifiers, not per-device or filesystem UUIDs.
///
/// Unmapped values are preserved in uppercase. This table is not exhaustive and
/// does not make an unfamiliar type acceptable to every downstream recovery path.
pub(crate) fn partition_type(value: &str) -> String {
    match value.to_ascii_lowercase().as_str() {
        "4f68bce3-e8cd-4db1-96e7-fbcaf984b709" => "8304",
        "c12a7328-f81f-11d2-ba4b-00a0c93ec93b" => "EF00",
        "0657fd6d-a4ab-43c4-84e5-0933c84b4f4f" | "0x82" => "8200",
        "21686148-6449-6e6f-744e-656564454649" => "EF02",
        "0fc63daf-8483-4772-8e79-3d69d8477de4" | "0x83" => "8300",
        "e6d6d379-f507-44c2-a23c-238f2a3df928" | "0x8e" => "8E00",
        "0x5" | "0x05" | "0xf" | "0x0f" | "0x85" => "extended",
        "0x6" | "0x06" | "0xb" | "0x0b" | "0xc" | "0x0c" => "0700",
        _ => return value.to_ascii_uppercase(),
    }
    .to_string()
}

/// Identify the current entries skipped during OS search and trimmed after OS proof.
pub(crate) fn non_filesystem(partition: &PartInfo) -> bool {
    partition.fstype.is_empty()
        || partition.fstype == "swap"
        || matches!(partition.part_type.as_str(), "extended" | "EF02" | "0C01")
}

/// Restrict confirmed ADE OS discovery to its selected payload, not the clear boot.
pub(crate) fn os_candidate(partition: &PartInfo, ade_root: Option<i32>) -> bool {
    !non_filesystem(partition)
        && !partition.part_type.contains("EF00")
        && ade_root.is_none_or(|number| partition.number == number)
}

/// Parse numeric table rows without the old six-partition/leading-digit limit.
pub(crate) fn sgdisk_partitions(output: &str) -> Result<Vec<(String, String)>> {
    let mut partitions = Vec::new();
    for line in output.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        if fields
            .first()
            .and_then(|value| value.parse::<i32>().ok())
            .is_none()
        {
            continue;
        }
        if fields.len() < 6 {
            bail!("Incomplete partition-table row: {line}");
        }
        if fields[0] == "0" {
            bail!("Invalid partition number");
        }
        let kind = partition_type(fields[5]);
        if !matches!(kind.as_str(), "extended" | "EF02" | "0C01") {
            partitions.push((fields[0].to_string(), kind));
        }
    }
    Ok(partitions)
}

fn select_recovery(
    partitions: &mut [PartInfo],
    headers: &[i32],
    credentials: bool,
) -> Result<RecoveryKind> {
    let encrypted: Vec<_> = partitions
        .iter()
        .filter(|part| part.fstype == "crypto_LUKS")
        .map(|part| part.number)
        .collect();
    if headers.is_empty() {
        if !encrypted.is_empty() {
            bail!(
                "LUKS encryption detected without a supported ADE detached header; refusing plaintext recovery"
            );
        }
        if credentials {
            bail!("ADE credentials were supplied but no supported ADE detached header was found");
        }
        return Ok(RecoveryKind::DiscoverOs);
    }
    if headers.len() != 1 {
        bail!("Multiple ADE boot headers found; cannot bind encrypted recovery");
    }
    let boot = headers[0];
    let candidates: Vec<_> = partitions
        .iter()
        .filter(|part| {
            part.number != boot
                && !matches!(
                    part.part_type.as_str(),
                    "EF00" | "EF02" | "0C01" | "extended" | "8200"
                )
                && (part.fstype.is_empty() || part.fstype == "crypto_LUKS")
        })
        .map(|part| part.number)
        .collect();
    if candidates.len() != 1 {
        bail!("ADE header found but its encrypted root partition is missing or ambiguous");
    }
    let root = candidates[0];
    for part in partitions.iter_mut().filter(|part| part.number == root) {
        part.fstype = "crypt?".to_string();
    }
    Ok(RecoveryKind::Ade {
        boot_partition: boot,
    })
}

fn inspect_mounted_partition(root: &Path) -> Result<(bool, bool)> {
    let efi = match fs::metadata(root.join("EFI")) {
        Ok(metadata) => metadata.is_dir(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error).context("Cannot inspect recovery EFI directory metadata"),
    };
    let header = root.join("luks/osluksheader");
    match fs::symlink_metadata(&header) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok((efi, false)),
        Err(error) => Err(error).context("Cannot inspect ADE header metadata"),
        Ok(metadata) => {
            if (!metadata.is_file() && !metadata.file_type().is_symlink())
                || !fs::canonicalize(&header)?.starts_with(fs::canonicalize(root)?)
                || !fs::metadata(&header)?.is_file()
            {
                bail!("ADE header is not a regular file bound to the recovery partition");
            }
            let path = header.to_str().context("Invalid ADE header path")?;
            checked_output("cryptsetup", &["isLuks", path])
                .context("Invalid or unreadable ADE detached header")?;
            Ok((efi, true))
        }
    }
}

fn mount_target_result(output: Output, allow_same_source_mounts: bool) -> Result<Option<PathBuf>> {
    #[derive(serde::Deserialize)]
    struct MountTarget {
        target: PathBuf,
        source: PathBuf,
        fsroot: PathBuf,
    }
    #[derive(serde::Deserialize)]
    struct Mounts {
        filesystems: Vec<MountTarget>,
    }
    if output.status.code() == Some(1) && output.stdout.is_empty() && output.stderr.is_empty() {
        return Ok(None);
    }
    if !output.status.success() {
        bail!(
            "Cannot inspect recovery mount: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let mounts: Mounts = serde_json::from_slice(&output.stdout)
        .context("Invalid existing recovery mount inventory")?;
    let Some(first) = mounts.filesystems.first() else {
        bail!("Recovery filesystem has multiple or unrecognized existing mounts");
    };
    if (!allow_same_source_mounts && mounts.filesystems.len() != 1)
        || mounts.filesystems.iter().any(|mount| {
            !mount.target.is_absolute()
                || !mount.source.is_absolute()
                || mount.source != first.source
                || mount.fsroot != Path::new("/")
        })
    {
        bail!("Recovery filesystem has multiple or unrecognized existing mounts");
    }
    Ok(mounts
        .filesystems
        .into_iter()
        .map(|mount| mount.target)
        .min())
}

fn mount_target(selector: &str, path: &str) -> Result<Option<PathBuf>> {
    let output = Command::new("findmnt")
        .args([
            "--json",
            "--list",
            "--output",
            "TARGET,SOURCE,FSROOT",
            selector,
            path,
        ])
        .output()
        .context("Cannot inspect recovery mounts")?;
    mount_target_result(output, selector == "--source")
}

/// Locate an existing mount of the entire requested filesystem, without owning it.
pub(crate) fn existing_mount(device: &str) -> Result<Option<PathBuf>> {
    mount_target("--source", device)
}

/// Mount a known filesystem for inspection without replaying its journal.
pub(crate) fn mount_read_only(device: &str, target: &str, kind: &str) -> Result<()> {
    mount_for_inspection(kind, |options| {
        checked_output("mount", &["-t", kind, "-o", options, device, target]).map(|_| ())
    })
    .with_context(|| format!("Cannot inspect known filesystem on {device} read-only"))
}

fn mount_for_inspection(kind: &str, mut mount: impl FnMut(&str) -> Result<()>) -> Result<()> {
    let options = match kind {
        "xfs" => "ro,norecovery,nouuid",
        "ext3" | "ext4" => "ro,noload",
        "btrfs" => "ro,rescue=nologreplay",
        "ext2" | "vfat" => "ro",
        _ => bail!("Unsupported filesystem for read-only inspection: {kind:?}"),
    };
    match mount(options) {
        Err(error) if kind == "btrfs" => {
            warn!("Btrfs mount with {options} failed; trying legacy no-replay option: {error:#}");
            mount("ro,nologreplay").with_context(|| {
                format!("Btrfs mount with {options} also failed: {error:#}")
            })
        }
        result => result,
    }
}

/// Inspect fresh signature inventory and select ordinary discovery or supported ADE.
///
/// May update legacy EFI roles and the selected root's in-memory marker. Newly
/// mounted inspection filesystems are read-only and unmounted; existing mounts
/// are reused unchanged. Any error must abort recovery, not select a fallback.
pub(crate) fn recovery_kind(partitions: &mut [PartInfo], cli: &CliInfo) -> Result<RecoveryKind> {
    let needs_header = partitions
        .iter()
        .any(|part| part.fstype.is_empty() || part.fstype == "crypto_LUKS")
        || !cli.ade_password.is_empty();
    let needs_efi = !partitions.iter().any(|part| part.part_type == "EF00")
        && partitions.iter().any(|part| part.fstype == "vfat");
    if !needs_header && !needs_efi {
        return Ok(RecoveryKind::DiscoverOs);
    }
    mount::mkdir_assert()?;
    if mount_target("--mountpoint", constants::ASSERT_PATH)?.is_some() {
        bail!("Recovery discovery mountpoint is in use");
    }
    let disk = helper::get_recovery_disk_path(cli);
    let mut headers = Vec::new();
    let mut efi_number = partitions
        .iter()
        .find(|part| part.part_type == "EF00")
        .map(|part| part.number);
    for part in partitions.iter_mut() {
        let kind = part.fstype.as_str();
        let inspect = (needs_header
            && matches!(kind, "xfs" | "ext2" | "ext3" | "ext4" | "vfat" | "btrfs"))
            || (needs_efi && kind == "vfat");
        if !inspect {
            continue;
        }
        let device = format!("{disk}{}", part.number);
        let (efi, header) = if let Some(root) = existing_mount(&device)? {
            inspect_mounted_partition(&root)?
        } else {
            mount_read_only(&device, constants::ASSERT_PATH, kind)?;
            let inspected = inspect_mounted_partition(Path::new(constants::ASSERT_PATH));
            let unmounted = checked_output("umount", &[constants::ASSERT_PATH]);
            unmounted.context("Cannot unmount the recovery discovery filesystem")?;
            inspected?
        };
        if header {
            headers.push(part.number);
        }
        if kind == "vfat" && efi {
            if efi_number.is_some_and(|number| number != part.number) {
                bail!("Multiple recovery EFI partitions found");
            }
            part.part_type = "EF00".to_string();
            efi_number = Some(part.number);
            info!("Confirmed EFI filesystem on recovery partition {device}");
        }
    }
    select_recovery(partitions, &headers, !cli.ade_password.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{os::unix::process::ExitStatusExt, process::ExitStatus};

    #[test]
    fn btrfs_inspection_only_tries_no_replay_mounts() {
        let mut attempts = Vec::new();
        mount_for_inspection("btrfs", |options| {
            attempts.push(options.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(attempts, ["ro,rescue=nologreplay"]);

        for legacy_supported in [true, false] {
            attempts.clear();
            let result = mount_for_inspection("btrfs", |options| {
                attempts.push(options.to_owned());
                match options {
                    "ro,rescue=nologreplay" => bail!("canonical mount failed"),
                    "ro,nologreplay" if legacy_supported => Ok(()),
                    _ => bail!("legacy mount failed"),
                }
            });
            assert_eq!(attempts, ["ro,rescue=nologreplay", "ro,nologreplay"]);
            if legacy_supported {
                result.unwrap();
            } else {
                let error = format!("{:#}", result.unwrap_err());
                assert!(error.contains("canonical mount failed"));
                assert!(error.contains("legacy mount failed"));
            }
        }
    }
    fn part(number: i32, kind: &str, fs: &str) -> PartInfo {
        PartInfo {
            number,
            part_type: kind.to_string(),
            fstype: fs.to_string(),
            ..PartInfo::default()
        }
    }
    fn output(code: i32, stdout: &str, stderr: &str) -> Output {
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }
    #[test]
    fn mount_inventory_distinguishes_absence_from_busy_and_probe_errors() {
        assert_eq!(mount_target_result(output(1, "", ""), false).unwrap(), None);
        assert_eq!(
            mount_target_result(output(
                0,
                r#"{"filesystems":[{"target":"/tmp/assert","source":"/dev/sdc1","fsroot":"/"}]}"#,
                ""
            ), false)
            .unwrap(),
            Some(PathBuf::from("/tmp/assert"))
        );
        for (code, stdout, stderr) in [
            (1, "", "permission denied"),
            (1, "/tmp/assert", ""),
            (32, "", ""),
            (0, "invalid JSON", ""),
            (0, r#"{"filesystems":[]}"#, ""),
            (
                0,
                r#"{"filesystems":[{"target":"/one"},{"target":"/two"}]}"#,
                "",
            ),
        ] {
            assert!(mount_target_result(output(code, stdout, stderr), false).is_err());
        }
    }
    #[test]
    fn existing_source_mounts_require_the_same_complete_filesystem() {
        let repeated = r#"{"filesystems":[
            {"target":"/investigateroot/boot","source":"/dev/sdd16","fsroot":"/"},
            {"target":"/boot","source":"/dev/sdd16","fsroot":"/"}
        ]}"#;
        assert_eq!(
            mount_target_result(output(0, repeated, ""), true).unwrap(),
            Some(PathBuf::from("/boot"))
        );
        assert!(mount_target_result(output(0, repeated, ""), false).is_err());
        for invalid in [
            repeated.replace(r#""fsroot":"/""#, r#""fsroot":"/subdirectory""#),
            repeated.replacen("/dev/sdd16", "/dev/sde16", 1),
            repeated.replacen("/dev/sdd16", "unrecognized", 1),
            repeated.replacen(r#""target":"/boot""#, r#""target":"""#, 1),
            r#"{"filesystems":[{"target":"/boot","source":"/dev/sdd16"}]}"#.to_string(),
            r#"{"filesystems":[{"target":"relative","source":"/dev/sdd16","fsroot":"/"}]}"#
                .to_string(),
        ] {
            assert!(mount_target_result(output(0, &invalid, ""), true).is_err());
        }
    }
    #[test]
    fn confirmed_ade_os_search_does_not_repair_clear_boot_or_ancillary_filesystems() {
        let mut parts = [
            part(1, "EF00", "vfat"),
            part(2, "8300", "xfs"),
            part(4, "unmapped", "crypt?"),
            part(6, "8300", "ext4"),
            part(8, "8E00", "LVM2_member"),
        ];
        let selected = |parts: &[PartInfo], root| {
            parts
                .iter()
                .filter(|part| os_candidate(part, root))
                .map(|part| part.number)
                .collect::<Vec<_>>()
        };
        assert_eq!(selected(&parts, Some(4)), vec![4]);
        parts[2].fstype = "LVM2_member".to_string();
        assert_eq!(selected(&parts, Some(4)), vec![4]);
        assert_eq!(selected(&parts, None), vec![2, 4, 6, 8]);
        assert!(selected(&parts, Some(99)).is_empty());
    }
    #[test]
    fn unknown_filesystems_remain_unknown_and_errors_remain_errors() {
        for code in [0, 2] {
            assert_eq!(filesystem_result(output(code, "", "")).unwrap(), "");
        }
        for (code, out, err) in [
            (0, "xfs ext4", ""),
            (0, "crypt?", ""),
            (2, "", "denied"),
            (8, "ext4", "ambivalent"),
            (4, "", "I/O error"),
        ] {
            assert!(filesystem_result(output(code, out, err)).is_err());
        }
        for kind in ["xfs", "ext4", "vfat", "LVM2_member", "crypto_LUKS", "swap"] {
            assert_eq!(
                filesystem_result(output(0, &format!("{kind}\n"), "")).unwrap(),
                kind
            );
        }
    }
    #[test]
    fn varied_plaintext_layouts_do_not_request_ade_from_unknown_partitions() {
        for (root_type, root_fs) in [
            ("8300", "ext4"),
            ("8304", "xfs"),
            ("8E00", "LVM2_member"),
            ("8300", "btrfs"),
        ] {
            for unknown_number in [1, 4, 9, 17] {
                let mut parts = vec![
                    part(unknown_number, "8300", ""),
                    part(20, root_type, root_fs),
                    part(21, "8200", "swap"),
                ];
                assert_eq!(
                    select_recovery(&mut parts, &[], false).unwrap(),
                    RecoveryKind::DiscoverOs
                );
                assert_eq!(parts[0].fstype, "");
                parts.reverse();
                assert_eq!(
                    select_recovery(&mut parts, &[], false).unwrap(),
                    RecoveryKind::DiscoverOs
                );
            }
        }
    }
    #[test]
    fn no_os_proof_is_not_invented_by_an_unknown_only_inventory() {
        let mut parts = vec![part(4, "8300", "")];
        assert_eq!(
            select_recovery(&mut parts, &[], false).unwrap(),
            RecoveryKind::DiscoverOs
        );
        assert!(non_filesystem(&parts[0]));
        assert!(parts.iter().all(|part| !part.contains_os));
    }
    #[test]
    fn detached_header_selects_unknown_lvm_and_non_lvm_roots() {
        for kind in [
            "8E00",
            "8300",
            "8304",
            "8305",
            "0700",
            "b921b045-1df0-41c3-af44-4c6f280d3fae",
            "unmapped",
        ] {
            let mut parts = vec![part(2, "8300", "ext4"), part(7, kind, "")];
            assert_eq!(
                select_recovery(&mut parts, &[2], false).unwrap(),
                RecoveryKind::Ade { boot_partition: 2 }
            );
            assert_eq!(parts[1].fstype, "crypt?");
        }
    }
    #[test]
    fn partition_type_alone_cannot_disambiguate_multiple_opaque_roots() {
        let mut parts = vec![
            part(1, "8300", ""),
            part(2, "8300", "xfs"),
            part(5, "8E00", ""),
        ];
        assert!(select_recovery(&mut parts, &[2], true).is_err());
        assert!(parts.iter().all(|part| part.fstype != "crypt?"));
        parts[0].part_type = "unmapped".to_string();
        assert!(select_recovery(&mut parts, &[2], false).is_err());
        assert!(parts.iter().all(|part| part.fstype != "crypt?"));
    }
    #[test]
    fn ade_does_not_select_reserved_entries_or_a_clear_payload_from_type_alone() {
        let mut parts = vec![
            part(2, "8300", "ext4"),
            part(7, "unmapped", ""),
            part(9, "8E00", "xfs"),
        ];
        for kind in ["EF00", "EF02", "0C01", "extended", "8200"] {
            parts.push(part(parts.len() as i32 + 20, kind, ""));
        }
        assert_eq!(
            select_recovery(&mut parts, &[2], false).unwrap(),
            RecoveryKind::Ade { boot_partition: 2 }
        );
        assert_eq!(parts[1].fstype, "crypt?");
        assert_eq!(parts[2].fstype, "xfs");
        assert!(parts[3..].iter().all(|part| part.fstype.is_empty()));
    }
    #[test]
    fn missing_invalid_or_ambiguous_encryption_metadata_cannot_select_plaintext() {
        let mut luks = vec![part(3, "8300", "crypto_LUKS")];
        assert!(select_recovery(&mut luks, &[], false).is_err());
        let mut unknown = vec![part(2, "8300", "ext4"), part(3, "8300", "")];
        assert!(select_recovery(&mut unknown, &[], true).is_err());
        assert!(select_recovery(&mut unknown, &[2, 4], false).is_err());
        let mut multi = vec![
            part(2, "8300", "ext4"),
            part(3, "8E00", ""),
            part(7, "8E00", ""),
        ];
        assert!(select_recovery(&mut multi, &[2], false).is_err());
        let mut clear = vec![part(2, "8300", "ext4"), part(3, "8300", "xfs")];
        assert!(select_recovery(&mut clear, &[2], false).is_err());
    }
    #[test]
    fn partition_roles_and_high_partition_numbers_are_preserved() {
        assert_eq!(partition_type("0x8e"), "8E00");
        assert_eq!(partition_type("0x83"), "8300");
        assert_eq!(partition_type("0x05"), "extended");
        let parsed=sgdisk_partitions("Number Start End Size Code Name\n1 2048 4095 1024 KiB 8300 Linux\n7 8192 9000 404 KiB EF02 BIOS\n12 10000 20000 5 MiB 8E00 LVM\n").unwrap();
        assert_eq!(
            parsed,
            vec![
                ("1".to_string(), "8300".to_string()),
                ("12".to_string(), "8E00".to_string())
            ]
        );
        assert!(sgdisk_partitions("1 invalid\n").is_err());
    }
    #[test]
    fn on_disk_luks_and_detached_header_share_the_confirmed_ade_marker() {
        let mut parts = vec![part(2, "8300", "ext4"), part(8, "8300", "crypto_LUKS")];
        assert_eq!(
            select_recovery(&mut parts, &[2], false).unwrap(),
            RecoveryKind::Ade { boot_partition: 2 }
        );
        assert_eq!(parts[1].fstype, "crypt?");
    }
    #[test]
    fn non_filesystem_roles_are_not_os_mount_candidates() {
        for item in [
            part(1, "8300", ""),
            part(3, "8200", "swap"),
            part(4, "extended", ""),
            part(7, "EF02", ""),
            part(8, "0C01", ""),
        ] {
            assert!(non_filesystem(&item));
        }
        assert!(!non_filesystem(&part(2, "8300", "xfs")));
    }
    #[test]
    fn filesystem_probe_does_not_infer_encryption_from_a_device_filename() {
        let path = std::env::temp_dir().join(format!("alar-crypt-probe-{}", std::process::id()));
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        file.set_len(65536).unwrap();
        let result = filesystem(path.to_str().unwrap());
        let decrypted = decrypted_filesystem(path.to_str().unwrap());
        fs::remove_file(&path).unwrap();
        assert_eq!(result.unwrap(), "");
        assert!(decrypted.is_err());
        assert!(filesystem(path.to_str().unwrap()).is_err());
    }

    #[test]
    fn header_inspection_rejects_nonfiles_and_paths_outside_the_partition() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(format!("alar-header-probe-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        fs::create_dir(root.join("luks")).unwrap();
        assert_eq!(inspect_mounted_partition(&root).unwrap(), (false, false));
        fs::create_dir(root.join("EFI")).unwrap();
        assert_eq!(inspect_mounted_partition(&root).unwrap(), (true, false));
        let header = root.join("luks/osluksheader");
        fs::create_dir(&header).unwrap();
        assert!(inspect_mounted_partition(&root).is_err());
        fs::remove_dir(&header).unwrap();
        symlink("/etc/os-release", &header).unwrap();
        assert!(inspect_mounted_partition(&root).is_err());
        fs::remove_file(&header).unwrap();
        symlink(root.join("missing"), &header).unwrap();
        assert!(inspect_mounted_partition(&root).is_err());
        fs::remove_file(&header).unwrap();
        fs::remove_dir(root.join("luks")).unwrap();
        fs::remove_dir(root.join("EFI")).unwrap();
        symlink("EFI", root.join("EFI")).unwrap();
        assert!(inspect_mounted_partition(&root).is_err());
        fs::remove_file(root.join("EFI")).unwrap();
        fs::remove_dir(root).unwrap();
    }
}
