//! Native QEMU HVF (`Hypervisor.framework`) Windows 11 ARM64 VM manager for `gravitond`.
//!
//! Replaces Parallels Desktop with headless `qemu-system-aarch64 -M virt,highmem=on -accel hvf`:
//! - Direct QMP `screendump` → JPEG capture (works at UEFI, Lock Screen, UAC, and Desktop).
//! - Direct QMP USB HID `input-send-event` (`usb-kbd` + `usb-tablet`) with 10s single-owner lock.
//! - Fast `zstd`-compressed idle hibernate/resume (`state.qvm.zst`, default 180s idle, ~1.5–3.3s, 0 host RAM).
//! - `virtio-balloon` kept attached for snapshot compatibility, with idle shrinking disabled by
//!   default on Apple Silicon HVF (16 KiB host pages + HVF prevent RAM reclamation and inflate `phys_footprint`).

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use graviton_proto::{WinVmInfo, WinVmInputAction, WinVmState};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const DEFAULT_WIN_MEMORY_MIB: u64 = 3584;
/// Disabled by default (`== DEFAULT_WIN_MEMORY_MIB`): on Apple Silicon macOS HVF
/// (16 KiB host pages vs 4 KiB balloon pages), `virtio-balloon` reclaims 0 B of
/// host RAM while inflating `phys_footprint` up to ~2×. Rely on `state.qvm.zst`
/// idle hibernation instead to free 100% of host RAM.
pub const DEFAULT_WIN_BALLOON_IDLE_MIB: u64 = DEFAULT_WIN_MEMORY_MIB;
pub const DEFAULT_WIN_IDLE_SUSPEND_SECS: u64 = 180;
const BALLOON_IDLE_DELAY_SECS: u64 = 60;
const INPUT_OWNER_TTL_SECS: u64 = 10;
const OCCUPIED_MSG: &str = "Windows is in use. Wait 10 seconds after the last input and retry.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WinVmConfig {
    pub name: String,
    pub disk_path: PathBuf,
    #[serde(default)]
    pub sparsebundle_path: Option<PathBuf>,
    #[serde(default)]
    pub mount_point: Option<PathBuf>,
    pub nvram_path: PathBuf,
    pub state_path: PathBuf,
    pub qmp_socket: PathBuf,
    pub cpus: u32,
    pub memory_mib: u64,
    pub balloon_idle_mib: u64,
    pub width: u32,
    pub height: u32,
    pub idle_suspend_secs: u64,
}

impl Default for WinVmConfig {
    fn default() -> Self {
        let base = PathBuf::from("/Volumes/Windows11Graviton");
        let idle_suspend_secs = std::env::var("GRAVITON_WINVM_IDLE_SUSPEND_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(DEFAULT_WIN_IDLE_SUSPEND_SECS);
        Self {
            name: "Windows 11".into(),
            disk_path: base.join("windows-11.raw"),
            sparsebundle_path: Some(PathBuf::from("/Volumes/MAC-ARCHIVE/Windows11Graviton.sparsebundle")),
            mount_point: Some(base.clone()),
            nvram_path: base.join("edk2-vars.fd"),
            state_path: base.join("state.qvm.zst"),
            qmp_socket: PathBuf::from("/tmp/graviton-win11-qmp.sock"),
            cpus: 4,
            memory_mib: DEFAULT_WIN_MEMORY_MIB,
            balloon_idle_mib: DEFAULT_WIN_BALLOON_IDLE_MIB,
            width: 1280,
            height: 800,
            idle_suspend_secs,
        }
    }
}

#[derive(Debug)]
struct RuntimeState {
    pid: Option<u32>,
    balloon_target_mib: Option<u64>,
    last_activity: Instant,
    input_owner: Option<(String, Instant)>,
    transitioning: Option<WinVmState>,
}

impl Default for RuntimeState {
    fn default() -> Self {
        Self {
            pid: None,
            balloon_target_mib: None,
            last_activity: Instant::now(),
            input_owner: None,
            transitioning: None,
        }
    }
}

pub struct WinVmManager {
    config_path: PathBuf,
    state: Mutex<RuntimeState>,
    op_lock: Mutex<()>,
}

impl WinVmManager {
    pub fn open(config_path: PathBuf) -> Self {
        Self { config_path, state: Mutex::new(RuntimeState::default()), op_lock: Mutex::new(()) }
    }

    pub fn load_config(&self) -> WinVmConfig {
        let path = std::env::var("GRAVITON_WINVM_CONFIG").map(PathBuf::from).unwrap_or_else(|_| self.config_path.clone());
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(mut cfg) = serde_json::from_str::<WinVmConfig>(&raw) {
                if let Ok(secs) = std::env::var("GRAVITON_WINVM_IDLE_SUSPEND_SECS") {
                    if let Ok(v) = secs.trim().parse::<u64>() {
                        cfg.idle_suspend_secs = v;
                    }
                }
                return cfg;
            }
        }
        WinVmConfig::default()
    }

