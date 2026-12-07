// Prefs.swift — Preferences: the disk's location and name (read-only, "Change…" runs setup again),
// the profile, the JPEG XL option for photos, the engine in use & Fast Unpack (NFS), boot-time
// mounting (LaunchDaemon vs LaunchAgent), and "Start Kraken at login".

import AppKit

@MainActor
final class PreferencesWindow: NSObject, NSWindowDelegate {
    private static var current: PreferencesWindow?
    static var window: NSWindow? { current?.win }

    static func show() {
        if current == nil { current = PreferencesWindow() }
        current?.present()
    }

    private let win: NSWindow
    private var observer: UUID?
    private let locationValue = NSTextField(labelWithString: "—")
    private let nameValue = NSTextField(labelWithString: "—")
    private let changeButton = NSButton(title: "Change…", target: nil, action: nil)
    private let profilePopup = NSPopUpButton()
    private let profileNote = NSTextField(labelWithString: "")
    private let jxlCheck = NSButton(checkboxWithTitle: "Store JPEG photos as JPEG XL", target: nil, action: nil)
    private let jxlNote = NSTextField(wrappingLabelWithString: "")
    private let jxlEstimateButton = NSButton(title: "Estimate", target: nil, action: nil)
    private let jxlEstimate = NSTextField(wrappingLabelWithString: "")
    private var jxlEstimating = false
    private var estimateGeneration = 0
    private var estimateCmd: Command?
    private weak var grid: NSGridView?
    private let jxlEstimateRow = 6
    private let engineValue = NSTextField(labelWithString: "—")
    private let fastUnpackCheck = NSButton(checkboxWithTitle: "Fast unpack high-speed files on use (NFS)", target: nil, action: nil)
    private let fastUnpackNote = NSTextField(wrappingLabelWithString: "")
    private var fastUnpackBusy = false
    private var jxlBusy = false
    private let bootDaemonCheck = NSButton(checkboxWithTitle: "Mount at Mac startup (before login)", target: nil, action: nil)
    private let bootDaemonNote = NSTextField(wrappingLabelWithString: "")
    private var bootDaemonBusy = false
    private let loginCheck = NSButton(checkboxWithTitle: "Start Kraken at login", target: nil, action: nil)
    private let loginNote = NSTextField(wrappingLabelWithString: "")
    private let versionLabel = NSTextField(labelWithString: "")
    private var loginBusy = false

