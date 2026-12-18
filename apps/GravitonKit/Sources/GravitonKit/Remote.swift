import CryptoKit
import Foundation
import Network

// MARK: - Hosts

/// A Mac running gravitond with `--remote`, as this device knows it.
public struct RemoteHost: Codable, Hashable, Sendable, Identifiable {
    /// The id gravitond gave this device when it paired.
    public var deviceID: String
    /// The Mac's name.
    public var name: String
    /// Bonjour service name, when it was found on the network. Preferred: survives address changes.
    public var serviceName: String?
    /// Primary address, from a pairing link or typed in.
    public var address: String?
    /// Ordered list of addresses (primary + fallbacks such as LAN + Tailscale).
    public var addresses: [String]
    public var port: UInt16
    /// SHA-256 of the endpoint's certificate (lowercase hex). Every connection checks it.
    public var fingerprint: String

    public var id: String { deviceID }

    public init(deviceID: String, name: String, serviceName: String?, address: String?, addresses: [String] = [], port: UInt16, fingerprint: String) {
        self.deviceID = deviceID
        self.name = name
        self.serviceName = serviceName
        let ordered = Self.normalize([address].compactMap { $0 } + addresses)
        self.address = ordered.first ?? address
        self.addresses = ordered
        self.port = port
        self.fingerprint = fingerprint
    }

    enum CodingKeys: String, CodingKey {
        case deviceID, name, serviceName, address, addresses, port, fingerprint
    }

    public init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        deviceID = try c.decode(String.self, forKey: .deviceID)
        name = try c.decode(String.self, forKey: .name)
        serviceName = try c.decodeIfPresent(String.self, forKey: .serviceName)
        address = try c.decodeIfPresent(String.self, forKey: .address)
        addresses = try c.decodeIfPresent([String].self, forKey: .addresses) ?? []
        port = try c.decode(UInt16.self, forKey: .port)
        fingerprint = try c.decode(String.self, forKey: .fingerprint)
    }

    /// Deduplicated, ordered addresses starting with `address` followed by any fallback `addresses`.
    public var allAddresses: [String] {
        Self.normalize([address].compactMap { $0 } + addresses)
    }

    public static func normalize(_ raw: [String]) -> [String] {
        var out: [String] = []
        for item in raw {
            let trimmed = item.trimmingCharacters(in: .whitespacesAndNewlines)
            if !trimmed.isEmpty, !out.contains(trimmed) {
                out.append(trimmed)
            }
        }
        return out
    }

    /// "F004 18F9 00F8 BA56", as `grav pair` prints it.
    public var shortFingerprint: String { Self.short(fingerprint) }

    public static func short(_ fingerprint: String) -> String {
        stride(from: 0, to: min(16, fingerprint.count), by: 4).map { i -> String in
            let start = fingerprint.index(fingerprint.startIndex, offsetBy: i)
            return String(fingerprint[start..<fingerprint.index(start, offsetBy: 4)]).uppercased()
        }.joined(separator: " ")
    }

    var endpoints: [NWEndpoint] {
        var list: [NWEndpoint] = []
        if let serviceName = serviceName?.trimmingCharacters(in: .whitespacesAndNewlines), !serviceName.isEmpty {
            list.append(.service(name: serviceName, type: RemoteHost.bonjourType, domain: "local.", interface: nil))
        }
        if let port = NWEndpoint.Port(rawValue: port) {
            for addr in allAddresses {
                list.append(.hostPort(host: NWEndpoint.Host(addr), port: port))
            }
        }
        return list
    }

    public static let bonjourType = "_graviton._tcp"
    public static let defaultPort: UInt16 = 7843
}

/// Where to pair: from Bonjour, a `graviton://pair` link, or typed in.
public struct PairingTarget: Hashable, Sendable {
    public var name: String
    public var serviceName: String?
    public var address: String?
    public var addresses: [String]
    public var port: UInt16
    /// From a link: the fingerprint to insist on. Otherwise the phone shows what it saw.
    public var fingerprint: String?
    /// From a link.
    public var code: String?

    public init(name: String, serviceName: String? = nil, address: String? = nil, addresses: [String] = [],
                port: UInt16 = RemoteHost.defaultPort, fingerprint: String? = nil, code: String? = nil) {
        self.name = name
        self.serviceName = serviceName
        let ordered = RemoteHost.normalize([address].compactMap { $0 } + addresses)
        self.address = ordered.first ?? address
        self.addresses = ordered
        self.port = port
        self.fingerprint = fingerprint
        self.code = code
    }

    public var allAddresses: [String] {
        RemoteHost.normalize([address].compactMap { $0 } + addresses)
    }

    /// Parse `graviton://pair?host=…&addrs=…&service=…&port=…&fp=…&code=…&name=…` (what `grav pair` prints and its QR code holds).
    public init?(link: String) {
        guard let url = URL(string: link.trimmingCharacters(in: .whitespacesAndNewlines)),
              url.scheme == "graviton", url.host == "pair",
              let items = URLComponents(url: url, resolvingAgainstBaseURL: false)?.queryItems else { return nil }
        let value = { (key: String) in items.first { $0.name == key }?.value }
        let host = value("host")?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        let addrs = (value("addrs") ?? "")
            .split(separator: ",")
            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
            .filter { !$0.isEmpty }
        let combined = RemoteHost.normalize((host.isEmpty ? [] : [host]) + addrs)
        guard let primary = combined.first else { return nil }
        let fp = value("fp")?.lowercased()
        if let fp, fp.count != 64 || !fp.allSatisfy(\.isHexDigit) { return nil }
        let svc = value("service")?.trimmingCharacters(in: .whitespacesAndNewlines)
        self.init(
            name: value("name") ?? primary,
            serviceName: svc?.isEmpty == false ? svc : nil,
            address: primary,
            addresses: combined,
            port: value("port").flatMap(UInt16.init) ?? RemoteHost.defaultPort,
            fingerprint: fp,
            code: value("code")
        )
    }