    fn ensure_storage_mounted(cfg: &WinVmConfig) {
        if cfg.disk_path.is_file() {
            return;
        }
        if let (Some(bundle), Some(mount)) = (&cfg.sparsebundle_path, &cfg.mount_point) {
            if bundle.exists() && !mount.exists() {
                let _ = Command::new("/usr/bin/hdiutil")
                    .args(["attach", "-mountpoint"])
                    .arg(mount)
                    .arg(bundle)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
        }
    }

    fn probe_live_qmp(cfg: &WinVmConfig) -> bool {
        QmpClient::connect(&cfg.qmp_socket, Duration::from_secs(2))
            .and_then(|mut q| q.call("query-status", None))
            .is_ok()
    }

    pub fn status(&self) -> WinVmInfo {
        let cfg = self.load_config();
        Self::ensure_storage_mounted(&cfg);
        let live = Self::probe_live_qmp(&cfg);
        let mut st = self.state.lock().unwrap();
        if !live {
            st.pid = None;
            st.balloon_target_mib = None;
        }
        let has_saved = cfg.state_path.is_file();
        let vm_state = if let Some(t) = st.transitioning {
            t
        } else if live {
            WinVmState::Running
        } else if has_saved {
            WinVmState::Suspended
        } else {
            WinVmState::Stopped
        };
        WinVmInfo {
            name: cfg.name,
            state: vm_state,
            backend: "qemu-hvf".into(),
            cpus: cfg.cpus,
            memory_mib: cfg.memory_mib,
            balloon_target_mib: if live { st.balloon_target_mib.or(Some(cfg.memory_mib)) } else { None },
            width: cfg.width,
            height: cfg.height,
            pid: st.pid,
            disk_path: cfg.disk_path.to_string_lossy().into_owned(),
            has_saved_state: has_saved,
        }
    }

    pub fn running_memory_mib(&self) -> Option<u64> {
        let cfg = self.load_config();
        if Self::probe_live_qmp(&cfg) { Some(cfg.memory_mib) } else { None }
    }

    pub fn is_idle_for_reclaim(&self) -> bool {
        let st = self.state.lock().unwrap();
        st.transitioning.is_none() && st.last_activity.elapsed() >= Duration::from_secs(30)
    }

    pub fn configured_memory_mib(&self) -> u64 {
        self.load_config().memory_mib
    }

    pub fn start(&self) -> Result<WinVmInfo> {
        let _guard = self.op_lock.lock().unwrap();
        let cfg = self.load_config();
        Self::ensure_storage_mounted(&cfg);
        if Self::probe_live_qmp(&cfg) {
            let mut st = self.state.lock().unwrap();
            st.last_activity = Instant::now();
            drop(st);
            self.restore_balloon_if_shrunk(&cfg);
            return Ok(self.status());
        }
        if !cfg.disk_path.is_file() {
            bail!("Windows 11 disk image not found at {}", cfg.disk_path.display());
        }
        let qemu = resolve_bin("qemu-system-aarch64", &["/opt/homebrew/bin/qemu-system-aarch64", "/usr/local/bin/qemu-system-aarch64"])
            .context("qemu-system-aarch64 not found (install with `brew install qemu`)")?;
        let edk2_code = resolve_file(&[
            "/opt/homebrew/share/qemu/edk2-aarch64-code.fd",
            "/usr/local/share/qemu/edk2-aarch64-code.fd",
        ])
        .context("edk2-aarch64-code.fd not found")?;
        if !cfg.nvram_path.is_file() {
            let vars_src = resolve_file(&[
                "/opt/homebrew/share/qemu/edk2-aarch64-vars.fd",
                "/usr/local/share/qemu/edk2-aarch64-vars.fd",
            ])
            .context("edk2-aarch64-vars.fd not found")?;
            fs::copy(&vars_src, &cfg.nvram_path).context("creating persistent EDK2 vars file")?;
        }

        {
            let mut st = self.state.lock().unwrap();
            st.transitioning = Some(WinVmState::Starting);
        }

        let res = self.spawn_qemu(&cfg, &qemu, &edk2_code);
        {
            let mut st = self.state.lock().unwrap();
            st.transitioning = None;
            if let Ok(pid) = res {
                st.pid = Some(pid);
                st.balloon_target_mib = Some(cfg.memory_mib);
                st.last_activity = Instant::now();
            }
        }
        res?;
        Ok(self.status())
    }

    fn spawn_qemu(&self, cfg: &WinVmConfig, qemu: &Path, edk2_code: &Path) -> Result<u32> {
        let _ = fs::remove_file(&cfg.qmp_socket);
        let zstd = resolve_bin("zstd", &["/opt/homebrew/bin/zstd", "/usr/local/bin/zstd"]);
        let incoming = if cfg.state_path.is_file() {
            zstd.as_ref().map(|z| format!("exec:{} -dc '{}'", z.display(), cfg.state_path.display().to_string().replace('\'', "'\\''")))
        } else {
            None
        };

        let mut cmd = Command::new(qemu);
        cmd.args(["-name", &cfg.name, "-M", "virt,highmem=on", "-accel", "hvf", "-cpu", "host"])
            .args(["-smp", &cfg.cpus.to_string(), "-m", &cfg.memory_mib.to_string()])
            .arg("-drive").arg(format!("if=pflash,format=raw,readonly=on,file={}", edk2_code.display()))
            .arg("-drive").arg(format!("if=pflash,format=raw,file={}", cfg.nvram_path.display()))
            .arg("-drive").arg(format!("if=none,id=hd0,file={},format=raw,cache=writeback,discard=unmap", cfg.disk_path.display()))
            .args(["-device", "nvme,drive=hd0,serial=GRAVITONWIN11"])
            .args(["-device", "qemu-xhci,id=xhci", "-device", "usb-kbd,bus=xhci.0", "-device", "usb-tablet,bus=xhci.0"])
            .arg("-device").arg(format!("virtio-gpu-pci,xres={},yres={}", cfg.width, cfg.height))
            .args(["-device", "virtio-balloon", "-netdev", "user,id=net0", "-device", "virtio-net-pci,netdev=net0"])
            .args(["-display", "none"])
            .arg("-qmp").arg(format!("unix:{},server,nowait", cfg.qmp_socket.display()));
        if let Some(inc) = &incoming {
            cmd.args(["-incoming", inc]);
        }
        let log = fs::OpenOptions::new().create(true).write(true).truncate(true).open("/tmp/graviton-win11-qemu.log")?;
        let log_err = log.try_clone()?;
        let child = cmd.stdin(Stdio::null()).stdout(Stdio::from(log)).stderr(Stdio::from(log_err)).spawn()
            .context("spawning qemu-system-aarch64")?;
        let pid = child.id();

        let deadline = Instant::now() + Duration::from_secs(30);
        let mut qmp = loop {
            match QmpClient::connect(&cfg.qmp_socket, Duration::from_secs(3)) {
                Ok(q) => break q,
                Err(_) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(150)),
                Err(e) => bail!("timed out waiting for QEMU QMP socket: {e}"),
            }
        };

        if incoming.is_some() {
            let resume_deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let status = qmp.call("query-status", None)?;
                let st_str = status.get("status").and_then(Value::as_str).unwrap_or("");
                if st_str == "paused" {
                    qmp.call("cont", None).context("resuming restored Windows VM")?;
                    break;
                }
                if st_str == "running" {
                    break;
                }
                if Instant::now() >= resume_deadline {
                    let _ = qmp.call("quit", None);
                    let _ = fs::remove_file(&cfg.state_path);
                    bail!("timed out restoring Windows VM state (removed stale state.qvm.zst; retry start)");
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            // Restore full guest RAM if `state.qvm.zst` was saved while shrunk.
            let _ = reconcile_balloon_to_memory(&mut qmp, cfg.memory_mib);
        }
        Ok(pid)
    }

    pub fn suspend(&self) -> Result<WinVmInfo> {
        let _guard = self.op_lock.lock().unwrap();
        let cfg = self.load_config();
        if !Self::probe_live_qmp(&cfg) {
            return Ok(self.status());
        }
        let zstd = resolve_bin("zstd", &["/opt/homebrew/bin/zstd", "/usr/local/bin/zstd"])
            .context("zstd not found (install with `brew install zstd`)")?;

        {
            let mut st = self.state.lock().unwrap();
            st.transitioning = Some(WinVmState::Stopping);
        }

        let res = (|| -> Result<()> {
            let tmp = cfg.state_path.with_extension("zst.tmp");
            let _ = fs::remove_file(&tmp);
            let mut qmp = QmpClient::connect(&cfg.qmp_socket, Duration::from_secs(60))?;
            let _ = qmp.call("migrate-set-parameters", Some(json!({ "max-bandwidth": 4_u64 * 1024 * 1024 * 1024 })));
            qmp.call("stop", None).context("pausing Windows VM before hibernate")?;
            let uri = format!("exec:{} -1 -T0 -o '{}'", zstd.display(), tmp.display().to_string().replace('\'', "'\\''"));
            qmp.call("migrate", Some(json!({ "uri": uri }))).context("starting QMP hibernate migration")?;

            let deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let mig = qmp.call("query-migrate", None)?;
                let status = mig.get("status").and_then(Value::as_str).unwrap_or("");
                if status == "completed" {
                    break;
                }
                if status == "failed" || status == "cancelled" {
                    let _ = fs::remove_file(&tmp);
                    let _ = qmp.call("cont", None);
                    bail!("Windows VM hibernate failed: {mig}");
                }
                if Instant::now() >= deadline {
                    let _ = fs::remove_file(&tmp);
                    let _ = qmp.call("cont", None);
                    bail!("Windows VM hibernate timed out");
                }
                std::thread::sleep(Duration::from_millis(200));
            }
            let _ = qmp.call("quit", None);
            fs::rename(&tmp, &cfg.state_path).context("finalizing state.qvm.zst")?;
            let _ = fs::remove_file(&cfg.qmp_socket);
            Ok(())
        })();

        {
            let mut st = self.state.lock().unwrap();
            st.transitioning = None;
            if res.is_ok() {
                st.pid = None;
                st.balloon_target_mib = None;
                st.input_owner = None;
            }
        }
        res?;
        Ok(self.status())
    }

