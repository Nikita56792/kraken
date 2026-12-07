// Disk.swift — the one thing the app manages: the Kraken Disk served by `kraken disk`.
//
// The app never touches the store itself. Everything goes through the CLI contract:
//   kraken disk setup [--store P] [--mountpoint P] [--name N] [--profile auto|max|balanced|eco] [--port N]
//   kraken disk status --json      kraken disk set-profile <p>      kraken disk start|stop|uninstall
//   kraken --version
// Every call is a subprocess run off the main thread (Runner.swift). Status is polled every 5 s while
// the menu or the statistics panel is open (every second while Statistics is open and data is being
// compressed, so "Compressing now" counts down live) and every 60 s otherwise.
//
// Hidden test switches (environment, never persisted):
//   KRAKEN_APP_CLI=<path>          use this kraken binary (e.g. a stub)
//   KRAKEN_APP_CLI_ARGS="…"        extra arguments placed before `disk` (e.g. "--config /tmp/disk.toml")
//   KRAKEN_APP_DISK_ARGS="…"       extra arguments after every disk subcommand (e.g. "--label com.kraken.disk.test")
//   KRAKEN_APP_SETUP_ARGS="…"      extra arguments for `disk setup` (e.g. "--port 11195 --mountpoint /tmp/x")
//   (separate words with "|" instead of spaces when a value contains spaces)
//   KRAKEN_APP_STATE=<file>        where the app remembers the last setup (default ~/Library/Application Support/Kraken/app.json)
//   KRAKEN_DISK_CONFIG=<file>      passed through to the CLI in the environment

import AppKit
import Foundation

// MARK: - Profile

enum DiskProfile: String, CaseIterable, Sendable {
    case auto, max, balanced, eco

    var title: String {
        switch self {
        case .auto: return "Auto"
        case .max: return "Maximum performance"
        case .balanced: return "Balanced"
        case .eco: return "Economy"
        }
    }

    var explanation: String {
        switch self {
        case .auto: return "Full speed while the disk is in use, economical when it is quiet"
        case .max: return "All cores and a large cache: fastest, more memory"
        case .balanced: return "Good speed with moderate CPU and memory use"
        case .eco: return "Low priority and a small cache: saves battery"
        }
    }
}

// MARK: - Status (`kraken disk status --json`)

struct FastUnpackStats: Sendable, Equatable {
    var enabled = false
    var cachedFiles = 0
    var cachedBytes: Double = 0
    var hits = 0
    var unpacks = 0
}

struct AdminCLIResult: Sendable {
    let ok: Bool
    let cancelled: Bool
    let output: String
}

@MainActor
final class SetupOperation {
    fileprivate var current: Command?
    fileprivate var isCancelled = false

    func cancel() {
        isCancelled = true
        current?.cancel()
    }
}

struct DiskStatus: Sendable, Equatable {
    var configured = true
    var mounted = false
    var mountpoint: String?
    var name: String?
    var store: String?
    var profile: DiskProfile?
    var profileRaw: String?
    /// For Auto: the profile in effect right now (max | balanced | eco).
    var activeProfile: String?
    /// The server could not apply a profile change live and is restarting (seconds; rare).
    var restartPending = false
    /// Data written but not yet compressed/deduplicated: what the real-time ingest works on now
    /// (`ingest_backlog_*`; older CLIs: `pending_*`).
    var backlogBytes: Double = 0
    var backlogFiles: Int?
    /// Total saved by the idle-time deep recompression.
    var recompressedSavedBytes: Double = 0
    var logicalBytes: Double = 0
    var onDiskBytes: Double = 0
    var savedBytes: Double = 0
    var ratio: Double = 0
    var files: Int?
    var hotBytes: Double = 0
    var hotFiles: Int?
    /// Hot files the sealer declined because they would not shrink (they stay plain).
    var hotDeclined: Int?
    /// Written but not yet judged by the background compressor, and bytes kept as is because
    /// they would not shrink (`pending_bytes`/`plain_bytes`; older CLIs: all hot bytes pending).
    var pendingBytes: Double = 0
    var plainBytes: Double = 0
    var reclaimableBytes: Double = 0
    var lastScrub: Date?
    var lastScrubOK: Bool?
    var lastScrubResult: String?
    var health = "ok"
    var serverPID: Int?
    var supervisorPID: Int?
    var sealing = false
    var scrubbing = false
    var error: String?
    /// "kext" (KrakenFS kernel extension) | "nfs" (loopback, compatibility); nil from older CLIs.
    var frontend: String?
    var configPath: String?
    var label: String?
    /// True when managed by a system boot LaunchDaemon (/Library/LaunchDaemons/com.kraken.disk.<user>.plist).
    var bootDaemon = false
    /// Explicit fast_unpack option from status JSON or disk.toml (nil = auto: on in NFS, off in kext).
    var fastUnpack: Bool?
    /// Live fast-unpack cache metrics reported by `disk status --json` (nil from older CLIs or kext mode).
    var fastUnpackStats: FastUnpackStats?
    /// Effective fast_unpack state taking auto-default into account.
    var fastUnpackEffective: Bool { fastUnpack ?? fastUnpackStats?.enabled ?? (frontend == "nfs") }
    /// Media layer: JPEG XL option and the background job it drives.
    var jpegXL = false
    var mediaJob = "idle"          // idle | converting | restoring
    var jpegFiles = 0
    var jpegConverted = 0
    var jpegPending = 0
    var jpegSavedBytes: Double = 0
    var audioSavedBytes: Double = 0

