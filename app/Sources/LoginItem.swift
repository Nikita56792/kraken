// LoginItem.swift — "Start Kraken at login" for the app itself, as a per-user LaunchAgent.
//
// ~/Library/LaunchAgents/com.kraken.app.plist runs `/usr/bin/open -g -a <Kraken.app>` at login.
// Going through `open` (instead of launching the executable directly) matters twice: bootstrapping
// the agent while the app is already running only re-activates the running copy instead of starting
// a second one, and `launchctl bootout` never kills the app (the job is `open`, long gone).
//
// The disk itself does not depend on this: it is served and mounted by its own LaunchAgent that
// `kraken disk setup` installs. Quitting the app or turning this off leaves the disk mounted.
//
// Test switches: KRAKEN_APP_LOGIN_LABEL (default com.kraken.app), KRAKEN_APP_LAUNCHAGENTS_DIR.

import Foundation

@MainActor
enum LoginItem {
    static var label: String {
        #if DEBUG
        let e = ProcessInfo.processInfo.environment["KRAKEN_APP_LOGIN_LABEL"] ?? ""
        if !e.isEmpty { return e }
        #endif
        return "com.kraken.app"
    }

    static var directory: String {
        #if DEBUG
        let e = ProcessInfo.processInfo.environment["KRAKEN_APP_LAUNCHAGENTS_DIR"] ?? ""
        if !e.isEmpty { return e }
        #endif
        return NSHomeDirectory() + "/Library/LaunchAgents"
    }

    static var plistPath: String { directory + "/\(label).plist" }
    static var domain: String { "gui/\(getuid())" }

    /// The plist is present (launchd loads it at the next login).
    static var isRegistered: Bool { FileManager.default.fileExists(atPath: plistPath) }

    enum State: Equatable { case off, registered, loaded, stale(String) }

    /// Registered + whether launchd has the job loaded right now + whether it points at this copy of the app.
    static func state(_ done: @escaping @MainActor (State) -> Void) {
        guard isRegistered else { done(.off); return }
        if let target = registeredAppPath(), target != Bundle.main.bundlePath {
            done(.stale(target))
            return
        }
        runCLI("/bin/launchctl", ["print", "\(domain)/\(label)"], timeout: 10) { r in
            done(r.ok ? .loaded : .registered)
        }
    }

    static func registeredAppPath() -> String? {
        guard let d = FileManager.default.contents(atPath: plistPath),
              let p = try? PropertyListSerialization.propertyList(from: d, format: nil) as? [String: Any],
              let args = p["ProgramArguments"] as? [String], let last = args.last else { return nil }
        return last
    }

    static func enable(_ done: @escaping @MainActor (Bool, String?) -> Void) {
        let plist: [String: Any] = [
            "Label": label,
            "ProgramArguments": ["/usr/bin/open", "-g", "-a", Bundle.main.bundlePath],
            "RunAtLoad": true,
            "LimitLoadToSessionType": "Aqua",
            "ProcessType": "Interactive",
            "AssociatedBundleIdentifiers": [Bundle.main.bundleIdentifier ?? "com.kraken.app"],
        ]
        do {
            try FileManager.default.createDirectory(atPath: directory, withIntermediateDirectories: true)
            let data = try PropertyListSerialization.data(fromPropertyList: plist, format: .xml, options: 0)
            try data.write(to: URL(fileURLWithPath: plistPath), options: .atomic)
        } catch {
            done(false, "Could not write \(Paths.tildify(plistPath)): \(error.localizedDescription)")
            return
        }
        // Replace a previously loaded copy (e.g. one pointing at an old app location), then load.
        runCLI("/bin/launchctl", ["bootout", "\(domain)/\(label)"], timeout: 15) { _ in
            runCLI("/bin/launchctl", ["bootstrap", domain, plistPath], timeout: 15) { r in
                // The plist is in place either way; a failed bootstrap only means "from next login".
                done(true, r.ok ? nil : r.failureReason)
            }
        }
    }

    static func disable(_ done: @escaping @MainActor (Bool, String?) -> Void) {
        runCLI("/bin/launchctl", ["bootout", "\(domain)/\(label)"], timeout: 15) { _ in
            do {
                if isRegistered { try FileManager.default.removeItem(atPath: plistPath) }
                done(true, nil)
            } catch {
                done(false, "Could not remove \(Paths.tildify(plistPath)): \(error.localizedDescription)")
            }
        }
    }

    /// The app was moved since it was registered: point the login item at this copy only when
    /// running from /Applications/Kraken.app or when the currently registered app no longer exists
    /// on disk, so launching a development build never hijacks the production login item.
    static func repairIfMoved() {
        state { s in
            if case .stale(let target) = s {
                let isInstalledApp = Bundle.main.bundlePath == "/Applications/Kraken.app"
                let targetExists = FileManager.default.fileExists(atPath: target)
                if isInstalledApp || !targetExists {
                    enable { _, _ in }
                }
            }
        }
    }
}
