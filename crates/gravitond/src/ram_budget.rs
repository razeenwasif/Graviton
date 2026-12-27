//! Host RAM budget coordinator across Graviton Linux VMs, terminal-mac slots, and Parallels VMs.

use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, anyhow};
use serde::Deserialize;

pub const DEFAULT_16G_CEILING_MIB: u64 = 11 * 1024;
pub const DEFAULT_MACVM_IDLE_HIBERNATE_SECS: u64 = 300;
pub const DEFAULT_MACVM_MEMORY_MIB: u64 = 3 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParallelsVmInfo {
    pub uuid: String,
    pub name: String,
    pub memory_mib: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacVmAllocation {
    pub vm_name: String,
    pub memory_mib: u64,
    pub leased: bool,
    pub updated_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReclaimPlan {
    pub budget_mib: u64,
    pub projected_before_mib: u64,
    pub projected_after_mib: u64,
    pub hibernate_mac_vms: Vec<String>,
    pub suspend_parallels: Vec<ParallelsVmInfo>,
}

pub trait ParallelsProbe: Send + Sync {
    fn list_running(&self) -> Vec<ParallelsVmInfo>;
    fn suspend(&self, uuid: &str) -> Result<()>;
}

#[derive(Debug, Default)]
pub struct SystemParallelsProbe;

impl SystemParallelsProbe {
    fn resolve_prlctl() -> Option<PathBuf> {
        [
            PathBuf::from("/usr/local/bin/prlctl"),
            PathBuf::from("/opt/homebrew/bin/prlctl"),
            PathBuf::from("/Applications/Parallels Desktop.app/Contents/MacOS/prlctl"),
        ]
        .into_iter()
        .find(|p| p.is_file())
    }

    fn query_memory_mib(prlctl: &PathBuf, uuid: &str) -> u64 {
        let Ok(out) = Command::new(prlctl).args(["list", "-i", uuid]).output() else { return 4096 };
        if !out.status.success() { return 4096; }
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let t = line.trim();
            if t.starts_with("memory ") {
                if let Some(rest) = t.split("size=").nth(1) {
                    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if let Ok(mib) = digits.parse::<u64>() {
                        if mib > 0 { return mib; }
                    }
                }
            }
        }
        4096
    }
}

#[derive(Deserialize)]
struct PrlListEntry {
    uuid: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    name: String,
}

impl ParallelsProbe for SystemParallelsProbe {
    fn list_running(&self) -> Vec<ParallelsVmInfo> {
        let Some(prlctl) = Self::resolve_prlctl() else { return Vec::new() };
        let Ok(out) = Command::new(&prlctl).args(["list", "-a", "-j"]).output() else { return Vec::new() };
        if !out.status.success() { return Vec::new(); }
        let Ok(entries) = serde_json::from_slice::<Vec<PrlListEntry>>(&out.stdout) else { return Vec::new() };
        entries.into_iter().filter(|e| e.status.eq_ignore_ascii_case("running")).map(|e| {
            let memory_mib = Self::query_memory_mib(&prlctl, &e.uuid);
            ParallelsVmInfo { uuid: e.uuid, name: e.name, memory_mib }
        }).collect()
    }

    fn suspend(&self, uuid: &str) -> Result<()> {
        let prlctl = Self::resolve_prlctl().ok_or_else(|| anyhow!("prlctl not found"))?;
        let out = Command::new(&prlctl).args(["suspend", uuid]).output().with_context(|| format!("prlctl suspend {uuid}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(anyhow!("prlctl suspend {uuid} failed: {err}"));
        }
        Ok(())
    }
}

pub fn host_total_memory_mib() -> u64 {
    let mut bytes: u64 = 0;
    let mut size = std::mem::size_of::<u64>();
    let name = b"hw.memsize\0";
    let rc = unsafe {
        libc::sysctlbyname(name.as_ptr() as *const libc::c_char, (&mut bytes as *mut u64).cast(), &mut size, std::ptr::null_mut(), 0)
    };
    if rc == 0 && bytes > 0 { bytes >> 20 } else { 16 * 1024 }
}

pub fn compute_budget_mib(total_mib: u64, env_override: Option<u64>) -> u64 {
    if let Some(v) = env_override { if v > 0 { return v; } }
    if total_mib <= 16_384 { DEFAULT_16G_CEILING_MIB.min(total_mib.saturating_mul(70) / 100) }
    else { total_mib.saturating_mul(75) / 100 }
}

pub fn configured_budget_mib() -> u64 {
    let env_override = std::env::var("GRAVITON_RAM_BUDGET_MIB").ok().and_then(|v| v.trim().parse::<u64>().ok());
    compute_budget_mib(host_total_memory_mib(), env_override)
}

pub fn configured_macvm_idle_hibernate_secs() -> u64 {
    std::env::var("GRAVITON_MACVM_IDLE_HIBERNATE_SECS").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(DEFAULT_MACVM_IDLE_HIBERNATE_SECS)
}

pub fn plan_reclamation(
    budget_mib: u64,
    linux_vms_mib: u64,
    running_mac_vms: &[MacVmAllocation],
    running_parallels: &[ParallelsVmInfo],
    requested_mib: u64,
    exclude_mac_vm: Option<&str>,
) -> ReclaimPlan {
    let mac_total: u64 = running_mac_vms.iter().map(|m| m.memory_mib).sum();
    let prl_total: u64 = running_parallels.iter().map(|v| v.memory_mib).sum();
    let projected_before_mib = linux_vms_mib.saturating_add(mac_total).saturating_add(prl_total).saturating_add(requested_mib);
    let mut projected = projected_before_mib;
    let mut hibernate_mac_vms = Vec::new();
    let mut suspend_parallels = Vec::new();
    if projected > budget_mib {
        let mut candidates: Vec<&MacVmAllocation> = running_mac_vms.iter().filter(|m| exclude_mac_vm.map_or(true, |ex| m.vm_name != ex)).collect();
        candidates.sort_by_key(|m| (m.leased, m.updated_at));
        for m in candidates {
            if projected <= budget_mib { break; }
            hibernate_mac_vms.push(m.vm_name.clone());
            projected = projected.saturating_sub(m.memory_mib);
        }
    }
    if projected > budget_mib {
        for pvm in running_parallels {
            if projected <= budget_mib { break; }
            suspend_parallels.push(pvm.clone());
            projected = projected.saturating_sub(pvm.memory_mib);
        }
    }
    ReclaimPlan { budget_mib, projected_before_mib, projected_after_mib: projected, hibernate_mac_vms, suspend_parallels }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_defaults_and_override() {
        assert_eq!(compute_budget_mib(16_384, None), DEFAULT_16G_CEILING_MIB);
        assert_eq!(compute_budget_mib(32_768, None), 24_576);
        assert_eq!(compute_budget_mib(16_384, Some(9_216)), 9_216);
    }

    #[test]
    fn under_budget_reclaims_nothing() {
        let plan = plan_reclamation(11_264, 4096, &[MacVmAllocation { vm_name: "tm-01".into(), memory_mib: 3072, leased: false, updated_at: 10 }], &[], 3072, None);
        assert!(plan.hibernate_mac_vms.is_empty());
        assert!(plan.suspend_parallels.is_empty());
        assert_eq!(plan.projected_after_mib, 10_240);
    }

    #[test]
    fn over_budget_hibernates_unleased_oldest_macvm_then_parallels() {
        let macs = vec![
            MacVmAllocation { vm_name: "leased-new".into(), memory_mib: 3072, leased: true, updated_at: 200 },
            MacVmAllocation { vm_name: "unleased-old".into(), memory_mib: 3072, leased: false, updated_at: 50 },
        ];
        let prl = vec![ParallelsVmInfo { uuid: "u1".into(), name: "Windows 11".into(), memory_mib: 4096 }];
        let plan = plan_reclamation(11_264, 6144, &macs, &prl, 2048, None);
        assert_eq!(plan.hibernate_mac_vms, vec!["unleased-old", "leased-new"]);
        assert_eq!(plan.suspend_parallels.len(), 1);
        assert_eq!(plan.suspend_parallels[0].uuid, "u1");
        assert_eq!(plan.projected_after_mib, 8192);
    }

    #[test]
    fn excludes_target_mac_vm() {
        let macs = vec![MacVmAllocation { vm_name: "tm-01".into(), memory_mib: 3072, leased: false, updated_at: 10 }];
        let plan = plan_reclamation(11_264, 9216, &macs, &[], 3072, Some("tm-01"));
        assert!(plan.hibernate_mac_vms.is_empty());
    }
}
