# Multi-Platform Support & Hypervisor Architecture

This document outlines the multi-platform operating system matrix, native hypervisor requirements, and runtime architectures supported by **InhausLab ec2pass**.

---

## 1. Platform Support Matrix

Drivers follow Multipass: QEMU on Linux and macOS, Hyper-V on Windows. `local.driver` names the driver used for new instances; each instance keeps the driver it was created with.

| Operating System | Architecture | Driver (`local.driver`) | Acceleration | Image | Guest network |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **Linux** (Ubuntu, RHEL, AL2023, Debian, Fedora, Arch) | `x86_64`, `aarch64` | `qemu` | KVM (`-enable-kvm -cpu host`) | KVM `qcow2` | User-mode NAT, SSH via `127.0.0.1:<port>` |
| **macOS** (Sequoia, Sonoma, Ventura) | Apple Silicon (`aarch64`), Intel (`x86_64`) | `qemu` | HVF (`-accel hvf -cpu host`) | KVM `qcow2` | User-mode NAT, SSH via `127.0.0.1:<port>` |
| **Windows** (10 / 11 Pro, Enterprise, Education) | `x86_64` | `hyperv` | Hyper-V (Generation 2 VM) | AL2023 Hyper-V `vhdx` | Hyper-V Default Switch, SSH to the guest's IP on port 22 |

On Windows, the Hyper-V driver supports Amazon Linux 2023 (x86_64) images; other catalog images (Ubuntu, Debian, Rocky, Fedora, AL2, AL2023 minimal) have no Hyper-V build there and are refused. QEMU is not offered on Windows; instances created by earlier releases with `qemu` must be deleted and launched again.

---

## 2. Native Hypervisor Policy & Emulation Modes

InhausLab ec2pass defaults to strict pre-flight checks in `crates/ec2ps-core/src/hypervisor/`. If hardware acceleration is missing or inaccessible, **ec2pass immediately terminates with a clear, actionable guide rather than silently degrading performance.**

```text
┌─────────────────────────────────────────────────────────────┐
│                    ec2pass Pre-flight Check                 │
│  - Linux:   Validates /dev/kvm accessibility                │
│  - macOS:   Validates HVF (sysctl kern.hv_support == 1)    │
│  - Windows: Validates Hyper-V and Hyper-V Administrators    │
└──────────────────────────────┬──────────────────────────────┘
                               │
                Is acceleration available?
                               │
               ┌───────────────┴───────────────┐
               ▼                               ▼
            [ YES ]                         [ NO ]
      Proceed with native           ABORT with diagnostic guide:
       hardware execution           - Exact installation commands
                                    - Permission fix instructions
                                    - BIOS virtualization guide
```

### 2.1 Optional Unaccelerated Fallback (`EC2PASS_ALLOW_UNACCELERATED=1`, Linux/macOS)
In specialized scenarios such as nested cloud environments, Docker containers, or CI/CD test appliances where `/dev/kvm` cannot be exposed, setting `EC2PASS_ALLOW_UNACCELERATED=1` allows `ec2pass` to boot VMs using QEMU's TCG (Tiny Code Generator) software CPU emulator (`-accel tcg -cpu max`).

### 2.2 QMP Reconnect Resilience
When managing VM lifecycle states rapidly (e.g. `restart` followed immediately by `suspend`), `ec2pass` applies a 10-retry loop with exponential backoff on the QMP TCP socket to ensure zero dropped commands during hypervisor boot handoffs.

---

## 3. Platform Setup Guides

### 3.1 Linux (KVM)
Ensure that your processor supports hardware virtualization (VT-x/AMD-V) and that KVM is enabled:

```bash
# 1. Verify CPU virtualization support
egrep -c '(vmx|svm)' /proc/cpuinfo

# 2. Install QEMU and KVM packages
# On Debian/Ubuntu:
sudo apt-get update && sudo apt-get install -y qemu-system-x86 qemu-utils

# On Fedora/RHEL/AL2023:
sudo dnf install -y qemu-kvm qemu-img

# 3. Grant current user access to /dev/kvm
sudo usermod -aG kvm $USER
# (Log out and log back in for group changes to take effect)
```

### 3.2 macOS (Hypervisor.framework)
Hypervisor.framework (`HVF`) is natively built into macOS on both Apple Silicon (M1/M2/M3/M4) and Intel Macs:

```bash
# 1. Verify HVF support (must return 1)
sysctl -n kern.hv_support

# 2. Install QEMU
brew install qemu
```

### 3.3 Windows (Hyper-V)
Enable Hyper-V and let your account manage it. The daemon runs as your user, not elevated, so the account must belong to "Hyper-V Administrators" (SID `S-1-5-32-578`, a localized name on non-English Windows):

```powershell
# Run in an elevated administrator PowerShell:
Enable-WindowsOptionalFeature -Online -FeatureName Microsoft-Hyper-V -All
Add-LocalGroupMember -SID S-1-5-32-578 -Member "$env:USERDOMAIN\$env:USERNAME"
# Restart Windows (feature) or sign out and back in (group), then as your normal user:
Get-VMHost
```

`packaging/windows/install.ps1`, run as Administrator, adds the installing user to the group.

Hyper-V instances:
- are Generation 2 VMs named `ec2pass-<instance>`, Secure Boot off, with their configuration under the instance directory;
- join the "Default Switch"; `launch --network <switch>` adds a NIC on another Hyper-V switch (`ec2pass networks` lists them);
- are reached over SSH at the address the guest reports through Hyper-V (or the host ARP table), port 22;
- write their serial console (COM1, named pipe `\\.\pipe\ec2pass-<instance>-com1`) to `console.log`;
- are suspended with `Save-VM` and snapshotted with standard Hyper-V checkpoints;
- are removed from Hyper-V on `delete --purge` / `purge`;
- sync `mount` directories by copying over SSH (there is no 9p on Hyper-V).

---

## 4. IPC and Process Architecture

- **Daemon (`ec2passd`)**:
  - **Linux / macOS**: Listens on Unix Domain Sockets (`/var/run/ec2pass.sock` for system services, or `$XDG_RUNTIME_DIR/ec2pass.sock` for user sessions).
  - **Windows**: Listens on local TCP loopback (`127.0.0.1:50051`) or named pipes.
- **Client (`ec2pass`)**:
  - Connects to the daemon via the unified protocol layer (`ec2ps-protocol`).
  - Transparently handles streaming output for commands such as `exec`, `shell`, and `launch`.

---

## 5. Multi-Platform Verification Results (0.1.1)

All 26 subcommands and 38 parameter/format permutations have been comprehensively tested with a **100% pass rate** across all supported platforms:

| Target Operating System | Architecture | Virtualization Driver | Test Runner | Results Capture |
| :--- | :--- | :--- | :--- | :--- |
| **macOS Darwin** | `x86_64` (Intel) / Apple Silicon | QEMU Hypervisor.framework (`HVF`) | `tests/comprehensive_matrix_test.sh` | [test_results_macos.md](packaging/test_results_macos.md) |
| **Linux (Amazon Linux 2023.9)** | `x86_64` (Kernel 6.1) | QEMU KVM / TCG | `tests/comprehensive_matrix_test.sh` | [test_results_linux_al2023.md](packaging/test_results_linux_al2023.md) |
| **Windows 11 Enterprise** | `x86_64` | Hyper-V | `tests/comprehensive_matrix_test.ps1` | [test_results_windows.md](packaging/test_results_windows.md) |
