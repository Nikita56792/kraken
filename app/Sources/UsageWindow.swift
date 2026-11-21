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
}

/// Color by compression: incompressible (orange) … strongly compressed (green).
func ratioColor(_ r: Double, kind: String = "dir") -> NSColor {
    if kind == "files" || kind == "other" { return NSColor.systemGray }
    switch r {
    case ..<1.15: return NSColor.systemOrange
    case ..<1.6: return NSColor.systemYellow
    case ..<2.5: return NSColor.systemTeal
    case ..<4.0: return NSColor.systemGreen
    default: return NSColor(calibratedRed: 0.10, green: 0.62, blue: 0.32, alpha: 1)
    }
}

@MainActor
final class SunburstView: NSView {
    var root: UsageNode? { didSet { layoutArcs(); needsDisplay = true } }
    var onSSD = false { didSet { layoutArcs(); needsDisplay = true } }
    var onOpen: ((UsageNode) -> Void)?
    var onUp: (() -> Void)?
    var onHover: ((UsageNode?) -> Void)?

    private struct Arc { var ring: Int; var a0: CGFloat; var a1: CGFloat; var node: UsageNode }
    private var arcs: [Arc] = []
    private var hovered: Int?
    private let rings = 3

    override var isFlipped: Bool { false }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        trackingAreas.forEach(removeTrackingArea)
        addTrackingArea(NSTrackingArea(rect: bounds, options: [.mouseMoved, .mouseEnteredAndExited, .activeInKeyWindow, .inVisibleRect], owner: self))
    }

    private var center: CGPoint { CGPoint(x: bounds.midX, y: bounds.midY) }
    private var maxR: CGFloat { min(bounds.width, bounds.height) / 2 - 8 }
    private var holeR: CGFloat { maxR * 0.28 }
    private func ringR(_ i: Int) -> (CGFloat, CGFloat) {
        let w = (maxR - holeR) / CGFloat(rings)
        return (holeR + w * CGFloat(i), holeR + w * CGFloat(i + 1) - 1.5)
    }

    private func layoutArcs() {
        arcs = []
        guard let root else { return }
        func place(_ n: UsageNode, ring: Int, a0: CGFloat, a1: CGFloat) {
            let total = max(n.value(onSSD), 1)
            var a = a0
            for c in n.children {
                let span = (a1 - a0) * CGFloat(c.value(onSSD) / total)
                if span > 0.004 {
                    arcs.append(Arc(ring: ring, a0: a, a1: a + span, node: c))
                    if ring + 1 < rings, c.isDir { place(c, ring: ring + 1, a0: a, a1: a + span) }
                }
                a += span
            }
        }
        place(root, ring: 0, a0: 0, a1: 2 * .pi)
    }

    override func draw(_ dirtyRect: NSRect) {
        NSColor.windowBackgroundColor.setFill()
        bounds.fill()
        guard let root else { return }
        for (i, arc) in arcs.enumerated() {
            let (r0, r1) = ringR(arc.ring)
            let p = NSBezierPath()
            let d0 = arc.a0 * 180 / .pi + 90, d1 = arc.a1 * 180 / .pi + 90
            p.appendArc(withCenter: center, radius: r1, startAngle: d0, endAngle: d1, clockwise: false)
            p.appendArc(withCenter: center, radius: r0, startAngle: d1, endAngle: d0, clockwise: true)
            p.close()
            var c = ratioColor(arc.node.ratio, kind: arc.node.kind)
            c = c.blended(withFraction: CGFloat(arc.ring) * 0.18, of: .white) ?? c
            if i == hovered { c = c.blended(withFraction: 0.35, of: .black) ?? c }
            c.setFill()
            p.fill()
            NSColor.windowBackgroundColor.setStroke()
            p.lineWidth = 1
            p.stroke()
        }
        // Center: the current folder.
        let hole = NSBezierPath(ovalIn: NSRect(x: center.x - holeR + 2, y: center.y - holeR + 2, width: (holeR - 2) * 2, height: (holeR - 2) * 2))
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
        var a = atan2(dy, dx) - .pi / 2
        while a < 0 { a += 2 * .pi }
        return arcs.firstIndex { arc in
            let (r0, r1) = ringR(arc.ring)
            return r >= r0 && r <= r1 && a >= arc.a0 && a < arc.a1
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
        hovered = nil
        needsDisplay = true
        onHover?(nil)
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
    var fraction: Double = 0
    var color: NSColor = .systemGreen
    override func draw(_ dirtyRect: NSRect) {
        let r = bounds.insetBy(dx: 0, dy: bounds.height * 0.3)
        NSColor.quaternaryLabelColor.setFill()
        NSBezierPath(roundedRect: r, xRadius: 2, yRadius: 2).fill()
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
    private let finderButton = NSButton(title: "Show in Finder", target: nil, action: nil)
    private let metric = NSSegmentedControl(labels: ["Size", "On SSD"], trackingMode: .selectOne, target: nil, action: nil)
    private let spinner = NSProgressIndicator()
    private var node: UsageNode?
    private var path = "/"
    private var request: Command?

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

        let top = NSStackView(views: [upButton, pathLabel, spinner, NSView(), metric, finderButton])
        top.spacing = 8
        top.setHuggingPriority(.defaultLow, for: .horizontal)
        pathLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        sunburst.onOpen = { [weak self] n in self?.load(n.path) }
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
        win.center()
        win.makeKeyAndOrderFront(nil)
        NSApp.activate(ignoringOtherApps: true)
        load(path)
    }

    func windowWillClose(_ notification: Notification) {
        request?.cancel()
    }

    // MARK: data

    private func load(_ p: String) {
        guard let cli = Paths.kraken else { infoLabel.stringValue = "The kraken tool was not found."; return }
        request?.cancel()
        spinner.startAnimation(nil)
        infoLabel.stringValue = "Reading the disk map…"
        request = runCLI(cli, Paths.cliArgs + ["disk", "usage", p, "--depth", "3", "--limit", "24", "--json"] + Paths.diskArgs, timeout: 180) { [weak self] r in
            guard let self else { return }
            self.spinner.stopAnimation(nil)
            guard r.ok, let data = r.stdout.data(using: .utf8), let json = try? JSONSerialization.jsonObject(with: data), let n = UsageNode(json) else {
                self.infoLabel.stringValue = "Could not read the map: \(r.failureReason ?? r.stdout.prefix(200).description)"
                return
            }
            self.path = n.path
            self.node = n
            self.pathLabel.stringValue = n.path == "/" ? "Kraken Disk" : "Kraken Disk" + n.path.replacingOccurrences(of: "/", with: " ▸ ")
            self.upButton.isEnabled = n.path != "/"
            self.sunburst.root = n
            self.table.reloadData()
            self.showInfo(nil)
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

    @objc private func metricChanged() {
        sunburst.onSSD = metric.selectedSegment == 1
        table.reloadData()
    }

    @objc private func openRow() {
        guard let n = node, table.clickedRow >= 0, table.clickedRow < n.children.count else { return }
        let c = n.children[table.clickedRow]
        if c.isDir { load(c.path) } else { reveal(c.kind == "file" ? c.path : n.path) }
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
        guard let n = node, let id = tableColumn?.identifier.rawValue, row < n.children.count else { return nil }
        let c = n.children[row]
        let onSSD = metric.selectedSegment == 1
        if id == "bar" {
            let b = ShareBar()
            b.fraction = c.value(onSSD) / max(1, n.value(onSSD))
            b.color = ratioColor(c.ratio, kind: c.kind)
            return b
        }
        let t = NSTextField(labelWithString: "")
        t.lineBreakMode = .byTruncatingMiddle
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
            t.textColor = ratioColor(c.ratio, kind: c.kind).blended(withFraction: 0.25, of: .labelColor) ?? .labelColor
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