    private override init() {
        win = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 500, height: 260),
                       styleMask: [.titled, .closable], backing: .buffered, defer: false)
        super.init()
        win.title = "Kraken Preferences"
        win.isReleasedWhenClosed = false
        win.delegate = self
        win.contentView = build()
        fitWindow()
        win.center()
    }

    private func label(_ s: String) -> NSTextField {
        let l = NSTextField(labelWithString: s)
        l.alignment = .right
        return l
    }

    private func build() -> NSView {
        for v in [locationValue, nameValue] {
            v.isSelectable = true
            v.lineBreakMode = .byTruncatingMiddle
            v.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        }
        locationValue.widthAnchor.constraint(lessThanOrEqualToConstant: 280).isActive = true
        changeButton.target = self
        changeButton.action = #selector(change)
        let locationRow = NSStackView(views: [locationValue, changeButton])
        locationRow.orientation = .horizontal
        locationRow.spacing = 10

        profilePopup.removeAllItems()
        for p in DiskProfile.allCases { profilePopup.addItem(withTitle: p.title) }
        profilePopup.target = self
        profilePopup.action = #selector(profileChanged)
        jxlCheck.target = self
        jxlCheck.action = #selector(jxlToggled)
        jxlNote.preferredMaxLayoutWidth = 360
        jxlEstimateButton.target = self
        jxlEstimateButton.action = #selector(estimateJxl)
        jxlEstimateButton.bezelStyle = .rounded
        jxlEstimateButton.controlSize = .small
        jxlEstimateButton.font = .systemFont(ofSize: 11)
        jxlEstimateButton.toolTip = "Measure how much space the option would free (or need when turned off). Photos are only read."
        jxlEstimate.preferredMaxLayoutWidth = 360
        jxlEstimate.font = .systemFont(ofSize: 11)
        fastUnpackCheck.target = self
        fastUnpackCheck.action = #selector(fastUnpackToggled)
        fastUnpackNote.preferredMaxLayoutWidth = 360
        bootDaemonCheck.target = self
        bootDaemonCheck.action = #selector(bootDaemonToggled)
        bootDaemonNote.preferredMaxLayoutWidth = 360
        for n in [profileNote, loginNote, versionLabel, jxlNote, fastUnpackNote, bootDaemonNote] {
            n.font = .systemFont(ofSize: 11)
            n.textColor = .secondaryLabelColor
        }
        loginNote.preferredMaxLayoutWidth = 360
        versionLabel.textColor = .tertiaryLabelColor

        loginCheck.target = self
        loginCheck.action = #selector(loginToggled)

        let photosRow = NSStackView(views: [jxlCheck, jxlEstimateButton])
        photosRow.orientation = .horizontal
        photosRow.spacing = 12
        let grid = NSGridView(views: [
            [label("Location:"), locationRow],
            [label("Name:"), nameValue],
            [label("Profile:"), profilePopup],
            [NSGridCell.emptyContentView, profileNote],
            [label("Photos:"), photosRow],
            [NSGridCell.emptyContentView, jxlNote],
            [NSGridCell.emptyContentView, jxlEstimate],
            [label("Engine:"), engineValue],
            [NSGridCell.emptyContentView, fastUnpackCheck],
            [NSGridCell.emptyContentView, fastUnpackNote],
            [label("Startup:"), bootDaemonCheck],
            [NSGridCell.emptyContentView, bootDaemonNote],
            [NSGridCell.emptyContentView, loginCheck],
            [NSGridCell.emptyContentView, loginNote],
        ])
        grid.column(at: 0).xPlacement = .trailing
        grid.column(at: 0).width = 90
        grid.rowSpacing = 8
        grid.columnSpacing = 10
        grid.row(at: 2).topPadding = 10
        grid.row(at: 4).topPadding = 10
        grid.row(at: 7).topPadding = 10
        grid.row(at: 10).topPadding = 10
        grid.row(at: 12).topPadding = 6
        grid.row(at: 0).yPlacement = .center
        grid.row(at: jxlEstimateRow).isHidden = true
        self.grid = grid

        let stack = NSStackView(views: [grid, versionLabel])
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 18
        stack.edgeInsets = NSEdgeInsets(top: 22, left: 20, bottom: 16, right: 24)
        stack.translatesAutoresizingMaskIntoConstraints = false

        let content = NSView()
        content.addSubview(stack)
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            stack.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            stack.topAnchor.constraint(equalTo: content.topAnchor),
            stack.bottomAnchor.constraint(equalTo: content.bottomAnchor),
            content.widthAnchor.constraint(greaterThanOrEqualToConstant: 500),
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
        update()
        refreshLogin()
        NSApp.activate(ignoringOtherApps: true)
        win.makeKeyAndOrderFront(nil)
    }

    private func update() {
        let d = Disk.shared
        let setUp = d.phase.isSetUp
        locationValue.stringValue = d.storePath.map(Paths.tildify) ?? (setUp ? "—" : "Not set up yet")
        nameValue.stringValue = setUp ? d.displayName : "—"
        changeButton.title = setUp ? "Change…" : "Set Up…"
        let p = d.effectiveProfile
        if let p, let i = DiskProfile.allCases.firstIndex(of: p) { profilePopup.selectItem(at: i) }
        profilePopup.isEnabled = setUp && d.pendingProfile == nil
        profileNote.stringValue = d.pendingProfile != nil ? "Applying…" : (p?.explanation ?? "")
        let st = d.status
        if !jxlBusy {
            jxlCheck.state = st?.jpegXL == true ? .on : .off
            jxlCheck.isEnabled = setUp && st?.frontend != nil
        }
        jxlEstimateButton.isEnabled = setUp && st?.frontend != nil && !jxlEstimating
        switch st?.mediaJob {
        case "converting"?: jxlNote.stringValue = "Converting photos already on the disk: \(Fmt.count(st?.jpegConverted ?? 0)) of \(Fmt.count(st?.jpegFiles ?? 0))…"
        case "restoring"?: jxlNote.stringValue = "Restoring photos to standard storage: \(Fmt.count(st?.jpegPending ?? 0)) left…"
        default:
            jxlNote.stringValue = "About 20 % smaller, byte-for-byte identical when opened; a photo opens ~0.1 s slower the first time. Turning it on or off converts the photos already on the disk in the background."
        }
        engineValue.stringValue = st?.frontend == "kext" ? "Kernel extension (KrakenFS) — fastest" : st?.frontend == "nfs" ? "Compatibility (NFS) — kernel extension not loaded" : "—"
        if !fastUnpackBusy {
            fastUnpackCheck.state = st?.fastUnpackEffective == true ? .on : .off
            fastUnpackCheck.isEnabled = setUp
        }
        if st?.frontend == "kext" {
            fastUnpackNote.stringValue = "Not needed in KrakenFS kernel mode (reads already run at native speed). In NFS mode without kext, high-speed files are unpacked locally on first use and cleaned up when idle."
        } else if let fus = st?.fastUnpackStats, fus.enabled, (fus.cachedFiles > 0 || fus.hits > 0 || fus.unpacks > 0) {
            fastUnpackNote.stringValue = "In NFS mode without the kernel extension, high-speed files are unpacked locally on first use and cleaned up when idle. Cache: \(Fmt.count(fus.cachedFiles)) files (\(Fmt.short(fus.cachedBytes))), \(Fmt.count(fus.hits)) hits, \(Fmt.count(fus.unpacks)) unpacks."
        } else {
            fastUnpackNote.stringValue = "In NFS mode without the kernel extension, high-speed files are unpacked locally on first use and cleaned up automatically when idle."
        }
        if !bootDaemonBusy {
            bootDaemonCheck.state = d.isBootDaemon ? .on : .off
            bootDaemonCheck.isEnabled = setUp
        }
        if d.isBootDaemon {
            let lbl = st?.label ?? "com.kraken.disk.\(NSUserName())"
            bootDaemonNote.stringValue = "On: LaunchDaemon \(lbl) mounts the disk before login so links work right at boot."
        } else {
            bootDaemonNote.stringValue = "Off: LaunchAgent com.kraken.disk mounts the disk when you log in. Switching requires an administrator password."
        }
        let cli = d.cliVersion ?? Paths.kraken.map { "kraken at " + Paths.tildify($0) } ?? "kraken CLI not found"
        let app = Bundle.main.infoDictionary?["CFBundleVersion"] as? String ?? "?"
        versionLabel.stringValue = "\(cli) · app build \(app)"
        fitWindow()
    }

    private func refreshLogin() {
        LoginItem.state { [weak self] s in
            guard let self, !self.loginBusy else { return }
            self.loginCheck.isEnabled = true
            switch s {
            case .off:
                self.loginCheck.state = .off
                self.loginNote.stringValue = "The disk stays mounted either way. Kraken only shows its statistics."
            case .loaded:
                self.loginCheck.state = .on
                self.loginNote.stringValue = "On: LaunchAgent \(LoginItem.label) is registered and loaded."
            case .registered:
                self.loginCheck.state = .on
                self.loginNote.stringValue = "On: LaunchAgent \(LoginItem.label) is registered; it takes effect at the next login."
            case .stale(let path):
                self.loginCheck.state = .on
                self.loginNote.stringValue = "Registered for Kraken at \(Paths.tildify(path)). Turn off and on to point it at this copy."
            }
        }
    }

    @objc private func change() {
        SetupWindow.show(mode: Disk.shared.phase.isSetUp ? .change : .create)
    }

    @objc private func profileChanged() {
        let p = DiskProfile.allCases[Swift.max(0, profilePopup.indexOfSelectedItem)]
        Disk.shared.setProfile(p)
        update()
    }

    @objc private func jxlToggled() {
        let on = jxlCheck.state == .on
        let s = Disk.shared.status
        let msg = on
            ? "JPEG photos on the disk will be stored as JPEG XL: about 20 % smaller and restored byte for byte when opened. Photos already on the disk (\(Fmt.count(s?.jpegFiles ?? 0))) are converted in the background when the Mac is idle."
            : "Photos stored as JPEG XL (\(Fmt.count(s?.jpegConverted ?? 0))) are restored to standard storage in the background; the disk grows by about \(Fmt.short(s?.jpegSavedBytes ?? 0))."
        guard Alerts.confirm(title: on ? "Store photos as JPEG XL?" : "Stop using JPEG XL?", message: msg,
                             actionTitle: on ? "Turn On" : "Turn Off", destructive: false) else {
            jxlCheck.state = on ? .off : .on
            return
        }
        jxlBusy = true
        jxlCheck.isEnabled = false
        cancelEstimate()
        showEstimate(nil)
        Disk.shared.setJpegXL(on) { [weak self] ok, err in
            guard let self else { return }
            self.jxlBusy = false
            if !ok { Alerts.error("The option was not changed", err ?? "unknown error") }
            self.update()
        }
    }

    private func cancelEstimate() {
        estimateGeneration += 1
        estimateCmd?.cancel()
        estimateCmd = nil
        jxlEstimating = false
    }

    /// Photos ▸ Estimate: runs `kraken disk estimate-jpeg-xl` (reads a sample of the photos and
    /// encodes it for real; nothing on the disk changes) and says what flipping the option would do.
    @objc private func estimateJxl() {
        cancelEstimate()
        let gen = estimateGeneration
        jxlEstimating = true
        jxlEstimateButton.isEnabled = false
        showEstimate("Measuring on a sample of the photos…", color: .secondaryLabelColor)
        estimateCmd = Disk.shared.estimateJpegXL { [weak self] e, err in
            guard let self, gen == self.estimateGeneration else { return }
            self.estimateCmd = nil
            self.jxlEstimating = false
            self.update()
            guard let e else {
                self.showEstimate("Could not estimate: \(err ?? "unknown error")", color: .systemRed)
                return
            }
            // The wording depends on the option: read it fresh, not from the last poll.
            Disk.shared.refresh { [weak self] in
                guard let self, gen == self.estimateGeneration else { return }
                self.showEstimate(Self.estimateText(e, on: Disk.shared.status?.jpegXL == true), color: .labelColor)
            }
        }
    }

    static func estimateText(_ e: JxlEstimate, on: Bool) -> String {
        if e.jpegFiles == 0 { return "There are no JPEG photos on the disk: the option changes nothing yet." }
        let photos = { (n: Int) in n == 1 ? "1 photo" : "\(Fmt.count(n)) photos" }
        var s: [String] = []
        if on {
            s.append(e.convertedFiles > 0
                ? "Turning it off needs about \(Fmt.short(e.convertedSavedBytes)) more space (\(photos(e.convertedFiles)) stored as JPEG XL)."
                : "Turning it off needs no extra space: no photo is stored as JPEG XL yet.")
            if e.pendingFiles > 0, e.estSavingBytes > 0 {
                s.append("Converting the other \(photos(e.pendingFiles)) will free about \(Fmt.short(e.estSavingBytes)) more (in the background, while the Mac is on power and the disk is idle).")
            }
        } else {
            if e.pendingFiles > 0 {
                s.append("Turning it on frees about \(Fmt.short(e.estSavingBytes)) (\(photos(e.pendingFiles)), \(Fmt.short(e.pendingBytes)); measured on \(photos(e.sampledFiles))). Photos are converted in the background while the Mac is on power and the disk is idle.")
            } else {
                s.append("Turning it on frees nothing: none of the \(photos(e.jpegFiles)) can be converted.")
            }
            if e.convertedFiles > 0 {
                s.append("Photos still stored as JPEG XL (\(Fmt.count(e.convertedFiles))) save \(Fmt.short(e.convertedSavedBytes)) until they are restored.")
            }
        }
        return s.joined(separator: " ")
    }

    private func showEstimate(_ text: String?, color: NSColor = .labelColor) {
        jxlEstimate.stringValue = text ?? ""
        jxlEstimate.textColor = color
        grid?.row(at: jxlEstimateRow).isHidden = text == nil
        fitWindow()
    }

    @objc private func fastUnpackToggled() {
        let on = fastUnpackCheck.state == .on
        fastUnpackBusy = true
        fastUnpackCheck.isEnabled = false
        Disk.shared.setFastUnpack(on) { [weak self] ok, err in
            guard let self else { return }
            self.fastUnpackBusy = false
            if !ok { Alerts.error("Could not change Fast Unpack", err ?? "unknown error") }
            self.update()
        }
    }

    @objc private func bootDaemonToggled() {
        let on = bootDaemonCheck.state == .on
        let msg = on
            ? "Install a system LaunchDaemon so Kraken Disk mounts automatically at Mac startup (before you log in). macOS will ask for your administrator password, and the per-user LaunchAgent will be replaced cleanly."
            : "Switch back to a per-user LaunchAgent so Kraken Disk mounts when you log in instead of at Mac startup. macOS will ask for your administrator password."
        guard Alerts.confirm(
            title: on ? "Mount Kraken Disk at Mac startup?" : "Switch back to mounting at login?",
            message: msg,
            actionTitle: on ? "Enable at Startup" : "Switch to Login",
            destructive: false
        ) else {
            bootDaemonCheck.state = on ? .off : .on
            return
        }
        applyBootDaemon(on, force: false)
    }

    private func applyBootDaemon(_ on: Bool, force: Bool) {
        bootDaemonBusy = true
        bootDaemonCheck.isEnabled = false
        bootDaemonNote.stringValue = on ? "Installing boot LaunchDaemon…" : "Switching to per-user LaunchAgent…"
        Disk.shared.setBootDaemon(on, force: force) { [weak self] ok, cancelled, err in
            guard let self else { return }
            self.bootDaemonBusy = false
            if !ok && !cancelled {
                let reason = err ?? "unknown error"
                if on && !force && (reason.contains("in use by") || reason.contains("--force")) {
                    if Alerts.confirm(
                        title: "Kraken Disk is currently in use",
                        message: "\(reason)\n\nForce-restart the volume now to enable boot-time mounting?",
                        actionTitle: "Restart Now",
                        destructive: true
                    ) {
                        self.applyBootDaemon(true, force: true)
                        return
                    }
                } else {
                    Alerts.error("Could not change startup mounting", reason)
                }
            }
            self.update()
        }
    }

    @objc private func loginToggled() {
        let on = loginCheck.state == .on
        loginBusy = true
        loginCheck.isEnabled = false
        let done: @MainActor (Bool, String?) -> Void = { [weak self] ok, err in
            guard let self else { return }
            self.loginBusy = false
            if !ok { Alerts.error("Could not change the login setting", err ?? "unknown error") }
            self.refreshLogin()
        }
        if on { LoginItem.enable(done) } else { LoginItem.disable(done) }
    }

    func windowWillClose(_ notification: Notification) {
        cancelEstimate()
        Disk.shared.unobserve(observer)
        observer = nil
    }
}
