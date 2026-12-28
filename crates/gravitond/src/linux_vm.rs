//! Native Linux ARM64 VM manager backed by `graviton-vmm` (`Virtualization.framework`).
//!
//! Manages persistent UEFI Linux VMs (such as Arch Linux ARM64 + Apple Rosetta)
//! with `virtio-balloon` memory reclamation, `.vzsave` idle hibernation,
//! deterministic NAT MAC / IP discovery, loopback SSH port forwarding, and
//! toggleable headless vs `virtio-gpu` display configuration.

use std::collections::HashMap;
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use graviton_proto::{LinuxVmInfo, LinuxVmState};
use graviton_vmm::apple::{AppleHypervisor, AppleVm};
use graviton_vmm::{BootMode, DiskBus, DisplayConfig, NetworkMode, SharedDirectory, VmConfig, VmHandle, VmIdentity, VmState};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const DEFAULT_VM_NAME: &str = "arch";
const DEFAULT_CPUS: u32 = 4;
const DEFAULT_MEMORY_MIB: u64 = 2048;
const DEFAULT_BALLOON_IDLE_MIB: u64 = 1024;
const DEFAULT_IDLE_SUSPEND_SECS: u64 = 600;
const BALLOON_IDLE_GRACE_SECS: u64 = 60;
const DEFAULT_SSH_PORT: u16 = 2222;
const DEFAULT_NAT_MAC: &str = "02:47:72:aa:00:01";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxDisplayConfig {
    pub width_px: u32,
    pub height_px: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxShareConfig {
    pub host_path: PathBuf,
    pub tag: String,
    #[serde(default)]
    pub read_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxVmConfig {
    pub name: String,
    pub disk_path: PathBuf,
    pub nvram_path: PathBuf,
    pub state_path: PathBuf,
    pub console_log: PathBuf,
    #[serde(default = "default_cpus")]
    pub cpus: u32,
    #[serde(default = "default_memory_mib")]
    pub memory_mib: u64,
    #[serde(default = "default_balloon_idle_mib")]
    pub balloon_idle_mib: u64,
    #[serde(default = "default_true")]
    pub rosetta: bool,
    #[serde(default)]
    pub display: Option<LinuxDisplayConfig>,
    #[serde(default = "default_ssh_user")]
    pub ssh_user: String,
    #[serde(default = "default_ssh_port")]
    pub ssh_forward_port: Option<u16>,
    #[serde(default = "default_nat_mac")]
    pub nat_mac: String,
    #[serde(default)]
    pub machine_id_b64: String,
    #[serde(default)]
    pub shares: Vec<LinuxShareConfig>,
    #[serde(default = "default_idle_suspend_secs")]
    pub idle_suspend_secs: u64,
}

fn default_cpus() -> u32 { DEFAULT_CPUS }
fn default_memory_mib() -> u64 { DEFAULT_MEMORY_MIB }
fn default_balloon_idle_mib() -> u64 { DEFAULT_BALLOON_IDLE_MIB }
fn default_true() -> bool { true }
fn default_ssh_user() -> String { std::env::var("USER").ok().filter(|u| !u.trim().is_empty()).unwrap_or_else(|| "arch".into()) }
fn default_ssh_port() -> Option<u16> { Some(DEFAULT_SSH_PORT) }
fn default_nat_mac() -> String { DEFAULT_NAT_MAC.into() }
fn default_idle_suspend_secs() -> u64 { DEFAULT_IDLE_SUSPEND_SECS }

impl LinuxVmConfig {
    pub fn default_arch(base_dir: &Path) -> Self {
        let dir = base_dir.join("linux-vms").join(DEFAULT_VM_NAME);
        Self {
            name: DEFAULT_VM_NAME.into(),
            disk_path: dir.join("disk.raw"),
            nvram_path: dir.join("efi-vars.fd"),
            state_path: dir.join("state.vzsave"),
            console_log: dir.join("console.log"),
            cpus: DEFAULT_CPUS,
            memory_mib: DEFAULT_MEMORY_MIB,
            balloon_idle_mib: DEFAULT_BALLOON_IDLE_MIB,
            rosetta: true,
            display: None,
            ssh_user: default_ssh_user(),
            ssh_forward_port: Some(DEFAULT_SSH_PORT),
            nat_mac: DEFAULT_NAT_MAC.into(),
            machine_id_b64: String::new(),
            shares: Vec::new(),
            idle_suspend_secs: DEFAULT_IDLE_SUSPEND_SECS,
        }
    }

    pub fn fingerprint(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.name.as_bytes());
        h.update(self.cpus.to_le_bytes());
        h.update(self.memory_mib.to_le_bytes());
        h.update([u8::from(self.rosetta)]);
        if let Some(d) = &self.display {
            h.update([1u8]);
            h.update(d.width_px.to_le_bytes());
            h.update(d.height_px.to_le_bytes());
        } else {
            h.update([0u8]);
        }
        h.update(self.nat_mac.as_bytes());
        h.update(self.machine_id_b64.as_bytes());
        h.update(self.disk_path.to_string_lossy().as_bytes());
        for s in &self.shares {
            h.update(s.tag.as_bytes());
            h.update(s.host_path.to_string_lossy().as_bytes());
            h.update([u8::from(s.read_only)]);
        }
        hex_encode(&h.finalize())
    }

    fn fingerprint_path(&self) -> PathBuf {
        let mut name = self.state_path.file_name().unwrap_or_default().to_os_string();
        name.push(".sha256");
        self.state_path.with_file_name(name)
    }

    pub fn has_valid_saved_state(&self) -> bool {
        if !self.state_path.is_file() {
            return false;
        }
        std::fs::read_to_string(self.fingerprint_path())
            .map(|saved| saved.trim() == self.fingerprint())
            .unwrap_or(false)
    }

    fn clear_saved_state(&self) {
        let _ = std::fs::remove_file(&self.state_path);
        let _ = std::fs::remove_file(self.fingerprint_path());
    }

    fn to_vmm_config(&self, machine_id: Vec<u8>) -> VmConfig {
        let mut cfg = VmConfig::efi(self.nvram_path.clone(), self.disk_path.clone());
        cfg.boot_mode = BootMode::Efi { variable_store: self.nvram_path.clone() };
        cfg.cpus = self.cpus;
        cfg.memory_mib = self.memory_mib;
        cfg.rootfs_bus = DiskBus::VirtioBlk;
        cfg.network = NetworkMode::Nat;
        cfg.balloon = true;
        cfg.rosetta = self.rosetta && AppleHypervisor::rosetta_available();
        cfg.console_log = Some(self.console_log.clone());
        cfg.display = self.display.as_ref().map(|d| DisplayConfig { width_px: d.width_px, height_px: d.height_px });
        cfg.identity = Some(VmIdentity { machine_id, nat_mac: Some(self.nat_mac.clone()), switch_mac: None });
        cfg.shares = self
            .shares
            .iter()
            .map(|s| SharedDirectory { host_path: s.host_path.clone(), tag: s.tag.clone(), read_only: s.read_only })
            .collect();
        cfg
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinuxVmStoreConfig {
    #[serde(default = "default_vm_name")]
    pub default_vm: String,
    #[serde(default)]
    pub vms: Vec<LinuxVmConfig>,
}

fn default_vm_name() -> String { DEFAULT_VM_NAME.into() }

struct SshForwarder {
    port: u16,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl SshForwarder {
    fn start(
        port: u16,
        vm_name: String,
        mac: String,
        vm_weak: Weak<AppleVm>,
        cached_ip: Arc<Mutex<Option<String>>>,
        active_conns: Arc<AtomicUsize>,
        last_activity_ms: Arc<AtomicU64>,
    ) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .with_context(|| format!("binding Linux VM SSH forwarder on 127.0.0.1:{port}"))?;
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((client, _)) => {
                        let vm_weak = Weak::clone(&vm_weak);
                        let cached_ip = Arc::clone(&cached_ip);
                        let vm_name = vm_name.clone();
                        let mac = mac.clone();
                        let active = Arc::clone(&active_conns);
                        let activity = Arc::clone(&last_activity_ms);
                        thread::spawn(move || {
                            let _ = client.set_nonblocking(false);
                            let _ = client.set_nodelay(true);
                            if let Some(vm) = vm_weak.upgrade() {
                                if let Ok(fd) = vm.connect(22) {
                                    let mut u_read = File::from(fd);
                                    if let (Ok(mut c_read), Ok(mut u_write)) = (client.try_clone(), u_read.try_clone()) {
                                        active.fetch_add(1, Ordering::SeqCst);
                                        activity.store(now_epoch_ms(), Ordering::Relaxed);
                                        let t = thread::spawn(move || {
                                            let _ = io::copy(&mut c_read, &mut u_write);
                                            unsafe { libc::shutdown(u_write.as_raw_fd(), libc::SHUT_WR); }
                                        });
                                        let mut c_write = client;
                                        let _ = io::copy(&mut u_read, &mut c_write);
                                        let _ = c_write.shutdown(std::net::Shutdown::Write);
                                        let _ = t.join();
                                        activity.store(now_epoch_ms(), Ordering::Relaxed);
                                        active.fetch_sub(1, Ordering::SeqCst);
                                    }
                                    return;
                                }
                            }
                            let ip = cached_ip.lock().unwrap().clone().or_else(|| {
                                let found = discover_ip_for_vm(&mac, &vm_name);
                                if let Some(ref addr) = found {
                                    *cached_ip.lock().unwrap() = Some(addr.clone());
                                }
                                found
                            });
                            let Some(ip) = ip else { return };
                            let Ok(addr) = format!("{ip}:22").parse::<SocketAddr>() else { return };
                            let Ok(upstream) = TcpStream::connect_timeout(&addr, Duration::from_secs(5)) else { return };
                            let _ = upstream.set_nodelay(true);
                            active.fetch_add(1, Ordering::SeqCst);
                            activity.store(now_epoch_ms(), Ordering::Relaxed);
                            if let (Ok(mut c_read), Ok(mut u_write)) = (client.try_clone(), upstream.try_clone()) {
                                let t = thread::spawn(move || {
                                    let _ = io::copy(&mut c_read, &mut u_write);
                                    let _ = u_write.shutdown(std::net::Shutdown::Write);
                                });
                                let mut u_read = upstream;
                                let mut c_write = client;
                                let _ = io::copy(&mut u_read, &mut c_write);
                                let _ = c_write.shutdown(std::net::Shutdown::Write);
                                let _ = t.join();
                            }
                            activity.store(now_epoch_ms(), Ordering::Relaxed);
                            active.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(80)),
                    Err(_) => break,
                }
            }
        });
        Ok(Self { port, stop, handle: Some(handle) })
    }
}

impl Drop for SshForwarder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct RunningLinuxVm {
    vm: Arc<AppleVm>,
    config: LinuxVmConfig,
    saveable: bool,
    started_at: Instant,
    ip: Arc<Mutex<Option<String>>>,
    active_ssh_conns: Arc<AtomicUsize>,
    last_activity_ms: Arc<AtomicU64>,
    balloon_shrunk: bool,
    forwarder: Option<SshForwarder>,
}

struct TransitionGuard<'a> {
    map: &'a Mutex<HashMap<String, LinuxVmState>>,
    name: String,
}

