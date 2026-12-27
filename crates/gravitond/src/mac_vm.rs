//! macOS VM pool manager backed by `terminal-mac`.
//!
//! Enforces Apple Silicon Virtualization.framework's hard cap of 2 concurrent
//! macOS VMs per host (`MAX_CONCURRENT_MAC_VMS_PER_HOST`), accounting for both
//! pool-managed slots and unmanaged VMs discovered via `terminal-mac ls --json`.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use graviton_proto::{
    MacVmControlAction, MacVmLeaseSpec, MacVmPoolStatus, MacVmSlot, MacVmStatus,
};
use serde::{Deserialize, Serialize};

pub const MAX_CONCURRENT_MAC_VMS_PER_HOST: usize = 2;
pub const DEFAULT_BASE_IMAGE: &str = "default";
pub const DEFAULT_TTL_SECS: u64 = 3600;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalMacVmInfo {
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub pid: Option<u32>,
    #[serde(default)]
    pub base_image: Option<String>,
    #[serde(default)]
    pub cpus: Option<u32>,
    #[serde(default)]
    pub memory_gib: Option<u32>,
}

pub trait TerminalMacRunner: Send + Sync {
    fn list_vms(&self) -> Result<Vec<TerminalMacVmInfo>>;
    fn base_image_ready(&self, base_image: &str) -> Result<bool>;
    fn clone_vm(
        &self,
        base_image: &str,
        vm_name: &str,
        cpus: Option<u32>,
        memory_gib: Option<u32>,
    ) -> Result<TerminalMacVmInfo>;
    fn start_vm(&self, vm_name: &str) -> Result<TerminalMacVmInfo>;
    fn stop_vm(&self, vm_name: &str, disposable: bool) -> Result<()>;
    fn hibernate_vm(&self, vm_name: &str) -> Result<()> { self.stop_vm(vm_name, false) }
    fn reset_vm(&self, vm_name: &str, base_image: &str) -> Result<()>;
    fn remove_vm(&self, vm_name: &str) -> Result<()>;
}

/// Real CLI runner invoking `terminal-mac`.
#[derive(Debug, Default)]
pub struct CliTerminalMacRunner {
    explicit_bin: Option<PathBuf>,
}

impl CliTerminalMacRunner {
    pub fn new() -> Self {
        Self { explicit_bin: None }
    }

    fn resolve_binary(&self) -> Result<PathBuf> {
        if let Some(p) = &self.explicit_bin {
            if p.is_file() {
                return Ok(p.clone());
            }
            return Err(anyhow!(
                "[host_unavailable] terminal-mac binary not found at {}",
                p.display()
            ));
        }

        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join("terminal-mac");
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }

        let mut candidates = vec![
            PathBuf::from("/opt/homebrew/bin/terminal-mac"),
            PathBuf::from("/usr/local/bin/terminal-mac"),
        ];
        if let Some(home) = std::env::var_os("HOME") {
            let home_path = PathBuf::from(home);
            candidates.push(home_path.join(".local/bin/terminal-mac"));
            candidates.push(home_path.join("Development/terminal-mac/.build/release/terminal-mac"));
        }

        for candidate in candidates {
            if candidate.is_file() {
                return Ok(candidate);
            }
        }

        Err(anyhow!(
            "[host_unavailable] terminal-mac CLI not found in PATH, /opt/homebrew/bin, /usr/local/bin, or ~/Development/terminal-mac/.build/release/terminal-mac"
        ))
    }

    fn run_json(&self, args: &[&str]) -> Result<String> {
        let bin = self.resolve_binary()?;
        let output = Command::new(&bin)
            .args(args)
            .output()
            .with_context(|| format!("[host_unavailable] failed to execute {}", bin.display()))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            return Err(anyhow!(
                "terminal-mac {} failed ({}): {}",
                args.join(" "),
                output.status,
                detail
            ));
        }

        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }
}

