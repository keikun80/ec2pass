//! ec2passd background daemon service.
//!
//! Listens for length-delimited JSON-RPC / streaming frames over TCP (`127.0.0.1:50051` by default)
//! and orchestrates the full Amazon Linux 2023 VM lifecycle:
//! - ImageVault CDN resolution, caching, and copy-on-write instance disks
//! - Pure-Rust `cidata` ISO9660 (`seed.iso`) cloud-init injection
//! - VM orchestration through the host's driver (QEMU on Linux/macOS, Hyper-V on Windows)
//! - SSH command execution, file transfer, live host-to-guest directory mounts, snapshots, and clones.

mod debuglog;

use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::Parser;
use ec2ps_core::catalog::ImageVault;
use ec2ps_core::cloud_init::{generate_al2023_seed_iso, validate_cloud_init_yaml, CloudInitConfig};
use ec2ps_core::default_data_dir;
use ec2ps_core::defaults::{timeouts, DEFAULT_SSH_USER, LOOPBACK};
use ec2ps_core::driver::VirtualMachineDriver;
use ec2ps_core::petname::generate_petname;
use ec2ps_core::ssh::{SshManager, SshTarget};
use ec2ps_core::state::{InstanceRecord, StateStore};
use ec2ps_protocol::{
    CommandAlias, InstanceDetails, InstanceState, MountSpec, NetworkInterfaceInfo, RpcRequest,
    RpcResponse, RpcStreamFrame,
};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

/// Resets allowed for guest kernel panics during an unaccelerated (TCG) boot. Measured in a
/// nested TCG VM, about 1 boot in 6 panics, so three tries fail roughly 1 launch in 200.
const MAX_BOOT_PANIC_RESETS: u32 = 2;

#[derive(Parser, Debug)]
#[command(
    name = "ec2passd",
    about = "InhausLab ec2pass Daemon - Virtual Machine Daemon for Amazon Linux 2023"
)]
struct DaemonArgs {
    /// Address to bind the daemon RPC server (Windows named pipe or TCP host:port)
    #[arg(long, env = "EC2PASS_DAEMON_ADDR")]
    address: Option<String>,

    /// Data storage directory for images, instances, keys, and state
    #[arg(long, env = "EC2PASS_HOME")]
    data_dir: Option<PathBuf>,
}

type Driver = Arc<dyn VirtualMachineDriver>;

struct DaemonContext {
    data_dir: PathBuf,
    store: Mutex<StateStore>,
    vault: ImageVault,
    ssh: SshManager,
    /// Drivers created so far, by name. Each instance runs on the driver recorded for it.
    drivers: std::sync::Mutex<HashMap<String, Driver>>,
    shutdown_cancellers: Mutex<HashMap<String, tokio::sync::oneshot::Sender<()>>>,
    auth_token: String,
}

impl DaemonContext {
    /// The driver named `name`, created on first use.
    fn driver(&self, name: &str) -> Result<Driver> {
        let mut drivers = self.drivers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(d) = drivers.get(name) {
            return Ok(Arc::clone(d));
        }
        let driver: Driver = Arc::from(ec2ps_core::driver::create_driver(name)?);
        drivers.insert(name.to_string(), Arc::clone(&driver));
        Ok(driver)
    }

    /// The driver that runs `rec`.
    fn driver_for(&self, rec: &InstanceRecord) -> Result<Driver> {
        self.driver(&rec.driver).with_context(|| {
            format!(
                "Instance '{}' was created with the '{}' driver, which is not available on this host",
                rec.details.name, rec.driver
            )
        })
    }
}

fn ssh_target(rec: &InstanceRecord) -> SshTarget {
    SshTarget::from_details(&rec.details)
}

/// Updates the record with where the guest's sshd is reachable. Drivers that bridge the guest
/// learn its address only after it boots and may get a new one after every start, so this
/// polls until the address is known or `wait` elapses. Returns whether it is known.
async fn refresh_ssh_endpoint(
    driver: &dyn VirtualMachineDriver,
    rec: &mut InstanceRecord,
    wait: std::time::Duration,
) -> bool {
    let start = std::time::Instant::now();
    loop {
        if let Some((host, port)) = driver.ssh_endpoint(rec).await {
            if !driver.uses_port_forwarding() {
                rec.details.ipv4 = vec![host.clone()];
            }
            rec.details.ssh_host = host;
            rec.details.ssh_port = port;
            return true;
        }
        if start.elapsed() >= wait {
            return false;
        }
        tokio::time::sleep(timeouts::SSH_READY_POLL).await;
    }
}

/// Starts (or resumes) a VM, then waits for its address and for SSH.
async fn boot_and_wait(
    ctx: &DaemonContext,
    driver: &dyn VirtualMachineDriver,
    rec: &mut InstanceRecord,
    resume: bool,
    ready_secs: u64,
) -> Result<()> {
    if resume {
        driver.resume_vm(rec).await?;
    } else {
        rec.pid = Some(driver.start_vm(rec).await?);
    }
    let wait = std::time::Duration::from_secs(ready_secs);
    if refresh_ssh_endpoint(driver, rec, wait).await {
        let _ = ctx
            .ssh
            .wait_until_ready(
                &rec.details.name,
                &rec.instance_dir,
                &ssh_target(rec),
                ready_secs,
            )
            .await;
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args = DaemonArgs::parse();
    // QEMU and ssh children must not keep the daemon's own console/log handles open.
    ec2ps_core::stop_std_handle_inheritance();
    let mut data_dir = args.data_dir.unwrap_or_else(default_data_dir);
    if let Err(e) = std::fs::create_dir_all(&data_dir) {
        tracing::warn!(
            "Failed to create data dir at {:?}: {}. Falling back to .ec2ps-data",
            data_dir,
            e
        );
        data_dir = PathBuf::from(".ec2ps-data");
        std::fs::create_dir_all(&data_dir)?;
    }
    // Store absolute paths: qemu-img resolves a relative backing file against the overlay's
    // directory, so a relative --data-dir (e.g. `.\data`) breaks every launch.
    let data_dir = std::path::absolute(&data_dir)
        .with_context(|| format!("Failed to resolve data dir {:?}", data_dir))?;

    let store = StateStore::load_or_create(&data_dir)?;
    let vault = ImageVault::new(data_dir.join("cache").join("images"))?;
    let ssh = SshManager::new(data_dir.join("ssh-keys"))?;
    let active_driver = store.active_driver_name();
    let driver: Driver = match ec2ps_core::driver::create_driver(&active_driver) {
        Ok(d) => Arc::from(d),
        Err(e) => {
            eprintln!("{}", e);
            tracing::error!("Mandatory hypervisor requirement not satisfied: {}", e);
            std::process::exit(1);
        }
    };

    let bind_addr = args
        .address
        .unwrap_or_else(ec2ps_protocol::default_daemon_address);

    tracing::info!(
        "ec2passd (InhausLab ec2pass Daemon v{}) listening on {} [driver: {}, data_dir: {:?}]",
        env!("CARGO_PKG_VERSION"),
        bind_addr,
        driver.driver_name(),
        data_dir
    );

    let auth_token_path = data_dir.join("auth_token");
    let auth_token = ec2ps_core::load_or_create_auth_token(&auth_token_path)
        .context("Failed to initialize daemon auth token")?;

    let ctx = Arc::new(DaemonContext {
        data_dir,
        store: Mutex::new(store),
        vault,
        ssh,
        drivers: std::sync::Mutex::new(HashMap::from([(active_driver, driver)])),
        shutdown_cancellers: Mutex::new(HashMap::new()),
        auth_token,
    });

    // Instances recorded as running whose VM is gone (host reboot, crash) are stopped.
    {
        let mut store = ctx.store.lock().await;
        for rec in store.data.instances.values_mut() {
            if rec.details.state != InstanceState::Running {
                continue;
            }
            let alive = match ctx.driver_for(rec) {
                Ok(d) => d.is_running(rec).await,
                Err(_) => false,
            };
            if !alive {
                rec.details.state = InstanceState::Stopped;
                rec.pid = None;
            }
        }
        let _ = store.save();
    }

    if bind_addr.starts_with(r"\\.\pipe\") || bind_addr.starts_with("npipe:") {
        #[cfg(windows)]
        {
            use tokio::net::windows::named_pipe::ServerOptions;
            let pipe_name = if bind_addr.starts_with("npipe:") {
                bind_addr.trim_start_matches("npipe:")
            } else {
                &bind_addr
            };

            let mut server = ServerOptions::new()
                .first_pipe_instance(true)
                .create(pipe_name)
                .with_context(|| format!("Failed to create named pipe {}", pipe_name))?;

            tracing::info!(
                "ec2passd daemon is ready to accept client connections via Named Pipe {}",
                pipe_name
            );

            loop {
                tokio::select! {
                    connect_res = server.connect() => {
                        match connect_res {
                            Ok(()) => {
                                let connected_client = server;
                                server = ServerOptions::new().create(pipe_name)?;
                                let ctx_clone = Arc::clone(&ctx);
                                tokio::spawn(async move {
                                    if let Err(err) = handle_client(connected_client, ctx_clone).await {
                                        tracing::warn!("Named pipe client session error: {:#}", err);
                                    }
                                });
                            }
                            Err(e) => {
                                tracing::warn!("Named pipe connect error: {:#}", e);
                            }
                        }
                    }
                    _ = tokio::signal::ctrl_c() => {
                        tracing::info!("Received shutdown signal (Ctrl+C). Saving state and exiting gracefully...");
                        let store = ctx.store.lock().await;
                        let _ = store.save();
                        break;
                    }
                }
            }
            return Ok(());
        }
        #[cfg(not(windows))]
        bail!("Named pipes are only supported on Windows");
    }

    let listener = TcpListener::bind(&bind_addr)
        .await
        .with_context(|| format!("Failed to bind daemon socket on {}", bind_addr))?;

    tracing::info!(
        "ec2passd daemon is ready to accept client connections via TCP {}",
        bind_addr
    );

    loop {
        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((socket, _peer)) => {
                        let ctx_clone = Arc::clone(&ctx);
                        tokio::spawn(async move {
                            if let Err(err) = handle_client(socket, ctx_clone).await {
                                tracing::warn!("Client session error: {:#}", err);
                            }
                        });
                    }
                    Err(e) => {
                        tracing::warn!("Listener accept error: {:#}", e);
                    }
                }
            }
            _ = tokio::signal::ctrl_c() => {
                tracing::info!("Received shutdown signal (Ctrl+C). Saving state and exiting gracefully...");
                let store = ctx.store.lock().await;
                let _ = store.save();
                break;
            }
        }
    }

    Ok(())
}

