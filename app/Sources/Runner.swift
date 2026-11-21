// Runner.swift — running the Kraken CLI as a subprocess without ever blocking the UI thread.
//
// Every CLI invocation goes through `Command`: stdout and stderr are read incrementally through
// readability handlers (so a chatty command can never deadlock on a full pipe), split into lines
// and delivered on the main queue. A command can be cancelled (SIGTERM, then SIGKILL) and every
// call carries a timeout, so a wedged store or a hung mount can never freeze the menu.

import Foundation

struct CommandResult: Sendable {
    let display: String
    let exitCode: Int32
    let output: String
    /// stdout only (the CLI's machine-readable output; `output` interleaves stderr).
    var stdout: String = ""
    let timedOut: Bool
    let cancelled: Bool
    let duration: TimeInterval
    var ok: Bool { exitCode == 0 && !timedOut && !cancelled }

    /// A one-line reason suitable for an alert, or nil when the command succeeded.
    var failureReason: String? {
        if ok { return nil }
        if cancelled { return "cancelled" }
        if timedOut { return "timed out" }
        let tail = output.split(separator: "\n").suffix(3).joined(separator: "\n")
        return tail.isEmpty ? "exit code \(exitCode)" : tail
    }
}

final class Command: @unchecked Sendable {
    private let process = Process()
    private let outPipe = Pipe()
    private let errPipe = Pipe()
    private let lock = NSLock()
    private var text = ""
    private var stdoutText = ""
    private var outBuf = Data()
    private var errBuf = Data()
    private var timedOut = false
    private var cancelled = false
    private var reported = false
    let display: String

    init(exe: String, args: [String], env: [String: String] = [:], cwd: String? = nil, qos: QualityOfService? = nil) {
        process.executableURL = URL(fileURLWithPath: exe)
        // Long jobs the user waits for (scan, move) run at user-initiated priority: a menu-bar
        // app's children otherwise inherit throttled, background-like I/O.
        if let qos { process.qualityOfService = qos }
        process.arguments = args
        var e = ProcessInfo.processInfo.environment
        for (k, v) in env { e[k] = v }
        // Keep the CLI's output unbuffered-ish and free of locale surprises.
        e["LC_ALL"] = "C"
        process.environment = e
        if let cwd { process.currentDirectoryURL = URL(fileURLWithPath: cwd) }
        process.standardOutput = outPipe
        process.standardError = errPipe
        process.standardInput = FileHandle.nullDevice
        display = ([exe] + args).map(Command.quote).joined(separator: " ")
    }

    static func quote(_ s: String) -> String {
        if s.isEmpty { return "''" }
        let safe = CharacterSet(charactersIn: "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-./=:,+@%")
        return s.unicodeScalars.allSatisfy(safe.contains) ? s : "'" + s.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    /// Launches. `onLine` fires on the main queue for every complete output line;
    /// `completion` fires on the main queue exactly once.
    func run(timeout: TimeInterval = 120,
             onLine: (@MainActor (String) -> Void)? = nil,
             completion: @escaping @MainActor (CommandResult) -> Void) {
        let started = Date()
        let group = DispatchGroup()

        func attach(_ pipe: Pipe, isErr: Bool) {
            group.enter()
            let h = pipe.fileHandleForReading
            // Strong capture on purpose: the caller may discard the Command; the handlers (cleared
            // at EOF) and the group.notify block keep it alive exactly until the process is done.
            h.readabilityHandler = { fh in
                let data = fh.availableData
                if data.isEmpty {
                    fh.readabilityHandler = nil
                    group.leave()
                    return
                }
                self.ingest(data, isErr: isErr, onLine: onLine)
            }
        }
        attach(outPipe, isErr: false)
        attach(errPipe, isErr: true)

        group.enter()
        process.terminationHandler = { _ in group.leave() }

        do {
            try process.run()
        } catch {
            outPipe.fileHandleForReading.readabilityHandler = nil
            errPipe.fileHandleForReading.readabilityHandler = nil
            let r = CommandResult(display: display, exitCode: 127,
                                  output: error.localizedDescription,
                                  timedOut: false, cancelled: false, duration: 0)
            onMain { completion(r) }
            return
        }

        if timeout > 0 {
            let deadline = DispatchWorkItem { [weak self] in
                guard let self, self.process.isRunning else { return }
                self.lock.lock(); self.timedOut = true; self.lock.unlock()
                self.terminate()
            }
            DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + timeout, execute: deadline)
        }

        group.notify(queue: .global(qos: .utility)) {
            self.flushPartial(onLine: onLine)
            self.lock.lock()
            let alreadyReported = self.reported
            self.reported = true
            let out = self.text
            let so = self.stdoutText
            let to = self.timedOut
            let cx = self.cancelled
            self.lock.unlock()
            if alreadyReported { return }
            let r = CommandResult(display: self.display, exitCode: self.process.terminationStatus,
                                  output: out, stdout: so, timedOut: to, cancelled: cx,
                                  duration: Date().timeIntervalSince(started))
            onMain { completion(r) }
        }
    }

