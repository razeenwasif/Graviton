//! Container root filesystems and isolated processes inside the guest.
//!
//! * `prepare` mounts the host's blob store (virtiofs tag `blobs`, read-only),
//!   makes `/run/containers/<id>/rootfs`, and unpacks the image's layers into
//!   it in order, applying OCI whiteouts. Roots live on the VM's scratch disk
//!   (`/dev/vda`, formatted ext4 on first use each boot) so an image and what
//!   a job writes don't have to fit in the VM's memory; a VM without one (an
//!   older gravitond) gets a tmpfs as before.
//! * `command` builds a `Command` that, between fork and exec, enters new
//!   mount, UTS and IPC namespaces, moves the rootfs to `/` and chroots into
//!   it (pivot_root can't leave an initramfs), mounts `/proc` and `/sys`,
//!   sets the hostname and drops to the image's user.
//!
//! The VM boundary is the security boundary; these namespaces give the
//! process the filesystem and identity it expects.

use std::ffi::CString;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::os::fd::AsRawFd;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use flate2::read::GzDecoder;

const BLOBS: &str = "/run/blobs";
const SHARES: &str = "/run/shares";
const CONTAINERS: &str = "/run/containers";
/// The scratch disk gravitond attaches (`ext4`, `/dev/vda`).
const DISK: &str = "/dev/vda";
/// Optional read-only shared image disk (`erofs`, `/dev/vdb`).
const IMAGE_DISK: &str = "/dev/vdb";
/// Optional read-write ext4 build-cache disk (`/dev/vdc`).
const CACHE_DISK: &str = "/dev/vdc";
const CACHE_MNT: &str = "/run/cache";

/// Whether `/dev/vdc` cache disk is attached; formats once if needed and mounts at `CACHE_MNT`.
fn ensure_cache_disk() -> io::Result<bool> {
    static READY: std::sync::OnceLock<Result<bool, String>> = std::sync::OnceLock::new();
    READY
        .get_or_init(|| mount_cache_disk_inner().map_err(|e| e.to_string()))
        .clone()
        .map_err(io::Error::other)
}

fn mount_cache_disk_inner() -> io::Result<bool> {
    if !Path::new(CACHE_DISK).exists() {
        return Ok(false);
    }
    invalidate_block_cache(CACHE_DISK);
    if !is_ext4(CACHE_DISK) {
        if !Path::new("/sbin/mke2fs").is_file() {
            return Err(io::Error::other("cache disk is unformatted and /sbin/mke2fs is absent"));
        }
        format(CACHE_DISK)?;
    }
    fs::create_dir_all(CACHE_MNT)?;
    crate::linux::mount_with(CACHE_DISK, CACHE_MNT, "ext4", libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOATIME, None)
        .map_err(|e| io::Error::other(format!("mounting {CACHE_DISK}: {e}")))?;
    let _ = set_mode(Path::new(CACHE_MNT), 0o777);
    Ok(true)
}

/// Whether container roots live on the scratch disk: formats and mounts it at
/// `CONTAINERS` the first time it's asked, once per boot.
fn on_disk() -> io::Result<bool> {
    static READY: std::sync::OnceLock<Result<bool, String>> = std::sync::OnceLock::new();
    READY.get_or_init(|| format_disk().map_err(|e| e.to_string())).clone().map_err(io::Error::other)
}

/// Drop any kernel block-device page cache for `dev` before inspecting or
/// mounting it: a VM restored from a snapshot probed `/dev/vda` against a blank
/// template disk before the container's real `disk.img` was attached.
fn invalidate_block_cache(dev: &str) {
    const BLKFLSBUF: libc::Ioctl = 0x1261;
    if let Ok(file) = File::open(dev) {
        // SAFETY: BLKFLSBUF flushes/invalidates cached pages on this unmounted block device.
        unsafe {
            let _ = libc::ioctl(std::os::fd::AsRawFd::as_raw_fd(&file), BLKFLSBUF, 0);
        }
    }
}