    pub fn stop(&self) -> Result<WinVmInfo> {
        let _guard = self.op_lock.lock().unwrap();
        let cfg = self.load_config();
        if Self::probe_live_qmp(&cfg) {
            {
                let mut st = self.state.lock().unwrap();
                st.transitioning = Some(WinVmState::Stopping);
            }
            if let Ok(mut qmp) = QmpClient::connect(&cfg.qmp_socket, Duration::from_secs(5)) {
                let _ = qmp.call("system_powerdown", None);
            }
            let deadline = Instant::now() + Duration::from_secs(25);
            while Self::probe_live_qmp(&cfg) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(400));
            }
            if Self::probe_live_qmp(&cfg) {
                if let Ok(mut qmp) = QmpClient::connect(&cfg.qmp_socket, Duration::from_secs(3)) {
                    let _ = qmp.call("quit", None);
                }
            }
            let _ = fs::remove_file(&cfg.qmp_socket);
        }
        let _ = fs::remove_file(&cfg.state_path);
        {
            let mut st = self.state.lock().unwrap();
            st.transitioning = None;
            st.pid = None;
            st.balloon_target_mib = None;
            st.input_owner = None;
        }
        Ok(self.status())
    }

    pub fn screenshot(&self, quality: Option<u8>) -> Result<(u32, u32, String)> {
        let cfg = self.load_config();
        let mut qmp = QmpClient::connect(&cfg.qmp_socket, Duration::from_secs(10))
            .context("Windows 11 VM is not running")?;
        {
            let mut st = self.state.lock().unwrap();
            st.last_activity = Instant::now();
        }
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        let ppm = std::env::temp_dir().join(format!("graviton-win-{}-{stamp}.ppm", std::process::id()));
        let jpg = ppm.with_extension("jpg");
        let res = (|| -> Result<(u32, u32, String)> {
            qmp.call("screendump", Some(json!({ "filename": ppm.to_string_lossy() })))?;
            let (w, h) = parse_ppm_dimensions(&ppm)?;
            let q = quality.unwrap_or(78).clamp(20, 95);
            let status = Command::new("/usr/bin/sips")
                .args(["-s", "format", "jpeg", "-s", "formatOptions", &q.to_string()])
                .arg(&ppm)
                .arg("--out")
                .arg(&jpg)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .context("running sips JPEG encoder")?;
            if !status.success() {
                bail!("sips JPEG conversion failed");
            }
            let bytes = fs::read(&jpg).context("reading encoded screenshot")?;
            Ok((w, h, base64::engine::general_purpose::STANDARD.encode(bytes)))
        })();
        let _ = fs::remove_file(&ppm);
        let _ = fs::remove_file(&jpg);
        res
    }

    pub fn input(&self, owner: &str, actions: &[WinVmInputAction]) -> Result<()> {
        if actions.is_empty() || actions.len() > 20 {
            bail!("Expected 1–20 Windows actions");
        }
        let cfg = self.load_config();
        {
            let mut st = self.state.lock().unwrap();
            if let Some((ref cur, ts)) = st.input_owner {
                if cur != owner && ts.elapsed() < Duration::from_secs(INPUT_OWNER_TTL_SECS) {
                    bail!("{OCCUPIED_MSG}");
                }
            }
            st.input_owner = Some((owner.to_string(), Instant::now()));
            st.last_activity = Instant::now();
        }
        self.restore_balloon_if_shrunk(&cfg);
        let mut qmp = QmpClient::connect(&cfg.qmp_socket, Duration::from_secs(15))
            .context("Windows 11 VM is not running")?;
        let w = cfg.width.max(1);
        let h = cfg.height.max(1);
        for act in actions {
            send_qmp_action(&mut qmp, act, w, h)?;
        }
        {
            let mut st = self.state.lock().unwrap();
            st.input_owner = Some((owner.to_string(), Instant::now()));
            st.last_activity = Instant::now();
        }
        Ok(())
    }

    fn restore_balloon_if_shrunk(&self, cfg: &WinVmConfig) {
        let needs_check = {
            let st = self.state.lock().unwrap();
            st.balloon_target_mib.is_none_or(|cur| cur < cfg.memory_mib)
        };
        if needs_check {
            if let Ok(mut qmp) = QmpClient::connect(&cfg.qmp_socket, Duration::from_secs(3)) {
                if let Ok(target_mib) = reconcile_balloon_to_memory(&mut qmp, cfg.memory_mib) {
                    self.state.lock().unwrap().balloon_target_mib = Some(target_mib);
                }
            }
        }
    }

    /// Background 60s idle sweeper: hibernates to `state.qvm.zst` after `idle_suspend_secs`
    /// idle (default 180s), and only shrinks `virtio-balloon` if explicitly opted in via
    /// `balloon_idle_mib < memory_mib`.
    pub fn sweep_idle(&self) {
        let cfg = self.load_config();
        if !Self::probe_live_qmp(&cfg) {
            return;
        }
        let (idle, already_shrunk, busy) = {
            let st = self.state.lock().unwrap();
            (
                st.last_activity.elapsed(),
                st.balloon_target_mib.is_some_and(|m| m <= cfg.balloon_idle_mib),
                st.transitioning.is_some(),
            )
        };
        if busy {
            return;
        }
        if cfg.idle_suspend_secs > 0 && idle >= Duration::from_secs(cfg.idle_suspend_secs) {
            eprintln!("win_vm: idle for {}s >= {}s; hibernating Windows 11 to state.qvm.zst", idle.as_secs(), cfg.idle_suspend_secs);
            if let Err(err) = self.suspend() {
                eprintln!("win_vm: idle hibernate failed: {err:#}");
            }
            return;
        }
        if !already_shrunk && cfg.balloon_idle_mib < cfg.memory_mib && idle >= Duration::from_secs(BALLOON_IDLE_DELAY_SECS) {
            if let Ok(mut qmp) = QmpClient::connect(&cfg.qmp_socket, Duration::from_secs(3)) {
                if qmp.call("balloon", Some(json!({ "value": cfg.balloon_idle_mib * 1024 * 1024 }))).is_ok() {
                    self.state.lock().unwrap().balloon_target_mib = Some(cfg.balloon_idle_mib);
                }
            }
        }
    }
}

