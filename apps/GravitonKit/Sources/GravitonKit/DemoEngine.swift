import Foundation

/// In-process engine with the same sample data as `Store::demo()` in Rust.
/// CPU and memory drift a little and api-gateway keeps logging, so the UI
/// looks alive without a daemon.
public actor DemoEngine: EngineService {
    private var list: [Container]
    private var logLines: [String: [LogLine]]
    private var imageList: [ImageInfo]
    private var volumeList: [VolumeInfo]
    private var networkList: [UserNetwork]
    private var loginsList: [RegistryLoginInfo] = [
        RegistryLoginInfo(registry: "ghcr.io", username: "demo")
    ]
    /// Pretend build cache, for the Clean Up sheet.
    private var cacheSteps: UInt32 = 23
    private var cacheBytes: UInt64 = 412 << 20
    private var tick = 0
    private var policies: [String: ContainerNetworkPolicy] = [:]
    private var xrayEnabled: Set<String> = []
    private static let macVmHost = "demo-mac"
    private static let macVmBaseImage = "terminal-mac"
    private static let macVmLimit = 2
    private var macVmSlots: [MacVmSlot]

    public init() {
        let now = UInt64(Date.now.timeIntervalSince1970)
        macVmSlots = [
            Self.demoMacVm(named: "terminal-mac-01", status: .running, now: now,
                           leaseId: "demo-blazar", spec: .init(threadId: "blazar", owner: "Blazar thread")),
            Self.demoMacVm(named: "terminal-mac-02", status: .available, now: now),
        ]
        let mib: UInt64 = 1024 * 1024
        func tcp(_ h: UInt16, _ c: UInt16) -> PortMapping { PortMapping(hostPort: h, containerPort: c, protocol: .tcp) }
        func make(_ id: String, _ name: String, _ image: String, up: (UInt64, Double, UInt64)?, exit: Int32? = nil,
                  ports: [PortMapping] = [], mounts: [Mount] = [], ip: String? = nil,
                  project: String? = nil, service: String? = nil, health: HealthStatus? = nil) -> Container {
            Container(id: id, name: name, image: image, status: up == nil ? .exited : .running, exitCode: exit,
                      ports: ports, mounts: mounts, ipAddress: ip, cpuPercent: up?.1, memoryBytes: up.map { $0.2 * mib },
                      memoryLimitBytes: 1024 * mib, createdAt: now - 4 * 3600, startedAt: up.map { now - $0.0 },
                      project: project, service: service, health: health)
        }
        list = [
            make("a3f9c2e81b07", "api-gateway", "storefront/api:0.4.2", up: (11_520, 12.4, 412), ports: [tcp(8080, 80)],
                 mounts: [Mount(source: "~/code/storefront", target: "/app", readOnly: false)], ip: "192.168.64.4",
                 project: "storefront", service: "api"),
            make("5d10e7b3c4aa", "postgres", "postgres:17-alpine", up: (11_520, 3.1, 286), ports: [tcp(5432, 5432)],
                 mounts: [Mount(source: "pgdata", target: "/var/lib/postgresql/data", readOnly: false)], ip: "192.168.64.2",
                 project: "storefront", service: "postgres", health: .healthy),
            make("9be2041f6d33", "redis-cache", "redis:7.4", up: (11_520, 0.6, 24), ports: [tcp(6379, 6379)], ip: "192.168.64.3",
                 project: "storefront", service: "redis"),
            make("c71a88e09f12", "web", "node:22-slim", up: (2_460, 7.8, 538), ports: [tcp(3000, 3000)],
                 mounts: [Mount(source: "~/code/storefront/web", target: "/srv", readOnly: false)], ip: "192.168.64.5",
                 project: "storefront", service: "web"),
            make("e4c5d6f7a8b9", "worker", "storefront/worker:0.4.2", up: nil, exit: 0,
                 project: "storefront", service: "worker"),
            make("1f2e3d4c5b6a", "minio", "minio/minio:latest", up: nil, exit: 137, ports: [tcp(9000, 9000), tcp(9001, 9001)]),
        ]

        func img(_ repo: String, _ tag: String, _ mb: UInt64, _ arch: String, _ used: UInt32) -> ImageInfo {
            let qualified = repo.contains(".") ? repo : (repo.contains("/") ? "docker.io/\(repo)" : "docker.io/library/\(repo)")
            return ImageInfo(reference: "\(qualified):\(tag)", repository: repo, tag: tag, digest: "sha256:" + String(repo.utf8.reduce(UInt64(5381)) { ($0 &* 33) &+ UInt64($1) } & 0xffff_ffff_ffff, radix: 16),
                             sizeBytes: mb * mib, architecture: arch, usedBy: used)
        }
        imageList = [
            img("storefront/api", "0.4.2", 84, "arm64", 1), img("storefront/worker", "0.4.2", 79, "arm64", 1),
            img("postgres", "17-alpine", 274, "arm64", 1), img("redis", "7.4", 117, "arm64", 1),
            img("node", "22-slim", 221, "arm64", 1), img("minio/minio", "latest", 162, "arm64", 1),
            img("python", "3.13-slim", 146, "arm64", 0), img("ubuntu", "24.04", 101, "amd64", 0),
            img("ghcr.io/astral-sh/uv", "0.9", 38, "arm64", 0),
        ]

        volumeList = [
            VolumeInfo(name: "pgdata", path: "~/Library/Application Support/Graviton/volumes/pgdata", sizeBytes: 184 * mib, fileCount: 412, createdAt: now - 4 * 3600),
            VolumeInfo(name: "redis-snapshots", path: "~/Library/Application Support/Graviton/volumes/redis-snapshots", sizeBytes: 18 * mib, fileCount: 14, createdAt: now - 26 * 3600),
            VolumeInfo(name: "model-cache", path: "~/Library/Application Support/Graviton/volumes/model-cache", sizeBytes: 642 * mib, fileCount: 83, createdAt: now - 72 * 3600),
        ]

        networkList = [
            UserNetwork(
                id: "graviton",
                name: "graviton",
                driver: "L2 switch + NAT",
                internalOnly: false,
                builtin: true,
                createdAt: now - 7 * 24 * 3600,
                containers: ["api-gateway", "postgres", "redis-cache", "web", "worker", "minio"]
            ),
            UserNetwork(
                id: "demo-storefront-backend",
                name: "storefront_backend",
                driver: "bridge",
                internalOnly: false,
                builtin: false,
                createdAt: now - 4 * 3600,
                labels: ["com.docker.compose.project": "storefront"],
                containers: ["api-gateway", "postgres", "redis-cache"]
            ),
        ]

        let t0 = (now - 30) * 1000
        let seed: [(LogLevel, String)] = [
            (.info, "graviton-agent: process started (pid 1 → 27)"),
            (.info, "loading config from /app/config.toml"),
            (.info, "connected to postgres://postgres:5432/storefront"),
            (.info, "connected to redis://redis-cache:6379"),
            (.info, "listening on 0.0.0.0:80"),
            (.info, "GET  /v1/health 200 0.4ms"),
            (.info, "GET  /v1/products?page=1 200 4.1ms"),
            (.info, "GET  /v1/products/8812 200 2.7ms"),
            (.info, "POST /v1/cart 201 9.3ms"),
            (.info, "GET  /v1/cart 200 7.0ms"),
            (.warn, "slow query: SELECT * FROM inventory … (182ms)"),
            (.info, "GET  /v1/products?page=2 200 3.8ms"),
            (.error, "POST /v1/checkout 502 upstream payments timed out after 5000ms"),
            (.info, "retrying payments request (1/3)"),
            (.info, "POST /v1/checkout 200 548ms"),
            (.info, "GET  /v1/orders/30117 200 3.2ms"),
            (.info, "GET  /v1/health 200 0.3ms"),
            (.info, "GET  /v1/products?q=lamp 200 5.6ms"),
        ]
        logLines = ["a3f9c2e81b07": seed.enumerated().map { i, entry in
            LogLine(seq: 1267 + UInt64(i), timestampMs: t0 + UInt64(i) * 1350, level: entry.0, message: entry.1)
        }]
    }

    public func ping() -> UInt32 { 2 }

    public func engineInfo() -> EngineInfo {
        let used = list.compactMap(\.memoryBytes).reduce(0, +) + 1_900 * 1024 * 1024
        return EngineInfo(version: "0.3.0", protocol: 2, kernel: "Linux 6.12 (demo)", arch: "arm64", cpus: 4,
                          memoryBytes: 8 << 30, memoryUsedBytes: used, diskBytes: 64 << 30, diskUsedBytes: 6963 << 20,
                          rosetta: true, hostMemoryUsedBytes: min(8 << 30, (2_800 << 20) + used))
    }

    public func macVmPoolStatus() -> MacVmPoolStatus {
        let running = macVmSlots.count { $0.status == .running }
        return MacVmPoolStatus(
            schemaVersion: 1, host: Self.macVmHost, maxConcurrent: Self.macVmLimit,
            activeCount: running, unmanagedRunning: 0, availableSlots: Self.macVmLimit - running,
            baseImage: Self.macVmBaseImage, baseImageReady: true, slots: macVmSlots
        )
    }

    public func leaseMacVm(_ spec: MacVmLeaseSpec) throws -> MacVmSlot {
        guard macVmPoolStatus().availableSlots > 0 else {
            throw EngineError.daemon("The macOS VM pool is at capacity.")
        }
        let existing: Int?
        let name: String
        if let preferred = spec.preferredName {
            name = preferred
            existing = macVmSlots.firstIndex { $0.vmName == preferred }
        } else if let idle = macVmSlots.firstIndex(where: { $0.status == .available && $0.leaseId == nil }) {
            existing = idle
            name = macVmSlots[idle].vmName
        } else {
            existing = nil
            let used = Set(macVmSlots.map(\.vmName))
            var number = 1
            while used.contains(String(format: "terminal-mac-%02d", number)) { number += 1 }
            name = String(format: "terminal-mac-%02d", number)
        }
        let previous = existing.map { macVmSlots[$0] }
        if let previous, previous.status != .available || previous.leaseId != nil {
            throw EngineError.daemon("VM \(name) is not available.")
        }

        let now = UInt64(Date.now.timeIntervalSince1970)
        let slot = Self.demoMacVm(named: name, status: spec.start ? .running : .available, now: now,
                                  createdAt: previous?.createdAt, leaseId: UUID().uuidString, spec: spec)
        if let existing { macVmSlots[existing] = slot } else { macVmSlots.append(slot) }
        return slot
    }

    public func releaseMacVm(vmName: String, leaseId: String?, destroy: Bool, reset: Bool) throws {
        let index = try macVmIndex(vmName: vmName, leaseId: leaseId)
        if destroy {
            macVmSlots.remove(at: index)
        } else {
            // Demo slots have no disk to reset.
            let slot = macVmSlots[index]
            macVmSlots[index] = Self.demoMacVm(named: vmName, status: .available,
                                               now: UInt64(Date.now.timeIntervalSince1970), createdAt: slot.createdAt,
                                               spec: .init(threadId: "", baseImage: slot.baseImage, cpus: slot.cpus, memoryGib: slot.memoryGib))
        }
    }

    public func controlMacVm(vmName: String, leaseId: String?, action: MacVmControlAction) throws -> MacVmSlot {
        let index = try macVmIndex(vmName: vmName, leaseId: leaseId)
        let slot = macVmSlots[index]
        let status: MacVmStatus
        switch action {
        case .start:
            if slot.status == .running { return slot }
            guard macVmPoolStatus().availableSlots > 0 else {
                throw EngineError.daemon("The macOS VM pool is at capacity.")
            }
            status = .running
        case .stop, .reset:
            status = .available
        case .remove:
            return macVmSlots.remove(at: index)
        }
        let updated = MacVmSlot(
            schemaVersion: slot.schemaVersion, vmName: slot.vmName, host: slot.host, baseImage: slot.baseImage,
            status: status, leaseId: slot.leaseId, threadId: slot.threadId, owner: slot.owner,
            pid: status == .running ? 4201 : nil, cpus: slot.cpus, memoryGib: slot.memoryGib,
            createdAt: slot.createdAt, updatedAt: UInt64(Date.now.timeIntervalSince1970),
            expiresAt: slot.expiresAt, error: nil
        )
        macVmSlots[index] = updated
        return updated
    }

    private func macVmIndex(vmName: String, leaseId: String?) throws -> Int {
        guard let index = macVmSlots.firstIndex(where: { $0.vmName == vmName }) else {
            throw EngineError.daemon("No such macOS VM: \(vmName).")
        }
        guard macVmSlots[index].leaseId == leaseId else {
            throw EngineError.daemon("The VM lease changed. Refresh the pool before retrying.")
        }
        return index
    }

    private static func demoMacVm(named name: String, status: MacVmStatus, now: UInt64,
                                  createdAt: UInt64? = nil, leaseId: String? = nil, spec: MacVmLeaseSpec? = nil) -> MacVmSlot {
        let expiresAt = spec?.ttlSecs.map { Date(timeIntervalSince1970: Double(now) + Double($0)).ISO8601Format() }
        return MacVmSlot(
            schemaVersion: 1, vmName: name, host: macVmHost, baseImage: spec?.baseImage ?? macVmBaseImage,
            status: status, leaseId: leaseId, threadId: leaseId == nil ? nil : spec?.threadId, owner: spec?.owner,
            pid: status == .running ? 4201 : nil, cpus: spec?.cpus ?? 4, memoryGib: spec?.memoryGib ?? 8,
            createdAt: createdAt ?? now, updatedAt: now, expiresAt: expiresAt, error: nil
        )
    }

    public func containers() -> [Container] {
        tick += 1
        for i in list.indices where list[i].isRunning {
            let cpu = list[i].cpuPercent ?? 1
            list[i].cpuPercent = max(0.1, min(95, cpu + Double.random(in: -1.5...1.5) * max(cpu, 1) / 6))
            if let mem = list[i].memoryBytes {
                let delta = Int64.random(in: -2...3) * 1024 * 1024
                list[i].memoryBytes = UInt64(max(Int64(8 << 20), Int64(mem) + delta))
            }
        }
        appendTraffic()
        return list
    }

    public func images() -> [ImageInfo] { imageList }

    public func volumes() -> [VolumeInfo] {
        volumeList.map { v in
            var copy = v
            copy.usedBy = list.flatMap { c in
                c.mounts.filter { $0.source == v.name }.map { m in
                    VolumeMountRef(containerId: c.id, containerName: c.name, target: m.target, readOnly: m.readOnly, running: c.isRunning)
                }
            }
            return copy
        }.sorted { $0.name.localizedStandardCompare($1.name) == .orderedAscending }
    }

    public func createVolume(name: String) throws -> VolumeInfo {
        let trimmed = name.trimmingCharacters(in: .whitespaces)
        guard let first = trimmed.first, first.isASCII && (first.isLetter || first.isNumber),
              trimmed.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber || "_.-".contains($0)) }) else {
            throw EngineError.daemon("`\(trimmed)` isn't a valid volume name (start with a letter or digit, then letters, digits, _ . -)")
        }
        guard !volumeList.contains(where: { $0.name == trimmed }) else {
            throw EngineError.daemon("volume \(trimmed) already exists")
        }
        let vol = VolumeInfo(name: trimmed, path: "~/Library/Application Support/Graviton/volumes/\(trimmed)",
                             sizeBytes: 0, fileCount: 0, createdAt: UInt64(Date.now.timeIntervalSince1970))
        volumeList.append(vol)
        return vol
    }

    public func removeVolume(name: String) throws -> UInt64 {
        guard let i = volumeList.firstIndex(where: { $0.name == name }) else {
            throw EngineError.daemon("no volume \(name) here")
        }
        let users = list.filter { $0.mounts.contains { $0.source == name } }.map(\.name)
        guard users.isEmpty else {
            throw EngineError.daemon("volume \(name) is used by \(users.joined(separator: ", ")): remove \(users.count == 1 ? "it" : "them") first")
        }
        return volumeList.remove(at: i).sizeBytes
    }

    public func networkInfo() -> NetworkInfo {
        var info = NetworkInfo.synthesized(from: list)
        info.endpoints = info.endpoints.map { ep in
            var copy = ep
            copy.networks = attachedNetworks(for: ep.containerName)
            return copy
        }
        info.networks = networks()
        info.framesForwarded = UInt64(1840 + tick * 14)
        info.bytesForwarded = UInt64(4_810_000 + tick * 6120)
        return info
    }

    public func logs(id: String, tail: Int?, sinceMs: UInt64? = nil, untilMs: UInt64? = nil) throws -> [LogLine] {
        let c = try resolve(id)
        let lines = (logLines[list[c].id] ?? []).filter { line in
            (sinceMs == nil || line.timestampMs >= sinceMs!) && (untilMs == nil || line.timestampMs <= untilMs!)
        }
        guard let tail else { return lines }
        return Array(lines.suffix(tail))
    }

    public func start(id: String) throws -> Container {
        let i = try resolve(id)
        guard !list[i].isPaused else { throw EngineError.daemon("container \(list[i].name) is paused; unpause it instead") }
        guard !list[i].isRunning else { throw EngineError.daemon("container \(list[i].name) is already running") }
        list[i].status = .running
        list[i].exitCode = nil
        list[i].startedAt = UInt64(Date.now.timeIntervalSince1970)
        list[i].cpuPercent = 2
        list[i].memoryBytes = 48 << 20
        return list[i]
    }

    public func stop(id: String) throws -> Container {
        let i = try resolve(id)
        guard list[i].isActive else { throw EngineError.daemon("container \(list[i].name) is already stopped") }
        list[i].status = .exited
        list[i].exitCode = 0
        list[i].startedAt = nil
        list[i].cpuPercent = nil
        list[i].memoryBytes = nil
        return list[i]
    }

    public func pause(id: String) throws -> Container {
        let i = try resolve(id)
        guard list[i].isRunning else { throw EngineError.daemon("container \(list[i].name) is not running") }
        list[i].status = .paused
        list[i].cpuPercent = 0
        return list[i]
    }

    public func unpause(id: String) throws -> Container {
        let i = try resolve(id)
        guard list[i].isPaused else { throw EngineError.daemon("container \(list[i].name) is not paused") }
        list[i].status = .running
        list[i].cpuPercent = 2
        return list[i]
    }

    public func fork(_ spec: ForkSpec) throws -> [Container] {
        let src = list[try resolve(spec.source)]
        let names: [String] = if !spec.names.isEmpty {
            spec.names
        } else {
            (1...max(1, min(16, Int(spec.count)))).map { "\(src.name)-fork-\($0)" }
        }
        for name in names {
            if list.contains(where: { $0.name == name }) {
                throw EngineError.daemon("container name `\(name)` is already in use")
            }
        }
        let now = UInt64(Date.now.timeIntervalSince1970)
        var created: [Container] = []
        for (idx, name) in names.enumerated() {
            var copy = src
            copy.id = String(format: "%012llx", (UInt64.random(in: 1...UInt64.max) ^ UInt64(idx + 1)) & 0xffff_ffff_ffff)
            copy.name = name
            copy.ports = spec.ports
            copy.status = spec.start ? .running : .created
            copy.exitCode = nil
            copy.createdAt = now
            copy.startedAt = spec.start ? now : nil
            copy.forkedFrom = src.id
            list.append(copy)
            created.append(copy)
        }
        return created
    }

    public func freezeAndExport(id: String, destBundleDir: String, keepPaused: Bool = false, exitCode: Int32? = nil, failedStep: String? = nil) throws -> FrozenBundleInfo {
        let src = list[try resolve(id)]
        return FrozenBundleInfo(
            bundleDir: destBundleDir,
            sourceContainerId: src.id,
            sourceContainerName: src.name,
            image: src.image,
            sizeBytes: 4096,
            hasVmState: false,
            hasWorkspace: true,
            workdir: "/workspace",
            exitCode: exitCode,
            failedStep: failedStep,
            createdAt: Int64(Date.now.timeIntervalSince1970)
        )
    }

    public func restoreFrozen(bundleDir _: String, name: String? = nil, ephemeral _: Bool = true) throws -> FrozenRestoreInfo {
        let containerName = name ?? "frozen-demo"
        let c = try fork(ForkSpec(source: list.first?.id ?? "web", names: [containerName], start: true, autoRemove: true)).first
            ?? Container(id: "frozen-demo", name: containerName, image: "alpine:3.22", status: .running, ports: [], mounts: [], createdAt: 0)
        return FrozenRestoreInfo(container: c, workdir: "/workspace", exitCode: 1, failedStep: "test", sourceContainerName: "demo", hasVmState: false)
    }

    public func hibernateStack(key: String, project: String) -> StackCheckpointInfo {
        StackCheckpointInfo(
            key: key,
            project: project,
            services: ["postgres", "api-gateway"],
            volumes: ["pgdata"],
            sizeBytes: 16 * 1024 * 1024,
            createdAt: Int64(Date.now.timeIntervalSince1970)
        )
    }

    public func thawStack(key: String, stopConflicts _: Bool = true) throws -> (key: String, project: String, containers: [Container]) {
        let c = try fork(ForkSpec(source: list.first?.id ?? "web", names: ["\(key)-api"], start: true)).first
            ?? Container(id: "thawed-demo", name: "\(key)-api", image: "alpine:3.22", status: .running, ports: [], mounts: [], createdAt: 0)
        return (key, "demo-app", [c])
    }

    public func listStackCheckpoints() -> [StackCheckpointInfo] {
        [
            StackCheckpointInfo(
                key: "demo-app__main",
                project: "demo-app",
                services: ["postgres", "api-gateway"],
                volumes: ["pgdata"],
                sizeBytes: 16 * 1024 * 1024,
                createdAt: Int64(Date.now.timeIntervalSince1970) - 3600
            )
        ]
    }

    public func deleteStackCheckpoint(key: String) -> String { key }

    public func saveWarmTemplate(key: String, containerId _: String) -> WarmTemplateInfo {
        WarmTemplateInfo(
            key: key,
            image: "alpine:3.22",
            sizeBytes: 8 * 1024 * 1024,
            createdAt: Int64(Date.now.timeIntervalSince1970)
        )
    }

    public func runFromWarmTemplate(key _: String, name: String, workspace _: String, cpus _: UInt32? = nil, memoryMib _: UInt64? = nil, env _: [String] = []) throws -> Container {
        try fork(ForkSpec(source: list.first?.id ?? "web", names: [name], start: true)).first
            ?? Container(id: "warm-demo", name: name, image: "alpine:3.22", status: .running, ports: [], mounts: [], createdAt: 0)
    }

    public func listWarmTemplates() -> [WarmTemplateInfo] {
        [
            WarmTemplateInfo(
                key: "warm-rust-demo",
                image: "rust:1.86-alpine",
                sizeBytes: 32 * 1024 * 1024,
                createdAt: Int64(Date.now.timeIntervalSince1970) - 7200
            )
        ]
    }

    public func deleteWarmTemplate(key: String) -> String { key }
    public func prepareMigration(image: String, digest _: String, name: String) -> MigrationPrepareResult {
        MigrationPrepareResult(
            hasImage: imageList.contains { $0.reference == image },
            nameAvailable: !list.contains { $0.name == name },
            targetArch: "arm64",
            targetRosetta: true
        )
    }
    private var demoPower = PowerStatus(onBattery: false, batteryPercent: 92, source: "AC Power")
    private var demoOffloadPolicy = OffloadPolicy()
    private var demoTunnels: [ActiveTunnel] = []

    public func getPowerAndOffload() -> (power: PowerStatus, policy: OffloadPolicy) {
        (demoPower, demoOffloadPolicy)
    }
    public func setOffloadPolicy(_ policy: OffloadPolicy) -> (power: PowerStatus, policy: OffloadPolicy) {
        demoOffloadPolicy = policy
        return (demoPower, demoOffloadPolicy)
    }
    public func startPortTunnel(containerName: String, remoteHost: String, remoteAddr: String, localPort: UInt16, remotePort: UInt16) -> ActiveTunnel {
        let tun = ActiveTunnel(id: "tun-\(demoTunnels.count + 1)", containerName: containerName, remoteHost: remoteHost, remoteAddr: remoteAddr, localPort: localPort, remotePort: remotePort)
        demoTunnels.append(tun)
        return tun
    }
    public func listPortTunnels() -> [ActiveTunnel] { demoTunnels }
    public func stopPortTunnel(id: String) throws -> String {
        guard let idx = demoTunnels.firstIndex(where: { $0.id == id }) else {
            throw EngineError.daemon("no active port tunnel `\(id)`")
        }
        demoTunnels.remove(at: idx)
        return id
    }

    public func diff(id: String) throws -> [DiffEntry] {
        _ = try resolve(id)
        return [
            DiffEntry(kind: .modified, path: "/etc/hosts", sizeBytes: 184),
            DiffEntry(kind: .added, path: "/tmp/session.lock", sizeBytes: 32),
        ]
    }

    public func getNetworkPolicy(id: String) throws -> ContainerNetworkPolicy {
        let c = list[try resolve(id)]
        return policies[c.id] ?? ContainerNetworkPolicy()
    }

    public func setNetworkPolicy(id: String, egress: EgressPolicy?, chaos: ChaosProfile?) throws -> ContainerNetworkPolicy {
        let c = list[try resolve(id)]
        var current = policies[c.id] ?? ContainerNetworkPolicy()
        if let egress {
            current.egress = egress
            current.hardwareIsolated = egress.isRestricted
        }
        if let chaos {
            current.chaos = chaos
        }
        policies[c.id] = current
        return current
    }

    public func setXRay(id: String, enabled: Bool) throws -> Bool {
        let c = list[try resolve(id)]
        if enabled { xrayEnabled.insert(c.id) } else { xrayEnabled.remove(c.id) }
        return enabled
    }

    public func xrayEvents(id: String, limit: Int?) throws -> [XRayEvent] {
        let c = list[try resolve(id)]
        let now = UInt64(Date.now.timeIntervalSince1970 * 1000)
        let policy = policies[c.id] ?? ContainerNetworkPolicy()
        let allowed = !policy.egress.isRestricted
        let all = [
            XRayEvent(seq: 1, timestampMs: now - 4800, kind: .proc, action: "spawn", target: "/usr/local/bin/server", detail: "pid=18", allowed: true, pid: 18),
            XRayEvent(seq: 2, timestampMs: now - 4100, kind: .file, action: "open", target: "/etc/ssl/certs/ca-certificates.crt", detail: "O_RDONLY", allowed: true, pid: 18),
            XRayEvent(seq: 3, timestampMs: now - 3200, kind: .dns, action: "query", target: "api.github.com", detail: allowed ? "A -> 140.82.114.6" : "REFUSED by egress firewall", allowed: allowed, latencyUs: 420),
            XRayEvent(seq: 4, timestampMs: now - 2100, kind: .net, action: "connect", target: "api.github.com:443", detail: allowed ? "HTTP 200 OK" : "Blocked by egress policy", allowed: allowed, latencyUs: allowed ? 18_400 : 120, bytes: allowed ? 4096 : 0),
        ]
        return Array(all.suffix(limit ?? all.count))
    }

    public func restart(id: String) throws -> Container {
        if try list[resolve(id)].isActive { _ = try stop(id: id) }
        return try start(id: id)
    }

    public func pull(reference: String) throws -> ImageInfo {
        throw EngineError.daemon("Pulling images needs gravitond. Start it with scripts/dev-gravitond.sh.")
    }

    public func tagImage(source: String, target: String) throws -> ImageInfo {
        guard let existing = imageList.first(where: { $0.reference == source || "\($0.repository):\($0.tag)" == source }) else {
            throw EngineError.daemon("no image \(source) here")
        }
        let trimmed = target.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { throw EngineError.daemon("target image reference is required") }
        let lastSlash = trimmed.lastIndex(of: "/")
        let lastColon = trimmed.lastIndex(of: ":")
        let (repo, tag): (String, String) = if let c = lastColon, lastSlash == nil || c > lastSlash! {
            (String(trimmed[..<c]), String(trimmed[trimmed.index(after: c)...]))
        } else {
            (trimmed, "latest")
        }
        let fullRef = tag.isEmpty ? repo : "\(repo):\(tag)"
        let alias = ImageInfo(
            reference: fullRef,
            repository: repo,
            tag: tag.isEmpty ? "latest" : tag,
            digest: existing.digest,
            sizeBytes: existing.sizeBytes,
            architecture: existing.architecture,
            usedBy: 0
        )
        if !imageList.contains(where: { $0.reference == alias.reference }) {
            imageList.append(alias)
        }
        return alias
    }

    public func pushImage(reference: String) throws -> ImagePushResult {
        throw EngineError.daemon("Pushing images needs gravitond. Start it with scripts/dev-gravitond.sh.")
    }

    public func commit(_ spec: CommitSpec) throws -> ImageInfo {
        throw EngineError.daemon("Committing containers needs gravitond. Start it with scripts/dev-gravitond.sh.")
    }

    public func run(_ spec: RunSpec) throws -> Container {
        throw EngineError.daemon("Running containers needs gravitond. Start it with scripts/dev-gravitond.sh.")
    }

    public func remove(id: String) throws -> String {
        let i = try resolve(id)
        guard !list[i].isActive else { throw EngineError.daemon("container \(list[i].name) is running; stop it first") }
        let removed = list.remove(at: i)
        logLines[removed.id] = nil
        for ni in networkList.indices {
            networkList[ni].containers.removeAll { $0 == removed.name }
        }
        return removed.id
    }

    // MARK: Disk space

    private func inUse(_ image: ImageInfo) -> Bool {
        list.contains { "\($0.image)" == "\(image.repository):\(image.tag)" || image.reference.hasSuffix($0.image) } || image.usedBy > 0
    }

    public func diskUsage() -> DiskUsage {
        let unused = imageList.filter { !inUse($0) }
        let stopped = list.filter { !$0.isRunning }
        let disk: (Container) -> UInt64 = { c in (c.memoryBytes ?? 180 << 20) / 2 + (96 << 20) }
        return DiskUsage(images: UInt32(imageList.count), unusedImages: UInt32(unused.count),
                         blobsBytes: imageList.map(\.sizeBytes).reduce(0, +) + cacheBytes,
                         unusedImagesBytes: unused.map(\.sizeBytes).reduce(0, +),
                         containers: UInt32(list.count), stoppedContainers: UInt32(stopped.count),
                         containerDisksBytes: list.map(disk).reduce(0, +), stoppedDisksBytes: stopped.map(disk).reduce(0, +),
                         buildCacheSteps: cacheSteps, buildCacheBytes: cacheBytes, unreferencedBytes: cacheSteps > 0 ? 37 << 20 : 0)
    }

    public func removeImage(reference: String) throws -> UInt64 {
        guard let i = imageList.firstIndex(where: { $0.reference == reference || "\($0.repository):\($0.tag)" == reference }) else {
            throw EngineError.daemon("no image \(reference) here")
        }
        guard !inUse(imageList[i]) else { throw EngineError.daemon("\(reference) is used by a container: remove it first") }
        return imageList.remove(at: i).sizeBytes
    }

    public func prune(_ spec: PruneSpec) -> PruneReport {
        let before = diskUsage()
        var report = PruneReport(containers: [], images: [], buildCacheSteps: cacheSteps, blobs: cacheSteps > 0 ? 31 : 0,
                                 freedBytes: before.alwaysReclaimable, dryRun: spec.dryRun)
        if spec.containers {
            let pruned = list.filter { !$0.isRunning }.map(\.name)
            report.containers = pruned
            report.freedBytes += before.stoppedDisksBytes
            if !spec.dryRun {
                let prunedSet = Set(pruned)
                list.removeAll { !$0.isRunning }
                for ni in networkList.indices {
                    networkList[ni].containers.removeAll { prunedSet.contains($0) }
                }
            }
        }
        if spec.images {
            let unused = imageList.filter { !inUse($0) }
            report.images = unused.map(\.reference)
            report.freedBytes += unused.map(\.sizeBytes).reduce(0, +)
            if !spec.dryRun { imageList.removeAll { !inUse($0) } }
        }
        if !spec.dryRun {
            cacheSteps = 0
            cacheBytes = 0
        }
        return report
    }

    // MARK: Stats, files, details and terminals (made up, but plausible)

    private var statHistory: [String: [StatSample]] = [:]

    public func stats(id: String) throws -> ContainerStats {
        let c = list[try resolve(id)]
        guard c.isRunning else { return ContainerStats(id: c.id, cpus: 2, intervalSecs: 2, samples: statHistory[c.id] ?? [], processes: []) }
        var samples = statHistory[c.id] ?? []
        let now = UInt64(Date.now.timeIntervalSince1970 * 1000)
        if samples.isEmpty {
            // Backfill five minutes so the charts have something to show.
            var cpu = c.cpuPercent ?? 5, mem = Double(c.memoryBytes ?? 64 << 20), rx = 48_000_000.0, tx = 9_000_000.0
            for i in 0..<150 {
                cpu = max(0.2, min(180, cpu + Double.random(in: -1...1) * max(cpu, 1) / 5))
                mem = max(16e6, mem + Double.random(in: -2...2.2) * 1e6)
                rx += Double.random(in: 4e3...90e3); tx += Double.random(in: 1e3...30e3)
                samples.append(StatSample(timestampMs: now - UInt64(149 - i) * 2000, cpuPercent: cpu, memoryBytes: UInt64(mem),
                                          memoryLimitBytes: c.memoryLimitBytes ?? 1 << 30, netRxBytes: UInt64(rx), netTxBytes: UInt64(tx)))
            }
        } else if let last = samples.last, now - last.timestampMs >= 2000 {
            samples.append(StatSample(timestampMs: now, cpuPercent: c.cpuPercent ?? last.cpuPercent, memoryBytes: c.memoryBytes ?? last.memoryBytes,
                                      memoryLimitBytes: last.memoryLimitBytes, netRxBytes: last.netRxBytes + UInt64.random(in: 4_000...90_000),
                                      netTxBytes: last.netTxBytes + UInt64.random(in: 1_000...30_000)))
            samples = Array(samples.suffix(150))
        }
        statHistory[c.id] = samples
        let mib: UInt64 = 1 << 20
        let main: (String, UInt64) = switch c.name {
        case "postgres": ("postgres -c shared_buffers=128MB", 96)
        case "redis-cache": ("redis-server *:6379", 9)
        case "web": ("node /srv/server.js", 182)
        default: ("/app/bin/api --config /app/config.toml", 148)
        }
        let processes = [
            ContainerProcess(pid: 412, ppid: 1, uid: 0, state: "S", command: main.0, rssBytes: main.1 * mib, cpuMs: 1_843_000),
            ContainerProcess(pid: 431, ppid: 412, uid: 0, state: "S", command: main.0.split(separator: " ")[0] + " (worker)", rssBytes: main.1 / 3 * mib, cpuMs: 402_000),
            ContainerProcess(pid: 433, ppid: 412, uid: 0, state: "R", command: main.0.split(separator: " ")[0] + " (worker)", rssBytes: main.1 / 3 * mib, cpuMs: 397_000),
        ]
        return ContainerStats(id: c.id, cpus: 2, intervalSecs: 2, samples: samples, processes: processes)
    }

    public func listFiles(id: String, path: String) throws -> DirectoryListing {
        let c = list[try resolve(id)]
        guard c.isRunning else { throw EngineError.daemon("container \(c.name) isn't running") }
        let t = Int64(Date.now.timeIntervalSince1970) - 86_400 * 3
        func d(_ n: String) -> FileEntry { FileEntry(name: n, kind: .directory, size: 4096, mode: 0o755, uid: 0, gid: 0, modified: t, linkTarget: nil) }
        func f(_ n: String, _ size: UInt64, _ mode: UInt32 = 0o644) -> FileEntry { FileEntry(name: n, kind: .file, size: size, mode: mode, uid: 0, gid: 0, modified: t + 3600, linkTarget: nil) }
        func l(_ n: String, _ to: String) -> FileEntry { FileEntry(name: n, kind: .symlink, size: UInt64(to.count), mode: 0o777, uid: 0, gid: 0, modified: t, linkTarget: to) }
        let tree: [String: [FileEntry]] = [
            "/": [d("app"), d("bin"), d("dev"), d("etc"), d("home"), d("lib"), d("proc"), d("root"), d("sbin"), d("tmp"), d("usr"), d("var")],
            "/app": [d("bin"), d("migrations"), f("config.toml", 1_284), f("README.md", 2_310), f("VERSION", 6)],
            "/app/bin": [f("api", 18_874_368, 0o755), f("healthcheck", 1_203_712, 0o755)],
            "/app/migrations": [f("0001_init.sql", 4_120), f("0002_inventory.sql", 1_877), f("0003_orders.sql", 2_990)],
            "/etc": [d("apk"), d("ssl"), f("group", 682), f("hostname", UInt64(c.name.count + 1)), f("hosts", 120), f("os-release", 191), f("passwd", 1_172), f("resolv.conf", 28), l("mtab", "../proc/mounts")],
            "/bin": [f("busybox", 808_712, 0o755), l("sh", "/bin/busybox"), l("ls", "/bin/busybox"), l("cat", "/bin/busybox")],
        ]
        let key = path == "" ? "/" : path
        return DirectoryListing(path: key, entries: tree[key] ?? [])
    }

    public func readFile(id: String, path: String) throws -> FileContents {
        let c = list[try resolve(id)]
        let files: [String: String] = [
            "/app/config.toml": "[server]\nlisten = \"0.0.0.0:80\"\nworkers = 4\n\n[database]\nurl = \"postgres://postgres:5432/storefront\"\npool = 16\n\n[cache]\nurl = \"redis://redis-cache:6379\"\nttl_secs = 300\n",
            "/app/README.md": "# storefront api\n\nServes /v1/products, /v1/cart and /v1/checkout.\n",
            "/app/VERSION": "0.4.2\n",
            "/etc/hostname": c.name + "\n",
            "/etc/hosts": "127.0.0.1\tlocalhost\n::1\tlocalhost ip6-localhost ip6-loopback\n\(c.ipAddress ?? "127.0.1.1")\t\(c.name)\n",
            "/etc/os-release": "NAME=\"Alpine Linux\"\nID=alpine\nVERSION_ID=3.22.2\nPRETTY_NAME=\"Alpine Linux v3.22\"\n",
            "/etc/resolv.conf": "nameserver 192.168.64.1\n",
            "/app/migrations/0001_init.sql": "CREATE TABLE products (\n  id bigserial PRIMARY KEY,\n  name text NOT NULL,\n  price_cents integer NOT NULL\n);\n",
        ]
        if let text = files[path] {
            let data = Array(text.utf8)
            return FileContents(path: path, size: UInt64(data.count), data: data, truncated: false)
        }
        if path.hasPrefix("/app/bin/") || path == "/bin/busybox" {
            let data: [UInt8] = [0x7f, 0x45, 0x4c, 0x46, 2, 1, 1, 0] + Array(repeating: 0, count: 248)
            return FileContents(path: path, size: 18_874_368, data: data, truncated: true)
        }
        throw EngineError.daemon("\(path): No such file or directory")
    }

    private func attachedNetworks(for containerName: String) -> [String] {
        let attached = networkList.filter { $0.containers.contains(containerName) }.map(\.name)
        return attached.isEmpty ? ["graviton"] : attached
    }

    public func networks() -> [UserNetwork] {
        networkList.sorted {
            if $0.builtin != $1.builtin { return $0.builtin }
            return $0.name.localizedStandardCompare($1.name) == .orderedAscending
        }
    }

    public func createNetwork(name: String, internalOnly: Bool = false, labels: [String: String] = [:]) throws -> UserNetwork {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, trimmed.allSatisfy({ $0.isASCII && ($0.isLetter || $0.isNumber || $0 == "_" || $0 == "." || $0 == "-") }),
              let first = trimmed.first, first.isLetter || first.isNumber else {
            throw EngineError.daemon("invalid network name '\(name)'")
        }
        let canonical = (trimmed == "bridge" || trimmed == "default") ? "graviton" : trimmed
        guard !networkList.contains(where: { $0.name == canonical }) else {
            throw EngineError.daemon("network with name \(canonical) already exists")
        }
        let hash = trimmed.utf8.reduce(UInt64(5381)) { ($0 &* 33) &+ UInt64($1) }
        let net = UserNetwork(
            id: String(format: "%012llx", hash & 0xffff_ffff_ffff),
            name: canonical,
            driver: "bridge",
            internalOnly: internalOnly,
            builtin: false,
            createdAt: UInt64(Date.now.timeIntervalSince1970),
            labels: labels,
            containers: []
        )
        networkList.append(net)
        return net
    }

    public func removeNetwork(name: String) throws -> String {
        let trimmed = name.trimmingCharacters(in: .whitespacesAndNewlines)
        guard trimmed != "graviton", trimmed != "bridge", trimmed != "default" else {
            throw EngineError.daemon("cannot remove built-in network \(trimmed)")
        }
        guard let i = networkList.firstIndex(where: { $0.name == trimmed || $0.id == trimmed }) else {
            throw EngineError.daemon("no such network: \(name)")
        }
        if !networkList[i].containers.isEmpty {
            throw EngineError.daemon("network \(networkList[i].name) has active endpoints; disconnect or remove them first")
        }
        return networkList.remove(at: i).name
    }

    public func connectNetwork(network: String, container: String) throws -> Bool {
        let cname = list[try resolve(container)].name
        let targetName = (network == "bridge" || network == "default") ? "graviton" : network
        guard let ni = networkList.firstIndex(where: { $0.name == targetName || $0.id == targetName }) else {
            throw EngineError.daemon("no such network: \(network)")
        }
        if !networkList[ni].containers.contains(cname) {
            networkList[ni].containers.append(cname)
        }
        return true
    }

    public func disconnectNetwork(network: String, container: String) throws -> Bool {
        let cname = list[try resolve(container)].name
        let targetName = (network == "bridge" || network == "default") ? "graviton" : network
        guard let ni = networkList.firstIndex(where: { $0.name == targetName || $0.id == targetName }) else {
            throw EngineError.daemon("no such network: \(network)")
        }
        networkList[ni].containers.removeAll { $0 == cname }
        return false
    }

    public func inspect(id: String) throws -> ContainerDetails {
        let c = list[try resolve(id)]
        let command: [String] = switch c.name {
        case "postgres": ["docker-entrypoint.sh", "postgres"]
        case "redis-cache": ["docker-entrypoint.sh", "redis-server"]
        case "web": ["node", "/srv/server.js"]
        case "minio": ["minio", "server", "/data", "--console-address", ":9001"]
        default: ["/app/bin/api", "--config", "/app/config.toml"]
        }
        let image = imageList.first { $0.reference.hasSuffix(c.image) || "\($0.repository):\($0.tag)" == c.image }
        let restart: RestartPolicy = switch c.name {
        case "postgres", "redis-cache", "api-gateway": .always
        case "web": .onFailure
        default: .no
        }
        var labels: [String: String] = [:]
        if let project = c.project { labels["com.docker.compose.project"] = project }
        if let service = c.service { labels["com.docker.compose.service"] = service }
        let now = UInt64(Date.now.timeIntervalSince1970)
        let (hc, healthState): (Healthcheck?, HealthState?) = c.name == "postgres"
            ? (
                Healthcheck(test: ["CMD-SHELL", "pg_isready -U postgres"], intervalSecs: 10, timeoutSecs: 5, startPeriodSecs: 5, retries: 3),
                HealthState(status: .healthy, failingStreak: 0, log: [HealthLog(start: now - 8, end: now - 8, exitCode: 0, output: "/var/run/postgresql:5432 - accepting connections")])
            )
            : (nil, nil)
        var details = ContainerDetails(container: c, imageReference: image?.reference ?? c.image, imageDigest: image?.digest ?? "sha256:…",
                                         command: command, env: ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin", "APP_ENV=development", "LOG_LEVEL=info"],
                                         workingDir: c.name == "web" ? "/srv" : "/app", user: c.name == "postgres" ? "postgres" : nil,
                                         hostname: c.name, cpus: 2, memoryMib: (c.memoryLimitBytes ?? 1 << 30) >> 20,
                                         kernel: "Linux 6.12 (demo)", vmDir: "~/Library/Application Support/Graviton/vms/\(c.id)", restart: restart,
                                         project: c.project, service: c.service, labels: labels.isEmpty ? nil : labels,
                                         healthcheck: hc, health: healthState, networks: attachedNetworks(for: c.name))
        details.networkPolicy = policies[c.id] ?? ContainerNetworkPolicy()
        details.xrayEnabled = xrayEnabled.contains(c.id)
        return details
    }

    public func openTerminal(_ spec: ExecSpec) throws -> any TerminalSession {
        let c = list[try resolve(spec.id)]
        guard c.isRunning else { throw EngineError.daemon("container \(c.name) isn't running") }
        return DemoTerminal(container: c.name)
    }

    public func execCommand(id: String, command: [String], env: [String] = [], timeout: Int = 120) throws -> ExecResult {
        let c = list[try resolve(id)]
        guard c.isRunning else { throw EngineError.daemon("container \(c.name) isn't running") }
        return ExecResult(exitCode: 0, output: "(demo) executed \(command.joined(separator: " ")) inside \(c.name)\n", truncated: false)
    }

    public func snapshotStatus() -> SnapshotInfo {
        SnapshotInfo(enabled: true, totalSlots: 2, inUse: 0, totalBytes: 27 * 1024 * 1024, maxSlotsPerShape: 8,
                     groups: [SnapshotGroup(cpus: 2, memoryMib: 1024, rosetta: false, slots: 2, inUse: 0, sizeBytes: 27 * 1024 * 1024)])
    }

    public func snapshotWarm(cpus: UInt32? = nil, memoryMib: UInt64? = nil, rosetta: Bool = false, slots: UInt32? = nil) -> SnapshotInfo {
        let count = max(1, min(8, slots ?? 1))
        return SnapshotInfo(enabled: true, totalSlots: count, inUse: 0, totalBytes: UInt64(count) * 14 * 1024 * 1024, maxSlotsPerShape: 8,
                            groups: [SnapshotGroup(cpus: cpus ?? 2, memoryMib: memoryMib ?? 1024, rosetta: rosetta, slots: count, inUse: 0, sizeBytes: UInt64(count) * 14 * 1024 * 1024)])
    }

    public func snapshotClear() -> SnapshotInfo {
        SnapshotInfo(enabled: true, totalSlots: 0, inUse: 0, totalBytes: 0, maxSlotsPerShape: 8, groups: [])
    }

    public func listLogins() -> [RegistryLoginInfo] {
        loginsList.sorted { $0.registry < $1.registry }
    }

    public func registryLogin(registry: String, username: String, password: String) throws -> RegistryLoginInfo {
        let user = username.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !user.isEmpty else { throw EngineError.daemon("username can't be empty") }
        guard !password.isEmpty else { throw EngineError.daemon("password can't be empty") }
        var host = registry.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if let stripped = host.stripPrefixCaseInsensitive("https://") ?? host.stripPrefixCaseInsensitive("http://") {
            host = stripped
        }
        if let slash = host.firstIndex(of: "/") { host = String(host[..<slash]) }
        if host.isEmpty || host == "index.docker.io" || host == "registry-1.docker.io" {
            host = "docker.io"
        }
        let info = RegistryLoginInfo(registry: host, username: user)
        loginsList.removeAll { $0.registry == host }
        loginsList.append(info)
        return info
    }

    public func registryLogout(registry: String) throws -> String {
        var host = registry.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if let stripped = host.stripPrefixCaseInsensitive("https://") ?? host.stripPrefixCaseInsensitive("http://") {
            host = stripped
        }
        if let slash = host.firstIndex(of: "/") { host = String(host[..<slash]) }
        if host.isEmpty || host == "index.docker.io" || host == "registry-1.docker.io" {
            host = "docker.io"
        }
        guard let idx = loginsList.firstIndex(where: { $0.registry == host }) else {
            throw EngineError.daemon("not logged in to \(host)")
        }
        loginsList.remove(at: idx)
        return host
    }

    public func events(since: UInt64?, limit: Int?) -> [EngineEvent] {
        let now = UInt64(Date.now.timeIntervalSince1970 * 1000)
        let min: UInt64 = 60_000
        let all = [
            EngineEvent(seq: 1, timestampMs: now - 260 * min, kind: .pulled, image: "postgres:17-alpine", message: "Pulled postgres:17-alpine (274 MB)"),
            EngineEvent(seq: 2, timestampMs: now - 240 * min, kind: .started, containerId: "5d10e7b3c4aa", container: "postgres", image: "postgres:17-alpine", message: "postgres started"),
            EngineEvent(seq: 3, timestampMs: now - 192 * min, kind: .built, image: "storefront/api:0.4.2", message: "Built storefront/api:0.4.2"),
            EngineEvent(seq: 4, timestampMs: now - 190 * min, kind: .started, containerId: "a3f9c2e81b07", container: "api-gateway", image: "storefront/api:0.4.2", message: "api-gateway started"),
            EngineEvent(seq: 5, timestampMs: now - 95 * min, kind: .failed, containerId: "1f2e3d4c5b6a", container: "minio", image: "minio/minio:latest", message: "minio exited with code 137"),
            EngineEvent(seq: 6, timestampMs: now - 52 * min, kind: .stopped, containerId: "e4c5d6f7a8b9", container: "worker", image: "storefront/worker:0.4.2", message: "worker exited"),
            EngineEvent(seq: 7, timestampMs: now - 41 * min, kind: .started, containerId: "c71a88e09f12", container: "web", image: "node:22-slim", message: "web started"),
            EngineEvent(seq: 8, timestampMs: now - 12 * min, kind: .buildFailed, image: "storefront/web", message: "Build of storefront/web failed: Dockerfile line 7: RUN npm ci: the command returned 1"),
        ]
        let after = all.filter { since == nil || $0.seq > since! }
        return Array(after.suffix(limit ?? after.count))
    }

    private func resolve(_ key: String) throws -> Int {
        if let i = list.firstIndex(where: { $0.name == key || $0.id == key }) { return i }
        let hits = list.indices.filter { !key.isEmpty && list[$0].id.hasPrefix(key) }
        guard hits.count == 1 else { throw EngineError.daemon("no such container: \(key)") }
        return hits[0]
    }

    private func appendTraffic() {
        let id = "a3f9c2e81b07"
        guard tick % 2 == 0, list.first(where: { $0.id == id })?.isRunning == true else { return }
        let samples: [(LogLevel, String)] = [
            (.info, "GET  /v1/products?page=\(Int.random(in: 1...9)) 200 \(Int.random(in: 2...8)).\(Int.random(in: 0...9))ms"),
            (.info, "GET  /v1/health 200 0.\(Int.random(in: 2...6))ms"),
            (.info, "POST /v1/cart 201 \(Int.random(in: 6...14)).\(Int.random(in: 0...9))ms"),
            (.warn, "slow query: SELECT * FROM inventory … (\(Int.random(in: 120...260))ms)"),
        ]
        let pick = samples[Int.random(in: 0..<(tick % 7 == 0 ? 4 : 3))]
        var lines = logLines[id] ?? []
        lines.append(LogLine(seq: (lines.last?.seq ?? 0) + 1, timestampMs: UInt64(Date.now.timeIntervalSince1970 * 1000),
                             level: pick.0, message: pick.1))
        logLines[id] = Array(lines.suffix(2000))
    }
}

private extension String {
    func stripPrefixCaseInsensitive(_ prefix: String) -> String? {
        guard count >= prefix.count else { return nil }
        let idx = index(startIndex, offsetBy: prefix.count)
        guard self[..<idx].lowercased() == prefix.lowercased() else { return nil }
        return String(self[idx...])
    }
}