fn format_disk() -> io::Result<bool> {
    if !Path::new(DISK).exists() {
        return Ok(false);
    }
    invalidate_block_cache(DISK);
    if !is_ext4(DISK) {
        if !Path::new("/sbin/mke2fs").is_file() {
            return Err(io::Error::other("scratch disk is unformatted and /sbin/mke2fs is absent"));
        }
        format(DISK)?;
    }
    fs::create_dir_all(CONTAINERS)?;
    crate::linux::mount_with(DISK, CONTAINERS, "ext4", libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOATIME, None)
        .map_err(|e| io::Error::other(format!("mounting {DISK}: {e}")))?;
    Ok(true)
}

/// Whether `dev` holds an EROFS filesystem (`EROFS_SUPER_MAGIC_V1` at offset 1024).
fn is_erofs(dev: &str) -> bool {
    let mut magic = [0u8; 4];
    File::open(dev).and_then(|mut f| {
        f.seek(SeekFrom::Start(1024))?;
        f.read_exact(&mut magic)
    })
    .is_ok()
        && u32::from_le_bytes(magic) == 0xE0F5_E1E2
}

/// Whether `dev` already holds an ext2/3/4 filesystem (a container's disk from an earlier run).
fn is_ext4(dev: &str) -> bool {
    let mut magic = [0u8; 2];
    File::open(dev).and_then(|mut f| {
        f.seek(SeekFrom::Start(1024 + 56))?;
        f.read_exact(&mut magic)
    })
    .is_ok()
        && u16::from_le_bytes(magic) == 0xEF53
}