/// Query QMP `query-balloon` and only call `balloon` when the guest is shrunk
/// below `memory_mib` (avoids redundant balloon calls that inflate macOS HVF `phys_footprint`).
fn reconcile_balloon_to_memory(qmp: &mut QmpClient, memory_mib: u64) -> Result<u64> {
    let target_bytes = memory_mib.saturating_mul(1024 * 1024);
    let actual_bytes = qmp
        .call("query-balloon", None)
        .ok()
        .and_then(|v| v.get("actual").and_then(Value::as_u64));
    if let Some(actual) = actual_bytes {
        if actual < target_bytes {
            qmp.call("balloon", Some(json!({ "value": target_bytes })))?;
        }
    }
    Ok(memory_mib)
}

struct QmpClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl QmpClient {
    fn connect(sock: &Path, timeout: Duration) -> Result<Self> {
        let stream = UnixStream::connect(sock).with_context(|| format!("connecting QMP {}", sock.display()))?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let writer = stream.try_clone()?;
        let mut client = Self { reader: BufReader::new(stream), writer };
        let _greeting = client.read_json()?;
        client.call("qmp_capabilities", None)?;
        Ok(client)
    }

    fn read_json(&mut self) -> Result<Value> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line)?;
        if n == 0 {
            bail!("QMP connection closed");
        }
        serde_json::from_str(&line).context("parsing QMP JSON")
    }

    fn call(&mut self, execute: &str, arguments: Option<Value>) -> Result<Value> {
        let req = match arguments {
            Some(args) => json!({ "execute": execute, "arguments": args }),
            None => json!({ "execute": execute }),
        };
        let mut payload = serde_json::to_vec(&req)?;
        payload.push(b'\n');
        self.writer.write_all(&payload)?;
        self.writer.flush()?;
        loop {
            let val = self.read_json()?;
            if val.get("event").is_some() {
                continue;
            }
            if let Some(err) = val.get("error") {
                bail!("QMP {execute} error: {err}");
            }
            return Ok(val.get("return").cloned().unwrap_or(Value::Null));
        }
    }
}