async fn send_frame<W>(writer: &mut W, frame: &RpcStreamFrame) -> Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    let mut line = serde_json::to_string(frame)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

async fn send_log<W>(writer: &mut W, line: &str) -> Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    send_frame(
        writer,
        &RpcStreamFrame::Log {
            line: line.to_string(),
        },
    )
    .await
}

async fn send_progress<W>(
    writer: &mut W,
    phase: &str,
    message: &str,
    percent: Option<u8>,
) -> Result<()>
where
    W: AsyncWriteExt + Unpin,
{
    send_frame(
        writer,
        &RpcStreamFrame::Progress {
            phase: phase.to_string(),
            message: message.to_string(),
            percent,
        },
    )
    .await
}

async fn handle_client<S>(socket: S, ctx: Arc<DaemonContext>) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (reader, mut writer) = tokio::io::split(socket);
    let mut lines = BufReader::new(reader).lines();
    let mut session_authenticated = false;

    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let req: RpcRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let _ = send_frame(
                    &mut writer,
                    &RpcStreamFrame::Response(Box::new(RpcResponse::Error(format!(
                        "Malformed RPC request: {}",
                        e
                    )))),
                )
                .await;
                continue;
            }
        };

        // Check if authentication is enabled
        let auth_required = {
            let store = ctx.store.lock().await;
            store
                .data
                .settings
                .get("local.passphrase")
                .map(|v| v == "true")
                .unwrap_or(false)
        };

        if auth_required && !session_authenticated {
            match &req {
                RpcRequest::Ping | RpcRequest::Version => {}
                RpcRequest::Authenticate { passphrase } => {
                    let store = ctx.store.lock().await;
                    let valid =
                        if let Some(secret) = store.data.settings.get("local._passphrase_secret") {
                            !secret.is_empty()
                                && (secret == passphrase || &ctx.auth_token == passphrase)
                        } else {
                            &ctx.auth_token == passphrase
                        };
                    if valid {
                        session_authenticated = true;
                        send_frame(
                            &mut writer,
                            &RpcStreamFrame::Response(Box::new(RpcResponse::OkMessage(
                                "Client authenticated successfully with ec2passd.".to_string(),
                            ))),
                        )
                        .await?;
                        continue;
                    } else {
                        send_frame(
                            &mut writer,
                            &RpcStreamFrame::Response(Box::new(RpcResponse::Error(
                                "Passphrase does not match local.passphrase".to_string(),
                            ))),
                        )
                        .await?;
                        continue;
                    }
                }
                _ => {
                    send_frame(
                        &mut writer,
                        &RpcStreamFrame::Response(Box::new(RpcResponse::Error(
                            "Unauthorized: authentication required. Run 'ec2pass authenticate' with the passphrase.".to_string(),
                        ))),
                    )
                    .await?;
                    continue;
                }
            }
        }

        if let RpcRequest::Authenticate { ref passphrase } = req {
            let store = ctx.store.lock().await;
            if let Some(secret) = store.data.settings.get("local._passphrase_secret") {
                if !secret.is_empty() && secret != passphrase && &ctx.auth_token != passphrase {
                    send_frame(
                        &mut writer,
                        &RpcStreamFrame::Response(Box::new(RpcResponse::Error(
                            "Passphrase does not match local.passphrase".to_string(),
                        ))),
                    )
                    .await?;
                    continue;
                }
            }
            session_authenticated = true;
            send_frame(
                &mut writer,
                &RpcStreamFrame::Response(Box::new(RpcResponse::OkMessage(
                    "Client authenticated successfully with ec2passd.".to_string(),
                ))),
            )
            .await?;
            continue;
        }

        let resp = match dispatch_request(req, &ctx, &mut writer).await {
            Ok(r) => r,
            Err(e) => RpcResponse::Error(format!("{:#}", e)),
        };

        send_frame(&mut writer, &RpcStreamFrame::Response(Box::new(resp))).await?;
    }
    Ok(())
}