    /// Tolerant parser: missing fields keep their defaults, unknown fields are ignored, and any
    /// text around the JSON object (a warning line, say) is skipped.
    static func parse(_ text: String) -> DiskStatus? {
        guard let open = text.firstIndex(of: "{"), let close = text.lastIndex(of: "}"), open < close,
              let data = String(text[open...close]).data(using: .utf8),
              let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any] else { return nil }

        func str(_ k: String) -> String? {
            guard let v = obj[k] as? String, !v.isEmpty else { return nil }
            return v
        }
        func num(_ k: String) -> Double? { (obj[k] as? NSNumber)?.doubleValue ?? (obj[k] as? String).flatMap(Double.init) }
        func bool(_ k: String) -> Bool? { (obj[k] as? NSNumber)?.boolValue }

        var s = DiskStatus()
        if let c = bool("configured") ?? bool("set_up") { s.configured = c }
        s.mounted = bool("mounted") ?? false
        s.mountpoint = str("mountpoint")
        s.name = str("name")
        s.store = str("store") ?? str("store_path")
        s.profileRaw = str("profile")
        s.profile = s.profileRaw.flatMap { DiskProfile(rawValue: $0.lowercased()) }
        s.activeProfile = str("active_profile")
        s.restartPending = bool("restart_pending") ?? false
        s.logicalBytes = num("logical_bytes") ?? 0
        s.onDiskBytes = num("on_disk_bytes") ?? 0
        s.savedBytes = num("saved_bytes") ?? Swift.max(0, s.logicalBytes - s.onDiskBytes)
        s.ratio = num("ratio") ?? 0
        if s.ratio <= 0, s.onDiskBytes > 0 { s.ratio = s.logicalBytes / s.onDiskBytes }
        s.files = num("files").map { Int($0) }
        s.hotBytes = num("hot_bytes") ?? 0
        s.hotFiles = num("hot_files").map { Int($0) }
        s.hotDeclined = num("hot_declined").map { Int($0) }
        s.pendingBytes = num("pending_bytes") ?? s.hotBytes
        s.plainBytes = num("plain_bytes") ?? 0
        s.reclaimableBytes = num("reclaimable_bytes") ?? 0
        s.backlogBytes = num("ingest_backlog_bytes") ?? s.pendingBytes
        s.backlogFiles = num("ingest_backlog_files").map { Int($0) } ?? num("pending_files").map { Int($0) }
        s.recompressedSavedBytes = num("recompressed_saved_bytes") ?? 0
        s.lastScrub = str("last_scrub").flatMap(Fmt.parseISO8601)
        s.lastScrubResult = str("last_scrub_result")
        s.lastScrubOK = bool("last_scrub_ok") ?? s.lastScrubResult.map { r in
            let l = r.lowercased()
            return !(l.hasPrefix("errors") || l.hasPrefix("failed") || l.hasPrefix("error"))
        }
        // "OK" | "repairing" | "errors" (older contract: "ok" | "repairing" | "error")
        let h = (str("health") ?? "ok").lowercased()
        s.health = h == "errors" ? "error" : h
        s.serverPID = num("server_pid").map { Int($0) }
        s.supervisorPID = num("supervisor_pid").map { Int($0) }
        s.sealing = bool("sealing") ?? false
        s.scrubbing = bool("scrubbing") ?? false
        s.error = str("error")
        s.frontend = str("frontend")
        s.configPath = str("config")
        s.label = str("label")
        if let bd = bool("boot_daemon") {
            s.bootDaemon = bd
        } else if let mode = str("agent") ?? str("agent_mode") ?? str("service_mode") {
            let m = mode.lowercased()
            s.bootDaemon = m.contains("daemon") || m == "boot"
        } else if let lbl = s.label, !lbl.isEmpty {
            s.bootDaemon = FileManager.default.fileExists(atPath: "/Library/LaunchDaemons/\(lbl).plist")
        }
        if let fus = obj["fast_unpack_stats"] as? [String: Any] {
            func fnum(_ k: String) -> Double { (fus[k] as? NSNumber)?.doubleValue ?? 0 }
            let enabled = (fus["enabled"] as? NSNumber)?.boolValue ?? false
            s.fastUnpackStats = FastUnpackStats(
                enabled: enabled,
                cachedFiles: Int(fnum("cached_files")),
                cachedBytes: fnum("cached_bytes"),
                hits: Int(fnum("hits")),
                unpacks: Int(fnum("unpacks"))
            )
        }
        if let fu = bool("fast_unpack") {
            s.fastUnpack = fu
        } else if let fuStr = str("fast_unpack")?.lowercased() {
            if fuStr == "on" || fuStr == "true" { s.fastUnpack = true }
            else if fuStr == "off" || fuStr == "false" { s.fastUnpack = false }
        } else if let fus = s.fastUnpackStats {
            s.fastUnpack = fus.enabled
        } else {
            s.fastUnpack = DiskStatus.readFastUnpackFromConfig(s.configPath)
        }
        if let m = obj["media"] as? [String: Any] {
            func mnum(_ k: String) -> Double { (m[k] as? NSNumber)?.doubleValue ?? 0 }
            s.jpegXL = (m["jpeg_xl"] as? NSNumber)?.boolValue ?? false
            s.mediaJob = m["job"] as? String ?? "idle"
            s.jpegFiles = Int(mnum("jpeg_files"))
            s.jpegConverted = Int(mnum("jpeg_converted"))
            s.jpegPending = Int(mnum("jpeg_pending"))
            s.jpegSavedBytes = mnum("jpeg_saved_bytes")
            s.audioSavedBytes = mnum("audio_saved_bytes")
        }
        return s
    }

    /// Read optional `fast_unpack = true | false` from disk.toml when status JSON omits it.
    nonisolated static func readFastUnpackFromConfig(_ path: String?) -> Bool? {
        let cfgPath = path ?? (NSHomeDirectory() + "/Library/Application Support/Kraken/disk.toml")
        guard let text = try? String(contentsOfFile: cfgPath, encoding: .utf8) else { return nil }
        for rawLine in text.split(whereSeparator: \.isNewline) {
            let line = rawLine.split(separator: "#", maxSplits: 1, omittingEmptySubsequences: false).first
                .map { $0.trimmingCharacters(in: .whitespaces) } ?? ""
            guard line.hasPrefix("fast_unpack") else { continue }
            let parts = line.split(separator: "=", maxSplits: 1)
            guard parts.count == 2, parts[0].trimmingCharacters(in: .whitespaces) == "fast_unpack" else { continue }
            switch parts[1].trimmingCharacters(in: .whitespaces).lowercased() {
            case "true": return true
            case "false": return false
            default: return nil
            }
        }
        return nil
    }
}

