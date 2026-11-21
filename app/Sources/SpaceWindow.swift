// SpaceWindow.swift — Free Up Space: finds what on this Mac would shrink on Kraken Disk and moves
// what the user ticks. Scan: `kraken scan --json` (size on the SSD, estimated compression and
// saving, whether moving it is safe and why). Move: `kraken move --json` — each item is copied to
// the disk, compared byte by byte, removed here and replaced by a symbolic link, so programs,
// scripts and the Finder keep finding it at the same place. Stop is SIGINT: the move ends at a
// safe point and moving the item again continues it.

import AppKit

struct SpaceItem {
    var path: String
    var kind: String          // app | folder | file
    var bytes: Double         // logical
    var onSSD: Double
    var files: Int
    var ratio: Double
    var saving: Double
    var verdict: String       // recommended | caution | cache | no-gain | not-movable | moved | failed
    var reason: String
    var checked = false
    var result = ""           // after a move: what happened, or why it did not move
    var forceable = false     // not moved, but "Move Anyway" (kraken move --force) would move it
    var needsAdmin: [String] = []  // folders of another user inside (an administrator can hand them over)
    var destination = ""      // where it went on the disk

    init?(_ j: Any?) {
        guard let d = j as? [String: Any], let p = d["path"] as? String else { return nil }
        func num(_ k: String) -> Double { (d[k] as? NSNumber)?.doubleValue ?? 0 }
        path = p
        kind = d["kind"] as? String ?? "folder"
        bytes = num("bytes")
        onSSD = num("on_ssd")
        files = Int(num("files"))
        ratio = num("ratio")
        saving = num("saving")
        verdict = d["verdict"] as? String ?? "no-gain"
        reason = d["reason"] as? String ?? ""
    }

    var movable: Bool { verdict == "recommended" || verdict == "caution" }
    var name: String { (path as NSString).lastPathComponent }
    var location: String { SpaceItem.tilde((path as NSString).deletingLastPathComponent) }

    static func tilde(_ p: String) -> String {
        let h = NSHomeDirectory()
        return p == h ? "~" : p.hasPrefix(h + "/") ? "~" + p.dropFirst(h.count) : p
    }
}

@MainActor
final class SpaceWindow: NSObject, NSWindowDelegate, NSTableViewDataSource, NSTableViewDelegate {
    private static var current: SpaceWindow?

    static func show() {
        if current == nil { current = SpaceWindow() }
        current?.present()
    }

    /// Test hooks: start a scan; tick the movable items whose path contains `needle`.
    static func testScan() { show(); current?.startScan() }
    static func testCheck(_ needle: String) { current?.testCheck(needle) }

    private let win: NSWindow
    private let table = NSTableView()
    private let headline = NSTextField(labelWithString: "Find what on this Mac takes less space on Kraken Disk")
    private let statusLabel = NSTextField(labelWithString: "")
    private let summaryLabel = NSTextField(labelWithString: "")
    private let bar = NSProgressIndicator()
    private let filter = NSSegmentedControl(labels: ["Movable", "All"], trackingMode: .selectOne, target: nil, action: nil)
    /// What to scan: this Mac (its usual places), or the root of another mounted volume.
    private let volumePopup = NSPopUpButton(frame: .zero, pullsDown: false)
    private var volumes: [SpaceVolume] = []
    /// The volume the current results come from (nil: this Mac). Moves use its link rule.
    private var scannedVolume: SpaceVolume?
    private let scanButton = NSButton(title: "Scan This Mac", target: nil, action: nil)
    private let recommendButton = NSButton(title: "Select Recommended", target: nil, action: nil)
    private let finderButton = NSButton(title: "Show in Finder", target: nil, action: nil)
    private let moveButton = NSButton(title: "Move to Kraken Disk", target: nil, action: nil)

    private var items: [SpaceItem] = []
    private var rows: [Int] = []              // indices into `items`, filtered and sorted
    private var sortKey = "saving"
    private var ascending = false
    private var scan: Command?
    private var move: Command?
    private var scanned = false
    // move progress
    private var moveTotal: Double = 0
    private var moveDoneBefore: Double = 0    // bytes of the finished items of this run
    private var movingPath: String?
    private var freeBefore: Double = 0
    private var lastReload = Date.distantPast

