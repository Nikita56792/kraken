// UsageWindow.swift — Disk Map: where the space of the disk goes and how well each folder or
// program is compressed (a DaisyDisk-style sunburst plus a sorted list). Folders and large files
// only; the other files of a folder are one "N files" slice. Data: `kraken disk usage --json`
// (answered by the running server from an in-memory map).

import AppKit

struct UsageNode {
    var name: String
    var path: String
    var kind: String          // dir | file | files | other
    var logical: Double
    var stored: Double
    var ratio: Double
    var files: Int
    var dirs: Int
    var children: [UsageNode]

    init?(_ j: Any?) {
        guard let d = j as? [String: Any] else { return nil }
        name = d["name"] as? String ?? ""
        path = d["path"] as? String ?? "/"
        kind = d["kind"] as? String ?? "dir"
        logical = (d["logical"] as? NSNumber)?.doubleValue ?? 0
        stored = (d["stored"] as? NSNumber)?.doubleValue ?? 0
        ratio = (d["ratio"] as? NSNumber)?.doubleValue ?? 1
        files = (d["files"] as? NSNumber)?.intValue ?? 0
        dirs = (d["dirs"] as? NSNumber)?.intValue ?? 0
        children = (d["children"] as? [Any] ?? []).compactMap { UsageNode($0) }
    }

    var isDir: Bool { kind == "dir" }
    var displayName: String {
        switch kind {
        case "files": return "\(Fmt.count(files)) small files"
        case "other": return name.replacingOccurrences(of: " more", with: " more items")
        default: return name.isEmpty ? "Kraken Disk" : name
        }
    }
    func value(_ onSSD: Bool) -> Double { onSSD ? stored : logical }

    mutating func sortChildren(onSSD: Bool) {
        for i in children.indices {
            children[i].sortChildren(onSSD: onSSD)
        }
        children.sort { a, b in
            if a.kind == "other" && b.kind != "other" { return false }
            if a.kind != "other" && b.kind == "other" { return true }
            return a.value(onSSD) > b.value(onSSD)
        }
    }
}

/// Color by compression: incompressible (orange) … strongly compressed (green).
func ratioColor(_ r: Double, kind: String = "dir", files: Int = 0, logical: Double = 0) -> NSColor {
    if kind == "other" { return NSColor.systemGray }
    let base: NSColor
    switch r {
    case ..<1.15: base = NSColor.systemOrange
    case ..<1.6: base = NSColor.systemYellow
    case ..<2.5: base = NSColor.systemTeal
    case ..<4.0: base = NSColor.systemGreen
    default: base = NSColor(calibratedRed: 0.10, green: 0.62, blue: 0.32, alpha: 1)
    }
    if kind == "files" {
        if files > 0 && logical > 0 {
            return NSColor(name: nil) { appearance in
                var resolved: NSColor = .systemGray
                appearance.performAsCurrentDrawingAppearance {
                    resolved = base.blended(withFraction: 0.45, of: .systemGray) ?? .systemGray
                }
                return resolved
            }
        }
        return NSColor.systemGray
    }
    return base
}

/// Dynamic text color for compression ratio table cells so Light/Dark switches update live.
func ratioTextColor(_ r: Double, kind: String = "dir", files: Int = 0, logical: Double = 0) -> NSColor {
    NSColor(name: nil) { appearance in
        var resolved: NSColor = .labelColor
        appearance.performAsCurrentDrawingAppearance {
            resolved = ratioColor(r, kind: kind, files: files, logical: logical)
                .blended(withFraction: 0.25, of: .labelColor) ?? .labelColor
        }
        return resolved
    }
}

@MainActor
final class SunburstView: NSView {
    var root: UsageNode? {
        didSet {
            hovered = nil
            layoutArcs()
            invalidateCache()
            needsDisplay = true
        }
    }
    var onSSD = false {
        didSet {
            hovered = nil
            layoutArcs()
            invalidateCache()
            needsDisplay = true
        }
    }
    var onOpen: ((UsageNode) -> Void)?
    var onUp: (() -> Void)?
    var onHover: ((UsageNode?) -> Void)?

