import SwiftUI
import TofuClientCore

extension SQLiteProfileStore {
    /// Open the persistent on-device SQLite store (Application Support),
    /// returning any open failure explicitly instead of silently substituting
    /// an in-memory database that discards user changes without warning.
    static func openDefault() -> (store: SQLiteProfileStore, storageError: String?) {
        let support = FileManager.default.urls(
            for: .applicationSupportDirectory, in: .userDomainMask
        )[0]
        do {
            try FileManager.default.createDirectory(at: support, withIntermediateDirectories: true)
            let path = support.appendingPathComponent("tofu-profiles.db").path
            return (try SQLiteProfileStore(path: path), nil)
        } catch {
            let fallback = try! SQLiteProfileStore(path: ":memory:")
            let message = "Saved servers could not be opened from storage (\(error.localizedDescription)). Changes won't persist until storage is available."
            return (fallback, message)
        }
    }
}

/// Root navigation switch — the MainActivity setContent analogue.
struct RootView: View {
    @ObservedObject var model: AppViewModel

    var body: some View {
        VStack(spacing: 0) {
            if let storageError = model.storageError {
                VStack(alignment: .leading, spacing: 8) {
                    Text("Storage unavailable").font(.headline)
                    Text(storageError).font(.caption)
                    Button("Retry storage") {
                        Task { await model.retryStorage() }
                    }
                    .buttonStyle(.bordered)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding()
                .background(Color.orange.opacity(0.14))
            }
            if let pending = model.pendingConnection {
                VStack(alignment: .leading, spacing: 8) {
                    Text("A connection link is ready to review.").font(.headline)
                    Text(ServerUrl.displayLabel(pending.baseUrl))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Text(pendingExplanation)
                        .font(.caption)
                    HStack {
                        Button("Use link", action: model.usePendingConnection)
                        Button(model.screen == .addEdit ? "Keep form" : "Keep open", action: model.keepCurrentForm)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding()
                .background(Color.accentColor.opacity(0.10))
            }
            // Pending metadata never changes the form identity. Only explicit
            // Use link, Add or Edit replaces its local state.
            switch model.screen {
            case .list:
                NavigationContainer {
                    ProfileListView(model: model)
                }
            case .addEdit:
                NavigationContainer {
                    AddEditProfileView(model: model).id(model.formRevision)
                }
            case .web(let profile):
                WebScreenView(
                    profile: profile,
                    session: model.session,
                    trustStore: model.trustStore,
                    onBack: model.backToList
                )
                .id(profile.id)
            }
        }
    }

    private var pendingExplanation: String {
        if case .web = model.screen {
            return "Use link leaves this server and opens the link for review. Nothing is saved or signed in until you choose Save."
        }
        return "Use link replaces this form, including its unsaved password. Nothing is saved or signed in until you choose Save."
    }
}

/// iOS 15-compatible navigation container so `.navigationTitle` and `.toolbar`
/// controls render on iOS 15 (`NavigationView`) and iOS 16+ (`NavigationStack`).
private struct NavigationContainer<Content: View>: View {
    @ViewBuilder let content: () -> Content

    var body: some View {
        if #available(iOS 16.0, *) {
            NavigationStack {
                content()
            }
        } else {
            NavigationView {
                content()
            }
            .navigationViewStyle(.stack)
        }
    }
}
