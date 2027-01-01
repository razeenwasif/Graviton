<div align="center">

<img src="design/icon-macos.svg" width="96" alt="Graviton icon" />

# Graviton

**Hardware-isolated Linux containers for Apple Silicon — one micro-VM per container, Docker compatible, native macOS & iOS apps.**

[![macOS 15+](https://img.shields.io/badge/macOS-15%2B-000000?style=flat-square&logo=apple&logoColor=white)](https://github.com/razeenwasif/Graviton/releases/latest)
[![iOS 18+](https://img.shields.io/badge/iOS-18%2B-000000?style=flat-square&logo=apple&logoColor=white)](apps/iOS)
[![Apple Silicon](https://img.shields.io/badge/Apple_Silicon-arm64-7A89FF?style=flat-square)](scripts/kernel.config)
[![Built with Rust & SwiftUI](https://img.shields.io/badge/Rust_%2B_SwiftUI-Virtualization.framework-4BC3F7?style=flat-square)](crates/)
[![Latest Release](https://img.shields.io/github/v/release/razeenwasif/Graviton?style=flat-square&color=34D399)](https://github.com/razeenwasif/Graviton/releases/latest)

[Why Graviton](#why-graviton) · [Benchmarks](#measured-performance--footprint) · [Comparison](#how-graviton-compares) · [Installation](#installation) · [Quick Start](#quick-start) · [Architecture](#architecture--capabilities) · [Building from Source](#building-from-source--development)

</div>

---

Graviton runs every Linux container inside its own hardware-virtualized Apple `Virtualization.framework` micro-VM (`objc2-virtualization`). Instead of crowding every container onto a single heavyweight VM, each container gets an isolated custom Linux 6.12 kernel, a pure-Rust PID 1 agent (`603 KiB` initramfs), zero-copy EROFS + APFS-cloned roots, Docker Engine REST API + Compose compatibility, cross-Mac live migration, and native macOS & iOS companion apps.

---

## Why Graviton

- **Per-Container Hardware Isolation:** Every container boots its own dedicated VM with per-container PID/mount/UTS/IPC namespaces — no shared VM kernel between untrusted workloads or CI jobs.
- **Zero-Unpack Storage + Persistent CI Cache Disks:** OCI layers compile once on the host into read-only EROFS disks (`/dev/vdb`) shared across containers underneath an APFS-`clonefile` sparse `ext4` upper layer (`/dev/vda`), plus optional persistent 64 GiB `/dev/vdc` cache disks (`cache_disk` / `save_cache_disk`).
- **Sub-Second Starts & `.vzsave` Warm Snapshots:** A lock-aware per-shape `.vzsave` VM snapshot pool (up to 8 slots per CPU/memory/Rosetta tuple) and warm CI templates (`save_warm_template` / `run_from_warm_template`) with live `remount_share` `/workspace` hot-swapping bypass cold userland setup (`~630 ms` live restore).
- **Live VM Time-Travel, Forking & Teleportation:** Fork running VMs (`grav fork`), export frozen RAM + overlay debug bundles on CI failures (`grav freeze` / `grav attach-frozen`), hibernate branch-bound Compose stacks (`grav stack`), and live-migrate running containers with TCP tunnels between paired Macs (`grav migrate`).
- **Hypervisor X-Ray & Egress Firewall:** Inspect DNS/network/file/process telemetry from the host (`grav xray`) and enforce strict egress allowlists, offline sandboxing, and fault-injection chaos rules (`grav network-policy` / `--egress` / `--chaos-*`).
- **Drop-In Docker API & Compose Compatibility:** Run `compose.yaml` stacks natively (`grav compose`) or point unmodified `docker`, Compose, VS Code Dev Containers, and Testcontainers at `docker.sock` via `eval "$(grav docker-env)"`.
- **Seamless `linux/amd64` via Rosetta:** Transparent x86_64 execution through Apple Rosetta for Linux (`binfmt_misc` with `OCF` flags) whenever `--platform linux/amd64` is used.
- **Native macOS, iOS & AI Integration:** Stratus pitch-black macOS & iOS apps (`⌘K` command palette, [SwiftTerm](https://github.com/migueldeicaza/SwiftTerm) PTY terminal, live stats, Compose Stacks, X-Ray, APNs alerts, WidgetKit widgets, remote paired Macs over pinned TLS), plus an embedded **Baryon AI (`⌥⌘I`)** panel with Touch ID–gated actions and standalone [`graviton-mcp`](docs/status.html) support.

---

## Measured Performance & Footprint

Measured on Apple Silicon macOS (release / guest profile):

| Component / Operation | Measurement | Notes |
|---|---|---|
| **Custom arm64 kernel (`vmlinux`)** | **6.8 MiB** | Linux 6.12 compiled from `scripts/kernel.config` with zero loadable modules |
| **Rust guest initramfs (`initrd.img`)** | **~603 KiB** | Static Rust PID 1 `graviton-agent` (no BusyBox, no `mke2fs`) |
| **Sparse writable disk template** | **112 KiB** | Sparse `64 GiB` ext4 image (`empty-disk.gvsp.gz`), APFS CoW cloned per container |
| **Cold VM boot (vsock ready)** | **~270–293 ms** | `~321 ms` full boot-to-poweroff (`boot-check`) |
| **Builder VM spin-up (`4 vCPU, 4 GiB`)** | **~340 ms** | Content-addressed Dockerfile step caching |
| **Warm `.vzsave` template restore** | **~630 ms** | Live RAM restore + dynamic `/workspace` `remount_share` swap |
| **Minimum idle VM RAM** | **64 MiB** | `virtio-balloon` reclaims unused guest memory automatically |

---

## How Graviton Compares

| Capability | **Graviton** | Docker Desktop | OrbStack | Apple `container` |
|---|---|---|---|---|
| **Isolation boundary** | Dedicated micro-VM per container | Single shared Linux VM | Single shared Linux VM | Dedicated micro-VM per container |
| **Per-container rootfs** | Shared EROFS + APFS CoW sparse ext4 | Shared VM overlayfs | Shared VM disk | Per-VM block image |
| **VM RAM snapshot pool & `.vzsave` CI templates** | Built-in (`grav snapshot`, `warm-template`) | No | No | No |
| **Live VM fork / freeze / branch Compose stacks** | Built-in (`fork`, `freeze`, `stack`) | No | No | No |
| **Cross-Mac live migration & TCP tunnels** | Built-in (`grav migrate`, `--host`) | No | No | No |
| **Hypervisor X-Ray telemetry & egress firewall** | Built-in (`grav xray`, `network-policy`) | Limited / Enterprise | Basic | No |
| **Docker Engine REST API & Compose** | `docker.sock` (v1.47) + `grav compose` | Native | Native | No |
| **Native macOS & iOS companion apps** | macOS + iOS + Lock/Home Widgets + Baryon AI | Desktop Electron app | macOS Swift app | CLI only |
| **Rosetta `linux/amd64`** | Automatic via `binfmt_misc` | Rosetta | Rosetta | Rosetta |
| **Cost / License** | Free, open source (Linux kernel GPL-2.0) | Free personal / Paid team | Free personal / Paid pro | Open source |

---

**Requirements:** Apple Silicon (`arm64`) Mac running **macOS 15+** (optional iOS companion requires **iOS 18+**).

---

## Installation

### Disk Image (Signed & Apple-Notarized DMG)

1. Download `Graviton-0.3.0.dmg` from [GitHub Releases](https://github.com/razeenwasif/Graviton/releases/latest).
2. Drag **Graviton.app** into **Applications**.
3. Start the background engine at login:

```bash
/Applications/Graviton.app/Contents/MacOS/grav service install
```

Update anytime from the CLI or in the Mac app (**Settings (`⌘,`) ▸ Updates**):

```bash
grav update          # check GitHub Releases for a newer version
grav update --check  # exit 1 if an update is available (for scripts)
```

### Homebrew Cask

Defined in [`Casks/graviton.rb`](Casks/graviton.rb):

```bash
brew tap razeenwasif/graviton https://github.com/razeenwasif/Graviton
brew install --cask razeenwasif/graviton/graviton
```

### Shell Completions

Generate completions for `zsh`, `bash`, or `fish` (no running daemon required):

```bash
# Zsh
mkdir -p "${ZDOTDIR:-$HOME}/.zsh/completions"
grav completions zsh > "${ZDOTDIR:-$HOME}/.zsh/completions/_grav"

# Bash
grav completions bash > "$(brew --prefix)/etc/bash_completion.d/grav"

# Fish
grav completions fish > ~/.config/fish/completions/grav.fish
```

---

## Quick Start

### Registry Authentication & Image Lifecycle

Log in to Docker Hub, GHCR, or any OCI registry (Bearer or Basic auth) via CLI or **Settings (`⌘,`)**. Usernames live in `~/Library/Application Support/Graviton/registries.json` (`0600`) and credentials stay in your macOS login Keychain.

```bash
grav login ghcr.io
grav login --list
grav pull alpine                           # streams per-layer progress (gzip, zstd, zstd:chunked)
grav tag myapp ghcr.io/me/myapp:1.0        # alias without copying layers
grav push ghcr.io/me/myapp:1.0             # push using saved Keychain credentials
grav save -o myapp.tar.gz myapp            # export image archive (or stdout)
grav load -i myapp.tar.gz                  # import image archive (or stdin)
grav commit web myapp:snapshot             # create a new image from a container's changes
grav logout ghcr.io
```

### Running & Managing Containers

```bash
# Ephemeral interactive shell
grav run -it --rm alpine sh

# Minimal-memory daemonized web server with port forwarding and bind mount
grav run -d --name web --memory 64 -p 8080:8000 -v ~/site:/srv python:3.13-slim \
    python3 -m http.server 8000 --directory /srv
curl localhost:8080

# Hardened container on an isolated network with egress allowlist
grav run -d --name worker --read-only --cap-drop ALL --tmpfs /tmp --init \
    --network app-net --egress allow:api.github.com alpine sleep 3600

# Inspect, execute, fork, freeze, pause, and clean up
grav ps -a
grav logs -f web
grav exec -it web sh
grav stats web                             # live CPU, memory, network, PIDs (--no-stream, --format json)
grav top web
grav ls web /srv
grav cat web /etc/os-release
grav cp ./config.json web:/srv/            # copy local file/dir in (or `-` for tar stream)
grav cp web:/srv/config.json ./config-out.json
grav fork web web-canary                   # live-fork disk + running state
grav freeze web -o web-debug.tar.gz        # export frozen VM + overlay + /workspace bundle
grav xray web                              # inspect hypervisor DNS/net/file/proc telemetry
grav inspect web
grav pause web && grav unpause web
grav stop web && grav rm web
```

### Building Images (`grav build`)

Builds execute in a dedicated builder VM (`4 vCPU, 4 GiB`, `~340 ms` startup) with content-addressed step caching:

```bash
grav build -t myapp .
grav build -f docker/Dockerfile --build-arg PY=3.12 --target deps .
grav build --secret id=token,env=API_TOKEN -t myapp .
grav build --platform linux/arm64,linux/amd64 -t ghcr.io/me/myapp:1.0 .
```

**Supported Dockerfile instructions & features:**  
`FROM` (multi-stage, `AS`, `ARG`s in `FROM`), `RUN` (`<<EOF` / `<<-EOF` heredocs, `#!` shebangs, inline shell heredocs, `--mount=type=cache|secret|bind|tmpfs`), `COPY` & `ADD` (local contexts, tarballs, heredocs, `ADD <http(s)://url>` with `--checksum`, wildcards, `--from`, `--chown`, `--chmod`, hard links preserved as tar links), `ONBUILD`, `HEALTHCHECK`, `CMD`, `ENTRYPOINT`, `SHELL`, `ENV`, `ARG`, `WORKDIR`, `USER`, `EXPOSE`, `LABEL`, `VOLUME`, `STOPSIGNAL`, and `.dockerignore`.  
*(Not yet supported: Git repository build URLs.)*

### Docker Compose Stacks (`grav compose`)

Run multi-service stacks from `compose.yaml` / `docker-compose.yml` (with automatic `compose.override.yaml`, multiple `-f` files, YAML merge keys `<<:`, `.env` + `env_file`, `${VAR}` interpolation, `--profile`, `build:`, named & bind volumes, `ports`, `cpus` / `mem_limit` / `deploy.resources.limits`, and topological `depends_on` including `service_started`, `service_completed_successfully`, and `service_healthy`):

```bash
grav compose up -d [--build] [--force-recreate]
grav compose ps -a
grav compose ls
grav compose logs -f api
grav compose config [--json]
grav compose down -v
```

Both the macOS and iOS apps group Compose services into collapsible **Stacks** with one-click Start, Stop, and Restart actions, and `grav stack` lets you hibernate and thaw stateful Compose stacks across Git branch switches.

### Docker Engine REST API (`docker.sock`)

`gravitond` exposes a Docker Engine REST API v1.47 Unix socket at `~/Library/Application Support/Graviton/docker.sock` (override with `--docker-socket` / `$GRAVITON_DOCKER_SOCKET`, or disable with `--no-docker-socket`), enabling standard tools (`docker`, Compose, VS Code Dev Containers, Testcontainers, and Docker SDKs):

```bash
eval "$(grav docker-env)"   # exports DOCKER_HOST and DOCKER_BUILDKIT=0
docker ps -a
docker run --rm --label devcontainer.local_folder="$PWD" -v "$PWD":/workspace alpine:3.22 uname -a
```

Covers classic `POST /build` (`Builder-Version: 1`), `/_ping`, `/version`, `/info`, `/system/df`, `/events`, `/containers/*`, `/exec/*`, `/images/*` (including OCI metadata labels), `/volumes/*`, and `/networks/*`.

### Disk & VM Snapshot Management

```bash
grav df                         # breakdown of images, container disks, build cache, and snapshots
grav rmi alpine                 # refuses to remove images referenced by containers
grav prune                      # prune unreferenced build cache, snapshots, and ci-workspaces
grav prune --images
grav prune -a --dry-run

grav snapshot status            # inspect cached .vzsave VM snapshots
grav snapshot warm              # pre-warm snapshot slots
grav snapshot clear             # drop cached snapshots (or disable via GRAVITON_NO_SNAPSHOTS=1)
grav warm-template ls           # inspect CI warm-to-commit .vzsave templates
```

---

## Architecture & Capabilities

### VM, Kernel & Storage

- **Custom Kernel & Rust Agent:** `scripts/build-kernel.sh` builds a zero-module `Linux 6.12` arm64 kernel (`scripts/kernel.config`, `6.8 MiB`) with `virtio`, `vsock`, `virtiofs`, `ext4`, `erofs`, `overlayfs`, `virtio-balloon`, `page_reporting`, and `binfmt_misc` compiled in. `initrd.img` (`~603 KiB`) contains only the statically linked Rust `graviton-agent` binary as `/init`, handling pure-Rust `AF_PACKET` DHCPv4 + `NETLINK_ROUTE` networking, namespace setup, and zombie reaping (`PID 1`) without BusyBox or `mke2fs`.
- **Adaptive Memory (`virtio-balloon`):** `gravitond` samples each container every 2 s and reclaims idle guest memory, leaving 80 MiB spare up to a 1 GiB limit, plus an eighth of anything above that (720 MiB for a 6 GiB CI job). A guest that runs short gets its whole limit back on the next sample, and isn't reclaimed again until it has had 30 s of headroom. A burst right after an idle spell can still be slow for up to about 2 s.
- **Shared EROFS + `overlayfs` Storage & `/dev/vdc` Cache Disks:** OCI image layers compile once on the host (`crates/gravitond/src/erofs.rs`) into read-only uncompressed EROFS v1 images attached as `/dev/vdb`, mounted underneath an APFS-`clonefile`-cloned sparse `ext4` writable upper disk (`empty-disk.gvsp.gz`, `112 KiB`, up to `$GRAVITON_DISK_GIB`, default `64 GiB`) as `/dev/vda`. Containers can also attach an optional read-write `/dev/vdc` sparse ext4 cache disk (`cache_disk` / `cache_mount` on `RunSpec` and `RunFromWarmTemplate`, auto-formatted with `0777` permissions and persisted via `save_cache_disk` APFS CoW cloning).
- **Snapshot Pool, `.vzsave` Warm CI Templates & Rosetta:** `gravitond` maintains up to 8 identity-unique `.vzsave` VM slots per `(cpus, memory, rosetta)` shape, restoring saved VM memory while dynamically re-binding `-v` directory shares, syncing UTC clocks, and invalidating stale block caches. CI warm templates (`save_warm_template` / `run_from_warm_template`) reuse the same `.vzsave` state + `/workspace` `remount_share` swap (`~630 ms` live restore). Installing Apple Rosetta for Linux (`softwareupdate --install-rosetta`) enables `--platform linux/amd64` containers via `VZLinuxRosettaDirectoryShare` and `binfmt_misc` (`OCF` flags).
- **Multi-Mac Remote Workspaces:** Over pinned TLS (`remote.rs`), paired hosts accept tar-slip/symlink/device-validated workspace uploads (`upload_workspace`, `remove_workspace`) under `ci-workspaces/` and canonicalized artifact downloads (`download_artifact`), pruned after 24 hours by `grav prune`.
- **macOS VM Pool `.vzsave` Hibernation & Host RAM Budget Gate:** `gravitond` manages isolated `terminal-mac` macOS VM slots (`mac_vm.rs`) with a 60s idle sweeper (`GRAVITON_MACVM_IDLE_HIBERNATE_SECS`, default `300`s) that suspends idle slots to `.vzsave` while preserving active lease metadata for transparent resume, and enforces a combined host VM RAM budget (`ram_budget.rs`, `GRAVITON_RAM_BUDGET_MIB`, default `11264` MiB on `<= 16 GiB` Macs) across Linux containers, `terminal-mac` slots, and running Parallels VMs by hibernating idle slots before booting new VMs.
- **Parallels-Free Windows 11 ARM64 VM (`grav win`):** `gravitond` manages a headless Windows 11 ARM64 VM (`win_vm.rs`) on Apple Silicon `Hypervisor.framework` (`qemu-system-aarch64 -M virt,highmem=on -accel hvf`) with EDK2 UEFI, NVMe + `virtio-gpu-pci` (`1280×800`), `virtio-net-pci`, `zstd`-compressed idle hibernate/resume (`state.qvm.zst`, `GRAVITON_WINVM_IDLE_SUSPEND_SECS`, default `180`s / 3m, `0 B` host RAM while suspended; idle `virtio-balloon` shrinking disabled by default on Apple Silicon HVF), hypervisor-level QMP `screendump` & USB-HID `input-send-event`, and full coordination under `ram_budget.rs`.
- **Native Linux ARM64 VMs (`grav linux`):** `gravitond` manages persistent UEFI Linux ARM64 VMs (`linux_vm.rs`, e.g. Arch Linux ARM64) directly on `graviton-vmm` (`Virtualization.framework`) with Apple Rosetta (`VZLinuxRosettaDirectoryShare` + `binfmt_misc` for x86_64 binaries), active `virtio-balloon` idle reclamation, fingerprint-checked `.vzsave` idle hibernation (default `600`s, skipped while SSH sessions are active), direct `AF_VSOCK` port-22 loopback SSH forwarding (`grav linux ssh` locally or over `-J` on remote hosts), toggleable headless vs `virtio-gpu` display (`grav linux display --gui WxH | --headless`), and coordination under `ram_budget.rs`.

### Networking & Security

- **Container & User-Defined Networks:** Containers connect by default to the `graviton` bridge and can create/attach user-defined L2-isolated bridge networks without restarting running containers:

  ```bash
  grav network create app-net
  grav network connect app-net web
  grav network disconnect app-net web
  grav network ls
  grav network rm app-net
  ```

- **Scoped DNS & Port Publishing:** The guest DNS resolver (`127.0.0.11:53`) resolves containers and Compose service names/aliases (`<name>`, `<name>.graviton`) strictly within shared network boundaries, falling back to NAT DNS upstream. Publish TCP/UDP ports via `-p [IP:]HOST:CONTAINER[/tcp|udp]` (default `127.0.0.1`).
- **Egress Firewall & Fault Injection (`grav network-policy`):** Enforce per-container host-side egress rules (`unrestricted`, `offline`, or `allow:host1,*.host2,10.0.0.0/8`) and deterministic latency, jitter, packet-loss, or bandwidth-cap policies live or at launch.
- **Runtime Hardening:** Supports `--read-only` rootfs, `--cap-drop` / `--cap-add`, `--tmpfs`, `--shm-size`, `--ulimit`, `--init` (`docker-init`), `HEALTHCHECK` (`--health-*` / `--no-healthcheck`), PID/mount/UTS/IPC namespace isolation, `--restart no|on-failure|always` (exponential backoff `1s`–`60s`), bounded rotating logs (`10 MiB`), and compacted stats history.

### Remote Macs & iOS Companion

Drive any Apple Silicon Mac running **Graviton.app** from another Mac (`grav --host` / Mac Host menu) or the **Graviton** iPhone app over certificate-pinned TLS (`_graviton._tcp` over Bonjour, TCP port `7843`):

**On the server Mac:**

```bash
xattr -dr com.apple.quarantine /Applications/Graviton.app   # if downloaded manually
/Applications/Graviton.app/Contents/MacOS/grav service install --remote
/Applications/Graviton.app/Contents/MacOS/grav pair           # prints code, fingerprint, and QR/URL
```

**On the client Mac:**

```bash
grav hosts add build-mac.local ABCD-EFGH --name studio      # or paste graviton://pair link
grav --host studio ps -a
grav hosts use studio                                         # set default host (`local` switches back)
grav hosts update studio 10.0.0.12                           # refresh saved endpoint/Bonjour metadata
grav hosts
grav offload status                                           # battery-aware remote offloading
grav devices                                                  # inspect/revoke paired devices on server
```

On iOS, pair by Bonjour discovery, manual host + code, `graviton://pair` link, or QR camera scan. The phone pins the Mac's TLS certificate and stores auth tokens in Keychain (`gravitond` stores only salted hashes). The iOS app provides Containers, Logs, Shell, Stats, Files, Inspect, an Activity feed (`events.jsonl`), APNs push notifications (`grav push setup|status|test`), and Home Screen (`small`, `medium`, `large`) + Lock Screen (`circular`, `rectangular`, `inline`) WidgetKit widgets backed by App Group `group.dev.graviton.shared` and `graviton://` deep links (`graviton://containers`, `graviton://container/<id>`, `graviton://images`, `graviton://resources`, `graviton://activity`, `graviton://hosts`).

To build `GravitonIOS` for your own device, set `GRAVITON_TEAM_ID` in `apps/Config/Signing.local.xcconfig` (`cp apps/Config/Signing.local.xcconfig.example apps/Config/Signing.local.xcconfig`):

```bash
cd apps && xcodegen generate
xcodebuild -project Graviton.xcodeproj -scheme GravitonIOS -destination generic/platform=iOS \
    -allowProvisioningUpdates -skipPackagePluginValidation build
xcrun devicectl device install app --device DEVICE_ID path/to/Graviton.app
```

### Optional AI Assistant

GravitonMac includes an **Ask Baryon (`⌥⌘I`)** panel that connects over a private `0600` Unix socket (authenticated with a per-turn 64-hex token) to a local **Baryon** assistant (`~/Applications/Baryon.app`, bundle ID `dev.razeen.lyra`) if installed. It exposes **31 tools** covering engine status, container/stack lifecycle, exec, logs, stats, file transfer, image builds/registry ops, volumes, networks, snapshots, and disk pruning — with automatic secret redaction in `inspect` responses and a tiered Touch ID (`LocalAuthentication`) approval policy for state-mutating or destructive operations.

---

## Repository Layout

```text
crates/
  graviton-proto    Wire protocol (JSON-lines control API, guest vsock channel, binary terminal & archive framing)
  graviton-core     Image references, Compose parser & dependency planner, engine store, paths
  graviton-image    OCI registry client (multi-arch index, gzip/zstd/zstd:chunked), blob store, Dockerfile parser
  graviton-vmm      VM configuration + Virtualization.framework hypervisor backend
  graviton-agent    Static Linux PID 1 guest agent (EROFS/overlayfs mount, namespaces, netlink/DHCPv4, builder)
  gravitond         Engine daemon (control API, Docker Engine REST v1.47 API, TLS remote host, snapshot/balloon loops)
  grav              CLI client
apps/
  project.yml       XcodeGen specification -> Graviton.xcodeproj
  Config/           Release, iOS, and local signing xcconfig templates
  GravitonKit/      Shared Swift package (models, socket/TLS client, demo engine, design tokens)
  Shared/           Cross-platform SwiftUI views and SwiftTerm terminal integration
  Mac/              macOS app (menu bar, Stratus UI, command palette, containers, compose stacks, builds, volumes, networks, AI panel)
  iOS/              iOS companion app (remote hosts, shell, stats, files, activity, APNs push alerts, deep links)
  Widget/           macOS & iOS WidgetKit extension (runtime status, container KPIs, Lock Screen widgets)
scripts/
  build-kernel.sh   Builds slim custom Linux 6.12 arm64 kernel inside Graviton and caches it
  kernel.config     Zero-module minimal arm64 kernel Kconfig
  build-guest.sh    Builds guest initrd.img, GVSP ext4 template, and bundles custom or --alpine kernel
  dev-gravitond.sh  Builds, signs (virtualization entitlement), and runs gravitond + boot-check
  install-launch-agent.sh  Installs/uninstalls gravitond LaunchAgent
  deploy-remote.sh  Deploys signed gravitond/grav/guest artifacts to a paired or local Mac
  release.sh        Builds, hardens, signs, notarizes, staples, and packages DMG/ZIP releases
Casks/
  graviton.rb       Homebrew Cask definition
design/             Graviton-cube app icon and menu bar vector sources + generator script
docs/               Architecture & live status dashboard
```

---

## Building from Source & Development

### Guest & Daemon

```bash
scripts/build-guest.sh              # builds initramfs + GVSP template; uses cached custom kernel (or --custom / --alpine)
scripts/dev-gravitond.sh            # builds, signs with com.apple.security.virtualization, and runs gravitond
scripts/dev-gravitond.sh --demo     # serves demo fixture data without booting VMs
```

Run a bare guest VM sanity check:

```bash
scripts/dev-gravitond.sh boot-check            # boots guest and runs `/init --uname`
scripts/dev-gravitond.sh boot-check --rosetta  # verifies Rosetta binfmt_misc registration
scripts/dev-gravitond.sh boot-check --snapshot # benchmarks VM snapshot save + restore
```

Console logs are written to `~/Library/Application Support/Graviton/vms/boot-check/console.log`.  
Default daemon sockets live at `~/Library/Application Support/Graviton/gravitond.sock` (`$GRAVITON_SOCKET`) and `docker.sock` (`$GRAVITON_DOCKER_SOCKET`).

### Apps & Tests

```bash
cd apps && xcodegen generate && open Graviton.xcodeproj
```

> **Note:** SwiftTerm is pinned to `1.11.2` (CoreText renderer). `xcodebuild` invocations require `-skipPackagePluginValidation` for SwiftTerm's version plugin.

Run tests:

```bash
cargo test --workspace --locked
swift test --package-path apps/GravitonKit
GRAVITON_LIVE=1 swift test --package-path apps/GravitonKit   # drives a live local gravitond
```

Deploy updated binaries/guest artifacts from source to `local` or another paired Mac without cutting a full release:

```bash
scripts/deploy-remote.sh studio --guest
scripts/deploy-remote.sh local --guest
```

### Wire Protocol

Clients communicate with `gravitond` over the Unix socket or pinned TLS using newline-delimited JSON (`crates/graviton-proto` matched by `GravitonKit/Wire.swift`):

```json
{"method":"logs","params":{"id":"api-gateway","tail":3}}
{"type":"logs","data":[{"seq":1282,"timestamp_ms":1762761600000,"level":"info","message":"..."}]}
```

- **Interactive PTY streams** switch to binary framing after `attached`: a 1-byte kind (`0` data, `1` resize, `2` EOF, `3` exit code), a big-endian `u32` length, and payload.
- **Archive transfers** (`get_archive` / `put_archive`) stream raw tar data across the same Unix socket or TLS connection without buffering through intermediate storage.

---

## Releasing & Licensing Notes

`scripts/release.sh` produces a hardened, Developer ID signed, Apple-notarized, and stapled `Graviton.app` alongside `dist/Graviton-<version>.dmg`, `.zip`, and `SHA256SUMS.txt`.

One-time release setup:

1. Ensure a **Developer ID Application** certificate is present in your login Keychain.
2. Configure your team ID in `apps/Config/Signing.local.xcconfig` (`cp apps/Config/Signing.local.xcconfig.example apps/Config/Signing.local.xcconfig`).
3. Store a `notarytool` keychain profile:

```bash
xcrun notarytool store-credentials graviton-notary --apple-id YOUR_APPLE_ID --team-id YOUR_TEAM_ID
```

Build release artifacts:

```bash
scripts/release.sh                # full Developer ID sign + notarize + staple + DMG/ZIP
scripts/release.sh --no-notarize  # Developer ID signing only
scripts/release.sh --adhoc        # local pipeline check without certificates
```

- **Guest kernel attribution:** The bundled guest kernel (`vmlinux`) is Linux 6.12 licensed under **GPL-2.0**. Source URLs and build recipe details are shipped inside the app bundle at `Contents/Resources/guest/SOURCES.txt`.
- **Distribution:** `Graviton.app` is currently built for **Developer ID** distribution without the macOS App Sandbox so the app can talk directly to `gravitond.sock` in `~/Library/Application Support/Graviton`.

---

## Backlog

- **iOS TestFlight distribution** (`GravitonIOS` via App Store Connect).
- **BuildKit remote cache** (`--cache-from` / `--cache-to` for OCI registry build caching).
- **Live resource updates** (hot `--cpus` and `--memory` adjustments on running containers).
- **Baryon assistant tool parity** (`grav network`, `--shm-size`, and `--ulimit` parameters).
- **App Sandbox & XPC service** for optional Mac App Store distribution.