impl Drop for TransitionGuard<'_> {
    fn drop(&mut self) {
        self.map.lock().unwrap().remove(&self.name);
    }
}

pub struct LinuxVmManager {
    config_path: PathBuf,
    running: Mutex<HashMap<String, RunningLinuxVm>>,
    transitioning: Mutex<HashMap<String, LinuxVmState>>,
    last_errors: Mutex<HashMap<String, String>>,
}

impl LinuxVmManager {
    pub fn open(config_path: PathBuf) -> Self {
        Self {
            config_path,
            running: Mutex::new(HashMap::new()),
            transitioning: Mutex::new(HashMap::new()),
            last_errors: Mutex::new(HashMap::new()),
        }
    }

    fn base_dir(&self) -> PathBuf {
        self.config_path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn load_store(&self) -> LinuxVmStoreConfig {
        if let Ok(raw) = std::fs::read_to_string(&self.config_path) {
            if let Ok(store) = serde_json::from_str::<LinuxVmStoreConfig>(&raw) {
                if !store.vms.is_empty() {
                    return store;
                }
            }
        }
        let default_arch = LinuxVmConfig::default_arch(&self.base_dir());
        LinuxVmStoreConfig { default_vm: default_arch.name.clone(), vms: vec![default_arch] }
    }

    fn save_store(&self, store: &LinuxVmStoreConfig) -> Result<()> {
        if let Some(parent) = self.config_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = self.config_path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(store)?)?;
        std::fs::rename(&tmp, &self.config_path)?;
        Ok(())
    }