enum DiskPhase: Equatable {
    case checking
    case noCLI(String)
    case notSetUp(String?)
    case starting
    case stopped
    case mounted
    case error(String)

    var isSetUp: Bool {
        switch self {
        case .starting, .stopped, .mounted, .error: return true
        default: return false
        }
    }
}

// MARK: - Controller

@MainActor
final class Disk {
    static let shared = Disk()

    private(set) var phase: DiskPhase = .checking
    private(set) var status: DiskStatus?
    private(set) var updated: Date?
    private(set) var cliVersion: String?
    /// The profile the user just picked, shown until `set-profile` finishes.
    private(set) var pendingProfile: DiskProfile?
    /// Set when the app itself started the disk; a not-yet-mounted disk is "starting" for a while.
    private var startedAt: Date?

    private var observers: [UUID: @MainActor () -> Void] = [:]
    private var refreshing = false
    private var refreshWaiters: [@MainActor () -> Void] = []
    private var timer: Timer?
    private var interactive = 0
    /// Views that want a 1 s refresh while data is being compressed (Statistics).
    private var live = 0

    static let defaultName = "Kraken Disk"
    static var defaultStore: String { NSHomeDirectory() + "/Library/Kraken/Disk" }

    var displayName: String { status?.name ?? (phase.isSetUp ? AppConfig.load().name : nil) ?? Disk.defaultName }
    var storePath: String? { status?.store ?? AppConfig.load().store }
    var effectiveProfile: DiskProfile? { pendingProfile ?? status?.profile }
    var isBootDaemon: Bool {
        if let s = status { return s.bootDaemon }
        #if DEBUG
        if !Paths.diskArgs.isEmpty || !Paths.cliArgs.isEmpty { return false }
        #endif
        return FileManager.default.fileExists(atPath: "/Library/LaunchDaemons/com.kraken.disk.\(NSUserName()).plist")
    }
    private var effectiveConfigPath: String {
        status?.configPath ?? (NSHomeDirectory() + "/Library/Application Support/Kraken/disk.toml")
    }
    private var bootDaemonLabel: String {
        if let lbl = status?.label, lbl.hasPrefix("com.kraken.disk."),
           FileManager.default.fileExists(atPath: "/Library/LaunchDaemons/\(lbl).plist") {
            return lbl
        }
        return "com.kraken.disk.\(NSUserName())"
    }
    private var adminConfigArgs: [String] {
        Paths.cliArgs.contains("--config") ? Paths.cliArgs : (["--config", effectiveConfigPath] + Paths.cliArgs)
    }

    /// Properly escape a string as an AppleScript literal.
    nonisolated static func appleScriptLiteral(_ s: String) -> String {
        let escaped = s
            .replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
            .replacingOccurrences(of: "\r", with: "\" & return & \"")
            .replacingOccurrences(of: "\n", with: "\" & linefeed & \"")
        return "(\"" + escaped + "\")"
    }

    /// Strips the `0:NN: execution error: ` prefix emitted by `/usr/bin/osascript`.
    nonisolated static func cleanOsascriptError(_ raw: String, fallback: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty { return fallback }
        if let range = trimmed.range(of: "execution error: ") {
            let after = String(trimmed[range.upperBound...]).trimmingCharacters(in: .whitespacesAndNewlines)
            if !after.isEmpty { return after }
        }
        return trimmed
    }

