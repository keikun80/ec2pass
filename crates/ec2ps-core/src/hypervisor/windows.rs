//! Windows Hyper-V driver (the default on Windows, as in Multipass) and its prerequisite check.
//!
//! Every operation runs a Hyper-V PowerShell cmdlet. VMs are named `ec2pass-<instance>`, keep
//! their configuration inside the instance directory, sit on the "Default Switch" and are
//! reached over SSH at the address the guest reports (port 22), not through a port forward.

use super::guide::WINDOWS_GUIDE;
use super::{ImageFormat, VirtualMachineDriver};
use crate::state::InstanceRecord;
use anyhow::{bail, Context, Result};
use async_trait::async_trait;
use base64::Engine;
use std::path::Path;
use tokio::process::Command;

/// Prefix of every Hyper-V VM name created by ec2pass, so they never clash with other VMs.
pub const VM_NAME_PREFIX: &str = "ec2pass-";

/// SID of the "NT VIRTUAL MACHINE\Virtual Machines" group: the Hyper-V worker process of each
/// VM must be able to read its disks, including the parent of a differencing disk.
const VIRTUAL_MACHINES_SID: &str = "*S-1-5-83-0";

/// Hyper-V checkpoint names, VM names and paths are passed as single-quoted literals.
fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Hyper-V requires startup memory in multiples of 2 MiB.
fn round_up_2mib(bytes: u64) -> u64 {
    const STEP: u64 = 2 * 1024 * 1024;
    bytes.div_ceil(STEP) * STEP
}

/// Hyper-V reports MACs as `00155D012345`; `Get-NetNeighbor` wants `00-15-5D-01-23-45`.
pub fn dashed_mac(mac: &str) -> String {
    let hex: Vec<char> = mac.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    hex.chunks(2)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join("-")
}

/// First usable IPv4 address in `cmdlet output` lines (skips IPv6 and link-local).
pub fn pick_ipv4(output: &str) -> Option<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|l| l.parse::<std::net::Ipv4Addr>().is_ok())
        .find(|l| !l.starts_with("169.254.") && !l.starts_with("127."))
        .map(str::to_string)
}

/// Named pipe that the VM's COM1 is connected to; the daemon copies it into `console.log`.
pub fn console_pipe_name(instance: &str) -> String {
    format!(r"\\.\pipe\{}{}-com1", VM_NAME_PREFIX, instance)
}

/// Result of probing the host for a usable Hyper-V.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HypervStatus {
    Available,
    /// The Hyper-V PowerShell module is missing: the feature is not enabled.
    NotInstalled,
    /// Hyper-V is installed but this account may not manage it.
    AccessDenied(String),
}

/// Verifies that Hyper-V is enabled and usable by the current user.
pub fn check_windows_prerequisites() -> Result<()> {
    match HypervDriver::detect() {
        HypervStatus::Available => Ok(()),
        HypervStatus::NotInstalled => bail!(
            "Hyper-V is not enabled on this Windows system.\n{}",
            WINDOWS_GUIDE
        ),
        HypervStatus::AccessDenied(detail) => bail!(
            "This account is not allowed to manage Hyper-V ({}).\n{}",
            detail,
            WINDOWS_GUIDE
        ),
    }
}

/// Windows Hyper-V driver.
pub struct HypervDriver;

impl HypervDriver {
    /// Probes the Hyper-V module and the caller's permission to use it.
    pub fn detect() -> HypervStatus {
        if !cfg!(windows) {
            return HypervStatus::NotInstalled;
        }
        let script = "$ProgressPreference='SilentlyContinue'; \
            if (-not (Get-Command Get-VMHost -ErrorAction SilentlyContinue)) { 'missing'; exit 0 }; \
            try { Get-VMHost -ErrorAction Stop | Out-Null; 'ok' } catch { 'denied:' + $_.Exception.Message }";
        let out = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand"])
            .arg(encode_ps(script))
            .output();
        let text = match out {
            Ok(o) => String::from_utf8_lossy(&o.stdout).trim().to_string(),
            Err(_) => return HypervStatus::NotInstalled,
        };
        if text == "ok" {
            HypervStatus::Available
        } else if let Some(detail) = text.strip_prefix("denied:") {
            HypervStatus::AccessDenied(detail.trim().to_string())
        } else {
            HypervStatus::NotInstalled
        }
    }