    private struct Arc {
        var ring: Int
        var a0: CGFloat
        var a1: CGFloat
        var node: UsageNode
        var path: NSBezierPath?
    }
    private var arcs: [Arc] = []
    private var arcsByRing: [[Int]] = []
    private var hovered: Int?
    private let rings = 3

    private var baseImage: NSImage?
    private var cachedSize: NSSize = .zero
    private var cachedScale: CGFloat = 0
    private var cachedAppearance: NSAppearance.Name?

    override var isFlipped: Bool { false }

    override func setFrameSize(_ newSize: NSSize) {
        if newSize != bounds.size { invalidateCache() }
        super.setFrameSize(newSize)
    }

    override func layout() {
        super.layout()
        if bounds.size != cachedSize { invalidateCache() }
    }

    override func viewDidChangeEffectiveAppearance() {
        super.viewDidChangeEffectiveAppearance()
        baseImage = nil
        needsDisplay = true
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        baseImage = nil
        needsDisplay = true
    }

    private func invalidateCache() {
        baseImage = nil
        cachedSize = .zero
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(rect: bounds, options: [.mouseMoved, .mouseEnteredAndExited, .activeInKeyWindow, .inVisibleRect], owner: self))
    }

    private var center: CGPoint { CGPoint(x: bounds.midX, y: bounds.midY) }
    private var maxR: CGFloat { max(0, min(bounds.width, bounds.height) / 2 - 8) }
    private var holeR: CGFloat { maxR * 0.28 }
    private func ringR(_ i: Int) -> (CGFloat, CGFloat) {
        let w = (maxR - holeR) / CGFloat(rings)
        return (holeR + w * CGFloat(i), holeR + w * CGFloat(i + 1) - 1.5)
    }

    private func layoutArcs() {
        arcs = []
        arcsByRing = Array(repeating: [], count: rings)
        guard let root else { return }
        func place(_ n: UsageNode, ring: Int, a0: CGFloat, a1: CGFloat) {
            let childrenSum = n.children.reduce(0.0) { $0 + $1.value(onSSD) }
            let total = max(n.value(onSSD), childrenSum, 1)
            var a = a0
            for c in n.children {
                let span = (a1 - a0) * CGFloat(c.value(onSSD) / total)
                let end = min(a1, a + span)
                if end - a > 0.004 {
                    let idx = arcs.count
                    arcs.append(Arc(ring: ring, a0: a, a1: end, node: c, path: nil))
                    arcsByRing[ring].append(idx)
                    if ring + 1 < rings, c.isDir { place(c, ring: ring + 1, a0: a, a1: end) }
                }
                a = end
            }
        }
        place(root, ring: 0, a0: 0, a1: 2 * .pi)
    }

    private func rebuildPaths() {
        let c = center
        for i in arcs.indices {
            let (r0, r1) = ringR(arcs[i].ring)
            guard r1 > r0 else { arcs[i].path = nil; continue }
            let p = NSBezierPath()
            let d0 = arcs[i].a0 * 180 / .pi + 90
            let d1 = arcs[i].a1 * 180 / .pi + 90
            p.appendArc(withCenter: c, radius: r1, startAngle: d0, endAngle: d1, clockwise: false)
            p.appendArc(withCenter: c, radius: r0, startAngle: d1, endAngle: d0, clockwise: true)
            p.close()
            arcs[i].path = p
        }
        cachedSize = bounds.size
    }

    private func resolvedBaseColor(for arc: Arc) -> NSColor {
        let raw = ratioColor(arc.node.ratio, kind: arc.node.kind, files: arc.node.files, logical: arc.node.logical)
        return raw.blended(withFraction: CGFloat(arc.ring) * 0.18, of: .white) ?? raw
    }

    private func ensureBaseImage() {
        let scale = window?.backingScaleFactor ?? 2.0
        let appName = effectiveAppearance.name
        if baseImage != nil && cachedSize == bounds.size && cachedScale == scale && cachedAppearance == appName {
            return
        }
        if cachedSize != bounds.size { rebuildPaths() }
        cachedScale = scale
        cachedAppearance = appName

        let w = Int(ceil(bounds.width * scale))
        let h = Int(ceil(bounds.height * scale))
        guard w > 0, h > 0,
              let cs = CGColorSpace(name: CGColorSpace.sRGB),
              let cg = CGContext(data: nil, width: w, height: h, bitsPerComponent: 8, bytesPerRow: 0,
                                 space: cs, bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue)
        else {
            baseImage = nil
            return
        }
        let imageSize = NSSize(width: CGFloat(w) / scale, height: CGFloat(h) / scale)
        cg.scaleBy(x: scale, y: scale)
        let nsCtx = NSGraphicsContext(cgContext: cg, flipped: false)
        NSGraphicsContext.saveGraphicsState()
        NSGraphicsContext.current = nsCtx
        effectiveAppearance.performAsCurrentDrawingAppearance {
            NSColor.windowBackgroundColor.setFill()
            NSRect(origin: .zero, size: imageSize).fill()
            for arc in arcs {
                guard let p = arc.path else { continue }
                resolvedBaseColor(for: arc).setFill()
                p.fill()
                NSColor.windowBackgroundColor.setStroke()
                p.lineWidth = 1
                p.stroke()
            }
        }
        NSGraphicsContext.restoreGraphicsState()
        if let cgImage = cg.makeImage() {
            baseImage = NSImage(cgImage: cgImage, size: imageSize)
        } else {
            baseImage = nil
        }
    }

    override func draw(_ dirtyRect: NSRect) {
        guard let root else {
            NSColor.windowBackgroundColor.setFill()
            bounds.fill()
            return
        }
        ensureBaseImage()
        if let baseImage {
            NSGraphicsContext.saveGraphicsState()
            NSBezierPath.clip(bounds)
            baseImage.draw(in: NSRect(origin: .zero, size: baseImage.size))
            NSGraphicsContext.restoreGraphicsState()
        } else {
            NSColor.windowBackgroundColor.setFill()
            bounds.fill()
        }
        if let h = hovered, h < arcs.count, let p = arcs[h].path {
            effectiveAppearance.performAsCurrentDrawingAppearance {
                let base = resolvedBaseColor(for: arcs[h])
                let c = base.blended(withFraction: 0.35, of: .black) ?? base
                c.setFill()
                p.fill()
                NSColor.windowBackgroundColor.setStroke()
                p.lineWidth = 1
                p.stroke()
            }
        }
        // Center: the current folder.
        let hole = NSBezierPath(ovalIn: NSRect(x: center.x - holeR + 2, y: center.y - holeR + 2, width: max(0, (holeR - 2) * 2), height: max(0, (holeR - 2) * 2)))
        NSColor.controlBackgroundColor.setFill()
        hole.fill()
        let para = NSMutableParagraphStyle()
        para.alignment = .center
        let big: [NSAttributedString.Key: Any] = [.font: NSFont.systemFont(ofSize: 15, weight: .semibold), .paragraphStyle: para, .foregroundColor: NSColor.labelColor]
        let small: [NSAttributedString.Key: Any] = [.font: NSFont.systemFont(ofSize: 11), .paragraphStyle: para, .foregroundColor: NSColor.secondaryLabelColor]
        let t = NSMutableAttributedString(string: Fmt.short(root.value(onSSD)) + "\n", attributes: big)
        t.append(NSAttributedString(string: onSSD ? "on SSD" : "\(Fmt.short(root.stored)) on SSD", attributes: small))
        t.append(NSAttributedString(string: "\n" + Fmt.ratio(root.ratio), attributes: small))
        let size = t.boundingRect(with: NSSize(width: holeR * 1.8, height: holeR * 2), options: [.usesLineFragmentOrigin])
        t.draw(in: NSRect(x: center.x - holeR * 0.9, y: center.y - size.height / 2, width: holeR * 1.8, height: size.height))
    }

    private func arcIndex(at p: NSPoint) -> Int? {
        let dx = p.x - center.x, dy = p.y - center.y
        let r = sqrt(dx * dx + dy * dy)
        guard r > holeR, r < maxR else { return nil }
        let w = (maxR - holeR) / CGFloat(rings)
        guard w > 0 else { return nil }
        let ring = Int((r - holeR) / w)
        guard ring >= 0, ring < rings, ring < arcsByRing.count else { return nil }
        let (r0, r1) = ringR(ring)
        guard r >= r0 && r <= r1 else { return nil }
        var a = atan2(dy, dx) - .pi / 2
        while a < 0 { a += 2 * .pi }
        return arcsByRing[ring].first { i in
            a >= arcs[i].a0 && a < arcs[i].a1
        }
    }

    override func mouseMoved(with event: NSEvent) {
        let i = arcIndex(at: convert(event.locationInWindow, from: nil))
        if i != hovered {
            hovered = i
            needsDisplay = true
            onHover?(i.map { arcs[$0].node })
        }
    }

    override func mouseExited(with event: NSEvent) {
        if hovered != nil {
            hovered = nil
            needsDisplay = true
            onHover?(nil)
        }
    }

    override func mouseUp(with event: NSEvent) {
        let p = convert(event.locationInWindow, from: nil)
        let dx = p.x - center.x, dy = p.y - center.y
        if sqrt(dx * dx + dy * dy) <= holeR { onUp?(); return }
        if let i = arcIndex(at: p), arcs[i].node.isDir { onOpen?(arcs[i].node) }
    }
}