    var endpoints: [NWEndpoint] {
        RemoteHost(deviceID: "", name: name, serviceName: serviceName, address: address, addresses: addresses, port: port, fingerprint: "").endpoints
    }
}

// MARK: - Connection

/// One TLS connection carrying JSON lines, with the server certificate pinned.
final class LineConnection: @unchecked Sendable {
    private let connection: NWConnection
    private let queue = DispatchQueue(label: "dev.graviton.remote")
    private var buffer = Data()
    private var eof = false
    /// The certificate fingerprint seen during the handshake.
    private(set) var observedFingerprint: String?

    /// - Parameter pin: required fingerprint; `nil` accepts any certificate and records it (first pairing).
    init(endpoint: NWEndpoint, pin: String?) {
        let tls = NWProtocolTLS.Options()
        let observed = Observed()
        sec_protocol_options_set_verify_block(tls.securityProtocolOptions, { _, trust, complete in
            let secTrust = sec_trust_copy_ref(trust).takeRetainedValue()
            guard let chain = SecTrustCopyCertificateChain(secTrust) as? [SecCertificate], let leaf = chain.first else {
                complete(false)
                return
            }
            let der = SecCertificateCopyData(leaf) as Data
            let fingerprint = SHA256.hash(data: der).map { String(format: "%02x", $0) }.joined()
            observed.value = fingerprint
            complete(pin == nil || pin == fingerprint)
        }, queue)
        let tcp = NWProtocolTCP.Options()
        tcp.connectionTimeout = 6
        connection = NWConnection(to: endpoint, using: NWParameters(tls: tls, tcp: tcp))
        self.observed = observed
    }

    private let observed: Observed
    private final class Observed: @unchecked Sendable { var value: String? }

    func start() async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            let once = Once()
            connection.stateUpdateHandler = { [observed = self.observed] state in
                switch state {
                case .ready:
                    once.run { continuation.resume() }
                case let .failed(error):
                    let pinned = observed.value != nil
                    once.run { continuation.resume(throwing: pinned ? EngineError.unreachable("the Mac's certificate didn't match the one paired (\(error))") : EngineError.unreachable(error.localizedDescription)) }
                case let .waiting(error):
                    once.run { continuation.resume(throwing: EngineError.unreachable(error.localizedDescription)) }
                case .cancelled:
                    once.run { continuation.resume(throwing: EngineError.unreachable("cancelled")) }
                default:
                    break
                }
            }
            connection.start(queue: queue)
        }
        observedFingerprint = observed.value
    }

    func send(_ data: Data) async throws {
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            connection.send(content: data, completion: .contentProcessed { error in
                if let error { continuation.resume(throwing: EngineError.io(error.localizedDescription)) } else { continuation.resume() }
            })
        }
    }

    func readLine() async throws -> Data {
        while true {
            if let newline = buffer.firstIndex(of: UInt8(ascii: "\n")) {
                let line = buffer[buffer.startIndex..<newline]
                buffer.removeSubrange(buffer.startIndex...newline)
                return Data(line)
            }
            if eof { throw EngineError.io("the Mac closed the connection") }
            let (data, isComplete): (Data?, Bool) = try await withCheckedThrowingContinuation { continuation in
                connection.receive(minimumIncompleteLength: 1, maximumLength: 256 * 1024) { data, _, isComplete, error in
                    if let error { continuation.resume(throwing: EngineError.io(error.localizedDescription)) }
                    else { continuation.resume(returning: (data, isComplete)) }
                }
            }
            if isComplete { eof = true }
            if let data, !data.isEmpty {
                buffer.append(data)
            } else if isComplete {
                throw EngineError.io("the Mac closed the connection")
            }
        }
    }

    /// The next bytes from the Mac, starting with anything `readLine` read past.
    func receive() async throws -> Data {
        guard let chunk = try await receiveOrEOF() else {
            throw EngineError.io("the Mac closed the connection")
        }
        return chunk
    }

    /// The next bytes from the Mac, starting with anything `readLine` read past, or `nil` on clean EOF.
    func receiveOrEOF() async throws -> Data? {
        if !buffer.isEmpty {
            defer { buffer = Data() }
            return buffer
        }
        if eof { return nil }
        while true {
            let (data, isComplete): (Data?, Bool) = try await withCheckedThrowingContinuation { continuation in
                connection.receive(minimumIncompleteLength: 1, maximumLength: 256 * 1024) { data, _, isComplete, error in
                    if let error { continuation.resume(throwing: EngineError.io(error.localizedDescription)) }
                    else { continuation.resume(returning: (data, isComplete)) }
                }
            }
            if isComplete { eof = true }
            if let data, !data.isEmpty { return data }
            if isComplete { return nil }
        }
    }

    func call(_ request: EngineRequest) async throws -> EngineResponse {
        try await send(Wire.line(request))
        let response = try Wire.decoder.decode(EngineResponse.self, from: try await readLine())
        if case let .error(message) = response { throw EngineError.daemon(message) }
        return response
    }

    func cancel() {
        connection.cancel()
    }

    /// Connect concurrently across all endpoints and return whichever answers first.
    static func open(_ endpoints: [NWEndpoint], pin: String?) async throws -> LineConnection {
        guard !endpoints.isEmpty else {
            throw EngineError.unreachable("no address for this Mac")
        }
        if endpoints.count == 1, let single = endpoints.first {
            let c = LineConnection(endpoint: single, pin: pin)
            do {
                try await withTaskCancellationHandler {
                    try await c.start()
                } onCancel: {
                    c.cancel()
                }
                return c
            } catch {
                c.cancel()
                throw error
            }
        }
        return try await withThrowingTaskGroup(of: LineConnection.self) { group in
            for endpoint in endpoints {
                group.addTask {
                    let c = LineConnection(endpoint: endpoint, pin: pin)
                    do {
                        try await withTaskCancellationHandler {
                            try await c.start()
                        } onCancel: {
                            c.cancel()
                        }
                        return c
                    } catch {
                        c.cancel()
                        throw error
                    }
                }
            }
            var certError: Error?
            var lastError: Error = EngineError.unreachable("no address for this Mac")
            while !group.isEmpty {
                do {
                    if let winner = try await group.next() {
                        group.cancelAll()
                        return winner
                    }
                } catch {
                    if case let EngineError.unreachable(msg) = error, msg.contains("certificate") {
                        certError = error
                    }
                    lastError = error
                }
            }
            throw certError ?? lastError
        }
    }
}

