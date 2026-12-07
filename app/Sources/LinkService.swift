// LinkService.swift — Finder ▸ Services ▸ "Kraken: Create Link" (NSServices in Info.plist).
//
// For every selected item, `kraken link` makes a link next to it ("Foo link.app",
// "report link.pdf") that programs and scripts follow as the original — a symbolic link to its
// absolute path — so it keeps working wherever it is moved. The new links are then selected in
// Finder, ready to be dragged where they are needed. Meant for Kraken Disk, works for any item.

import AppKit

@MainActor
final class LinkService: NSObject {
    static let shared = LinkService()
    /// Select the new links in Finder (off in automated tests).
    var reveal = true

    /// The service entry point (NSMessage "createLink": createLink:userData:error:).
    @objc func createLink(_ pboard: NSPasteboard, userData: String?, error: AutoreleasingUnsafeMutablePointer<NSString?>?) {
        let urls = (pboard.readObjects(forClasses: [NSURL.self], options: [.urlReadingFileURLsOnly: true]) as? [URL]) ?? []
        guard !urls.isEmpty else {
            error?.pointee = "Kraken: no files or folders were selected." as NSString
            return
        }
        makeLinks(urls.map(\.path), reveal: reveal)
    }

    /// Runs `kraken link --json` for `paths`; selects the new links in Finder, reports failures.
    func makeLinks(_ paths: [String], reveal: Bool = true, done: (@MainActor (CommandResult) -> Void)? = nil) {
        guard let cli = Paths.kraken else {
            Alerts.error("Could not create a link", "The kraken command-line tool was not found. Reinstall Kraken.")
            return
        }
        runCLI(cli, Paths.cliArgs + ["link", "--json", "--"] + paths, timeout: 30) { r in
            var made: [URL] = []
            var failures: [String] = []
            if let data = r.stdout.data(using: .utf8),
               let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] {
                for l in obj["links"] as? [[String: Any]] ?? [] {
                    if let p = l["link"] as? String { made.append(URL(fileURLWithPath: p)) }
                }
                for e in obj["errors"] as? [[String: Any]] ?? [] {
                    failures.append("\(e["path"] as? String ?? "?"): \(e["error"] as? String ?? "failed")")
                }
            } else if !r.ok {
                failures.append(r.failureReason ?? "failed")
            }
            NSLog("Kraken link: %d made, %d failed", made.count, failures.count)
            if reveal, !made.isEmpty {
                NSWorkspace.shared.activateFileViewerSelecting(made)
            }
            if !failures.isEmpty {
                Alerts.error(made.isEmpty ? "Could not create a link" : "Some links were not created",
                             failures.prefix(5).joined(separator: "\n"), detail: failures.count > 5 ? failures.joined(separator: "\n") : nil)
            }
            done?(r)
        }
    }
}
