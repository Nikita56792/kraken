// SetupWindow.swift — first run (and "Change…" in Preferences): location, name, profile, one button.
//
// This is the only place in the app that changes the system, and it says what it installs before
// the button is pressed. It runs `kraken disk setup …`, shows progress, registers the app's login
// item, waits for the disk to mount and opens it in Finder.

import AppKit

@MainActor
final class SetupWindow: NSObject, NSWindowDelegate, NSTextFieldDelegate {
    enum Mode { case create, change }

    private static var current: SetupWindow?
    static var window: NSWindow? { current?.win }

    static func show(mode: Mode) {
        if let c = current, c.running { c.present(); return }
        current?.win.close()
        let w = SetupWindow(mode: mode)
        current = w
        w.present()
    }

    private let mode: Mode
    private let win: NSWindow
    private let locationField = NSTextField()
    private let nameField = NSTextField()
    private let profilePopup = NSPopUpButton()
    private let profileNote = NSTextField(labelWithString: "")
    private let locationNote = NSTextField(wrappingLabelWithString: "")
    private let installNote = NSTextField(wrappingLabelWithString: "")
    private let progress = NSProgressIndicator()
    private let progressLabel = NSTextField(labelWithString: "")
    private let detailsButton = NSButton(title: "Show Details", target: nil, action: nil)
    private let detailsText = NSTextView()
    private let detailsScroll = NSScrollView()
    private let cancelButton = NSButton(title: "Cancel", target: nil, action: nil)
    private let createButton = NSButton(title: "Create Disk", target: nil, action: nil)
    private var chooseButton: NSButton!
    private var setupOp: SetupOperation?
    private(set) var running = false
    private var finished = false
    private let initialStore: String
    private let initialName: String

    private init(mode: Mode) {
        self.mode = mode
        let d = Disk.shared
        initialStore = d.storePath ?? Disk.defaultStore
        initialName = mode == .change ? d.displayName : Disk.defaultName
        win = NSWindow(contentRect: NSRect(x: 0, y: 0, width: 520, height: 360),
                       styleMask: [.titled, .closable], backing: .buffered, defer: false)
        super.init()
        win.title = mode == .create ? "Set Up Kraken Disk" : "Change Kraken Disk"
        win.isReleasedWhenClosed = false
        win.delegate = self
        win.contentView = build()
        fitWindow()
        win.center()
        locationField.stringValue = Paths.tildify(initialStore)
        nameField.stringValue = initialName
        let p = d.effectiveProfile ?? .auto
        profilePopup.selectItem(at: DiskProfile.allCases.firstIndex(of: p) ?? 0)
        refreshNotes()
    }

    private func label(_ s: String) -> NSTextField {
        let l = NSTextField(labelWithString: s)
        l.alignment = .right
        return l
    }

