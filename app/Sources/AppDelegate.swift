// AppDelegate.swift — the status item and its menu. The whole interface:
//
//   ● Kraken Disk · mounted · 512 GB stored as 148 GB (3.46×)
//   ───────────────
//   Open Disk                 (Set Up Disk… before the first setup)
//   Statistics…
//   Disk Map…                 (what takes the space, how well each folder/program is compressed)
//   Free Up Space…            (what on this Mac would shrink on the disk; move it, leaving links)
//   Profile ▸                 Auto / Maximum performance / Balanced / Economy
//   ───────────────
//   Preferences…
//   Quit Kraken               (the disk stays mounted: it is served by its own LaunchAgent)
//
// The menu paints from cached state instantly; status comes from `kraken disk status --json`,
// run in the background (Disk.swift).

import AppKit

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuDelegate {
    private var statusItem: NSStatusItem!
    private let menu = NSMenu()
    private var headerItem: NSMenuItem!
    private var openItem: NSMenuItem!
    private var statsItem: NSMenuItem!
    private var mapItem: NSMenuItem!
    private var spaceItem: NSMenuItem!
    private var profileItem: NSMenuItem!
    private let profileMenu = NSMenu()
    private let headerView = MenuHeaderView()
    private var offeredSetup = false

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApp.setActivationPolicy(.accessory)
        // Folders an interrupted "Move Anyway" take-over set aside go back first (off main thread).
        DispatchQueue.global(qos: .utility).async {
            for f in SpaceWindow.restoreStaged() { NSLog("Kraken: could not put back %@", f) }
        }
        statusItem = NSStatusBar.system.statusItem(withLength: NSStatusItem.variableLength)
        statusItem.button?.toolTip = "Kraken Disk"
        buildMenu()
        statusItem.menu = menu

        Disk.shared.observe { [weak self] in self?.update() }
        Disk.shared.startPolling()
        LoginItem.repairIfMoved()
        // Finder ▸ Services ▸ "Kraken: Create Link" (Info.plist NSServices).
        NSApp.servicesProvider = LinkService.shared
        DispatchQueue.main.async {
            NSUpdateDynamicServices()
        }
        #if DEBUG
        TestHooks.install(menu: menu, profileMenu: profileMenu, statusItem: statusItem)
        #endif
        update()
    }

    /// Quitting only quits the menu-bar app. Nothing is unmounted or stopped.
    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply { .terminateNow }

    // MARK: Menu

    private func item(_ title: String, _ sel: Selector, key: String = "") -> NSMenuItem {
        let i = NSMenuItem(title: title, action: sel, keyEquivalent: key)
        i.target = self
        return i
    }

    private func buildMenu() {
        menu.autoenablesItems = false
        menu.delegate = self

        headerItem = NSMenuItem(title: "Kraken Disk", action: nil, keyEquivalent: "")
        headerItem.isEnabled = false
        headerItem.view = headerView
        menu.addItem(headerItem)
        menu.addItem(.separator())

        openItem = item("Open Disk", #selector(openDisk), key: "o")
        menu.addItem(openItem)
        statsItem = item("Statistics…", #selector(showStats), key: "i")
        menu.addItem(statsItem)
        mapItem = item("Disk Map…", #selector(showMap), key: "m")
        menu.addItem(mapItem)
        spaceItem = item("Free Up Space…", #selector(showSpace), key: "u")
        menu.addItem(spaceItem)

        profileMenu.autoenablesItems = false
        for p in DiskProfile.allCases {
            let i = item(p.title, #selector(pickProfile(_:)))
            i.representedObject = p.rawValue
            if #available(macOS 14.4, *) {
                i.subtitle = p.explanation
            } else {
                i.toolTip = p.explanation
            }
            profileMenu.addItem(i)
        }
        profileItem = NSMenuItem(title: "Profile", action: nil, keyEquivalent: "")
        profileItem.submenu = profileMenu
        menu.addItem(profileItem)

        menu.addItem(.separator())
        menu.addItem(item("Preferences…", #selector(openPreferences), key: ","))
        menu.addItem(item("Quit Kraken", #selector(quit), key: "q"))
    }

    func update() {
        let d = Disk.shared
        let head = NSMutableAttributedString()
        head.append(NSAttributedString(string: "● ", attributes: [
            .font: NSFont.menuFont(ofSize: 11), .foregroundColor: d.phaseColor,
        ]))
        head.append(NSAttributedString(string: d.displayName, attributes: [
            .font: NSFont.boldSystemFont(ofSize: NSFont.systemFontSize), .foregroundColor: NSColor.labelColor,
        ]))
        head.append(NSAttributedString(string: " · " + d.phaseText, attributes: [
            .font: NSFont.menuFont(ofSize: 0), .foregroundColor: NSColor.secondaryLabelColor,
        ]))
        headerView.set(head)
        if case .notSetUp(let why?) = d.phase { headerView.toolTip = why } else { headerView.toolTip = nil }

        let setUp = d.phase.isSetUp
        switch d.phase {
        case .notSetUp:
            openItem.title = "Set Up Disk…"
            openItem.isEnabled = true
        case .noCLI:
            openItem.title = "Open Disk"
            openItem.isEnabled = false
        default:
            openItem.title = "Open Disk"
            openItem.isEnabled = true
        }
        statsItem.isEnabled = setUp
        mapItem.isEnabled = setUp
        let hasCLI: Bool = {
            if case .noCLI = d.phase { return false }
            return Paths.kraken != nil
        }()
        spaceItem.isEnabled = setUp || hasCLI
        profileItem.isEnabled = setUp
        let current = d.effectiveProfile
        for i in profileMenu.items {
            let p = DiskProfile(rawValue: i.representedObject as? String ?? "")
            i.state = p == current ? .on : .off
            i.isEnabled = setUp && d.pendingProfile == nil
        }

        statusItem.button?.image = icon()
        statusItem.button?.toolTip = "\(d.displayName) — \(d.phaseText)"

        // First run: offer the setup sheet once per launch.
        #if DEBUG
        let autoSetupAllowed = ProcessInfo.processInfo.environment["KRAKEN_APP_NO_AUTOSETUP"] == nil
        #else
        let autoSetupAllowed = true
        #endif
        if case .notSetUp = d.phase, !offeredSetup, autoSetupAllowed {
            offeredSetup = true
            SetupWindow.show(mode: .create)
        } else if d.phase.isSetUp {
            offeredSetup = true
        }
    }

    private func icon() -> NSImage? {
        let name: String
        switch Disk.shared.phase {
        case .error, .noCLI: name = "externaldrive.badge.exclamationmark"
        case .notSetUp: name = "externaldrive.badge.plus"
        default: name = "externaldrive"
        }
        let img = NSImage(systemSymbolName: name, accessibilityDescription: "Kraken Disk")
            ?? NSImage(systemSymbolName: "externaldrive", accessibilityDescription: "Kraken Disk")
        img?.isTemplate = true
        return img
    }

    // MARK: NSMenuDelegate

    func menuWillOpen(_ menu: NSMenu) {
        guard menu === self.menu else { return }
        Disk.shared.beginInteractive()
        update()
    }

    func menuDidClose(_ menu: NSMenu) {
        guard menu === self.menu else { return }
        Disk.shared.endInteractive()
    }

    // MARK: Actions

    @objc private func openDisk() { Disk.shared.openInFinder() }
    @objc private func showStats() { StatsWindow.show() }
    @objc private func showMap() { UsageWindow.show() }
    @objc private func showSpace() { SpaceWindow.show() }
    @objc private func openPreferences() { PreferencesWindow.show() }
    @objc private func quit() { NSApp.terminate(nil) }

    @objc private func pickProfile(_ sender: NSMenuItem) {
        guard let p = DiskProfile(rawValue: sender.representedObject as? String ?? "") else { return }
        Disk.shared.setProfile(p)
    }
}

/// The status line at the top of the menu. A view (not a disabled item) so it renders in normal
/// label colours instead of the dimmed disabled style.
final class MenuHeaderView: NSView {
    private let label = NSTextField(labelWithString: "")

    init() {
        super.init(frame: NSRect(x: 0, y: 0, width: 300, height: 24))
        label.lineBreakMode = .byTruncatingTail
        label.maximumNumberOfLines = 1
        addSubview(label)
    }

    required init?(coder: NSCoder) { fatalError("not used") }

    func set(_ text: NSAttributedString) {
        label.attributedStringValue = text
        let size = label.intrinsicContentSize
        let labelWidth = min(ceil(size.width) + 4, 600)
        let width = max(240, labelWidth + 16 + 14)
        setFrameSize(NSSize(width: width, height: 24))
        label.frame = NSRect(x: 16, y: floor((24 - size.height) / 2), width: labelWidth, height: ceil(size.height))
    }
}