/// Horizontal share bar drawn in the list.
final class ShareBar: NSView {
    var fraction: Double = 0 { didSet { needsDisplay = true } }
    var color: NSColor = .systemGreen { didSet { needsDisplay = true } }
    override func draw(_ dirtyRect: NSRect) {
        let r = bounds.insetBy(dx: 0, dy: bounds.height * 0.3)
        NSColor.quaternaryLabelColor.setFill()
        NSBezierPath(roundedRect: r, xRadius: 2, yRadius: 2).fill()
        guard fraction > 0 else { return }
        color.setFill()
        NSBezierPath(roundedRect: NSRect(x: r.minX, y: r.minY, width: max(2, r.width * CGFloat(min(1, fraction))), height: r.height), xRadius: 2, yRadius: 2).fill()
    }
}

@MainActor
final class UsageWindow: NSObject, NSWindowDelegate, NSTableViewDataSource, NSTableViewDelegate {
    private static var current: UsageWindow?

    static func show() {
        if current == nil { current = UsageWindow() }
        current?.present()
    }

    private let win: NSWindow
    private let sunburst = SunburstView()
    private let table = NSTableView()
    private let pathLabel = NSTextField(labelWithString: "Kraken Disk")
    private let infoLabel = NSTextField(labelWithString: "")
    private let upButton = NSButton(title: "↑ Up", target: nil, action: nil)
    private let refreshButton = NSButton(title: "↻", target: nil, action: nil)
    private let finderButton = NSButton(title: "Show in Finder", target: nil, action: nil)
    private let metric = NSSegmentedControl(labels: ["Size", "On SSD"], trackingMode: .selectOne, target: nil, action: nil)
    private let spinner = NSProgressIndicator()
    private let progressOverlay = NSStackView()
    private let progressBar = NSProgressIndicator()
    private let progressLabel = NSTextField(labelWithString: "Reading the disk map…")
    private var node: UsageNode?
    private var path = "/"
    private var request: Command?
    private var loadGeneration = 0
    private var hasPresented = false