fn send_qmp_action(qmp: &mut QmpClient, action: &WinVmInputAction, w: u32, h: u32) -> Result<()> {
    match action {
        WinVmInputAction::Type { text } => {
            if text.is_empty() || text.len() > 512 {
                bail!("Expected 1–512 characters");
            }
            for ch in text.chars() {
                let (qcode, shift) = char_to_qcode(ch).ok_or_else(|| anyhow!("Unsupported character for USB HID: {ch:?}"))?;
                let mut evs = Vec::with_capacity(4);
                if shift {
                    evs.push(qmp_key("shift", true));
                }
                evs.push(qmp_key(qcode, true));
                evs.push(qmp_key(qcode, false));
                if shift {
                    evs.push(qmp_key("shift", false));
                }
                qmp.call("input-send-event", Some(json!({ "events": evs })))?;
                std::thread::sleep(Duration::from_millis(8));
            }
        }
        WinVmInputAction::Key { key } => {
            let parts: Vec<&str> = key.split('+').collect();
            if parts.is_empty() || parts.len() > 5 {
                bail!("Invalid key chord");
            }
            let mut qcodes = Vec::with_capacity(parts.len());
            for p in parts {
                qcodes.push(key_name_to_qcode(&p.to_ascii_lowercase()).ok_or_else(|| anyhow!("Unsupported key: {p}"))?);
            }
            let mut evs = Vec::with_capacity(qcodes.len() * 2);
            for k in &qcodes {
                evs.push(qmp_key(k, true));
            }
            for k in qcodes.iter().rev() {
                evs.push(qmp_key(k, false));
            }
            qmp.call("input-send-event", Some(json!({ "events": evs })))?;
        }
        WinVmInputAction::Move { x, y } => send_abs(qmp, *x, *y, w, h)?,
        WinVmInputAction::Click { x, y } => {
            send_abs(qmp, *x, *y, w, h)?;
            send_btn(qmp, "left")?;
        }
        WinVmInputAction::DoubleClick { x, y } => {
            send_abs(qmp, *x, *y, w, h)?;
            send_btn(qmp, "left")?;
            std::thread::sleep(Duration::from_millis(65));
            send_btn(qmp, "left")?;
        }
        WinVmInputAction::RightClick { x, y } => {
            send_abs(qmp, *x, *y, w, h)?;
            send_btn(qmp, "right")?;
        }
        WinVmInputAction::Drag { x, y, x2, y2 } => {
            send_abs(qmp, *x, *y, w, h)?;
            qmp.call("input-send-event", Some(json!({ "events": [{ "type": "btn", "data": { "down": true, "button": "left" } }] })))?;
            std::thread::sleep(Duration::from_millis(80));
            send_abs(qmp, *x2, *y2, w, h)?;
            std::thread::sleep(Duration::from_millis(80));
            qmp.call("input-send-event", Some(json!({ "events": [{ "type": "btn", "data": { "down": false, "button": "left" } }] })))?;
        }
        WinVmInputAction::Scroll { x, y, dy } => {
            if *dy == 0 || dy.abs() > 10 {
                bail!("Expected 1–10 wheel steps");
            }
            send_abs(qmp, *x, *y, w, h)?;
            let btn = if *dy > 0 { "wheel-down" } else { "wheel-up" };
            for _ in 0..dy.abs() {
                send_btn(qmp, btn)?;
            }
        }
    }
    Ok(())
}