private final class Once: @unchecked Sendable {
    private let lock = NSLock()
    private var done = false
    func run(_ body: () -> Void) {
        lock.lock()
        defer { lock.unlock() }
        guard !done else { return }
        done = true
        body()
    }
}

// MARK: - Pairing

public struct PairingResult: Sendable {
    public var host: RemoteHost
    public var token: String
}

public enum Pairing {
    /// Trade a one-time code for a token. With no fingerprint in `target`, the
    /// certificate seen is trusted and returned so the user can compare it.
    public static func pair(_ target: PairingTarget, code: String, deviceName: String) async throws -> PairingResult {
        let connection = try await LineConnection.open(target.endpoints, pin: target.fingerprint)
        defer { connection.cancel() }
        guard case let .paired(token, deviceID, hostName) = try await connection.call(.pair(code: code, device: deviceName)) else {
            throw EngineError.unexpectedResponse
        }
        guard let fingerprint = connection.observedFingerprint else { throw EngineError.unexpectedResponse }
        let host = RemoteHost(deviceID: deviceID, name: hostName, serviceName: target.serviceName ?? hostName,
                              address: target.address ?? target.addresses.first, addresses: target.allAddresses,
                              port: target.port, fingerprint: fingerprint)
        return PairingResult(host: host, token: token)
    }
}

// MARK: - Engine