async fn dispatch_request<W>(
    req: RpcRequest,
    ctx: &Arc<DaemonContext>,
    writer: &mut W,
) -> Result<RpcResponse>
where
    W: AsyncWriteExt + Unpin,
{
    match req {
        RpcRequest::Ping => Ok(RpcResponse::Pong),

        RpcRequest::Version => Ok(RpcResponse::Version {
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            daemon_version: env!("CARGO_PKG_VERSION").to_string(),
            driver: ctx.store.lock().await.active_driver_name(),
            // The release launched by default is the newest on the CDN, so name no version.
            default_image: "Amazon Linux 2023 LTS (al2023)".to_string(),
        }),

        RpcRequest::Authenticate { passphrase } => {
            let store = ctx.store.lock().await;
            if let Some(secret) = store.data.settings.get("local._passphrase_secret") {
                if !secret.is_empty() && secret != &passphrase && ctx.auth_token != passphrase {
                    bail!("Passphrase does not match local.passphrase");
                }
            }
            Ok(RpcResponse::OkMessage(
                "Client authenticated successfully with ec2passd.".to_string(),
            ))
        }

        RpcRequest::Find {
            search_string,
            show_unsupported,
            show_versions,
            force_update,
        } => {
            let mut entries = ctx
                .vault
                .fetch_catalog_extended(show_versions, force_update)
                .await;
            if !show_unsupported && search_string.is_none() {
                entries.retain(|e| !e.description.to_lowercase().contains("legacy"));
            }
            if let Some(q) = search_string {
                let q_low = q.to_lowercase();
                entries.retain(|e| {
                    e.release.to_lowercase().contains(&q_low)
                        || e.version.to_lowercase().contains(&q_low)
                        || e.description.to_lowercase().contains(&q_low)
                        || e.aliases.iter().any(|a| a.to_lowercase().contains(&q_low))
                });
            }
            Ok(RpcResponse::CatalogList(entries))
        }

        RpcRequest::Launch {
            image,
            image_version,
            name,
            cpus,
            memory_bytes,
            disk_bytes,
            cloud_init_yaml,
            networks,
            mounts,
            timeout_secs: req_timeout,
            watch,
            trace,
        } => {
            if let Some(ref yaml) = cloud_init_yaml {
                validate_cloud_init_yaml(yaml)?;
            }

            // 1. Determine instance name and the driver that will run it
            let driver = {
                let name = ctx.store.lock().await.active_driver_name();
                ctx.driver(&name)?
            };
            let instance_name = {
                let store = ctx.store.lock().await;
                let existing: Vec<String> = store.data.instances.keys().cloned().collect();
                match name {
                    Some(n) => {
                        if let Some(existing_rec) = store.data.instances.get(&n) {
                            if existing_rec.details.state == InstanceState::Deleted {
                                bail!(
                                    "Instance '{}' is deleted. Use 'recover' to restore it or 'purge' to permanently remove it.",
                                    n
                                );
                            }
                            bail!("Instance '{}' already exists.", n);
                        }
                        n
                    }
                    None => generate_petname(&existing),
                }
            };

            // 2. Resolve Amazon Linux 2023 image from ImageVault
            let catalog_entry = ctx
                .vault
                .resolve_image_with_version(image.as_deref(), image_version.as_deref())
                .await?;
            let catalog_entry = ctx
                .vault
                .adapt_for_format(catalog_entry, driver.image_format())
                .await?;
            send_progress(
                writer,
                "Retrieving image",
                &format!(
                    "Retrieving image: {} ({})",
                    catalog_entry.release, catalog_entry.version
                ),
                None,
            )
            .await?;

            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, Option<u8>)>();
            let vault = ctx.vault.clone();
            let entry_clone = catalog_entry.clone();

            let download_task = async move {
                vault
                    .ensure_base_image(&entry_clone, move |msg, pct| {
                        let _ = tx.send((msg.to_string(), pct));
                    })
                    .await
            };
            tokio::pin!(download_task);

            let base_image_path = loop {
                tokio::select! {
                    Some((msg, pct)) = rx.recv() => {
                        send_progress(writer, "Retrieving image", &msg, pct).await?;
                    }
                    res = &mut download_task => {
                        while let Ok((msg, pct)) = rx.try_recv() {
                            send_progress(writer, "Retrieving image", &msg, pct).await?;
                        }
                        break res?;
                    }
                }
            };

            // 3. Prepare instance directory, copy-on-write disk, and pure-Rust seed.iso (cidata)
            let instance_dir = ctx.data_dir.join("instances").join(&instance_name);
            std::fs::create_dir_all(&instance_dir)?;
            let disk_path = instance_dir.join(driver.disk_file_name());
            let seed_iso_path = instance_dir.join("seed.iso");

            send_progress(
                writer,
                "Preparing",
                &format!("Creating instance disk for {}...", instance_name),
                Some(45),
            )
            .await?;
            driver
                .create_overlay_disk(&base_image_path, &disk_path, disk_bytes)
                .await?;

            send_progress(
                writer,
                "Cloud-Init",
                &format!(
                    "Generating NoCloud cidata seed.iso for Amazon Linux 2023 ({})...",
                    instance_name
                ),
                Some(65),
            )
            .await?;

            let pub_key = ctx.ssh.public_key_string()?;
            generate_al2023_seed_iso(
                &seed_iso_path,
                &CloudInitConfig {
                    instance_id: &format!("i-al2023-{}", instance_name),
                    hostname: &instance_name,
                    default_user: DEFAULT_SSH_USER,
                    ssh_public_key: &pub_key,
                    user_data_yaml: cloud_init_yaml.as_deref(),
                    trace,
                },
            )?;

            // 4. Allocate ports, IP, MAC, and build InstanceRecord. A bridged guest (Hyper-V)
            // gets its address from DHCP; it is filled in once the guest reports it.
            let (ssh_host, ssh_port, qmp_port, ipv4, mac_addr) = {
                let mut store = ctx.store.lock().await;
                let mac = store.allocate_mac();
                if driver.uses_port_forwarding() {
                    let (s, q) = store.allocate_ports()?;
                    let ip = store.allocate_guest_ip();
                    (LOOPBACK.to_string(), s, q, vec![ip], mac)
                } else {
                    (String::new(), 22, 0, Vec::new(), mac)
                }
            };

            let mut mount_map = BTreeMap::new();
            for (src, dst) in mounts {
                mount_map.insert(
                    dst.clone(),
                    MountSpec {
                        source_path: src.clone(),
                        target_path: dst.clone(),
                        uid_map: vec![(1000, 1000)],
                        gid_map: vec![(1000, 1000)],
                        mount_type: "native".to_string(),
                    },
                );
            }

            let details = InstanceDetails {
                name: instance_name.clone(),
                state: InstanceState::Starting,
                ipv4,
                release: catalog_entry.release.clone(),
                image_hash: catalog_entry.sha256.clone(),
                image_release: catalog_entry.version.clone(),
                cpus,
                load: vec![0.0, 0.0, 0.0],
                memory_usage_bytes: 0,
                memory_total_bytes: memory_bytes,
                disk_usage_bytes: std::fs::metadata(&disk_path).map(|m| m.len()).unwrap_or(0),
                disk_total_bytes: disk_bytes,
                mounts: mount_map.clone(),
                ssh_host,
                ssh_port,
                ssh_user: DEFAULT_SSH_USER.to_string(),
                ssh_key_path: ctx.ssh.private_key_path().to_string_lossy().to_string(),
                snapshots: Vec::new(),
                created_at: Utc::now(),
            };

            let mut record = InstanceRecord {
                details,
                instance_dir: instance_dir.clone(),
                disk_path,
                seed_iso_path,
                base_image_path,
                qmp_port,
                pid: None,
                mac_address: mac_addr,
                cloud_init_yaml,
                networks,
                trace,
                driver: driver.driver_name().to_string(),
            };

            // 5. Boot the VM
            send_progress(
                writer,
                "Launching",
                &format!("Launching {}...", instance_name),
                Some(80),
            )
            .await?;
            let pid = driver.start_vm(&record).await?;
            record.pid = Some(pid);

            send_progress(
                writer,
                "Waiting",
                &format!(
                    "Waiting for {} to boot and cloud-init to complete...",
                    instance_name
                ),
                Some(85),
            )
            .await?;

            let start_wait = std::time::Instant::now();
            let timeout_secs = if req_timeout == 0 { 300 } else { req_timeout };
            let mut is_ready = false;
            let mut console = debuglog::ConsoleTail::new(instance_dir.join("console.log"));
            let mut guest_log = debuglog::GuestLogTail::default();
            let mut ssh_seen = false;
            let mut panics_seen = 0usize;
            let mut panic_resets = 0u32;

            while start_wait.elapsed() < std::time::Duration::from_secs(timeout_secs) {
                let elapsed = start_wait.elapsed().as_secs();
                let pct = (85 + (elapsed as f64 / timeout_secs as f64 * 14.0) as u8).min(99);

                // Stop waiting as soon as the VM dies (crash, bad option).
                if !driver.is_running(&record).await {
                    record.details.state = InstanceState::Stopped;
                    record.pid = None;
                    let details = driver.failure_details(&record);
                    let mut store = ctx.store.lock().await;
                    store.data.instances.insert(instance_name.clone(), record);
                    store.save()?;
                    bail!("'{}' stopped while booting. {}", instance_name, details);
                }

                if watch {
                    for line in console.read_new_lines() {
                        send_log(writer, &format!("console    | {}", line)).await?;
                    }
                }

                // A panicked guest keeps QEMU (and its SSH port forward) alive. Under TCG the
                // AL2023 kernel's early timer check fails intermittently, so reset and retry
                // there; otherwise, or once retries run out, fail now instead of at the timeout.
                let console_path = instance_dir.join("console.log");
                let panics = std::fs::read_to_string(&console_path)
                    .map(|text| debuglog::kernel_panics(&text))
                    .unwrap_or_default();
                if panics.len() > panics_seen {
                    panics_seen = panics.len();
                    let panic = panics.last().cloned().unwrap_or_default();
                    if driver.retries_boot_panic() && panic_resets < MAX_BOOT_PANIC_RESETS {
                        panic_resets += 1;
                        send_progress(
                            writer,
                            "Waiting",
                            &format!(
                                "Guest kernel panicked during unaccelerated (TCG) boot; rebooting ({}/{}): {}",
                                panic_resets, MAX_BOOT_PANIC_RESETS, panic
                            ),
                            Some(pct),
                        )
                        .await?;
                        if driver.reset_vm(&record).await.is_ok() {
                            tokio::time::sleep(timeouts::SSH_READY_POLL).await;
                            continue;
                        }
                    }
                    let _ = driver.stop_vm(&record, true).await;
                    record.details.state = InstanceState::Stopped;
                    record.pid = None;
                    let mut store = ctx.store.lock().await;
                    store.data.instances.insert(instance_name.clone(), record);
                    store.save()?;
                    bail!(
                        "The guest kernel of '{}' panicked while booting{}: {}. See {} for the boot log.",
                        instance_name,
                        if panic_resets > 0 {
                            format!(" (after {} reboot(s))", panic_resets)
                        } else {
                            String::new()
                        },
                        panic,
                        console_path.display()
                    );
                }

                // 1. Find the guest's sshd and check that its TCP port is open
                let tcp_ok = if refresh_ssh_endpoint(
                    driver.as_ref(),
                    &mut record,
                    std::time::Duration::ZERO,
                )
                .await
                {
                    let addr = format!("{}:{}", record.details.ssh_host, record.details.ssh_port);
                    matches!(
                        tokio::time::timeout(
                            timeouts::SSH_TCP_PROBE,
                            tokio::net::TcpStream::connect(&addr),
                        )
                        .await,
                        Ok(Ok(_))
                    )
                } else {
                    false
                };
                let target = ssh_target(&record);

                if tcp_ok {
                    ssh_seen = true;
                    send_progress(
                        writer,
                        "Waiting",
                        &format!(
                            "SSH port open. Verifying cloud-init status ({}/{}s)...",
                            elapsed, timeout_secs
                        ),
                        Some(pct),
                    )
                    .await?;

                    if watch {
                        for line in guest_log
                            .poll(&ctx.ssh, &instance_name, &instance_dir, &target)
                            .await
                        {
                            send_log(writer, &format!("cloud-init | {}", line)).await?;
                        }
                    }

                    if let Ok((stdout, _stderr, code)) = ctx
                        .ssh
                        .exec_command(
                            &instance_name,
                            &instance_dir,
                            &target,
                            // Non-blocking so the console can be streamed while cloud-init runs.
                            &["cloud-init status 2>&1 || true".to_string()],
                            None,
                        )
                        .await
                    {
                        // A failed user script still yields a booted VM: any final status
                        // (done/error/degraded) means ready; the outcome is reported afterwards.
                        if code == 0 || !stdout.is_empty() {
                            if let Some(status) = debuglog::parse_cloud_init_status(&stdout) {
                                if debuglog::is_final_status(&status) {
                                    is_ready = true;
                                    break;
                                }
                            }
                        }
                    }
                } else {
                    send_progress(
                        writer,
                        "Waiting",
                        &format!(
                            "Waiting for instance to boot ({}/{}s)...",
                            elapsed, timeout_secs
                        ),
                        Some(pct),
                    )
                    .await?;
                }

                tokio::time::sleep(timeouts::SSH_READY_POLL).await;
            }

            if !is_ready {
                let _ = driver.stop_vm(&record, true).await;
                record.details.state = InstanceState::Stopped;
                let reason = if ssh_seen {
                    format!(
                        "SSH at {}:{} answered, but cloud-init did not finish",
                        record.details.ssh_host, record.details.ssh_port
                    )
                } else if record.details.ssh_host.is_empty() {
                    "the guest never reported a network address".to_string()
                } else {
                    format!(
                        "SSH at {}:{} did not respond",
                        record.details.ssh_host, record.details.ssh_port
                    )
                };
                let mut store = ctx.store.lock().await;
                store.data.instances.insert(instance_name.clone(), record);
                store.save()?;
                bail!(
                    "Timed out waiting for instance '{}' to initialize: {} within {}s. See {} for the boot log.",
                    instance_name,
                    reason,
                    timeout_secs,
                    instance_dir.join("console.log").display()
                );
            }

            let target = ssh_target(&record);
            if watch {
                for line in console.read_new_lines() {
                    send_log(writer, &format!("console    | {}", line)).await?;
                }
                for line in guest_log
                    .poll(&ctx.ssh, &instance_name, &instance_dir, &target)
                    .await
                {
                    send_log(writer, &format!("cloud-init | {}", line)).await?;
                }
            }

            record.details.state = InstanceState::Running;
            let launched_details = record.details.clone();

            for (idx, (tgt, m)) in mount_map.iter().enumerate() {
                let tag = format!("ec2ps_mount_{}", idx);
                let _ = ctx
                    .ssh
                    .sync_mount(&instance_dir, &target, &m.source_path, tgt, Some(&tag))
                    .await;
            }

            {
                let mut store = ctx.store.lock().await;
                store.data.instances.insert(instance_name, record);
                store.save()?;
            }

            send_progress(
                writer,
                "Ready",
                &format!("Instance {} is ready and running.", launched_details.name),
                Some(100),
            )
            .await?;

            // Report how user-data went and keep a host-side copy of the guest logs.
            let report_rec = {
                let store = ctx.store.lock().await;
                store.data.instances.get(&launched_details.name).cloned()
            };
            if let Some(rec) = report_rec {
                for line in &debuglog::build_launch_report(&ctx.ssh, &rec, !watch).await {
                    send_log(writer, line).await?;
                }
                match debuglog::collect_bundle(&ctx.ssh, &rec, &ctx.data_dir).await {
                    Ok(dir) => {
                        send_log(writer, &format!("debug bundle: {}", dir.display())).await?
                    }
                    Err(e) => {
                        send_log(
                            writer,
                            &format!("warning: could not save debug bundle: {:#}", e),
                        )
                        .await?
                    }
                }
            }

            Ok(RpcResponse::Launched(launched_details))
        }

        RpcRequest::Start { names, all } => {
            let mut store = ctx.store.lock().await;
            let targets = resolve_target_names(&store, &names, all, "primary")?;
            let mut started = Vec::new();

            // If `ec2pass start` was called with default "primary" and it doesn't exist, error out cleanly
            for name in targets {
                let rec = store
                    .data
                    .instances
                    .get_mut(&name)
                    .with_context(|| format!("Instance '{}' does not exist", name))?;
                if rec.details.state == InstanceState::Deleted {
                    bail!(
                        "Cannot start deleted instance '{}'. Recover it first.",
                        name
                    );
                }
                let driver = ctx.driver_for(rec)?;
                let is_alive = driver.is_running(rec).await;
                if rec.details.state == InstanceState::Suspended {
                    boot_and_wait(ctx, driver.as_ref(), rec, true, 15).await?;
                } else if rec.details.state != InstanceState::Running || !is_alive {
                    boot_and_wait(ctx, driver.as_ref(), rec, false, 60).await?;

                    // Automatically grow partition and filesystem if disk was resized while stopped
                    let grow_cmd = vec![
                        "sudo growpart /dev/vda 1 2>/dev/null || sudo growpart /dev/xvda 1 2>/dev/null || sudo growpart /dev/sda 1 2>/dev/null || true".to_string(),
                        "sudo xfs_growfs / 2>/dev/null || sudo resize2fs $(findmnt -n -o SOURCE / 2>/dev/null) 2>/dev/null || true".to_string(),
                    ];
                    let _ = ctx
                        .ssh
                        .exec_command(&name, &rec.instance_dir, &ssh_target(rec), &grow_cmd, None)
                        .await;
                }
                rec.details.state = InstanceState::Running;
                let target = ssh_target(rec);
                for (idx, (tgt, m)) in rec.details.mounts.iter().enumerate() {
                    let tag = format!("ec2ps_mount_{}", idx);
                    let _ = ctx
                        .ssh
                        .sync_mount(&rec.instance_dir, &target, &m.source_path, tgt, Some(&tag))
                        .await;
                }
                started.push(rec.details.clone());
            }
            store.save()?;
            Ok(RpcResponse::InstanceList(started))
        }

        RpcRequest::Stop {
            names,
            all,
            force,
            delay_mins,
            cancel_shutdown,
        } => {
            let mut store = ctx.store.lock().await;
            let targets = resolve_target_names(&store, &names, all, "primary")?;
            let mut updated = Vec::new();

            for name in targets {
                let rec = store
                    .data
                    .instances
                    .get_mut(&name)
                    .with_context(|| format!("Instance '{}' does not exist", name))?;
                if cancel_shutdown {
                    if let Some(tx) = ctx.shutdown_cancellers.lock().await.remove(&name) {
                        let _ = tx.send(());
                    }
                    if rec.details.state == InstanceState::DelayedShutdown {
                        rec.details.state = InstanceState::Running;
                    }
                } else if let Some(mins) = delay_mins {
                    if mins > 0 {
                        // Cancel any previous pending timer
                        if let Some(tx) = ctx.shutdown_cancellers.lock().await.remove(&name) {
                            let _ = tx.send(());
                        }
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        ctx.shutdown_cancellers
                            .lock()
                            .await
                            .insert(name.clone(), tx);
                        rec.details.state = InstanceState::DelayedShutdown;

                        let ctx_bg = Arc::clone(ctx);
                        let name_bg = name.clone();
                        tokio::spawn(async move {
                            tokio::select! {
                                _ = tokio::time::sleep(std::time::Duration::from_secs(mins as u64 * 60)) => {
                                    ctx_bg.shutdown_cancellers.lock().await.remove(&name_bg);
                                    let mut st = ctx_bg.store.lock().await;
                                    if let Some(instance_rec) = st.data.instances.get_mut(&name_bg) {
                                        if instance_rec.details.state == InstanceState::DelayedShutdown {
                                            tracing::info!("Delayed shutdown timer fired for '{}'. Stopping VM...", name_bg);
                                            if let Ok(driver) = ctx_bg.driver_for(instance_rec) {
                                                let _ = driver.stop_vm(instance_rec, force).await;
                                            }
                                            instance_rec.details.state = InstanceState::Stopped;
                                            instance_rec.pid = None;
                                            let _ = st.save();
                                        }
                                    }
                                }
                                _ = rx => {
                                    tracing::info!("Delayed shutdown cancelled for '{}'", name_bg);
                                }
                            }
                        });
                    } else {
                        ctx.driver_for(rec)?.stop_vm(rec, force).await?;
                        rec.details.state = InstanceState::Stopped;
                        rec.pid = None;
                    }
                } else {
                    ctx.driver_for(rec)?.stop_vm(rec, force).await?;
                    rec.details.state = InstanceState::Stopped;
                    rec.pid = None;
                }
                updated.push(rec.details.clone());
            }
            store.save()?;
            Ok(RpcResponse::InstanceList(updated))
        }

        RpcRequest::Restart { names, all } => {
            let mut store = ctx.store.lock().await;
            let targets = resolve_target_names(&store, &names, all, "primary")?;
            let mut restarted = Vec::new();

            for name in targets {
                let rec = store
                    .data
                    .instances
                    .get_mut(&name)
                    .with_context(|| format!("Instance '{}' does not exist", name))?;
                if rec.details.state != InstanceState::Running {
                    bail!("Instance '{}' is not running", name);
                }
                let driver = ctx.driver_for(rec)?;
                driver.stop_vm(rec, false).await?;
                boot_and_wait(ctx, driver.as_ref(), rec, false, 60).await?;
                rec.details.state = InstanceState::Running;
                restarted.push(rec.details.clone());
            }
            store.save()?;
            Ok(RpcResponse::InstanceList(restarted))
        }

        RpcRequest::Suspend { names, all } => {
            let mut store = ctx.store.lock().await;
            let targets = resolve_target_names(&store, &names, all, "primary")?;
            let mut suspended = Vec::new();

            for name in targets {
                let rec = store
                    .data
                    .instances
                    .get_mut(&name)
                    .with_context(|| format!("Instance '{}' does not exist", name))?;
                if rec.details.state == InstanceState::Running {
                    ctx.driver_for(rec)?.suspend_vm(rec).await?;
                    rec.details.state = InstanceState::Suspended;
                }
                suspended.push(rec.details.clone());
            }
            store.save()?;
            Ok(RpcResponse::InstanceList(suspended))
        }

        RpcRequest::Delete { names, all, purge } => {
            let mut store = ctx.store.lock().await;
            let targets = resolve_target_names(&store, &names, all, "primary")?;

            for name in targets {
                if let Some(rec) = store.data.instances.get_mut(&name) {
                    if rec.details.state == InstanceState::Running
                        || rec.details.state == InstanceState::Suspended
                    {
                        if let Ok(driver) = ctx.driver_for(rec) {
                            let _ = driver.stop_vm(rec, true).await;
                        }
                    }
                    rec.details.state = InstanceState::Deleted;
                    rec.pid = None;
                } else {
                    bail!("Instance '{}' does not exist", name);
                }
                if purge {
                    if let Some(removed) = store.data.instances.remove(&name) {
                        purge_instance(ctx, &removed).await;
                    }
                }
            }
            store.save()?;
            Ok(RpcResponse::OkMessage("Deleted".to_string()))
        }

        RpcRequest::Recover { names, all } => {
            let mut store = ctx.store.lock().await;
            let targets = resolve_target_names(&store, &names, all, "primary")?;
            let mut recovered = Vec::new();

            for name in targets {
                let rec = store
                    .data
                    .instances
                    .get_mut(&name)
                    .with_context(|| format!("Instance '{}' does not exist", name))?;
                if rec.details.state == InstanceState::Deleted {
                    rec.details.state = InstanceState::Stopped;
                }
                recovered.push(rec.details.clone());
            }
            store.save()?;
            Ok(RpcResponse::InstanceList(recovered))
        }

        RpcRequest::Purge => {
            let mut store = ctx.store.lock().await;
            let deleted_names: Vec<String> = store
                .data
                .instances
                .iter()
                .filter(|(_, r)| r.details.state == InstanceState::Deleted)
                .map(|(k, _)| k.clone())
                .collect();

            for name in deleted_names {
                if let Some(removed) = store.data.instances.remove(&name) {
                    purge_instance(ctx, &removed).await;
                }
            }
            store.save()?;
            Ok(RpcResponse::OkMessage(
                "Purged all deleted instances.".to_string(),
            ))
        }

        RpcRequest::List { snapshots: _ } => {
            let mut store = ctx.store.lock().await;
            let mut list = Vec::with_capacity(store.data.instances.len());
            for rec in store.data.instances.values_mut() {
                if rec.details.state == InstanceState::Running {
                    collect_instance_metrics(&ctx.ssh, rec).await;
                } else {
                    if let Ok(meta) = std::fs::metadata(&rec.disk_path) {
                        rec.details.disk_usage_bytes = meta.len();
                    }
                    rec.details.load = vec![0.0, 0.0, 0.0];
                    rec.details.memory_usage_bytes = 0;
                }
                list.push(rec.details.clone());
            }
            Ok(RpcResponse::InstanceList(list))
        }

        RpcRequest::Info {
            names,
            all,
            snapshots: _,
        } => {
            let mut store = ctx.store.lock().await;
            let targets = if names.is_empty() && !all {
                store.data.instances.keys().cloned().collect()
            } else {
                resolve_target_names(&store, &names, all, "primary")?
            };

            let mut list = Vec::with_capacity(targets.len());
            for name in targets {
                let rec = store
                    .data
                    .instances
                    .get_mut(&name)
                    .with_context(|| format!("Instance '{}' does not exist", name))?;
                collect_instance_metrics(&ctx.ssh, rec).await;
                list.push(rec.details.clone());
            }
            Ok(RpcResponse::InstanceList(list))
        }

        RpcRequest::Logs {
            name,
            follow,
            cloud_init,
            trace,
            save,
        } => {
            let rec = {
                let store = ctx.store.lock().await;
                store
                    .data
                    .instances
                    .get(&name)
                    .cloned()
                    .with_context(|| format!("Instance '{}' does not exist", name))?
            };

            if save || cloud_init || trace {
                if rec.details.state != InstanceState::Running {
                    bail!(
                        "Instance '{}' is not running. --cloud-init, --trace and --save read logs inside the guest; start it first, or omit them to read the console log.",
                        name
                    );
                }
                if save {
                    let dir = debuglog::collect_bundle(&ctx.ssh, &rec, &ctx.data_dir).await?;
                    return Ok(RpcResponse::OkMessage(format!(
                        "Debug bundle saved to {}",
                        dir.display()
                    )));
                }
                let target = ssh_target(&rec);
                if cloud_init {
                    let (status, _, _) = ctx
                        .ssh
                        .exec_command(
                            &rec.details.name,
                            &rec.instance_dir,
                            &target,
                            &["cloud-init status --long 2>&1".to_string()],
                            None,
                        )
                        .await?;
                    for line in status.lines() {
                        send_log(writer, line).await?;
                    }
                    send_log(writer, "").await?;
                    let mut guest_log = debuglog::GuestLogTail::default();
                    loop {
                        let lines = guest_log
                            .poll(&ctx.ssh, &rec.details.name, &rec.instance_dir, &target)
                            .await;
                        let mut sent = Ok(());
                        for line in &lines {
                            sent = send_log(writer, line).await;
                            if sent.is_err() {
                                break;
                            }
                        }
                        if !follow {
                            sent?;
                            return Ok(RpcResponse::OkMessage(String::new()));
                        }
                        if lines.is_empty() {
                            sent = send_progress(writer, "Following", "", None).await;
                        }
                        if sent.is_err() {
                            return Ok(RpcResponse::OkMessage(String::new()));
                        }
                        tokio::time::sleep(timeouts::SSH_READY_POLL).await;
                    }
                }
                let cmd = format!(
                    "sudo cat {} 2>/dev/null || echo 'No trace log found. Launch the instance with --trace to record one.'",
                    debuglog::TRACE_LOG_PATH
                );
                let (stdout, _stderr, _code) = ctx
                    .ssh
                    .exec_command(&rec.details.name, &rec.instance_dir, &target, &[cmd], None)
                    .await?;
                for line in stdout.lines() {
                    send_log(writer, line).await?;
                }
                return Ok(RpcResponse::OkMessage(String::new()));
            }

            let mut tail = debuglog::ConsoleTail::new(rec.instance_dir.join("console.log"));
            for line in tail.read_new_lines() {
                send_log(writer, &line).await?;
            }
            if follow {
                // Runs until the client disconnects; an idle heartbeat detects that.
                let mut idle_polls = 0u32;
                loop {
                    tokio::time::sleep(timeouts::LOG_FOLLOW_POLL).await;
                    let lines = tail.read_new_lines();
                    let sent = if lines.is_empty() {
                        idle_polls += 1;
                        if idle_polls.is_multiple_of(10) {
                            send_progress(writer, "Following", "", None).await
                        } else {
                            Ok(())
                        }
                    } else {
                        idle_polls = 0;
                        let mut r = Ok(());
                        for line in &lines {
                            r = send_log(writer, line).await;
                            if r.is_err() {
                                break;
                            }
                        }
                        r
                    };
                    if sent.is_err() {
                        return Ok(RpcResponse::OkMessage(String::new()));
                    }
                }
            }
            if let Some(rest) = tail.flush_partial() {
                send_log(writer, &rest).await?;
            }
            Ok(RpcResponse::OkMessage(String::new()))
        }

        RpcRequest::Exec {
            name,
            command,
            working_dir,
            stdin,
        } => {
            let input = stdin
                .as_deref()
                .map(ec2ps_core::ssh::decode_exec_input)
                .transpose()?;
            let (instance_dir, target, state) = {
                let store = ctx.store.lock().await;
                let rec = store
                    .data
                    .instances
                    .get(&name)
                    .with_context(|| format!("Instance '{}' does not exist", name))?;
                (rec.instance_dir.clone(), ssh_target(rec), rec.details.state)
            };

            if state != InstanceState::Running {
                bail!(
                    "Instance '{}' is not running (current state: {})",
                    name,
                    state
                );
            }

            let (stdout, stderr, exit_code) = ctx
                .ssh
                .exec_command_with_input(
                    &name,
                    &instance_dir,
                    &target,
                    &command,
                    working_dir.as_deref(),
                    input.as_deref(),
                )
                .await?;

            Ok(RpcResponse::ExecResult {
                stdout,
                stderr,
                exit_code,
            })
        }

        RpcRequest::ShellInfo { name } => {
            let target_name = {
                let store = ctx.store.lock().await;
                let primary = store
                    .data
                    .settings
                    .get("client.primary-name")
                    .cloned()
                    .unwrap_or_else(|| "primary".to_string());
                name.unwrap_or(primary)
            };

            // Check if instance exists; if not and it's the primary instance, caller can auto-launch or we return error
            let store = ctx.store.lock().await;
            let rec = store
                .data
                .instances
                .get(&target_name)
                .with_context(|| format!("Instance '{}' does not exist", target_name))?;

            Ok(RpcResponse::ShellConnection {
                instance: rec.details.clone(),
                ssh_host: rec.details.ssh_host.clone(),
                ssh_port: rec.details.ssh_port,
                ssh_user: rec.details.ssh_user.clone(),
                ssh_key_path: rec.details.ssh_key_path.clone(),
            })
        }

        RpcRequest::Mount {
            source_path,
            instance,
            target_path,
            uid_map,
            gid_map,
            mount_type,
        } => {
            let src = PathBuf::from(&source_path);
            if !src.exists() {
                bail!("Source path '{}' does not exist on host", source_path);
            }
            let abs_src = std::fs::canonicalize(&src)
                .unwrap_or(src)
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .to_string();

            let (is_running, instance_dir, target, tag) = {
                let mut store = ctx.store.lock().await;
                if !store.data.instances.contains_key(&instance) {
                    bail!("No such instance: '{}'", instance);
                }

                store.add_mount(
                    &instance,
                    abs_src.clone(),
                    target_path.clone(),
                    uid_map,
                    gid_map,
                    mount_type,
                )?;
                let rec = &store.data.instances[&instance];
                let mount_idx = rec.details.mounts.len().saturating_sub(1);
                (
                    rec.details.state == InstanceState::Running,
                    rec.instance_dir.clone(),
                    ssh_target(rec),
                    format!("ec2ps_mount_{}", mount_idx),
                )
            };

            if is_running {
                ctx.ssh
                    .sync_mount(&instance_dir, &target, &abs_src, &target_path, Some(&tag))
                    .await?;
            }
            Ok(RpcResponse::OkMessage("Mounted".to_string()))
        }

        RpcRequest::Umount {
            instance,
            target_path,
        } => {
            let (is_running, instance_dir, ssh, targets_to_clean) = {
                let store = ctx.store.lock().await;
                let rec = store
                    .data
                    .instances
                    .get(&instance)
                    .with_context(|| format!("No such instance: '{}'", instance))?;
                let is_running = rec.details.state == InstanceState::Running;
                let targets = match &target_path {
                    Some(p) => vec![p.clone()],
                    None => rec.details.mounts.keys().cloned().collect(),
                };
                (
                    is_running,
                    rec.instance_dir.clone(),
                    ssh_target(rec),
                    targets,
                )
            };

            if is_running {
                for target in targets_to_clean {
                    let unmount_cmd = vec![
                        // If the target is an active mountpoint, unmount it cleanly
                        format!(
                            "if mountpoint -q '{0}' 2>/dev/null; then sudo umount -f '{0}' 2>/dev/null || sudo umount -l '{0}' 2>/dev/null || true; fi",
                            target
                        ),
                        // Only remove the mountpoint directory if it is completely empty; do not delete any files
                        format!("sudo rmdir '{0}' 2>/dev/null || true", target),
                    ];
                    let _ = ctx
                        .ssh
                        .exec_command(&instance, &instance_dir, &ssh, &unmount_cmd, None)
                        .await;
                }
            }

            let mut store = ctx.store.lock().await;
            store.remove_mount(&instance, target_path.as_deref())?;
            Ok(RpcResponse::OkMessage("Unmounted".to_string()))
        }

        RpcRequest::Transfer {
            sources,
            destination,
            recursive,
            parents,
        } => {
            let dst_endpoint = parse_endpoint(&destination);

            for src in &sources {
                let src_endpoint = parse_endpoint(src);

                match (src_endpoint, dst_endpoint) {
                    (Some((src_inst, src_path)), Some((dst_inst, dst_path))) => {
                        // Instance-to-Instance transfer via temporary host staging
                        let (src_dir, src_target, dst_dir, dst_target) = {
                            let store = ctx.store.lock().await;
                            let s_rec = store.data.instances.get(src_inst).with_context(|| {
                                format!("Source instance '{}' does not exist", src_inst)
                            })?;
                            let d_rec = store.data.instances.get(dst_inst).with_context(|| {
                                format!("Destination instance '{}' does not exist", dst_inst)
                            })?;
                            (
                                s_rec.instance_dir.clone(),
                                ssh_target(s_rec),
                                d_rec.instance_dir.clone(),
                                ssh_target(d_rec),
                            )
                        };

                        let tmp_dir = std::env::temp_dir().join(format!(
                            "ec2ps_xfer_{}",
                            std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap()
                                .as_nanos()
                        ));
                        std::fs::create_dir_all(&tmp_dir)?;

                        let file_name = std::path::Path::new(src_path)
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("transfer.tmp");
                        let host_tmp_file = tmp_dir.join(file_name);

                        // 1. Transfer from source guest to host staging
                        let src_spec = format!("{}:{}", src_inst, src_path);
                        ctx.ssh
                            .transfer_path(
                                &src_dir,
                                &src_target,
                                &src_spec,
                                &host_tmp_file.to_string_lossy(),
                                recursive,
                                parents,
                            )
                            .await?;

                        // 2. Transfer from host staging to destination guest
                        let dst_spec = format!("{}:{}", dst_inst, dst_path);
                        let res = ctx
                            .ssh
                            .transfer_path(
                                &dst_dir,
                                &dst_target,
                                &host_tmp_file.to_string_lossy(),
                                &dst_spec,
                                recursive,
                                parents,
                            )
                            .await;

                        let _ = std::fs::remove_dir_all(&tmp_dir);
                        res?;
                    }
                    (Some((src_inst, _)), None) => {
                        // Guest-to-Host transfer
                        let (dir, target) = {
                            let store = ctx.store.lock().await;
                            let rec = store.data.instances.get(src_inst).with_context(|| {
                                format!("Source instance '{}' does not exist", src_inst)
                            })?;
                            (rec.instance_dir.clone(), ssh_target(rec))
                        };
                        ctx.ssh
                            .transfer_path(&dir, &target, src, &destination, recursive, parents)
                            .await?;
                    }
                    (None, Some((dst_inst, _))) => {
                        // Host-to-Guest transfer
                        let (dir, target) = {
                            let store = ctx.store.lock().await;
                            let rec = store.data.instances.get(dst_inst).with_context(|| {
                                format!("Destination instance '{}' does not exist", dst_inst)
                            })?;
                            (rec.instance_dir.clone(), ssh_target(rec))
                        };
                        ctx.ssh
                            .transfer_path(&dir, &target, src, &destination, recursive, parents)
                            .await?;
                    }
                    (None, None) => {
                        bail!("Transfer requires at least one instance path in the form <instance>:<path>");
                    }
                }
            }
            Ok(RpcResponse::OkMessage("Transfer completed".to_string()))
        }

        RpcRequest::Snapshot {
            instance,
            snapshot_name,
            comment,
        } => {
            let mut store = ctx.store.lock().await;
            let rec = store
                .data
                .instances
                .get(&instance)
                .cloned()
                .with_context(|| format!("No such instance: '{}'", instance))?;
            let driver = ctx.driver_for(&rec)?;
            let snap = store.create_snapshot(&instance, snapshot_name, comment)?;
            let taken = if rec.details.state == InstanceState::Running {
                driver.take_live_snapshot(&rec, &snap.name).await
            } else {
                driver.take_disk_snapshot(&rec, &snap.name).await
            };
            if let Err(e) = taken {
                // Keep the snapshot list in step with what the hypervisor actually holds.
                if let Some(r) = store.data.instances.get_mut(&instance) {
                    r.details.snapshots.retain(|s| s.name != snap.name);
                }
                store.save()?;
                return Err(e);
            }
            Ok(RpcResponse::SnapshotCreated(snap))
        }

        RpcRequest::Restore {
            instance,
            snapshot_name,
            destructive,
        } => {
            let mut rec = {
                let store = ctx.store.lock().await;
                store
                    .data
                    .instances
                    .get(&instance)
                    .cloned()
                    .with_context(|| format!("No such instance: '{}'", instance))?
            };
            let driver = ctx.driver_for(&rec)?;
            let snap = {
                let mut store = ctx.store.lock().await;
                store.restore_snapshot(&instance, &snapshot_name, destructive)?
            };

            if rec.details.state == InstanceState::Running {
                let live_res = driver.restore_live_snapshot(&rec, &snap.name).await;
                if let Err(e) = live_res {
                    tracing::info!(
                        "Live restore unavailable ({:?}); cleanly restarting instance to apply disk snapshot...",
                        e
                    );
                    driver.stop_vm(&rec, true).await?;
                    driver.restore_disk_snapshot(&rec, &snap.name).await?;
                    boot_and_wait(ctx, driver.as_ref(), &mut rec, false, 60).await?;
                } else {
                    // The guest may come back with a different address.
                    let _ = refresh_ssh_endpoint(
                        driver.as_ref(),
                        &mut rec,
                        std::time::Duration::from_secs(30),
                    )
                    .await;
                }
                let mut store = ctx.store.lock().await;
                if let Some(r) = store.data.instances.get_mut(&instance) {
                    r.pid = rec.pid;
                    r.details.ssh_host = rec.details.ssh_host.clone();
                    r.details.ssh_port = rec.details.ssh_port;
                    r.details.ipv4 = rec.details.ipv4.clone();
                    r.details.state = InstanceState::Running;
                }
                store.save()?;
            } else {
                driver.restore_disk_snapshot(&rec, &snap.name).await?;
            }
            Ok(RpcResponse::SnapshotCreated(snap))
        }

        RpcRequest::Clone {
            source_name,
            destination_name,
        } => {
            let mut store = ctx.store.lock().await;
            let src_rec = store
                .data
                .instances
                .get(&source_name)
                .cloned()
                .with_context(|| format!("Source instance '{}' does not exist", source_name))?;

            if src_rec.details.state != InstanceState::Stopped {
                bail!(
                    "Source instance '{}' must be Stopped before cloning (currently {}).",
                    source_name,
                    src_rec.details.state
                );
            }

            let dst_name = destination_name
                .unwrap_or_else(|| format!("{}-clone{}", source_name, store.data.instances.len()));
            if store.data.instances.contains_key(&dst_name) {
                bail!("Destination instance '{}' already exists", dst_name);
            }

            let driver = ctx.driver_for(&src_rec)?;
            let dst_dir = ctx.data_dir.join("instances").join(&dst_name);
            std::fs::create_dir_all(&dst_dir)?;
            let dst_disk = dst_dir.join(driver.disk_file_name());
            if let Err(e) = driver.clone_disk(&src_rec, &dst_disk).await {
                let _ = std::fs::remove_dir_all(&dst_dir);
                return Err(e);
            }

            let mac = store.allocate_mac();
            let mut dst_rec = src_rec.clone();
            if driver.uses_port_forwarding() {
                let (ssh_port, qmp_port) = store.allocate_ports()?;
                dst_rec.details.ipv4 = vec![store.allocate_guest_ip()];
                dst_rec.details.ssh_host = LOOPBACK.to_string();
                dst_rec.details.ssh_port = ssh_port;
                dst_rec.qmp_port = qmp_port;
            } else {
                dst_rec.details.ipv4 = Vec::new();
                dst_rec.details.ssh_host = String::new();
                dst_rec.details.ssh_port = 22;
                dst_rec.qmp_port = 0;
            }
            dst_rec.details.name = dst_name.clone();
            dst_rec.details.state = InstanceState::Stopped;
            dst_rec.pid = None;
            dst_rec.details.snapshots.clear();
            dst_rec.details.created_at = Utc::now();
            dst_rec.instance_dir = dst_dir.clone();
            dst_rec.disk_path = dst_disk;
            dst_rec.seed_iso_path = dst_dir.join("seed.iso");
            dst_rec.mac_address = mac;

            // Regenerate cloud-init seed.iso with new instance-id and hostname to prevent cloud-init conflict
            let pub_key = ctx.ssh.public_key_string()?;
            generate_al2023_seed_iso(
                &dst_rec.seed_iso_path,
                &CloudInitConfig {
                    instance_id: &format!("i-al2023-{}", dst_name),
                    hostname: &dst_name,
                    default_user: &dst_rec.details.ssh_user,
                    ssh_public_key: &pub_key,
                    user_data_yaml: dst_rec.cloud_init_yaml.as_deref(),
                    trace: dst_rec.trace,
                },
            )?;

            let details = dst_rec.details.clone();
            store.data.instances.insert(dst_name, dst_rec);
            store.save()?;
            Ok(RpcResponse::Launched(details))
        }

        RpcRequest::Get { key, keys_only } => {
            let store = ctx.store.lock().await;
            let all_settings = store.get_all_settings();

            if keys_only {
                let mut only_keys = BTreeMap::new();
                for k in all_settings.keys() {
                    if !k.starts_with("local._") {
                        only_keys.insert(k.clone(), String::new());
                    }
                }
                return Ok(RpcResponse::SettingsMap(only_keys));
            }

            if let Some(k) = key {
                if let Some(val) = all_settings.get(&k) {
                    let mut single = BTreeMap::new();
                    single.insert(k, val.clone());
                    return Ok(RpcResponse::SettingsMap(single));
                }
                // Prefix match (e.g., `ec2pass get local`)
                let prefix = format!("{}.", k);
                let matched: BTreeMap<String, String> = all_settings
                    .into_iter()
                    .filter(|(key_name, _)| {
                        key_name.starts_with(&prefix) && !key_name.starts_with("local._")
                    })
                    .collect();
                if matched.is_empty() {
                    bail!("Unrecognized settings key: '{}'", k);
                }
                return Ok(RpcResponse::SettingsMap(matched));
            }

            let filtered: BTreeMap<String, String> = all_settings
                .into_iter()
                .filter(|(k, _)| !k.starts_with("local._"))
                .collect();
            Ok(RpcResponse::SettingsMap(filtered))
        }

        RpcRequest::Set { key, value } => {
            let parts: Vec<&str> = key.split('.').collect();
            if parts.len() == 3 && parts[0] == "local" && parts[2] == "disk" {
                let inst_name = parts[1];
                let (disk_path, state, current_bytes, driver) = {
                    let store = ctx.store.lock().await;
                    let rec = store
                        .data
                        .instances
                        .get(inst_name)
                        .with_context(|| format!("No such instance: '{}'", inst_name))?;
                    (
                        rec.disk_path.clone(),
                        rec.details.state,
                        rec.details.disk_total_bytes,
                        ctx.driver_for(rec)?,
                    )
                };

                if state != InstanceState::Stopped {
                    bail!(
                        "Cannot resize instance '{}' while it is {}. Please stop the instance first.",
                        inst_name,
                        state
                    );
                }

                let new_bytes =
                    ec2ps_protocol::parse_byte_size(&value).context("Invalid disk size format")?;
                if new_bytes < current_bytes {
                    bail!(
                        "Disk size can only be increased (current: {}, requested: {})",
                        ec2ps_protocol::format_bytes(current_bytes),
                        ec2ps_protocol::format_bytes(new_bytes)
                    );
                }

                driver.resize_disk(&disk_path, new_bytes).await?;
            }

            let mut store = ctx.store.lock().await;
            store.set_setting(&key, &value)?;
            Ok(RpcResponse::OkMessage(format!("{}={}", key, value)))
        }

        RpcRequest::Alias {
            instance,
            command,
            alias_name,
            working_directory,
        } => {
            let mut store = ctx.store.lock().await;
            if !store.data.instances.contains_key(&instance) {
                bail!("Instance '{}' does not exist", instance);
            }
            let name = alias_name.unwrap_or_else(|| command.clone());
            store.data.aliases.insert(
                name.clone(),
                CommandAlias {
                    alias_name: name,
                    instance,
                    command,
                    working_directory,
                },
            );
            store.save()?;
            Ok(RpcResponse::OkMessage("Alias created".to_string()))
        }

        RpcRequest::Unalias { alias_names, all } => {
            let mut store = ctx.store.lock().await;
            if all {
                store.data.aliases.clear();
            } else {
                for a in alias_names {
                    if store.data.aliases.remove(&a).is_none() {
                        bail!("Alias '{}' does not exist", a);
                    }
                }
            }
            store.save()?;
            Ok(RpcResponse::OkMessage("Alias removed".to_string()))
        }

        RpcRequest::Aliases => {
            let store = ctx.store.lock().await;
            let list: Vec<CommandAlias> = store.data.aliases.values().cloned().collect();
            Ok(RpcResponse::AliasList(list))
        }

        RpcRequest::Networks => {
            let driver = {
                let name = ctx.store.lock().await.active_driver_name();
                ctx.driver(&name)?
            };
            let nets = if driver.driver_name() == "hyperv" {
                detect_hyperv_switches().await
            } else {
                detect_host_networks(driver.uses_port_forwarding()).await
            };
            Ok(RpcResponse::NetworkList(nets))
        }
    }
}