fn qmp_key(qcode: &str, down: bool) -> Value {
    json!({ "type": "key", "data": { "down": down, "key": { "type": "qcode", "data": qcode } } })
}

fn send_abs(qmp: &mut QmpClient, x: u32, y: u32, w: u32, h: u32) -> Result<()> {
    let ax = ((u64::from(x.min(w.saturating_sub(1))) * 32767) / u64::from(w.saturating_sub(1).max(1))) as i64;
    let ay = ((u64::from(y.min(h.saturating_sub(1))) * 32767) / u64::from(h.saturating_sub(1).max(1))) as i64;
    qmp.call(
        "input-send-event",
        Some(json!({ "events": [
            { "type": "abs", "data": { "axis": "x", "value": ax } },
            { "type": "abs", "data": { "axis": "y", "value": ay } },
        ] })),
    )?;
    std::thread::sleep(Duration::from_millis(20));
    Ok(())
}

fn send_btn(qmp: &mut QmpClient, button: &str) -> Result<()> {
    qmp.call("input-send-event", Some(json!({ "events": [{ "type": "btn", "data": { "down": true, "button": button } }] })))?;
    std::thread::sleep(Duration::from_millis(25));
    qmp.call("input-send-event", Some(json!({ "events": [{ "type": "btn", "data": { "down": false, "button": button } }] })))?;
    Ok(())
}

fn key_name_to_qcode(name: &str) -> Option<&'static str> {
    match name {
        "a" => Some("a"), "b" => Some("b"), "c" => Some("c"), "d" => Some("d"), "e" => Some("e"),
        "f" => Some("f"), "g" => Some("g"), "h" => Some("h"), "i" => Some("i"), "j" => Some("j"),
        "k" => Some("k"), "l" => Some("l"), "m" => Some("m"), "n" => Some("n"), "o" => Some("o"),
        "p" => Some("p"), "q" => Some("q"), "r" => Some("r"), "s" => Some("s"), "t" => Some("t"),
        "u" => Some("u"), "v" => Some("v"), "w" => Some("w"), "x" => Some("x"), "y" => Some("y"),
        "z" => Some("z"),
        "0" => Some("0"), "1" => Some("1"), "2" => Some("2"), "3" => Some("3"), "4" => Some("4"),
        "5" => Some("5"), "6" => Some("6"), "7" => Some("7"), "8" => Some("8"), "9" => Some("9"),
        "f1" => Some("f1"), "f2" => Some("f2"), "f3" => Some("f3"), "f4" => Some("f4"),
        "f5" => Some("f5"), "f6" => Some("f6"), "f7" => Some("f7"), "f8" => Some("f8"),
        "f9" => Some("f9"), "f10" => Some("f10"), "f11" => Some("f11"), "f12" => Some("f12"),
        "backspace" => Some("backspace"), "tab" => Some("tab"), "enter" | "return" => Some("ret"),
        "shift" => Some("shift"), "ctrl" | "control" => Some("ctrl"), "alt" => Some("alt"),
        "win" | "meta" | "super" => Some("meta_l"), "escape" | "esc" => Some("esc"),
        "space" => Some("spc"), "pageup" => Some("pgup"), "pagedown" => Some("pgdn"),
        "end" => Some("end"), "home" => Some("home"),
        "arrowleft" | "left" => Some("left"), "arrowup" | "up" => Some("up"),
        "arrowright" | "right" => Some("right"), "arrowdown" | "down" => Some("down"),
        "insert" => Some("insert"), "delete" => Some("delete"),
        _ => None,
    }
}