    /// Runs a CLI command with macOS administrator privileges via `/usr/bin/osascript` off the
    /// main thread so `@MainActor` / AppKit never freezes while waiting for authorization or
    /// execution. Every argument is POSIX-shell escaped via `Command.quote` and wrapped in an
    /// AppleScript literal.
    @discardableResult
    static func runAdminCLI(_ exe: String, _ args: [String], prompt: String, timeout: TimeInterval = 300,
                            completion: @escaping @MainActor (AdminCLIResult) -> Void) -> Command {
        let shellCmd = ([exe] + args).map(Command.quote).joined(separator: " ")
        let src = "do shell script " + appleScriptLiteral(shellCmd)
            + " with prompt " + appleScriptLiteral(prompt)
            + " with administrator privileges"
        return runCLI("/usr/bin/osascript", ["-e", src], timeout: timeout, qos: .userInitiated) { r in
            if r.ok {
                completion(AdminCLIResult(ok: true, cancelled: false,
                                          output: r.stdout.trimmingCharacters(in: .whitespacesAndNewlines)))
                return
            }
            let cancelled = r.cancelled || r.output.contains("(-128)") || r.output.lowercased().contains("user cancel")
            let msg = cleanOsascriptError(r.output, fallback: r.failureReason ?? "administrator command failed (exit \(r.exitCode))")
            completion(AdminCLIResult(ok: false, cancelled: cancelled, output: msg))
        }
    }

    // MARK: Observation

    @discardableResult
    func observe(_ f: @escaping @MainActor () -> Void) -> UUID {
        let id = UUID()
        observers[id] = f
        return id
    }

    func unobserve(_ id: UUID?) { if let id { observers[id] = nil } }

    private func notify() { for f in observers.values { f() } }

    // MARK: Polling

    func startPolling() {
        reschedule()
        refresh()
        // Validate the CLI once (and learn its version for Preferences).
        if let cli = Paths.kraken {
            runCLI(cli, ["--version"], timeout: 15) { r in
                if r.ok { self.cliVersion = r.stdout.trimmingCharacters(in: .whitespacesAndNewlines) }
                self.notify()
            }
        }
    }

    /// The menu or the statistics panel is on screen: poll every 5 s.
    func beginInteractive() {
        interactive += 1
        reschedule()
        if updated.map({ Date().timeIntervalSince($0) > 2 }) ?? true { refresh() }
    }

    func endInteractive() {
        interactive = Swift.max(0, interactive - 1)
        reschedule()
    }

    /// Statistics is on screen: refresh every second while there is a compression backlog.
    func beginLive() {
        live += 1
        beginInteractive()
    }

    func endLive() {
        live = Swift.max(0, live - 1)
        endInteractive()
    }

    /// Something is being compressed right now (the header says "compressing…").
    var compressing: Bool { (status?.backlogBytes ?? 0) > 0 }

    private var interval: TimeInterval {
        if live > 0 && compressing { return 1 }
        return interactive > 0 ? 5 : 60
    }

