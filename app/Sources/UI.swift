// UI.swift — the few modal alerts the app needs (errors, and one confirmation in setup).

import AppKit

// MARK: - Alerts

@MainActor
enum Alerts {
    /// A confirmation that states plainly what is about to happen.
    /// Returns true when the user picks the action button. The safe choice is always the default.
    static func confirm(title: String, message: String, actionTitle: String, destructive: Bool = true) -> Bool {
        NSApp.activate(ignoringOtherApps: true)
        let a = NSAlert()
        a.alertStyle = destructive ? .warning : .informational
        a.messageText = title
        a.informativeText = message
        let action = a.addButton(withTitle: actionTitle)
        a.addButton(withTitle: "Cancel")
        if destructive, #available(macOS 11.0, *) { action.hasDestructiveAction = true }
        // Cancel is the default (Return) so a stray Return never applies anything.
        a.buttons[1].keyEquivalent = "\r"
        a.buttons[0].keyEquivalent = ""
        return a.runModal() == .alertFirstButtonReturn
    }

    static func info(_ title: String, _ message: String) {
        NSApp.activate(ignoringOtherApps: true)
        let a = NSAlert()
        a.alertStyle = .informational
        a.messageText = title
        a.informativeText = message
        a.addButton(withTitle: "OK")
        a.runModal()
    }

    static func error(_ title: String, _ message: String, detail: String? = nil) {
        NSApp.activate(ignoringOtherApps: true)
        let a = NSAlert()
        a.alertStyle = .critical
        a.messageText = title
        a.informativeText = message
        a.addButton(withTitle: "OK")
        if let detail, !detail.isEmpty {
            let tv = NSTextView(frame: NSRect(x: 0, y: 0, width: 460, height: 120))
            tv.isEditable = false
            tv.font = .monospacedSystemFont(ofSize: 11, weight: .regular)
            tv.string = detail
            let sv = NSScrollView(frame: tv.frame)
            sv.documentView = tv
            sv.hasVerticalScroller = true
            sv.borderType = .bezelBorder
            a.accessoryView = sv
        }
        a.runModal()
    }
}