    fn resolve_config(&self, name: Option<&str>) -> Result<LinuxVmConfig> {
        let store = self.load_store();
        let target = name.filter(|n| !n.trim().is_empty()).unwrap_or(&store.default_vm);
        store
            .vms
            .into_iter()
            .find(|v| v.name == target)
            .ok_or_else(|| anyhow!("unknown Linux VM `{target}` (configure it in {})", self.config_path.display()))
    }

    fn begin_transition(&self, name: &str, state: LinuxVmState) -> Result<TransitionGuard<'_>> {
        let mut t = self.transitioning.lock().unwrap();
        if let Some(cur) = t.get(name) {
            bail!("Linux VM `{name}` is already {cur:?}");
        }
        t.insert(name.to_string(), state);
        Ok(TransitionGuard { map: &self.transitioning, name: name.to_string() })
    }

    fn info_for(&self, cfg: &LinuxVmConfig) -> LinuxVmInfo {
        let transition = self.transitioning.lock().unwrap().get(&cfg.name).copied();
        let last_error = self.last_errors.lock().unwrap().get(&cfg.name).cloned();
        let mut guard = self.running.lock().unwrap();
        if let Some(run) = guard.get(&cfg.name) {
            if matches!(run.vm.state(), VmState::Stopped | VmState::Error) {
                guard.remove(&cfg.name);
            }
        }
        let (state, balloon_target_mib, ip, ssh_port, uptime_secs) = if let Some(run) = guard.get(&cfg.name) {
            let mut cur_ip = run.ip.lock().unwrap().clone();
            if cur_ip.is_none() {
                if let Some(found) = discover_ip_for_vm(&run.config.nat_mac, &run.config.name) {
                    *run.ip.lock().unwrap() = Some(found.clone());
                    cur_ip = Some(found);
                }
            }
            let b_mib = run.vm.balloon_target_bytes().map(|b| b >> 20);
            let fwd_port = run.forwarder.as_ref().map(|f| f.port);
            (
                transition.unwrap_or(LinuxVmState::Running),
                b_mib,
                cur_ip,
                fwd_port,
                Some(run.started_at.elapsed().as_secs()),
            )
        } else {
            let st = transition.unwrap_or_else(|| {
                if cfg.has_valid_saved_state() { LinuxVmState::Suspended } else { LinuxVmState::Stopped }
            });
            (st, None, None, None, None)
        };
        let display = cfg.display.as_ref().map(|d| format!("{}x{}", d.width_px, d.height_px));
        LinuxVmInfo {
            name: cfg.name.clone(),
            state,
            backend: "virtualization.framework".into(),
            cpus: cfg.cpus,
            memory_mib: cfg.memory_mib,
            balloon_target_mib,
            rosetta: cfg.rosetta && AppleHypervisor::rosetta_available(),
            display,
            ip,
            ssh_user: cfg.ssh_user.clone(),
            ssh_port,
            mac_address: cfg.nat_mac.clone(),
            disk_path: cfg.disk_path.display().to_string(),
            has_saved_state: cfg.has_valid_saved_state(),
            idle_suspend_secs: cfg.idle_suspend_secs,
            uptime_secs,
            error: last_error,
        }
    }

    pub fn list(&self) -> Vec<LinuxVmInfo> {
        self.load_store().vms.iter().map(|cfg| self.info_for(cfg)).collect()
    }

    pub fn status(&self, name: Option<&str>) -> Result<LinuxVmInfo> {
        let cfg = self.resolve_config(name)?;
        Ok(self.info_for(&cfg))
    }

    pub fn configured_memory_mib(&self, name: Option<&str>) -> u64 {
        self.resolve_config(name).map(|c| c.memory_mib).unwrap_or(DEFAULT_MEMORY_MIB)
    }

    pub fn running_memory_mib(&self, exclude: Option<&str>) -> u64 {
        let guard = self.running.lock().unwrap();
        guard
            .iter()
            .filter(|(k, run)| exclude != Some(k.as_str()) && !matches!(run.vm.state(), VmState::Stopped | VmState::Error))
            .map(|(_, run)| run.vm.balloon_target_bytes().map(|b| b >> 20).unwrap_or(run.config.memory_mib))
            .sum()
    }

    fn ensure_machine_id(&self, name: &str) -> Result<(LinuxVmConfig, Vec<u8>)> {
        let mut store = self.load_store();
        let entry = store
            .vms
            .iter_mut()
            .find(|v| v.name == name)
            .ok_or_else(|| anyhow!("unknown Linux VM `{name}`"))?;
        if !entry.machine_id_b64.trim().is_empty() {
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(entry.machine_id_b64.trim()) {
                if !bytes.is_empty() {
                    return Ok((entry.clone(), bytes));
                }
            }
        }
        let id = AppleHypervisor::new_machine_id();
        entry.machine_id_b64 = base64::engine::general_purpose::STANDARD.encode(&id);
        let cfg = entry.clone();
        self.save_store(&store)?;
        Ok((cfg, id))
    }

    pub fn start(&self, name: Option<&str>) -> Result<LinuxVmInfo> {
        let initial_cfg = self.resolve_config(name)?;
        let vm_name = initial_cfg.name.clone();
        {
            let mut guard = self.running.lock().unwrap();
            if let Some(run) = guard.get_mut(&vm_name) {
                if !matches!(run.vm.state(), VmState::Stopped | VmState::Error) {
                    run.last_activity_ms.store(now_epoch_ms(), Ordering::Relaxed);
                    if run.balloon_shrunk {
                        run.vm.set_balloon_target_bytes(run.config.memory_mib * 1024 * 1024);
                        run.balloon_shrunk = false;
                    }
                    drop(guard);
                    return Ok(self.info_for(&initial_cfg));
                }
                guard.remove(&vm_name);
            }
        }

        let _guard = self.begin_transition(&vm_name, LinuxVmState::Starting)?;
        self.last_errors.lock().unwrap().remove(&vm_name);

        let (cfg, machine_id) = self.ensure_machine_id(&vm_name)?;
        if !cfg.disk_path.is_file() {
            bail!("Linux VM `{}` disk image not found at {}", cfg.name, cfg.disk_path.display());
        }
        if let Some(parent) = cfg.console_log.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Some(parent) = cfg.nvram_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let vmm_cfg = cfg.to_vmm_config(machine_id);
        let hv = AppleHypervisor;
        let mut restored = false;
        let mut saveable = true;

        let vm = if cfg.has_valid_saved_state() {
            match hv.restore_vm(&vmm_cfg, &cfg.state_path) {
                Ok(vm) => {
                    restored = true;
                    cfg.clear_saved_state();
                    vm
                }
                Err(err) => {
                    eprintln!("linux_vm({}): restore failed ({err}); cold-booting", cfg.name);
                    cfg.clear_saved_state();
                    match hv.boot_vm_saveable(&vmm_cfg) {
                        Ok(vm) => vm,
                        Err(_) => {
                            saveable = false;
                            hv.boot_vm(&vmm_cfg).with_context(|| format!("booting Linux VM `{}`", cfg.name))?
                        }
                    }
                }
            }
        } else {
            cfg.clear_saved_state();
            match hv.boot_vm_saveable(&vmm_cfg) {
                Ok(vm) => vm,
                Err(_) => {
                    saveable = false;
                    hv.boot_vm(&vmm_cfg).with_context(|| format!("booting Linux VM `{}`", cfg.name))?
                }
            }
        };

        let vm = Arc::new(vm);
        vm.set_balloon_target_bytes(cfg.memory_mib * 1024 * 1024);

        let ip = Arc::new(Mutex::new(None));
        let active_ssh_conns = Arc::new(AtomicUsize::new(0));
        let last_activity_ms = Arc::new(AtomicU64::new(now_epoch_ms()));

        let wait_limit = if restored { Duration::from_secs(3) } else { Duration::from_secs(15) };
        let deadline = Instant::now() + wait_limit;
        while Instant::now() < deadline {
            if matches!(vm.state(), VmState::Stopped | VmState::Error) {
                bail!("Linux VM `{}` exited during boot (check `grav linux logs`)", cfg.name);
            }
            if let Some(found) = discover_ip_for_vm(&cfg.nat_mac, &cfg.name) {
                *ip.lock().unwrap() = Some(found);
            }
            if restored || vm.connect(22).is_ok() {
                break;
            }
            thread::sleep(Duration::from_millis(300));
        }

        let forwarder = cfg.ssh_forward_port.and_then(|port| {
            match SshForwarder::start(
                port,
                cfg.name.clone(),
                cfg.nat_mac.clone(),
                Arc::downgrade(&vm),
                Arc::clone(&ip),
                Arc::clone(&active_ssh_conns),
                Arc::clone(&last_activity_ms),
            ) {
                Ok(f) => Some(f),
                Err(err) => {
                    eprintln!("linux_vm({}): SSH loopback forwarder disabled: {err:#}", cfg.name);
                    None
                }
            }
        });

        self.running.lock().unwrap().insert(
            vm_name,
            RunningLinuxVm {
                vm,
                config: cfg.clone(),
                saveable,
                started_at: Instant::now(),
                ip,
                active_ssh_conns,
                last_activity_ms,
                balloon_shrunk: false,
                forwarder,
            },
        );
        drop(_guard);
        Ok(self.info_for(&cfg))
    }

    pub fn suspend(&self, name: Option<&str>) -> Result<LinuxVmInfo> {
        let cfg = self.resolve_config(name)?;
        let vm_name = cfg.name.clone();
        let _guard = self.begin_transition(&vm_name, LinuxVmState::Stopping)?;
        let Some(run) = self.running.lock().unwrap().remove(&vm_name) else {
            drop(_guard);
            return Ok(self.info_for(&cfg));
        };
        drop(run.forwarder);
        if matches!(run.vm.state(), VmState::Stopped | VmState::Error) {
            drop(_guard);
            return Ok(self.info_for(&cfg));
        }

        let save_result: Result<()> = if run.saveable {
            if let Some(parent) = run.config.state_path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            run.vm
                .pause()
                .map_err(|e| anyhow!("{e}"))
                .and_then(|_| run.vm.save_state(&run.config.state_path).map_err(|e| anyhow!("{e}")))
                .and_then(|_| {
                    std::fs::write(run.config.fingerprint_path(), run.config.fingerprint())?;
                    Ok(())
                })
        } else {
            Err(anyhow!("VM configuration does not support Virtualization.framework save/restore"))
        };

        match save_result {
            Ok(()) => {
                self.last_errors.lock().unwrap().remove(&vm_name);
                drop(run.vm);
            }
            Err(err) => {
                run.config.clear_saved_state();
                let msg = format!("hibernate fallback to clean ACPI stop ({err})");
                eprintln!("linux_vm({vm_name}): {msg}");
                self.last_errors.lock().unwrap().insert(vm_name.clone(), msg);
                let _ = run.vm.resume();
                let _ = run.vm.request_stop();
                if run.vm.wait_stopped(Duration::from_secs(15)).is_err() {
                    let _ = run.vm.kill();
                }
                drop(run.vm);
            }
        }
        drop(_guard);
        Ok(self.info_for(&cfg))
    }

    pub fn stop(&self, name: Option<&str>, force: bool) -> Result<LinuxVmInfo> {
        let cfg = self.resolve_config(name)?;
        let vm_name = cfg.name.clone();
        let _guard = self.begin_transition(&vm_name, LinuxVmState::Stopping)?;
        if let Some(run) = self.running.lock().unwrap().remove(&vm_name) {
            drop(run.forwarder);
            if force {
                let _ = run.vm.kill();
            } else {
                let _ = run.vm.request_stop();
                if run.vm.wait_stopped(Duration::from_secs(15)).is_err() {
                    let _ = run.vm.kill();
                }
            }
            drop(run.vm);
        }
        cfg.clear_saved_state();
        self.last_errors.lock().unwrap().remove(&vm_name);
        drop(_guard);
        Ok(self.info_for(&cfg))
    }

    pub fn logs(&self, name: Option<&str>, tail: Option<usize>) -> Result<(String, String)> {
        let cfg = self.resolve_config(name)?;
        let raw = std::fs::read_to_string(&cfg.console_log).unwrap_or_default();
        let n = tail.unwrap_or(100).clamp(1, 2000);
        Ok((cfg.name, tail_lines(&raw, n)))
    }

    pub fn set_display(&self, name: Option<&str>, width: Option<u32>, height: Option<u32>) -> Result<LinuxVmInfo> {
        let display = match (width, height) {
            (None, None) => None,
            (Some(w), Some(h)) => {
                if w < 640 || h < 480 {
                    bail!("display dimensions must be at least 640x480 (got {w}x{h})");
                }
                Some(LinuxDisplayConfig { width_px: w, height_px: h })
            }
            _ => bail!("specify both width and height, or neither for headless"),
        };
        let mut store = self.load_store();
        let target = name.filter(|n| !n.trim().is_empty()).unwrap_or(&store.default_vm).to_string();
        let entry = store
            .vms
            .iter_mut()
            .find(|v| v.name == target)
            .ok_or_else(|| anyhow!("unknown Linux VM `{target}`"))?;
        entry.display = display;
        let updated = entry.clone();
        self.save_store(&store)?;
        if !self.running.lock().unwrap().contains_key(&updated.name) {
            updated.clear_saved_state();
        }
        Ok(self.info_for(&updated))
    }

    pub fn sweep_idle(&self) {
        let now_ms = now_epoch_ms();
        let mut to_suspend = Vec::new();
        {
            let mut guard = self.running.lock().unwrap();
            let mut dead = Vec::new();
            for (name, run) in guard.iter_mut() {
                if matches!(run.vm.state(), VmState::Stopped | VmState::Error) {
                    dead.push(name.clone());
                    continue;
                }
                let cur_ip = run.ip.lock().unwrap().clone();
                let active_ssh = run.active_ssh_conns.load(Ordering::Relaxed) > 0
                    || cur_ip.as_deref().is_some_and(has_direct_ssh_connection);
                if active_ssh {
                    run.last_activity_ms.store(now_ms, Ordering::Relaxed);
                    if run.balloon_shrunk {
                        run.vm.set_balloon_target_bytes(run.config.memory_mib * 1024 * 1024);
                        run.balloon_shrunk = false;
                    }
                    continue;
                }
                let idle_secs = now_ms.saturating_sub(run.last_activity_ms.load(Ordering::Relaxed)) / 1000;
                if run.config.idle_suspend_secs > 0 && idle_secs >= run.config.idle_suspend_secs {
                    to_suspend.push(name.clone());
                } else if !run.balloon_shrunk
                    && idle_secs >= BALLOON_IDLE_GRACE_SECS
                    && run.config.balloon_idle_mib >= 256
                    && run.config.balloon_idle_mib < run.config.memory_mib
                {
                    run.vm.set_balloon_target_bytes(run.config.balloon_idle_mib * 1024 * 1024);
                    run.balloon_shrunk = true;
                }
            }
            for name in dead {
                guard.remove(&name);
            }
        }
        for name in to_suspend {
            eprintln!("linux_vm({name}): auto-hibernating idle VM");
            if let Err(err) = self.suspend(Some(&name)) {
                eprintln!("linux_vm({name}): idle hibernate failed: {err:#}");
            }
        }
    }

    pub fn reclaim_idle(&self, exclude: Option<&str>) -> Vec<String> {
        let candidates: Vec<String> = {
            let guard = self.running.lock().unwrap();
            guard
                .iter()
                .filter(|(name, run)| {
                    if exclude == Some(name.as_str()) {
                        return false;
                    }
                    let cur_ip = run.ip.lock().unwrap().clone();
                    run.active_ssh_conns.load(Ordering::Relaxed) == 0
                        && !cur_ip.as_deref().is_some_and(has_direct_ssh_connection)
                })
                .map(|(name, _)| name.clone())
                .collect()
        };
        let mut reclaimed = Vec::new();
        for name in candidates {
            if self.suspend(Some(&name)).is_ok() {
                reclaimed.push(name);
            }
        }
        reclaimed
    }

    pub fn shutdown_all(&self) {
        let names: Vec<String> = self.running.lock().unwrap().keys().cloned().collect();
        for name in names {
            let _ = self.suspend(Some(&name));
        }
    }
}