/// Format a new disk. A container's disk lasts until it's removed, so it gets a
/// small journal (a VM powered off mid-write comes back consistent). No
/// checksums to pay for, nothing to discard (it's a fresh, empty sparse
/// file), and a fixed UUID and hash seed: making those up needs randomness
/// the kernel doesn't have this early in boot, and mke2fs waited seconds for it.
fn format(dev: &str) -> io::Result<()> {
    let out = crate::reap::output(Command::new("/sbin/mke2fs").args([
        "-q",
        "-F",
        "-t",
        "ext4",
        "-J",
        "size=16",
        "-O",
        "^metadata_csum",
        "-E",
        "lazy_itable_init=1,nodiscard,hash_seed=67726176-6974-6f6e-0000-000000000001",
        "-U",
        "67726176-6974-6f6e-0000-000000000002",
        "-m",
        "0",
        dev,
    ]))?;
    if !out.status.success() {
        return Err(io::Error::other(format!("formatting {dev}: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(())
}

pub fn rootfs(id: &str) -> io::Result<PathBuf> {
    let ok = !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !ok {
        return Err(io::Error::other(format!("invalid container id `{id}`")));
    }
    Ok(Path::new(CONTAINERS).join(id).join("rootfs"))
}

/// Mount or unpack `layers` (sha256 digests, lowest first) into the container's root.
/// When a read-only EROFS image disk (`/dev/vdb`) is attached alongside `/dev/vda`,
/// mounts `overlayfs` directly (`lowerdir` on `/dev/vdb`, `upperdir` on `/dev/vda`) with
/// zero layer unpacking; otherwise falls back to unpacking blobs into `rootfs`.
pub fn prepare(id: &str, layers: &[String], fork_from: Option<&str>) -> io::Result<(u64, bool)> {
    let disk = on_disk()?;
    let root = rootfs(id)?;
    let base = root.parent().ok_or_else(|| io::Error::other("missing container base dir"))?;
    if disk {
        if let Some(src_id) = fork_from {
            let src_root = rootfs(src_id)?;
            let src_base = src_root.parent().ok_or_else(|| io::Error::other("missing source container base dir"))?;
            if !base.exists() && src_base.is_dir() {
                fs::rename(src_base, base)?;
                let _ = fs::remove_dir_all(base.join("work"));
            }
        }
    }
    let marker = base.join("image");
    let upper = base.join("upper");
    let wanted = layers.join("\n");

    if disk && root.is_dir() && !upper.is_dir() && fs::read_to_string(&marker).is_ok_and(|m| m == wanted) {
        let path = root.to_string_lossy();
        crate::linux::mount_with(&path, &path, "none", libc::MS_BIND, None)?;
        return Ok((0, true));
    }

    if disk && Path::new(IMAGE_DISK).exists() {
        invalidate_block_cache(IMAGE_DISK);
        if is_erofs(IMAGE_DISK) {
            let lower = base.join("lower");
            let work = base.join("work");
            let reused = upper.is_dir() && fs::read_to_string(&marker).is_ok_and(|m| m == wanted);
            if !reused {
                let _ = fs::remove_file(&marker);
                let _ = umount(&root);
                let _ = umount(&lower);
                if upper.exists() {
                    fs::remove_dir_all(&upper)?;
                }
                if work.exists() {
                    fs::remove_dir_all(&work)?;
                }
                if root.exists() {
                    let _ = fs::remove_dir_all(&root);
                }
            }
            fs::create_dir_all(&lower)?;
            fs::create_dir_all(&upper)?;
            fs::create_dir_all(&work)?;
            fs::create_dir_all(&root)?;

            crate::linux::mount_with(
                IMAGE_DISK,
                &lower.to_string_lossy(),
                "erofs",
                libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV,
                None,
            )
            .map_err(|e| io::Error::other(format!("mounting {IMAGE_DISK}: {e}")))?;

            let opts = format!("lowerdir={},upperdir={},workdir={}", lower.display(), upper.display(), work.display());
            crate::linux::mount_with("overlay", &root.to_string_lossy(), "overlay", 0, Some(&opts))
                .map_err(|e| io::Error::other(format!("mounting overlay: {e}")))?;

            for (dir, mode) in [("proc", 0o555), ("sys", 0o555), ("dev", 0o755), ("tmp", 0o1777), ("etc", 0o755)] {
                let p = root.join(dir);
                if fs::symlink_metadata(&p).is_err() {
                    fs::create_dir_all(&p)?;
                    set_mode(&p, mode)?;
                }
            }
            if !reused {
                fs::write(&marker, &wanted)?;
                if let Ok(dir) = File::open(CONTAINERS) {
                    // SAFETY: syncfs(2) on an open directory fd.
                    unsafe {
                        let _ = libc::syncfs(dir.as_raw_fd());
                    }
                }
            }
            return Ok((0, reused));
        }
    }

    mount_blobs()?;
    let _ = fs::remove_file(&marker);
    if root.exists() {
        let _ = umount(&root);
        let _ = fs::remove_dir_all(&root);
    }
    fs::create_dir_all(&root)?;
    let path = root.to_string_lossy();
    if disk {
        // Entering the container moves its root to `/`, which needs a mount
        // point: bind the folder onto itself.
        crate::linux::mount_with(&path, &path, "none", libc::MS_BIND, None)?;
        set_mode(&root, 0o755)?;
    } else {
        crate::linux::mount_with("tmpfs", &path, "tmpfs", libc::MS_NOSUID | libc::MS_NODEV, Some("mode=0755,size=90%"))?;
    }

    let mut files = 0;
    for digest in layers {
        let hex = digest
            .strip_prefix("sha256:")
            .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or_else(|| io::Error::other(format!("bad layer digest `{digest}`")))?;
        let blob = Path::new(BLOBS).join("sha256").join(hex);
        files += unpack_layer(&blob, &root).map_err(|e| io::Error::other(format!("layer {}: {e}", &digest[..19.min(digest.len())])))?;
    }

    for (dir, mode) in [("proc", 0o555), ("sys", 0o555), ("dev", 0o755), ("tmp", 0o1777), ("etc", 0o755)] {
        let p = root.join(dir);
        if fs::symlink_metadata(&p).is_err() {
            fs::create_dir_all(&p)?;
            set_mode(&p, mode)?;
        }
    }
    if disk {
        // Get the unpacked files and the marker onto the disk before the
        // container runs: ext4 holds new data in memory for up to 30 s, and
        // a VM powered off before then would come back with an empty marker
        // (and unpack again over the container's changes).
        fs::write(&marker, &wanted)?;
        let dir = File::open(CONTAINERS)?;
        // SAFETY: syncfs(2) on a descriptor we own.
        if unsafe { libc::syncfs(dir.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let _ = fs::write("/proc/sys/vm/drop_caches", b"1\n");
    }
    Ok((files, false))
}

/// Flush dirty container filesystem pages and ext4 journals to `/dev/vda` and `/dev/vdc`
/// before host APFS `clonefile`.
pub fn sync_containers() {
    if let Ok(dir) = File::open(CONTAINERS) {
        // SAFETY: syncfs(2) on an open directory fd.
        unsafe {
            let _ = libc::syncfs(dir.as_raw_fd());
        }
    }
    if Path::new(CACHE_MNT).is_dir()
        && let Ok(cdir) = File::open(CACHE_MNT)
    {
        // SAFETY: syncfs(2) on an open directory fd.
        unsafe {
            let _ = libc::syncfs(cdir.as_raw_fd());
        }
    }
    // SAFETY: sync(2) flushes remaining kernel block buffers.
    unsafe {
        libc::sync();
    }
}

/// Mount the container's volumes, cache disk, tmpfs mounts, and write its network files.
/// Returns whether the guest's container DNS resolver (`127.0.0.11:53`) is active.
pub fn finish(
    id: &str,
    mounts: &[graviton_proto::GuestMount],
    tmpfs: &[graviton_proto::TmpfsMount],
    hostname: &str,
    ip: Option<&str>,
    cache_mount: Option<&str>,
) -> io::Result<bool> {
    let root = rootfs(id)?;
    if let Some(target_path) = cache_mount
        && ensure_cache_disk()?
    {
        let rel = clean(Path::new(target_path)).ok_or_else(|| io::Error::other(format!("bad cache mount target `{target_path}`")))?;
        let target = root.join(rel);
        fs::create_dir_all(&target)?;
        let _ = set_mode(&target, 0o777);
        crate::linux::mount_with(CACHE_MNT, &target.to_string_lossy(), "none", libc::MS_BIND, None)
            .map_err(|e| io::Error::other(format!("binding {CACHE_MNT} at {target_path}: {e}")))?;
    }
    for m in mounts {
        let rel = clean(Path::new(&m.target)).ok_or_else(|| io::Error::other(format!("bad mount target `{}`", m.target)))?;
        let target = root.join(rel);
        fs::create_dir_all(&target)?;
        let multi_src = ensure_multi_share().then(|| Path::new(SHARES).join(&m.tag)).filter(|p| p.exists());
        if let Some(src) = multi_src {
            let dst = target.to_string_lossy();
            crate::linux::mount_with(&src.to_string_lossy(), &dst, "none", libc::MS_BIND, None)
                .map_err(|e| io::Error::other(format!("binding {} at {}: {e}", m.tag, m.target)))?;
            let mut remount = libc::MS_BIND | libc::MS_REMOUNT | libc::MS_NOSUID | libc::MS_NODEV;
            if m.read_only {
                remount |= libc::MS_RDONLY;
            }
            let _ = crate::linux::mount_with("", &dst, "none", remount, None);
        } else {
            let mut flags = libc::MS_NOSUID | libc::MS_NODEV;
            if m.read_only {
                flags |= libc::MS_RDONLY;
            }
            crate::linux::mount_with(&m.tag, &target.to_string_lossy(), "virtiofs", flags, None)
                .map_err(|e| io::Error::other(format!("mounting {} at {}: {e}", m.tag, m.target)))?;
        }
    }

    for t in tmpfs {
        let rel = clean(Path::new(&t.target)).ok_or_else(|| io::Error::other(format!("bad tmpfs target `{}`", t.target)))?;
        let target = root.join(rel);
        fs::create_dir_all(&target)?;
        let (flags, data) = graviton_proto::parse_tmpfs_options(&t.options);
        crate::linux::mount_with(
            "tmpfs",
            &target.to_string_lossy(),
            "tmpfs",
            flags as libc::c_ulong,
            (!data.is_empty()).then_some(data.as_str()),
        )
        .map_err(|e| io::Error::other(format!("mounting tmpfs at {}: {e}", t.target)))?;
    }

    let etc = root.join("etc");
    fs::create_dir_all(&etc)?;
    let write = |name: &str, contents: &str| -> io::Result<()> {
        let path = etc.join(name);
        remove_any(&path)?; // images often ship these as symlinks
        fs::write(path, contents)
    };
    write("hostname", &format!("{hostname}\n"))?;
    let named = ip.unwrap_or("127.0.1.1");
    write("hosts", &format!("127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n{named}\t{hostname}\n"))?;

    let dns_active = if (ip.is_some() && Path::new("/sys/class/net/eth1").exists())
        || crate::egress_proxy::is_active()
        || crate::net::is_no_nat_boot()
    {
        match crate::dns::start() {
            Ok(()) => {
                write("resolv.conf", &format!("nameserver {}\n", crate::dns::LISTEN_IP))?;
                true
            }
            Err(err) => {
                eprintln!("graviton-agent: container dns: {err}");
                false
            }
        }
    } else {
        false
    };
    if !dns_active {
        if let Ok(resolv) = fs::read_to_string("/etc/resolv.conf") {
            write("resolv.conf", &resolv)?;
        }
    }
    Ok(dns_active)
}

/// Mount the host's `graviton` multi-directory virtiofs share at `/run/shares`,
/// if attached. Container VMs pack `blobs` plus any `-v` volumes under one
/// `VZMultipleDirectoryShare` so VM snapshots can restore with arbitrary volumes.
fn ensure_multi_share() -> bool {
    static MOUNTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *MOUNTED.get_or_init(|| {
        if fs::create_dir_all(SHARES).is_err() {
            return false;
        }
        crate::linux::mount_with("graviton", SHARES, "virtiofs", libc::MS_NOSUID | libc::MS_NODEV, None).is_ok()
    })
}

fn mount_blobs() -> io::Result<()> {
    if Path::new(BLOBS).join("sha256").is_dir() {
        return Ok(());
    }
    fs::create_dir_all(BLOBS)?;
    if ensure_multi_share() {
        let src = Path::new(SHARES).join("blobs");
        if src.is_dir() {
            crate::linux::mount_with(&src.to_string_lossy(), BLOBS, "none", libc::MS_BIND, None)
                .map_err(|e| io::Error::other(format!("binding the image store: {e}")))?;
            let _ = crate::linux::mount_with(
                "",
                BLOBS,
                "none",
                libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV,
                None,
            );
            return Ok(());
        }
    }
    crate::linux::mount_with("blobs", BLOBS, "virtiofs", libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NODEV, None)
        .map_err(|e| io::Error::other(format!("mounting the image store: {e}")))
}

/// Unpack a tar (gzipped or not) into `dir` (ADD of a local archive).
pub fn unpack_into(archive: &Path, dir: &Path) -> io::Result<u64> {
    unpack_layer(archive, dir)
}

fn unpack_layer(blob: &Path, root: &Path) -> io::Result<u64> {
    let mut file = File::open(blob)?;
    let hint_fd = file.try_clone().ok();
    let mut magic = [0u8; 4];
    let n = file.read(&mut magic)?;
    file.seek(SeekFrom::Start(0))?;
    let reader: Box<dyn Read> = if n >= 2 && magic[..2] == [0x1f, 0x8b] {
        Box::new(GzDecoder::new(BufReader::with_capacity(1 << 20, file)))
    } else if crate::zstd_stream::is_zstd_magic(&magic[..n]) {
        Box::new(crate::zstd_stream::ZstdReader::new(BufReader::with_capacity(1 << 20, file)))
    } else {
        Box::new(BufReader::with_capacity(1 << 20, file))
    };

    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(true);
    archive.set_preserve_ownerships(true);
    archive.set_preserve_mtime(true);
    archive.set_overwrite(true);
    archive.set_unpack_xattrs(false);

    let mut count = 0;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let Some(rel) = clean(&entry.path()?) else { continue };
        let name = rel.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let parent = root.join(rel.parent().unwrap_or(Path::new("")));

        if name == ".wh..wh..opq" {
            // Opaque directory: hide everything lower layers put here.
            if let Ok(children) = fs::read_dir(&parent) {
                for child in children.flatten() {
                    remove_any(&child.path())?;
                }
            }
            continue;
        }
        if let Some(hidden) = name.strip_prefix(".wh.") {
            remove_any(&parent.join(hidden))?;
            continue;
        }

        let kind = entry.header().entry_type();
        if kind.is_character_special() || kind.is_block_special() {
            continue; // /dev comes from the guest
        }
        let dest = root.join(&rel);
        if let Ok(meta) = fs::symlink_metadata(&dest) {
            if meta.is_dir() && !kind.is_dir() {
                fs::remove_dir_all(&dest)?;
            } else if !meta.is_dir() && kind.is_dir() {
                fs::remove_file(&dest)?;
            } else if !meta.is_dir() && kind.is_hard_link() {
                let same_target = entry
                    .link_name()
                    .ok()
                    .flatten()
                    .and_then(|l| clean(&l))
                    .is_some_and(|l| l == rel);
                if !same_target {
                    fs::remove_file(&dest)?;
                }
            }
        }
        entry.unpack_in(root)?;
        count += 1;
    }
    if let Some(hf) = hint_fd {
        // SAFETY: valid open file descriptor; best-effort hint to drop virtiofs blob read cache.
        unsafe {
            let _ = libc::posix_fadvise(hf.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED);
        }
    }
    Ok(count)
}

/// Strip `./` and leading `/`; refuse anything with `..`.
fn clean(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::CurDir | Component::RootDir => {}
            Component::ParentDir | Component::Prefix(_) => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

fn remove_any(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

fn umount(path: &Path) -> io::Result<()> {
    let p = CString::new(path.as_os_str().as_encoded_bytes()).map_err(io::Error::other)?;
    // SAFETY: valid NUL-terminated path.
    if unsafe { libc::umount2(p.as_ptr(), libc::MNT_DETACH) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Drop guest dentry/inode/page cache and re-bind a VirtioFS multi-share directory
/// inside `container` after restoring a warm VM snapshot with a swapped host directory.
pub fn remount_share(id: &str, alias_from: Option<&str>, tag: &str, target_path: &str) -> io::Result<()> {
    let _ = fs::write("/proc/sys/vm/drop_caches", b"3\n");
    if let Some(src_id) = alias_from
        && src_id != id
    {
        let dst_dir = rootfs(id)?.parent().ok_or_else(|| io::Error::other("missing rootfs parent"))?.to_path_buf();
        let src_dir = rootfs(src_id)?.parent().ok_or_else(|| io::Error::other("missing alias rootfs parent"))?.to_path_buf();
        if !dst_dir.exists() && src_dir.exists() {
            let _ = std::os::unix::fs::symlink(&src_dir, &dst_dir);
        }
    }
    let root = rootfs(id)?;
    let rel = clean(Path::new(target_path)).ok_or_else(|| io::Error::other(format!("bad share target `{target_path}`")))?;
    let target = root.join(rel);
    let _ = umount(&target);
    let src = Path::new(SHARES).join(tag);
    fs::create_dir_all(&target)?;
    crate::linux::mount_with(&src.to_string_lossy(), &target.to_string_lossy(), "none", libc::MS_BIND, None)
        .map_err(|e| io::Error::other(format!("re-binding {} at {}: {e}", tag, target_path)))?;
    let _ = fs::write("/proc/sys/vm/drop_caches", b"3\n");
    Ok(())
}

/// Resolve `user[:group]` against the container's /etc/passwd and /etc/group.
pub fn resolve_user(root: &Path, spec: Option<&str>) -> io::Result<(u32, u32, String)> {
    let spec = spec.unwrap_or("").trim();
    let (user, group) = match spec.split_once(':') {
        Some((u, g)) => (u, Some(g)),
        None => (spec, None),
    };
    let passwd = fs::read_to_string(root.join("etc/passwd")).unwrap_or_default();
    let entries: Vec<Vec<&str>> = passwd.lines().map(|l| l.split(':').collect()).filter(|f: &Vec<&str>| f.len() >= 6).collect();

    let (uid, mut gid, home) = if user.is_empty() {
        (0, 0, "/root".to_string())
    } else if let Ok(uid) = user.parse::<u32>() {
        match entries.iter().find(|f| f[2] == user) {
            Some(f) => (uid, f[3].parse().unwrap_or(uid), f[5].to_string()),
            None => (uid, uid, "/".to_string()),
        }
    } else {
        let f = entries
            .iter()
            .find(|f| f[0] == user)
            .ok_or_else(|| io::Error::other(format!("user `{user}` not found in the image's /etc/passwd")))?;
        (f[2].parse().unwrap_or(0), f[3].parse().unwrap_or(0), f[5].to_string())
    };
    if let Some(g) = group.filter(|g| !g.is_empty()) {
        gid = match g.parse::<u32>() {
            Ok(n) => n,
            Err(_) => fs::read_to_string(root.join("etc/group"))
                .unwrap_or_default()
                .lines()
                .map(|l| l.split(':').collect::<Vec<_>>())
                .find(|f| f.len() >= 3 && f[0] == g)
                .and_then(|f| f[2].parse().ok())
                .ok_or_else(|| io::Error::other(format!("group `{g}` not found in the image's /etc/group")))?,
        };
    }
    Ok((uid, gid, home))
}

/// One pre-validated ephemeral mount to attach inside a child's private mount namespace.
pub struct PreparedMount {
    pub src: CString,
    pub dst: CString,
    pub is_tmpfs: bool,
    pub read_only: bool,
}

/// Build a namespace-isolated launcher for `argv` inside container `id`.
///
/// Enters the container's existing PID/mount/UTS/IPC namespaces when `id`
/// already has a live PID-1 init process and no per-exec `mounts` are requested;
/// otherwise starts a fresh PID+mount+UTS+IPC namespace tree.
#[allow(clippy::too_many_arguments)]
pub fn prepare_launch(
    id: &str,
    argv: &[String],
    env: &[String],
    cwd: &str,
    user: Option<&str>,
    hostname: &str,
    tty: bool,
    mounts: Vec<PreparedMount>,
    read_only: bool,
    cap_mask: u64,
    init: bool,
    shm_size_bytes: Option<u64>,
    ulimits: &[graviton_proto::UlimitSpec],
) -> io::Result<crate::ns::PreparedLaunch> {
    let root = rootfs(id)?;
    if !root.join("proc").is_dir() {
        return Err(io::Error::other(format!("container {id} has no root filesystem (prepare it first)")));
    }
    let (uid, gid, home) = resolve_user(&root, user)?;
    if argv.is_empty() {
        return Err(io::Error::other("empty command"));
    }

    let mut merged_env = Vec::with_capacity(env.len() + 2);
    let mut has_home = false;
    let mut has_path = false;
    for pair in env {
        if let Some((k, _)) = pair.split_once('=') {
            has_home |= k == "HOME";
            has_path |= k == "PATH";
            merged_env.push(pair.clone());
        }
    }
    if !has_home {
        merged_env.push(format!("HOME={home}"));
    }
    if !has_path {
        merged_env.push("PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
    }

    let can_enter = mounts.is_empty();
    let (mode, register) = if can_enter {
        if let Some(init_pid) = crate::ns::lookup_init(id) {
            (crate::ns::LaunchMode::Enter { init_pid }, false)
        } else {
            let mode = crate::ns::LaunchMode::Init {
                root: root.to_string_lossy().into_owned(),
                dev_dst: root.join("dev").to_string_lossy().into_owned(),
                hostname: hostname.to_string(),
                mounts: Vec::new(),
                read_only,
                init,
                shm_size_bytes,
            };
            (mode, true)
        }
    } else {
        let mount_specs = mounts
            .into_iter()
            .map(|m| crate::ns::MountSpec {
                src: m.src.to_string_lossy().into_owned(),
                dst: m.dst.to_string_lossy().into_owned(),
                is_tmpfs: m.is_tmpfs,
                read_only: m.read_only,
            })
            .collect();
        let mode = crate::ns::LaunchMode::Init {
            root: root.to_string_lossy().into_owned(),
            dev_dst: root.join("dev").to_string_lossy().into_owned(),
            hostname: hostname.to_string(),
            mounts: mount_specs,
            read_only,
            init,
            shm_size_bytes,
        };
        (mode, false)
    };

    let workdir = if cwd.is_empty() { "/" } else { cwd };
    crate::ns::PreparedLaunch::build(id, mode, argv, &merged_env, workdir, uid, gid, tty, cap_mask, ulimits, register)
}