/// Talks to a paired Mac's gravitond over TLS. Requests are sent one at a
/// time on one connection, which reconnects (and re-authenticates) as needed.
public actor RemoteEngine: EngineService {
    public nonisolated let host: RemoteHost
    private let token: String
    private var connection: LineConnection?
    private var busy = false
    private var waiters: [CheckedContinuation<Void, Never>] = []

    public init(host: RemoteHost, token: String) {
        self.host = host
        self.token = token
    }

    deinit {
        connection?.cancel()
    }

    private func acquire() async {
        if !busy {
            busy = true
            return
        }
        await withCheckedContinuation { waiters.append($0) }
    }

    private func release() {
        if waiters.isEmpty { busy = false } else { waiters.removeFirst().resume() }
    }

    private func connected() async throws -> LineConnection {
        if let connection { return connection }
        let c = try await LineConnection.open(host.endpoints, pin: host.fingerprint)
        do {
            guard case .authenticated = try await c.call(.auth(token: token)) else { throw EngineError.unexpectedResponse }
        } catch {
            c.cancel()
            throw error
        }
        connection = c
        return c
    }

    func call(_ request: EngineRequest) async throws -> EngineResponse {
        await acquire()
        defer { release() }
        do {
            return try await connected().call(request)
        } catch EngineError.daemon(let message) {
            throw EngineError.daemon(message) // the connection is fine
        } catch {
            connection?.cancel()
            connection = nil
            throw error
        }
    }

    public func ping() async throws -> UInt32 {
        guard case let .pong(version) = try await call(.ping) else { throw EngineError.unexpectedResponse }
        return version
    }

    public func engineInfo() async throws -> EngineInfo {
        guard case let .engine(info) = try await call(.engineInfo) else { throw EngineError.unexpectedResponse }
        return info
    }

    public func macVmPoolStatus() async throws -> MacVmPoolStatus {
        guard case let .macVmPoolStatus(pool) = try await call(.macVmPoolStatus) else { throw EngineError.unexpectedResponse }
        return pool
    }

    public func leaseMacVm(_ spec: MacVmLeaseSpec) async throws -> MacVmSlot {
        guard case let .macVmSlot(slot) = try await call(.macVmLease(spec)) else { throw EngineError.unexpectedResponse }
        return slot
    }

    public func releaseMacVm(vmName: String, leaseId: String?, destroy: Bool, reset: Bool) async throws {
        let request = EngineRequest.macVmRelease(vmName: vmName, leaseId: leaseId, destroy: destroy, reset: reset)
        guard case .macVmReleased = try await call(request) else { throw EngineError.unexpectedResponse }
    }

    public func controlMacVm(vmName: String, leaseId: String?, action: MacVmControlAction) async throws -> MacVmSlot {
        let request = EngineRequest.macVmAction(vmName: vmName, leaseId: leaseId, action: action)
        guard case let .macVmSlot(slot) = try await call(request) else { throw EngineError.unexpectedResponse }
        return slot
    }

    public func containers() async throws -> [Container] {
        guard case let .containers(list) = try await call(.listContainers) else { throw EngineError.unexpectedResponse }
        return list
    }

    public func images() async throws -> [ImageInfo] {
        guard case let .images(list) = try await call(.listImages) else { throw EngineError.unexpectedResponse }
        return list
    }

    public func volumes() async throws -> [VolumeInfo] {
        guard case let .volumes(list) = try await call(.listVolumes) else { throw EngineError.unexpectedResponse }
        return list
    }

    public func createVolume(name: String) async throws -> VolumeInfo {
        guard case let .volume(vol) = try await call(.createVolume(name: name)) else { throw EngineError.unexpectedResponse }
        return vol
    }

    public func removeVolume(name: String) async throws -> UInt64 {
        guard case let .volumeRemoved(_, freed) = try await call(.removeVolume(name: name)) else { throw EngineError.unexpectedResponse }
        return freed
    }

    public func networkInfo() async throws -> NetworkInfo {
        guard case let .network(info) = try await call(.networkInfo) else { throw EngineError.unexpectedResponse }
        return info
    }

    public func networks() async throws -> [UserNetwork] {
        guard case let .networks(list) = try await call(.listNetworks) else { throw EngineError.unexpectedResponse }
        return list
    }

    public func createNetwork(name: String, internalOnly: Bool = false, labels: [String: String] = [:]) async throws -> UserNetwork {
        guard case let .networkCreated(net) = try await call(.createNetwork(name: name, internal: internalOnly, labels: labels)) else {
            throw EngineError.unexpectedResponse
        }
        return net
    }

    public func removeNetwork(name: String) async throws -> String {
        guard case let .networkRemoved(removed) = try await call(.removeNetwork(name: name)) else {
            throw EngineError.unexpectedResponse
        }
        return removed
    }

    public func connectNetwork(network: String, container: String) async throws -> Bool {
        guard case let .networkUpdated(_, _, connected) = try await call(.connectNetwork(network: network, container: container)) else {
            throw EngineError.unexpectedResponse
        }
        return connected
    }

    public func disconnectNetwork(network: String, container: String) async throws -> Bool {
        guard case let .networkUpdated(_, _, connected) = try await call(.disconnectNetwork(network: network, container: container)) else {
            throw EngineError.unexpectedResponse
        }
        return connected
    }

    public func logs(id: String, tail: Int?, sinceMs: UInt64? = nil, untilMs: UInt64? = nil) async throws -> [LogLine] {
        guard case let .logs(lines) = try await call(.logs(id: id, tail: tail, follow: false, sinceMs: sinceMs, untilMs: untilMs)) else {
            throw EngineError.unexpectedResponse
        }
        return lines
    }

    /// Stream container logs in real time (`follow: true`) over TLS from the paired Mac.
    public nonisolated func logsStream(id: String, tail: Int? = nil, sinceMs: UInt64? = nil, untilMs: UInt64? = nil) -> AsyncThrowingStream<LogLine, Error> {
        let host = self.host, token = self.token
        return AsyncThrowingStream { continuation in
            let task = Task.detached {
                do {
                    let c = try await LineConnection.open(host.endpoints, pin: host.fingerprint)
                    defer { c.cancel() }
                    try Task.checkCancellation()
                    try await withTaskCancellationHandler {
                        guard case .authenticated = try await c.call(.auth(token: token)) else {
                            throw EngineError.unexpectedResponse
                        }
                        try await c.send(Wire.line(.logs(id: id, tail: tail, follow: true, sinceMs: sinceMs, untilMs: untilMs)))
                        while true {
                            try Task.checkCancellation()
                            switch try Wire.decoder.decode(EngineResponse.self, from: try await c.readLine()) {
                            case let .log(entry):
                                continuation.yield(entry)
                            case .logEnd:
                                continuation.finish()
                                return
                            case let .error(message):
                                throw EngineError.daemon(message)
                            default:
                                throw EngineError.unexpectedResponse
                            }
                        }
                    } onCancel: {
                        c.cancel()
                    }
                } catch is CancellationError {
                    continuation.finish()
                } catch {
                    if Task.isCancelled {
                        continuation.finish()
                    } else {
                        continuation.finish(throwing: error)
                    }
                }
            }
            continuation.onTermination = { _ in task.cancel() }
        }
    }

    public func start(id: String) async throws -> Container { try await container(.start(id: id)) }
    public func stop(id: String) async throws -> Container { try await container(.stop(id: id)) }
    public func pause(id: String) async throws -> Container { try await container(.pause(id: id)) }
    public func unpause(id: String) async throws -> Container { try await container(.unpause(id: id)) }
    public func fork(_ spec: ForkSpec) async throws -> [Container] {
        guard case let .forked(created) = try await separately(.fork(spec)) else { throw EngineError.unexpectedResponse }
        return created
    }
    public func freezeAndExport(id: String, destBundleDir: String, keepPaused: Bool = false, exitCode: Int32? = nil, failedStep: String? = nil) async throws -> FrozenBundleInfo {
        guard case let .frozenExported(info) = try await call(.freezeAndExport(id: id, destBundleDir: destBundleDir, keepPaused: keepPaused, exitCode: exitCode, failedStep: failedStep)) else {
            throw EngineError.unexpectedResponse
        }
        return info
    }
    public func restoreFrozen(bundleDir: String, name: String? = nil, ephemeral: Bool = true) async throws -> FrozenRestoreInfo {
        guard case let .frozenRestored(info) = try await separately(.restoreFrozen(bundleDir: bundleDir, name: name, ephemeral: ephemeral)) else {
            throw EngineError.unexpectedResponse
        }
        return info
    }
    public func hibernateStack(key: String, project: String) async throws -> StackCheckpointInfo {
        guard case let .stackHibernated(info) = try await separately(.hibernateStack(key: key, project: project)) else {
            throw EngineError.unexpectedResponse
        }
        return info
    }
    public func thawStack(key: String, stopConflicts: Bool = true) async throws -> (key: String, project: String, containers: [Container]) {
        guard case let .stackThawed(key: restoredKey, project: project, containers: containers) = try await separately(.thawStack(key: key, stopConflicts: stopConflicts)) else {
            throw EngineError.unexpectedResponse
        }
        return (restoredKey, project, containers)
    }
    public func listStackCheckpoints() async throws -> [StackCheckpointInfo] {
        guard case let .stackCheckpoints(list) = try await call(.listStackCheckpoints) else {
            throw EngineError.unexpectedResponse
        }
        return list
    }
    public func deleteStackCheckpoint(key: String) async throws -> String {
        guard case let .stackCheckpointDeleted(deleted) = try await call(.deleteStackCheckpoint(key: key)) else {
            throw EngineError.unexpectedResponse
        }
        return deleted
    }
    public func saveWarmTemplate(key: String, containerId: String) async throws -> WarmTemplateInfo {
        guard case let .warmTemplateSaved(info) = try await separately(.saveWarmTemplate(key: key, containerId: containerId)) else {
            throw EngineError.unexpectedResponse
        }
        return info
    }
    public func runFromWarmTemplate(key: String, name: String, workspace: String, cpus: UInt32? = nil, memoryMib: UInt64? = nil, env: [String] = []) async throws -> Container {
        guard case let .container(c) = try await separately(.runFromWarmTemplate(key: key, name: name, workspace: workspace, cpus: cpus, memoryMib: memoryMib, env: env)) else {
            throw EngineError.unexpectedResponse
        }
        return c
    }
    public func listWarmTemplates() async throws -> [WarmTemplateInfo] {
        guard case let .warmTemplates(list) = try await call(.listWarmTemplates) else {
            throw EngineError.unexpectedResponse
        }
        return list
    }
    public func deleteWarmTemplate(key: String) async throws -> String {
        guard case let .warmTemplateDeleted(deleted) = try await call(.deleteWarmTemplate(key: key)) else {
            throw EngineError.unexpectedResponse
        }
        return deleted
    }
    public func prepareMigration(image: String, digest: String, name: String) async throws -> MigrationPrepareResult {
        guard case let .migrationReady(ready) = try await call(.prepareMigration(image: image, digest: digest, name: name)) else {
            throw EngineError.unexpectedResponse
        }
        return ready
    }
    public func getPowerAndOffload() async throws -> (power: PowerStatus, policy: OffloadPolicy) {
        guard case let .powerAndOffload(power: power, policy: policy) = try await call(.getPowerAndOffload) else {
            throw EngineError.unexpectedResponse
        }
        return (power, policy)
    }
    public func setOffloadPolicy(_ policy: OffloadPolicy) async throws -> (power: PowerStatus, policy: OffloadPolicy) {
        guard case let .powerAndOffload(power: power, policy: updated) = try await call(.setOffloadPolicy(policy)) else {
            throw EngineError.unexpectedResponse
        }
        return (power, updated)
    }
    public func startPortTunnel(containerName: String, remoteHost: String, remoteAddr: String, localPort: UInt16, remotePort: UInt16) async throws -> ActiveTunnel {
        guard case let .portTunnels(list) = try await call(
            .startPortTunnel(containerName: containerName, remoteHost: remoteHost, remoteAddr: remoteAddr, localPort: localPort, remotePort: remotePort)
        ), let first = list.first else {
            throw EngineError.unexpectedResponse
        }
        return first
    }
    public func listPortTunnels() async throws -> [ActiveTunnel] {
        guard case let .portTunnels(list) = try await call(.listPortTunnels) else {
            throw EngineError.unexpectedResponse
        }
        return list
    }
    public func stopPortTunnel(id: String) async throws -> String {
        guard case let .portTunnelStopped(removed) = try await call(.stopPortTunnel(id: id)) else {
            throw EngineError.unexpectedResponse
        }
        return removed
    }
    public nonisolated func exportMigration(id: String, includeVmState: Bool = true, to archiveFile: URL) async throws -> MigrationBundleInfo {
        try await receiveArchive(request: .exportMigration(id: id, includeVmState: includeVmState), to: archiveFile) { response in
            guard case let .migrationArchive(info) = response else { throw EngineError.unexpectedResponse }
            return info
        }
    }
    public nonisolated func importMigration(from archiveFile: URL, size: UInt64, name: String? = nil, start: Bool = true) async throws -> Container {
        try await sendArchive(request: .importMigration(size: size, name: name, start: start), from: archiveFile) { response in
            guard case let .migrationImported(c) = response else { throw EngineError.unexpectedResponse }
            return c
        }
    }
    public func diff(id: String) async throws -> [DiffEntry] {
        guard case let .diff(entries) = try await call(.diff(id: id)) else { throw EngineError.unexpectedResponse }
        return entries
    }
    public func getNetworkPolicy(id: String) async throws -> ContainerNetworkPolicy {
        guard case let .networkPolicy(policy) = try await call(.getNetworkPolicy(id: id)) else { throw EngineError.unexpectedResponse }
        return policy
    }
    public func setNetworkPolicy(id: String, egress: EgressPolicy?, chaos: ChaosProfile?) async throws -> ContainerNetworkPolicy {
        guard case let .networkPolicy(policy) = try await call(.setNetworkPolicy(id: id, egress: egress, chaos: chaos)) else {
            throw EngineError.unexpectedResponse
        }
        return policy
    }
    public func setXRay(id: String, enabled: Bool) async throws -> Bool {
        guard case let .xrayStatus(active) = try await call(.setXRay(id: id, enabled: enabled)) else {
            throw EngineError.unexpectedResponse
        }
        return active
    }
    public func xrayEvents(id: String, limit: Int?) async throws -> [XRayEvent] {
        guard case let .xrayEvents(events) = try await call(.xray(id: id, follow: false, limit: limit)) else {
            throw EngineError.unexpectedResponse
        }
        return events
    }

    /// Stream live X-Ray syscall/network events (`follow: true`) over TLS from the paired Mac.
    public nonisolated func xrayStream(id: String, limit: Int? = nil) -> AsyncThrowingStream<XRayEvent, Error> {
        let host = self.host, token = self.token
        return AsyncThrowingStream { continuation in
            let task = Task.detached {
                do {
                    let c = try await LineConnection.open(host.endpoints, pin: host.fingerprint)
                    defer { c.cancel() }
                    try Task.checkCancellation()
                    try await withTaskCancellationHandler {
                        guard case .authenticated = try await c.call(.auth(token: token)) else {
                            throw EngineError.unexpectedResponse
                        }
                        try await c.send(Wire.line(.xray(id: id, follow: true, limit: limit)))
                        while true {
                            try Task.checkCancellation()
                            switch try Wire.decoder.decode(EngineResponse.self, from: try await c.readLine()) {
                            case let .xrayEvent(event):
                                continuation.yield(event)
                            case let .xrayEvents(list):
                                for item in list { continuation.yield(item) }
                                continuation.finish()
                                return
                            case let .error(message):
                                throw EngineError.daemon(message)
                            default:
                                throw EngineError.unexpectedResponse
                            }
                        }
                    } onCancel: {
                        c.cancel()
                    }
                } catch is CancellationError {
                    continuation.finish()
                } catch {
                    if Task.isCancelled {
                        continuation.finish()
                    } else {
                        continuation.finish(throwing: error)
                    }
                }
            }
            continuation.onTermination = { _ in task.cancel() }
        }
    }
    public func restart(id: String) async throws -> Container { try await container(.restart(id: id)) }
    /// Runs and pulls can take minutes (a pull, a VM boot): they get a connection
    /// of their own so the shared one keeps answering the list and logs meanwhile.
    public func run(_ spec: RunSpec) async throws -> Container {
        guard case let .container(c) = try await separately(.run(spec)) else { throw EngineError.unexpectedResponse }
        return c
    }

    public func pull(reference: String) async throws -> ImageInfo {
        guard case let .image(image) = try await separately(.pull(reference: reference)) else { throw EngineError.unexpectedResponse }
        return image
    }

    public func tagImage(source: String, target: String) async throws -> ImageInfo {
        guard case let .image(image) = try await call(.tagImage(source: source, target: target)) else { throw EngineError.unexpectedResponse }
        return image
    }

    public func pushImage(reference: String) async throws -> ImagePushResult {
        guard case let .imagePushed(res) = try await separately(.pushImage(reference: reference)) else { throw EngineError.unexpectedResponse }
        return res
    }

    public func commit(_ spec: CommitSpec) async throws -> ImageInfo {
        guard case let .image(image) = try await separately(.commit(spec)) else { throw EngineError.unexpectedResponse }
        return image
    }

    /// Export one or more images on the paired Mac into a local `.tar` archive at `archiveFile`.
    public nonisolated func saveImage(references: [String], to archiveFile: URL) async throws {
        _ = try await receiveArchive(request: .saveImage(references: references), to: archiveFile) { response in
            guard case .imageArchive = response else { throw EngineError.unexpectedResponse }
        }
    }

    /// Upload a local `.tar` or `.tar.gz` archive to load image(s) on the paired Mac.
    public nonisolated func loadImage(from archiveFile: URL, size: UInt64) async throws -> [ImageInfo] {
        try await sendArchive(request: .loadImage(size: size), from: archiveFile) { response in
            guard case let .images(list) = response else { throw EngineError.unexpectedResponse }
            return list
        }
    }

    /// Pull an image on the paired Mac, streaming per-layer progress before the final image.
    public nonisolated func pullStream(reference: String, platform: String? = nil) -> AsyncThrowingStream<PullEvent, Error> {
        let host = self.host, token = self.token
        return AsyncThrowingStream { continuation in
            let task = Task.detached {
                do {
                    let c = try await LineConnection.open(host.endpoints, pin: host.fingerprint)
                    defer { c.cancel() }
                    guard case .authenticated = try await c.call(.auth(token: token)) else { throw EngineError.unexpectedResponse }
                    try await c.send(Wire.line(.pull(reference: reference, progress: true, platform: platform)))
                    while true {
                        try Task.checkCancellation()
                        switch try Wire.decoder.decode(EngineResponse.self, from: try await c.readLine()) {
                        case let .pullProgress(progress): continuation.yield(.progress(progress))
                        case let .image(image):
                            continuation.yield(.pulled(image))
                            continuation.finish()
                            return
                        case let .error(message): throw EngineError.daemon(message)
                        default: throw EngineError.unexpectedResponse
                        }
                    }
                } catch {
                    continuation.finish(throwing: error)
                }
            }
            continuation.onTermination = { _ in task.cancel() }
        }
    }

    private nonisolated func separately(_ request: EngineRequest) async throws -> EngineResponse {
        let c = try await LineConnection.open(host.endpoints, pin: host.fingerprint)
        defer { c.cancel() }
        guard case .authenticated = try await c.call(.auth(token: token)) else { throw EngineError.unexpectedResponse }
        return try await c.call(request)
    }

    public func remove(id: String) async throws -> String {
        guard case let .removed(removed) = try await call(.remove(id: id)) else { throw EngineError.unexpectedResponse }
        return removed
    }

    public func diskUsage() async throws -> DiskUsage {
        guard case let .diskUsage(u) = try await call(.diskUsage) else { throw EngineError.unexpectedResponse }
        return u
    }

    public func removeImage(reference: String) async throws -> UInt64 {
        guard case let .imageRemoved(_, freed, _) = try await call(.removeImage(reference: reference)) else { throw EngineError.unexpectedResponse }
        return freed
    }

    public func prune(_ spec: PruneSpec) async throws -> PruneReport {
        guard case let .pruned(r) = try await call(.prune(spec)) else { throw EngineError.unexpectedResponse }
        return r
    }

    public func stats(id: String) async throws -> ContainerStats {
        guard case let .stats(stats) = try await call(.stats(id: id)) else { throw EngineError.unexpectedResponse }
        return stats
    }

    public func listFiles(id: String, path: String) async throws -> DirectoryListing {
        guard case let .files(listing) = try await call(.listFiles(id: id, path: path)) else { throw EngineError.unexpectedResponse }
        return listing
    }

    public func readFile(id: String, path: String) async throws -> FileContents {
        guard case let .file(contents) = try await call(.readFile(id: id, path: path)) else { throw EngineError.unexpectedResponse }
        return contents
    }

    /// Download a file or folder from a container on the paired Mac as a tar archive.
    public nonisolated func getArchive(id: String, path: String, to archiveFile: URL) async throws -> (isDir: Bool, name: String) {
        try await receiveArchive(request: .getArchive(id: id, path: path), to: archiveFile) { response in
            guard case let .archive(isDir, name) = response else { throw EngineError.unexpectedResponse }
            return (isDir, name)
        }
    }

    /// Upload a tar archive into a container directory on the paired Mac.
    public nonisolated func putArchive(id: String, path: String, archiveFile: URL, size: UInt64) async throws -> UInt64 {
        try await sendArchive(request: .putArchive(id: id, path: path, size: size), from: archiveFile) { response in
            guard case let .copied(files) = response else { throw EngineError.unexpectedResponse }
            return files
        }
    }

    private nonisolated func receiveArchive<T: Sendable>(
        request: EngineRequest,
        to archiveFile: URL,
        parseHeader: @Sendable (EngineResponse) throws -> T
    ) async throws -> T {
        let c = try await LineConnection.open(host.endpoints, pin: host.fingerprint)
        defer { c.cancel() }
        guard case .authenticated = try await c.call(.auth(token: token)) else { throw EngineError.unexpectedResponse }
        try await c.send(Wire.line(request))
        let response = try Wire.decoder.decode(EngineResponse.self, from: try await c.readLine())
        if case let .error(message) = response { throw EngineError.daemon(message) }
        let meta = try parseHeader(response)
        FileManager.default.createFile(atPath: archiveFile.path, contents: nil)
        do {
            let out = try FileHandle(forWritingTo: archiveFile)
            defer { try? out.close() }
            while let chunk = try await c.receiveOrEOF() {
                try Task.checkCancellation()
                try out.write(contentsOf: chunk)
            }
        } catch {
            try? FileManager.default.removeItem(at: archiveFile)
            throw error
        }
        return meta
    }

    private nonisolated func sendArchive<T: Sendable>(
        request: EngineRequest,
        from archiveFile: URL,
        parseResponse: @Sendable (EngineResponse) throws -> T
    ) async throws -> T {
        let c = try await LineConnection.open(host.endpoints, pin: host.fingerprint)
        defer { c.cancel() }
        guard case .authenticated = try await c.call(.auth(token: token)) else { throw EngineError.unexpectedResponse }
        try await c.send(Wire.line(request))

        let source = try FileHandle(forReadingFrom: archiveFile)
        defer { try? source.close() }
        var sendError: Error?
        do {
            while let chunk = try source.read(upToCount: 1 << 20), !chunk.isEmpty {
                try Task.checkCancellation()
                try await c.send(chunk)
            }
        } catch {
            sendError = error
        }

        if let line = try? await c.readLine(),
           let response = try? Wire.decoder.decode(EngineResponse.self, from: line) {
            if case let .error(message) = response {
                throw EngineError.daemon(message)
            }
            if let sendError { throw sendError }
            return try parseResponse(response)
        }
        if let sendError { throw sendError }
        throw EngineError.io("the Mac closed the connection")
    }

    public func inspect(id: String) async throws -> ContainerDetails {
        guard case let .details(details) = try await call(.inspect(id: id)) else { throw EngineError.unexpectedResponse }
        return details
    }

    public func events(since: UInt64?, limit: Int?) async throws -> [EngineEvent] {
        guard case let .events(list) = try await call(.events(since: since, limit: limit)) else { throw EngineError.unexpectedResponse }
        return list
    }

    /// Ask this Mac to send push alerts to this device.
    public func registerPush(token: String, sandbox: Bool) async throws -> PushInfo {
        guard case let .push(info) = try await call(.registerPush(token: token, sandbox: sandbox)) else { throw EngineError.unexpectedResponse }
        return info
    }

    /// Builds send the folder over a connection of their own: the log streams back.
    public nonisolated func build(_ spec: BuildSpec) -> AsyncThrowingStream<BuildEvent, Error> {
        let host = self.host, token = self.token
        return AsyncThrowingStream { continuation in
            let task = Task.detached {
                var archive: URL?
                defer { if let archive { try? FileManager.default.removeItem(at: archive) } }
                do {
                    var spec = spec
                    let folder = URL(fileURLWithPath: spec.context)
                    let (file, size) = try BuildUpload.pack(folder, dockerfile: spec.dockerfile)
                    archive = file
                    if spec.tag == nil { spec.tag = BuildSpec.defaultName(for: spec.context) }
                    spec.upload = size
                    continuation.yield(.log("Sending \(folder.lastPathComponent) to \(host.name) (\(Format.bytes(size)))…"))

                    let c = try await LineConnection.open(host.endpoints, pin: host.fingerprint)
                    defer { c.cancel() }
                    guard case .authenticated = try await c.call(.auth(token: token)) else { throw EngineError.unexpectedResponse }
                    try await c.send(Wire.line(.build(spec)))
                    let source = try FileHandle(forReadingFrom: file)
                    defer { try? source.close() }
                    while let chunk = try source.read(upToCount: 1 << 20), !chunk.isEmpty {
                        try Task.checkCancellation()
                        try await c.send(chunk)
                    }
                    while true {
                        switch try Wire.decoder.decode(EngineResponse.self, from: try await c.readLine()) {
                        case let .buildLog(line): continuation.yield(.log(line))
                        case let .image(image):
                            continuation.yield(.built(image))
                            continuation.finish()
                            return
                        case let .error(message): throw EngineError.daemon(message)
                        default: throw EngineError.unexpectedResponse
                        }
                    }
                } catch {
                    continuation.finish(throwing: error)
                }
            }
            continuation.onTermination = { _ in task.cancel() }
        }
    }

    /// Terminals get a connection of their own, so they don't hold up other requests.
    public func openTerminal(_ spec: ExecSpec) async throws -> any TerminalSession {
        try await RemoteTerminal.open(host: host, token: token, spec: spec)
    }

    public nonisolated func execCommand(id: String, command: [String], env: [String] = [], timeout: Int = 120) async throws -> ExecResult {
        let spec = ExecSpec(id: id, command: command, tty: false, rows: 0, cols: 0, env: env)
        let host = self.host, token = self.token
        return try await Task.detached {
            let c = try await LineConnection.open(host.endpoints, pin: host.fingerprint)
            defer { c.cancel() }
            guard case .authenticated = try await c.call(.auth(token: token)) else { throw EngineError.unexpectedResponse }
            try await c.send(Wire.line(.exec(spec)))
            var out = Data()
            let maxBytes = 128 * 1024
            var truncated = false
            while true {
                try Task.checkCancellation()
                switch try Wire.decoder.decode(EngineResponse.self, from: try await c.readLine()) {
                case let .execOutput(_, bytes):
                    if out.count < maxBytes {
                        let take = min(bytes.count, maxBytes - out.count)
                        out.append(contentsOf: bytes[..<take])
                        if take < bytes.count { truncated = true }
                    } else {
                        truncated = true
                    }
                case let .execExited(code):
                    return ExecResult(exitCode: code, output: String(decoding: out, as: UTF8.self), truncated: truncated)
                case let .error(message):
                    throw EngineError.daemon(message)
                default:
                    throw EngineError.unexpectedResponse
                }
            }
        }.value
    }

    public func snapshotStatus() async throws -> SnapshotInfo {
        guard case let .snapshots(info) = try await call(.snapshotStatus) else { throw EngineError.unexpectedResponse }
        return info
    }

    public func snapshotWarm(cpus: UInt32? = nil, memoryMib: UInt64? = nil, rosetta: Bool = false, slots: UInt32? = nil) async throws -> SnapshotInfo {
        guard case let .snapshots(info) = try await separately(.snapshotWarm(cpus: cpus, memoryMib: memoryMib, rosetta: rosetta, slots: slots)) else {
            throw EngineError.unexpectedResponse
        }
        return info
    }

    public func snapshotClear() async throws -> SnapshotInfo {
        guard case let .snapshots(info) = try await call(.snapshotClear) else { throw EngineError.unexpectedResponse }
        return info
    }

    public func listLogins() async throws -> [RegistryLoginInfo] {
        guard case let .logins(list) = try await call(.listLogins) else { throw EngineError.unexpectedResponse }
        return list
    }

    public func registryLogin(registry: String, username: String, password: String) async throws -> RegistryLoginInfo {
        guard case let .loggedIn(canonical, user) = try await separately(
            .registryLogin(registry: registry, username: username, password: password)
        ) else { throw EngineError.unexpectedResponse }
        return RegistryLoginInfo(registry: canonical, username: user)
    }

    public func registryLogout(registry: String) async throws -> String {
        guard case let .loggedOut(canonical) = try await call(.registryLogout(registry: registry)) else {
            throw EngineError.unexpectedResponse
        }
        return canonical
    }

    private func container(_ request: EngineRequest) async throws -> Container {
        guard case let .container(c) = try await call(request) else { throw EngineError.unexpectedResponse }
        return c
    }
}