    /// Fails with the install guide unless Hyper-V is usable.
    pub fn try_new() -> Result<Self> {
        if std::env::var("EC2PASS_SKIP_HYPERVISOR_CHECK").is_err() {
            check_windows_prerequisites()?;
        }
        Ok(Self)
    }

    fn vm_name(rec: &InstanceRecord) -> String {
        format!("{}{}", VM_NAME_PREFIX, rec.details.name)
    }

    /// Runs a PowerShell script (passed encoded, so quoting survives) and returns stdout.
    async fn run_ps(script: &str) -> Result<String> {
        let full = format!(
            "$ErrorActionPreference = 'Stop'\n$ProgressPreference = 'SilentlyContinue'\n{}",
            script
        );
        let out = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-EncodedCommand"])
            .arg(encode_ps(&full))
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .context("Failed to run powershell.exe")?;

        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            bail!("Hyper-V command failed: {}", clean_ps_error(&err));
        }
        Ok(String::from_utf8_lossy(&out.stdout).to_string())
    }

    /// Current Hyper-V state of the instance's VM (`Running`, `Off`, `Saved`, ...), or `None`
    /// when no such VM exists.
    async fn vm_state(&self, rec: &InstanceRecord) -> Option<String> {
        let script = format!(
            "$vm = Get-VM -Name {} -ErrorAction SilentlyContinue\nif ($vm) {{ $vm.State.ToString() }}",
            ps_quote(&Self::vm_name(rec))
        );
        let out = Self::run_ps(&script).await.ok()?;
        let state = out.trim();
        (!state.is_empty()).then(|| state.to_string())
    }

    /// Grants the Hyper-V worker processes access to a disk or directory ec2pass owns.
    async fn grant_vm_access(path: &Path, recursive: bool) -> Result<()> {
        let perm = if recursive { "(OI)(CI)F" } else { "R" };
        let out = Command::new("icacls")
            .arg(path)
            .args(["/grant", &format!("{}:{}", VIRTUAL_MACHINES_SID, perm)])
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .context("Failed to run icacls")?;
        if !out.status.success() {
            bail!(
                "icacls could not grant Hyper-V access to {}: {}",
                path.display(),
                String::from_utf8_lossy(&out.stdout).trim()
            );
        }
        Ok(())
    }

    /// Copies the VM's serial console (COM1 named pipe) into `console.log` until the VM stops.
    #[cfg(windows)]
    fn spawn_console_reader(rec: &InstanceRecord) {
        use tokio::io::AsyncWriteExt;
        let pipe = console_pipe_name(&rec.details.name);
        let log_path = rec.instance_dir.join("console.log");
        tokio::spawn(async move {
            let mut client = None;
            for _ in 0..50 {
                match tokio::net::windows::named_pipe::ClientOptions::new().open(&pipe) {
                    Ok(c) => {
                        client = Some(c);
                        break;
                    }
                    Err(_) => tokio::time::sleep(std::time::Duration::from_millis(200)).await,
                }
            }
            let Some(mut client) = client else {
                tracing::warn!("Could not open the serial console pipe {}", pipe);
                return;
            };
            let Ok(mut file) = tokio::fs::File::create(&log_path).await else {
                return;
            };
            let mut buf = vec![0u8; 8192];
            loop {
                use tokio::io::AsyncReadExt;
                match client.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if file.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                        let _ = file.flush().await;
                    }
                }
            }
        });
    }

    #[cfg(not(windows))]
    fn spawn_console_reader(_rec: &InstanceRecord) {}
}

fn encode_ps(script: &str) -> String {
    let utf16: Vec<u8> = script
        .encode_utf16()
        .flat_map(|u| u.to_le_bytes())
        .collect();
    base64::engine::general_purpose::STANDARD.encode(utf16)
}

/// Keeps the human-readable lines of a PowerShell error (drops CLIXML and position noise).
fn clean_ps_error(stderr: &str) -> String {
    let lines: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty()
                && !l.starts_with("#< CLIXML")
                && !l.starts_with("At line:")
                && !l.starts_with('+')
                && !l.starts_with('<')
        })
        .collect();
    if lines.is_empty() {
        stderr.trim().to_string()
    } else {
        lines.join(" ")
    }
}

