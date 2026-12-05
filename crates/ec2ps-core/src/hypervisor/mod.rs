//! Platform-specific hypervisor abstraction, prerequisite checks, and guides.
//!
//! Drivers follow Multipass: QEMU on Linux and macOS, Hyper-V on Windows.

pub mod guide;
pub mod linux;
pub mod macos;
pub mod qemu_common;
pub mod windows;

pub use guide::get_hypervisor_install_guide;
pub use qemu_common::QemuDriver;
pub use windows::HypervDriver;

use crate::state::InstanceRecord;
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use std::path::Path;

/// Disk image format a driver boots from. Selects which cloud image is downloaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    /// KVM `qcow2` images (QEMU).
    Qcow2,
    /// Hyper-V `vhdx` images, distributed as `.vhdx.zip`.
    Vhdx,
}

#[async_trait]
pub trait VirtualMachineDriver: Send + Sync {
    /// Name of the driver (`"qemu"` or `"hyperv"`), as stored in `local.driver`.
    fn driver_name(&self) -> &str;

    /// Image format the driver boots.
    fn image_format(&self) -> ImageFormat {
        ImageFormat::Qcow2
    }

    /// File name of an instance's root disk inside its instance directory.
    fn disk_file_name(&self) -> &str {
        "al2023-root.qcow2"
    }

    /// True when the guest is reached through a host loopback port forward, so launch must
    /// allocate host SSH/QMP ports. False when the guest has its own reachable address.
    fn uses_port_forwarding(&self) -> bool {
        true
    }

    /// Creates a Copy-on-Write instance disk backed by `base_image`.
    async fn create_overlay_disk(
        &self,
        base_image: &Path,
        overlay_path: &Path,
        disk_bytes: u64,
    ) -> Result<()>;

    /// Resizes the root/overlay disk to the new byte size.
    async fn resize_disk(&self, disk_path: &Path, new_bytes: u64) -> Result<()>;

    /// Boots the virtual machine and returns its host PID (0 when the hypervisor does not
    /// expose one; liveness then comes from `is_running`).
    async fn start_vm(&self, rec: &InstanceRecord) -> Result<u32>;

    /// Whether the VM is currently running.
    async fn is_running(&self, rec: &InstanceRecord) -> bool {
        rec.pid.is_some_and(crate::process::is_process_alive)
    }

    /// Host and port of the guest's sshd, or `None` while it is not known yet (a bridged
    /// guest that has not reported its address).
    async fn ssh_endpoint(&self, rec: &InstanceRecord) -> Option<(String, u16)> {
        Some((crate::defaults::LOOPBACK.to_string(), rec.details.ssh_port))
    }

    /// Text explaining why a VM stopped while booting (hypervisor log tail, VM state).
    fn failure_details(&self, _rec: &InstanceRecord) -> String {
        String::new()
    }

    /// Whether a guest kernel panic during boot may be cleared with `reset_vm` and retried.
    /// True only for unaccelerated (TCG) QEMU, where the AL2023 kernel's early timer check
    /// intermittently fails ("IO-APIC + timer doesn't work") because emulation is slow.
    fn retries_boot_panic(&self) -> bool {
        false
    }

    /// Hard-resets the guest (power cycle without stopping the hypervisor process).
    async fn reset_vm(&self, _rec: &InstanceRecord) -> Result<()> {
        anyhow::bail!("reset is not supported by this hypervisor driver")
    }

    /// Gracefully powers down or forces off the virtual machine.
    async fn stop_vm(&self, rec: &InstanceRecord, force: bool) -> Result<()>;

    /// Suspends the VM execution state.
    async fn suspend_vm(&self, rec: &InstanceRecord) -> Result<()>;

    /// Resumes a suspended VM.
    async fn resume_vm(&self, rec: &InstanceRecord) -> Result<()>;

    /// Creates a snapshot of a stopped VM's disk.
    async fn take_disk_snapshot(&self, rec: &InstanceRecord, snapshot_name: &str) -> Result<()>;

    /// Restores a disk snapshot on a stopped VM.
    async fn restore_disk_snapshot(&self, rec: &InstanceRecord, snapshot_name: &str) -> Result<()>;

    /// Creates a snapshot of a running VM (memory + disk where supported).
    async fn take_live_snapshot(&self, rec: &InstanceRecord, snapshot_name: &str) -> Result<()> {
        self.take_disk_snapshot(rec, snapshot_name).await
    }

    /// Restores a snapshot on a running VM. An error makes the caller stop the VM, restore
    /// the disk snapshot and start it again.
    async fn restore_live_snapshot(&self, rec: &InstanceRecord, snapshot_name: &str) -> Result<()> {
        self.restore_disk_snapshot(rec, snapshot_name).await
    }

    /// Copies a stopped instance's current disk to `dst_disk` for `clone`.
    async fn clone_disk(&self, src: &InstanceRecord, dst_disk: &Path) -> Result<()> {
        std::fs::copy(&src.disk_path, dst_disk).with_context(|| {
            format!(
                "Failed to copy disk {:?} to {:?}",
                src.disk_path.display(),
                dst_disk.display()
            )
        })?;
        Ok(())
    }

    /// Removes everything the hypervisor registered for the instance (called on purge,
    /// before its directory is deleted).
    async fn delete_vm(&self, _rec: &InstanceRecord) -> Result<()> {
        Ok(())
    }
}

/// Driver used for new instances when `local.driver` is unset.
pub fn default_driver_name() -> &'static str {
    if cfg!(windows) {
        "hyperv"
    } else {
        "qemu"
    }
}

/// Drivers this host can run, default first.
pub fn supported_driver_names() -> &'static [&'static str] {
    if cfg!(windows) {
        &["hyperv"]
    } else {
        &["qemu"]
    }
}

/// Strictly checks that the platform's required hypervisor is installed and operational.
/// Fails with an actionable, user-friendly installation guide if missing.
pub fn check_hypervisor_prerequisites() -> Result<()> {
    if cfg!(target_os = "linux") {
        linux::check_linux_prerequisites()
    } else if cfg!(target_os = "macos") {
        macos::check_macos_prerequisites()
    } else if cfg!(target_os = "windows") {
        windows::check_windows_prerequisites()
    } else {
        bail!("{}", guide::GENERIC_GUIDE);
    }
}

/// Creates the driver named `name`. Fails with an install guide if its hypervisor is
/// missing, or if the driver does not exist on this host.
pub fn create_driver(name: &str) -> Result<Box<dyn VirtualMachineDriver>> {
    if !supported_driver_names().contains(&name) {
        bail!(
            "Driver '{}' is not supported on this host. Supported drivers: {}",
            name,
            supported_driver_names().join(", ")
        );
    }
    match name {
        "hyperv" => Ok(Box::new(HypervDriver::try_new()?)),
        _ => Ok(Box::new(QemuDriver::try_new()?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_driver_is_supported() {
        assert_eq!(supported_driver_names()[0], default_driver_name());
    }

    #[test]
    fn test_windows_uses_hyperv_like_multipass() {
        if cfg!(windows) {
            assert_eq!(default_driver_name(), "hyperv");
            assert!(!supported_driver_names().contains(&"qemu"));
        } else {
            assert_eq!(default_driver_name(), "qemu");
        }
    }

    #[test]
    fn test_create_driver_rejects_unknown_driver() {
        let err = create_driver("no-such-driver").err().unwrap();
        assert!(err.to_string().contains("not supported"));
    }
}
