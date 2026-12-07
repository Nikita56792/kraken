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
    private var outLeft = false
    private var errLeft = false
    private var termLeft = false
    private var timeoutWork: DispatchWorkItem?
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

    private func leaveOut(_ group: DispatchGroup) {
        lock.lock()
        let shouldLeave = !outLeft
        outLeft = true
        lock.unlock()
        if shouldLeave {
            outPipe.fileHandleForReading.readabilityHandler = nil
            group.leave()
        }
    }

    private func leaveErr(_ group: DispatchGroup) {
        lock.lock()
        let shouldLeave = !errLeft
        errLeft = true
        lock.unlock()
        if shouldLeave {
            errPipe.fileHandleForReading.readabilityHandler = nil
            group.leave()
        }
    }

    private func leaveTerm(_ group: DispatchGroup) {
        lock.lock()
        let shouldLeave = !termLeft
        termLeft = true
        lock.unlock()
        if shouldLeave {
            group.leave()
        }
    }

    private func cancelTimeout() {
        lock.lock()
        let w = timeoutWork
        timeoutWork = nil
        lock.unlock()
        w?.cancel()
    }

    /// Launches. `onLine` fires on the main queue for every complete output line;
    /// `completion` fires on the main queue exactly once.
    func run(timeout: TimeInterval = 120,
             onLine: (@MainActor (String) -> Void)? = nil,
             completion: @escaping @MainActor (CommandResult) -> Void) {
        let started = Date()
        let group = DispatchGroup()

        group.enter() // outPipe
        group.enter() // errPipe
        group.enter() // terminationHandler

        func attach(_ pipe: Pipe, isErr: Bool) {
            let h = pipe.fileHandleForReading
            lock.lock()
            let alreadyLeft = isErr ? errLeft : outLeft
            lock.unlock()
            if alreadyLeft { return }
            // Strong capture on purpose: the caller may discard the Command; the handlers (cleared
            // at EOF or on launch failure) and the group.notify block keep it alive until done.
            h.readabilityHandler = { fh in
                let data = fh.availableData
                if data.isEmpty {
                    if isErr { self.leaveErr(group) } else { self.leaveOut(group) }
                    return
                }
                self.ingest(data, isErr: isErr, onLine: onLine)
            }
        }
        // Attach readability handlers BEFORE process.run() so a fast-exiting child can never race
        // terminationHandler/leaveOut and leave a strong self capture stranded on a closed pipe.
        attach(outPipe, isErr: false)
        attach(errPipe, isErr: true)

        process.terminationHandler = { _ in
            self.cancelTimeout()
            // If a grandchild inherited stdout/stderr FDs, give the pipes a short grace window to
            // drain EOF and then detach cleanly so we never hang waiting for an unrelated process.
            DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + 0.2) {
                self.leaveOut(group)
                self.leaveErr(group)
            }
            self.leaveTerm(group)
        }

        do {
            try process.run()
        } catch {
            process.terminationHandler = nil
            leaveOut(group)
            leaveErr(group)
            leaveTerm(group)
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
            lock.lock(); timeoutWork = deadline; lock.unlock()
            DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + timeout, execute: deadline)
        }

        group.notify(queue: .global(qos: .utility)) {
            self.cancelTimeout()
            self.lock.lock()
            let alreadyReported = self.reported
            if alreadyReported {
                self.lock.unlock()
                return
            }
            var rest: [String] = []
            if !self.outBuf.isEmpty { self.stdoutText += String(decoding: self.outBuf, as: UTF8.self) + "\n" }
            for buf in [self.outBuf, self.errBuf] where !buf.isEmpty {
                rest.append(String(decoding: buf, as: UTF8.self))
            }
            self.outBuf.removeAll(); self.errBuf.removeAll()
            for l in rest { self.text += l + "\n" }
            self.reported = true
            let out = self.text
            let so = self.stdoutText
            let to = self.timedOut
            let cx = self.cancelled
            let r = CommandResult(display: self.display, exitCode: self.process.terminationStatus,
                                  output: out, stdout: so, timedOut: to, cancelled: cx,
                                  duration: Date().timeIntervalSince(started))
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    if let onLine { for l in rest { onLine(l) } }
                    completion(r)
                }
            }
            self.lock.unlock()
        }
    }

    private func ingest(_ data: Data, isErr: Bool, onLine: (@MainActor (String) -> Void)?) {
        lock.lock()
        if reported { lock.unlock(); return }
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
        if !lines.isEmpty, let onLine {
            DispatchQueue.main.async { MainActor.assumeIsolated { for l in lines { onLine(l) } } }
        }
        lock.unlock()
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