#[async_trait]
impl VirtualMachineDriver for HypervDriver {
    fn driver_name(&self) -> &str {
        "hyperv"
    }

    fn image_format(&self) -> ImageFormat {
        ImageFormat::Vhdx
    }

    fn disk_file_name(&self) -> &str {
        "al2023-root.vhdx"
    }

    fn uses_port_forwarding(&self) -> bool {
        false
    }

    async fn create_overlay_disk(
        &self,
        base_image: &Path,
        overlay_path: &Path,
        disk_bytes: u64,
    ) -> Result<()> {
        if let Some(parent) = overlay_path.parent() {
            std::fs::create_dir_all(parent)?;
            Self::grant_vm_access(parent, true).await?;
        }
        Self::grant_vm_access(base_image, false).await?;
        let script = format!(
            "$base = {base}\n\
             New-VHD -Path {overlay} -ParentPath $base -Differencing | Out-Null\n\
             $size = [Math]::Max((Get-VHD -Path $base).Size, [UInt64]{size})\n\
             if ($size -gt (Get-VHD -Path {overlay}).Size) {{ Resize-VHD -Path {overlay} -SizeBytes $size }}",
            base = ps_quote(&base_image.to_string_lossy()),
            overlay = ps_quote(&overlay_path.to_string_lossy()),
            size = disk_bytes,
        );
        Self::run_ps(&script).await?;
        Ok(())
    }

    async fn resize_disk(&self, disk_path: &Path, new_bytes: u64) -> Result<()> {
        let script = format!(
            "Resize-VHD -Path {} -SizeBytes {}",
            ps_quote(&disk_path.to_string_lossy()),
            new_bytes
        );
        Self::run_ps(&script).await?;
        Ok(())
    }

    async fn start_vm(&self, rec: &InstanceRecord) -> Result<u32> {
        let mut extra_nics = String::new();
        for net in &rec.networks {
            extra_nics.push_str(&format!(
                "    Add-VMNetworkAdapter -VM $vm -SwitchName {} | Out-Null\n",
                ps_quote(net)
            ));
        }
        let script = format!(
            "$name = {name}\n\
             $vm = Get-VM -Name $name -ErrorAction SilentlyContinue\n\
             if (-not $vm) {{\n\
                 $switch = Get-VMSwitch -Name 'Default Switch' -ErrorAction SilentlyContinue\n\
                 if (-not $switch) {{ $switch = Get-VMSwitch | Select-Object -First 1 }}\n\
                 if (-not $switch) {{ throw 'No Hyper-V virtual switch exists. Create one in Hyper-V Manager (Virtual Switch Manager).' }}\n\
                 $vm = New-VM -Name $name -Generation 2 -MemoryStartupBytes {mem} -NoVHD -Path {dir} -SwitchName $switch.Name\n\
                 Set-VMFirmware -VM $vm -EnableSecureBoot Off\n\
                 Set-VM -VM $vm -CheckpointType Standard -AutomaticCheckpointsEnabled $false -AutomaticStopAction ShutDown\n\
                 Add-VMHardDiskDrive -VM $vm -Path {disk}\n\
                 Add-VMDvdDrive -VM $vm -Path {seed}\n\
                 Set-VMComPort -VM $vm -Number 1 -Path {pipe}\n\
                 Set-VMFirmware -VM $vm -FirstBootDevice (Get-VMHardDiskDrive -VM $vm | Select-Object -First 1)\n\
             {extra_nics}\
             }}\n\
             if ($vm.State -eq 'Off') {{\n\
                 Set-VMProcessor -VM $vm -Count {cpus}\n\
                 Set-VMMemory -VM $vm -DynamicMemoryEnabled $false -StartupBytes {mem}\n\
             }}\n\
             if ($vm.State -ne 'Running') {{ Start-VM -VM $vm }}",
            name = ps_quote(&Self::vm_name(rec)),
            mem = round_up_2mib(
                rec.details
                    .memory_total_bytes
                    .max(crate::defaults::MIN_MEMORY_BYTES)
            ),
            dir = ps_quote(&rec.instance_dir.to_string_lossy()),
            disk = ps_quote(&rec.disk_path.to_string_lossy()),
            seed = ps_quote(&rec.seed_iso_path.to_string_lossy()),
            pipe = ps_quote(&console_pipe_name(&rec.details.name)),
            cpus = rec.details.cpus.max(1),
            extra_nics = extra_nics,
        );
        Self::run_ps(&script).await?;
        Self::spawn_console_reader(rec);
        // Hyper-V VMs run inside vmwp.exe, which is not ours to watch; liveness comes from
        // `is_running`.
        Ok(0)
    }

