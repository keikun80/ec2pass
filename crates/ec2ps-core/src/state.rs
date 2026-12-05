//! Persistent state database (`state.json`) managing instances, snapshots, settings tree,
//! and host command aliases with atomic file writes.

use anyhow::{bail, Context, Result};
use chrono::Utc;
use ec2ps_protocol::{
    format_bytes, parse_byte_size, CommandAlias, InstanceDetails, InstanceState, MountSpec,
    SnapshotInfo,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceRecord {
    pub details: InstanceDetails,
    pub instance_dir: PathBuf,
    pub disk_path: PathBuf,
    pub seed_iso_path: PathBuf,
    pub base_image_path: PathBuf,
    pub qmp_port: u16,
    pub pid: Option<u32>,
    pub mac_address: String,
    pub cloud_init_yaml: Option<String>,
    #[serde(default)]
    pub networks: Vec<String>,
    /// Launched with `--trace`: user-data bash scripts are xtraced in the guest.
    #[serde(default)]
    pub trace: bool,
    /// Driver that created and runs this instance (`qemu`, `hyperv`). Records written before
    /// drivers were selectable were all QEMU.
    #[serde(default = "legacy_driver_name")]
    pub driver: String,
}

fn legacy_driver_name() -> String {
    "qemu".to_string()
}

/// Setting key naming the driver used for new instances.
pub const DRIVER_KEY: &str = "local.driver";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistentState {
    pub settings: BTreeMap<String, String>,
    pub instances: BTreeMap<String, InstanceRecord>,
    pub aliases: BTreeMap<String, CommandAlias>,
    pub next_ssh_port: u16,
    pub next_qmp_port: u16,
}

impl Default for PersistentState {
    fn default() -> Self {
        let mut settings = BTreeMap::new();
        settings.insert("client.primary-name".to_string(), "primary".to_string());
        settings.insert(
            DRIVER_KEY.to_string(),
            crate::hypervisor::default_driver_name().to_string(),
        );
        settings.insert("local.bridged-network".to_string(), "".to_string());
        settings.insert("local.passphrase".to_string(), "false".to_string());
        settings.insert(
            SSH_PORT_BASE_KEY.to_string(),
            crate::defaults::DEFAULT_SSH_PORT_BASE.to_string(),
        );
        settings.insert(
            QMP_PORT_BASE_KEY.to_string(),
            crate::defaults::DEFAULT_QMP_PORT_BASE.to_string(),
        );

        Self {
            settings,
            instances: BTreeMap::new(),
            aliases: BTreeMap::new(),
            next_ssh_port: crate::defaults::DEFAULT_SSH_PORT_BASE,
            next_qmp_port: crate::defaults::DEFAULT_QMP_PORT_BASE,
        }
    }
}

/// Setting key for the first host port used for guest SSH forwarding.
pub const SSH_PORT_BASE_KEY: &str = "local.ssh-port-base";
/// Setting key for the first host port used for QMP control sockets.
pub const QMP_PORT_BASE_KEY: &str = "local.qmp-port-base";

/// Returns true if `port` can currently be bound on the host loopback interface.
fn host_port_is_free(port: u16) -> bool {
    std::net::TcpListener::bind((crate::defaults::LOOPBACK, port)).is_ok()
}

pub struct StateStore {
    state_file: PathBuf,
    pub data: PersistentState,
}

impl StateStore {
    pub fn load_or_create(data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let state_file = data_dir.join("state.json");
        let mut data = if state_file.exists() {
            Self::read_state_or_recover(&state_file)?
        } else {
            PersistentState::default()
        };

        // A driver setting this host no longer supports (e.g. `qemu` on Windows, written by
        // older releases) falls back to the host default so new launches keep working.
        let supported = crate::hypervisor::supported_driver_names();
        let configured = data.settings.get(DRIVER_KEY).cloned().unwrap_or_default();
        if !supported.contains(&configured.as_str()) {
            let fallback = crate::hypervisor::default_driver_name();
            if !configured.is_empty() {
                tracing::warn!(
                    "Driver '{}' is not supported on this host; using '{}' for new instances",
                    configured,
                    fallback
                );
            }
            data.settings
                .insert(DRIVER_KEY.to_string(), fallback.to_string());
        }

        let store = Self { state_file, data };
        store.save()?;
        Ok(store)
    }

    fn backup_path(state_file: &Path) -> PathBuf {
        state_file.with_extension("json.bak")
    }

    fn parse_state_file(path: &Path) -> Result<PersistentState> {
        let content = std::fs::read_to_string(path)
            .with_context(|| format!("Failed to read state file {:?}", path))?;
        serde_json::from_str(&content)
            .with_context(|| format!("Failed to parse state file {:?}", path))
    }

    /// Copies a corrupt state file to `state.json.corrupt-<ts>`, reusing an existing copy with
    /// identical bytes so service-manager restart loops do not accumulate copies.
    fn preserve_corrupt_copy(state_file: &Path, ts: u64) -> PathBuf {
        let bytes = std::fs::read(state_file).unwrap_or_default();
        let prefix = state_file
            .with_extension("json.corrupt-")
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if let (Some(dir), false) = (state_file.parent(), prefix.is_empty()) {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if name.starts_with(&prefix)
                        && std::fs::read(entry.path()).ok().as_deref() == Some(bytes.as_slice())
                    {
                        return entry.path();
                    }
                }
            }
        }
        let copy = state_file.with_extension(format!("json.corrupt-{}", ts));
        let _ = std::fs::copy(state_file, &copy);
        copy
    }

    /// Loads `state.json`. If it is corrupt, keeps a `state.json.corrupt-<unix-ts>` copy and
    /// recovers from `state.json.bak`; if no usable backup exists, fails instead of silently
    /// starting from an empty state (which would orphan every instance on disk).
    fn read_state_or_recover(state_file: &Path) -> Result<PersistentState> {
        let err = match Self::parse_state_file(state_file) {
            Ok(data) => return Ok(data),
            Err(e) => e,
        };

        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or_default();
        let corrupt_copy = Self::preserve_corrupt_copy(state_file, ts);

        let backup = Self::backup_path(state_file);
        if backup.exists() {
            if let Ok(data) = Self::parse_state_file(&backup) {
                tracing::warn!(
                    "{:#}. Recovered from {:?}; corrupt file kept at {:?}",
                    err,
                    backup,
                    corrupt_copy
                );
                return Ok(data);
            }
        }

        bail!(
            "{:#}. No usable backup found. A copy was saved to {:?}. Repair {:?}, or delete it to start with an empty state.",
            err,
            corrupt_copy,
            state_file
        )
    }

    /// Atomically writes state (tmp file + fsync + rename), keeping the previous version
    /// as `state.json.bak`.
    pub fn save(&self) -> Result<()> {
        use std::io::Write;
        let tmp = self.state_file.with_extension("json.tmp");
        let content = serde_json::to_string_pretty(&self.data)?;
        {
            let mut f = std::fs::File::create(&tmp)?;
            f.write_all(content.as_bytes())?;
            f.sync_all()?;
        }
        if self.state_file.exists() && Self::parse_state_file(&self.state_file).is_ok() {
            let _ = std::fs::copy(&self.state_file, Self::backup_path(&self.state_file));
        }
        std::fs::rename(&tmp, &self.state_file)?;
        Ok(())
    }

    /// Reads a port-base setting, falling back to `default` when unset or invalid.
    fn port_base(&self, key: &str, default: u16) -> u16 {
        self.data
            .settings
            .get(key)
            .and_then(|v| v.parse::<u16>().ok())
            .filter(|p| *p != 0)
            .unwrap_or(default)
    }

    /// The driver new instances are created with.
    pub fn active_driver_name(&self) -> String {
        self.data
            .settings
            .get(DRIVER_KEY)
            .cloned()
            .unwrap_or_else(|| crate::hypervisor::default_driver_name().to_string())
    }

    /// Host ports already assigned to existing instances (SSH forwards and QMP sockets).
    /// Drivers that reach the guest directly record guest port 22 and QMP port 0; both are
    /// below every port base, so they never collide with an allocation.
    fn reserved_ports(&self) -> std::collections::HashSet<u16> {
        self.data
            .instances
            .values()
            .flat_map(|r| [r.details.ssh_port, r.qmp_port])
            .collect()
    }

    /// Finds the next port at or after `start` (wrapping back to `base`) that is not reserved
    /// and is currently bindable on loopback.
    fn find_free_port(
        start: u16,
        base: u16,
        reserved: &std::collections::HashSet<u16>,
        is_free: &impl Fn(u16) -> bool,
    ) -> Option<u16> {
        let mut port = start.max(base);
        for _ in 0..crate::defaults::PORT_ALLOC_MAX_PROBES {
            if !reserved.contains(&port) && is_free(port) {
                return Some(port);
            }
            port = port.checked_add(1).unwrap_or(base);
        }
        None
    }

    /// Allocates an (SSH, QMP) host port pair, skipping ports used by other instances or
    /// already bound by other processes.
    pub fn allocate_ports(&mut self) -> Result<(u16, u16)> {
        self.allocate_ports_with(&host_port_is_free)
    }

    fn allocate_ports_with(&mut self, is_free: &impl Fn(u16) -> bool) -> Result<(u16, u16)> {
        let ssh_base = self.port_base(SSH_PORT_BASE_KEY, crate::defaults::DEFAULT_SSH_PORT_BASE);
        let qmp_base = self.port_base(QMP_PORT_BASE_KEY, crate::defaults::DEFAULT_QMP_PORT_BASE);
        let mut reserved = self.reserved_ports();

        let ssh = Self::find_free_port(self.data.next_ssh_port, ssh_base, &reserved, is_free)
            .with_context(|| format!("No free SSH host port found starting at {}", ssh_base))?;
        reserved.insert(ssh);
        let qmp = Self::find_free_port(self.data.next_qmp_port, qmp_base, &reserved, is_free)
            .with_context(|| format!("No free QMP host port found starting at {}", qmp_base))?;

        self.data.next_ssh_port = ssh.checked_add(1).unwrap_or(ssh_base);
        self.data.next_qmp_port = qmp.checked_add(1).unwrap_or(qmp_base);
        Ok((ssh, qmp))
    }

    /// Returns the guest IPv4 for QEMU user-mode SLIRP networking
    pub fn allocate_guest_ip(&self) -> String {
        crate::defaults::SLIRP_GUEST_IP.to_string()
    }

    /// Generates a deterministic KVM/QEMU locally administered MAC address (`52:54:00:xx:xx:xx`)
    pub fn allocate_mac(&self) -> String {
        let idx = self.data.instances.len() + 1;
        format!("52:54:00:23:{:02x}:{:02x}", (idx >> 8) & 0xff, idx & 0xff)
    }

    /// Returns a complete flattened view of the hierarchical settings tree, including dynamic
    /// per-instance keys (`local.<instance>.cpus`, `local.<instance>.memory`, `local.<instance>.disk`, `local.<instance>.bridged`).
    pub fn get_all_settings(&self) -> BTreeMap<String, String> {
        let mut map = self.data.settings.clone();
        for (name, rec) in &self.data.instances {
            map.insert(format!("local.{}.cpus", name), rec.details.cpus.to_string());
            map.insert(
                format!("local.{}.memory", name),
                format_bytes(rec.details.memory_total_bytes),
            );
            map.insert(
                format!("local.{}.disk", name),
                format_bytes(rec.details.disk_total_bytes),
            );
            map.insert(format!("local.{}.bridged", name), "false".to_string());
        }
        map
    }

    /// Updates a setting in the tree. Supports modifying `local.<instance>.(cpus|memory|disk)`
    /// when the instance is `Stopped`.
    pub fn set_setting(&mut self, key: &str, value: &str) -> Result<()> {
        let parts: Vec<&str> = key.split('.').collect();
        if parts.len() == 3 && parts[0] == "local" {
            let inst_name = parts[1];
            let prop = parts[2];
            if let Some(rec) = self.data.instances.get_mut(inst_name) {
                if rec.details.state != InstanceState::Stopped {
                    bail!(
                        "Cannot resize instance '{}' while it is {}. Please stop the instance first.",
                        inst_name,
                        rec.details.state
                    );
                }
                match prop {
                    "cpus" => {
                        let cpus: u32 = value
                            .parse()
                            .context("Invalid CPU count: must be a positive integer")?;
                        if cpus == 0 {
                            bail!("CPU count must be at least 1");
                        }
                        rec.details.cpus = cpus;
                    }
                    "memory" => {
                        let bytes = parse_byte_size(value)?;
                        if bytes < crate::defaults::MIN_MEMORY_BYTES {
                            bail!(
                                "Memory size must be at least {}",
                                format_bytes(crate::defaults::MIN_MEMORY_BYTES)
                            );
                        }
                        rec.details.memory_total_bytes = bytes;
                    }
                    "disk" => {
                        let bytes = parse_byte_size(value)?;
                        if bytes < rec.details.disk_total_bytes {
                            bail!(
                                "Disk size can only be increased (current: {}, requested: {})",
                                format_bytes(rec.details.disk_total_bytes),
                                format_bytes(bytes)
                            );
                        }
                        rec.details.disk_total_bytes = bytes;
                    }
                    "bridged" => {
                        self.data
                            .settings
                            .insert(key.to_string(), value.to_string());
                    }
                    other => bail!(
                        "Unrecognized instance property 'local.{}.{}'",
                        inst_name,
                        other
                    ),
                }
                self.save()?;
                return Ok(());
            }
        }

        if key == "local.passphrase" {
            if value.is_empty() || value == "false" {
                self.data
                    .settings
                    .insert("local.passphrase".to_string(), "false".to_string());
                self.data.settings.remove("local._passphrase_secret");
                self.save()?;
                return Ok(());
            }
            // Store whether passphrase is set
            self.data
                .settings
                .insert("local.passphrase".to_string(), "true".to_string());
            self.data
                .settings
                .insert("local._passphrase_secret".to_string(), value.to_string());
            self.save()?;
            return Ok(());
        }

        if key == DRIVER_KEY {
            let supported = crate::hypervisor::supported_driver_names();
            if !supported.contains(&value) {
                bail!(
                    "Driver '{}' is not supported on this host. Supported drivers: {}",
                    value,
                    supported.join(", ")
                );
            }
            self.data
                .settings
                .insert(key.to_string(), value.to_string());
            self.save()?;
            return Ok(());
        }

        if key == SSH_PORT_BASE_KEY || key == QMP_PORT_BASE_KEY {
            let port: u16 = value.parse().ok().filter(|p| *p >= 1024).with_context(|| {
                format!("'{}' must be a port number between 1024 and 65535", key)
            })?;
            if key == SSH_PORT_BASE_KEY {
                self.data.next_ssh_port = port;
            } else {
                self.data.next_qmp_port = port;
            }
            self.data.settings.insert(key.to_string(), port.to_string());
            self.save()?;
            return Ok(());
        }

        let valid_global_keys = [
            "client.primary-name",
            "local.driver",
            "local.bridged-network",
            "local.passphrase",
        ];
        if !valid_global_keys.contains(&key) {
            bail!(
                "Invalid setting key '{}'. Run 'ec2pass get --keys' to inspect available keys.",
                key
            );
        }

        self.data
            .settings
            .insert(key.to_string(), value.to_string());
        self.save()?;
        Ok(())
    }

    pub fn create_snapshot(
        &mut self,
        instance_name: &str,
        snapshot_name: Option<String>,
        comment: Option<String>,
    ) -> Result<SnapshotInfo> {
        let rec = self
            .data
            .instances
            .get_mut(instance_name)
            .with_context(|| format!("No such instance: '{}'", instance_name))?;

        if rec.details.state != InstanceState::Stopped
            && rec.details.state != InstanceState::Running
        {
            bail!(
                "Snapshots can only be taken for stopped or running instances ('{}' is currently {}).",
                instance_name,
                rec.details.state
            );
        }

        let next_idx = (rec.details.snapshots.len() as u32) + 1;
        let name = snapshot_name.unwrap_or_else(|| format!("snapshot{}", next_idx));
        if rec.details.snapshots.iter().any(|s| s.name == name) {
            bail!(
                "Snapshot '{}' already exists for instance '{}'",
                name,
                instance_name
            );
        }

        let parent = rec.details.snapshots.last().map(|s| s.name.clone());
        let snap = SnapshotInfo {
            name,
            index: next_idx,
            parent,
            comment: comment.unwrap_or_default(),
            created_at: Utc::now(),
            cpus: rec.details.cpus,
            memory_bytes: rec.details.memory_total_bytes,
            disk_bytes: rec.details.disk_total_bytes,
        };
        rec.details.snapshots.push(snap.clone());
        self.save()?;
        Ok(snap)
    }

    pub fn restore_snapshot(
        &mut self,
        instance_name: &str,
        snapshot_name: &str,
        destructive: bool,
    ) -> Result<SnapshotInfo> {
        let rec = self
            .data
            .instances
            .get_mut(instance_name)
            .with_context(|| format!("No such instance: '{}'", instance_name))?;

        if rec.details.state != InstanceState::Stopped
            && rec.details.state != InstanceState::Running
        {
            bail!(
                "Snapshots can only be restored on stopped or running instances ('{}' is currently {}).",
                instance_name,
                rec.details.state
            );
        }

        let snap_idx = rec
            .details
            .snapshots
            .iter()
            .position(|s| s.name == snapshot_name)
            .with_context(|| {
                format!(
                    "Snapshot '{}' does not exist on instance '{}'",
                    snapshot_name, instance_name
                )
            })?;

        let snap = rec.details.snapshots[snap_idx].clone();

        rec.details.cpus = snap.cpus;
        rec.details.memory_total_bytes = snap.memory_bytes;
        rec.details.disk_total_bytes = snap.disk_bytes;

        if destructive {
            // Prune snapshots taken after the restored snapshot (truncate history tree)
            rec.details.snapshots.truncate(snap_idx + 1);
        }

        self.save()?;
        Ok(snap)
    }

    pub fn add_mount(
        &mut self,
        instance_name: &str,
        source_path: String,
        target_path: String,
        uid_map: Vec<(i32, i32)>,
        gid_map: Vec<(i32, i32)>,
        mount_type: String,
    ) -> Result<()> {
        let rec = self
            .data
            .instances
            .get_mut(instance_name)
            .with_context(|| format!("No such instance: '{}'", instance_name))?;

        rec.details.mounts.insert(
            target_path.clone(),
            MountSpec {
                source_path,
                target_path,
                uid_map,
                gid_map,
                mount_type,
            },
        );
        self.save()?;
        Ok(())
    }

    pub fn remove_mount(&mut self, instance_name: &str, target_path: Option<&str>) -> Result<()> {
        let rec = self
            .data
            .instances
            .get_mut(instance_name)
            .with_context(|| format!("No such instance: '{}'", instance_name))?;

        match target_path {
            Some(path) => {
                rec.details.mounts.remove(path);
            }
            None => {
                rec.details.mounts.clear();
            }
        }
        self.save()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_state_store_allocations() {
        let tmp_dir =
            std::env::temp_dir().join(format!("ec2ps_test_state_{}", rand::random::<u32>()));
        let mut store = StateStore::load_or_create(&tmp_dir).unwrap();

        // Treat every port as free so the test does not depend on host port usage.
        let all_free = |_: u16| true;
        let (ssh1, qmp1) = store.allocate_ports_with(&all_free).unwrap();
        let (ssh2, qmp2) = store.allocate_ports_with(&all_free).unwrap();
        assert_eq!(ssh2, ssh1 + 1);
        assert_eq!(qmp2, qmp1 + 1);

        let ip = store.allocate_guest_ip();
        assert_eq!(ip, "10.0.2.15");

        let mac = store.allocate_mac();
        assert!(mac.starts_with("52:54:00:23:"));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    fn dummy_instance_record(
        name: &str,
        dir: &Path,
        state: InstanceState,
        disk_bytes: u64,
    ) -> InstanceRecord {
        let details = InstanceDetails {
            name: name.to_string(),
            state,
            ipv4: vec!["10.0.2.15".to_string()],
            release: "al2023".to_string(),
            image_hash: "dummy_hash".to_string(),
            image_release: "2023.0".to_string(),
            cpus: 1,
            load: vec![0.0, 0.0, 0.0],
            memory_usage_bytes: 0,
            memory_total_bytes: 1024 * 1024 * 1024,
            disk_usage_bytes: 0,
            disk_total_bytes: disk_bytes,
            mounts: BTreeMap::new(),
            ssh_host: "127.0.0.1".to_string(),
            ssh_port: 10022,
            ssh_user: "ec2-user".to_string(),
            ssh_key_path: "/dummy/key".to_string(),
            snapshots: Vec::new(),
            created_at: Utc::now(),
        };
        InstanceRecord {
            details,
            instance_dir: dir.join(name),
            disk_path: dir.join(name).join("disk.qcow2"),
            seed_iso_path: dir.join(name).join("seed.iso"),
            base_image_path: dir.join("base.qcow2"),
            qmp_port: 14444,
            pid: None,
            mac_address: "52:54:00:12:34:56".to_string(),
            cloud_init_yaml: None,
            networks: Vec::new(),
            trace: false,
            driver: "qemu".to_string(),
        }
    }

    #[test]
    fn test_record_without_driver_field_is_qemu() {
        let rec = dummy_instance_record("old", Path::new("/tmp"), InstanceState::Stopped, 1);
        let mut json = serde_json::to_value(&rec).unwrap();
        json.as_object_mut().unwrap().remove("driver");
        json["details"].as_object_mut().unwrap().remove("ssh_host");
        let parsed: InstanceRecord = serde_json::from_value(json).unwrap();
        assert_eq!(parsed.driver, "qemu");
        assert_eq!(parsed.details.ssh_host, "127.0.0.1");
    }

    #[test]
    fn test_driver_setting_is_validated() {
        let tmp_dir =
            std::env::temp_dir().join(format!("ec2ps_test_driver_{}", rand::random::<u32>()));
        let mut store = StateStore::load_or_create(&tmp_dir).unwrap();
        assert_eq!(
            store.active_driver_name(),
            crate::hypervisor::default_driver_name()
        );
        assert!(store.set_setting(DRIVER_KEY, "no-such-driver").is_err());
        let default = crate::hypervisor::default_driver_name();
        store.set_setting(DRIVER_KEY, default).unwrap();
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_unsupported_driver_setting_falls_back_on_load() {
        let tmp_dir =
            std::env::temp_dir().join(format!("ec2ps_test_driver_fb_{}", rand::random::<u32>()));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        std::fs::write(
            tmp_dir.join("state.json"),
            r#"{"settings":{"local.driver":"no-such-driver"}}"#,
        )
        .unwrap();
        let store = StateStore::load_or_create(&tmp_dir).unwrap();
        assert_eq!(
            store.active_driver_name(),
            crate::hypervisor::default_driver_name()
        );
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_corrupt_state_recovers_from_backup() {
        let tmp_dir =
            std::env::temp_dir().join(format!("ec2ps_test_corrupt_{}", rand::random::<u32>()));
        {
            let mut store = StateStore::load_or_create(&tmp_dir).unwrap();
            let rec = dummy_instance_record("keep-me", &tmp_dir, InstanceState::Stopped, 1);
            store.data.instances.insert("keep-me".to_string(), rec);
            store.save().unwrap();
            store.save().unwrap(); // .bak now holds the instance too
        }
        std::fs::write(tmp_dir.join("state.json"), "{ truncated").unwrap();

        let store = StateStore::load_or_create(&tmp_dir).unwrap();
        assert!(store.data.instances.contains_key("keep-me"));
        let corrupt_copies = std::fs::read_dir(&tmp_dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains("corrupt-")
            })
            .count();
        assert_eq!(corrupt_copies, 1);
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_corrupt_state_without_backup_errors_instead_of_reset() {
        let tmp_dir =
            std::env::temp_dir().join(format!("ec2ps_test_corrupt_nb_{}", rand::random::<u32>()));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        std::fs::write(tmp_dir.join("state.json"), "not json").unwrap();

        assert!(StateStore::load_or_create(&tmp_dir).is_err());
        // Restart loops (systemd Restart=always / launchd KeepAlive) must not pile up copies.
        assert!(StateStore::load_or_create(&tmp_dir).is_err());
        let copies = std::fs::read_dir(&tmp_dir)
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .contains("corrupt-")
            })
            .count();
        assert_eq!(copies, 1);
        // Original file must be left untouched for manual repair.
        assert_eq!(
            std::fs::read_to_string(tmp_dir.join("state.json")).unwrap(),
            "not json"
        );
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_state_missing_fields_use_defaults() {
        let tmp_dir =
            std::env::temp_dir().join(format!("ec2ps_test_partial_{}", rand::random::<u32>()));
        std::fs::create_dir_all(&tmp_dir).unwrap();
        std::fs::write(tmp_dir.join("state.json"), r#"{"instances":{}}"#).unwrap();
        let store = StateStore::load_or_create(&tmp_dir).unwrap();
        assert_eq!(
            store.data.next_ssh_port,
            crate::defaults::DEFAULT_SSH_PORT_BASE
        );
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_allocate_ports_skips_reserved_and_busy_ports() {
        let tmp_dir =
            std::env::temp_dir().join(format!("ec2ps_test_ports_{}", rand::random::<u32>()));
        let mut store = StateStore::load_or_create(&tmp_dir).unwrap();

        // Existing instance holds 10022 / 14444; another process holds 10023.
        let rec = dummy_instance_record("vm-a", &tmp_dir, InstanceState::Stopped, 1);
        store.data.instances.insert("vm-a".to_string(), rec);
        let busy = |p: u16| p != 10023;

        let (ssh, qmp) = store.allocate_ports_with(&busy).unwrap();
        assert_eq!(ssh, 10024);
        assert_eq!(qmp, 14445);
        assert_eq!(store.data.next_ssh_port, 10025);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_allocate_ports_fails_when_exhausted() {
        let tmp_dir =
            std::env::temp_dir().join(format!("ec2ps_test_ports_x_{}", rand::random::<u32>()));
        let mut store = StateStore::load_or_create(&tmp_dir).unwrap();
        assert!(store.allocate_ports_with(&|_| false).is_err());
        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_port_base_setting() {
        let tmp_dir =
            std::env::temp_dir().join(format!("ec2ps_test_portbase_{}", rand::random::<u32>()));
        let mut store = StateStore::load_or_create(&tmp_dir).unwrap();

        assert_eq!(
            store
                .get_all_settings()
                .get(SSH_PORT_BASE_KEY)
                .map(String::as_str),
            Some("10022")
        );
        store.set_setting(SSH_PORT_BASE_KEY, "20022").unwrap();
        store.set_setting(QMP_PORT_BASE_KEY, "24444").unwrap();
        let (ssh, qmp) = store.allocate_ports_with(&|_| true).unwrap();
        assert_eq!((ssh, qmp), (20022, 24444));

        assert!(store.set_setting(SSH_PORT_BASE_KEY, "80").is_err());
        assert!(store.set_setting(SSH_PORT_BASE_KEY, "abc").is_err());
        assert!(store.set_setting(QMP_PORT_BASE_KEY, "70000").is_err());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_state_store_disk_resize_setting() {
        let tmp_dir =
            std::env::temp_dir().join(format!("ec2ps_test_state_disk_{}", rand::random::<u32>()));
        let mut store = StateStore::load_or_create(&tmp_dir).unwrap();

        let inst_name = "test-vm";
        let rec = dummy_instance_record(
            inst_name,
            &tmp_dir,
            InstanceState::Stopped,
            20 * 1024 * 1024 * 1024,
        );
        store.data.instances.insert(inst_name.to_string(), rec);
        store.save().unwrap();

        // Valid increase: 20G -> 30G
        store.set_setting("local.test-vm.disk", "30G").unwrap();
        assert_eq!(
            store.data.instances[inst_name].details.disk_total_bytes,
            30 * 1024 * 1024 * 1024
        );

        // Decrease: 30G -> 25G should fail
        let res = store.set_setting("local.test-vm.disk", "25G");
        assert!(res.is_err());
        assert!(res
            .unwrap_err()
            .to_string()
            .contains("can only be increased"));

        // When running: resizing should fail
        store
            .data
            .instances
            .get_mut(inst_name)
            .unwrap()
            .details
            .state = InstanceState::Running;
        let res_running = store.set_setting("local.test-vm.disk", "40G");
        assert!(res_running.is_err());
        assert!(res_running
            .unwrap_err()
            .to_string()
            .contains("Please stop the instance first"));

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_state_store_mount_management() {
        let tmp_dir =
            std::env::temp_dir().join(format!("ec2ps_test_state_mount_{}", rand::random::<u32>()));
        let mut store = StateStore::load_or_create(&tmp_dir).unwrap();

        let inst_name = "mount-vm";
        let rec = dummy_instance_record(
            inst_name,
            &tmp_dir,
            InstanceState::Stopped,
            20 * 1024 * 1024 * 1024,
        );
        store.data.instances.insert(inst_name.to_string(), rec);

        // Add 2 mounts
        store
            .add_mount(
                inst_name,
                "/host/dir1".to_string(),
                "/guest/mnt1".to_string(),
                Vec::new(),
                Vec::new(),
                "classic".to_string(),
            )
            .unwrap();
        store
            .add_mount(
                inst_name,
                "/host/dir2".to_string(),
                "/guest/mnt2".to_string(),
                Vec::new(),
                Vec::new(),
                "classic".to_string(),
            )
            .unwrap();
        assert_eq!(store.data.instances[inst_name].details.mounts.len(), 2);

        // Remove single mount
        store.remove_mount(inst_name, Some("/guest/mnt1")).unwrap();
        assert_eq!(store.data.instances[inst_name].details.mounts.len(), 1);
        assert!(!store.data.instances[inst_name]
            .details
            .mounts
            .contains_key("/guest/mnt1"));
        assert!(store.data.instances[inst_name]
            .details
            .mounts
            .contains_key("/guest/mnt2"));

        // Remove all mounts
        store.remove_mount(inst_name, None).unwrap();
        assert_eq!(store.data.instances[inst_name].details.mounts.len(), 0);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_valid_and_invalid_settings() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "ec2ps_test_state_settings_{}",
            rand::random::<u32>()
        ));
        let mut store = StateStore::load_or_create(&tmp_dir).unwrap();

        // Valid key
        assert!(store
            .set_setting("client.primary-name", "my-primary")
            .is_ok());
        assert_eq!(
            store.data.settings.get("client.primary-name").unwrap(),
            "my-primary"
        );

        // Passphrase
        assert!(store.set_setting("local.passphrase", "secret123").is_ok());
        assert_eq!(store.data.settings.get("local.passphrase").unwrap(), "true");
        assert_eq!(
            store.data.settings.get("local._passphrase_secret").unwrap(),
            "secret123"
        );

        // Passphrase reset
        assert!(store.set_setting("local.passphrase", "").is_ok());
        assert_eq!(
            store.data.settings.get("local.passphrase").unwrap(),
            "false"
        );
        assert!(!store.data.settings.contains_key("local._passphrase_secret"));

        // Invalid phantom keys should be rejected
        assert!(store
            .set_setting("client.apps.windows-terminal.profiles", "foo")
            .is_err());
        assert!(store
            .set_setting("local.privileged-mounts", "true")
            .is_err());
        assert!(store.set_setting("unknown.key", "val").is_err());

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn test_snapshot_create_and_restore_destructive() {
        let tmp_dir =
            std::env::temp_dir().join(format!("ec2ps_test_state_snap_{}", rand::random::<u32>()));
        let mut store = StateStore::load_or_create(&tmp_dir).unwrap();

        let inst_name = "snap-vm";
        let rec = dummy_instance_record(
            inst_name,
            &tmp_dir,
            InstanceState::Stopped,
            20 * 1024 * 1024 * 1024,
        );
        store.data.instances.insert(inst_name.to_string(), rec);

        let snap1 = store
            .create_snapshot(inst_name, None, Some("snap 1".to_string()))
            .unwrap();
        let snap2 = store
            .create_snapshot(inst_name, None, Some("snap 2".to_string()))
            .unwrap();
        let _snap3 = store
            .create_snapshot(inst_name, None, Some("snap 3".to_string()))
            .unwrap();

        assert_eq!(store.data.instances[inst_name].details.snapshots.len(), 3);

        // Non-destructive restore: preserves subsequent snapshots
        let restored_non_destructive = store
            .restore_snapshot(inst_name, &snap2.name, false)
            .unwrap();
        assert_eq!(restored_non_destructive.name, snap2.name);
        assert_eq!(store.data.instances[inst_name].details.snapshots.len(), 3);

        // Destructive restore: prunes snapshots after restored one (snap3 removed, snap1 and snap2 retained)
        let restored_destructive = store
            .restore_snapshot(inst_name, &snap2.name, true)
            .unwrap();
        assert_eq!(restored_destructive.name, snap2.name);
        let remaining_snaps = &store.data.instances[inst_name].details.snapshots;
        assert_eq!(remaining_snaps.len(), 2);
        assert_eq!(remaining_snaps[0].name, snap1.name);
        assert_eq!(remaining_snaps[1].name, snap2.name);

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }
}
