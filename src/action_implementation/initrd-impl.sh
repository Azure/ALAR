#!/bin/bash

# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the terms found in the LICENSE file in the root of this source tree.

# recover logic for handling initrd or kernel problem
#

recover_suse() {

	latest_kernel_file() {
		# Returns the latest installed kernel version in case we have more than one installed.
		local latest_file=""
		local latest_ctime=-1
		local candidate
		local candidate_ctime

		for candidate in /boot/vmlinux-* /boot/vmlinuz-* /boot/Image-*; do
			[[ -e "$candidate" ]] || continue
			candidate_ctime=$(stat -c %W "$candidate") || return $?
			if [[ -z "$latest_file" || "$candidate_ctime" -gt "$latest_ctime" ]]; then
				latest_file="$candidate"
				latest_ctime="$candidate_ctime"
			fi
		done
	
		if [[ -z "$latest_file" ]]; then
			echo "No kernel file found in /boot. Aborting! Get a valid kernel installed and try again." >&2
			return 1
		fi	

		basename "$latest_file"
	}

	KERNFILE=$(latest_kernel_file) || return $?
	case "$KERNFILE" in
		vmlinux-*.gz|vmlinux-*.xz|vmlinux-*.zst)
			KERNFILE="${KERNFILE%.*}"
			;;
	esac

	KERNVER="${KERNFILE#*-}"
	INITRD="initrd-${KERNVER}"
	# Get sure that all required modules are loaded
	# Add some extra modules to the initrd, they are required to read the EFI partition or if QEMU is used to run a VM.
	# /var may be an unmounted Btrfs subvolume; ALAR prepares /tmp in the chroot.
	RET=$(grep -q hv_vmbus "/lib/modules/${KERNVER}/modules.builtin" 2>/dev/null; echo $?)
	if [[ ${RET} -eq 1 ]]; then
		dracut -f -v -a qemu --tmpdir /tmp --add-drivers " vfat hv_vmbus hv_netvsc hv_storvsc " "/boot/$INITRD" --kver "$KERNVER"
	else
		dracut -f -v -a qemu --tmpdir /tmp --add-drivers " vfat " "/boot/$INITRD" --kver "$KERNVER"
	fi || return $?
	grub2-mkconfig -o /boot/grub2/grub.cfg
}

recover_ubuntu() {
	if [[ ! -e /var/log/dpkg.log ]]; then
		# if this file is empty we have to assume that we have a vanilla system. Only one kernel available
		kernel_version=$(ls /boot/vmlinuz-*)
		kernel_version=${kernel_version#/boot/vmlinuz-}
	else
		kernel_version=$(zgrep linux-image /var/log/dpkg.log* | grep installed | cut -d' ' -f5 | cut -d':' -f1 | sed -e 's/linux-image-//' | grep ^[1-9] | sort -V | tail -n 1)
	fi
	# This is needed on Debian only
	if [[ -e /boot/initrd.img-${kernel_version} ]]; then
		rm /boot/initrd.img-${kernel_version}
	fi
	# Get sure that all required modles are loaded
	echo "hv_vmbus" >>/etc/initramfs-tools/modules
	echo "hv_storvsc" >>/etc/initramfs-tools/modules
	echo "hv_netvsc" >>/etc/initramfs-tools/modules

	update-initramfs -k "$kernel_version" -c
	grub-mkconfig -o /boot/grub/grub.cfg
	grub-mkconfig -o /boot/efi/EFI/ubuntu/grub.cfg

}

#
# Should handle all redhat based distros
#
recover_redhat() {
	kernel_version=$(sed -e "s/kernel-//" <<<$(rpm -q kernel --last | head -n 1 | cut -f1 -d' '))

	depmod ${kernel_version}
	# Get sure that all required modules are loaded
	dracut -f -v -a qemu --add-drivers " vfat hv_vmbus hv_netvsc hv_storvsc " /boot/initramfs-${kernel_version}.img --kver ${kernel_version}

	# Recreate the the grub.cfg, it could be the initrd line is missing
	# Take care of the BLS configuration style if it's used. 
	if grep -q 'GRUB_ENABLE_BLSCFG=true' /etc/default/grub ; then
            # Regenerate the loader entries for all installed kernels. 
        for k in /lib/modules/*; do
            ver=$(basename "$k")
            kernel-install add "$ver" "/lib/modules/$ver/vmlinuz"
        done
    fi
    
    GRUB_DISABLE_OS_PROBER=true grub2-mkconfig -o /boot/grub2/grub.cfg
}

recover_azurelinux() {
	kernel_version=$(sed -e "s/kernel-//" <<<$(rpm -q kernel --last | head -n 1 | cut -f1 -d' '))

	# On AzureLinux we need to remove the architecture part
	kernel_version="${kernel_version//.x86_64/}"
	kernel_version="${kernel_version//.aarch64/}"

	depmod ${kernel_version}
	# Get sure that all required modules are loaded
	if test /boot/initrd.img*; then
		# AzureLinux 2.0
		# Adding the drivers manually shouldn't be necessary as the dracut-hyperv package ensures that the drivers are included in the initrd.
		# Bu lets us be safe and add them manually
		dracut -f -H --add-drivers 'xen-scsifront xen-blkfront xen-acpi-processor xen-evtchn xen-gntalloc xen-gntdev xen-privcmd xen-pciback xenfs hv_utils hv_vmbus hv_storvsc hv_netvsc hv_sock hv_balloon virtio_blk virtio-rng virtio_console virtio_crypto virtio_mem vmw_vsock_virtio_transport vmw_vsock_virtio_transport_common 9pnet_virtio vrf ' /boot/initrd-${kernel_version} --kver ${kernel_version}
	else
		# AzureLinux 3.0
		# No hyperv drivers required. They are already included in the kernel.
		dracut -f -H -a qemu --add-drivers " vfat " /boot/initramfs-${kernel_version}.img --kver ${kernel_version}
	fi

	# Recreate the the grub.cfg, it could be the initrd line is missing
	# Take care of the BLS configuration style if it's used. 
	if grep -q 'GRUB_ENABLE_BLSCFG=true' /etc/default/grub ; then
            # Regenerate the loader entries for all installed kernels. 
        for k in /lib/modules/*; do
            ver=$(basename "$k")
            kernel-install add "$ver" "/lib/modules/$ver/vmlinuz"
        done
    fi
    
    GRUB_DISABLE_OS_PROBER=true grub2-mkconfig -o /boot/grub2/grub.cfg

}

if [[ "$isRedHat" == "true" ]]; then
	recover_redhat
fi

if [[ "$isSuse" == "true" ]]; then
	recover_suse || exit $?
fi

if [[ "$isUbuntu" == "true" ]]; then
	recover_ubuntu
fi

if [[ "$isDebian" == "true" ]]; then
	recover_ubuntu
fi

if [[ "$isAzureLinux" == "true" ]]; then
	recover_azurelinux
fi

exit 0