    async fn is_running(&self, rec: &InstanceRecord) -> bool {
        self.vm_state(rec).await.as_deref() == Some("Running")
    }

    async fn ssh_endpoint(&self, rec: &InstanceRecord) -> Option<(String, u16)> {
        // The guest reports its address through the Hyper-V data exchange service (KVP);
        // without it, the address is looked up from the adapter's MAC in the host ARP table.
        let script = format!(
            "$a = Get-VMNetworkAdapter -VMName {} | Select-Object -First 1\n\
             if ($a) {{\n\
                 $a.IPAddresses\n\
                 $mac = $a.MacAddress\n\
                 if ($mac) {{\n\
                     $dashed = ($mac -replace '(..)(?!$)', '$1-')\n\
                     Get-NetNeighbor -LinkLayerAddress $dashed -AddressFamily IPv4 -ErrorAction SilentlyContinue |\n\
                         Where-Object {{ $_.State -ne 'Unreachable' }} | ForEach-Object {{ $_.IPAddress }}\n\
                 }}\n\
             }}",
            ps_quote(&Self::vm_name(rec))
        );
        let out = Self::run_ps(&script).await.ok()?;
        pick_ipv4(&out).map(|ip| (ip, 22))
    }

    fn failure_details(&self, rec: &InstanceRecord) -> String {
        format!(
            "Hyper-V VM '{}' is no longer running. See {} and the Hyper-V-Worker event log.",
            Self::vm_name(rec),
            rec.instance_dir.join("console.log").display()
        )
    }

    async fn stop_vm(&self, rec: &InstanceRecord, force: bool) -> Result<()> {
        let script = format!(
            "$vm = Get-VM -Name {name} -ErrorAction SilentlyContinue\n\
             if (-not $vm -or $vm.State -eq 'Off') {{ return }}\n\
             if ($vm.State -eq 'Saved') {{ Remove-VMSavedState -VM $vm; return }}\n\
             if (${force} -or $vm.State -ne 'Running') {{ Stop-VM -VM $vm -TurnOff -Force; return }}\n\
             try {{ Stop-VM -VM $vm -Force }} catch {{ Stop-VM -VM $vm -TurnOff -Force }}",
            name = ps_quote(&Self::vm_name(rec)),
            force = force,
        );
        Self::run_ps(&script).await?;
        Ok(())
    }

    async fn suspend_vm(&self, rec: &InstanceRecord) -> Result<()> {
        // Multipass suspends Hyper-V instances by saving their state to disk.
        let script = format!("Save-VM -Name {}", ps_quote(&Self::vm_name(rec)));
        Self::run_ps(&script).await?;
        Ok(())
    }

    async fn resume_vm(&self, rec: &InstanceRecord) -> Result<()> {
        let script = format!(
            "$vm = Get-VM -Name {}\nif ($vm.State -ne 'Running') {{ Start-VM -VM $vm }}",
            ps_quote(&Self::vm_name(rec))
        );
        Self::run_ps(&script).await?;
        Self::spawn_console_reader(rec);
        Ok(())
    }

    async fn take_disk_snapshot(&self, rec: &InstanceRecord, snapshot_name: &str) -> Result<()> {
        let script = format!(
            "Checkpoint-VM -Name {} -SnapshotName {}",
            ps_quote(&Self::vm_name(rec)),
            ps_quote(snapshot_name)
        );
        Self::run_ps(&script).await?;
        Ok(())
    }

