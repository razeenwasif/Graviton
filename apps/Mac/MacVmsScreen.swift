import GravitonKit
import SwiftUI

struct MacVmsScreen: View {
    @Environment(EngineStore.self) private var store
    @State private var showLease = false
    @State private var pendingChange: SlotChange?
    @State private var busy = false

    private var canManagePool: Bool {
        !busy && (store.connection == .live || store.connection == .demo)
    }

    private var canLease: Bool {
        guard let pool = store.macVmPool else { return false }
        return canManagePool && pool.baseImageReady && pool.availableSlots > 0
    }

    var body: some View {
        VStack(spacing: 0) {
            ScreenHeader("macOS VMs", subtitle: subtitle) {
                if busy {
                    ProgressView().controlSize(.small)
                }
                Button {
                    showLease = true
                } label: {
                    Label("Lease VM", systemImage: "plus")
                }
                .buttonStyle(.gPrimary)
                .disabled(!canLease)
            }

            ScrollView {
                VStack(alignment: .leading, spacing: 18) {
                    if let pool = store.macVmPool {
                        capacity(pool)
                        if pool.slots.isEmpty {
                            GEmptyState("No macOS VMs yet", symbol: "desktopcomputer",
                                        detail: "The pool uses APFS copy-on-write clones of the terminal-mac base image. Lease a VM to give a thread its own macOS guest.",
                                        actionTitle: canLease ? "Lease VM" : nil) { showLease = true }
                                .gravitonCard(G.surfaceSubtle)
                        } else {
                            slotList(pool)
                        }
                    } else if store.connection == .connecting {
                        ProgressView("Loading macOS VM pool…")
                            .frame(maxWidth: .infinity)
                            .padding(24)
                    } else {
                        GEmptyState("macOS VM pool unavailable", symbol: "desktopcomputer",
                                    detail: store.connection == .unreachable
                                        ? "Reconnect to the selected Mac to view its pool."
                                        : "This daemon did not report a macOS VM pool. A compatible gravitond is needed to manage APFS copy-on-write clones of terminal-mac.")
                            .gravitonCard(G.surfaceSubtle)
                    }
                }
                .padding(.horizontal, 28)
                .padding(.top, 4)
                .padding(.bottom, 22)
            }
        }
        .sheet(isPresented: $showLease) {
            MacVmLeaseSheet(canSubmit: canLease)
        }
        .alert("Change macOS VM?",
               isPresented: Binding(get: { pendingChange != nil }, set: { if !$0 { pendingChange = nil } }),
               presenting: pendingChange) { change in
            Button(change.title, role: .destructive) { perform(change) }
            Button("Cancel", role: .cancel) {}
        } message: { change in
            Text(change.message)
        }
        .onChange(of: store.connection) { dismissPrompts() }
        .onChange(of: store.macVmPool?.host) { dismissPrompts() }
    }

    private var subtitle: String {
        if store.connection == .demo { return "Demo · APFS copy-on-write VM pool" }
        return store.macVmPool.map { "\($0.host) · APFS copy-on-write VM pool" } ?? "APFS copy-on-write VM pool"
    }

    private func capacity(_ pool: MacVmPoolStatus) -> some View {
        HStack(spacing: 8) {
            GTagPill("\(pool.activeCount) / \(pool.maxConcurrent) running",
                     color: pool.availableSlots > 0 ? G.mint : G.amber, icon: "desktopcomputer")
            GTagPill("Apple Silicon 2-VM cap", icon: "cpu")
            if pool.unmanagedRunning > 0 {
                GTagPill("\(pool.unmanagedRunning) unmanaged", color: G.amber, icon: "exclamationmark.circle")
                    .help("VMs running on this host outside the pool count toward host capacity.")
            }
            GTagPill(pool.baseImageReady ? "Base image ready" : "Base image missing",
                     color: pool.baseImageReady ? G.mint : G.warning,
                     icon: pool.baseImageReady ? "checkmark.circle" : "exclamationmark.circle")
                .help(pool.baseImage)
        }
        .frame(maxWidth: .infinity, alignment: .leading)
    }

    private func slotList(_ pool: MacVmPoolStatus) -> some View {
        VStack(spacing: 0) {
            ForEach(pool.slots) { slot in
                if slot.id != pool.slots.first?.id {
                    Divider().overlay(G.border)
                }
                HStack(alignment: .center, spacing: 14) {
                    Image(systemName: "desktopcomputer")
                        .font(.system(size: 16, weight: .medium))
                        .foregroundStyle(G.violet)
                        .frame(width: 36, height: 36)
                        .background(G.violet.opacity(0.12), in: RoundedRectangle(cornerRadius: 8))
                        .accessibilityHidden(true)

                    VStack(alignment: .leading, spacing: 6) {
                        HStack(spacing: 8) {
                            Text(slot.vmName)
                                .font(.system(size: 13, weight: .semibold))
                                .foregroundStyle(G.textPrimary)
                                .lineLimit(1)
                                .help(slot.vmName)
                            GTagPill(slot.status.rawValue.capitalized, color: tint(slot.status))
                                .fixedSize()
                        }
                        HStack(spacing: 8) {
                            threadBinding(slot)
                            Text(resources(slot))
                                .font(G.mono(11))
                                .foregroundStyle(G.textSecondary)
                                .fixedSize()
                            GTagPill(slot.host, icon: "desktopcomputer")
                                .help(slot.host)
                        }
                        if let error = slot.error {
                            Text(error)
                                .font(.system(size: 11))
                                .foregroundStyle(G.danger)
                                .lineLimit(2)
                                .help(error)
                        }
                    }
                    Spacer(minLength: 4)
                    slotActions(slot, availableSlots: pool.availableSlots)
                        .fixedSize()
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 12)
            }
        }
        .gravitonCard(G.surfaceSubtle)
    }