/// Removes a purged instance from its hypervisor, then deletes its files.
async fn purge_instance(ctx: &DaemonContext, rec: &InstanceRecord) {
    if let Ok(driver) = ctx.driver_for(rec) {
        if let Err(e) = driver.delete_vm(rec).await {
            tracing::warn!("Could not remove VM for '{}': {:#}", rec.details.name, e);
        }
    }
    let _ = std::fs::remove_dir_all(&rec.instance_dir);
}

/// Hyper-V virtual switches: the networks a Hyper-V instance can join (`launch --network`).
async fn detect_hyperv_switches() -> Vec<NetworkInterfaceInfo> {
    let ps_cmd = "Get-VMSwitch | ForEach-Object { \"$($_.Name)|$($_.SwitchType)|$($_.NetAdapterInterfaceDescription)\" }";
    let Ok(output) = tokio::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", ps_cmd])
        .output()
        .await
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.trim().splitn(3, '|');
            let name = parts.next()?.trim();
            if name.is_empty() {
                return None;
            }
            let switch_type = parts.next().unwrap_or("").trim().to_lowercase();
            let adapter = parts.next().unwrap_or("").trim();
            let description = if adapter.is_empty() {
                format!("Hyper-V {} switch", switch_type)
            } else {
                format!("Hyper-V {} switch on {}", switch_type, adapter)
            };
            Some(NetworkInterfaceInfo {
                name: name.to_string(),
                net_type: switch_type,
                description,
            })
        })
        .collect()
}