    private override init() {
        win = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1080, height: 640), styleMask: [.titled, .closable, .resizable, .miniaturizable], backing: .buffered, defer: false)
        super.init()
        win.title = "Free Up Space"
        win.minSize = NSSize(width: 860, height: 440)
        win.isReleasedWhenClosed = false
        win.delegate = self
        build()
    }

    private func build() {
        headline.font = .systemFont(ofSize: 13, weight: .semibold)
        statusLabel.textColor = .secondaryLabelColor
        statusLabel.lineBreakMode = .byTruncatingMiddle
        statusLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        summaryLabel.lineBreakMode = .byTruncatingTail
        summaryLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        bar.style = .bar
        bar.isIndeterminate = false
        bar.minValue = 0
        bar.maxValue = 1
        bar.isHidden = true
        bar.widthAnchor.constraint(equalToConstant: 220).isActive = true
        filter.selectedSegment = 0
        filter.target = self; filter.action = #selector(refilter)
        volumePopup.target = self; volumePopup.action = #selector(volumeChanged)
        reloadVolumes()
        for n in [NSWorkspace.didMountNotification, NSWorkspace.didUnmountNotification, NSWorkspace.didRenameVolumeNotification] {
            NSWorkspace.shared.notificationCenter.addObserver(self, selector: #selector(volumesChanged), name: n, object: nil)
        }
        scanButton.target = self; scanButton.action = #selector(scanOrStop)
        scanButton.keyEquivalent = "\r"
        recommendButton.target = self; recommendButton.action = #selector(selectRecommended)
        finderButton.target = self; finderButton.action = #selector(showInFinder)
        moveButton.target = self; moveButton.action = #selector(moveOrStop)

        let columns: [(String, String, CGFloat, CGFloat)] = [
            ("check", "", 24, 24), ("name", "Name", 210, 120), ("location", "Location", 170, 80),
            ("ssd", "On SSD", 66, 50), ("ratio", "Ratio", 52, 44), ("saving", "Saves", 66, 50), ("note", "", 330, 120),
        ]
        for (id, title, w, minW) in columns {
            let c = NSTableColumn(identifier: NSUserInterfaceItemIdentifier(id))
            c.title = title
            c.width = w
            c.minWidth = minW
            if id == "check" { c.maxWidth = 24 }
            if ["name", "ssd", "ratio", "saving"].contains(id) {
                c.sortDescriptorPrototype = NSSortDescriptor(key: id, ascending: id == "name")
            }
            if id == "note" { c.title = "Estimate from a sample · why" }
            table.addTableColumn(c)
        }
        table.dataSource = self
        table.delegate = self
        table.rowHeight = 24
        table.columnAutoresizingStyle = .lastColumnOnlyAutoresizingStyle
        table.usesAlternatingRowBackgroundColors = true
        table.allowsMultipleSelection = true
        table.target = self
        table.doubleAction = #selector(showInFinder)
        let scroll = NSScrollView()
        scroll.documentView = table
        scroll.hasVerticalScroller = true
        scroll.borderType = .bezelBorder
        scroll.setContentHuggingPriority(.defaultLow, for: .vertical)

        let top = NSStackView(views: [headline, NSView(), volumePopup, filter, scanButton])
        top.spacing = 8
        let progress = NSStackView(views: [bar, statusLabel])
        progress.spacing = 8
        let bottom = NSStackView(views: [recommendButton, summaryLabel, NSView(), finderButton, moveButton])
        bottom.spacing = 8
        let root = NSStackView(views: [top, progress, scroll, bottom])
        root.orientation = .vertical
        root.alignment = .leading
        root.spacing = 8
        root.edgeInsets = NSEdgeInsets(top: 12, left: 14, bottom: 12, right: 14)
        for v in [top, progress, scroll, bottom] { v.widthAnchor.constraint(equalTo: root.widthAnchor, constant: -28).isActive = true }
        win.contentView = root
        statusLabel.stringValue = "Press Scan This Mac: it reads a sample of every large folder and program (about a minute) and changes nothing."
        updateControls()
    }

    private func present() {
        if !win.isVisible { win.center() }
        win.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        guard move?.isRunning == true else { return true }
        Alerts.info("Moving is in progress", "Press Stop and wait for the current part to finish before closing the window.")
        return false
    }

    func windowWillClose(_ notification: Notification) {
        scan?.cancel()
    }

    // MARK: scan

    @objc private func scanOrStop() {
        if scan?.isRunning == true { scan?.cancel(); return }
        startScan()
    }

    func startScan() {
        guard move?.isRunning != true else { return }
        guard let cli = Paths.kraken else { statusLabel.stringValue = "The kraken tool was not found."; return }
        items = []
        rebuildRows()
        bar.isHidden = false
        bar.isIndeterminate = false
        bar.doubleValue = 0
        statusLabel.stringValue = "Listing folders…"
        scannedVolume = selectedVolume
        // Another drive: every item of its root, not only the large ones.
        let rootArgs = scannedVolume.map { ["--root", $0.path, "--min-mb", "1"] } ?? []
        let activity = ProcessInfo.processInfo.beginActivity(options: [.userInitiated], reason: "Scanning for space to free")
        scan = runCLI(cli, Paths.cliArgs + ["scan", "--json"] + rootArgs, timeout: 3600, qos: .userInitiated, onLine: { [weak self] line in
            self?.scanEvent(line)
        }) { [weak self] r in
            ProcessInfo.processInfo.endActivity(activity)
            guard let self else { return }
            self.bar.isHidden = true
            if !r.ok {
                self.statusLabel.stringValue = r.cancelled ? "Scan stopped — \(self.items.count) items so far." : "Scan failed: " + Fmt.clip(r.failureReason ?? "", 300)
            }
            self.scanned = true
            self.rebuildRows()
            self.updateControls()
        }
        updateControls()
    }

    private func scanEvent(_ line: String) {
        guard let data = line.data(using: .utf8), let j = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let ev = j["event"] as? String else { return }
        switch ev {
        case "progress":
            let done = (j["done"] as? NSNumber)?.doubleValue ?? 0, total = max(1, (j["total"] as? NSNumber)?.doubleValue ?? 1)
            bar.doubleValue = done / total
            statusLabel.stringValue = "Scanned \(Int(done)) of \(Int(total)): \(SpaceItem.tilde(j["path"] as? String ?? ""))"
        case "item":
            if let it = SpaceItem(j["item"]) {
                items.append(it)
            }
            if Date().timeIntervalSince(lastReload) > 0.5 { lastReload = Date(); rebuildRows() }
        case "done":
            let movable = items.filter(\.movable)
            let recommended = items.filter { $0.verdict == "recommended" }.reduce(0) { $0 + $1.saving }
            var s = "\(items.count) \(scannedVolume == nil ? "large items" : "items"), \(movable.count) can move · the recommended ones would free about \(Fmt.short(recommended)) · scanned in \((j["secs"] as? NSNumber)?.intValue ?? 0) s"
            let denied = (j["unreadable"] as? [String] ?? []).map { SpaceItem.tilde($0) }
            if !denied.isEmpty {
                s += " · not allowed to read \(denied.joined(separator: ", ")) (System Settings ▸ Privacy & Security ▸ Files and Folders ▸ Kraken)"
            }
            statusLabel.stringValue = s
        default: break
        }
    }

    // MARK: move

    @objc private func moveOrStop() {
        if let m = move, m.isRunning {
            m.interrupt()
            moveButton.isEnabled = false
            statusLabel.stringValue = "Stopping… the part being copied is discarded and stays where it was; moved parts stay linked."
            return
        }
        let chosen = items.indices.filter { items[$0].checked && items[$0].movable }
        guard !chosen.isEmpty else { return }
        let bytes = chosen.reduce(0.0) { $0 + items[$1].onSSD }
        let saving = chosen.reduce(0.0) { $0 + items[$1].saving }
        var msg: String
        if let v = scannedVolume, !v.linksBack {
            msg = "\(Fmt.short(bytes)) on “\(v.name)”, about \(Fmt.short(bytes - saving)) on Kraken Disk.\n\n"
                + "Each item is copied to Kraken Disk (folder Volumes/\(v.name)), checked byte by byte and then deleted from “\(v.name)”. No link is left on that drive — it may be used on another Mac, where a link into this Mac's disk would lead nowhere. Afterwards the items are only on Kraken Disk."
        } else {
            msg = "\(Fmt.short(bytes)) \(scannedVolume.map { "on “\($0.name)”" } ?? "on this Mac"); about \(Fmt.short(saving)) would be freed.\n\n"
                + "Each item is copied to Kraken Disk, checked byte by byte, removed here and replaced by a link, so programs keep finding it at the same place. Quit the programs that use these items first; an item in use is skipped."
        }
        let cautions = chosen.filter { items[$0].verdict == "caution" }
        if !cautions.isEmpty {
            msg += "\n\nWith care:\n" + cautions.prefix(8).map { "• \(items[$0].name) — \(items[$0].reason)" }.joined(separator: "\n")
            if cautions.count > 8 { msg += "\n• …and \(cautions.count - 8) more" }
        }
        let title = chosen.count == 1 ? "Move “\(items[chosen[0]].name)” to Kraken Disk?" : "Move \(chosen.count) items to Kraken Disk?"
        guard Alerts.confirm(title: title, message: msg, actionTitle: "Move", destructive: false) else { return }
        startMove(chosen)
    }

    private func startMove(_ chosen: [Int], force: Bool = false) {
        guard let cli = Paths.kraken else { return }
        moveTotal = chosen.reduce(0.0) { $0 + items[$1].bytes }
        moveDoneBefore = 0
        freeBefore = SpaceWindow.freeBytes()
        bar.isHidden = false
        bar.doubleValue = 0
        statusLabel.stringValue = "Starting…"
        let paths = chosen.map { items[$0].path }
        // No idle sleep while moving (closing the lid still sleeps; the move then resumes on wake).
        let activity = ProcessInfo.processInfo.beginActivity(options: [.userInitiated, .idleSystemSleepDisabled], reason: "Moving items to Kraken Disk")
        let noLink = scannedVolume.map { !$0.linksBack } ?? false
        move = runCLI(cli, Paths.cliArgs + ["move", "--json"] + (force ? ["--force"] : []) + (noLink ? ["--no-link"] : []) + paths, timeout: 0, qos: .userInitiated, onLine: { [weak self] line in
            self?.moveEvent(line)
        }) { [weak self] r in
            ProcessInfo.processInfo.endActivity(activity)
            self?.moveFinished(r, paths: paths)
        }
        updateControls()
    }

    private func index(_ path: String?) -> Int? { path.flatMap { p in items.firstIndex { $0.path == p } } }

    private func moveEvent(_ line: String) {
        guard let data = line.data(using: .utf8), let j = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let ev = j["event"] as? String else { return }
        let i = index(j["path"] as? String)
        let moved = (j["moved"] as? NSNumber)?.doubleValue ?? 0
        switch ev {
        case "start":
            movingPath = j["path"] as? String
            if let i {
                items[i].result = ""
                statusLabel.stringValue = "Moving \(items[i].name)…"
                reloadKeepingSelection()
            }
        case "copying":
            if let i {
                let unit = j["unit"] as? String ?? ""
                let size = (j["bytes"] as? NSNumber)?.doubleValue ?? 0
                statusLabel.stringValue = "Moving \(items[i].name): copying \(unit.isEmpty ? items[i].name : unit) (\(Fmt.short(size)))…"
            }
            bar.doubleValue = min(1, (moveDoneBefore + moved) / max(1, moveTotal))
        case "unit":
            bar.doubleValue = min(1, (moveDoneBefore + moved) / max(1, moveTotal))
        case "done":
            if let i {
                moveDoneBefore += items[i].bytes
                items[i].verdict = "moved"
                items[i].checked = false
                items[i].forceable = false
                let linked = (j["linked"] as? Bool) ?? true
                items[i].result = "Moved — \(Fmt.count((j["files"] as? NSNumber)?.intValue ?? 0)) files verified; " + (linked ? "a link is left here" : "now only on Kraken Disk (no link left on the drive)")
                // Forced: what could not be removed stayed, its folders hold links to the rest.
                let left = j["left"] as? [String] ?? []
                if let first = left.first {
                    items[i].result += " · left in place (another user's): " + (left.count == 1 ? first : "\(left.count) items, e.g. \(first)")
                }
                items[i].destination = j["dst"] as? String ?? ""
            }
            bar.doubleValue = min(1, moveDoneBefore / max(1, moveTotal))
            reloadKeepingSelection()
        case "error":
            if let i {
                moveDoneBefore += items[i].bytes
                let e = j["error"] as? String ?? "failed"
                let forceable = (j["forceable"] as? Bool) ?? false
                // Stopped or refused before anything moved: still selectable.
                items[i].result = e
                items[i].forceable = forceable
                items[i].needsAdmin = j["needs_admin"] as? [String] ?? []
                if forceable || e.hasPrefix("stopped") || e.hasPrefix("in use") || e.hasPrefix("not enough free space") {
                    items[i].checked = true
                } else {
                    items[i].verdict = "failed"
                    items[i].checked = false
                }
            }
            reloadKeepingSelection()
        default: break
        }
    }

    private func moveFinished(_ r: CommandResult, paths: [String]) {
        bar.isHidden = true
        movingPath = nil
        let moved = paths.compactMap { index($0) }.filter { items[$0].verdict == "moved" }
        let notMoved = paths.compactMap { index($0) }.filter { items[$0].verdict != "moved" }
        let freed = SpaceWindow.freeBytes() - freeBefore
        var s = "Moved \(moved.count) of \(paths.count)"
        if freed > 0 { s += " · free space on this Mac: \(Fmt.short(freeBefore)) → \(Fmt.short(SpaceWindow.freeBytes())) (the disk keeps compressing for a few seconds more)" }
        if r.cancelled { s += " · stopped: moving an item again continues where it stopped" }
        statusLabel.stringValue = s
        NSLog("Kraken move: %d of %d moved, exit %d%@", moved.count, paths.count, r.exitCode, r.cancelled ? " (stopped)" : "")
        if !notMoved.isEmpty, !r.cancelled {
            let detail = notMoved.map { "\(items[$0].name): \(items[$0].result.isEmpty ? (r.failureReason ?? "not moved") : items[$0].result)" }.joined(separator: "\n")
            // Refused for reasons "Move Anyway" overcomes (in use, another user's or locked items
            // inside): offer it for those; the others are listed as staying.
            let forceable = notMoved.filter { items[$0].forceable }
            if !forceable.isEmpty {
                var msg = "\(detail)\n\nMove anyway? Every file is still copied and checked byte by byte and a link is left in its place."
                if forceable.contains(where: { items[$0].result.hasPrefix("in use") }) {
                    msg += "\n\n• In use: a program that has a file open keeps using its old copy until it reopens it; what it writes into that copy now is lost. Programs that only read (indexing, Siri, Spotlight) are not affected."
                }
                let adminPaths = forceable.flatMap { items[$0].needsAdmin }
                if !adminPaths.isEmpty {
                    msg += "\n\n• \(adminPaths.count == 1 ? "1 folder" : "\(adminPaths.count) folders") inside belong to another user (made with administrator rights, e.g. by a tool run with sudo). macOS will ask for your password to make \(adminPaths.count == 1 ? "it" : "them") yours; then everything moves. Without it \(adminPaths.count == 1 ? "it stays" : "they stay") where \(adminPaths.count == 1 ? "it is" : "they are"), and the rest moves."
                } else if forceable.contains(where: { items[$0].result.contains("locked by the system") }) {
                    msg += "\n\n• Items locked by the system stay where they are; everything around them moves, and their folders keep links to what moved."
                }
                if forceable.contains(where: { items[$0].result.contains("locked item") }) {
                    msg += "\n\n• Locked items are unlocked here once copied; the copies on Kraken Disk stay locked."
                }
                let others = notMoved.count - forceable.count
                if others > 0 { msg += "\n\n\(others) other item(s) cannot be moved this way and stay where they are." }
                let title = forceable.count == notMoved.count ? "\(notMoved.count) of \(paths.count) not moved" : "\(notMoved.count) of \(paths.count) not moved — \(forceable.count) can be moved anyway"
                if Alerts.confirm(title: title, message: msg, actionTitle: "Move Anyway", destructive: true) {
                    if !adminPaths.isEmpty {
                        let r = SpaceWindow.takeOwnership(adminPaths)
                        NSLog("Kraken move: take over %d folder(s): ok %d cancelled %d %@", adminPaths.count, r.ok ? 1 : 0, r.cancelled ? 1 : 0, r.message ?? "")
                        if !r.ok {
                            let why = r.cancelled ? "Without the administrator's permission" : "The folders could not be taken over (\(r.message ?? "unknown error")), so"
                            guard Alerts.confirm(title: "Move the rest?", message: "\(why) the \(adminPaths.count == 1 ? "folder" : "folders") of another user stay where they are. Everything around them moves, and their folders keep links to what moved.", actionTitle: "Move the Rest", destructive: false) else {
                                Disk.shared.refresh()
                                reloadKeepingSelection()
                                updateControls()
                                return
                            }
                        }
                    }
                    Disk.shared.refresh()
                    startMove(forceable, force: true)
                    return
                }
            } else {
                Alerts.error("\(notMoved.count) of \(paths.count) not moved", "These items stay where they were. If one stopped partway, its moved parts are already on Kraken Disk behind links, and moving it again finishes it.", detail: detail)
            }
        }
        Disk.shared.refresh()
        reloadKeepingSelection()
        updateControls()
    }

    /// The AppleScript that makes `user` the owner of `paths` (recursively, symlinks not
    /// followed: `chown -RP`), with macOS's own authorization prompt when `admin`. Every path is
    /// passed through `quoted form of` a properly escaped literal.
    static func ownershipScript(user: String, paths: [String], admin: Bool) -> String {
        func lit(_ s: String) -> String {
            "\"" + s.replacingOccurrences(of: "\\", with: "\\\\").replacingOccurrences(of: "\"", with: "\\\"") + "\""
        }
        let args = ([user] + paths).map { "quoted form of " + lit($0) }.joined(separator: " & \" \" & ")
        var src = "do shell script \"/usr/sbin/chown -RP \" & " + args
        if admin {
            let what = paths.count == 1 ? "a folder that belongs" : "\(paths.count) folders that belong"
            src += " with prompt " + lit("Kraken needs your permission to make \(what) to another user yours, so that it can move them to Kraken Disk.") + " with administrator privileges"
        }
        return src
    }

    /// Where folders are set aside for the administrator's `chown` (see `takeOwnership`); a
    /// "<name>.orig" file next to each holds its original path until it is back.
    static var stagingDir: String { NSHomeDirectory() + "/Library/Application Support/Kraken/staging" }

    /// Folders macOS's privacy protection keeps every process out of unless the user allowed it —
    /// root included: the administrator's command runs as the system's authorization helper,
    /// which has no such permission ("Operation not permitted"), while Kraken has. Tests:
    /// KRAKEN_APP_PROTECTED_DIRS (colon-separated).
    static var protectedDirs: [String] {
        if let e = ProcessInfo.processInfo.environment["KRAKEN_APP_PROTECTED_DIRS"], !e.isEmpty {
            return e.split(separator: ":").map { String($0) + "/" }
        }
        return ["Desktop", "Documents", "Downloads"].map { NSHomeDirectory() + "/" + $0 + "/" }
    }

    /// Puts back what an interrupted take-over left in `stagingDir`; returns what could not be.
    @discardableResult
    static func restoreStaged() -> [String] {
        let fm = FileManager.default
        guard let entries = try? fm.contentsOfDirectory(atPath: stagingDir) else { return [] }
        var failed: [String] = []
        for e in entries where e.hasSuffix(".orig") {
            let marker = stagingDir + "/" + e
            let tmp = String(marker.dropLast(".orig".count))
            guard let orig = try? String(contentsOfFile: marker, encoding: .utf8), !orig.isEmpty else { continue }
            var st = stat()
            if lstat(tmp, &st) == 0 {
                if lstat(orig, &st) == 0 || Darwin.rename(tmp, orig) != 0 {
                    failed.append("\(tmp) → \(orig)")
                    continue
                }
                NSLog("Kraken: put back %@ (set aside by an interrupted take-over)", orig)
            }
            try? fm.removeItem(atPath: marker)
        }
        return failed
    }

    /// `chown -RP <you>` of `paths` as root, after macOS asks for an administrator's password
    /// (or Touch ID). Only these folders, only their owner changes; the move itself then runs as
    /// you, as always. A folder inside ~/Desktop, ~/Documents or ~/Downloads is out of reach of
    /// that root command (privacy protection), so the folder holding it (the user's) is first set
    /// aside by a rename into `stagingDir` (same volume: nothing is copied), taken over there and
    /// renamed back — also when the password is not given or the command fails.
    static func takeOwnership(_ paths: [String], admin: Bool = true) -> (ok: Bool, cancelled: Bool, message: String?) {
        restoreStaged()
        let protected = protectedDirs
        var parents = Set(paths.filter { p in protected.contains { p.hasPrefix($0) } }.map { ($0 as NSString).deletingLastPathComponent })
        parents = parents.filter { p in !parents.contains { q in q != p && p.hasPrefix(q + "/") } }
        var staged: [(orig: String, tmp: String)] = []
        func putBack() -> [String] {
            var failed: [String] = []
            for s in staged.reversed() {
                if Darwin.rename(s.tmp, s.orig) == 0 {
                    try? FileManager.default.removeItem(atPath: s.tmp + ".orig")
                } else {
                    failed.append("\(s.tmp) → \(s.orig): \(String(cString: strerror(errno)))")
                }
            }
            staged = []
            return failed
        }
        if !parents.isEmpty {
            do {
                try FileManager.default.createDirectory(atPath: stagingDir, withIntermediateDirectories: true)
            } catch {
                return (false, false, "could not create \(stagingDir): \(error.localizedDescription)")
            }
            let id = UUID().uuidString
            for (i, p) in parents.sorted().enumerated() {
                let tmp = stagingDir + "/\(id)-\(i)"
                do { try p.write(toFile: tmp + ".orig", atomically: true, encoding: .utf8) } catch {
                    let f = putBack()
                    return (false, false, "could not write \(tmp).orig: \(error.localizedDescription)" + (f.isEmpty ? "" : "; NOT PUT BACK: " + f.joined(separator: "; ")))
                }
                if Darwin.rename(p, tmp) != 0 {
                    let why = String(cString: strerror(errno))
                    try? FileManager.default.removeItem(atPath: tmp + ".orig")
                    let f = putBack()
                    return (false, false, "could not set \(p) aside: \(why)" + (f.isEmpty ? "" : "; NOT PUT BACK: " + f.joined(separator: "; ")))
                }
                staged.append((p, tmp))
            }
        }
        let mapped = paths.map { p -> String in
            for s in staged where p.hasPrefix(s.orig + "/") { return s.tmp + p.dropFirst(s.orig.count) }
            return p
        }
        var err: NSDictionary?
        let script = NSAppleScript(source: ownershipScript(user: NSUserName(), paths: mapped, admin: admin))
        let ok = script?.executeAndReturnError(&err) != nil
        let failed = putBack()
        if !failed.isEmpty {
            // Never silent: the folders are intact, only in the wrong place (put back at the
            // next launch or take-over, or by hand).
            return (false, false, "the folders could not be put back in place (Kraken retries at its next start): " + failed.joined(separator: "; "))
        }
        if ok { return (true, false, nil) }
        let code = (err?[NSAppleScript.errorNumber] as? NSNumber)?.intValue ?? 0
        return (false, code == -128, err?[NSAppleScript.errorMessage] as? String)
    }

    static func freeBytes() -> Double {
        let v = try? URL(fileURLWithPath: NSHomeDirectory()).resourceValues(forKeys: [.volumeAvailableCapacityKey])
        return Double(v?.volumeAvailableCapacity ?? 0)
    }

    // MARK: selection

    @objc private func selectRecommended() {
        let anyUnchecked = items.contains { $0.verdict == "recommended" && !$0.checked }
        for i in items.indices where items[i].verdict == "recommended" { items[i].checked = anyUnchecked }
        reloadKeepingSelection()
    }

    @objc private func toggle(_ sender: NSButton) {
        let row = sender.tag
        guard row >= 0, row < rows.count else { return }
        items[rows[row]].checked = sender.state == .on
        updateControls()
    }

    func testCheck(_ needle: String) {
        for i in items.indices where items[i].movable && items[i].path.localizedCaseInsensitiveContains(needle) { items[i].checked = true }
        reloadKeepingSelection()
    }

    @objc private func showInFinder() {
        let sel = table.selectedRowIndexes.isEmpty ? IndexSet(integer: table.clickedRow) : table.selectedRowIndexes
        let urls = sel.filter { $0 >= 0 && $0 < rows.count }.map { URL(fileURLWithPath: items[rows[$0]].path) }
        if !urls.isEmpty { NSWorkspace.shared.activateFileViewerSelecting(urls) }
    }

    @objc private func refilter() { rebuildRows() }

    private func rebuildRows() {
        let all = filter.selectedSegment == 1
        rows = items.indices.filter { all || items[$0].movable || items[$0].verdict == "moved" || items[$0].verdict == "failed" }
        rows.sort { a, b in
            let x = items[a], y = items[b]
            let lt: Bool
            switch sortKey {
            case "name": lt = x.name.localizedStandardCompare(y.name) == .orderedAscending
            case "ssd": lt = x.onSSD < y.onSSD
            case "ratio": lt = x.ratio < y.ratio
            default: lt = x.saving < y.saving
            }
            return ascending ? lt : !lt
        }
        let movable = items.filter(\.movable).count
        filter.setLabel("Movable (\(movable))", forSegment: 0)
        filter.setLabel("All (\(items.count))", forSegment: 1)
        table.reloadData()
        updateControls()
    }

    private func reloadKeepingSelection() {
        let sel = table.selectedRowIndexes
        table.reloadData()
        table.selectRowIndexes(sel, byExtendingSelection: false)
        updateControls()
    }

    // MARK: volumes

    private var selectedVolume: SpaceVolume? {
        let i = volumePopup.indexOfSelectedItem
        return i > 0 && i - 1 < volumes.count ? volumes[i - 1] : nil
    }

    @objc private func volumesChanged() {
        reloadVolumes()
    }

    /// "This Mac" and every other mounted volume one could free space on (local, writable, not
    /// hidden, not the system volumes, not Kraken Disk itself); keeps the current choice.
    private func reloadVolumes() {
        let keep = selectedVolume?.path
        volumes = SpaceVolume.mounted(excluding: Disk.shared.status?.mountpoint)
        volumePopup.removeAllItems()
        volumePopup.addItem(withTitle: "Scan: This Mac")
        for v in volumes {
            volumePopup.addItem(withTitle: "Scan: \(v.name)")
        }
        if let keep, let i = volumes.firstIndex(where: { $0.path == keep }) {
            volumePopup.selectItem(at: i + 1)
        } else {
            volumePopup.selectItem(at: 0)
        }
        volumePopup.isHidden = volumes.isEmpty
    }

    @objc private func volumeChanged() {
        guard scan?.isRunning != true, move?.isRunning != true else { return }
        // The results belong to the previous choice.
        items = []
        scanned = false
        scannedVolume = nil
        rebuildRows()
        headline.stringValue = selectedVolume.map { "Find what on “\($0.name)” takes less space on Kraken Disk" } ?? "Find what on this Mac takes less space on Kraken Disk"
        statusLabel.stringValue = selectedVolume.map { $0.linksBack ? "Items moved from “\($0.name)” leave a link in their place." : "“\($0.name)” is an external drive: moved items are deleted from it and leave no link." } ?? ""
        updateControls()
    }

    private func updateControls() {
        let scanning = scan?.isRunning == true, moving = move?.isRunning == true
        volumePopup.isEnabled = !scanning && !moving
        scanButton.title = scanning ? "Stop" : (scanned ? "Scan Again" : (selectedVolume == nil ? "Scan This Mac" : "Scan"))
        scanButton.isEnabled = !moving
        moveButton.title = moving ? "Stop" : "Move to Kraken Disk"
        let chosen = items.filter { $0.checked && $0.movable }
        moveButton.isEnabled = moving || (!scanning && !chosen.isEmpty && Disk.shared.phase.isSetUp)
        recommendButton.isEnabled = !moving && items.contains { $0.verdict == "recommended" }
        recommendButton.title = items.contains(where: { $0.verdict == "recommended" }) && !items.contains(where: { $0.verdict == "recommended" && !$0.checked }) ? "Select None" : "Select Recommended"
        if chosen.isEmpty {
            summaryLabel.stringValue = items.isEmpty ? "" : "Tick what to move."
        } else {
            let on = chosen.reduce(0.0) { $0 + $1.onSSD }, save = chosen.reduce(0.0) { $0 + $1.saving }
            summaryLabel.stringValue = "\(chosen.count) selected · \(Fmt.short(on)) → about \(Fmt.short(on - save)) · frees ≈ \(Fmt.short(save))"
        }
    }

    // MARK: table

    func numberOfRows(in tableView: NSTableView) -> Int { rows.count }

    func tableView(_ tableView: NSTableView, sortDescriptorsDidChange oldDescriptors: [NSSortDescriptor]) {
        guard let d = tableView.sortDescriptors.first, let k = d.key else { return }
        sortKey = k
        ascending = d.ascending
        rebuildRows()
    }

    private static func verdictStyle(_ v: String) -> (String, NSColor) {
        switch v {
        case "recommended": return ("✓", .systemGreen)
        case "caution": return ("⚠︎", .systemOrange)
        case "cache": return ("♻︎", .secondaryLabelColor)
        case "moved": return ("✓", .controlAccentColor)
        case "failed": return ("✕", .systemRed)
        default: return ("–", .tertiaryLabelColor)
        }
    }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        guard let id = tableColumn?.identifier.rawValue, row < rows.count else { return nil }
        let it = items[rows[row]]
        let dim = !it.movable && it.verdict != "moved"
        switch id {
        case "check":
            let b = NSButton(checkboxWithTitle: "", target: self, action: #selector(toggle(_:)))
            b.tag = row
            b.state = it.checked ? .on : .off
            b.isEnabled = it.movable && move?.isRunning != true
            return b
        case "name":
            let img = NSImageView(image: NSWorkspace.shared.icon(forFile: it.path))
            img.imageScaling = .scaleProportionallyUpOrDown
            img.widthAnchor.constraint(equalToConstant: 16).isActive = true
            img.heightAnchor.constraint(equalToConstant: 16).isActive = true
            let t = NSTextField(labelWithString: it.name)
            t.lineBreakMode = .byTruncatingMiddle
            t.textColor = dim ? .secondaryLabelColor : .labelColor
            t.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
            let s = NSStackView(views: [img, t])
            s.spacing = 5
            s.toolTip = it.path
            if it.path == movingPath { t.font = .systemFont(ofSize: NSFont.systemFontSize, weight: .semibold) }
            return s
        case "note":
            // Refused this time (in use, no room, stopped): still movable, shown as a warning.
            let refused = !it.result.isEmpty && it.movable
            var (mark, color) = SpaceWindow.verdictStyle(it.verdict)
            if refused { (mark, color) = ("⚠︎", .systemOrange) }
            let text = NSMutableAttributedString(string: mark + "  ", attributes: [.foregroundColor: color, .font: NSFont.systemFont(ofSize: 12, weight: .bold)])
            let line = it.result.isEmpty ? it.reason : refused ? "Not moved: " + it.result : it.result
            let lineColor: NSColor = it.verdict == "failed" ? .systemRed : refused ? .systemOrange : dim ? .secondaryLabelColor : .labelColor
            text.append(NSAttributedString(string: line, attributes: [.foregroundColor: lineColor, .font: NSFont.systemFont(ofSize: 12)]))
            let t = NSTextField(labelWithAttributedString: text)
            t.lineBreakMode = .byTruncatingTail
            t.toolTip = it.destination.isEmpty ? line : line + "\n" + SpaceItem.tilde(it.destination)
            return t
        default:
            let t = NSTextField(labelWithString: "")
            t.alignment = .right
            t.textColor = dim ? .secondaryLabelColor : .labelColor
            switch id {
            case "location": t.stringValue = it.location; t.alignment = .left; t.lineBreakMode = .byTruncatingHead; t.textColor = .secondaryLabelColor
            case "ssd": t.stringValue = Fmt.short(it.onSSD)
            case "ratio":
                t.stringValue = Fmt.ratio(it.ratio)
                t.textColor = ratioColor(it.ratio).blended(withFraction: 0.25, of: .labelColor) ?? .labelColor
            case "saving":
                t.stringValue = it.saving >= 1e8 ? Fmt.short(it.saving) : "—"
                t.font = .systemFont(ofSize: NSFont.systemFontSize, weight: it.movable && it.saving >= 1e9 ? .semibold : .regular)
            default: break
            }
            return t
        }
    }

    func tableViewSelectionDidChange(_ notification: Notification) { updateControls() }
}