    private func reschedule() {
        if let t = timer, t.isValid, t.timeInterval == interval { return }
        timer?.invalidate()
        let t = Timer(timeInterval: interval, target: DiskTimerTarget.shared,
                      selector: #selector(DiskTimerTarget.tick), userInfo: nil, repeats: true)
        t.tolerance = interval / 10
        // .common so it keeps firing while the menu is being tracked.
        RunLoop.main.add(t, forMode: .common)
        timer = t
    }

    /// One `kraken disk status --json`. Overlapping requests are merged into the one in flight.
    func refresh(_ done: (@MainActor () -> Void)? = nil) {
        if let done { refreshWaiters.append(done) }
        if refreshing { return }
        guard let cli = Paths.kraken else {
            apply(phase: .noCLI("kraken CLI not found"), status: nil)
            finishRefresh()
            return
        }
        refreshing = true
        runCLI(cli, Paths.cliArgs + ["disk", "status", "--json"] + Paths.diskArgs, timeout: 20) { r in
            self.refreshing = false
            self.updated = Date()
            self.interpret(r)
            self.reschedule() // the backlog decides between 1 s and 5 s while Statistics is open
            self.finishRefresh()
        }
    }

    private func finishRefresh() {
        let w = refreshWaiters
        refreshWaiters.removeAll()
        for f in w { f() }
    }

    private func interpret(_ r: CommandResult) {
        let lower = r.output.lowercased()
        if r.timedOut {
            apply(phase: .error("status timed out"), status: status)
            return
        }
        if r.exitCode == 127 && r.stdout.isEmpty {
            apply(phase: .noCLI(r.output.trimmingCharacters(in: .whitespacesAndNewlines)), status: nil)
            return
        }
        if lower.contains("unrecognized subcommand") || lower.contains("unknown subcommand") {
            apply(phase: .notSetUp("This kraken CLI has no `disk` command yet."), status: nil)
            return
        }
        let parsed = DiskStatus.parse(r.stdout)
        if parsed == nil || parsed?.configured == false {
            let notSetUp = ["not set up", "not configured", "no disk", "disk setup"]
            let missingConfig = lower.contains("disk.toml") && lower.contains("no such file")
            if parsed?.configured == false || missingConfig || notSetUp.contains(where: lower.contains) {
                apply(phase: .notSetUp(nil), status: nil)
                return
            }
            let reason = r.ok ? "unreadable status from kraken disk" : (r.failureReason ?? "status failed")
            apply(phase: .error(reason.split(separator: "\n").last.map(String.init) ?? reason), status: status)
            return
        }
        guard let s = parsed else { return }
        if s.mounted { startedAt = nil }
        let phase: DiskPhase
        if let e = s.error {
            phase = .error(e)
        } else if s.health == "error" {
            phase = .error("the disk needs attention")
        } else if s.mounted {
            phase = .mounted
        } else if s.serverPID != nil || s.supervisorPID != nil || (startedAt.map { Date().timeIntervalSince($0) < 90 } ?? false) {
            phase = .starting
        } else {
            phase = .stopped
        }
        apply(phase: phase, status: s)
    }

    private func apply(phase: DiskPhase, status: DiskStatus?) {
        self.phase = phase
        self.status = status
        notify()
    }

    // MARK: Actions

    /// Opens the disk in Finder, starting it first when it is not mounted.
    func openInFinder() {
        switch phase {
        case .mounted:
            if let mp = status?.mountpoint { NSWorkspace.shared.open(URL(fileURLWithPath: mp)) }
        case .error where status?.mounted == true:
            if let mp = status?.mountpoint { NSWorkspace.shared.open(URL(fileURLWithPath: mp)) }
        case .notSetUp:
            SetupWindow.show(mode: .create)
        case .noCLI(let m):
            Alerts.error("Kraken is not installed correctly", "The kraken command-line tool was not found (\(m)).")
        case .checking:
            refresh { self.openInFinder() }
        case .starting:
            waitUntilMounted(timeout: 60) { ok in
                if ok { self.openInFinder() }
            }
        case .stopped, .error:
            start { ok, reason in
                guard ok else {
                    Alerts.error("The disk could not be started", reason ?? "unknown error")
                    return
                }
                self.waitUntilMounted(timeout: 60) { mounted in
                    if mounted { self.openInFinder() }
                    else { Alerts.error("The disk did not mount", "It was started but is not mounted after a minute. \(self.phaseText)") }
                }
            }
        }
    }

    func start(_ done: @escaping @MainActor (Bool, String?) -> Void) {
        guard let cli = Paths.kraken else { done(false, "kraken CLI not found"); return }
        startedAt = Date()
        apply(phase: .starting, status: status)
        if isBootDaemon {
            let args = adminConfigArgs + ["disk", "start", "--label", bootDaemonLabel, "--user", NSUserName()] + Paths.diskArgs
            Disk.runAdminCLI(cli, args, prompt: "Kraken needs administrator permission to start Kraken Disk (managed by the system boot daemon).") { res in
                if !res.ok { self.startedAt = nil }
                self.refresh { done(res.ok, res.ok ? nil : (res.cancelled ? "cancelled" : res.output)) }
            }
            return
        }
        runCLI(cli, Paths.cliArgs + ["disk", "start"] + Paths.diskArgs, timeout: 180) { r in
            if !r.ok { self.startedAt = nil }
            self.refresh { done(r.ok, r.failureReason) }
        }
    }

    func stop(_ done: @escaping @MainActor (Bool, String?) -> Void) {
        guard let cli = Paths.kraken else { done(false, "kraken CLI not found"); return }
        if isBootDaemon {
            let args = adminConfigArgs + ["disk", "stop", "--label", bootDaemonLabel, "--user", NSUserName()] + Paths.diskArgs
            Disk.runAdminCLI(cli, args, prompt: "Kraken needs administrator permission to stop Kraken Disk (managed by the system boot daemon).") { res in
                self.refresh { done(res.ok, res.ok ? nil : (res.cancelled ? "cancelled" : res.output)) }
            }
            return
        }
        runCLI(cli, Paths.cliArgs + ["disk", "stop"] + Paths.diskArgs, timeout: 120) { r in
            self.refresh { done(r.ok, r.failureReason) }
        }
    }

    /// Polls once a second until the disk is mounted (or the timeout passes).
    func waitUntilMounted(timeout: TimeInterval, _ done: @escaping @MainActor (Bool) -> Void) {
        let deadline = Date().addingTimeInterval(timeout)
        func step() {
            refresh {
                if self.status?.mounted == true { done(true); return }
                if Date() > deadline { done(false); return }
                if case .notSetUp = self.phase { done(false); return }
                DispatchQueue.main.asyncAfter(deadline: .now() + 1) { MainActor.assumeIsolated { step() } }
            }
        }
        step()
    }

    /// `kraken disk rename`: the name Finder shows; the path (and every link into the disk) stays.
    func rename(_ name: String, done: @escaping @MainActor (CommandResult) -> Void) {
        guard let cli = Paths.kraken else {
            NSSound.beep()
            done(CommandResult(display: "kraken", exitCode: 127, output: "kraken CLI not found",
                               timedOut: false, cancelled: false, duration: 0))
            return
        }
        runCLI(cli, Paths.cliArgs + ["disk", "rename", name] + Paths.diskArgs, timeout: 60) { r in
            if r.ok {
                var c = AppConfig.load()
                c.name = name
                c.save()
            }
            self.refresh { done(r) }
        }
    }

    func setProfile(_ p: DiskProfile, done: (@MainActor (Bool) -> Void)? = nil) {
        guard let cli = Paths.kraken, phase.isSetUp else { NSSound.beep(); done?(false); return }
        if effectiveProfile == p { done?(true); return }
        pendingProfile = p
        notify()
        runCLI(cli, Paths.cliArgs + ["disk", "set-profile", p.rawValue] + Paths.diskArgs, timeout: 60) { r in
            self.refresh {
                self.pendingProfile = nil
                self.notify()
                if !r.ok {
                    Alerts.error("The profile was not changed", r.failureReason ?? "unknown error")
                }
                done?(r.ok)
            }
        }
    }

    /// JPEG XL storage of photos on/off (`kraken disk set-option jpeg-xl on|off`); the server then
    /// converts or restores the JPEGs already on the disk in the background.
    func setJpegXL(_ on: Bool, _ done: @escaping @MainActor (Bool, String?) -> Void) {
        guard let cli = Paths.kraken, phase.isSetUp else { done(false, "the disk is not set up"); return }
        runCLI(cli, Paths.cliArgs + ["disk", "set-option", "jpeg-xl", on ? "on" : "off"] + Paths.diskArgs, timeout: 60) { r in
            self.refresh { done(r.ok, r.failureReason) }
        }
    }

    /// Fast unpack-on-use cache for high-speed files in NFS mode (`kraken disk set-option fast-unpack on|off`).
    func setFastUnpack(_ on: Bool, _ done: @escaping @MainActor (Bool, String?) -> Void) {
        guard let cli = Paths.kraken, phase.isSetUp else { done(false, "the disk is not set up"); return }
        runCLI(cli, Paths.cliArgs + ["disk", "set-option", "fast-unpack", on ? "on" : "off"] + Paths.diskArgs, timeout: 60) { r in
            self.refresh { done(r.ok, r.failureReason) }
        }
    }

    /// Switch between system-wide boot LaunchDaemon (mounts before user login) and per-user LaunchAgent.
    /// Calls `done(ok, cancelled, errorMessage)`.
    func setBootDaemon(_ enabled: Bool, force: Bool = false, _ done: @escaping @MainActor (Bool, Bool, String?) -> Void) {
        guard let cli = Paths.kraken, phase.isSetUp else { done(false, false, "the disk is not set up"); return }
        if enabled {
            var args = adminConfigArgs + ["disk", "boot-daemon", "install", "--user", NSUserName()]
            if force { args.append("--force") }
            Disk.runAdminCLI(
                cli, args,
                prompt: "Kraken needs administrator permission to mount Kraken Disk automatically at Mac startup (before login)."
            ) { res in
                self.refresh { done(res.ok, res.cancelled, res.ok ? nil : res.output) }
            }
        } else {
            let args = adminConfigArgs + ["disk", "boot-daemon", "uninstall", "--user", NSUserName()]
            Disk.runAdminCLI(
                cli, args,
                prompt: "Kraken needs administrator permission to switch Kraken Disk from boot-time mounting back to per-user login mounting."
            ) { res in
                guard res.ok else {
                    self.refresh { done(false, res.cancelled, res.output) }
                    return
                }
                // Boot daemon was removed cleanly; re-enable and start the per-user LaunchAgent.
                runCLI(cli, Paths.cliArgs + ["disk", "start"] + Paths.diskArgs, timeout: 120) { r in
                    self.refresh { done(r.ok, false, r.failureReason) }
                }
            }
        }
    }

    /// `kraken disk estimate-jpeg-xl`: what the JPEG XL option would free (a sample of the photos is
    /// encoded for real, nothing is changed) or cost when turned off. Needs the disk running.
    @discardableResult
    func estimateJpegXL(_ done: @escaping @MainActor (JxlEstimate?, String?) -> Void) -> Command? {
        guard let cli = Paths.kraken, phase.isSetUp else { done(nil, "the disk is not set up"); return nil }
        return runCLI(cli, Paths.cliArgs + ["disk", "estimate-jpeg-xl", "--json"] + Paths.diskArgs, timeout: 900) { r in
            guard r.ok, let data = r.stdout.data(using: .utf8),
                  let o = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else {
                done(nil, r.failureReason ?? "no answer")
                return
            }
            let n = { (k: String) -> Double in (o[k] as? NSNumber)?.doubleValue ?? 0 }
            done(JxlEstimate(jpegFiles: Int(n("jpeg_files")), convertedFiles: Int(n("converted_files")),
                             convertedSavedBytes: n("converted_saved_bytes"), pendingFiles: Int(n("pending_files")),
                             pendingBytes: n("pending_bytes"), sampledFiles: Int(n("sampled_files")),
                             estSavingBytes: n("est_saving_bytes")), nil)
        }
    }

    /// `kraken disk setup`. The only call in the app that changes the system.
    @discardableResult
    func setup(store: String, name: String, profile: DiskProfile,
               onLine: @escaping @MainActor (String) -> Void,
               done: @escaping @MainActor (CommandResult) -> Void) -> SetupOperation? {
        guard let cli = Paths.kraken else {
            done(CommandResult(display: "kraken", exitCode: 127, output: "kraken CLI not found",
                               timedOut: false, cancelled: false, duration: 0))
            return nil
        }
        let op = SetupOperation()
        let wasBootDaemon = isBootDaemon
        let setupArgs = Paths.cliArgs + ["disk", "setup", "--store", store, "--name", name, "--profile", profile.rawValue]
            + Paths.diskArgs + Paths.setupArgs

        let runMainSetup: @MainActor () -> Void = {
            self.startedAt = Date()
            op.current = runCLI(cli, setupArgs, timeout: 600, onLine: onLine) { r in
                if r.ok {
                    var c = AppConfig.load()
                    c.store = store
                    c.name = name
                    c.save()
                    if wasBootDaemon {
                        onLine("Re-enabling boot-time mounting (LaunchDaemon)…")
                        let reArgs = self.adminConfigArgs + ["disk", "boot-daemon", "install", "--user", NSUserName(), "--force"]
                        op.current = Disk.runAdminCLI(
                            cli, reArgs,
                            prompt: "Kraken needs administrator permission to re-enable boot-time mounting for Kraken Disk."
                        ) { re in
                            if re.ok {
                                self.refresh { done(r) }
                            } else {
                                let why = re.cancelled ? "cancelled by user" : re.output
                                let msg = "error: Disk configuration was updated, but boot-time mounting (LaunchDaemon) could not be re-enabled (\(why)). Re-enable it in Preferences."
                                let combined = (r.output.isEmpty ? "" : r.output + "\n") + msg
                                self.refresh {
                                    done(CommandResult(display: ([cli] + reArgs).map(Command.quote).joined(separator: " "),
                                                       exitCode: 1, output: combined, stdout: r.stdout,
                                                       timedOut: false, cancelled: false, duration: r.duration))
                                }
                            }
                        }
                        return
                    }
                    self.refresh { done(r) }
                } else {
                    self.startedAt = nil
                    if wasBootDaemon {
                        onLine("Restoring previous boot-time mounting (LaunchDaemon)…")
                        let rbArgs = self.adminConfigArgs + ["disk", "boot-daemon", "install", "--user", NSUserName(), "--force"]
                        op.current = Disk.runAdminCLI(
                            cli, rbArgs,
                            prompt: "Kraken needs administrator permission to restore boot-time mounting for Kraken Disk after setup did not complete."
                        ) { rb in
                            if rb.ok {
                                onLine("Restored previous boot-time mounting (LaunchDaemon).")
                                self.refresh { done(r) }
                            } else {
                                let why = rb.cancelled ? "cancelled by user" : rb.output
                                let rbNote = "error: Could not restore boot-time mounting (LaunchDaemon): \(why)"
                                let combined = (r.output.isEmpty ? "" : r.output + "\n") + rbNote
                                self.refresh {
                                    done(CommandResult(display: r.display,
                                                       exitCode: r.exitCode != 0 ? r.exitCode : 1,
                                                       output: combined, stdout: r.stdout,
                                                       timedOut: r.timedOut, cancelled: false, duration: r.duration))
                                }
                            }
                        }
                        return
                    }
                    self.refresh { done(r) }
                }
            }
        }

        if wasBootDaemon {
            onLine("Switching off boot daemon temporarily to update disk configuration…")
            let unArgs = adminConfigArgs + ["disk", "boot-daemon", "uninstall", "--user", NSUserName()]
            op.current = Disk.runAdminCLI(
                cli, unArgs,
                prompt: "Kraken needs administrator permission to update Kraken Disk while boot-time mounting is enabled."
            ) { res in
                guard res.ok && !op.isCancelled else {
                    let cancelled = res.cancelled || op.isCancelled
                    self.refresh {
                        done(CommandResult(display: ([cli] + unArgs).map(Command.quote).joined(separator: " "),
                                           exitCode: cancelled ? 0 : 1, output: res.output,
                                           timedOut: false, cancelled: cancelled, duration: 0))
                    }
                    return
                }
                runMainSetup()
            }
        } else {
            runMainSetup()
        }
        return op
    }

    // MARK: Presentation

    /// "mounted · 512 GB stored as 148 GB (3.46×)"
    var phaseText: String {
        switch phase {
        case .checking: return "checking…"
        case .noCLI: return "error: kraken CLI not found"
        case .notSetUp: return "not set up"
        case .starting: return "starting…"
        case .stopped: return "not mounted"
        case .error(let e): return "error: " + Fmt.clip(e, 70)
        case .mounted:
            guard let s = status else { return "mounted" }
            var t = "mounted · "
            if s.logicalBytes <= 0 {
                t += "empty"
            } else {
                t += "\(Fmt.short(s.logicalBytes)) stored as \(Fmt.short(s.onDiskBytes)) (\(Fmt.ratio(s.ratio)))"
            }
            if s.backlogBytes > 0 { t += " · compressing…" }
            if s.health == "repairing" { t += " · repairing" }
            return t
        }
    }

    var phaseColor: NSColor {
        switch phase {
        case .mounted: return status?.health == "repairing" ? .systemOrange : .systemGreen
        case .starting, .checking: return .systemOrange
        case .error, .noCLI: return .systemRed
        case .notSetUp, .stopped: return .tertiaryLabelColor
        }
    }
}

@MainActor
private final class DiskTimerTarget: NSObject {
    static let shared = DiskTimerTarget()
    @objc func tick() { Disk.shared.refresh() }
}

// MARK: - What the app remembers (only after a successful setup)

struct AppConfig: Codable {
    var store: String?
    var name: String?