async fn collect_instance_metrics(
    ssh: &ec2ps_core::ssh::SshManager,
    rec: &mut ec2ps_core::state::InstanceRecord,
) {
    if let Ok(meta) = std::fs::metadata(&rec.disk_path) {
        rec.details.disk_usage_bytes = meta.len();
    }

    if rec.details.state != InstanceState::Running {
        rec.details.load = vec![0.0, 0.0, 0.0];
        rec.details.memory_usage_bytes = 0;
        return;
    }

    let probe_cmd = vec![
        "sh".to_string(),
        "-c".to_string(),
        "cat /proc/loadavg 2>/dev/null; awk '/MemTotal/{t=$2} /MemAvailable/{a=$2} END{print (t-a)*1024}' /proc/meminfo 2>/dev/null; hostname -I 2>/dev/null".to_string(),
    ];

    if let Ok(Ok((stdout, _stderr, code))) = tokio::time::timeout(
        timeouts::GUEST_METRICS_EXEC,
        ssh.exec_command(
            &rec.details.name,
            &rec.instance_dir,
            &ssh_target(rec),
            &probe_cmd,
            None,
        ),
    )
    .await
    {
        if code == 0 {
            let lines: Vec<&str> = stdout.lines().collect();
            if let Some(load_line) = lines.first() {
                let load_tokens: Vec<f64> = load_line
                    .split_whitespace()
                    .take(3)
                    .filter_map(|s| s.parse::<f64>().ok())
                    .collect();
                if load_tokens.len() == 3 {
                    rec.details.load = load_tokens;
                }
            }
            if let Some(mem_line) = lines.get(1) {
                if let Ok(mem_bytes) = mem_line.trim().parse::<u64>() {
                    rec.details.memory_usage_bytes = mem_bytes;
                }
            }
            if let Some(ip_line) = lines.get(2) {
                let ips: Vec<String> = ip_line
                    .split_whitespace()
                    .filter(|ip| !ip.starts_with("127."))
                    .map(|s| s.to_string())
                    .collect();
                if !ips.is_empty() {
                    rec.details.ipv4 = ips;
                }
            }
        }
    }
}