/// A mounted volume Free Up Space can scan besides this Mac's usual places.
struct SpaceVolume {
    let name: String
    let path: String
    /// Internal drive: moved items leave a link, as on this Mac. External / removable: no link —
    /// the drive may be used on another Mac.
    let linksBack: Bool

    static func mounted(excluding disk: String?) -> [SpaceVolume] {
        let keys: [URLResourceKey] = [.volumeNameKey, .volumeIsInternalKey, .volumeIsReadOnlyKey, .volumeIsLocalKey,
                                      .volumeIsRootFileSystemKey, .volumeIsBrowsableKey, .volumeIsRemovableKey, .volumeIsEjectableKey]
        let urls = FileManager.default.mountedVolumeURLs(includingResourceValuesForKeys: keys, options: [.skipHiddenVolumes]) ?? []
        return urls.compactMap { u in
            guard let v = try? u.resourceValues(forKeys: Set(keys)) else { return nil }
            let path = u.path
            if v.volumeIsRootFileSystem == true || v.volumeIsReadOnly == true || v.volumeIsLocal == false || v.volumeIsBrowsable == false { return nil }
            if path == "/" || path.hasPrefix("/System/Volumes") || path.hasPrefix("/private/var/vm") { return nil }
            if let disk, path == disk || path.hasPrefix(disk + "/") { return nil }
            // Any Kraken volume (krakenfs, or the NFS fallback served from 127.0.0.1).
            var sfs = statfs()
            if statfs(path, &sfs) == 0 {
                let type = withUnsafeBytes(of: sfs.f_fstypename) { String(decoding: $0.prefix(while: { $0 != 0 }), as: UTF8.self) }
                let from = withUnsafeBytes(of: sfs.f_mntfromname) { String(decoding: $0.prefix(while: { $0 != 0 }), as: UTF8.self) }
                if type == "krakenfs" || (type == "nfs" && (from.hasPrefix("localhost:") || from.hasPrefix("127.0.0.1:"))) { return nil }
            }
            let external = v.volumeIsInternal == false || v.volumeIsRemovable == true || v.volumeIsEjectable == true
            return SpaceVolume(name: v.volumeName ?? u.lastPathComponent, path: path, linksBack: !external)
        }
    }
}