    private override init() {
        win = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 1060, height: 620), styleMask: [.titled, .closable, .resizable, .miniaturizable], backing: .buffered, defer: false)
        super.init()
        win.title = "Disk Map"
        win.minSize = NSSize(width: 760, height: 460)
        win.isReleasedWhenClosed = false
        win.delegate = self
        build()
    }

    private func build() {
        upButton.target = self; upButton.action = #selector(goUp)
        refreshButton.target = self; refreshButton.action = #selector(refreshMap)
        refreshButton.toolTip = "Refresh disk map"
        finderButton.target = self; finderButton.action = #selector(showInFinder)
        metric.selectedSegment = 0
        metric.target = self; metric.action = #selector(metricChanged)
        pathLabel.font = .systemFont(ofSize: 13, weight: .semibold)
        pathLabel.lineBreakMode = .byTruncatingHead
        infoLabel.textColor = .secondaryLabelColor
        infoLabel.lineBreakMode = .byTruncatingTail
        spinner.style = .spinning
        spinner.controlSize = .small
        spinner.isDisplayedWhenStopped = false

        let legend = NSStackView(views: [("not compressible", 1.0), ("1.2–1.6×", 1.3), ("1.6–2.5×", 2.0), ("2.5–4×", 3.0), ("over 4×", 5.0)].map { label, r in
            let dot = NSTextField(labelWithString: "●")
            dot.textColor = ratioColor(r)
            let t = NSTextField(labelWithString: label)
            t.font = .systemFont(ofSize: 10)
            t.textColor = .secondaryLabelColor
            let s = NSStackView(views: [dot, t]); s.spacing = 2
            return s
        })
        legend.spacing = 10

        let top = NSStackView(views: [upButton, refreshButton, pathLabel, spinner, NSView(), metric, finderButton])
        top.spacing = 8
        top.setHuggingPriority(.defaultLow, for: .horizontal)
        pathLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        sunburst.onOpen = { [weak self] n in self?.openNode(n) }
        sunburst.onUp = { [weak self] in self?.goUp() }
        sunburst.onHover = { [weak self] n in self?.showInfo(n) }

        for (id, title, w) in [("name", "Name", 170.0), ("bar", "", 56.0), ("size", "Size", 64.0), ("ssd", "On SSD", 64.0), ("ratio", "Ratio", 52.0), ("files", "Files", 58.0)] {
            let c = NSTableColumn(identifier: NSUserInterfaceItemIdentifier(id))
            c.title = title
            c.width = w
            c.minWidth = id == "name" ? 110 : 40
            table.addTableColumn(c)
        }
        table.dataSource = self
        table.delegate = self
        table.rowHeight = 22
        table.columnAutoresizingStyle = .firstColumnOnlyAutoresizingStyle
        table.usesAlternatingRowBackgroundColors = true
        table.target = self
        table.doubleAction = #selector(openRow)
        let scroll = NSScrollView()
        scroll.documentView = table
        scroll.hasVerticalScroller = true
        scroll.borderType = .noBorder

        let split = NSSplitView()
        split.isVertical = true
        split.dividerStyle = .thin
        split.addArrangedSubview(sunburst)
        split.addArrangedSubview(scroll)
        sunburst.widthAnchor.constraint(greaterThanOrEqualToConstant: 320).isActive = true

        // Centered progress indicator over the sunburst area during initial/cold map build.
        progressBar.style = .bar
        progressBar.isIndeterminate = false
        progressBar.minValue = 0
        progressBar.maxValue = 100
        progressBar.doubleValue = 0
        progressBar.controlSize = .regular
        progressBar.widthAnchor.constraint(equalToConstant: 240).isActive = true
        progressLabel.font = .systemFont(ofSize: 12)
        progressLabel.textColor = .secondaryLabelColor
        progressLabel.alignment = .center
        progressOverlay.orientation = .vertical
        progressOverlay.alignment = .centerX
        progressOverlay.spacing = 8
        progressOverlay.addArrangedSubview(progressLabel)
        progressOverlay.addArrangedSubview(progressBar)
        progressOverlay.translatesAutoresizingMaskIntoConstraints = false
        progressOverlay.isHidden = true
        sunburst.addSubview(progressOverlay)
        NSLayoutConstraint.activate([
            progressOverlay.centerXAnchor.constraint(equalTo: sunburst.centerXAnchor),
            progressOverlay.centerYAnchor.constraint(equalTo: sunburst.centerYAnchor),
        ])

        let bottom = NSStackView(views: [infoLabel, NSView(), legend])
        let root = NSStackView(views: [top, split, bottom])
        root.orientation = .vertical
        root.alignment = .leading
        root.spacing = 8
        root.edgeInsets = NSEdgeInsets(top: 10, left: 12, bottom: 10, right: 12)
        for v in [top, split, bottom] { v.widthAnchor.constraint(equalTo: root.widthAnchor, constant: -24).isActive = true }
        split.setContentHuggingPriority(.defaultLow, for: .vertical)
        win.contentView = root
        DispatchQueue.main.async { split.setPosition(450, ofDividerAt: 0) }
    }

    private func present() {
        if !hasPresented {
            hasPresented = true
            win.center()
        }
        win.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
        load(path)
    }

    func windowWillClose(_ notification: Notification) {
        loadGeneration += 1
        request?.cancel()
        request = nil
        spinner.stopAnimation(nil)
        progressOverlay.isHidden = true
    }

    // MARK: data

    private func applyNode(_ n: UsageNode) {
        path = n.path
        node = n
        progressOverlay.isHidden = true
        pathLabel.stringValue = n.path == "/" ? "Kraken Disk" : "Kraken Disk" + n.path.replacingOccurrences(of: "/", with: " ▸ ")
        upButton.isEnabled = n.path != "/"
        sunburst.root = n
        table.reloadData()
        showInfo(nil)
    }

    private func openNode(_ c: UsageNode) {
        if !c.children.isEmpty || (c.files == 0 && c.dirs == 0) {
            applyNode(c)
            if c.files == 0 && c.dirs == 0 {
                loadGeneration += 1
                request?.cancel()
                request = nil
                spinner.stopAnimation(nil)
            } else {
                load(c.path, silent: true)
            }
        } else {
            load(c.path)
        }
    }

    private func load(_ p: String, refresh: Bool = false, silent: Bool = false) {
        guard let cli = Paths.kraken else { infoLabel.stringValue = "The kraken tool was not found."; return }
        loadGeneration += 1
        let gen = loadGeneration
        request?.cancel()
        spinner.startAnimation(nil)
        if !silent {
            infoLabel.stringValue = "Reading the disk map…"
            if node == nil {
                progressBar.doubleValue = 0
                progressLabel.stringValue = "Reading the disk map…"
                progressOverlay.isHidden = false
            }
        }
        var args = Paths.cliArgs + ["disk", "usage", p, "--depth", "3", "--limit", "24", "--sort", metric.selectedSegment == 1 ? "stored" : "logical", "--progress"]
        if refresh { args.append("--refresh") }
        args.append("--json")
        args += Paths.diskArgs
        request = runCLI(cli, args, timeout: 180, onLine: { [weak self] line in
            guard let self, gen == self.loadGeneration else { return }
            guard line.hasPrefix("progress: ") else { return }
            let rest = line.dropFirst("progress: ".count)
            let parts = rest.split(separator: " ", maxSplits: 1)
            guard let pct = parts.first.flatMap({ Double($0) }) else { return }
            let stage = parts.count > 1 ? String(parts[1]) : "Reading the disk map…"
            self.progressBar.doubleValue = pct
            self.progressLabel.stringValue = "\(stage) \(Int(pct))%"
            if !silent || self.node == nil {
                self.infoLabel.stringValue = "\(stage) (\(Int(pct))%)"
            }
        }) { [weak self] r in
            guard let self, gen == self.loadGeneration else { return }
            self.request = nil
            self.spinner.stopAnimation(nil)
            self.progressOverlay.isHidden = true
            guard r.ok, let data = r.stdout.data(using: .utf8), let json = try? JSONSerialization.jsonObject(with: data), let n = UsageNode(json) else {
                if !silent || self.node == nil {
                    self.infoLabel.stringValue = "Could not read the map: \(r.failureReason ?? r.stdout.prefix(200).description)"
                }
                return
            }
            self.applyNode(n)
        }
    }

    private func showInfo(_ n: UsageNode?) {
        guard let n = n ?? node else { return }
        let saved = max(0, n.logical - n.stored)
        infoLabel.stringValue = "\(n.displayName): \(Fmt.short(n.logical)) stored as \(Fmt.short(n.stored)) on SSD (\(Fmt.ratio(n.ratio)), saved \(Fmt.short(saved)))"
            + (n.isDir ? " · \(Fmt.count(n.files)) files, \(Fmt.count(n.dirs)) folders" : "")
    }

    @objc private func goUp() {
        guard path != "/" else { return }
        var parts = path.split(separator: "/")
        parts.removeLast()
        load("/" + parts.joined(separator: "/"))
    }

    @objc private func refreshMap() {
        load(path, refresh: true)
    }

    @objc private func metricChanged() {
        let onSSD = metric.selectedSegment == 1
        if var n = node {
            n.sortChildren(onSSD: onSSD)
            node = n
        }
        sunburst.onSSD = onSSD
        if let n = node { sunburst.root = n }
        table.reloadData()
        load(path, silent: true)
    }

    @objc private func openRow() {
        guard let n = node, table.clickedRow >= 0, table.clickedRow < n.children.count else { return }
        let c = n.children[table.clickedRow]
        if c.isDir { openNode(c) } else { reveal(c.kind == "file" ? c.path : n.path) }
    }

    @objc private func showInFinder() {
        if let n = node, table.selectedRow >= 0, table.selectedRow < n.children.count, n.children[table.selectedRow].kind == "dir" || n.children[table.selectedRow].kind == "file" {
            reveal(n.children[table.selectedRow].path)
        } else {
            reveal(path)
        }
    }

    private func reveal(_ p: String) {
        guard let mp = Disk.shared.status?.mountpoint else { return }
        let url = URL(fileURLWithPath: mp + (p == "/" ? "" : p))
        NSWorkspace.shared.activateFileViewerSelecting([url])
    }

    // MARK: table

    func numberOfRows(in tableView: NSTableView) -> Int { node?.children.count ?? 0 }

    func tableView(_ tableView: NSTableView, viewFor tableColumn: NSTableColumn?, row: Int) -> NSView? {
        guard let n = node, let colId = tableColumn?.identifier, row < n.children.count else { return nil }
        let id = colId.rawValue
        let c = n.children[row]
        let onSSD = metric.selectedSegment == 1
        if id == "bar" {
            let b = (tableView.makeView(withIdentifier: colId, owner: self) as? ShareBar) ?? {
                let v = ShareBar()
                v.identifier = colId
                return v
            }()
            b.fraction = c.value(onSSD) / max(1, n.value(onSSD))
            b.color = ratioColor(c.ratio, kind: c.kind, files: c.files, logical: c.logical)
            return b
        }
        let t = (tableView.makeView(withIdentifier: colId, owner: self) as? NSTextField) ?? {
            let v = NSTextField(labelWithString: "")
            v.identifier = colId
            v.lineBreakMode = .byTruncatingMiddle
            return v
        }()
        t.textColor = .labelColor
        t.alignment = .left
        switch id {
        case "name":
            let icon = c.isDir ? (c.name.hasSuffix(".app") ? "▣ " : "▸ ") : (c.kind == "file" ? "◦ " : "  ")
            t.stringValue = icon + c.displayName
            if !c.isDir && c.kind != "file" { t.textColor = .secondaryLabelColor }
        case "size": t.stringValue = Fmt.short(c.logical); t.alignment = .right
        case "ssd": t.stringValue = Fmt.short(c.stored); t.alignment = .right
        case "ratio":
            t.stringValue = Fmt.ratio(c.ratio)
            t.alignment = .right
            t.textColor = ratioTextColor(c.ratio, kind: c.kind, files: c.files, logical: c.logical)
        case "files": t.stringValue = c.kind == "file" ? "" : Fmt.count(c.files); t.alignment = .right
        default: break
        }
        return t
    }

    func tableViewSelectionDidChange(_ notification: Notification) {
        guard let n = node, table.selectedRow >= 0, table.selectedRow < n.children.count else { return }
        showInfo(n.children[table.selectedRow])
    }
}
