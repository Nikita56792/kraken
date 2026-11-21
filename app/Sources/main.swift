// main.swift — entry point. Kraken.app is a status-item (menu-bar) app: LSUIElement in Info.plist
// keeps it out of the Dock, and `.accessory` activation policy keeps it out of the app switcher.

import AppKit

let app = NSApplication.shared
let delegate = AppDelegate()
app.delegate = delegate
app.setActivationPolicy(.accessory)
app.run()