    static var path: String {
        #if DEBUG
        if let p = ProcessInfo.processInfo.environment["KRAKEN_APP_STATE"], !p.isEmpty { return p }
        #endif
        return NSHomeDirectory() + "/Library/Application Support/Kraken/app.json"
    }

    static func load() -> AppConfig {
        guard let d = FileManager.default.contents(atPath: path),
              let c = try? JSONDecoder().decode(AppConfig.self, from: d) else { return AppConfig() }
        return c
    }

    func save() {
        let url = URL(fileURLWithPath: AppConfig.path)
        try? FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        let enc = JSONEncoder()
        enc.outputFormatting = [.prettyPrinted, .sortedKeys]
        if let d = try? enc.encode(self) { try? d.write(to: url, options: .atomic) }
    }
}

// MARK: - Tool discovery

enum Paths {
    static var env: [String: String] { ProcessInfo.processInfo.environment }

    /// <root>/app/Kraken.app  ->  <root>
    static var projectRoot: String? {
        var url = Bundle.main.bundleURL
        for _ in 0..<3 {
            url = url.deletingLastPathComponent()
            if FileManager.default.fileExists(atPath: url.appendingPathComponent("core/Cargo.toml").path) { return url.path }
            if url.path == "/" { break }
        }
        return nil
    }