    private func build() -> NSView {
        let title = NSTextField(labelWithString: mode == .create ? "Create your Kraken Disk" : "Change your Kraken Disk")
        title.font = .systemFont(ofSize: 17, weight: .semibold)
        let intro = NSTextField(wrappingLabelWithString: mode == .create
            ? "It works like an ordinary disk: copy files and apps onto it and they are compressed and deduplicated as they are copied. Opening them works as usual."
            : "Choose a new name or storage location. Files already on the disk are not moved or deleted.")
        intro.textColor = .secondaryLabelColor
        intro.preferredMaxLayoutWidth = 470

        for f in [locationField, nameField] {
            f.usesSingleLineMode = true
            f.cell?.wraps = false
            f.cell?.isScrollable = true
            f.delegate = self
        }
        locationField.lineBreakMode = .byTruncatingMiddle
        chooseButton = NSButton(title: "Choose…", target: self, action: #selector(chooseLocation))
        let locationRow = NSStackView(views: [locationField, chooseButton])
        locationRow.orientation = .horizontal
        locationRow.widthAnchor.constraint(equalToConstant: 370).isActive = true
        nameField.widthAnchor.constraint(equalToConstant: 220).isActive = true

        profilePopup.removeAllItems()
        for p in DiskProfile.allCases { profilePopup.addItem(withTitle: p.title) }
        profilePopup.target = self
        profilePopup.action = #selector(profileChanged)

        for n in [profileNote, locationNote] {
            n.font = .systemFont(ofSize: 11)
            n.textColor = .secondaryLabelColor
        }
        locationNote.preferredMaxLayoutWidth = 370

        let grid = NSGridView(views: [
            [label("Location:"), locationRow],
            [NSGridCell.emptyContentView, locationNote],
            [label("Name:"), nameField],
            [label("Profile:"), profilePopup],
            [NSGridCell.emptyContentView, profileNote],
        ])
        grid.column(at: 0).xPlacement = .trailing
        grid.rowSpacing = 6
        grid.columnSpacing = 10
        grid.row(at: 2).topPadding = 6
        grid.row(at: 3).topPadding = 6

        installNote.font = .systemFont(ofSize: 11)
        installNote.textColor = .secondaryLabelColor
        installNote.preferredMaxLayoutWidth = 470

        progress.style = .bar
        progress.isIndeterminate = true
        progress.controlSize = .small
        progress.isHidden = true
        progressLabel.font = .systemFont(ofSize: 11)
        progressLabel.textColor = .secondaryLabelColor
        progressLabel.lineBreakMode = .byTruncatingTail
        progressLabel.isHidden = true
        progressLabel.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)

        detailsButton.target = self
        detailsButton.action = #selector(toggleDetails)
        detailsButton.bezelStyle = .inline
        detailsButton.controlSize = .small
        detailsButton.isHidden = true

        detailsText.isEditable = false
        detailsText.font = .monospacedSystemFont(ofSize: 10, weight: .regular)
        detailsText.autoresizingMask = [.width]
        detailsScroll.documentView = detailsText
        detailsScroll.hasVerticalScroller = true
        detailsScroll.borderType = .bezelBorder
        detailsScroll.isHidden = true

        cancelButton.target = self
        cancelButton.action = #selector(cancelPressed)
        cancelButton.keyEquivalent = "\u{1b}"
        createButton.target = self
        createButton.action = #selector(createPressed)
        createButton.keyEquivalent = "\r"
        createButton.title = mode == .create ? "Create Disk" : "Apply"

        let buttons = NSStackView(views: [detailsButton, NSView(), cancelButton, createButton])
        buttons.orientation = .horizontal
        buttons.spacing = 8

        let stack = NSStackView(views: [title, intro, grid, installNote, progress, progressLabel, detailsScroll, buttons])
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 10
        stack.setCustomSpacing(16, after: intro)
        stack.setCustomSpacing(14, after: grid)
        stack.setCustomSpacing(14, after: installNote)
        stack.edgeInsets = NSEdgeInsets(top: 20, left: 24, bottom: 18, right: 24)
        stack.translatesAutoresizingMaskIntoConstraints = false

        let content = NSView()
        content.addSubview(stack)
        NSLayoutConstraint.activate([
            stack.leadingAnchor.constraint(equalTo: content.leadingAnchor),
            stack.trailingAnchor.constraint(equalTo: content.trailingAnchor),
            stack.topAnchor.constraint(equalTo: content.topAnchor),
            stack.bottomAnchor.constraint(equalTo: content.bottomAnchor),
            buttons.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -48),
            progress.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -48),
            progressLabel.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -48),
            detailsScroll.widthAnchor.constraint(equalTo: stack.widthAnchor, constant: -48),
            detailsScroll.heightAnchor.constraint(equalToConstant: 120),
            intro.widthAnchor.constraint(equalToConstant: 472),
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
        NSApp.activate(ignoringOtherApps: true)
        win.makeKeyAndOrderFront(nil)
        if !running { win.makeFirstResponder(nil) }
    }

    // MARK: Validation and notes

    private var store: String { Paths.expand(locationField.stringValue) }
    private var name: String { nameField.stringValue.trimmingCharacters(in: .whitespaces) }
    private var profile: DiskProfile { DiskProfile.allCases[Swift.max(0, profilePopup.indexOfSelectedItem)] }

    /// nil when the location is usable; otherwise why not.
    private func locationProblem() -> String? {
        let p = store
        if p.isEmpty || !p.hasPrefix("/") { return "Choose a folder." }
        let fm = FileManager.default
        if fm.fileExists(atPath: p) {
            if !Paths.isDirectory(p) { return "This is a file, not a folder." }
            if Paths.looksLikeStore(p) { return nil }
            let entries = ((try? fm.contentsOfDirectory(atPath: p)) ?? []).filter { $0 != ".DS_Store" }
            if !entries.isEmpty { return "This folder is not empty. Choose an empty folder or an existing Kraken Disk." }
        }
        return nil
    }

    private func nameProblem() -> String? {
        if name.isEmpty { return "Enter a name." }
        if name.contains("/") || name.contains(":") { return "The name cannot contain “/” or “:”." }
        return nil
    }

    private func refreshNotes() {
        profileNote.stringValue = profile.explanation
        let locProb = locationProblem()
        let nmProb = nameProblem()
        let cliProb = cliProblem()
        if let problem = locProb {
            locationNote.stringValue = problem
            locationNote.textColor = .systemRed
        } else if Paths.looksLikeStore(store) {
            locationNote.stringValue = store == initialStore && mode == .change
                ? "Where the compressed data is kept."
                : "An existing Kraken Disk was found here and will be used as is. Nothing is erased."
            locationNote.textColor = .secondaryLabelColor
        } else {
            locationNote.stringValue = "Where the compressed data is kept."
            locationNote.textColor = .secondaryLabelColor
        }
        if let n = nmProb {
            installNote.stringValue = n
            installNote.textColor = .systemRed
        } else {
            if mode == .create {
                installNote.stringValue = "Keeps the disk's data in \(Paths.tildify(store)), shows the disk as “\(name)” (the folder ~/\(name)), and mounts it automatically when you log in (LaunchAgent com.kraken.disk; you can switch to before-login mounting in Preferences). Kraken also opens at login to show statistics. Nothing else is changed; no administrator password is needed."
            } else if Disk.shared.isBootDaemon {
                installNote.stringValue = "Updates Kraken Disk to serve “\(name)” from \(Paths.tildify(store)). Boot-time mounting (LaunchDaemon) is active, so changing the storage location will ask for an administrator password."
            } else {
                installNote.stringValue = "Updates Kraken Disk (LaunchAgent com.kraken.disk) to serve “\(name)” from \(Paths.tildify(store)). No administrator password is needed."
            }
            installNote.textColor = .secondaryLabelColor
        }
        if let why = cliProb {
            installNote.stringValue = why
            installNote.textColor = .systemRed
        }
        createButton.isEnabled = !running && !finished && locProb == nil && nmProb == nil && cliProb == nil
    }

    private func cliProblem() -> String? {
        switch Disk.shared.phase {
        case .noCLI: return "The kraken command-line tool was not found, so the disk cannot be created."
        case .notSetUp(let why?): return why + " The disk cannot be created until it is updated."
        default: return nil
        }
    }

    func controlTextDidChange(_ obj: Notification) { refreshNotes() }
    @objc private func profileChanged() { refreshNotes() }

    @objc private func chooseLocation() {
        let p = NSOpenPanel()
        p.title = "Choose where Kraken Disk keeps its data"
        p.prompt = "Choose"
        p.canChooseDirectories = true
        p.canChooseFiles = false
        p.canCreateDirectories = true
        p.allowsMultipleSelection = false
        p.beginSheetModal(for: win) { r in
            onMain {
                if r == .OK, let url = p.url {
                    self.locationField.stringValue = Paths.tildify(url.path)
                    self.refreshNotes()
                }
            }
        }
    }

    @objc private func toggleDetails() {
        detailsScroll.isHidden.toggle()
        detailsButton.title = detailsScroll.isHidden ? "Show Details" : "Hide Details"
        refit()
    }

    /// Grow or shrink with the progress rows, keeping the title bar where it is.
    private func refit() {
        guard let content = win.contentView else { return }
        content.layoutSubtreeIfNeeded()
        let size = content.fittingSize
        var f = win.frame
        let newFrame = win.frameRect(forContentRect: NSRect(origin: .zero, size: size))
        f.origin.y += f.height - newFrame.height
        f.size = newFrame.size
        win.setFrame(f, display: true, animate: false)
    }

    // MARK: Running setup

    @objc private func cancelPressed() {
        if running {
            if let setupOp {
                setupOp.cancel()
                progressLabel.stringValue = "Cancelling…"
            } else {
                NSSound.beep()
            }
        } else {
            win.close()
        }
    }

    @objc private func createPressed() {
        if finished { win.close(); return }
        refreshNotes()
        guard createButton.isEnabled else { NSSound.beep(); return }
        if mode == .change {
            if store == initialStore && name == initialName && profile == Disk.shared.effectiveProfile {
                win.close()
                return
            }
            if store != initialStore, !Alerts.confirm(
                title: "Use a different location?",
                message: "Kraken Disk will be served from \(Paths.tildify(store)). The files on the current disk stay in \(Paths.tildify(initialStore)); they are not moved or deleted, but they will no longer appear on the disk.",
                actionTitle: "Change Location", destructive: false) { return }
            // Same location: rename (the path stays, links keep working, no restart) and/or a
            // live profile change — no `disk setup`. Chain rename after setProfile completes.
            if store == initialStore {
                let profileChanged = profile != Disk.shared.effectiveProfile
                let nameChanged = name != initialName
                guard profileChanged || nameChanged else { win.close(); return }
                if !nameChanged {
                    Disk.shared.setProfile(profile)
                    win.close()
                    return
                }
                running = true
                for c: NSControl in [locationField, nameField, profilePopup, chooseButton] { c.isEnabled = false }
                createButton.isEnabled = false
                cancelButton.isEnabled = false
                progressLabel.isHidden = false
                progressLabel.textColor = .secondaryLabelColor
                let newName = name
                let doRename: @MainActor () -> Void = { [weak self] in
                    guard let self else { return }
                    self.progressLabel.stringValue = "Renaming…"
                    self.refit()
                    Disk.shared.rename(newName) { [weak self] r in
                        guard let self else { return }
                        self.running = false
                        if r.ok { self.win.close(); return }
                        for c: NSControl in [self.locationField, self.nameField, self.profilePopup, self.chooseButton] { c.isEnabled = true }
                        self.createButton.isEnabled = true
                        self.cancelButton.isEnabled = true
                        self.progressLabel.textColor = .systemRed
                        self.progressLabel.stringValue = "Not renamed: \(Fmt.clip(r.failureReason ?? "unknown error", 90))"
                        self.refit()
                    }
                }
                if profileChanged {
                    progressLabel.stringValue = "Applying profile…"
                    refit()
                    Disk.shared.setProfile(profile) { _ in doRename() }
                } else {
                    doRename()
                }
                return
            }
        }

        running = true
        for c: NSControl in [locationField, nameField, profilePopup, chooseButton] { c.isEnabled = false }
        createButton.isEnabled = false
        progress.isHidden = false
        progress.startAnimation(nil)
        progressLabel.isHidden = false
        progressLabel.textColor = .secondaryLabelColor
        progressLabel.stringValue = mode == .create ? "Creating the disk…" : "Applying…"
        detailsText.string = ""
        refit()

        setupOp = Disk.shared.setup(store: store, name: name, profile: profile, onLine: { [weak self] line in
            guard let self else { return }
            let t = line.trimmingCharacters(in: .whitespaces)
            if !t.isEmpty { self.progressLabel.stringValue = t }
            self.detailsText.textStorage?.append(NSAttributedString(string: line + "\n", attributes: [
                .font: NSFont.monospacedSystemFont(ofSize: 10, weight: .regular), .foregroundColor: NSColor.labelColor,
            ]))
        }, done: { [weak self] r in
            self?.setupFinished(r)
        })
        cancelButton.isEnabled = (setupOp != nil)
    }

    private func setupFinished(_ r: CommandResult) {
        setupOp = nil
        guard r.ok else {
            running = false
            cancelButton.isEnabled = true
            progress.stopAnimation(nil)
            progress.isHidden = true
            progressLabel.textColor = .systemRed
            let lines = r.output.split(separator: "\n").map { $0.trimmingCharacters(in: .whitespaces) }.filter { !$0.isEmpty }
            let reason = lines.last(where: { $0.lowercased().hasPrefix("error") }) ?? lines.last ?? r.failureReason ?? "unknown error"
            progressLabel.stringValue = r.cancelled ? "Cancelled." : (r.timedOut ? "Setup timed out." : "Setup failed: \(Fmt.clip(reason, 90))")
            if detailsText.string.isEmpty { detailsText.string = r.output }
            detailsButton.isHidden = false
            for c: NSControl in [locationField, nameField, profilePopup, chooseButton] { c.isEnabled = true }
            createButton.title = "Try Again"
            refreshNotes()
            refit()
            return
        }

        cancelButton.isEnabled = false
        progressLabel.stringValue = "Mounting the disk…"
        let afterLogin: @MainActor () -> Void = { [weak self] in
            Disk.shared.waitUntilMounted(timeout: 60) { mounted in
                guard let self else { return }
                self.running = false
                self.finished = true
                self.cancelButton.isEnabled = true
                self.progress.stopAnimation(nil)
                self.progress.isHidden = true
                if mounted {
                    self.win.close()
                    Disk.shared.openInFinder()
                } else {
                    self.progressLabel.stringValue = "The disk is set up but not mounted yet. It appears in Finder as soon as it is ready."
                    self.cancelButton.isHidden = true
                    self.createButton.title = "Close"
                    self.createButton.isEnabled = true
                }
            }
        }
        // Start at login defaults to on after the first setup.
        if mode == .create && !LoginItem.isRegistered {
            LoginItem.enable { _, _ in afterLogin() }
        } else {
            afterLogin()
        }
    }

    #if DEBUG
    /// Test hooks only: fill the fields as a user would.
    static func testFill(location: String?, name: String?, profile: DiskProfile?) {
        guard let c = current else { return }
        if let location, !location.isEmpty { c.locationField.stringValue = location }
        if let name, !name.isEmpty { c.nameField.stringValue = name }
        if let profile, let i = DiskProfile.allCases.firstIndex(of: profile) { c.profilePopup.selectItem(at: i) }
        c.refreshNotes()
    }
    #endif

    func windowShouldClose(_ sender: NSWindow) -> Bool {
        if running {
            NSSound.beep()
            return false
        }
        return true
    }

    func windowWillClose(_ notification: Notification) {
        if SetupWindow.current === self { SetupWindow.current = nil }
    }
}
