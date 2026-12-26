import SwiftUI
import TofuClientCore

/// Start / Stop / Check for the Tofu server behind [profile], driving the
/// host-side supervisor (`tofu-manager`). Port of SupervisorControls.kt:
///
///  1. Polls itself on first appearance when the profile is signed in.
///  2. Legal actions come from the pure ``ServerLifecycle`` state machine.
///  3. Owns ONE cancellable Task fenced by monotonic `callGeneration` +
///     ``CardKey`` so leaving the screen or editing the card cancels in-flight
///     work and never allows a stale task to overwrite state or clear `busy`.
struct SupervisorControlsView: View {

    let profile: Profile
    let session: SessionManager
    let client: SupervisorClient
    let onStateChange: (ServerState) -> Void
    let onServerReady: () -> Void

    @State private var running: Bool?
    @State private var busy = false
    @State private var failed = false
    @State private var message: String?
    /// Identity the running work belongs to — updated on card edits.
    @State private var currentKey: CardKey
    @State private var activeTask: Task<Void, Never>?
    @State private var callGeneration: UInt64 = 0

    init(
        profile: Profile,
        session: SessionManager,
        client: SupervisorClient,
        onStateChange: @escaping (ServerState) -> Void,
        onServerReady: @escaping () -> Void
    ) {
        self.profile = profile
        self.session = session
        self.client = client
        self.onStateChange = onStateChange
        self.onServerReady = onServerReady
        _currentKey = State(initialValue: CardKey.of(profile))
    }

    private var state: ServerState {
        ServerLifecycle.resolve(profile: profile, running: running, busy: busy, failed: failed)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                if busy {
                    ProgressView().controlSize(.small)
                }
                let caps = ServerLifecycle.capabilities(state)
                if caps.canStart {
                    Button {
                        run(.start, trigger: .user)
                    } label: {
                        Label("Start", systemImage: "play.fill")
                    }
                    .buttonStyle(.borderedProminent)
                    .tint(.accentColor)
                    .disabled(busy)
                }
                if caps.canStop {
                    Button {
                        run(.stop, trigger: .user)
                    } label: {
                        Label("Stop", systemImage: "stop.fill")
                    }
                    .buttonStyle(.bordered)
                    .disabled(busy)
                }
                if caps.canRefresh {
                    Button {
                        run(.status, trigger: .user)
                    } label: {
                        Label("Check", systemImage: "arrow.clockwise")
                    }
                    .buttonStyle(.borderless)
                    .disabled(busy)
                }
                Spacer(minLength: 0)
            }
            .controlSize(.small)

            if let message {
                Text(message)
                    .font(.caption)
                    .foregroundStyle(failed ? Color.red : Color.secondary)
            }
        }
        .onChange(of: state) { onStateChange($0) }
        .onAppear { onStateChange(state) }
        .onDisappear { cancelActiveWork() }
        // Card identity changed (URL / cookieHost / projectPath edit): cancel
        // any in-flight poll and reset per-card state so stale badges never survive.
        .onChange(of: CardKey.of(profile)) { newKey in
            cancelActiveWork()
            currentKey = newKey
            running = nil
            busy = false
            failed = false
            message = nil
        }
        .task(id: CardKey.of(profile)) {
            if running == nil && !busy {
                run(.status, trigger: .auto)
            }
        }
    }

    private func cancelActiveWork() {
        callGeneration &+= 1
        activeTask?.cancel()
        activeTask = nil
    }

    private func run(_ action: SupervisorAction, trigger: ProbeTrigger) {
        let plan = ServerLifecycle.probePlan(
            trigger: trigger, signedIn: ServerLifecycle.isSignedIn(profile)
        )
        guard plan.proceed else { return }

        cancelActiveWork()
        let gen = callGeneration
        let startedFor = CardKey.of(profile)
        let targetProfile = profile
        let targetSession = session
        let targetClient = client
        let signedIn = ServerLifecycle.isSignedIn(targetProfile)

        busy = true
        failed = false
        message = nil

        activeTask = Task {
            let outcome: RunOutcome?
            do {
                outcome = try await executeSupervisorCall(
                    profile: targetProfile,
                    action: action,
                    plan: plan,
                    signedIn: signedIn,
                    login: { await targetSession.login($0) },
                    call: { a, p in
                        switch a {
                        case .start: return await targetClient.start(p)
                        case .stop: return await targetClient.stop(p)
                        case .status: return await targetClient.status(p)
                        }
                    },
                    isCurrent: { !Task.isCancelled }
                )
            } catch {
                outcome = nil
            }
            await MainActor.run {
                guard !Task.isCancelled,
                      callGeneration == gen,
                      isStillCurrent(startedFor, currentKey) else { return }
                activeTask = nil
                busy = false
                if let outcome {
                    if let r = outcome.running { running = r }
                    failed = outcome.failed
                    message = outcome.message
                    if outcome.handOff {
                        onServerReady()
                    }
                }
            }
        }
    }
}