    static var krakenCandidates: [String] {
        var c: [String] = []
        #if DEBUG
        if let e = env["KRAKEN_APP_CLI"], !e.isEmpty { return [e] }
        #endif
        if let r = Bundle.main.resourceURL?.appendingPathComponent("kraken").path { c.append(r) }
        if let root = projectRoot { c.append(root + "/core/target/release/kraken") }
        #if DEBUG
        c.append(NSHomeDirectory() + "/Desktop/kraken/core/target/release/kraken")
        #endif
        c.append("/opt/homebrew/bin/kraken")
        c.append("/usr/local/bin/kraken")
        c.append(NSHomeDirectory() + "/.cargo/bin/kraken")
        return c
    }

    static var kraken: String? { krakenCandidates.first(where: isExecutable) }

    #if DEBUG
    static var cliArgs: [String] { envWords("KRAKEN_APP_CLI_ARGS") }
    static var diskArgs: [String] { envWords("KRAKEN_APP_DISK_ARGS") }
    static var setupArgs: [String] { envWords("KRAKEN_APP_SETUP_ARGS") }
    #else
    static var cliArgs: [String] { [] }
    static var diskArgs: [String] { [] }
    static var setupArgs: [String] { [] }
    #endif

    static func envWords(_ key: String) -> [String] {
        let v = env[key] ?? ""
        let sep: (Character) -> Bool = v.contains("|") ? { $0 == "|" } : { $0 == " " || $0 == "\n" }
        return v.split(whereSeparator: sep).map(String.init)
    }

