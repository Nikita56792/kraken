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
    var verdict: String       // recommended | caution | cache | no-gain | not-movable | moved | compressed | failed
    var origVerdict: String   // verdict from scan, restored if fast-compressed then decompressed
    var reason: String
    var checked = false
    var result = ""           // after a move or fast compress/decompress: what happened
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
        origVerdict = verdict
        reason = d["reason"] as? String ?? ""
    }

    var movable: Bool { verdict == "recommended" || verdict == "caution" }
    /// Can be ticked for Move to Kraken Disk, Fast Compress (APFS), or Decompress.
    var selectable: Bool { movable || verdict == "compressed" }
    var name: String { (path as NSString).lastPathComponent }
    var location: String { SpaceItem.tilde((path as NSString).deletingLastPathComponent) }

    static func tilde(_ p: String) -> String {
        let h = NSHomeDirectory()
        return p == h ? "~" : p.hasPrefix(h + "/") ? "~" + p.dropFirst(h.count) : p
    }
}

struct OwnershipResult: Sendable {
    let ok: Bool
    let cancelled: Bool
    let message: String?
}

private struct StagedEntry: Sendable {
    let orig: String
    let tmp: String
}

private struct StageOutcome: Sendable {
    let staged: [StagedEntry]
    let mapped: [String]
    let error: String?
}

private struct FastPathResult: Sendable {
    let path: String
    let compressedFiles: Int
    let dupFiles: Int
    let decompressedFiles: Int
    let skippedFiles: Int
    let savedBytes: Double
    let errors: [String]
}

@MainActor
final class SpaceWindow: NSObject, NSWindowDelegate, NSTableViewDataSource, NSTableViewDelegate {
    private static var current: SpaceWindow?

    static func show() {
        if current == nil { current = SpaceWindow() }
        current?.present()
    }

    #if DEBUG
    /// Test hooks: start a scan; tick the movable items whose path contains `needle`.
    static func testScan() { show(); current?.startScan() }
    static func testCheck(_ needle: String) { current?.testCheck(needle) }
    #endif

    private let win: NSWindow
    private let table = NSTableView()
    private let headline = NSTextField(labelWithString: "Find what on this Mac takes less space on Kraken Disk")
    private let modeHintLabel = NSTextField(wrappingLabelWithString: "")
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
    private let decompressButton = NSButton(title: "Decompress", target: nil, action: nil)
    private let fastCompressButton = NSButton(title: "Fast Compress (APFS)", target: nil, action: nil)
    private let moveButton = NSButton(title: "Move to Kraken Disk", target: nil, action: nil)

    private enum FastOp { case compress, decompress }

    private var items: [SpaceItem] = []
    private var rows: [Int] = []              // indices into `items`, filtered and sorted
    private var sortKey = "saving"
    private var ascending = false
    private var scan: Command?
    private var move: Command?
    private var fastCmd: Command?
    private var fastOp: FastOp?
    private var fastDoneFiles = 0
    private var fastTotalFiles = 0
    private var fastCompressedFiles = 0
    private var fastDupFiles = 0
    private var fastDecompressedFiles = 0
    private var fastSkippedFiles = 0
    private var fastSavedBytes: Double = 0
    private var fastSecs: Double = 0
    private var fastErrors: [String] = []
    private var fastPathResults: [String: FastPathResult] = [:]
    private var fastSawDone = false
    private var scanned = false
    private var diskObserver: UUID?
    // move progress
    private var moveTotal: Double = 0
    private var moveDoneBefore: Double = 0    // bytes of the finished items of this run
    private var movingPath: String?
    private var freeBefore: Double = 0
    private var lastReload = Date.distantPast
    private var takingOwnership = false
    private var iconCache: [String: NSImage] = [:]

