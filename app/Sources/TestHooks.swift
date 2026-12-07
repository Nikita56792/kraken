// TestHooks.swift — a tiny automation surface for smoke tests and screenshots.
//
// Completely inert unless the app is launched with KRAKEN_APP_TESTHOOKS=<file>. The app then polls
// that file four times a second; its first line is "<seq> <command>", and each new seq runs once:
//   menu | profile                 open the status menu / the Profile submenu (closes after KRAKEN_APP_TESTHOLD s, default 8)
//   stats | map | space | prefs | setup | change   open a window
//   spacescan | spacecheck:<text>  Free Up Space: scan / tick the movable items whose path contains text
//   setupfill:<location>|<name>|<profile>   fill the setup window
//   press:<button title>           press a button in the key window ("Create Disk", "Apply", "Close", …)
//   setprofile:<auto|max|balanced|eco>   open | refresh | login:on | login:off
//   alert:ok | alert:cancel        answer the front-most modal alert
//   link:<path>[|<path>…]          Finder service "Kraken: Create Link" on these items (no Finder reveal)
//   ownscript:<path>[|<path>…]     Move Anyway's take-over script without admin rights (quoting check)
//   shot:<png>                     capture the app's key window
//   shotmenu:<png>                 capture the app's open menu(s)
//   quit
// Nothing here bypasses a confirmation: confirmations are answered explicitly with alert:ok.

import AppKit

#if DEBUG
@MainActor
enum TestHooks {
    private static weak var menu: NSMenu?
    private static weak var profileMenu: NSMenu?
    private static weak var statusItem: NSStatusItem?
    private static var closeTimer: Timer?
    private static var commandFile = ""
    private static var pollTimer: Timer?
    private static var lastSeq = ""

    static func install(menu: NSMenu, profileMenu: NSMenu, statusItem: NSStatusItem) {
        guard let file = ProcessInfo.processInfo.environment["KRAKEN_APP_TESTHOOKS"], !file.isEmpty else { return }
        self.menu = menu
        self.profileMenu = profileMenu
        self.statusItem = statusItem
        commandFile = file
        // A run-loop timer in the common modes keeps firing inside NSAlert.runModal() and menu tracking.
        let t = Timer(timeInterval: 0.25, target: TestHookTimerTarget.shared, selector: #selector(TestHookTimerTarget.poll),
                      userInfo: nil, repeats: true)
        RunLoop.main.add(t, forMode: .common)
        pollTimer = t
        NSLog("Kraken test hooks armed: %@", file)
    }

    fileprivate static func poll() {
        guard let text = try? String(contentsOfFile: commandFile, encoding: .utf8),
              let first = text.split(separator: "\n").first else { return }
        let parts = first.split(separator: " ", maxSplits: 1).map(String.init)
        guard parts.count == 2, parts[0] != lastSeq else { return }
        lastSeq = parts[0]
        let cmd = parts[1].trimmingCharacters(in: .whitespacesAndNewlines)
        // Run from the run loop, not inside the timer callback: a modal would otherwise block polling.
        RunLoop.main.perform(inModes: [.common]) {
            MainActor.assumeIsolated { perform(cmd) }
        }
    }

