// StatsWindow.swift — Statistics: space, compression and health of the disk. Read-only; refreshes
// every second while data is being compressed and every 5 s otherwise while it is open (Disk.beginLive).

import AppKit

/// A two-part bar: the share of the logical size that really occupies the SSD, and the part saved.
final class SpaceBar: NSView {
    var fraction: Double = 0 { didSet { needsDisplay = true } }

    override var intrinsicContentSize: NSSize { NSSize(width: NSView.noIntrinsicMetric, height: 10) }

    override func draw(_ dirtyRect: NSRect) {
        let r = bounds
        let track = NSBezierPath(roundedRect: r, xRadius: r.height / 2, yRadius: r.height / 2)
        NSColor.systemGreen.withAlphaComponent(0.35).setFill()
        track.fill()
        let f = CGFloat(Swift.min(1, Swift.max(0, fraction)))
        guard f > 0 else { return }
        NSGraphicsContext.saveGraphicsState()
        track.addClip()
        NSColor.controlAccentColor.setFill()
        NSRect(x: r.minX, y: r.minY, width: Swift.max(r.height, r.width * f), height: r.height).fill()
        NSGraphicsContext.restoreGraphicsState()
    }
}

@MainActor
final class StatsWindow: NSObject, NSWindowDelegate {
    private static var current: StatsWindow?

    static func show() {
        if current == nil { current = StatsWindow() }
        current?.present()
    }

    static var window: NSWindow? { current?.win }

    private let win: NSWindow
    private var observer: UUID?
    private var visible = false

    private let ratioLabel = NSTextField(labelWithString: "—")
    private let summaryLabel = NSTextField(labelWithString: "")
    private let savedLabel = NSTextField(labelWithString: "")
    private let bar = SpaceBar()
    private let legend = NSTextField(labelWithString: "")
    private var values: [String: NSTextField] = [:]
    private let footer = NSTextField(labelWithString: "")

    /// (The header already says what is stored, in how much, and what that saves; the health is
    /// part of Status and shows only when something is wrong; the engine is in Preferences.)
    private let rows: [(key: String, title: String)] = [
        ("status", "Status"),
        ("files", "Files"),
        ("hot", "Compressing now"),
        ("scrub", "Last integrity check"),
        ("profile", "Profile"),
        ("media", "Media"),
    ]
    private weak var grid: NSGridView?