// "shutdown-requested" is not a completed shutdown. Only a release that
// already owns and will discard the disk may escalate a stalled request.
fn stop_and_confirm(
    name: &str,
    disposable: bool,
    grace: std::time::Duration,
    mut run: impl FnMut(&[&str]) -> Result<String>,
) -> Result<()> {
    use std::time::{Duration, Instant};
    #[derive(Deserialize)]
    struct Status {
        name: String,
        state: String,
        pid: Option<String>,
    }
    let status = |raw: String| -> Result<Status> {
        let s: Status = serde_json::from_str(&raw)?;
        anyhow::ensure!(s.name == name, "unexpected VM status for {name}");
        Ok(s)
    };
    let initial = status(run(&["status", name, "--json"])?)?;
    match initial.state.as_str() {
        "stopped" => return Ok(()),
        "stopping" => {} // Retry after a previous release timed out.
        "running" => {
            run(&["stop", name, "--json"])?;
        }
        other => return Err(anyhow!("cannot stop {name} in state {other}")),
    }
    let mut deadline = Instant::now() + grace;
    let mut forced = false;
    loop {
        // ls checks the runtime lock, not just the host mailbox reply.
        let list = parse_ls_json(&run(&["ls", "--json"])?)?;
        let vm = list
            .iter()
            .find(|v| v.name == name)
            .context("VM disappeared during stop")?;
        if vm.status == "stopped" {
            return Ok(());
        }
        if Instant::now() >= deadline {
            anyhow::ensure!(
                disposable && !forced,
                "shutdown timed out for {name}; not released"
            );
            let current = status(run(&["status", name, "--json"])?)?;
            if current.state == "stopped" {
                return Ok(());
            }
            anyhow::ensure!(
                current.state == "stopping"
                    && initial
                        .pid
                        .as_deref()
                        .and_then(|s| s.parse::<u32>().ok())
                        .is_some_and(|pid| pid > 0)
                    && initial.pid == current.pid,
                "refusing to force stop {name}: runtime changed or not stopping"
            );
            run(&["stop", name, "--force", "--json"])?;
            forced = true;
            deadline = Instant::now() + Duration::from_secs(5);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

#[derive(Deserialize)]
struct RawTerminalMacVmInfo {
    name: String,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    running: Option<bool>,
    #[serde(default)]
    pid: Option<u32>,
    #[serde(default, alias = "baseImage")]
    base_image: Option<String>,
    #[serde(default, alias = "cpu")]
    cpus: Option<u32>,
    #[serde(default, alias = "memoryGiB")]
    memory_gib: Option<u32>,
}

impl From<RawTerminalMacVmInfo> for TerminalMacVmInfo {
    fn from(raw: RawTerminalMacVmInfo) -> Self {
        let status = raw.status.unwrap_or_else(|| {
            if raw.running.unwrap_or(false) {
                "running".to_string()
            } else {
                "stopped".to_string()
            }
        });
        Self {
            name: raw.name,
            status,
            pid: raw.pid,
            base_image: raw.base_image,
            cpus: raw.cpus,
            memory_gib: raw.memory_gib,
        }
    }
}

#[derive(Deserialize)]
struct LsEnvelope {
    #[serde(default)]
    vms: Vec<RawTerminalMacVmInfo>,
    #[serde(default)]
    items: Vec<RawTerminalMacVmInfo>,
}

fn parse_ls_json(trimmed: &str) -> Result<Vec<TerminalMacVmInfo>> {
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if let Ok(list) = serde_json::from_str::<Vec<RawTerminalMacVmInfo>>(trimmed) {
        return Ok(list.into_iter().map(Into::into).collect());
    }
    if let Ok(env) = serde_json::from_str::<LsEnvelope>(trimmed) {
        if !env.vms.is_empty() {
            return Ok(env.vms.into_iter().map(Into::into).collect());
        }
        return Ok(env.items.into_iter().map(Into::into).collect());
    }
    Err(anyhow!("failed to parse `terminal-mac ls --json` output: {trimmed}"))
}

#[derive(Deserialize)]
struct ImageEntry {
    name: String,
    #[serde(default)]
    ready: Option<bool>,
}

#[derive(Deserialize)]
struct ImageEnvelope {
    #[serde(default)]
    images: Vec<ImageEntry>,
}

impl TerminalMacRunner for CliTerminalMacRunner {
    fn list_vms(&self) -> Result<Vec<TerminalMacVmInfo>> {
        let raw = self.run_json(&["ls", "--json"])?;
        parse_ls_json(raw.trim())
    }

    fn base_image_ready(&self, base_image: &str) -> Result<bool> {
        if let Ok(vms) = self.list_vms() {
            if vms.iter().any(|vm| vm.name == base_image) {
                return Ok(true);
            }
        }
        let Ok(raw) = self.run_json(&["image", "ls", "--json"]) else {
            return Ok(false);
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(false);
        }
        if let Ok(list) = serde_json::from_str::<Vec<ImageEntry>>(trimmed) {
            return Ok(list
                .iter()
                .any(|img| img.name == base_image && img.ready.unwrap_or(true)));
        }
        if let Ok(env) = serde_json::from_str::<ImageEnvelope>(trimmed) {
            return Ok(env
                .images
                .iter()
                .any(|img| img.name == base_image && img.ready.unwrap_or(true)));
        }
        Ok(false)
    }

    fn clone_vm(
        &self,
        base_image: &str,
        vm_name: &str,
        cpus: Option<u32>,
        memory_gib: Option<u32>,
    ) -> Result<TerminalMacVmInfo> {
        let mut args: Vec<String> = vec![
            "clone".into(),
            base_image.into(),
            vm_name.into(),
            "--json".into(),
        ];
        if let Some(c) = cpus {
            args.push("--cpus".into());
            args.push(c.to_string());
        }
        if let Some(m) = memory_gib {
            args.push("--memory".into());
            args.push(m.to_string());
        }
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let raw = self
            .run_json(&arg_refs)
            .map_err(|e| anyhow!("[clone_failed] {e}"))?;
        let trimmed = raw.trim();
        if let Ok(info) = serde_json::from_str::<TerminalMacVmInfo>(trimmed) {
            return Ok(info);
        }
        Ok(TerminalMacVmInfo {
            name: vm_name.to_string(),
            status: "available".to_string(),
            pid: None,
            base_image: Some(base_image.to_string()),
            cpus,
            memory_gib,
        })
    }

    fn start_vm(&self, vm_name: &str) -> Result<TerminalMacVmInfo> {
        let raw = self.run_json(&["start", vm_name, "--json"])?;
        let trimmed = raw.trim();
        if let Ok(info) = serde_json::from_str::<TerminalMacVmInfo>(trimmed) {
            return Ok(info);
        }
        Ok(TerminalMacVmInfo {
            name: vm_name.to_string(),
            status: "running".to_string(),
            pid: None,
            base_image: None,
            cpus: None,
            memory_gib: None,
        })
    }

    fn stop_vm(&self, vm_name: &str, disposable: bool) -> Result<()> {
        stop_and_confirm(vm_name, disposable, std::time::Duration::from_secs(15), |args| self.run_json(args))
    }
    fn hibernate_vm(&self, vm_name: &str) -> Result<()> {
        match self.run_json(&["hibernate", vm_name, "--json"]) {
            Ok(_) => Ok(()),
            Err(err) => { eprintln!("mac_vm: hibernate {vm_name} failed ({err:#}); falling back to stop"); self.stop_vm(vm_name, false) }
        }
    }

    fn reset_vm(&self, vm_name: &str, base_image: &str) -> Result<()> {
        let _ = self.run_json(&["reset", vm_name, "--from", base_image, "--json"])?;
        Ok(())
    }

    fn remove_vm(&self, vm_name: &str) -> Result<()> {
        let _ = self.run_json(&["rm", vm_name, "--force", "--json"])?;
        Ok(())
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PersistedPoolState {
    schema_version: u32,
    #[serde(default)]
    next_lease_seq: u64,
    #[serde(default)]
    slots: Vec<MacVmSlot>,
}

struct PoolInner {
    slots: BTreeMap<String, MacVmSlot>,
    next_lease_seq: u64,
}

pub struct MacVmPool {
    inner: Mutex<PoolInner>,
    runner: Arc<dyn TerminalMacRunner>,
    state_path: PathBuf,
    host: String,
}

impl MacVmPool {
    pub fn open(state_path: PathBuf) -> Result<Self> {
        Self::with_runner(state_path, "local", Arc::new(CliTerminalMacRunner::new()))
    }

    pub fn with_runner(
        state_path: PathBuf,
        host: impl Into<String>,
        runner: Arc<dyn TerminalMacRunner>,
    ) -> Result<Self> {
        let loaded = load_state(&state_path)?;
        let mut slots = BTreeMap::new();
        for slot in loaded.slots {
            slots.insert(slot.vm_name.clone(), slot);
        }
        Ok(Self {
            inner: Mutex::new(PoolInner {
                slots,
                next_lease_seq: loaded.next_lease_seq,
            }),
            runner,
            state_path,
            host: host.into(),
        })
    }

    pub fn status(&self) -> Result<MacVmPoolStatus> {
        let mut inner = self.inner.lock().unwrap();
        let (unmanaged_running, changed) = self.reconcile_locked(&mut inner)?;
        if changed {
            self.save_locked(&inner)?;
        }
        let base_image_ready = self
            .runner
            .base_image_ready(DEFAULT_BASE_IMAGE)
            .unwrap_or(false);
        Ok(self.build_status_locked(&inner, unmanaged_running, base_image_ready))
    }

    pub fn lease(&self, spec: MacVmLeaseSpec) -> Result<MacVmSlot> {
        let thread_id = spec.thread_id.trim().to_string();
        if thread_id.is_empty() {
            return Err(anyhow!("thread_id must not be empty"));
        }

        let mut inner = self.inner.lock().unwrap();
        let (unmanaged_running, _) = self.reconcile_locked(&mut inner)?;
        let now = now_unix_secs();
        let ttl_secs = spec.ttl_secs.unwrap_or(DEFAULT_TTL_SECS);
        let requested_base = spec
            .base_image
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_BASE_IMAGE)
            .to_string();

        // 1. Idempotent re-lease if `thread_id` already holds a live lease.
        if let Some(existing_name) = inner
            .slots
            .iter()
            .find(|(_, slot)| {
                slot.thread_id.as_deref() == Some(thread_id.as_str())
                    && slot.lease_id.is_some()
                    && slot.status != MacVmStatus::Failed
                    && !is_expired(slot.expires_at.as_deref(), now)
            })
            .map(|(name, _)| name.clone())
        {
            let active_count = count_active(&inner.slots, unmanaged_running);
            let slot = inner.slots.get_mut(&existing_name).unwrap();
            if spec.start && slot.status != MacVmStatus::Running {
                if active_count >= MAX_CONCURRENT_MAC_VMS_PER_HOST {
                    return Err(anyhow!(
                        "[capacity_full] macOS VM pool on host '{}' is at capacity ({active_count}/{MAX_CONCURRENT_MAC_VMS_PER_HOST} running)",
                        self.host
                    ));
                }
                let started = self.runner.start_vm(&existing_name)?;
                slot.status = MacVmStatus::Running;
                slot.pid = started.pid;
                slot.error = None;
            }
            if let Some(owner) = spec.owner {
                slot.owner = Some(owner);
            }
            slot.updated_at = now;
            slot.expires_at = Some(format_utc_rfc3339(now.saturating_add(ttl_secs)));
            let out = slot.clone();
            self.save_locked(&inner)?;
            return Ok(out);
        }

        // 2. Enforce host capacity before starting/provisioning a new slot.
        let active_count = count_active(&inner.slots, unmanaged_running);
        if active_count >= MAX_CONCURRENT_MAC_VMS_PER_HOST {
            return Err(anyhow!(
                "[capacity_full] macOS VM pool on host '{}' is at capacity ({active_count}/{MAX_CONCURRENT_MAC_VMS_PER_HOST} running)",
                self.host
            ));
        }

        // 3. Pick an existing Available slot or allocate a new name and clone it.
        let live_vms = self.runner.list_vms()?;
        let live_names: HashSet<&str> = live_vms.iter().map(|v| v.name.as_str()).collect();

        let chosen_name = if let Some(pref) = spec.preferred_name.as_deref() {
            validate_vm_name(pref)?;
            if let Some(existing) = inner.slots.get(pref) {
                if existing.lease_id.is_some() || existing.status != MacVmStatus::Available {
                    return Err(anyhow!(
                        "[lease_conflict] preferred VM slot '{pref}' is already in use"
                    ));
                }
                if existing.base_image != requested_base {
                    return Err(anyhow!(
                        "[lease_conflict] preferred VM slot '{pref}' uses base image '{}', not '{requested_base}'",
                        existing.base_image
                    ));
                }
                pref.to_string()
            } else if live_names.contains(pref) {
                return Err(anyhow!(
                    "[lease_conflict] VM '{pref}' already exists outside the pool"
                ));
            } else {
                pref.to_string()
            }
        } else if let Some(reusable) = inner
            .slots
            .values()
            .find(|s| {
                s.lease_id.is_none()
                    && s.status == MacVmStatus::Available
                    && s.base_image == requested_base
            })
            .map(|s| s.vm_name.clone())
        {
            reusable
        } else {
            allocate_next_vm_name(&inner.slots, &live_names)
        };

        inner.next_lease_seq += 1;
        let lease_id = format!("lease-{now}-{:04}", inner.next_lease_seq);
        let expires_at = format_utc_rfc3339(now.saturating_add(ttl_secs));

        if !inner.slots.contains_key(&chosen_name) {
            let cloned = self
                .runner
                .clone_vm(&requested_base, &chosen_name, spec.cpus, spec.memory_gib)
                .map_err(|e| {
                    let msg = e.to_string();
                    if msg.starts_with("[clone_failed]") || msg.starts_with("[host_unavailable]") {
                        e
                    } else {
                        anyhow!("[clone_failed] {msg}")
                    }
                })?;
            inner.slots.insert(
                chosen_name.clone(),
                MacVmSlot {
                    schema_version: 1,
                    vm_name: chosen_name.clone(),
                    host: self.host.clone(),
                    base_image: requested_base.clone(),
                    status: MacVmStatus::Available,
                    lease_id: None,
                    thread_id: None,
                    owner: None,
                    pid: cloned.pid,
                    cpus: cloned.cpus.or(spec.cpus),
                    memory_gib: cloned.memory_gib.or(spec.memory_gib),
                    created_at: now,
                    updated_at: now,
                    expires_at: None,
                    error: None,
                },
            );
        }

        if spec.start {
            let started = self.runner.start_vm(&chosen_name)?;
            let slot = inner.slots.get_mut(&chosen_name).unwrap();
            slot.status = MacVmStatus::Running;
            slot.pid = started.pid;
            slot.cpus = started.cpus.or(slot.cpus).or(spec.cpus);
            slot.memory_gib = started.memory_gib.or(slot.memory_gib).or(spec.memory_gib);
        }

        let slot = inner.slots.get_mut(&chosen_name).unwrap();
        slot.lease_id = Some(lease_id);
        slot.thread_id = Some(thread_id);
        slot.owner = spec.owner;
        slot.updated_at = now;
        slot.expires_at = Some(expires_at);
        slot.error = None;
        let out = slot.clone();
        self.save_locked(&inner)?;
        Ok(out)
    }

    pub fn renew(&self, lease_id: &str, ttl_secs: Option<u64>) -> Result<MacVmSlot> {
        let mut inner = self.inner.lock().unwrap();
        let (_, _) = self.reconcile_locked(&mut inner)?;
        let now = now_unix_secs();
        let ttl = ttl_secs.unwrap_or(DEFAULT_TTL_SECS);

        let vm_name = inner
            .slots
            .iter()
            .find(|(_, s)| s.lease_id.as_deref() == Some(lease_id))
            .map(|(name, _)| name.clone())
            .ok_or_else(|| {
                anyhow!("[lease_conflict] no active macOS VM slot holds lease '{lease_id}'")
            })?;

        let slot = inner.slots.get_mut(&vm_name).unwrap();
        slot.updated_at = now;
        slot.expires_at = Some(format_utc_rfc3339(now.saturating_add(ttl)));
        let out = slot.clone();
        self.save_locked(&inner)?;
        Ok(out)
    }

    pub fn release(
        &self,
        vm_name: &str,
        lease_id: Option<&str>,
        destroy: bool,
        reset: bool,
    ) -> Result<(String, Option<String>)> {
        let mut inner = self.inner.lock().unwrap();
        let (_, _) = self.reconcile_locked(&mut inner)?;
        let now = now_unix_secs();

        let slot = inner
            .slots
            .get(vm_name)
            .ok_or_else(|| anyhow!("unknown macOS VM slot '{vm_name}'"))?;

        anyhow::ensure!(
            slot.lease_id.as_deref() == lease_id,
            "[lease_conflict] stale release token for '{vm_name}'"
        );
        let previous_lease = slot.lease_id.clone();
        let base_image = slot.base_image.clone();
        let was_active = is_active_status(slot.status);

        if destroy {
            self.runner.remove_vm(vm_name)?;
            inner.slots.remove(vm_name);
            self.save_locked(&inner)?;
            return Ok((vm_name.to_string(), previous_lease));
        }

        if reset {
            if was_active {
                self.runner.stop_vm(vm_name, lease_id.is_some())?;
            }
            self.runner.reset_vm(vm_name, &base_image)?;
            let slot = inner.slots.get_mut(vm_name).unwrap();
            slot.status = MacVmStatus::Available;
            slot.pid = None;
            slot.error = None;
        }

        let slot = inner.slots.get_mut(vm_name).unwrap();
        slot.lease_id = None;
        slot.thread_id = None;
        slot.owner = None;
        slot.expires_at = None;
        slot.updated_at = now;
        self.save_locked(&inner)?;
        Ok((vm_name.to_string(), previous_lease))
    }

    pub fn action(
        &self,
        vm_name: &str,
        lease_id: Option<&str>,
        action: MacVmControlAction,
    ) -> Result<MacVmSlot> {
        let mut inner = self.inner.lock().unwrap();
        let (unmanaged_running, _) = self.reconcile_locked(&mut inner)?;
        let now = now_unix_secs();

        let active_count = count_active(&inner.slots, unmanaged_running);
        let slot = inner
            .slots
            .get(vm_name)
            .ok_or_else(|| anyhow!("unknown macOS VM slot '{vm_name}'"))?;
        authorize_lease(slot, lease_id)?;
        let base_image = slot.base_image.clone();
        let was_active = is_active_status(slot.status);

        match action {
            MacVmControlAction::Start => {
                if slot.status != MacVmStatus::Running {
                    if !was_active && active_count >= MAX_CONCURRENT_MAC_VMS_PER_HOST {
                        return Err(anyhow!(
                            "[capacity_full] macOS VM pool on host '{}' is at capacity ({active_count}/{MAX_CONCURRENT_MAC_VMS_PER_HOST} running)",
                            self.host
                        ));
                    }
                    let started = self.runner.start_vm(vm_name)?;
                    let slot = inner.slots.get_mut(vm_name).unwrap();
                    slot.status = MacVmStatus::Running;
                    slot.pid = started.pid;
                    slot.error = None;
                    slot.updated_at = now;
                }
            }
            MacVmControlAction::Stop => {
                self.runner.stop_vm(vm_name, false)?;
                let slot = inner.slots.get_mut(vm_name).unwrap();
                slot.status = MacVmStatus::Available;
                slot.pid = None;
                slot.updated_at = now;
            }
            MacVmControlAction::Reset => {
                if was_active {
                    self.runner.stop_vm(vm_name, false)?;
                }
                self.runner.reset_vm(vm_name, &base_image)?;
                let slot = inner.slots.get_mut(vm_name).unwrap();
                slot.status = MacVmStatus::Available;
                slot.pid = None;
                slot.error = None;
                slot.updated_at = now;
            }
            MacVmControlAction::Remove => {
                self.runner.remove_vm(vm_name)?;
                let mut removed = inner.slots.remove(vm_name).unwrap();
                removed.status = MacVmStatus::Available;
                removed.pid = None;
                removed.lease_id = None;
                removed.thread_id = None;
                removed.owner = None;
                removed.expires_at = None;
                removed.updated_at = now;
                self.save_locked(&inner)?;
                return Ok(removed);
            }
        }

        let out = inner.slots.get(vm_name).unwrap().clone();
        self.save_locked(&inner)?;
        Ok(out)
    }

    pub fn running_allocations(&self) -> Vec<crate::ram_budget::MacVmAllocation> {
        let mut inner = self.inner.lock().unwrap();
        let _ = self.reconcile_locked(&mut inner);
        let now = now_unix_secs();
        inner.slots.values().filter(|s| s.status == MacVmStatus::Running).map(|s| {
            let leased = s.lease_id.is_some() && !is_expired(s.expires_at.as_deref(), now);
            let memory_mib = s.memory_gib.map(|g| u64::from(g) * 1024).unwrap_or(crate::ram_budget::DEFAULT_MACVM_MEMORY_MIB);
            crate::ram_budget::MacVmAllocation { vm_name: s.vm_name.clone(), memory_mib, leased, updated_at: s.updated_at }
        }).collect()
    }
    pub fn hibernate_slot(&self, vm_name: &str) -> Result<bool> {
        let mut inner = self.inner.lock().unwrap();
        let _ = self.reconcile_locked(&mut inner);
        if inner.slots.get(vm_name).map(|s| s.status) != Some(MacVmStatus::Running) { return Ok(false); }
        self.runner.hibernate_vm(vm_name)?;
        let now = now_unix_secs();
        if let Some(slot) = inner.slots.get_mut(vm_name) { slot.status = MacVmStatus::Available; slot.pid = None; slot.updated_at = now; }
        self.save_locked(&inner)?;
        Ok(true)
    }
    pub fn sweep_idle_hibernation(&self, idle_secs: u64) -> Vec<String> {
        if idle_secs == 0 { return Vec::new(); }
        let mut inner = self.inner.lock().unwrap();
        if self.reconcile_locked(&mut inner).is_err() { return Vec::new(); }
        let now = now_unix_secs();
        let idle: Vec<String> = inner.slots.values().filter(|s| s.status == MacVmStatus::Running && now.saturating_sub(s.updated_at) >= idle_secs).map(|s| s.vm_name.clone()).collect();
        let mut out = Vec::new();
        for name in idle {
            if self.runner.hibernate_vm(&name).is_ok() {
                if let Some(slot) = inner.slots.get_mut(&name) { slot.status = MacVmStatus::Available; slot.pid = None; slot.updated_at = now; }
                out.push(name);
            }
        }
        if !out.is_empty() { let _ = self.save_locked(&inner); }
        out
    }
    fn reconcile_locked(&self, inner: &mut PoolInner) -> Result<(usize, bool)> {
        let live_vms = self.runner.list_vms()?;
        let now = now_unix_secs();
        let mut changed = false;

        let mut live_by_name: BTreeMap<String, TerminalMacVmInfo> = BTreeMap::new();
        for vm in live_vms {
            live_by_name.insert(vm.name.clone(), vm);
        }

        let mut vanished_unleased = Vec::new();
        for (name, slot) in &mut inner.slots {
            if let Some(live) = live_by_name.get(name) {
                let mapped = map_runner_status(&live.status);
                if slot.status != mapped {
                    slot.status = mapped;
                    slot.updated_at = now;
                    changed = true;
                }
                if slot.pid != live.pid {
                    slot.pid = live.pid;
                    slot.updated_at = now;
                    changed = true;
                }
                if live.cpus.is_some() && slot.cpus != live.cpus {
                    slot.cpus = live.cpus;
                    changed = true;
                }
                if live.memory_gib.is_some() && slot.memory_gib != live.memory_gib {
                    slot.memory_gib = live.memory_gib;
                    changed = true;
                }
            } else if slot.lease_id.is_none() {
                vanished_unleased.push(name.clone());
            } else if slot.status != MacVmStatus::Failed {
                slot.status = MacVmStatus::Failed;
                slot.pid = None;
                slot.error = Some("VM no longer exists in terminal-mac".to_string());
                slot.updated_at = now;
                changed = true;
            }
        }

        for name in vanished_unleased {
            inner.slots.remove(&name);
            changed = true;
        }

        let unmanaged_running = live_by_name
            .iter()
            .filter(|(name, vm)| {
                !inner.slots.contains_key(*name) && is_active_status(map_runner_status(&vm.status))
            })
            .count();

        Ok((unmanaged_running, changed))
    }

    fn build_status_locked(
        &self,
        inner: &PoolInner,
        unmanaged_running: usize,
        base_image_ready: bool,
    ) -> MacVmPoolStatus {
        let active_count = count_active(&inner.slots, unmanaged_running);
        MacVmPoolStatus {
            schema_version: 1,
            host: self.host.clone(),
            max_concurrent: MAX_CONCURRENT_MAC_VMS_PER_HOST,
            active_count,
            unmanaged_running,
            available_slots: MAX_CONCURRENT_MAC_VMS_PER_HOST.saturating_sub(active_count),
            base_image: DEFAULT_BASE_IMAGE.to_string(),
            base_image_ready,
            slots: inner.slots.values().cloned().collect(),
        }
    }

    fn save_locked(&self, inner: &PoolInner) -> Result<()> {
        let state = PersistedPoolState {
            schema_version: 1,
            next_lease_seq: inner.next_lease_seq,
            slots: inner.slots.values().cloned().collect(),
        };
        save_state_atomic(&self.state_path, &state)
    }
}

fn authorize_lease(slot: &MacVmSlot, provided: Option<&str>) -> Result<()> {
    if let (Some(expected), Some(got)) = (slot.lease_id.as_deref(), provided) {
        if expected != got {
            return Err(anyhow!(
                "[lease_conflict] VM '{}' is held by lease '{expected}', not '{got}'",
                slot.vm_name
            ));
        }
    }
    Ok(())
}

fn is_active_status(status: MacVmStatus) -> bool {
    matches!(
        status,
        MacVmStatus::Running | MacVmStatus::Starting | MacVmStatus::Provisioning | MacVmStatus::Stopping
    )
}

fn count_active(slots: &BTreeMap<String, MacVmSlot>, unmanaged_running: usize) -> usize {
    let managed = slots.values().filter(|s| is_active_status(s.status)).count();
    managed + unmanaged_running
}

fn map_runner_status(raw: &str) -> MacVmStatus {
    match raw.trim().to_ascii_lowercase().as_str() {
        "provisioning" => MacVmStatus::Provisioning,
        "starting" => MacVmStatus::Starting,
        "running" => MacVmStatus::Running,
        "stopping" => MacVmStatus::Stopping,
        "resetting" => MacVmStatus::Resetting,
        "failed" | "error" => MacVmStatus::Failed,
        _ => MacVmStatus::Available,
    }
}

fn allocate_next_vm_name(
    slots: &BTreeMap<String, MacVmSlot>,
    live_names: &HashSet<&str>,
) -> String {
    let mut idx = 1usize;
    loop {
        let candidate = format!("terminal-mac-{idx:02}");
        if !slots.contains_key(&candidate) && !live_names.contains(candidate.as_str()) {
            return candidate;
        }
        idx += 1;
    }
}

fn validate_vm_name(name: &str) -> Result<()> {
    if name.is_empty() || name.starts_with('-') || name.contains("..") {
        return Err(anyhow!("invalid VM name '{name}'"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(anyhow!(
            "invalid VM name '{name}': only ASCII letters, digits, '-', '_', '.' are allowed"
        ));
    }
    Ok(())
}

fn load_state(path: &Path) -> Result<PersistedPoolState> {
    match fs::read(path) {
        Ok(bytes) => {
            if bytes.is_empty() {
                return Ok(PersistedPoolState {
                    schema_version: 1,
                    ..Default::default()
                });
            }
            serde_json::from_slice(&bytes)
                .with_context(|| format!("reading macOS VM pool state {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(PersistedPoolState {
            schema_version: 1,
            ..Default::default()
        }),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn save_state_atomic(path: &Path, state: &PersistedPoolState) -> Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(state)?;
    let mut f = fs::File::create(&tmp)
        .with_context(|| format!("creating temp state {}", tmp.display()))?;
    f.write_all(&bytes)?;
    f.sync_all()?;
    fs::rename(&tmp, path)
        .with_context(|| format!("renaming {} to {}", tmp.display(), path.display()))?;
    Ok(())
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn is_expired(expires_at: Option<&str>, now_secs: u64) -> bool {
    match expires_at.and_then(parse_utc_rfc3339) {
        Some(ts) => ts <= now_secs,
        None => false,
    }
}

fn format_utc_rfc3339(unix_secs: u64) -> String {
    let days = (unix_secs / 86_400) as i64;
    let secs_of_day = unix_secs % 86_400;
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

fn parse_utc_rfc3339(s: &str) -> Option<u64> {
    let s = s.trim().strip_suffix('Z')?;
    let (date, time) = s.split_once('T')?;
    let mut dp = date.split('-');
    let year: i64 = dp.next()?.parse().ok()?;
    let month: u32 = dp.next()?.parse().ok()?;
    let day: u32 = dp.next()?.parse().ok()?;
    if dp.next().is_some() {
        return None;
    }
    let mut tp = time.split(':');
    let hour: u64 = tp.next()?.parse().ok()?;
    let min: u64 = tp.next()?.parse().ok()?;
    let sec: u64 = tp.next()?.split('.').next()?.parse().ok()?;
    if tp.next().is_some() {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    Some((days as u64) * 86_400 + hour * 3600 + min * 60 + sec)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_state_path() -> PathBuf {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "graviton-macvm-test-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("mac-vm-pool.json")
    }

    struct MockRunner {
        vms: Mutex<BTreeMap<String, TerminalMacVmInfo>>,
        next_pid: AtomicU64,
        base_ready: bool,
        reset_calls: Mutex<Vec<String>>,
    }

    impl MockRunner {
        fn new() -> Self {
            Self {
                vms: Mutex::new(BTreeMap::new()),
                next_pid: AtomicU64::new(1000),
                base_ready: true,
                reset_calls: Mutex::new(Vec::new()),
            }
        }

        fn insert_unmanaged(&self, name: &str, status: &str, pid: Option<u32>) {
            self.vms.lock().unwrap().insert(
                name.to_string(),
                TerminalMacVmInfo {
                    name: name.to_string(),
                    status: status.to_string(),
                    pid,
                    base_image: Some("default".into()),
                    cpus: Some(4),
                    memory_gib: Some(8),
                },
            );
        }
    }

    impl TerminalMacRunner for MockRunner {
        fn list_vms(&self) -> Result<Vec<TerminalMacVmInfo>> {
            Ok(self.vms.lock().unwrap().values().cloned().collect())
        }

        fn base_image_ready(&self, _base_image: &str) -> Result<bool> {
            Ok(self.base_ready)
        }

        fn clone_vm(
            &self,
            base_image: &str,
            vm_name: &str,
            cpus: Option<u32>,
            memory_gib: Option<u32>,
        ) -> Result<TerminalMacVmInfo> {
            let mut vms = self.vms.lock().unwrap();
            let info = TerminalMacVmInfo {
                name: vm_name.to_string(),
                status: "available".to_string(),
                pid: None,
                base_image: Some(base_image.to_string()),
                cpus,
                memory_gib,
            };
            vms.insert(vm_name.to_string(), info.clone());
            Ok(info)
        }

        fn start_vm(&self, vm_name: &str) -> Result<TerminalMacVmInfo> {
            let mut vms = self.vms.lock().unwrap();
            let vm = vms
                .get_mut(vm_name)
                .ok_or_else(|| anyhow!("missing vm {vm_name}"))?;
            let pid = self.next_pid.fetch_add(1, Ordering::Relaxed) as u32;
            vm.status = "running".to_string();
            vm.pid = Some(pid);
            Ok(vm.clone())
        }

        fn stop_vm(&self, vm_name: &str, _disposable: bool) -> Result<()> {
            let mut vms = self.vms.lock().unwrap();
            if let Some(vm) = vms.get_mut(vm_name) {
                vm.status = "available".to_string();
                vm.pid = None;
            }
            Ok(())
        }

        fn reset_vm(&self, vm_name: &str, _base_image: &str) -> Result<()> {
            self.reset_calls.lock().unwrap().push(vm_name.to_string());
            let mut vms = self.vms.lock().unwrap();
            if let Some(vm) = vms.get_mut(vm_name) {
                vm.status = "available".to_string();
                vm.pid = None;
            }
            Ok(())
        }

        fn remove_vm(&self, vm_name: &str) -> Result<()> {
            self.vms.lock().unwrap().remove(vm_name);
            Ok(())
        }
    }

    fn lease_spec(thread_id: &str) -> MacVmLeaseSpec {
        MacVmLeaseSpec {
            thread_id: thread_id.to_string(),
            owner: Some("tester".into()),
            base_image: None,
            preferred_name: None,
            start: true,
            ttl_secs: Some(3600),
            cpus: Some(4),
            memory_gib: Some(8),
        }
    }

    #[test]
    fn concurrent_leases_enforce_two_vm_cap() {
        let state_path = temp_state_path();
        let runner = Arc::new(MockRunner::new());
        let pool = Arc::new(MacVmPool::with_runner(state_path, "local", runner).unwrap());

        let handles: Vec<_> = ["t1", "t2", "t3"]
            .into_iter()
            .map(|tid| {
                let pool = Arc::clone(&pool);
                std::thread::spawn(move || pool.lease(lease_spec(tid)))
            })
            .collect();

        let mut ok_names = Vec::new();
        let mut capacity_errs = Vec::new();
        for h in handles {
            match h.join().unwrap() {
                Ok(slot) => ok_names.push(slot.vm_name),
                Err(err) => capacity_errs.push(err.to_string()),
            }
        }
        ok_names.sort();
        assert_eq!(ok_names, vec!["terminal-mac-01", "terminal-mac-02"]);
        assert_eq!(capacity_errs.len(), 1);
        assert!(
            capacity_errs[0].starts_with("[capacity_full]"),
            "unexpected error: {}",
            capacity_errs[0]
        );
    }

    #[test]
    fn unmanaged_running_vm_reduces_available_capacity() {
        let state_path = temp_state_path();
        let runner = Arc::new(MockRunner::new());
        runner.insert_unmanaged("manual-macos", "running", Some(9999));
        let pool = MacVmPool::with_runner(state_path, "local", runner).unwrap();

        let status = pool.status().unwrap();
        assert_eq!(status.unmanaged_running, 1);
        assert_eq!(status.active_count, 1);
        assert_eq!(status.available_slots, 1);

        let slot1 = pool.lease(lease_spec("t1")).unwrap();
        assert_eq!(slot1.vm_name, "terminal-mac-01");
        assert_eq!(slot1.status, MacVmStatus::Running);

        let err = pool.lease(lease_spec("t2")).unwrap_err().to_string();
        assert!(err.starts_with("[capacity_full]"), "got: {err}");
    }

    #[test]
    fn idempotent_re_lease_for_same_thread() {
        let state_path = temp_state_path();
        let runner = Arc::new(MockRunner::new());
        let pool = MacVmPool::with_runner(state_path, "local", runner).unwrap();

        let mut spec = lease_spec("thread-abc");
        spec.start = false;
        let first = pool.lease(spec.clone()).unwrap();
        assert_eq!(first.vm_name, "terminal-mac-01");
        assert_eq!(first.status, MacVmStatus::Available);

        // Re-lease with start: true should return same slot and start it.
        spec.start = true;
        let second = pool.lease(spec).unwrap();
        assert_eq!(second.vm_name, first.vm_name);
        assert_eq!(second.lease_id, first.lease_id);
        assert_eq!(second.status, MacVmStatus::Running);
        assert!(second.pid.is_some());
    }

    #[test]
    fn lease_conflict_on_mismatched_lease_id() {
        let state_path = temp_state_path();
        let runner = Arc::new(MockRunner::new());
        let pool = MacVmPool::with_runner(state_path, "local", runner).unwrap();

        let slot = pool.lease(lease_spec("thread-1")).unwrap();
        let wrong = "lease-wrong-9999";
        assert!(pool.release(&slot.vm_name, None, false, true).is_err());

        let err_stop = pool
            .action(&slot.vm_name, Some(wrong), MacVmControlAction::Stop)
            .unwrap_err()
            .to_string();
        assert!(err_stop.starts_with("[lease_conflict]"), "got: {err_stop}");

        let err_release = pool
            .release(&slot.vm_name, Some(wrong), false, true)
            .unwrap_err()
            .to_string();
        assert!(
            err_release.starts_with("[lease_conflict]"),
            "got: {err_release}"
        );

        let err_renew = pool.renew(wrong, Some(600)).unwrap_err().to_string();
        assert!(err_renew.starts_with("[lease_conflict]"), "got: {err_renew}");
    }

    #[test]
    fn stop_waits_for_unlock_and_only_escalates_same_disposable_runtime() {
        use std::time::Duration;
        for (initial, disposable, pid, expected_force, success) in [
            ("running", true, "72", true, true),
            ("stopping", true, "72", true, true),
            ("stopping", false, "72", false, false),
            ("running", true, "99", false, false),
        ] {
            let mut checks = 0;
            let mut graceful = 0;
            let mut force = 0;
            let result = stop_and_confirm("vm", disposable, Duration::ZERO, |args| match args {
                ["status", "vm", "--json"] => {
                    let (state, pid) = if checks == 0 {
                        (initial, "72")
                    } else {
                        ("stopping", pid)
                    };
                    Ok(serde_json::json!({"name":"vm","state":state,"pid":pid}).to_string())
                }
                ["stop", "vm", "--json"] => {
                    graceful += 1;
                    Ok(r#"{"state":"shutdown-requested"}"#.into())
                }
                ["ls", "--json"] => {
                    checks += 1;
                    Ok(serde_json::json!([{"name":"vm","running":force == 0}]).to_string())
                }
                ["stop", "vm", "--force", "--json"] => {
                    force += 1;
                    Ok(r#"{"state":"stopped"}"#.into())
                }
                _ => panic!("unexpected command {args:?}"),
            });
            assert_eq!(result.is_ok(), success);
            assert_eq!(force, i32::from(expected_force));
            assert_eq!(graceful, i32::from(initial == "running"));
            assert_eq!(checks, 1 + force);
        }
    }

    #[test]
    fn graceful_shutdown_needs_no_force() {
        let mut calls = 0;
        stop_and_confirm("vm", true, std::time::Duration::ZERO, |args| {
            calls += 1;
            Ok(match args {
                ["status", "vm", "--json"] => r#"{"name":"vm","state":"running","pid":"72"}"#,
                ["stop", "vm", "--json"] => r#"{"state":"shutdown-requested"}"#,
                ["ls", "--json"] => r#"[{"name":"vm","running":false}]"#,
                _ => panic!("unexpected command {args:?}"),
            }
            .into())
        })
        .unwrap();
        assert_eq!(calls, 3);
        assert!(is_active_status(MacVmStatus::Stopping));
    }

    #[test]
    fn release_and_reset_allows_immediate_reassignment() {
        let state_path = temp_state_path();
        let runner = Arc::new(MockRunner::new());
        let pool =
            MacVmPool::with_runner(state_path, "local", Arc::clone(&runner) as Arc<dyn TerminalMacRunner>)
                .unwrap();

        let s1 = pool.lease(lease_spec("t1")).unwrap();
        let s2 = pool.lease(lease_spec("t2")).unwrap();
        assert_eq!(s1.vm_name, "terminal-mac-01");
        assert_eq!(s2.vm_name, "terminal-mac-02");

        // Release + reset s1
        let (released_name, prev_lease) = pool
            .release(&s1.vm_name, s1.lease_id.as_deref(), false, true)
            .unwrap();
        assert_eq!(released_name, "terminal-mac-01");
        assert_eq!(prev_lease, s1.lease_id);
        assert!(pool.release(&s1.vm_name, s1.lease_id.as_deref(), false, true).is_err());
        assert_eq!(
            runner.reset_calls.lock().unwrap().as_slice(),
            &["terminal-mac-01"]
        );

        // New thread immediately gets terminal-mac-01 reused
        let s3 = pool.lease(lease_spec("t3")).unwrap();
        assert_eq!(s3.vm_name, "terminal-mac-01");
        assert_ne!(s3.lease_id, s1.lease_id);
        assert_eq!(s3.thread_id.as_deref(), Some("t3"));
        assert_eq!(s3.status, MacVmStatus::Running);
    }

    #[test]
    fn persistence_reload_and_reconciliation_across_restart() {
        let state_path = temp_state_path();
        let runner = Arc::new(MockRunner::new());
        let lease_id = {
            let pool = MacVmPool::with_runner(
                state_path.clone(),
                "local",
                Arc::clone(&runner) as Arc<dyn TerminalMacRunner>,
            )
            .unwrap();
            let slot = pool.lease(lease_spec("t-persist")).unwrap();
            slot.lease_id.unwrap()
        };

        // Re-open pool from persisted JSON and reconcile against runner
        let reopened = MacVmPool::with_runner(state_path, "local", runner).unwrap();
        let status = reopened.status().unwrap();
        assert_eq!(status.slots.len(), 1);
        assert_eq!(status.slots[0].vm_name, "terminal-mac-01");
        assert_eq!(status.slots[0].lease_id.as_deref(), Some(lease_id.as_str()));
        assert_eq!(status.slots[0].status, MacVmStatus::Running);
        assert_eq!(status.active_count, 1);
        assert_eq!(status.available_slots, 1);

        // Idempotent re-lease still works after restart
        let again = reopened.lease(lease_spec("t-persist")).unwrap();
        assert_eq!(again.lease_id.as_deref(), Some(lease_id.as_str()));
    }

    #[test]
    fn parses_real_terminal_mac_ls_json_output() {
        let raw = r#"[
  {
    "cpu" : 4,
    "diskGiB" : 64,
    "height" : 800,
    "installed" : true,
    "macAddress" : "32:12:f6:b9:8b:57",
    "memoryGiB" : 4,
    "name" : "default",
    "network" : true,
    "running" : false,
    "scale" : 2,
    "width" : 1280
  },
  {
    "cpu" : 4,
    "memoryGiB" : 4,
    "name" : "terminal-mac-01",
    "running" : true,
    "pid" : 12345
  }
]"#;
        let parsed = parse_ls_json(raw).unwrap();
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "default");
        assert_eq!(parsed[0].status, "stopped");
        assert_eq!(parsed[0].cpus, Some(4));
        assert_eq!(parsed[0].memory_gib, Some(4));
        assert_eq!(parsed[1].name, "terminal-mac-01");
        assert_eq!(parsed[1].status, "running");
        assert_eq!(parsed[1].pid, Some(12345));
    }

    #[test]
    fn sweep_idle_hibernation_only_hibernates_idle_running_slots() {
        let runner = Arc::new(MockRunner::new());
        let pool = MacVmPool::with_runner(temp_state_path(), "mini", runner.clone()).unwrap();
        let slot = pool.lease(MacVmLeaseSpec { thread_id: "t-idle".into(), owner: Some("test".into()), preferred_name: None, base_image: None, cpus: Some(4), memory_gib: Some(3), ttl_secs: Some(3600), start: true }).unwrap();
        assert_eq!(slot.status, MacVmStatus::Running);
        assert!(pool.sweep_idle_hibernation(300).is_empty());
        { let mut inner = pool.inner.lock().unwrap(); inner.slots.get_mut(&slot.vm_name).unwrap().updated_at = now_unix_secs().saturating_sub(600); }
        let hibernated = pool.sweep_idle_hibernation(300);
        assert_eq!(hibernated, vec![slot.vm_name.clone()]);
        let status = pool.status().unwrap();
        let after = status.slots.iter().find(|s| s.vm_name == slot.vm_name).unwrap();
        assert_eq!(after.status, MacVmStatus::Available);
        assert_eq!(after.pid, None);
        assert_eq!(after.lease_id, slot.lease_id);
    }
}