async fn detect_host_networks(include_user_nat: bool) -> Vec<NetworkInterfaceInfo> {
    let mut networks = Vec::new();

    #[cfg(windows)]
    {
        let ps_cmd = r#"[System.Net.NetworkInformation.NetworkInterface]::GetAllNetworkInterfaces() | ForEach-Object { "$($_.Name)|$($_.NetworkInterfaceType)|$($_.Description)" }"#;
        if let Ok(output) = tokio::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", ps_cmd])
            .output()
            .await
        {
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                for line in stdout.lines() {
                    let line = line.trim();
                    if line.is_empty() {
                        continue;
                    }
                    let parts: Vec<&str> = line.split('|').collect();
                    if parts.len() >= 3 {
                        let name = parts[0].trim();
                        let raw_type = parts[1].trim();
                        let desc = parts[2].trim();

                        if raw_type == "24" || name.contains("Loopback") {
                            continue;
                        }

                        let net_type = match raw_type {
                            "6" => "ethernet",
                            "71" => "wireless",
                            "23" => "ppp",
                            "53" => "tunnel",
                            _ => "virtual",
                        };

                        networks.push(NetworkInterfaceInfo {
                            name: name.to_string(),
                            net_type: net_type.to_string(),
                            description: desc.to_string(),
                        });
                    }
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        if let Ok(output) = std::process::Command::new("ifconfig").arg("-l").output() {
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                for ifname in stdout.split_whitespace() {
                    if ifname.starts_with("lo")
                        || ifname.starts_with("gif")
                        || ifname.starts_with("stf")
                        || ifname.starts_with("awdl")
                        || ifname.starts_with("llw")
                        || ifname.starts_with("ap")
                    {
                        continue;
                    }
                    let net_type = if ifname.starts_with("bridge") {
                        "bridge"
                    } else if ifname.starts_with("utun") {
                        "tunnel"
                    } else {
                        "ethernet"
                    };
                    networks.push(NetworkInterfaceInfo {
                        name: ifname.to_string(),
                        net_type: net_type.to_string(),
                        description: format!("Host Network Interface {}", ifname),
                    });
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(entries) = std::fs::read_dir("/sys/class/net") {
            for entry in entries.flatten() {
                let ifname = entry.file_name().to_string_lossy().to_string();
                if ifname == "lo" {
                    continue;
                }

                let if_path = entry.path();
                let is_wireless =
                    if_path.join("wireless").exists() || if_path.join("phy80211").exists();
                let is_bridge = if_path.join("bridge").exists();

                let net_type = if is_wireless {
                    "wireless"
                } else if is_bridge {
                    "bridge"
                } else {
                    "ethernet"
                };

                networks.push(NetworkInterfaceInfo {
                    name: ifname.clone(),
                    net_type: net_type.to_string(),
                    description: format!("Host Network Interface {}", ifname),
                });
            }
        }
    }

    // Include the user-mode NAT network of port-forwarding drivers (QEMU)
    if include_user_nat {
        networks.push(NetworkInterfaceInfo {
            name: "user-nat".to_string(),
            net_type: "user-nat".to_string(),
            description:
                "ec2pass User-mode NAT Virtual Network (10.0.2.0/24 with SSH port-forwarding)"
                    .to_string(),
        });
    }

    networks
}

fn resolve_target_names(
    store: &StateStore,
    names: &[String],
    all: bool,
    default_primary: &str,
) -> Result<Vec<String>> {
    if all {
        return Ok(store.data.instances.keys().cloned().collect());
    }
    if names.is_empty() {
        let primary = store
            .data
            .settings
            .get("client.primary-name")
            .map(|s| s.as_str())
            .unwrap_or(default_primary);
        return Ok(vec![primary.to_string()]);
    }
    Ok(names.to_vec())
}

fn parse_endpoint(spec: &str) -> Option<(&str, &str)> {
    if let Some((inst, path)) = spec.split_once(':') {
        if inst.len() == 1 && inst.chars().next().unwrap().is_ascii_alphabetic() {
            return None;
        }
        if !inst.contains('/') && !inst.contains('\\') && !inst.is_empty() {
            return Some((inst, path));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_endpoint() {
        assert_eq!(
            parse_endpoint("inst1:/var/log"),
            Some(("inst1", "/var/log"))
        );
        assert_eq!(
            parse_endpoint("my-vm:test.txt"),
            Some(("my-vm", "test.txt"))
        );
        assert_eq!(parse_endpoint("C:\\Users\\user\\file.txt"), None);
        assert_eq!(parse_endpoint("d:/data/file.txt"), None);
        assert_eq!(parse_endpoint("/local/path/to/file"), None);
        assert_eq!(parse_endpoint("relative/path/to/file"), None);
    }

    #[tokio::test]
    async fn test_detect_host_networks_has_interfaces() {
        let nets = detect_host_networks(true).await;
        assert!(!nets.is_empty());
        assert!(nets.iter().any(|n| n.name == "user-nat"));
        let without_nat = detect_host_networks(false).await;
        assert!(!without_nat.iter().any(|n| n.name == "user-nat"));
    }

    #[test]
    fn test_resolve_target_names_with_custom_primary() {
        let tmp = std::env::temp_dir().join(format!("ec2ps_target_test_{}", rand::random::<u32>()));
        let mut store = StateStore::load_or_create(&tmp).unwrap();

        // Default primary
        let default_targets = resolve_target_names(&store, &[], false, "primary").unwrap();
        assert_eq!(default_targets, vec!["primary".to_string()]);

        // Explicit names override default
        let explicit_targets = resolve_target_names(
            &store,
            &["vm1".to_string(), "vm2".to_string()],
            false,
            "primary",
        )
        .unwrap();
        assert_eq!(explicit_targets, vec!["vm1".to_string(), "vm2".to_string()]);

        // Custom primary setting
        store.set_setting("client.primary-name", "my-node").unwrap();
        let custom_targets = resolve_target_names(&store, &[], false, "primary").unwrap();
        assert_eq!(custom_targets, vec!["my-node".to_string()]);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
