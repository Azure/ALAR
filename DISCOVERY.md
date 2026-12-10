# Filesystem and ADE discovery

The [previous implementation](https://github.com/Azure/ALAR/blob/17b962c16ac7aa4fd944b5174a459fa424277d8c/src/distro.rs)
matched text from `file -sL` and turned every unrecognized result into `crypt?`.
An unused partition could therefore send a plaintext guest down the Azure Disk
Encryption (ADE) path. **No signature means unknown, not encrypted or proven
plaintext.** ALAR now separates signature probing, ADE selection, and guest OS
identification.

## Discovery flow

1. **Build the inventory.** [distro.rs](src/distro.rs) obtains the target disk
   and partition table and owns `PartInfo` and `Distro`.
   [discovery.rs](src/discovery.rs) parses numeric `sgdisk -p` rows without
   limiting the count, rejects truncated rows and partition zero, filters
   known reserved/container roles, and normalizes known GPT and MBR types.
   The `partx` fallback validates its rows in `distro.rs`. Role codes such as
   `8304` (x86-64 Linux root) and `8E00` (LVM) are not disk `PARTUUID`s,
   filesystem `UUID`s, or proof of a payload type. Unknown roles are retained.
2. **Probe signatures.** Discovery opens the device read-only and runs
   `blkid -p -o value -s TYPE -- <device>` to bypass the cache. It retains an
   empty `fstype` when no `TYPE` is found:

   | Result | Interpretation |
   | --- | --- |
   | Exit 0, one valid token | Identified signature. Tokens allow ASCII letters, digits, `_`, `+` and `-`. |
   | Exit 0, no type | Unknown; partition-entry metadata can exist without a filesystem signature. |
   | Exit 2, empty stdout and stderr | Unknown. |
   | Ambiguous status, invalid output or device/tool failure | Error, not an unknown-signature fallback. |

3. **Choose a recovery path.** `recovery_kind` inspects eligible clear
   filesystems for a detached header when a signature is unknown, inline LUKS
   is detected, or an explicit ADE credential is supplied. It also checks FAT
   for an actual `EFI` directory when no `EF00` entry exists. Without either
   inspection trigger it returns `DiscoverOs` directly. Discovery checks
   credential presence only; it does not read or validate keys.

   | Evidence | Decision |
   | --- | --- |
   | No detached header, inline LUKS, or explicit ADE credential | `DiscoverOs`. This permits ordinary OS discovery; it does not prove the disk is plaintext. |
   | Inline LUKS or explicit credentials without a supported detached header | Fail; do not retry as ordinary recovery. |
   | One valid header and exactly one eligible root | `Ade { boot_partition }`, with `crypt?` marking only the selected root. |
   | Invalid or multiple headers, or no unique eligible root | Fail; neither partition order nor credentials resolve ambiguity. |

   The header must be a regular file at `luks/osluksheader`, resolve inside
   the inspected filesystem, and pass `cryptsetup isLuks`. A dangling or
   escaping symlink is an error. An eligible root is a non-boot partition
   with an unknown or `crypto_LUKS` signature, excluding EFI, BIOS boot,
   reserved, extended-container and swap roles. No Linux root/LVM type
   allowlist applies. Another eligible opaque partition makes the result
   ambiguous; `8E00` does not break the tie.
4. **Identify the guest.** Ordinary OS discovery skips EFI and non-filesystem
   entries; ordinary LVM requires both `8E00` and an `LVM2_member` signature.
   An unknown-only disk fails OS discovery rather than triggering ADE. For ADE,
   [ade.rs](src/ade.rs) opens the selected payload, and the decrypted signature
   determines filesystem versus LVM recovery. Only XFS, ext2/3/4, btrfs and
   `LVM2_member` are accepted after decryption; there is no XFS default. A
   failed signature probe triggers cleanup of the recovery mapping opened by
   ALAR; a cleanup failure is reported alongside the probe error.
   The distro layer saves the ADE root number before LVM preparation changes
   its marker and searches only that partition for the OS. It does not fsck
   the clear boot partition as a possible root.
5. **Assemble the chroot.** After finding a real OS, ALAR drops non-filesystem
   ancillary entries (including unknown, swap, `extended`, `EF02` and `0C01`).
   [prepare_chroot.rs](src/prepare_chroot.rs) reuses the saved header-bearing
   partition for ADE and errors if it is missing. For ordinary recovery, boot
   selection remains the first non-OS, non-EFI entry. Action execution is
   unchanged.

Classification takes a fresh signature-probed inventory. Its only mutations are
in memory: `EF00` for an inspected FAT EFI partition and `crypt?` for the
confirmed ADE candidate. A header proves supported structure, not Azure
provenance, a usable key, or a bootable OS. On error, discard the partially
classified inventory rather than using it as a fallback.

## Mount ownership and key safety

Header inspection considers XFS, ext2/3/4, vfat and btrfs. EFI-only inspection
considers vfat. Discovery does not mount raw, LVM-member or LUKS payloads during
inspection. The `/tmp/assert` scratch path must be unoccupied. Checked `findmnt`
JSON (`TARGET,SOURCE,FSROOT`) distinguishes an empty exit-1 no-match from
invalid metadata and command failures. Stacked scratch mounts are rejected.

Discovery and ADE header access borrow existing whole-filesystem mounts
without changing their options or unmounting them. Multiple aliases are
accepted only for absolute paths, identical sources and `FSROOT=/`; subtree
mounts and conflicting sources are rejected. Borrowing avoids a second
`ro,noload` ext4 mount when the first is already read-write.

| Filesystem | Options for newly owned inspection mounts |
| --- | --- |
| XFS | `ro,norecovery,nouuid` |
| ext3/ext4 | `ro,noload` |
| btrfs | `ro,rescue=nologreplay`; legacy `ro,nologreplay` if the first mount fails |
| ext2/vfat | `ro` |

Both Btrfs options disable log replay; ALAR never retries with bare `ro`.
These mounts avoid requesting journal replay where applicable and are
unmounted even when inspection fails. Unmount errors are reported. Discovery
may create a scratch directory and temporarily change the host mount table;
it does not request fsck, decryption or partition-table writes.

ADE uses BEK delivery or a manual key. On an already-unlocked repair VM,
`cryptsetup luksOpen --test-passphrase` validates the requested key before
ALAR unmounts the root, deactivates its VG or closes `osencrypt`. A rejected
key leaves that context intact. ALAR probes the existing mapping to determine
whether VG deactivation is needed; deactivation or close failure stops
recovery. Without an already-unlocked mount, ALAR attempts the open directly.
`cryptsetup` receives paths as separate arguments. Temporary manual-key files
are removed on success or failure, including header-access errors, and a
failed open does not trigger a close of an unopened mapping.

Successful repair can still activate/import VGs, run fsck, mount writable and
execute modifying actions. Ordinary `vgchange -ay` is still global when the
recognized PV condition is met. Existing VG/LV naming and mount constraints
remain; the change does not add inline-only LUKS or general multi-PV/multi-OS
support.

## Validation and support boundaries

The final live matrix used architecture-specific GNU builds from the same
runtime (`a2c3e7a`):

| Architecture | Guest cases | Action runs | Distinct repaired boots |
| --- | ---: | ---: | ---: |
| x86_64 | 29 | 87 | 58 |
| ARM64 | 3 | 9 | 6 |
| **Total** | **32** | **96** | **64** |

31 cases exercised production actions; SLES 12 exercised only the embedded
framework control. ARM64 guests were Ubuntu 26.04, Debian 13 and Oracle Linux
10.2. The matrix covered repeat runs, inactive VGs where applicable, and
actual repaired boots.

Separate live ADE checks verified platform BEK and manual-key recovery,
including already-unlocked and restarted repair VMs. Ubuntu 24.04 non-LVM
and RHEL 8.10 LVM recovered and booted encrypted; repaired RHEL 8 boots
retained SELinux Enforcing. In the dirty, already-mounted Ubuntu wrong-key
case, disk writes stayed at **226 -> 226 sectors**, with the existing mount
and mapping preserved, temporary key removed and no action run. Missing
platform keys and detached headers were tested separately. Disposable
encrypted fixtures also exercised real `cryptsetup` with temporary keys; they
were not Azure ADE guests.

At the live-tested runtime commit, all 17 Rust tests passed on x86_64
(GNU and musl) and native ARM64 (GNU).
GNU/musl release builds passed on both architectures. All four
[hosted CI jobs](https://github.com/jonathanbrenes/ALAR-jbrenes/actions/runs/48184293400)
passed: stable and beta on x86_64 and native ARM64.

```sh
cargo test --locked --offline --target x86_64-unknown-linux-gnu -- --skip telemetry::tests::run_tests
cargo doc --no-deps --document-private-items --locked --offline --target x86_64-unknown-linux-gnu
```

`--offline` controls dependency resolution, not runtime network activity; the
test command skips the networked telemetry test. Coverage is limited to the
tested layouts and workflows. Oracle Linux 8.10 was qualified for plaintext
discovery, not ADE. See the [PR validation record](https://github.com/Azure/ALAR/pull/41)
for exact image pins, artifact hashes and supporting evidence.

### Targeted runtime retest

The 32-case matrix remains attributed to `a2c3e7a`. The later Btrfs and ADE
cleanup fixes in `0265d58` passed all 19 Rust tests
(`cargo test --locked --offline --target x86_64-unknown-linux-gnu`) and
targeted live checks on a rebuilt x86_64 Linux binary:

- On Linux 7.0, Btrfs discovery and repair completed using the current
  no-replay option, with no inspection mount left behind. The legacy fallback
  was unit-tested, not retested on an older live kernel.
- A disposable encrypted payload with an unsupported decrypted signature
  was rejected before action execution, and ALAR closed `rescueencrypt`.
- A wrong key left the existing unlocked mount and mapping intact.
  Whole-disk sectors written stayed at **117,528** before and after the check.