    private override init() {
        win = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1140, height: 650), styleMask: [.titled, .closable, .resizable, .miniaturizable], backing: .buffered, defer: false)
        super.init()
        win.title = "Free Up Space"
        win.minSize = NSSize(width: 920, height: 460)
        win.isReleasedWhenClosed = false
        win.delegate = self
        build()
    }

    private func build() {
        headline.font = .systemFont(ofSize: 13, weight: .semibold)
        modeHintLabel.font = .systemFont(ofSize: 11)
        modeHintLabel.textColor = .secondaryLabelColor
        modeHintLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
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
        decompressButton.target = self; decompressButton.action = #selector(decompressOrStop)
        decompressButton.toolTip = "Immediately unpack APFS-compressed files in the selected folders back to raw uncompressed APFS on your local SSD."
        fastCompressButton.target = self; fastCompressButton.action = #selector(fastCompressOrStop)
        fastCompressButton.toolTip = "Compress high-speed apps and projects in place on your local APFS SSD using macOS kernel decmpfs + clone deduplication (instant kernel decompression, zero kext, native speed)."
        moveButton.target = self; moveButton.action = #selector(moveOrStop)
        moveButton.toolTip = "Move selected folders to Kraken Disk with zstd compression + global deduplication and leave a symlink at the original location."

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
        let bottom = NSStackView(views: [recommendButton, summaryLabel, NSView(), finderButton, decompressButton, fastCompressButton, moveButton])
        bottom.spacing = 8
        let root = NSStackView(views: [top, modeHintLabel, progress, scroll, bottom])
        root.orientation = .vertical
        root.alignment = .leading
        root.spacing = 8
        root.edgeInsets = NSEdgeInsets(top: 12, left: 14, bottom: 12, right: 14)
        for v in [top, modeHintLabel, progress, scroll, bottom] { v.widthAnchor.constraint(equalTo: root.widthAnchor, constant: -28).isActive = true }
        win.contentView = root
        statusLabel.stringValue = "Press Scan This Mac: it reads a sample of every large folder and program (about a minute) and changes nothing."
        updateModeHint()
        updateControls()
    }

    private func updateModeHint() {
        let frontend = Disk.shared.status?.frontend
        if frontend == "nfs" {
            modeHintLabel.stringValue = "NFS mode (no kext): use Fast Compress (APFS) to compress high-speed apps & projects in place on your local SSD (instant kernel decompression, native speed), or Move to Kraken Disk for deduplication + zstd via symlink."
        } else if frontend == "kext" {
            modeHintLabel.stringValue = "Fast Compress (APFS) compresses folders in place on local SSD with instant kernel decompression (zero kext); Move to Kraken Disk moves folders with deduplication + zstd and leaves a symlink."
        } else {
            modeHintLabel.stringValue = "Fast Compress (APFS) compresses high-speed apps & projects in place on your local SSD (instant kernel decompression, zero kext); Move to Kraken Disk moves folders with deduplication + zstd and leaves a symlink."
        }
    }

    private func present() {
        if diskObserver == nil {
            diskObserver = Disk.shared.observe { [weak self] in
                self?.updateModeHint()
                self?.updateControls()
            }
        }
        updateModeHint()
        updateControls()
        if !win.isVisible { win.center() }
        win.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
    }

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        if move?.isRunning == true || takingOwnership {
            Alerts.info("Moving is in progress", "Press Stop and wait for the current part to finish before closing the window.")
            return false
        }
        if fastCmd?.isRunning == true {
            Alerts.info("Fast APFS operation is in progress", "Press Stop and wait for the current file to finish before closing the window.")
            return false
        }
        return true
    }

    func windowWillClose(_ notification: Notification) {
        scan?.cancel()
        Disk.shared.unobserve(diskObserver)
        diskObserver = nil
    }

    // MARK: scan

    @objc private func scanOrStop() {
        if scan?.isRunning == true { scan?.cancel(); return }
        startScan()
    }

    func startScan() {
        guard move?.isRunning != true, fastCmd?.isRunning != true, !takingOwnership else { return }
        guard let cli = Paths.kraken else { statusLabel.stringValue = "The kraken tool was not found."; return }
        items = []
        iconCache.removeAll()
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

    // MARK: fast APFS compress / decompress (zero kext)

    @objc private func fastCompressOrStop() {
        if let f = fastCmd, f.isRunning {
            if fastOp == .compress {
                f.interrupt()
                fastCompressButton.isEnabled = false
                statusLabel.stringValue = "Stopping fast compression… already compressed files stay compressed and verified."
            }
            return
        }
        guard move?.isRunning != true, !takingOwnership else { return }
        let chosen = items.indices.filter { items[$0].checked && items[$0].selectable }
        guard !chosen.isEmpty else { return }
        let bytes = chosen.reduce(0.0) { $0 + items[$1].onSSD }
        let title = chosen.count == 1
            ? "Fast Compress “\(items[chosen[0]].name)” on local APFS?"
            : "Fast Compress \(chosen.count) items on local APFS?"
        let msg = "\(Fmt.short(bytes)) selected.\n\n"
            + "Files are compressed in place on your local APFS SSD using macOS kernel compression (decmpfs) and APFS clone deduplication — no symlink is created and no kernel extension is required. Every file is read back through the kernel and verified byte for byte before replacing. Ideal for high-speed apps and projects (especially in NFS mode)."
        guard Alerts.confirm(title: title, message: msg, actionTitle: "Fast Compress", destructive: false) else { return }
        startFast(chosen, op: .compress)
    }

    @objc private func decompressOrStop() {
        if let f = fastCmd, f.isRunning {
            if fastOp == .decompress {
                f.interrupt()
                decompressButton.isEnabled = false
                statusLabel.stringValue = "Stopping decompression… already unpacked files stay uncompressed."
            }
            return
        }
        guard move?.isRunning != true, !takingOwnership else { return }
        let chosen = items.indices.filter { items[$0].checked && items[$0].selectable }
        guard !chosen.isEmpty else { return }
        let title = chosen.count == 1
            ? "Decompress “\(items[chosen[0]].name)” to raw APFS?"
            : "Decompress \(chosen.count) items to raw APFS?"
        let msg = "APFS-compressed files inside the selected \(chosen.count == 1 ? "item" : "\(chosen.count) items") will be unpacked immediately back to standard uncompressed APFS files on your local SSD."
        guard Alerts.confirm(title: title, message: msg, actionTitle: "Decompress", destructive: false) else { return }
        startFast(chosen, op: .decompress)
    }

    private func startFast(_ chosen: [Int], op: FastOp) {
        guard let cli = Paths.kraken else { return }
        for i in chosen {
            items[i].result = ""
            items[i].forceable = false
            items[i].needsAdmin = []
        }
        fastOp = op
        fastDoneFiles = 0
        fastTotalFiles = 0
        fastCompressedFiles = 0
        fastDupFiles = 0
        fastDecompressedFiles = 0
        fastSkippedFiles = 0
        fastSavedBytes = 0
        fastSecs = 0
        fastErrors = []
        fastPathResults = [:]
        fastSawDone = false
        movingPath = nil
        freeBefore = SpaceWindow.freeBytes(at: scannedVolume?.path ?? NSHomeDirectory())
        bar.isHidden = false
        bar.isIndeterminate = true
        bar.startAnimation(nil)
        bar.doubleValue = 0
        statusLabel.stringValue = op == .compress ? "Scanning files for APFS fast compression…" : "Scanning APFS-compressed files to unpack…"
        let paths = chosen.map { items[$0].path }
        let subcmd = op == .compress ? "compress" : "decompress"
        let activity = ProcessInfo.processInfo.beginActivity(
            options: [.userInitiated, .idleSystemSleepDisabled],
            reason: op == .compress ? "Fast compressing items on APFS" : "Decompressing APFS items"
        )
        fastCmd = runCLI(cli, Paths.cliArgs + ["fast", subcmd, "--json", "--"] + paths, timeout: 0, qos: .userInitiated, onLine: { [weak self] line in
            self?.fastEvent(line, op: op, chosenPaths: paths)
        }) { [weak self] r in
            ProcessInfo.processInfo.endActivity(activity)
            self?.fastFinished(r, op: op, chosenPaths: paths)
        }
        updateControls()
    }

    private static func normalizePath(_ p: String) -> String {
        p.count > 1 && p.hasSuffix("/") ? String(p.dropLast()) : p
    }

    /// Prefix-accurate match so `/Foo` never accidentally matches errors for `/Foo2`.
    private static func errorMatchesPath(_ error: String, path: String) -> Bool {
        let clean = normalizePath(path)
        return error == clean || error.hasPrefix(clean + ":") || error.hasPrefix(clean + "/")
    }

    private func fastEvent(_ line: String, op: FastOp, chosenPaths: [String]) {
        guard let data = line.data(using: .utf8),
              let j = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let ev = j["event"] as? String else { return }
        switch ev {
        case "progress":
            let done = (j["done_files"] as? NSNumber)?.intValue ?? 0
            let total = (j["total_files"] as? NSNumber)?.intValue ?? 0
            let pathDone = (j["path_done_files"] as? NSNumber)?.intValue ?? done
            let pathTotal = (j["path_total_files"] as? NSNumber)?.intValue ?? total
            let saved = (j["saved_bytes"] as? NSNumber)?.doubleValue ?? 0
            let stage = j["stage"] as? String ?? (op == .compress ? "compress" : "decompress")
            let p = j["path"] as? String ?? ""
            fastDoneFiles = done
            fastTotalFiles = total
            fastSavedBytes = saved
            let matchedIdx = chosenPaths.firstIndex {
                let c = SpaceWindow.normalizePath($0)
                return p == c || p.hasPrefix(c + "/")
            }
            let pathCount = max(1, (j["path_count"] as? NSNumber)?.intValue ?? chosenPaths.count)
            let rawIdx = (j["path_index"] as? NSNumber)?.intValue ?? matchedIdx ?? 0
            let pathIdx = min(max(0, rawIdx), pathCount - 1)
            if pathTotal > 0 || total > 0 || pathCount > 1 {
                if bar.isIndeterminate {
                    bar.stopAnimation(nil)
                    bar.isIndeterminate = false
                }
                let localFrac = pathTotal > 0 ? min(1.0, Double(pathDone) / Double(max(1, pathTotal))) : 0.0
                let overall = pathCount > 1
                    ? min(1.0, (Double(pathIdx) + localFrac) / Double(pathCount))
                    : localFrac
                bar.doubleValue = max(bar.doubleValue, overall)
            }
            let matched = matchedIdx.map { chosenPaths[$0] } ?? (pathIdx < chosenPaths.count ? chosenPaths[pathIdx] : nil)
            if matched != movingPath {
                movingPath = matched
                if Date().timeIntervalSince(lastReload) > 0.3 {
                    lastReload = Date()
                    reloadKeepingSelection()
                }
            }
            let folderPrefix = pathCount > 1 ? "item \(pathIdx + 1)/\(pathCount) · " : ""
            if op == .compress {
                let savedNote = saved > 0 ? " · saved \(Fmt.short(saved))" : ""
                statusLabel.stringValue = "Fast compressing (\(stage)): \(folderPrefix)\(Fmt.count(done)) / \(Fmt.count(total)) files\(savedNote) · \(SpaceItem.tilde(p))"
                summaryLabel.stringValue = "Compressing on APFS · \(folderPrefix)\(Fmt.count(done)) / \(Fmt.count(total)) files\(savedNote)"
            } else {
                statusLabel.stringValue = "Decompressing (\(stage)): \(folderPrefix)\(Fmt.count(done)) / \(Fmt.count(total)) files · \(SpaceItem.tilde(p))"
                summaryLabel.stringValue = "Decompressing APFS · \(folderPrefix)\(Fmt.count(done)) / \(Fmt.count(total)) files"
            }
        case "done":
            fastSawDone = true
            fastTotalFiles = (j["files"] as? NSNumber)?.intValue ?? fastTotalFiles
            fastCompressedFiles = (j["compressed_files"] as? NSNumber)?.intValue ?? 0
            fastDupFiles = (j["dup_files"] as? NSNumber)?.intValue ?? 0
            fastDecompressedFiles = (j["decompressed_files"] as? NSNumber)?.intValue ?? 0
            fastSkippedFiles = (j["skipped_files"] as? NSNumber)?.intValue ?? 0
            fastSavedBytes = (j["saved_bytes"] as? NSNumber)?.doubleValue ?? fastSavedBytes
            fastSecs = (j["secs"] as? NSNumber)?.doubleValue ?? 0
            fastErrors = j["errors"] as? [String] ?? []
            fastPathResults = [:]
            if let results = j["results"] as? [[String: Any]] {
                for r in results {
                    guard let rp = r["path"] as? String else { continue }
                    let key = SpaceWindow.normalizePath(rp)
                    fastPathResults[key] = FastPathResult(
                        path: key,
                        compressedFiles: (r["compressed_files"] as? NSNumber)?.intValue ?? 0,
                        dupFiles: (r["dup_files"] as? NSNumber)?.intValue ?? 0,
                        decompressedFiles: (r["decompressed_files"] as? NSNumber)?.intValue ?? 0,
                        skippedFiles: (r["skipped_files"] as? NSNumber)?.intValue ?? 0,
                        savedBytes: (r["saved_bytes"] as? NSNumber)?.doubleValue ?? 0,
                        errors: r["errors"] as? [String] ?? []
                    )
                }
            }
            if bar.isIndeterminate {
                bar.stopAnimation(nil)
                bar.isIndeterminate = false
            }
            bar.doubleValue = 1
        default: break
        }
    }

    private func fastFinished(_ r: CommandResult, op: FastOp, chosenPaths: [String]) {
        bar.stopAnimation(nil)
        bar.isIndeterminate = false
        bar.isHidden = true
        movingPath = nil
        fastCmd = nil
        fastOp = nil

        let freePath = scannedVolume?.path ?? NSHomeDirectory()
        let freeAfter = SpaceWindow.freeBytes(at: freePath)
        let freed = freeAfter - freeBefore
        let whereLabel = scannedVolume.map { "“\($0.name)”" } ?? "this Mac"

        if r.ok && fastSawDone {
            for p in chosenPaths {
                guard let i = index(p) else { continue }
                let key = SpaceWindow.normalizePath(p)
                let perPath = fastPathResults[key]
                let itemErrors = perPath?.errors ?? fastErrors.filter { SpaceWindow.errorMatchesPath($0, path: p) }
                if !itemErrors.isEmpty {
                    let prefix: String
                    if op == .compress {
                        let comp = perPath?.compressedFiles ?? fastCompressedFiles
                        let dup = perPath?.dupFiles ?? fastDupFiles
                        prefix = (comp > 0 || dup > 0)
                            ? "Fast compressed with \(itemErrors.count) error(s): "
                            : "Fast compress failed with \(itemErrors.count) error(s): "
                    } else {
                        prefix = "Decompressed with \(itemErrors.count) error(s): "
                    }
                    items[i].result = prefix + itemErrors[0]
                    items[i].checked = false
                } else if op == .compress {
                    let comp = perPath?.compressedFiles ?? fastCompressedFiles
                    let dup = perPath?.dupFiles ?? fastDupFiles
                    let saved = perPath?.savedBytes ?? fastSavedBytes
                    items[i].checked = false
                    if comp > 0 || dup > 0 {
                        items[i].verdict = "compressed"
                        if (perPath != nil || chosenPaths.count == 1) && saved > 0 {
                            items[i].result = "Fast compressed on APFS — saved \(Fmt.short(saved)) (\(Fmt.count(comp)) compressed, \(Fmt.count(dup)) cloned; instant kernel read)"
                        } else if perPath != nil || chosenPaths.count == 1 {
                            items[i].result = "Fast compressed on APFS (\(Fmt.count(comp)) compressed, \(Fmt.count(dup)) cloned; instant kernel read)"
                        } else {
                            items[i].result = "Fast compressed on local APFS (instant kernel decompression)"
                        }
                    } else {
                        let sk = perPath?.skippedFiles ?? 0
                        items[i].result = sk > 0
                            ? "Skipped (\(Fmt.count(sk)) file(s) already compressed or owned by system)"
                            : "Skipped (already compressed or owned by system)"
                    }
                } else {
                    let decomp = perPath?.decompressedFiles ?? fastDecompressedFiles
                    items[i].verdict = items[i].origVerdict
                    items[i].checked = false
                    if perPath != nil || chosenPaths.count == 1 {
                        items[i].result = decomp > 0
                            ? "Decompressed — \(Fmt.count(decomp)) file(s) unpacked to raw APFS"
                            : "Skipped (no APFS-compressed files found)"
                    } else {
                        items[i].result = "Decompressed back to raw APFS"
                    }
                }
            }
            if op == .compress {
                var s = "Fast compressed \(Fmt.count(fastCompressedFiles)) file(s)"
                if fastDupFiles > 0 { s += " + \(Fmt.count(fastDupFiles)) cloned" }
                if fastSkippedFiles > 0 { s += " · \(Fmt.count(fastSkippedFiles)) skipped" }
                s += " · saved \(Fmt.short(fastSavedBytes)) in \(String(format: "%.1f", fastSecs)) s"
                if freed > 0 { s += " · free space on \(whereLabel): \(Fmt.short(freeBefore)) → \(Fmt.short(freeAfter))" }
                if !fastErrors.isEmpty { s += " · \(fastErrors.count) error(s)" }
                statusLabel.stringValue = s
            } else {
                var s = "Decompressed \(Fmt.count(fastDecompressedFiles)) file(s) in \(String(format: "%.1f", fastSecs)) s"
                s += " · free space on \(whereLabel): \(Fmt.short(freeBefore)) → \(Fmt.short(freeAfter))"
                if !fastErrors.isEmpty { s += " · \(fastErrors.count) error(s)" }
                statusLabel.stringValue = s
            }
            if !fastErrors.isEmpty {
                let verb = op == .compress ? "Fast compression" : "Decompression"
                Alerts.error("\(verb) finished with \(fastErrors.count) error(s)",
                             "Other files completed normally. Some files (such as open or read-only files) were skipped:",
                             detail: fastErrors.prefix(40).joined(separator: "\n"))
            }
        } else if r.cancelled {
            for p in chosenPaths {
                guard let i = index(p), let pr = fastPathResults[SpaceWindow.normalizePath(p)] else { continue }
                if op == .compress && (pr.compressedFiles > 0 || pr.dupFiles > 0) && pr.errors.isEmpty {
                    items[i].verdict = "compressed"
                    items[i].checked = false
                    items[i].result = pr.savedBytes > 0
                        ? "Fast compressed on APFS — saved \(Fmt.short(pr.savedBytes)) (\(Fmt.count(pr.compressedFiles)) compressed, \(Fmt.count(pr.dupFiles)) cloned)"
                        : "Fast compressed on APFS (\(Fmt.count(pr.compressedFiles)) compressed, \(Fmt.count(pr.dupFiles)) cloned)"
                } else if op == .decompress && pr.decompressedFiles > 0 && pr.errors.isEmpty {
                    items[i].verdict = items[i].origVerdict
                    items[i].checked = false
                    items[i].result = "Decompressed — \(Fmt.count(pr.decompressedFiles)) file(s) unpacked to raw APFS"
                }
            }
            statusLabel.stringValue = (op == .compress ? "Fast compression stopped" : "Decompression stopped")
                + " after \(Fmt.count(fastDoneFiles)) files · completed files remain safe."
        } else {
            let reason = r.failureReason ?? "unknown error"
            statusLabel.stringValue = (op == .compress ? "Fast compression failed: " : "Decompression failed: ") + Fmt.clip(reason, 220)
            Alerts.error(op == .compress ? "Fast Compress (APFS) failed" : "Decompress failed",
                         "No partial files were left corrupted.",
                         detail: reason)
        }
        rebuildRows()
    }

    // MARK: move

    @objc private func moveOrStop() {
        if let m = move, m.isRunning {
            m.interrupt()
            moveButton.isEnabled = false
            statusLabel.stringValue = "Stopping… the part being copied is discarded and stays where it was; moved parts stay linked."
            return
        }
        guard fastCmd?.isRunning != true, !takingOwnership else { return }
        let chosen = items.indices.filter { items[$0].checked && items[$0].selectable }
        guard !chosen.isEmpty else { return }
        let bytes = chosen.reduce(0.0) { $0 + items[$1].onSSD }
        let saving = chosen.reduce(0.0) { $0 + items[$1].saving }
        var msg: String
        if let v = scannedVolume, !v.linksBack {
            msg = "\(Fmt.short(bytes)) on “\(v.name)”, about \(Fmt.short(bytes - saving)) on Kraken Disk.\n\n"
                + "Each item is copied to Kraken Disk (folder _root/Volumes/\(v.name)), checked byte by byte and then deleted from “\(v.name)”. No link is left on that drive — it may be used on another Mac, where a link into this Mac's disk would lead nowhere. Afterwards the items are only on Kraken Disk."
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
        for i in chosen {
            items[i].result = ""
            items[i].forceable = false
            items[i].needsAdmin = []
        }
        moveTotal = chosen.reduce(0.0) { $0 + items[$1].bytes }
        moveDoneBefore = 0
        freeBefore = SpaceWindow.freeBytes(at: scannedVolume?.path ?? NSHomeDirectory())
        bar.isHidden = false
        bar.isIndeterminate = false
        bar.doubleValue = 0
        statusLabel.stringValue = "Starting…"
        let paths = chosen.map { items[$0].path }
        // No idle sleep while moving (closing the lid still sleeps; the move then resumes on wake).
        let activity = ProcessInfo.processInfo.beginActivity(options: [.userInitiated, .idleSystemSleepDisabled], reason: "Moving items to Kraken Disk")
        let noLink = scannedVolume.map { !$0.linksBack } ?? false
        move = runCLI(cli, Paths.cliArgs + ["move", "--json"] + (force ? ["--force"] : []) + (noLink ? ["--no-link"] : []) + ["--"] + paths, timeout: 0, qos: .userInitiated, onLine: { [weak self] line in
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
        let freePath = scannedVolume?.path ?? NSHomeDirectory()
        let freeAfter = SpaceWindow.freeBytes(at: freePath)
        let freed = freeAfter - freeBefore
        let whereLabel = scannedVolume.map { "“\($0.name)”" } ?? "this Mac"
        var s = "Moved \(moved.count) of \(paths.count)"
        if freed > 0 { s += " · free space on \(whereLabel): \(Fmt.short(freeBefore)) → \(Fmt.short(freeAfter)) (the disk keeps compressing for a few seconds more)" }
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
                        takingOwnership = true
                        bar.isHidden = false
                        bar.isIndeterminate = true
                        bar.startAnimation(nil)
                        statusLabel.stringValue = "Waiting for administrator permission…"
                        updateControls()
                        Task { [weak self] in
                            let res = await SpaceWindow.takeOwnership(adminPaths)
                            guard let self else { return }
                            self.takingOwnership = false
                            self.bar.stopAnimation(nil)
                            self.bar.isIndeterminate = false
                            self.bar.isHidden = true
                            NSLog("Kraken move: take over %d folder(s): ok %d cancelled %d %@", adminPaths.count, res.ok ? 1 : 0, res.cancelled ? 1 : 0, res.message ?? "")
                            if !res.ok {
                                let why = res.cancelled ? "Without the administrator's permission" : "The folders could not be taken over (\(res.message ?? "unknown error")), so"
                                guard Alerts.confirm(title: "Move the rest?", message: "\(why) the \(adminPaths.count == 1 ? "folder" : "folders") of another user stay where they are. Everything around them moves, and their folders keep links to what moved.", actionTitle: "Move the Rest", destructive: false) else {
                                    Disk.shared.refresh()
                                    self.reloadKeepingSelection()
                                    self.updateControls()
                                    return
                                }
                            }
                            Disk.shared.refresh()
                            self.startMove(forceable, force: true)
                        }
                        return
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
    /// followed: `chown -RP --`), with macOS's own authorization prompt when `admin`. Every path is
    /// passed through `quoted form of` a properly escaped literal.
    nonisolated static func ownershipScript(user: String, paths: [String], admin: Bool) -> String {
        func lit(_ s: String) -> String {
            let escaped = s
                .replacingOccurrences(of: "\\", with: "\\\\")
                .replacingOccurrences(of: "\"", with: "\\\"")
                .replacingOccurrences(of: "\r", with: "\" & return & \"")
                .replacingOccurrences(of: "\n", with: "\" & linefeed & \"")
            return "(\"" + escaped + "\")"
        }
        let userArg = "quoted form of " + lit(user)
        let pathArgs = paths.map { "quoted form of " + lit($0) }.joined(separator: " & \" \" & ")
        var src = "do shell script \"/usr/sbin/chown -RP \" & " + userArg + " & \" -- \" & " + pathArgs
        if admin {
            let what = paths.count == 1 ? "a folder that belongs" : "\(paths.count) folders that belong"
            src += " with prompt " + lit("Kraken needs your permission to make \(what) to another user yours, so that it can move them to Kraken Disk.") + " with administrator privileges"
        }
        return src
    }

    /// Where folders are set aside for the administrator's `chown` (see `takeOwnership`); a
    /// "<name>.orig" file next to each holds its original path until it is back.
    nonisolated static var stagingDir: String { NSHomeDirectory() + "/Library/Application Support/Kraken/staging" }

    /// Folders macOS's privacy protection keeps every process out of unless the user allowed it —
    /// root included: the administrator's command runs as the system's authorization helper,
    /// which has no such permission ("Operation not permitted"), while Kraken has. Tests:
    /// KRAKEN_APP_PROTECTED_DIRS (colon-separated).
    nonisolated static var protectedDirs: [String] {
        #if DEBUG
        if let e = ProcessInfo.processInfo.environment["KRAKEN_APP_PROTECTED_DIRS"], !e.isEmpty {
            return e.split(separator: ":").map { s in
                let str = String(s)
                return str.hasSuffix("/") ? str : str + "/"
            }
        }
        #endif
        return ["Desktop", "Documents", "Downloads"].map { NSHomeDirectory() + "/" + $0 + "/" }
    }

    /// Puts back what an interrupted take-over left in `stagingDir`; returns what could not be.
    @discardableResult
    nonisolated static func restoreStaged() -> [String] {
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

    /// Resolves `realpath(path)` cleanly, returning nil on failure.
    private nonisolated static func resolveRealpath(_ path: String) -> String? {
        guard let c = realpath(path, nil) else { return nil }
        defer { free(c) }
        return String(cString: c)
    }

    /// Resolves `realpath(path)` or, if a deeper component is inaccessible (e.g. a 0700 root-owned
    /// folder inside a user-owned parent), resolves the deepest reachable ancestor and reattaches
    /// the remaining path components.
    private nonisolated static func resolveRealpathOrAncestor(_ path: String) -> String {
        if let exact = resolveRealpath(path) { return exact }
        var cur = path
        var tail: [String] = []
        while !cur.isEmpty && cur != "/" {
            let name = (cur as NSString).lastPathComponent
            let parent = (cur as NSString).deletingLastPathComponent
            if parent == cur { break }
            tail.append(name)
            cur = parent
            if let realParent = resolveRealpath(cur) {
                let suffix = tail.reversed().joined(separator: "/")
                return realParent == "/" ? "/" + suffix : realParent + "/" + suffix
            }
        }
        return path
    }

    /// Restores staged folders back to their original paths, checking `lstat(s.orig)` first so a
    /// recreated destination is never overwritten.
    private nonisolated static func putBackStaged(_ staged: [StagedEntry]) -> [String] {
        var failed: [String] = []
        for s in staged.reversed() {
            var origSt = stat()
            if lstat(s.orig, &origSt) == 0 {
                failed.append("\(s.tmp) → \(s.orig): destination already exists")
                continue
            }
            if Darwin.rename(s.tmp, s.orig) == 0 {
                try? FileManager.default.removeItem(atPath: s.tmp + ".orig")
            } else {
                failed.append("\(s.tmp) → \(s.orig): \(String(cString: strerror(errno)))")
            }
        }
        return failed
    }

    /// Stages protected-folder targets into `stagingDir` off the main thread, verifying via `lstat`
    /// and `realpath` that no symlinked folder or cross-volume target is moved.
    private nonisolated static func stageForOwnership(_ paths: [String]) -> StageOutcome {
        restoreStaged()
        let protected = protectedDirs
        let protectedRoots = Set(protected.map { $0.hasSuffix("/") ? String($0.dropLast()) : $0 })
        let protectedRealRoots: [(prefix: String, realPrefix: String)] = protected.compactMap { dir in
            let root = dir.hasSuffix("/") ? String(dir.dropLast()) : dir
            guard let realRoot = resolveRealpath(root) else { return nil }
            return (root, realRoot)
        }
        let uid = getuid()
        var targets = Set<String>()
        for p in paths where protected.contains(where: { p.hasPrefix($0) }) {
            let clean = p.hasSuffix("/") ? String(p.dropLast()) : p
            if protectedRoots.contains(clean) { continue }
            var cur = clean
            var found: String? = nil
            while !cur.isEmpty && cur != "/" && !protectedRoots.contains(cur) && protected.contains(where: { cur.hasPrefix($0) }) {
                var st = stat()
                let parent = (cur as NSString).deletingLastPathComponent
                if lstat(cur, &st) == 0, (st.st_mode & S_IFMT) != S_IFLNK,
                   st.st_uid == uid, access(cur, W_OK) == 0,
                   !parent.isEmpty, access(parent, W_OK) == 0 {
                    found = cur
                    break
                }
                if parent == cur { break }
                cur = parent
            }
            guard let target = found else {
                return StageOutcome(staged: [], mapped: [], error: "\(clean) belongs to another user directly inside a macOS-protected folder (Desktop/Documents/Downloads) and has no user-owned writable parent folder below it that Kraken can move aside. Move it out of that folder first, or change its owner in Terminal (sudo chown -RP \"$(whoami)\" \(Command.quote(clean))).")
            }
            targets.insert(target)
        }
        targets = targets.filter { t in !targets.contains { q in q != t && t.hasPrefix(q + "/") } }
        targets = targets.filter { !protectedRoots.contains($0) }
        // Pre-resolve every input path BEFORE renaming any ancestor folders so symlink prefixes
        // (e.g. /var -> /private/var, /tmp -> /private/tmp) map cleanly without hitting ENOENT.
        var preResolved: [String: String] = [:]
        for raw in paths {
            let p = raw.hasSuffix("/") ? String(raw.dropLast()) : raw
            if preResolved[p] == nil {
                preResolved[p] = resolveRealpathOrAncestor(p)
            }
        }
        var staged: [StagedEntry] = []
        if !targets.isEmpty {
            do {
                try FileManager.default.createDirectory(atPath: stagingDir, withIntermediateDirectories: true)
            } catch {
                return StageOutcome(staged: [], mapped: [], error: "could not create \(stagingDir): \(error.localizedDescription)")
            }
            var stageSt = stat()
            let haveStageSt = stat(stagingDir, &stageSt) == 0
            let id = UUID().uuidString
            for (i, p) in targets.sorted().enumerated() {
                var lst = stat()
                if lstat(p, &lst) != 0 {
                    let why = String(cString: strerror(errno))
                    let f = putBackStaged(staged)
                    return StageOutcome(staged: [], mapped: [], error: "could not inspect \(p): \(why)" + (f.isEmpty ? "" : "; NOT PUT BACK: " + f.joined(separator: "; ")))
                }
                if (lst.st_mode & S_IFMT) == S_IFLNK {
                    let f = putBackStaged(staged)
                    return StageOutcome(staged: [], mapped: [], error: "\(p) is a symbolic link and cannot be moved aside for ownership change" + (f.isEmpty ? "" : "; NOT PUT BACK: " + f.joined(separator: "; ")))
                }
                guard let resolved = resolveRealpath(p) else {
                    let why = String(cString: strerror(errno))
                    let f = putBackStaged(staged)
                    return StageOutcome(staged: [], mapped: [], error: "could not resolve real path for \(p): \(why)" + (f.isEmpty ? "" : "; NOT PUT BACK: " + f.joined(separator: "; ")))
                }
                // Reject paths traversing a symlink under the protected root so we never move an
                // unintended directory or hit EXDEV across volumes.
                if let match = protectedRealRoots.first(where: { p.hasPrefix($0.prefix + "/") }) {
                    let expected = match.realPrefix + p.dropFirst(match.prefix.count)
                    if resolved != expected {
                        let f = putBackStaged(staged)
                        return StageOutcome(staged: [], mapped: [], error: "\(p) traverses a symbolic link (\(resolved)) and cannot be moved aside safely" + (f.isEmpty ? "" : "; NOT PUT BACK: " + f.joined(separator: "; ")))
                    }
                }
                if haveStageSt {
                    var realSt = stat()
                    if lstat(resolved, &realSt) == 0 && realSt.st_dev != stageSt.st_dev {
                        let f = putBackStaged(staged)
                        return StageOutcome(staged: [], mapped: [], error: "\(p) is on a different volume from \(stagingDir) and cannot be staged" + (f.isEmpty ? "" : "; NOT PUT BACK: " + f.joined(separator: "; ")))
                    }
                }
                let tmp = stagingDir + "/\(id)-\(i)"
                do { try resolved.write(toFile: tmp + ".orig", atomically: true, encoding: .utf8) } catch {
                    let f = putBackStaged(staged)
                    return StageOutcome(staged: [], mapped: [], error: "could not write \(tmp).orig: \(error.localizedDescription)" + (f.isEmpty ? "" : "; NOT PUT BACK: " + f.joined(separator: "; ")))
                }
                if Darwin.rename(resolved, tmp) != 0 {
                    let why = String(cString: strerror(errno))
                    try? FileManager.default.removeItem(atPath: tmp + ".orig")
                    let f = putBackStaged(staged)
                    return StageOutcome(staged: [], mapped: [], error: "could not set \(p) aside: \(why)" + (f.isEmpty ? "" : "; NOT PUT BACK: " + f.joined(separator: "; ")))
                }
                staged.append(StagedEntry(orig: resolved, tmp: tmp))
            }
        }
        let mapped = paths.map { raw -> String in
            let p = raw.hasSuffix("/") ? String(raw.dropLast()) : raw
            let pReal = preResolved[p] ?? p
            for s in staged {
                if p == s.orig || pReal == s.orig { return s.tmp }
                if p.hasPrefix(s.orig + "/") { return s.tmp + p.dropFirst(s.orig.count) }
                if pReal.hasPrefix(s.orig + "/") { return s.tmp + pReal.dropFirst(s.orig.count) }
            }
            return p
        }
        return StageOutcome(staged: staged, mapped: mapped, error: nil)
    }

    /// `chown -RP <you>` of `paths` as root, after macOS asks for an administrator's password
    /// (or Touch ID). Staging, `/usr/bin/osascript` execution, and cleanup all run without
    /// blocking `@MainActor`. Only these folders, only their owner changes; the move itself then
    /// runs as you, as always.
    static func takeOwnership(_ paths: [String], admin: Bool = true) async -> OwnershipResult {
        guard !paths.isEmpty else { return OwnershipResult(ok: true, cancelled: false, message: nil) }
        // 1. Stage protected targets on a background queue.
        let stage: StageOutcome = await withCheckedContinuation { cont in
            DispatchQueue.global(qos: .userInitiated).async {
                cont.resume(returning: stageForOwnership(paths))
            }
        }
        if let err = stage.error {
            return OwnershipResult(ok: false, cancelled: false, message: err)
        }
        // 2. Execute AppleScript via /usr/bin/osascript out-of-process so AppKit never freezes.
        let src = ownershipScript(user: NSUserName(), paths: stage.mapped, admin: admin)
        let cmdRes: CommandResult = await withCheckedContinuation { cont in
            runCLI("/usr/bin/osascript", ["-e", src], timeout: 0, qos: .userInitiated) { r in
                cont.resume(returning: r)
            }
        }
        let ok = cmdRes.ok
        let cancelled = !ok && (cmdRes.cancelled || cmdRes.output.contains("(-128)") || cmdRes.output.lowercased().contains("user cancel"))
        let errMsg: String? = ok ? nil : Disk.cleanOsascriptError(cmdRes.output, fallback: cmdRes.failureReason ?? "could not run administrator script")
        // 3. Put staged folders back off the main thread (checking lstat before rename).
        let staged = stage.staged
        let failed: [String] = await withCheckedContinuation { cont in
            DispatchQueue.global(qos: .userInitiated).async {
                cont.resume(returning: putBackStaged(staged))
            }
        }
        if !failed.isEmpty {
            // Never silent: the folders are intact, only in the wrong place (put back at the
            // next launch or take-over, or by hand).
            return OwnershipResult(ok: false, cancelled: false, message: "the folders could not be put back in place (Kraken retries at its next start): " + failed.joined(separator: "; "))
        }
        if ok { return OwnershipResult(ok: true, cancelled: false, message: nil) }
        return OwnershipResult(ok: false, cancelled: cancelled, message: errMsg)
    }

    static func freeBytes(at path: String = NSHomeDirectory()) -> Double {
        let v = try? URL(fileURLWithPath: path).resourceValues(forKeys: [.volumeAvailableCapacityKey])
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

    #if DEBUG
    func testCheck(_ needle: String) {
        for i in items.indices where items[i].movable && items[i].path.localizedCaseInsensitiveContains(needle) { items[i].checked = true }
        reloadKeepingSelection()
    }
    #endif

    @objc private func showInFinder() {
        let sel = table.selectedRowIndexes.isEmpty ? IndexSet(integer: table.clickedRow) : table.selectedRowIndexes
        let urls = sel.filter { $0 >= 0 && $0 < rows.count }.map { URL(fileURLWithPath: items[rows[$0]].path) }
        if !urls.isEmpty { NSWorkspace.shared.activateFileViewerSelecting(urls) }
    }

    @objc private func refilter() { rebuildRows() }

    private func rebuildRows() {
        let all = filter.selectedSegment == 1
        rows = items.indices.filter { all || items[$0].selectable || items[$0].verdict == "moved" || items[$0].verdict == "failed" }
        let key = sortKey
        let asc = ascending
        func finite(_ v: Double) -> Double { v.isNaN ? -Double.infinity : v }
        func less(_ a: SpaceItem, _ b: SpaceItem) -> Bool {
            switch key {
            case "name":
                let cmp = a.name.localizedStandardCompare(b.name)
                if cmp != .orderedSame { return cmp == .orderedAscending }
            case "ssd":
                let x = finite(a.onSSD), y = finite(b.onSSD)
                if x != y { return x < y }
            case "ratio":
                let x = finite(a.ratio), y = finite(b.ratio)
                if x != y { return x < y }
            default:
                let x = finite(a.saving), y = finite(b.saving)
                if x != y { return x < y }
            }
            return a.path < b.path
        }
        rows.sort { a, b in
            let x = items[a], y = items[b]
            return asc ? less(x, y) : less(y, x)
        }
        let movable = items.filter(\.selectable).count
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
        guard scan?.isRunning != true, move?.isRunning != true, fastCmd?.isRunning != true, !takingOwnership else { return }
        // The results belong to the previous choice.
        items = []
        iconCache.removeAll()
        scanned = false
        scannedVolume = nil
        rebuildRows()
        headline.stringValue = selectedVolume.map { "Find what on “\($0.name)” takes less space on Kraken Disk" } ?? "Find what on this Mac takes less space on Kraken Disk"
        statusLabel.stringValue = selectedVolume.map { $0.linksBack ? "Items moved from “\($0.name)” leave a link in their place." : "“\($0.name)” is an external drive: moved items are deleted from it and leave no link." } ?? ""
        updateControls()
    }

    private func updateControls() {
        let scanning = scan?.isRunning == true
        let moving = move?.isRunning == true
        let fastRunning = fastCmd?.isRunning == true
        let busy = moving || fastRunning || takingOwnership
        volumePopup.isEnabled = !scanning && !busy
        scanButton.title = scanning ? "Stop" : (scanned ? "Scan Again" : (selectedVolume == nil ? "Scan This Mac" : "Scan"))
        scanButton.isEnabled = !busy
        moveButton.title = moving ? "Stop" : "Move to Kraken Disk"
        fastCompressButton.title = (fastRunning && fastOp == .compress) ? "Stop" : "Fast Compress (APFS)"
        decompressButton.title = (fastRunning && fastOp == .decompress) ? "Stop" : "Decompress"
        let chosen = items.filter { $0.checked && $0.selectable }
        let hasCLI = Paths.kraken != nil
        moveButton.isEnabled = moving || (!scanning && !fastRunning && !takingOwnership && !chosen.isEmpty && Disk.shared.phase.isSetUp)
        fastCompressButton.isEnabled = (fastRunning && fastOp == .compress) || (!scanning && !busy && !chosen.isEmpty && hasCLI)
        decompressButton.isEnabled = (fastRunning && fastOp == .decompress) || (!scanning && !busy && !chosen.isEmpty && hasCLI)
        recommendButton.isEnabled = !busy && items.contains { $0.verdict == "recommended" }
        recommendButton.title = items.contains(where: { $0.verdict == "recommended" }) && !items.contains(where: { $0.verdict == "recommended" && !$0.checked }) ? "Select None" : "Select Recommended"
        if !fastRunning {
            if chosen.isEmpty {
                summaryLabel.stringValue = items.isEmpty ? "" : "Tick items to fast-compress on APFS or move to Kraken Disk."
            } else {
                let on = chosen.reduce(0.0) { $0 + $1.onSSD }, save = chosen.reduce(0.0) { $0 + $1.saving }
                summaryLabel.stringValue = "\(chosen.count) selected · \(Fmt.short(on)) → about \(Fmt.short(on - save)) · frees ≈ \(Fmt.short(save))"
            }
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
        case "compressed": return ("⚡", .systemTeal)
        case "failed": return ("✕", .systemRed)
        default: return ("–", .tertiaryLabelColor)
        }
    }

    private func cachedIcon(for item: SpaceItem) -> NSImage {
        let key: String
        if item.kind == "file" {
            let ext = (item.path as NSString).pathExtension.lowercased()
            key = ext.isEmpty ? "file:" + item.path : "ext:" + ext
        } else {
            key = item.path
        }
        if let img = iconCache[key] { return img }
        let img = NSWorkspace.shared.icon(forFile: item.path)
        iconCache[key] = img
        return img
    }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        guard let colId = tableColumn?.identifier, row < rows.count else { return nil }
        let id = colId.rawValue
        let it = items[rows[row]]
        let dim = !it.selectable && it.verdict != "moved"
        switch id {
        case "check":
            let b = (tableView.makeView(withIdentifier: colId, owner: self) as? NSButton) ?? {
                let v = NSButton(checkboxWithTitle: "", target: self, action: #selector(toggle(_:)))
                v.identifier = colId
                return v
            }()
            b.tag = row
            b.state = it.checked ? .on : .off
            b.isEnabled = it.selectable && move?.isRunning != true && fastCmd?.isRunning != true && !takingOwnership
            return b
        case "name":
            let s = (tableView.makeView(withIdentifier: colId, owner: self) as? NSStackView) ?? {
                let img = NSImageView()
                img.imageScaling = .scaleProportionallyUpOrDown
                img.widthAnchor.constraint(equalToConstant: 16).isActive = true
                img.heightAnchor.constraint(equalToConstant: 16).isActive = true
                let t = NSTextField(labelWithString: "")
                t.lineBreakMode = .byTruncatingMiddle
                t.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
                let stack = NSStackView(views: [img, t])
                stack.spacing = 5
                stack.identifier = colId
                return stack
            }()
            if let img = s.arrangedSubviews.first as? NSImageView {
                img.image = cachedIcon(for: it)
            }
            if let t = s.arrangedSubviews.last as? NSTextField {
                t.stringValue = it.name
                t.textColor = dim ? .secondaryLabelColor : .labelColor
                t.font = .systemFont(ofSize: NSFont.systemFontSize, weight: it.path == movingPath ? .semibold : .regular)
            }
            s.toolTip = it.path
            return s
        case "note":
            // Refused during a move (in use, no room, stopped): still movable, shown as a warning.
            let isFastInfo = it.result.hasPrefix("Decompressed") || it.result.hasPrefix("Skipped") || it.result.hasPrefix("Fast compressed")
            let isFastError = it.result.contains("error(s)")
            let refused = !it.result.isEmpty && it.movable && !isFastInfo && !isFastError
            var (mark, color) = SpaceWindow.verdictStyle(it.verdict)
            if refused || isFastError { (mark, color) = ("⚠︎", .systemOrange) }
            let text = NSMutableAttributedString(string: mark + "  ", attributes: [.foregroundColor: color, .font: NSFont.systemFont(ofSize: 12, weight: .bold)])
            let line: String
            if it.result.isEmpty {
                line = it.reason
            } else if refused && !isFastError {
                line = "Not moved: " + it.result
            } else {
                line = it.result
            }
            let lineColor: NSColor = it.verdict == "failed" ? .systemRed : (refused || isFastError) ? .systemOrange : dim ? .secondaryLabelColor : .labelColor
            text.append(NSAttributedString(string: line, attributes: [.foregroundColor: lineColor, .font: NSFont.systemFont(ofSize: 12)]))
            let t = (tableView.makeView(withIdentifier: colId, owner: self) as? NSTextField) ?? {
                let v = NSTextField(labelWithString: "")
                v.identifier = colId
                v.lineBreakMode = .byTruncatingTail
                return v
            }()
            t.attributedStringValue = text
            t.toolTip = it.destination.isEmpty ? line : line + "\n" + SpaceItem.tilde(it.destination)
            return t
        default:
            let t = (tableView.makeView(withIdentifier: colId, owner: self) as? NSTextField) ?? {
                let v = NSTextField(labelWithString: "")
                v.identifier = colId
                return v
            }()
            t.alignment = .right
            t.lineBreakMode = .byTruncatingTail
            t.font = .systemFont(ofSize: NSFont.systemFontSize, weight: .regular)
            t.textColor = dim ? .secondaryLabelColor : .labelColor
            switch id {
            case "location": t.stringValue = it.location; t.alignment = .left; t.lineBreakMode = .byTruncatingHead; t.textColor = .secondaryLabelColor
            case "ssd": t.stringValue = Fmt.short(it.onSSD)
            case "ratio":
                t.stringValue = Fmt.ratio(it.ratio)
                t.textColor = ratioTextColor(it.ratio)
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