    private func threadBinding(_ slot: MacVmSlot) -> some View {
        let boundTo = slot.owner ?? slot.threadId
        return Text(boundTo.map { "← \($0)" } ?? "Unleased")
            .font(.system(size: 11))
            .foregroundStyle(boundTo == nil ? G.textMuted : G.textSecondary)
            .lineLimit(1)
            .help([slot.owner, slot.threadId].compactMap { $0 }.joined(separator: " · "))
    }

    private func resources(_ slot: MacVmSlot) -> String {
        let parts = [slot.cpus.map { "\($0) CPU" }, slot.memoryGib.map { "\($0) GiB" }].compactMap { $0 }
        return parts.isEmpty ? "—" : parts.joined(separator: " · ")
    }

    private func tint(_ status: MacVmStatus) -> Color {
        switch status {
        case .running: G.running
        case .available: G.sky
        case .provisioning, .starting, .stopping, .resetting: G.warning
        case .failed: G.danger
        }
    }

    private func slotActions(_ slot: MacVmSlot, availableSlots: Int) -> some View {
        let running = slot.status == .running
        let stable = running || slot.status == .available || slot.status == .failed
        return HStack(spacing: 6) {
            GActionPillButton(running ? "Stop" : "Start") {
                perform(.control(slot, running ? .stop : .start))
            }
            .disabled(!running && availableSlots <= 0)
            GActionPillButton("Reset") { pendingChange = .control(slot, .reset) }
            if slot.leaseId != nil {
                GActionPillButton("Release") { pendingChange = .release(slot) }
            }
            GActionPillButton("Remove", color: G.danger) { pendingChange = .control(slot, .remove) }
        }
        .disabled(!canManagePool || !stable)
    }

    private func perform(_ change: SlotChange) {
        guard canManagePool else { return }
        let slot = change.slot
        // The slot may have changed while a confirmation was open.
        guard let current = store.macVmPool?.slots.first(where: { $0.id == slot.id }),
              current.leaseId == slot.leaseId, current.status == slot.status else {
            store.lastError = "The VM changed. Review its current state before retrying."
            return
        }

        busy = true
        Task {
            defer { busy = false }
            do {
                switch change {
                case .control(_, let action):
                    try await store.controlMacVm(vmName: slot.vmName, leaseId: slot.leaseId, action: action)
                case .release:
                    try await store.releaseMacVm(vmName: slot.vmName, leaseId: slot.leaseId, destroy: false, reset: true)
                }
            } catch {
                store.lastError = error.localizedDescription
            }
        }
    }

    private func dismissPrompts() {
        showLease = false
        pendingChange = nil
    }

    private enum SlotChange {
        case control(MacVmSlot, MacVmControlAction)
        case release(MacVmSlot)

        var slot: MacVmSlot {
            switch self {
            case .control(let slot, _), .release(let slot): slot
            }
        }

        var title: String {
            switch self {
            case .control(_, let action): action.rawValue.capitalized
            case .release: "Release"
            }
        }

        var message: String {
            switch self {
            case .control(_, .remove):
                "Remove \(slot.vmName) and delete its VM disk? This cannot be undone."
            case .control(_, .reset):
                "Reset \(slot.vmName) to its base image? Changes in the VM will be lost."
            case .release:
                "End the lease for \(slot.vmName) and reset it for reuse? Changes in the VM will be lost."
            case .control: "\(title) \(slot.vmName)?"
            }
        }
    }
}

private struct MacVmLeaseSheet: View {
    @Environment(EngineStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    let canSubmit: Bool
    @State private var threadId = ""
    @State private var owner = ""
    @State private var start = true
    @State private var submitting = false
    @State private var failure: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("Lease macOS VM")
                .font(G.pageTitle())
                .foregroundStyle(G.textPrimary)
            Text("Bind a clone of the pool’s base image to a thread.")
                .foregroundStyle(G.textSecondary)

            GFormRow("Thread ID") {
                GTextField("Thread ID", text: $threadId)
                    .gravitonField(mono: true)
                    .accessibilityLabel("Thread ID")
            }
            GFormRow("Owner (optional)") {
                GTextField("Display name", text: $owner)
                    .gravitonField()
                    .accessibilityLabel("Owner")
            }
            Toggle("Start immediately", isOn: $start)
                .disabled(submitting)

            if let failure {
                Text(failure)
                    .font(.system(size: 12))
                    .foregroundStyle(G.danger)
                    .textSelection(.enabled)
            }

            HStack {
                if submitting { ProgressView().controlSize(.small) }
                Spacer()
                Button("Cancel") { dismiss() }
                    .buttonStyle(.gSecondary)
                    .keyboardShortcut(.cancelAction)
                    .disabled(submitting)
                Button("Lease VM", action: submit)
                    .buttonStyle(.gPrimary)
                    .keyboardShortcut(.defaultAction)
                    .disabled(!canSubmit || submitting || threadId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
        .padding(24)
        .frame(width: 420)
        .background(G.sheet)
        .interactiveDismissDisabled(submitting)
    }

    private func submit() {
        let thread = threadId.trimmingCharacters(in: .whitespacesAndNewlines)
        guard canSubmit, !submitting, !thread.isEmpty else { return }
        let name = owner.trimmingCharacters(in: .whitespacesAndNewlines)
        let spec = MacVmLeaseSpec(threadId: thread, owner: name.isEmpty ? nil : name, start: start)
        submitting = true
        failure = nil
        Task {
            defer { submitting = false }
            do {
                try await store.leaseMacVm(spec)
                dismiss()
            } catch {
                failure = error.localizedDescription
            }
        }
    }
}