fn now_epoch_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn tail_lines(s: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let mut out = lines[start..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

pub fn normalize_mac(raw: &str) -> Option<[u8; 6]> {
    let trimmed = raw.trim();
    let mac_part = trimmed.split_once(',').map_or(trimmed, |(_, rest)| rest);
    let mut out = [0u8; 6];
    let mut count = 0usize;
    for part in mac_part.split(':') {
        if count >= 6 {
            return None;
        }
        out[count] = u8::from_str_radix(part.trim(), 16).ok()?;
        count += 1;
    }
    (count == 6).then_some(out)
}

pub fn parse_dhcpd_leases_for_mac(leases: &str, target_mac: [u8; 6]) -> Option<String> {
    let mut best: Option<(u64, String)> = None;
    let mut in_block = false;
    let mut ip: Option<String> = None;
    let mut mac: Option<[u8; 6]> = None;
    let mut lease_ts: u64 = 0;

    for raw_line in leases.lines() {
        let line = raw_line.trim();
        if line == "{" {
            in_block = true;
            ip = None;
            mac = None;
            lease_ts = 0;
        } else if line == "}" && in_block {
            if mac == Some(target_mac) {
                if let Some(addr) = ip.take() {
                    if best.as_ref().is_none_or(|(ts, _)| lease_ts >= *ts) {
                        best = Some((lease_ts, addr));
                    }
                }
            }
            in_block = false;
        } else if in_block {
            if let Some(v) = line.strip_prefix("ip_address=") {
                ip = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("hw_address=") {
                mac = normalize_mac(v);
            } else if let Some(v) = line.strip_prefix("lease=") {
                let s = v.trim();
                lease_ts = if let Some(hex) = s.strip_prefix("0x") {
                    u64::from_str_radix(hex, 16).unwrap_or(0)
                } else {
                    s.parse().unwrap_or(0)
                };
            }
        }
    }
    best.map(|(_, addr)| addr)
}

pub fn parse_arp_for_mac(arp_out: &str, target_mac: [u8; 6]) -> Option<String> {
    for line in arp_out.lines() {
        let Some(lparen) = line.find('(') else { continue };
        let Some(rparen) = line[lparen + 1..].find(')') else { continue };
        let ip = &line[lparen + 1..lparen + 1 + rparen];
        let rest = &line[lparen + 1 + rparen + 1..];
        let Some(at_idx) = rest.find(" at ") else { continue };
        let mac_tok = rest[at_idx + 4..].split_whitespace().next().unwrap_or("");
        if normalize_mac(mac_tok) == Some(target_mac) {
            return Some(ip.to_string());
        }
    }
    None
}

pub fn parse_dhcpd_leases_for_name(leases: &str, target_name: &str) -> Option<String> {
    let mut best: Option<(u64, String)> = None;
    let mut in_block = false;
    let mut ip: Option<String> = None;
    let mut name: Option<String> = None;
    let mut lease_ts: u64 = 0;

    for raw_line in leases.lines() {
        let line = raw_line.trim();
        if line == "{" {
            in_block = true;
            ip = None;
            name = None;
            lease_ts = 0;
        } else if line == "}" && in_block {
            if name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(target_name)) {
                if let Some(addr) = ip.take() {
                    if best.as_ref().is_none_or(|(ts, _)| lease_ts >= *ts) {
                        best = Some((lease_ts, addr));
                    }
                }
            }
            in_block = false;
        } else if in_block {
            if let Some(v) = line.strip_prefix("ip_address=") {
                ip = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("name=") {
                name = Some(v.trim().to_string());
            } else if let Some(v) = line.strip_prefix("lease=") {
                let s = v.trim();
                lease_ts = if let Some(hex) = s.strip_prefix("0x") {
                    u64::from_str_radix(hex, 16).unwrap_or(0)
                } else {
                    s.parse().unwrap_or(0)
                };
            }
        }
    }
    best.map(|(_, addr)| addr)
}

fn discover_ip_for_vm(mac_str: &str, vm_name: &str) -> Option<String> {
    let target = normalize_mac(mac_str)?;
    let leases = std::fs::read_to_string("/var/db/dhcpd_leases").ok();
    if let Some(ref raw) = leases {
        if let Some(ip) = parse_dhcpd_leases_for_mac(raw, target) {
            return Some(ip);
        }
    }
    if let Ok(out) = Command::new("/usr/sbin/arp").args(["-an"]).output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(ip) = parse_arp_for_mac(&text, target) {
                return Some(ip);
            }
        }
    }
    if let Some(ref raw) = leases {
        if let Some(ip) = parse_dhcpd_leases_for_name(raw, vm_name) {
            return Some(ip);
        }
    }
    None
}

fn has_direct_ssh_connection(ip: &str) -> bool {
    let Ok(out) = Command::new("/usr/sbin/netstat").args(["-an", "-p", "tcp"]).output() else {
        return false;
    };
    if !out.status.success() {
        return false;
    }
    let needle = format!("{ip}.22");
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .any(|line| line.contains(&needle) && line.contains("ESTABLISHED"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_mac_handles_dhcpd_and_arp_formats() {
        let a = normalize_mac("02:47:72:aa:00:01").unwrap();
        let b = normalize_mac("1,2:47:72:AA:0:1").unwrap();
        assert_eq!(a, b);
        assert_eq!(a, [0x02, 0x47, 0x72, 0xaa, 0x00, 0x01]);
        assert!(normalize_mac("not-a-mac").is_none());
    }

    #[test]
    fn dhcpd_leases_picks_newest_matching_lease() {
        let sample = "\
{\n\
\tname=old\n\
\tip_address=192.168.64.4\n\
\thw_address=1,2:47:72:aa:0:1\n\
\tlease=0x67000001\n\
}\n\
{\n\
\tname=arch\n\
\tip_address=192.168.64.12\n\
\thw_address=1,2:47:72:aa:0:1\n\
\tlease=0x67000100\n\
}\n";
        let mac = normalize_mac("02:47:72:aa:00:01").unwrap();
        assert_eq!(parse_dhcpd_leases_for_mac(sample, mac).as_deref(), Some("192.168.64.12"));
    }

    #[test]
    fn dhcpd_leases_falls_back_to_hostname_for_duid_clients() {
        let sample = "{\n\tname=arch\n\tip_address=192.168.64.7\n\thw_address=ff,f1:f5:dd:7f:0:2\n\tlease=0x6b3213a7\n}\n";
        assert_eq!(parse_dhcpd_leases_for_name(sample, "arch").as_deref(), Some("192.168.64.7"));
    }

    #[test]
    fn arp_parser_matches_unpadded_mac() {
        let sample = "? (192.168.64.12) at 2:47:72:aa:0:1 on bridge100 ifscope [ethernet]\n";
        let mac = normalize_mac("02:47:72:aa:00:01").unwrap();
        assert_eq!(parse_arp_for_mac(sample, mac).as_deref(), Some("192.168.64.12"));
    }

    #[test]
    fn fingerprint_changes_on_display_and_invalidates_saved_state() {
        let tmp = std::env::temp_dir().join(format!("graviton-linux-vm-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let cfg_path = tmp.join("linux-vms.json");
        let mgr = LinuxVmManager::open(cfg_path);

        let info0 = mgr.status(Some("arch")).unwrap();
        assert_eq!(info0.state, LinuxVmState::Stopped);
        assert_eq!(info0.display, None);

        let cfg = mgr.resolve_config(Some("arch")).unwrap();
        std::fs::create_dir_all(cfg.state_path.parent().unwrap()).unwrap();
        std::fs::write(&cfg.state_path, b"fake-vzsave").unwrap();
        std::fs::write(cfg.fingerprint_path(), cfg.fingerprint()).unwrap();
        assert_eq!(mgr.status(Some("arch")).unwrap().state, LinuxVmState::Suspended);

        let info_gui = mgr.set_display(Some("arch"), Some(1280), Some(800)).unwrap();
        assert_eq!(info_gui.display.as_deref(), Some("1280x800"));
        assert_eq!(info_gui.state, LinuxVmState::Stopped);
        assert!(!info_gui.has_saved_state);

        assert!(mgr.set_display(Some("arch"), Some(320), Some(240)).is_err());
        let info_headless = mgr.set_display(Some("arch"), None, None).unwrap();
        assert_eq!(info_headless.display, None);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn tail_lines_clamps_output() {
        assert_eq!(tail_lines("a\nb\nc\nd\n", 2), "c\nd\n");
        assert_eq!(tail_lines("", 10), "");
    }
}
