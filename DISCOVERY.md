# Filesystem and ADE discovery architecture

This guide documents [the discovery module](src/discovery.rs), its integration
with [distro.rs](src/distro.rs), and the behavior changes from the
[pre-split upstream implementation](https://github.com/Azure/ALAR/blob/17b962c16ac7aa4fd944b5174a459fa424277d8c/src/distro.rs).
It describes the implementation as it exists, including its remaining limits.
**This was a behavioral correction as well as a module extraction, not a
file-only move or a claim of support for every partition layout.**

## Why the split was needed

Previously, `Distro::get_partition_filesystem` interpreted the lowercased output
of `file -sL` by substring matching. An unrecognized result became an empty
string, and `get_partition_details` immediately changed that empty string into
`crypt?`. `is_fs_crypt_detected` selected ADE if any partition had that marker.
Consequently, a plaintext OS disk with an unused or otherwise unrecognized
ancillary partition could request a BEK before normal LVM or OS discovery ran.
The old recognized `crypt` result and inferred `crypt?` marker were also distinct.

The new module separates three questions:

1. What filesystem signature and partition-role metadata can actually be read?
2. Is there sufficient supported metadata to select the ADE recovery path?
3. Can the existing recovery code identify and mount a real guest OS?

The first two belong to discovery; the third still belongs to `distro.rs`.
No signature means **unknown**, not encryption and not proof of plaintext.

## Responsibilities and ownership

| File | Responsibility after the split |
| --- | --- |
| [discovery.rs](src/discovery.rs) | Checked metadata commands, uncached filesystem probing, partition-type normalization, `sgdisk` output parsing, clear-filesystem inspection, legacy EFI recognition, and recovery-path classification. |
| [distro.rs](src/distro.rs) | Owns `PartInfo` and `Distro`; obtains the target disk/table, builds inventory, calls discovery, orchestrates ordinary LVM or ADE recovery, identifies the OS, validates decrypted signatures, and constructs the final recovery partition list. |
| [ade.rs](src/ade.rs) | Existing repair-context handling, BEK/manual-key processing, cryptsetup opening/closing and encrypted VG handling. Receives the selected boot number instead of guessing it. |
| [prepare_chroot.rs](src/prepare_chroot.rs) | Mounts the identified OS and supporting filesystems. Uses the stored ADE boot number when present; ordinary boot selection retains its existing behavior. |
| [main.rs](src/main.rs) | Registers the internal `discovery` module; action selection/execution is not moved into it. |

Discovery consumes the existing `PartInfo` model rather than introducing a
second inventory. It checks whether the already-parsed CLI password is present;
it does not decode, create, read or validate a BEK/manual key. It does not open
the encrypted mapping, activate/import VGs, run fsck, identify a distro, construct
a chroot, or execute an action.

## Old-to-new responsibility and behavior map

| Before, in the upstream implementation | Now | Nature of change |
| --- | --- | --- |
| `get_partitions_and_types` held the GUID map and parsed a shell pipeline limited to the last six rows and selected leading digits. | Disk/tool orchestration stays in `distro.rs`; `partition_type` and `sgdisk_partitions` handle normalization/parsing in discovery. `partx` row validation stays in `distro.rs`. | Complete numeric-row parsing replaces the fixed-six/leading-digit filter; known container/reserved entries are excluded. Checked command failures stop discovery. |
| The `partx` fallback mapped selected GUIDs to descriptive strings containing a short code. | Known GPT/MBR types normalize to short role codes shared by callers; unknown values are preserved in uppercase. | Consistent internal representation, not an exhaustive registry of valid Linux layouts. |
| `get_partition_filesystem` used `file` output substring matching. | The existing method delegates to `discovery::filesystem`, which runs `blkid -p -o value -s TYPE -- <device>`. | Filesystem signatures replace human-readable descriptions and filename-sensitive substring matching. |
| `get_partition_details` converted an empty signature into `crypt?`. | Inventory retains an empty `fstype`. | The producer of the false ADE inference is removed for every layout, not bypassed for one image. |
| `is_fs_crypt_detected` treated any inferred `crypt?` as ADE. | It is removed; `recovery_kind` and `select_recovery` return an explicit workflow choice after metadata inspection. | Positive supported header evidence and a unique eligible root replace the missing-signature heuristic. |
| Ordinary LV handling selected partitions by `8E00` alone; activation was inside `build_logical_volume_details`. | Ordinary activation/import requires the existing type check plus `LVM2_member`; the activation call is conditionally orchestrated in `Distro::new`. | Unknown type-only PV candidates are not imported as plaintext LVM. Existing normal LVM naming/mounting limits remain. |
| OS scanning skipped EFI but could attempt unknown/non-filesystem entries. | `what_distro_name_version` also skips `non_filesystem` entries. | Known filesystems still go through existing OS discovery; unknown entries do not select a mapper or become guessed boot filesystems. |
| Non-LVM decrypted probes could silently default to XFS; ADE import/LV setup trusted the outer partition type. | `discovery::decrypted_filesystem` requires XFS, ext2/3/4, btrfs or an LVM PV signature. ADE imports LVM only for the decrypted PV signature, regardless of outer type. | Missing/unsupported decrypted signatures fail; an outer LVM type does not turn a plain filesystem into a PV, and unfamiliar root types do not hide real encrypted LVM. |
| ADE boot selection chose the first non-EFI/non-`crypt?` partition. | The header-bearing number is returned in `RecoveryKind::Ade`, passed through ADE preparation, stored as `Distro::ade_boot_partition`, and used by chroot setup. | Decryption and later mounting agree on the same inspected boot partition, regardless of preceding ancillary partitions. |
| Legacy FAT EFI could remain `0700`. | Inspection of an actual `EFI` directory can normalize its in-memory role to `EF00`. | Identifies the legacy FAT role without editing the on-disk partition table. |

An intermediate single-PV `rootvg/rootlv` plaintext bypass was superseded,
not moved into this module. Its special pre-discovery PV/VG/root-LV proof path
and image-shaped regression fixture were removed. References to `rootvg`,
`rootlv`, and related paths that remain in ordinary mounting code are existing
mounting constraints, not evidence that the earlier bypass still exists.

## Before and after control flow

Previous flow:

```text
Distro::new
  -> enumerate partitions and infer filesystems from file output
  -> change every absent signature to crypt?
  -> any crypt? ? enable ADE : collect ordinary LVs
  -> identify OS
  -> assemble chroot and execute action
```

Current flow:

```text
Distro::new
  -> enumerate/normalize partition roles and probe actual filesystem TYPE
  -> discovery::recovery_kind(&mut inventory, cli)
       -> inspect eligible clear filesystems when header/legacy-EFI inspection is needed
       -> validate any detached header and resolve the workflow
       -> DiscoverOs OR Ade { boot_partition } OR error
  -> DiscoverOs: conditionally activate/collect recognized ordinary LVM
     Ade: store boot number, prepare/open ADE, collect encrypted LVs if applicable
  -> existing OS identification on known candidates
  -> fail explicitly if no OS is found; do not retry ADE just because OS search failed
  -> validate remaining non-LVM decrypted signature
  -> remove non-filesystem ancillary entries from the final inventory
  -> existing chroot assembly and action execution
```

`DiscoverOs` is a workflow instruction, **not an assertion that the disk is
plaintext**. An inventory containing only unknown partitions can take this
branch and then fail with the existing no-OS diagnostic. Removing ancillary
entries is delayed until OS identification has succeeded.

## Data contracts and mutations

### `PartInfo::fstype`

| Value | Meaning at the discovery boundary |
| --- | --- |
| Empty string | No filesystem `TYPE` was identified. It is not an ADE marker. |
| `xfs`, `ext4`, `vfat`, etc. | A recognized signature, not proof that the partition contains the OS. |
| `LVM2_member` | A recognized PV signature, not proof of an OS LV or support for arbitrary VG/LV names. |
| `crypto_LUKS` | A recognized LUKS signature, not by itself proof of supported ADE or the correct OS root. |
| `crypt?` | Legacy internal marker assigned only to the uniquely selected ADE root candidate after header validation. It is never assigned merely because `TYPE` is absent. |

The legacy marker is retained for existing ADE consumers. It does not prove
that the key works or that decrypted content contains an OS. Those checks occur
later. Recognized inline LUKS with a supported detached header is normalized to
the same marker; standalone inline-only LUKS is not supported by this workflow.

`recovery_kind` may mutate `part_type` to `EF00` after observing a legacy FAT EFI
directory and `fstype` to `crypt?` on the selected ADE candidate. It does not set
`contains_os` or populate logical volumes. These are in-memory mutations only.
An inspection error may occur after an earlier in-memory EFI update; callers
must abort rather than use a partially classified inventory as a fallback.

### `RecoveryKind`

- `DiscoverOs`: continue the existing ordinary OS search. No OS or plaintext
  proof is manufactured by this return value.
- `Ade { boot_partition }`: the supported metadata checks selected one eligible
  root and recorded the header-bearing partition. Decryption/key/OS validation
  is still required. The root is communicated through the legacy inventory marker.
- `Err`: discovery did not establish a safe supported path. `Distro::new` logs
  the error context and exits; it must not convert this into ordinary recovery.

Call classification on a fresh signature-probed inventory, not on a previously
mutated inventory containing output markers from an earlier classification.

## Function contracts in `discovery.rs`

| Function | Inputs, output and failure boundary |
| --- | --- |
| `checked_output` | Runs a program with separate arguments; requires successful exit and UTF-8 stdout. Spawn errors/nonzero exits/invalid output are errors. It is not the specialized no-signature interpreter for `blkid`. |
| `filesystem_result` | Interprets an already completed `blkid` process. See the status matrix below. |
| `filesystem` | Opens the supplied device/path read-only, executes an uncached `blkid` `TYPE` probe, and adds device context to errors. An unreadable/missing path or missing tool is not an unknown-signature success. |
| `partition_type` | Converts known GPT type GUIDs and MBR aliases into shared short role codes. Unknown values are preserved, not converted into encryption. |
| `non_filesystem` | True for empty `fstype`, `swap`, or the `extended`, `EF02`, `0C01` roles. Used to skip OS mount candidates and later trim the final inventory. It is not an exhaustive filesystem/container registry. |
| `sgdisk_partitions` | Parses numeric rows, retains partition numbers above six, rejects truncated rows/partition zero and filters the known reserved/container roles. The selected columns follow `sgdisk -p` output. |
| `inspect_mounted_partition` | Reports an actual `EFI` directory and a validated `luks/osluksheader`. Metadata/path/header failures are errors; an absent header is distinct from an invalid header. |
| `mount_target` / `mount_target_result` | Use the JSON `findmnt` inventory by mountpoint or source. A normal empty no-match returns `None`; one existing target is occupied/reused as appropriate. Failed/malformed/ambiguous results are errors. |
| `select_recovery` | Uses header numbers, signature inventory and credential presence to choose the workflow. It rejects ambiguous roots/headers, never preferring an opaque LVM role over another opaque root. Known reserved roles are excluded; unfamiliar payload type codes are not an error by themselves. |
| `decrypted_filesystem` | Probes a successfully opened mapping and requires XFS, ext2/3/4, btrfs or `LVM2_member`. Both an unknown signature and a recognized but unsupported signature fail before ADE import/OS mounting. |
| `recovery_kind` | Orchestrates inspection and delegates selection, preserving ownership of existing mounts and applying only the documented in-memory role/marker updates. |

### Filesystem-probe status matrix

The command is `blkid -p -o value -s TYPE -- <device>`; it bypasses the normal
cache and requests the filesystem type rather than a description.

| Observed result | Interpretation |
| --- | --- |
| Exit 0, exactly one valid type token | Return that signature. Tokens allow ASCII letters/digits and `_`, `+`, `-`. |
| Exit 0, no type token | Unknown. `blkid` can succeed for partition-entry metadata even though the selected `TYPE` field is absent. |
| Exit 2, empty stdout and stderr | Unknown/no signature. |
| Multiple/invalid type tokens, ambiguous status, other failures, invalid UTF-8 or failed process/device access | Error, not an absent-signature fallback. |

The exit-0/no-`TYPE` case was observed on the unused Oracle partition; requiring
exit 2 for every unknown partition would be incorrect on other layouts too.
A filesystem/device name containing words such as `crypt` or `xfs` is not a
signature. Reported command failures are handled explicitly; this interface is
not a general hardware-I/O health check beyond what access/probing reports.

## Partition types: stable meanings, incomplete coverage

These are **partition-type GUIDs**, not per-disk `PARTUUID`s or filesystem
`UUID`s. Their role meanings are stable, but images/architectures can choose
different types. Short values such as `8300` are the internal/gptfdisk-style
role representation, not a particular image's identity.

The six GPT entries were carried over from upstream:

| GPT type GUID | Current normalized role |
| --- | --- |
| `4f68bce3-e8cd-4db1-96e7-fbcaf984b709` | `8304`: x86-64 Linux root; not every architecture's root type. |
| `c12a7328-f81f-11d2-ba4b-00a0c93ec93b` | `EF00`: EFI system partition. |
| `0657fd6d-a4ab-43c4-84e5-0933c84b4f4f` | `8200`: Linux swap. |
| `21686148-6449-6e6f-744e-656564454649` | `EF02`: BIOS boot partition. |
| `0fc63daf-8483-4772-8e79-3d69d8477de4` | `8300`: Linux filesystem data. |
| `e6d6d379-f507-44c2-a23c-238f2a3df928` | `8E00`: Linux LVM. |

MBR aliases additionally normalize `0x82`, `0x83`, `0x8e`; extended-container
variants `0x5`/`0x05`, `0xf`/`0x0f`, `0x85`; and FAT variants
`0x6`/`0x06`, `0xb`/`0x0b`, `0xc`/`0x0c`.

ADE root selection no longer requires `8E00`, `8300` or `8304`. With a valid
detached header it considers non-boot unknown/LUKS payloads, excluding the known
EFI, BIOS boot, reserved, extended-container and swap roles. An unfamiliar
architecture-specific root GUID is not rejected merely because this map does
not recognize it. More than one eligible opaque payload is still ambiguous;
an unknown ancillary partition is not ignored to force a unique root.

After unlock, the signature on the decrypted mapping decides LVM versus
filesystem recovery, not the outer type. The already-open `osencrypt` mapping
is also probed before repair-context teardown; deactivation/close failures stop
recovery instead of continuing with an old mapping.

**Remaining limitations:** ordinary plaintext LVM still requires the existing
`8E00` type check, and both ordinary/ADE mounting retain their volume-name and
layout constraints. Known reserved-role exclusions are not an exhaustive
partition registry. Removing the ADE allowlist does not prove every image,
architecture or encrypted workflow works. Role normalization is not proof of
filesystem, encryption or OS identity.

## Header inspection, mounts and error handling

Inspection is requested when any signature is unknown, an inline LUKS signature
is present, or an explicit ADE password was supplied. Legacy EFI inspection is
also requested when no `EF00` role exists but a `vfat` signature does. If neither
condition applies, classification immediately returns `DiscoverOs` without
mount-based inspection. This is not an unconditional scan of every filesystem.

For header inspection the recognized clear types are `xfs`, `ext2`, `ext3`,
`ext4`, `vfat`, `btrfs`; EFI-only inspection considers `vfat`. Unknown/raw,
LVM-member and LUKS payloads are not mounted by this inspection loop.

The local `/tmp/assert` directory is created if needed and must not already be
mounted. `findmnt --mountpoint` checks the actual mount inventory; an empty
exit-1 result means no match, while errors, malformed output and multiple
targets stop discovery. Do not rely on `mountpoint` exit 32: older util-linux
(observed on RHEL 8 with 2.32.1) returns 1 for an ordinary unmounted directory.
Existing source mounts use the same checked `findmnt` parser and are not remounted or
unmounted by discovery. Such an existing mount can already be read-write;
discovery only reads it and does not change its options.

New inspection mounts use:

| Filesystem | Options |
| --- | --- |
| XFS | `ro,norecovery,nouuid` |
| ext3/ext4 | `ro,noload` |
| btrfs | `ro,nologreplay` |
| ext2/vfat | `ro` |

These options avoid requesting recovery/journal replay and permit inspection
of cloned XFS UUIDs. Newly created mounts are unmounted even when content
inspection reports an error; an unmount failure is itself fatal. EFI directory
metadata errors are not silently treated as an absent directory.

A candidate header must resolve to a regular file within the inspected root;
a symlink escaping that root, a dangling symlink or a directory is rejected.
`cryptsetup isLuks <header>` must succeed. A valid header in this expected ADE
location is structural evidence, not proof that Azure provisioned the disk,
that a supplied key is correct, or that its selected payload contains an OS.

Selection then applies these rules:

1. No header, no inline LUKS and no explicit credential: `DiscoverOs`.
2. Inline LUKS or explicit credentials without a supported header: error.
3. More than one header: error; do not choose by partition order.
4. One header: require exactly one non-boot partition with an unknown or
   `crypto_LUKS` signature, excluding known EFI, BIOS boot, reserved,
   extended-container and swap roles. No Linux root/LVM type allowlist applies.
5. Zero/multiple eligible roots: error. Explicit credentials do not override
   ambiguity; an opaque `8E00` root is not preferred over an opaque Linux root.
6. Mark that sole root `crypt?` and return its header-bearing boot number.

## Side effects and unchanged recovery behavior

Read-only discovery is not the same as a side-effect-free command or an entirely
read-only ALAR run. Discovery creates a local directory, changes the host mount
table temporarily and updates inventory. It does not request partition-table
writes, fsck or decryption. `sgdisk -p` can describe an MBR-to-GPT translation
in memory; no table conversion is requested or committed by this code.

After classification, existing recovery can activate/import VGs, check/repair
filesystems, open encrypted mappings, mount read-write and run modifying actions.
The ordinary `vgchange -ay` remains a global activation command when its
recognized-PV condition is met; it is not a new UUID-scoped activation guarantee.
Existing root-VG/LV names, rescue-host compatibility checks and cleanup behavior
remain. The normal non-ADE boot choice is still the first non-OS/non-EFI entry;
only ADE receives the explicit header-bearing boot binding.

There is no new CLI option, generic encryption implementation, arbitrary
multi-PV/multi-OS layout support, NVMe conversion, dependency change or action
script change as part of this discovery split.

## Tests, reproduction and acceptance boundary

The module's focused tests cover:

- absent signatures with both exit statuses, invalid/ambiguous/error probes,
  and a real blank-file probe whose filename contains `crypt`;
- varied XFS/ext4/btrfs/LVM signature inventories, different unknown partition
  numbers/order, and unknown-only inventory without invented OS proof;
- supported detached-header candidates, missing/ambiguous metadata and roots,
  unfamiliar root type codes and architecture-specific GUIDs, reserved-role
  exclusion, and normalization of recognized inline LUKS when a detached header
  is present; a clear signature cannot be overridden by an outer LVM type;
- selected partition-role aliases and high-numbered `sgdisk` rows;
- non-filesystem filtering and header/EFI path, symlink and metadata failures;
  an absent decrypted signature is an error, not an XFS fallback.

The chroot test separately verifies that the stored ADE boot number survives
partition reordering and that a missing stored boot partition is an error.
These selectors/fixtures do not certify every image, type GUID or encryption
format. Many cases use synthetic command results/inventories; the blank-file
probe and path checks use real local filesystem/tool behavior.

For the tested Linux x64 target, run the relevant tests without the existing
networked telemetry test:

```sh
cargo test --locked --offline --target x86_64-unknown-linux-gnu -- --skip telemetry::tests::run_tests
```

The full suite also contains that pre-existing telemetry test. Cargo's
`--offline` controls dependency resolution, **not** runtime network activity by
tests. The recorded functional fix passed 13 full-suite tests and a release
build; the formatting-only follow-up passed the 12-test command above.

Functional commit `1022136` additionally passed actual built-in `corrupt`
recovery on a fresh `Oracle:Oracle-Linux:ol810-lvm-gen2:8.10.12` cold copy, normal
and inactive-VG repeats, and repaired-copy boot/reboot. Real file-backed metadata
regressions checked unknown-only/no-OS behavior, rejection of malformed headers,
and a structurally valid detached header requiring a missing BEK. Those header
fixtures were not Azure ADE VMs or successful key/decryption tests.

**Complete valid/missing/wrong-key coverage in both genuine Azure repair
contexts remains uncertified.** The qualified genuine RHEL 8 positive results
and failed strict wrong-key no-write check are recorded below. Neither those
results nor the bounded plaintext/metadata tests certify all encrypted
workflows, images or architectures. Removing the ADE type gate does not remove
that acceptance boundary. Earlier live matrix results apply to the previously
tested source, not automatically to this follow-up.

### ADE type-gate follow-up validation

The expanded detached-header selector regression fails against the old type
allowlist and passes after its removal. The updated Linux x64 build passes
13 relevant Rust tests with the networked telemetry test excluded, a release
build, and internal documentation generation.

The subsequent genuine RHEL 8 run exposed a mountpoint-probe compatibility
failure before decryption: util-linux 2.32.1 uses exit 1 rather than exit 32
for an unmounted directory. Discovery now uses the shared `findmnt` mount
inventory parser for both the scratch mountpoint guard and existing source
mounts. Its regression distinguishes a normal no-match from an occupied path,
command errors, malformed JSON and ambiguous mounts. Earlier artifact results
do not automatically validate this additional correction.

The corrected static x64 build passes 14 relevant Rust tests. On a genuine
ADE-encrypted RHEL 8.10 LVM recovery copy it completed three automatic-BEK and
three manual-key actions, followed by two encrypted boots with SELinux
Enforcing. This does not certify every image or repair context. A wrong key
was rejected before an action ran, but whole-disk write counters increased:
the existing ADE unlock path mounts the clear XFS boot filesystem read-write
before validating the key. Therefore the stricter wrong-key no-write check
failed; that older behavior is not changed by the discovery correction.

Separate disposable encrypted fixtures exercise the real `cryptsetup` path,
not injected signature results:

- The old implementation refuses an unfamiliar root type before unlock; the
  corrected implementation opens the same detached-header payload.
- A decrypted ext4 root remains non-LVM even with an outer `8E00` type.
- A decrypted LVM PV uses the existing VG/LV recovery path with a generic
  `8300` outer type, including a repeat.
- Wrong and missing keys, a second opaque payload, and an unknown decrypted
  signature stop before action execution, without a plaintext fallback.

Successful cases run the existing embedded environment-demo action through
the assembled chroot. These are synthetic encrypted filesystem/LVM fixtures
with a temporary test key, not bootable Marketplace images or Azure-provisioned
ADE. They validate this gate/unlock/dispatch correction, not every repair
action, both Azure repair contexts, real BEK delivery or a new all-distro matrix.

Build the internal module documentation locally with:

```sh
cargo doc --no-deps --document-private-items --locked --offline --target x86_64-unknown-linux-gnu
```