    static func isExecutable(_ p: String) -> Bool {
        var isDir: ObjCBool = false
        return FileManager.default.fileExists(atPath: p, isDirectory: &isDir) && !isDir.boolValue
            && FileManager.default.isExecutableFile(atPath: p)
    }

    static func tildify(_ p: String) -> String {
        let home = NSHomeDirectory()
        return p.hasPrefix(home + "/") ? "~" + p.dropFirst(home.count) : p
    }

    static func expand(_ p: String) -> String {
        (p.trimmingCharacters(in: .whitespaces) as NSString).expandingTildeInPath
    }

    static func isDirectory(_ p: String) -> Bool {
        var isDir: ObjCBool = false
        return FileManager.default.fileExists(atPath: p, isDirectory: &isDir) && isDir.boolValue
    }

    /// A folder that already holds a Kraken store (setup reuses it; nothing is erased).
    static func looksLikeStore(_ p: String) -> Bool {
        let fm = FileManager.default
        return isDirectory(p) && (fm.fileExists(atPath: p + "/segments") || fm.fileExists(atPath: p + "/kraken.redb"))
    }
}

/// `kraken disk estimate-jpeg-xl --json`.
struct JxlEstimate {
    var jpegFiles: Int
    var convertedFiles: Int
    /// What the photos stored as JPEG XL save now = what turning the option off costs.
    var convertedSavedBytes: Double
    var pendingFiles: Int
    var pendingBytes: Double
    var sampledFiles: Int
    /// What converting the pending photos would free (measured on the sample).
    var estSavingBytes: Double
}

// MARK: - Formatting

enum Fmt {
    /// Decimal units like Finder: "512 GB", "1.2 GB", "980 MB".
    static func short(_ b: Double) -> String {
        let units = ["bytes", "KB", "MB", "GB", "TB", "PB"]
        var v = b, i = 0
        while v >= 1000, i < units.count - 1 { v /= 1000; i += 1 }
        if i == 0 { return String(format: "%.0f %@", v, units[i]) }
        return v < 10 ? String(format: "%.1f %@", v, units[i]) : String(format: "%.0f %@", v, units[i])
    }

    /// Two significant decimals for the statistics panel: "512.34 GB".
    static func bytes(_ b: Double) -> String {
        let units = ["bytes", "KB", "MB", "GB", "TB", "PB"]
        var v = b, i = 0
        while v >= 1000, i < units.count - 1 { v /= 1000; i += 1 }
        return i == 0 ? String(format: "%.0f %@", v, units[i]) : String(format: "%.2f %@", v, units[i])
    }

    static func ratio(_ x: Double) -> String { x > 0 ? String(format: "%.2f×", x) : "—" }

    static func count(_ n: Int) -> String {
        let f = NumberFormatter()
        f.numberStyle = .decimal
        return f.string(from: NSNumber(value: n)) ?? String(n)
    }

    static func clip(_ s: String, _ n: Int) -> String {
        let one = s.replacingOccurrences(of: "\n", with: " ")
        return one.count <= n ? one : String(one.prefix(n - 1)) + "…"
    }

    nonisolated static func parseISO8601(_ s: String) -> Date? {
        let a = ISO8601DateFormatter()
        a.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        if let d = a.date(from: s) { return d }
        a.formatOptions = [.withInternetDateTime]
        return a.date(from: s)
    }

    /// "Today at 7:12 AM", "Yesterday at 23:05", "12 Sep 2026 at 9:00".
    static func when(_ d: Date) -> String {
        let f = DateFormatter()
        f.dateStyle = .medium
        f.timeStyle = .short
        f.doesRelativeDateFormatting = true
        return f.string(from: d)
    }
}
