use std::path::PathBuf;

use thiserror::Error;

/// Smallest memory a Graviton guest is allowed (kernel + agent + a process).
pub const MIN_MEMORY_MIB: u64 = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BootMode {
    Linux,
    Efi { variable_store: PathBuf },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskBus {
    VirtioBlk,
    Nvme,
    UsbMassStorage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraDisk {
    pub path: PathBuf,
    pub bus: DiskBus,
    pub read_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayConfig {
    pub width_px: u32,
    pub height_px: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkMode {
    /// No network device.
    None,
    /// NAT through the host (default).
    Nat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedDirectory {
    pub host_path: PathBuf,
    /// virtiofs tag (or directory key inside `multi_share_tag`) the agent mounts.
    pub tag: String,
    pub read_only: bool,
}

/// Stable hardware identity pinned across VM snapshot save and restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmIdentity {
    /// Serialised `VZGenericMachineIdentifier.dataRepresentation`.
    pub machine_id: Vec<u8>,
    /// Colon-hex MAC address for `eth0` (NAT), e.g. `"02:47:72:00:00:01"`.
    pub nat_mac: Option<String>,
    /// Colon-hex MAC address for `eth1` (container switch).
    pub switch_mac: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmConfig {
    pub boot_mode: BootMode,
    pub cpus: u32,
    pub memory_mib: u64,
    pub kernel: PathBuf,
    pub initrd: PathBuf,
    /// A disk image attached read-write as the guest's `/dev/vda`, where the
    /// agent keeps containers' files; empty for none.
    pub rootfs: PathBuf,
    pub rootfs_bus: DiskBus,
    /// Optional read-only EROFS image attached as `/dev/vdb` (`lowerdir` for overlayfs).
    pub image_disk: Option<PathBuf>,
    /// Optional read-write ext4 build-cache disk attached as `/dev/vdc`.
    pub cache_disk: Option<PathBuf>,
    pub extra_disks: Vec<ExtraDisk>,
    pub display: Option<DisplayConfig>,
    pub cmdline: String,
    pub network: NetworkMode,
    pub shares: Vec<SharedDirectory>,
    /// When set, pack all `shares` into one `VZMultipleDirectoryShare` under
    /// this virtiofs tag (allowing container volumes to be attached dynamically
    /// when restoring a saved VM snapshot).
    pub multi_share_tag: Option<String>,
    /// Attach Apple's `VZLinuxRosettaDirectoryShare` under virtiofs tag `rosetta`
    /// so the guest can execute `linux/amd64` ELF binaries via `binfmt_misc`.
    pub rosetta: bool,
    /// Attach a `virtio-balloon` device so the host can reclaim idle guest RAM.
    pub balloon: bool,
    /// Stable hardware identity required when saving or restoring VM snapshots.
    pub identity: Option<VmIdentity>,
    /// Where to write the guest console (hvc0). Defaults to a temp file.
    pub console_log: Option<PathBuf>,
    /// A connected datagram socket for a second network device (`eth1`),
    /// carrying raw Ethernet frames: containers reach each other through it,
    /// since Virtualization.framework's NAT keeps guests apart. The caller
    /// keeps it open while the VM runs.
    pub switch_port: Option<std::os::fd::RawFd>,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("cpus must be at least 1 (got {0})")]
    Cpus(u32),
    #[error("memory must be at least {MIN_MEMORY_MIB} MiB (got {0})")]
    Memory(u64),
    #[error("duplicate virtiofs tag `{0}`")]
    DuplicateTag(String),
    #[error("virtiofs tag `{0}` must be 1-36 characters of [A-Za-z0-9_-]")]
    BadTag(String),
    #[error("display dimensions must be at least 640x480 (got {0}x{1})")]
    BadDisplay(u32, u32),
}

impl VmConfig {
    /// Defaults for a single-container VM.
    pub fn new(kernel: impl Into<PathBuf>, initrd: impl Into<PathBuf>, rootfs: impl Into<PathBuf>) -> Self {
        Self {
            boot_mode: BootMode::Linux,
            cpus: 2,
            memory_mib: 1024,
            kernel: kernel.into(),
            initrd: initrd.into(),
            rootfs: rootfs.into(),
            rootfs_bus: DiskBus::VirtioBlk,
            image_disk: None,
            cache_disk: None,
            extra_disks: Vec::new(),
            display: None,
            cmdline: "console=hvc0 quiet panic=-1".into(),
            network: NetworkMode::Nat,
            shares: Vec::new(),
            multi_share_tag: None,
            rosetta: false,
            balloon: true,
            identity: None,
            console_log: None,
            switch_port: None,
        }
    }

    /// Defaults for a UEFI ARM64 guest (e.g. Windows 11 ARM64).
    pub fn efi(variable_store: impl Into<PathBuf>, disk: impl Into<PathBuf>) -> Self {
        Self {
            boot_mode: BootMode::Efi { variable_store: variable_store.into() },
            cpus: 4,
            memory_mib: 4096,
            kernel: PathBuf::new(),
            initrd: PathBuf::new(),
            rootfs: disk.into(),
            rootfs_bus: DiskBus::Nvme,
            image_disk: None,
            cache_disk: None,
            extra_disks: Vec::new(),
            display: Some(DisplayConfig { width_px: 1280, height_px: 800 }),
            cmdline: String::new(),
            network: NetworkMode::Nat,
            shares: Vec::new(),
            multi_share_tag: None,
            rosetta: false,
            balloon: true,
            identity: None,
            console_log: None,
            switch_port: None,
        }
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.cpus == 0 {
            return Err(ConfigError::Cpus(self.cpus));
        }
        if self.memory_mib < MIN_MEMORY_MIB {
            return Err(ConfigError::Memory(self.memory_mib));
        }
        if let Some(d) = self.display {
            if d.width_px < 640 || d.height_px < 480 {
                return Err(ConfigError::BadDisplay(d.width_px, d.height_px));
            }
        }
        let mut seen = std::collections::HashSet::new();
        for share in &self.shares {
            let tag = &share.tag;
            if tag.is_empty() || tag.len() > 36 || !tag.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
                return Err(ConfigError::BadTag(tag.clone()));
            }
            if !seen.insert(tag) {
                return Err(ConfigError::DuplicateTag(tag.clone()));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> VmConfig {
        VmConfig::new("vmlinux", "initrd.img", "rootfs.ext4")
    }

    #[test]
    fn defaults_are_valid() {
        assert_eq!(cfg().validate(), Ok(()));
    }

    #[test]
    fn rejects_bad_resources_and_tags() {
        let mut c = cfg();
        c.cpus = 0;
        assert_eq!(c.validate(), Err(ConfigError::Cpus(0)));

        let mut c = cfg();
        c.memory_mib = 32;
        assert_eq!(c.validate(), Err(ConfigError::Memory(32)));

        let mut c = cfg();
        let share = SharedDirectory { host_path: "/tmp".into(), tag: "app".into(), read_only: false };
        c.shares = vec![share.clone(), share];
        assert_eq!(c.validate(), Err(ConfigError::DuplicateTag("app".into())));

        let mut c = cfg();
        c.shares = vec![SharedDirectory { host_path: "/tmp".into(), tag: "bad tag".into(), read_only: true }];
        assert!(matches!(c.validate(), Err(ConfigError::BadTag(_))));
    }
}