    private static func perform(_ cmd: String) {
        NSLog("Kraken test hook: %@", cmd)
        let parts = cmd.split(separator: ":", maxSplits: 1).map(String.init)
        let verb = parts.first ?? ""
        let arg = parts.count > 1 ? parts[1] : ""
        let hold = Double(ProcessInfo.processInfo.environment["KRAKEN_APP_TESTHOLD"] ?? "") ?? 8

        switch verb {
        case "menu":
            guard let statusItem, let menu, let frame = statusItem.button?.window?.frame else { return }
            scheduleClose(menu, after: hold)
            NSApp.activate(ignoringOtherApps: true)
            // Screen coordinates: the menu's top-left corner just under the status item, as a click would place it.
            menu.popUp(positioning: nil, at: NSPoint(x: frame.minX, y: frame.minY - 2), in: nil)
        case "profile":
            guard let profileMenu else { return }
            scheduleClose(profileMenu, after: hold)
            NSApp.activate(ignoringOtherApps: true)
            let screen = NSScreen.main?.visibleFrame ?? .zero
            profileMenu.popUp(positioning: nil, at: NSPoint(x: screen.maxX - 460, y: screen.maxY - 4), in: nil)
        case "stats": StatsWindow.show()
        case "map": UsageWindow.show()
        case "space": SpaceWindow.show()
        case "spacescan": SpaceWindow.testScan()
        case "spacecheck": SpaceWindow.testCheck(arg)
        case "prefs": PreferencesWindow.show()
        case "setup": SetupWindow.show(mode: .create)
        case "change": SetupWindow.show(mode: .change)
        case "setupfill":
            let f = arg.split(separator: "|", omittingEmptySubsequences: false).map(String.init)
            SetupWindow.testFill(location: f.first, name: f.count > 1 ? f[1] : nil,
                                 profile: f.count > 2 ? DiskProfile(rawValue: f[2]) : nil)
        case "press":
            guard let win = NSApp.keyWindow ?? NSApp.windows.first(where: { $0.isVisible && $0.level == .normal }),
                  let b = findButton(arg, in: win.contentView) else { NSLog("Kraken test hook: no button %@", arg); return }
            b.performClick(nil)
        case "setprofile":
            if let p = DiskProfile(rawValue: arg) { Disk.shared.setProfile(p) }
        case "open": Disk.shared.openInFinder()
        case "refresh": Disk.shared.refresh()
        case "login":
            let done: @MainActor (Bool, String?) -> Void = { ok, err in NSLog("Kraken test hook: login %@ -> %d %@", arg, ok ? 1 : 0, err ?? "") }
            if arg == "on" { LoginItem.enable(done) } else { LoginItem.disable(done) }
        case "alert":
            NSApp.stopModal(withCode: arg == "ok" ? .alertFirstButtonReturn : .alertSecondButtonReturn)
        case "shot":
            let win = NSApp.modalWindow ?? NSApp.keyWindow ?? NSApp.windows.filter { $0.isVisible && $0.level == .normal }.last
            guard let win else { NSLog("Kraken test hook: no window to capture"); return }
            capture(["-l", String(win.windowNumber)], to: arg)
        case "shotmenu":
            captureMenus(to: arg)
        case "ownscript":
            // The take-over script of "Move Anyway", run WITHOUT administrator privileges (chown
            // to oneself: a no-op), to check its quoting on these paths.
            let paths = arg.split(separator: "|").map(String.init)
            Task {
                let r = await SpaceWindow.takeOwnership(paths, admin: false)
                NSLog("Kraken test hook: ownscript ok %d cancelled %d %@", r.ok ? 1 : 0, r.cancelled ? 1 : 0, r.message ?? "")
            }
        case "link":
            // The Finder service entry point, fed like Finder does: file URLs on a pasteboard.
            let pb = NSPasteboard(name: NSPasteboard.Name("com.kraken.app.test-\(getpid())"))
            pb.clearContents()
            pb.writeObjects(arg.split(separator: "|").map { URL(fileURLWithPath: String($0)) as NSURL })
            LinkService.shared.reveal = false
            LinkService.shared.createLink(pb, userData: nil, error: nil)
        case "quit":
            NSApp.terminate(nil)
        default:
            NSLog("Kraken test hook: unknown command %@", cmd)
        }
    }

    private static func findButton(_ title: String, in view: NSView?) -> NSButton? {
        guard let view else { return nil }
        if let b = view as? NSButton, b.title == title, !b.isHidden { return b }
        for sub in view.subviews { if let b = findButton(title, in: sub) { return b } }
        return nil
    }

    private static func capture(_ args: [String], to png: String) {
        runCLI("/usr/sbin/screencapture", ["-x", "-o"] + args + [png], timeout: 20) { r in
            NSLog("Kraken test hook: shot -> %@ (exit %d)", png, r.exitCode)
        }
    }

    /// The app's on-screen menu windows (pop-up menu level); one → by window id, several → their union.
    private static func captureMenus(to png: String) {
        guard let info = CGWindowListCopyWindowInfo([.optionOnScreenOnly], kCGNullWindowID) as? [[String: Any]] else { return }
        let pid = Int(getpid())
        var rects: [(Int, CGRect)] = []
        for w in info {
            guard (w[kCGWindowOwnerPID as String] as? Int) == pid,
                  let layer = w[kCGWindowLayer as String] as? Int, layer >= 100,
                  let id = w[kCGWindowNumber as String] as? Int,
                  let b = w[kCGWindowBounds as String] as? [String: Any],
                  let r = CGRect(dictionaryRepresentation: b as CFDictionary), r.width > 40, r.height > 20 else { continue }
            rects.append((id, r))
        }
        guard !rects.isEmpty else { NSLog("Kraken test hook: no menu on screen"); return }
        if rects.count == 1 {
            capture(["-l", String(rects[0].0)], to: png)
        } else {
            let u = rects.map(\.1).reduce(rects[0].1) { $0.union($1) }.insetBy(dx: -8, dy: -8)
            capture(["-R", "\(Int(u.minX)),\(Int(u.minY)),\(Int(u.width)),\(Int(u.height))"], to: png)
        }
    }

    private static weak var menuToClose: NSMenu?

    private static func scheduleClose(_ m: NSMenu, after: TimeInterval) {
        closeTimer?.invalidate()
        menuToClose = m
        let t = Timer(timeInterval: after, target: TestHookTimerTarget.shared, selector: #selector(TestHookTimerTarget.fire),
                      userInfo: nil, repeats: false)
        RunLoop.main.add(t, forMode: .common)
        closeTimer = t
    }

    fileprivate static func closeNow() { menuToClose?.cancelTracking() }
}

@MainActor
private final class TestHookTimerTarget: NSObject {
    static let shared = TestHookTimerTarget()
    @objc func fire() { TestHooks.closeNow() }
    @objc func poll() { TestHooks.poll() }
}
#endif