    private override init() {
        win = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 460, height: 440),
                       styleMask: [.titled, .closable, .miniaturizable], backing: .buffered, defer: false)
        super.init()
        win.isReleasedWhenClosed = false
        win.delegate = self
        win.contentView = build()
        fitWindow()
        win.center()
    }

    private func build() -> NSView {
        ratioLabel.font = .monospacedDigitSystemFont(ofSize: 34, weight: .semibold)
        summaryLabel.font = .systemFont(ofSize: 13, weight: .medium)
        savedLabel.font = .systemFont(ofSize: 12)
        savedLabel.textColor = .secondaryLabelColor
        for l in [summaryLabel, savedLabel] { l.lineBreakMode = .byTruncatingTail }

        let texts = NSStackView(views: [summaryLabel, savedLabel])
        texts.orientation = .vertical
        texts.alignment = .leading
        texts.spacing = 2
        let top = NSStackView(views: [ratioLabel, texts])
        top.orientation = .horizontal
        top.alignment = .centerY
        top.spacing = 14

        legend.font = .systemFont(ofSize: 11)
        legend.textColor = .secondaryLabelColor

        var gridRows: [[NSView]] = []
        for r in rows {
            let t = NSTextField(labelWithString: r.title)
            t.textColor = .secondaryLabelColor
            t.alignment = .right
            let v = NSTextField(labelWithString: "—")
            v.lineBreakMode = .byTruncatingMiddle
            v.maximumNumberOfLines = 1
            v.cell?.wraps = false
            v.isSelectable = true
            v.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
            values[r.key] = v
            gridRows.append([t, v])
        }
        let grid = NSGridView(views: gridRows)
        self.grid = grid
        grid.column(at: 0).xPlacement = .trailing
        grid.rowSpacing = 7
        grid.columnSpacing = 12
        grid.column(at: 1).width = 270

        footer.font = .systemFont(ofSize: 11)
        footer.textColor = .tertiaryLabelColor

        let stack = NSStackView(views: [top, bar, legend, grid, footer])
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 10
        stack.setCustomSpacing(6, after: bar)
        stack.setCustomSpacing(18, after: legend)
        stack.setCustomSpacing(16, after: grid)
        stack.edgeInsets = NSEdgeInsets(top: 20, left: 22, bottom: 16, right: 22)
        stack.translatesAutoresizingMaskIntoConstraints = false

        let content = NSView()
        content.addSubview(stack)
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            stack.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            stack.topAnchor.constraint(equalTo: content.topAnchor),
            stack.bottomAnchor.constraint(equalTo: content.bottomAnchor),
            bar.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -44),
            bar.heightAnchor.constraint(equalToConstant: 10),
        ])
        return content
    }

    /// Size the window to its content (a stack pinned on all sides would otherwise stretch its rows).
    private func fitWindow() {
        guard let content = win.contentView else { return }
        content.layoutSubtreeIfNeeded()
        win.setContentSize(content.fittingSize)
    }

    private func present() {
        if observer == nil { observer = Disk.shared.observe { [weak self] in self?.update() } }
        if !visible {
            visible = true
            Disk.shared.beginLive()
        }
        update()
        NSApp.activate(ignoringOtherApps: true)
        win.makeKeyAndOrderFront(nil)
    }

    private func set(_ key: String, _ text: String, note: String? = nil, color: NSColor = .labelColor) {
        guard let v = values[key] else { return }
        let para = NSMutableParagraphStyle()
        para.lineBreakMode = .byTruncatingMiddle
        let s = NSMutableAttributedString(string: text, attributes: [
            .font: NSFont.systemFont(ofSize: 13), .foregroundColor: color, .paragraphStyle: para,
        ])
        if let note, !note.isEmpty {
            s.append(NSAttributedString(string: "  " + note, attributes: [
                .font: NSFont.systemFont(ofSize: 11), .foregroundColor: NSColor.secondaryLabelColor, .paragraphStyle: para,
            ]))
        }
        v.attributedStringValue = s
    }

    private func update() {
        let d = Disk.shared
        win.title = "\(d.displayName) — Statistics"
        let s = d.status

        switch d.phase {
        case .mounted where s?.health == "repairing":
            set("status", "Repairing", note: "damaged data is being restored from parity", color: .systemOrange)
        case .mounted where s.map({ $0.health != "ok" && !$0.health.isEmpty }) == true:
            set("status", "Mounted", note: "health: " + (s?.health ?? ""), color: .systemOrange)
        case .mounted:
            set("status", "Mounted", note: s?.mountpoint.map(Paths.tildify), color: .systemGreen)
        case .starting: set("status", "Starting…", color: .systemOrange)
        case .stopped: set("status", "Not mounted", note: "Open Disk starts it")
        case .checking: set("status", "Checking…")
        case .notSetUp: set("status", "Not set up")
        case .noCLI: set("status", "kraken CLI not found", color: .systemRed)
        case .error(let e):
            set("status", s?.mounted == true ? "Mounted — error" : "Not mounted — error", note: Fmt.clip(e, 70), color: .systemRed)
        }

        guard let s else {
            ratioLabel.stringValue = "—"
            summaryLabel.stringValue = d.phaseText
            savedLabel.stringValue = ""
            bar.fraction = 0
            legend.stringValue = ""
            for r in rows where r.key != "status" { set(r.key, "—") }
            footer.stringValue = updatedText()
            return
        }

        let pct = s.logicalBytes > 0 ? s.savedBytes / s.logicalBytes * 100 : 0
        ratioLabel.stringValue = Fmt.ratio(s.ratio)
        summaryLabel.stringValue = s.logicalBytes > 0
            ? "\(Fmt.short(s.logicalBytes)) stored as \(Fmt.short(s.onDiskBytes))"
            : "The disk is empty"
        savedLabel.stringValue = s.logicalBytes > 0 ? "\(Fmt.short(s.savedBytes)) of SSD space saved (\(Int(pct.rounded())) %)" : "Files you copy onto it are compressed automatically"
        bar.fraction = s.logicalBytes > 0 ? s.onDiskBytes / s.logicalBytes : 0
        legend.attributedStringValue = legendText()

        set("files", s.files.map(Fmt.count) ?? "—")
        // Real time: data is compressed and deduplicated while it is copied; this is what is in
        // flight. plain_bytes is non-zero only for files an older version left uncompressed.
        let kept = s.plainBytes > 0 ? "; \(Fmt.short(s.plainBytes)) kept as is (would not shrink)" : ""
        if s.backlogBytes > 0 {
            let files = s.backlogFiles.map { $0 == 1 ? "1 file" : "\(Fmt.count($0)) files" } ?? "in progress"
            set("hot", Fmt.bytes(s.backlogBytes), note: files + ", as it is written" + kept, color: .controlAccentColor)
        } else {
            set("hot", "Nothing waiting", note: "everything is compressed" + kept)
        }

        if s.scrubbing {
            set("scrub", "Checking now…", note: s.lastScrub.map { "last: " + Fmt.when($0) })
        } else if let t = s.lastScrub {
            let repaired = s.lastScrubResult?.lowercased().hasPrefix("repaired") == true
            switch s.lastScrubOK {
            case true?: set("scrub", repaired ? "Repaired" : "Passed", note: Fmt.when(t), color: repaired ? .systemOrange : .systemGreen)
            case false?: set("scrub", "Problems found", note: Fmt.when(t), color: .systemRed)
            case nil: set("scrub", Fmt.when(t))
            }
            values["scrub"]?.toolTip = s.lastScrubResult
        } else {
            set("scrub", "Not run yet", note: "runs automatically when idle")
        }

        if let p = d.effectiveProfile {
            var note: String? = nil
            if d.pendingProfile != nil { note = "applying…" }
            else if s.restartPending { note = "applying…" }
            else if p == .auto, let a = s.activeProfile, let ap = DiskProfile(rawValue: a) { note = "now: " + ap.title.lowercased() }
            set("profile", p.title, note: note)
        } else {
            set("profile", s.profileRaw ?? "—")
        }

        var media: [String] = []
        if s.audioSavedBytes > 0 { media.append("audio −\(Fmt.short(s.audioSavedBytes))") }
        if s.jpegXL || s.jpegConverted > 0 {
            media.append("JPEG XL \(Fmt.count(s.jpegConverted)) of \(Fmt.count(s.jpegFiles)) photos" + (s.jpegSavedBytes > 0 ? ", −\(Fmt.short(s.jpegSavedBytes))" : ""))
        }
        let job = s.mediaJob == "converting" ? "converting photos…" : s.mediaJob == "restoring" ? "restoring photos…" : nil
        let mediaText = media.isEmpty ? (s.jpegXL ? "JPEG XL on" : "") : media.joined(separator: " · ")
        if job != nil { set("media", mediaText, note: job, color: .controlAccentColor) } else { set("media", mediaText) }
        // Only when there is something to say.
        setRowHidden("media", mediaText.isEmpty && job == nil)
        footer.stringValue = updatedText()
    }

    private func setRowHidden(_ key: String, _ hidden: Bool) {
        guard let grid, let i = rows.firstIndex(where: { $0.key == key }), grid.row(at: i).isHidden != hidden else { return }
        grid.row(at: i).isHidden = hidden
        fitWindow()
    }

    private func legendText() -> NSAttributedString {
        let s = NSMutableAttributedString()
        let f = NSFont.systemFont(ofSize: 11)
        s.append(NSAttributedString(string: "■ ", attributes: [.font: f, .foregroundColor: NSColor.controlAccentColor]))
        s.append(NSAttributedString(string: "on disk    ", attributes: [.font: f, .foregroundColor: NSColor.secondaryLabelColor]))
        s.append(NSAttributedString(string: "■ ", attributes: [.font: f, .foregroundColor: NSColor.systemGreen.withAlphaComponent(0.5)]))
        s.append(NSAttributedString(string: "saved", attributes: [.font: f, .foregroundColor: NSColor.secondaryLabelColor]))
        return s
    }

    private func updatedText() -> String {
        let every = Disk.shared.compressing ? "every second while compressing" : "every 5 seconds while this window is open"
        guard let u = Disk.shared.updated else { return "Refreshes " + every }
        let t = DateFormatter.localizedString(from: u, dateStyle: .none, timeStyle: .medium)
        return "Updated \(t) · refreshes " + every
    }

    func windowWillClose(_ notification: Notification) {
        if visible {
            visible = false
            Disk.shared.endLive()
        }
        Disk.shared.unobserve(observer)
        observer = nil
    }
}