fn char_to_qcode(ch: char) -> Option<(&'static str, bool)> {
    if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
        let s = match ch {
            'a' => "a", 'b' => "b", 'c' => "c", 'd' => "d", 'e' => "e", 'f' => "f", 'g' => "g",
            'h' => "h", 'i' => "i", 'j' => "j", 'k' => "k", 'l' => "l", 'm' => "m", 'n' => "n",
            'o' => "o", 'p' => "p", 'q' => "q", 'r' => "r", 's' => "s", 't' => "t", 'u' => "u",
            'v' => "v", 'w' => "w", 'x' => "x", 'y' => "y", 'z' => "z",
            '0' => "0", '1' => "1", '2' => "2", '3' => "3", '4' => "4",
            '5' => "5", '6' => "6", '7' => "7", '8' => "8", '9' => "9",
            _ => unreachable!(),
        };
        return Some((s, false));
    }
    if ch.is_ascii_uppercase() {
        return char_to_qcode(ch.to_ascii_lowercase()).map(|(q, _)| (q, true));
    }
    match ch {
        ' ' => Some(("spc", false)),
        '-' => Some(("minus", false)), '_' => Some(("minus", true)),
        '=' => Some(("equal", false)), '+' => Some(("equal", true)),
        '[' => Some(("bracket_left", false)), '{' => Some(("bracket_left", true)),
        ']' => Some(("bracket_right", false)), '}' => Some(("bracket_right", true)),
        '\\' => Some(("backslash", false)), '|' => Some(("backslash", true)),
        ';' => Some(("semicolon", false)), ':' => Some(("semicolon", true)),
        '\'' => Some(("apostrophe", false)), '"' => Some(("apostrophe", true)),
        ',' => Some(("comma", false)), '<' => Some(("comma", true)),
        '.' => Some(("dot", false)), '>' => Some(("dot", true)),
        '/' => Some(("slash", false)), '?' => Some(("slash", true)),
        '`' => Some(("grave_accent", false)), '~' => Some(("grave_accent", true)),
        '!' => Some(("1", true)), '@' => Some(("2", true)), '#' => Some(("3", true)),
        '$' => Some(("4", true)), '%' => Some(("5", true)), '^' => Some(("6", true)),
        '&' => Some(("7", true)), '*' => Some(("8", true)), '(' => Some(("9", true)),
        ')' => Some(("0", true)),
        _ => None,
    }
}

fn parse_ppm_dimensions(path: &Path) -> Result<(u32, u32)> {
    let f = fs::File::open(path).with_context(|| format!("opening PPM {}", path.display()))?;
    let mut reader = BufReader::new(f);
    let mut tokens = Vec::with_capacity(4);
    let mut line = String::new();
    while tokens.len() < 3 {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            bail!("truncated PPM header");
        }
        let body = line.split('#').next().unwrap_or("");
        for tok in body.split_whitespace() {
            tokens.push(tok.to_string());
        }
    }
    if tokens[0] != "P6" {
        bail!("unexpected PPM magic: {}", tokens[0]);
    }
    let w: u32 = tokens[1].parse().context("parsing PPM width")?;
    let h: u32 = tokens[2].parse().context("parsing PPM height")?;
    Ok((w, h))
}

fn resolve_bin(name: &str, fallbacks: &[&str]) -> Option<PathBuf> {
    for p in fallbacks {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths).map(|d| d.join(name)).find(|p| p.is_file())
    })
}