    private func ingest(_ data: Data, isErr: Bool, onLine: (@MainActor (String) -> Void)?) {
        lock.lock()
        if isErr { errBuf.append(data) } else { outBuf.append(data) }
        var lines: [String] = []
        // Split on \n and \r so the CLI's in-place progress lines still surface.
        func drain(_ buf: inout Data) {
            while let idx = buf.firstIndex(where: { $0 == 0x0a || $0 == 0x0d }) {
                let line = String(decoding: buf[buf.startIndex..<idx], as: UTF8.self)
                buf.removeSubrange(buf.startIndex...idx)
                lines.append(line)
            }
        }
        if isErr { drain(&errBuf) } else { drain(&outBuf) }
        for l in lines { text += l + "\n"; if !isErr { stdoutText += l + "\n" } }
        lock.unlock()
        guard !lines.isEmpty, let onLine else { return }
        onMain { for l in lines { onLine(l) } }
    }

    private func flushPartial(onLine: (@MainActor (String) -> Void)?) {
        lock.lock()
        var rest: [String] = []
        if !outBuf.isEmpty { stdoutText += String(decoding: outBuf, as: UTF8.self) + "\n" }
        for buf in [outBuf, errBuf] where !buf.isEmpty {
            rest.append(String(decoding: buf, as: UTF8.self))
        }
        outBuf.removeAll(); errBuf.removeAll()
        for l in rest { text += l + "\n" }
        lock.unlock()
        guard !rest.isEmpty, let onLine else { return }
        onMain { for l in rest { onLine(l) } }
    }

    var isRunning: Bool { process.isRunning }

    func cancel() {
        lock.lock(); cancelled = true; lock.unlock()
        terminate()
    }

    /// SIGINT only, no escalation: the command stops at its own safe point (`kraken move`).
    func interrupt() {
        guard process.isRunning else { return }
        lock.lock(); cancelled = true; lock.unlock()
        process.interrupt()
    }

    private func terminate() {
        guard process.isRunning else { return }
        process.terminate()
        let pid = process.processIdentifier
        DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + 3) { [weak self] in
            if let self, self.process.isRunning { kill(pid, SIGKILL) }
        }
    }
}

/// Hop to the main actor, synchronously when we are already there.
func onMain(_ body: @escaping @MainActor () -> Void) {
    if Thread.isMainThread {
        MainActor.assumeIsolated { body() }
    } else {
        DispatchQueue.main.async { MainActor.assumeIsolated { body() } }
    }
}

@discardableResult
func runCLI(_ exe: String, _ args: [String], env: [String: String] = [:], timeout: TimeInterval = 120,
            qos: QualityOfService? = nil,
            onLine: (@MainActor (String) -> Void)? = nil,
            completion: @escaping @MainActor (CommandResult) -> Void) -> Command {
    let c = Command(exe: exe, args: args, env: env, qos: qos)
    c.run(timeout: timeout, onLine: onLine, completion: completion)
    return c
}