    async fn restore_disk_snapshot(&self, rec: &InstanceRecord, snapshot_name: &str) -> Result<()> {
        // A checkpoint taken while running restores into the Saved state; a stopped instance
        // must stay off, so that saved memory is discarded.
        let script = format!(
            "Restore-VMSnapshot -VMName {name} -Name {snap} -Confirm:$false\n\
             $vm = Get-VM -Name {name}\n\
             if ($vm.State -eq 'Saved') {{ Remove-VMSavedState -VM $vm }}",
            name = ps_quote(&Self::vm_name(rec)),
            snap = ps_quote(snapshot_name)
        );
        Self::run_ps(&script).await?;
        Ok(())
    }

    async fn restore_live_snapshot(&self, rec: &InstanceRecord, snapshot_name: &str) -> Result<()> {
        let script = format!(
            "Restore-VMSnapshot -VMName {name} -Name {snap} -Confirm:$false\n\
             $vm = Get-VM -Name {name}\n\
             if ($vm.State -ne 'Running') {{ Start-VM -VM $vm }}",
            name = ps_quote(&Self::vm_name(rec)),
            snap = ps_quote(snapshot_name)
        );
        Self::run_ps(&script).await?;
        Self::spawn_console_reader(rec);
        Ok(())
    }

    async fn clone_disk(&self, src: &InstanceRecord, dst_disk: &Path) -> Result<()> {
        if let Some(parent) = dst_disk.parent() {
            std::fs::create_dir_all(parent)?;
            Self::grant_vm_access(parent, true).await?;
        }
        // After checkpoints the VM runs from an .avhdx child; clone what the VM sees now,
        // merged into one standalone disk.
        let script = format!(
            "$cur = Get-VMHardDiskDrive -VMName {name} -ErrorAction SilentlyContinue | Select-Object -First 1\n\
             $path = if ($cur) {{ $cur.Path }} else {{ {disk} }}\n\
             Convert-VHD -Path $path -DestinationPath {dst} -VHDType Dynamic",
            name = ps_quote(&Self::vm_name(src)),
            disk = ps_quote(&src.disk_path.to_string_lossy()),
            dst = ps_quote(&dst_disk.to_string_lossy()),
        );
        Self::run_ps(&script).await?;
        Ok(())
    }

    async fn delete_vm(&self, rec: &InstanceRecord) -> Result<()> {
        let script = format!(
            "$vm = Get-VM -Name {} -ErrorAction SilentlyContinue\n\
             if ($vm) {{\n\
                 if ($vm.State -ne 'Off') {{ Stop-VM -VM $vm -TurnOff -Force }}\n\
                 Remove-VM -VM $vm -Force\n\
             }}",
            ps_quote(&Self::vm_name(rec))
        );
        Self::run_ps(&script).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ps_quote_escapes_single_quotes() {
        assert_eq!(ps_quote("C:\\a b\\it's"), "'C:\\a b\\it''s'");
    }

    #[test]
    fn test_round_up_2mib() {
        assert_eq!(round_up_2mib(1024 * 1024 * 1024), 1024 * 1024 * 1024);
        assert_eq!(round_up_2mib(1), 2 * 1024 * 1024);
        assert_eq!(round_up_2mib(3 * 1024 * 1024), 4 * 1024 * 1024);
    }

    #[test]
    fn test_dashed_mac() {
        assert_eq!(dashed_mac("00155D012345"), "00-15-5D-01-23-45");
    }

    #[test]
    fn test_pick_ipv4_skips_ipv6_and_link_local() {
        let out = "fe80::215:5dff:fe01:2345\n169.254.3.4\n172.29.112.5\n10.0.0.9\n";
        assert_eq!(pick_ipv4(out).as_deref(), Some("172.29.112.5"));
        assert_eq!(pick_ipv4("fe80::1\n"), None);
    }

    #[test]
    fn test_console_pipe_name() {
        assert_eq!(console_pipe_name("vm1"), r"\\.\pipe\ec2pass-vm1-com1");
    }

    #[test]
    fn test_clean_ps_error() {
        let err =
            "#< CLIXML\nNew-VM : The operation failed.\nAt line:3 char:5\n+ $vm = New-VM\n+ ~~~~\n";
        assert_eq!(clean_ps_error(err), "New-VM : The operation failed.");
    }
}