fn resolve_file(candidates: &[&str]) -> Option<PathBuf> {
    candidates.iter().map(PathBuf::from).find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_windows_keys_and_ascii_chars() {
        assert_eq!(key_name_to_qcode("ctrl"), Some("ctrl"));
        assert_eq!(key_name_to_qcode("win"), Some("meta_l"));
        assert_eq!(key_name_to_qcode("enter"), Some("ret"));
        assert_eq!(key_name_to_qcode("f12"), Some("f12"));
        assert_eq!(key_name_to_qcode("arrowdown"), Some("down"));
        assert_eq!(char_to_qcode('a'), Some(("a", false)));
        assert_eq!(char_to_qcode('Z'), Some(("z", true)));
        assert_eq!(char_to_qcode(':'), Some(("semicolon", true)));
        assert_eq!(char_to_qcode('\\'), Some(("backslash", false)));
    }

    #[test]
    fn parses_ppm_p6_header() {
        let p = std::env::temp_dir().join(format!("graviton-ppm-test-{}.ppm", std::process::id()));
        fs::write(&p, b"P6\n# comment\n1280 800\n255\n\x00\x00\x00").unwrap();
        assert_eq!(parse_ppm_dimensions(&p).unwrap(), (1280, 800));
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn status_reports_stopped_or_suspended_without_qmp() {
        let dir = std::env::temp_dir().join(format!("graviton-winvm-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("win-vm.json");
        let state_path = dir.join("state.qvm.zst");
        let cfg = WinVmConfig {
            disk_path: dir.join("win.raw"),
            sparsebundle_path: None,
            mount_point: None,
            nvram_path: dir.join("vars.fd"),
            state_path: state_path.clone(),
            qmp_socket: dir.join("missing.sock"),
            ..WinVmConfig::default()
        };
        fs::write(&cfg_path, serde_json::to_string(&cfg).unwrap()).unwrap();
        let mgr = WinVmManager::open(cfg_path);
        assert_eq!(mgr.status().state, WinVmState::Stopped);
        fs::write(&state_path, b"zstd").unwrap();
        assert_eq!(mgr.status().state, WinVmState::Suspended);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn default_config_disables_idle_balloon_and_sets_3m_idle_suspend() {
        let cfg = WinVmConfig::default();
        assert_eq!(cfg.balloon_idle_mib, DEFAULT_WIN_MEMORY_MIB);
        assert_eq!(cfg.balloon_idle_mib, cfg.memory_mib);
        assert_eq!(DEFAULT_WIN_IDLE_SUSPEND_SECS, 180);
    }

    fn spawn_mock_qmp(sock: &Path, actual_bytes: u64) -> std::thread::JoinHandle<Vec<String>> {
        use std::os::unix::net::UnixListener;
        let _ = fs::remove_file(sock);
        let listener = UnixListener::bind(sock).unwrap();
        std::thread::spawn(move || {
            let mut cmds = Vec::new();
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            stream.write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":11}}}}\n").unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let req: Value = serde_json::from_str(&line).unwrap();
                let exec = req["execute"].as_str().unwrap_or("").to_string();
                cmds.push(exec.clone());
                let resp = match exec.as_str() {
                    "query-balloon" => json!({ "return": { "actual": actual_bytes } }),
                    _ => json!({ "return": {} }),
                };
                stream.write_all(format!("{resp}\n").as_bytes()).unwrap();
                line.clear();
            }
            cmds
        })
    }

    #[test]
    fn reconcile_balloon_restores_only_when_shrunk() {
        let dir = std::env::temp_dir().join(format!("graviton-qmp-reconcile-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let sock_shrunk = dir.join("shrunk.sock");
        let h1 = spawn_mock_qmp(&sock_shrunk, 2048 * 1024 * 1024);
        {
            let mut qmp = QmpClient::connect(&sock_shrunk, Duration::from_secs(2)).unwrap();
            assert_eq!(reconcile_balloon_to_memory(&mut qmp, 3584).unwrap(), 3584);
        }
        assert_eq!(h1.join().unwrap(), vec!["qmp_capabilities", "query-balloon", "balloon"]);

        let sock_full = dir.join("full.sock");
        let h2 = spawn_mock_qmp(&sock_full, 3584 * 1024 * 1024);
        {
            let mut qmp = QmpClient::connect(&sock_full, Duration::from_secs(2)).unwrap();
            assert_eq!(reconcile_balloon_to_memory(&mut qmp, 3584).unwrap(), 3584);
        }
        assert_eq!(h2.join().unwrap(), vec!["qmp_capabilities", "query-balloon"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sweep_idle_skips_balloon_when_disabled_by_default() {
        use std::os::unix::net::UnixListener;
        let dir = std::env::temp_dir().join(format!("graviton-qmp-sweep-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("sweep.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            stream.write_all(b"{\"QMP\":{\"version\":{\"qemu\":{\"major\":11}}}}\n").unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            let mut cmds = Vec::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let req: Value = serde_json::from_str(&line).unwrap();
                cmds.push(req["execute"].as_str().unwrap_or("").to_string());
                stream.write_all(b"{\"return\":{\"status\":\"running\"}}\n").unwrap();
                line.clear();
            }
            cmds
        });

        let cfg_path = dir.join("win-vm.json");
        let cfg = WinVmConfig {
            disk_path: dir.join("win.raw"),
            sparsebundle_path: None,
            mount_point: None,
            nvram_path: dir.join("vars.fd"),
            state_path: dir.join("state.qvm.zst"),
            qmp_socket: sock,
            idle_suspend_secs: 180,
            ..WinVmConfig::default()
        };
        fs::write(&cfg_path, serde_json::to_string(&cfg).unwrap()).unwrap();
        let mgr = WinVmManager::open(cfg_path);
        mgr.state.lock().unwrap().last_activity = Instant::now() - Duration::from_secs(90);
        mgr.sweep_idle();
        assert_eq!(handle.join().unwrap(), vec!["qmp_capabilities", "query-status"]);
        assert_eq!(mgr.state.lock().unwrap().balloon_target_mib, None);
        let _ = fs::remove_dir_all(&dir);
    }
}
