import Foundation

struct BackendError: LocalizedError {
    let message: String
    var errorDescription: String? { message }
}

/// Keys and defaults of the settings, kept in UserDefaults.
enum SettingKey {
    static let s2mDirectory = "s2mDirectory"
    static let s2mCommand = "s2mCommand"
    static let storeDirectory = "storeDirectory"
    static let hksDirectory = "hksDirectory"
    static let hksCommand = "hksCommand"
    static let ksRoot = "ksRoot"

    /// Everything empty: the commands are found without asking (`CommandFinder`), and a
    /// value typed in Settings overrides what is found.
    static var defaults: [String: Any] {
        [
            s2mDirectory: "", s2mCommand: "", storeDirectory: "", hksDirectory: "",
            hksCommand: "", ksRoot: "",
        ]
    }
}

/// Finds the checkout the app belongs to, if any, so no personal path is built in.
enum RepositoryFinder {
    /// The session2memory checkout this app was built in or started from: the nearest
    /// folder above the executable or the working directory that holds its sources.
    static func session2memory(
        from starts: [String] = [
            Bundle.main.bundlePath, FileManager.default.currentDirectoryPath, builtFrom,
        ]
    ) -> String? {
        for start in starts where !start.isEmpty {
            var url = URL(fileURLWithPath: start).standardizedFileURL
            while url.path != "/" {
                if isDirectory(url.appendingPathComponent("src/session2memory")) {
                    return url.path
                }
                url.deleteLastPathComponent()
            }
        }
        return nil
    }

    /// The checkout `scripts/make-app.sh` built this bundle from, so a copy of the app
    /// in /Applications still finds it. Empty for any other build.
    static var builtFrom: String {
        Bundle.main.object(forInfoDictionaryKey: "S2MBuiltFrom") as? String ?? ""
    }

    /// An HKS checkout next to the session2memory one, under its repository name.
    static func hks(beside s2m: String) -> String? {
        let candidate = URL(fileURLWithPath: s2m)
            .deletingLastPathComponent()
            .appendingPathComponent("Hybrid-Knowledge-System")
        return isDirectory(candidate.appendingPathComponent("src/hks")) ? candidate.path : nil
    }

    private static func isDirectory(_ url: URL) -> Bool {
        var directory: ObjCBool = false
        return FileManager.default.fileExists(atPath: url.path, isDirectory: &directory)
            && directory.boolValue
    }
}

private final class DataBox: @unchecked Sendable {
    var data = Data()
}

private struct DaemonRequest: Encodable, Sendable {
    let id: UInt64
    let args: [String]
}

private struct DaemonResponseID: Decodable, Sendable {
    let id: UInt64
}

enum DaemonError: Error {
    /// Failed to start or exited before ever completing a request; safe to fall back to `Shell.run`.
    case unavailable(String)
    /// The daemon stopped after having served requests; next call restarts it.
    case terminated(String)
}

/// Manages one long-lived `session2memory auto serve` subprocess speaking NDJSON over stdio.
actor PersistentConsole {
    static let shared = PersistentConsole()

    struct Config: Hashable, Sendable {
        let executablePath: String
        let directory: String
        let storeDirectory: String
        let serveArguments: [String]

        init(
            executablePath: String, directory: String, storeDirectory: String,
            serveArguments: [String] = ["auto", "serve"]
        ) {
            self.executablePath = (executablePath as NSString).expandingTildeInPath
            self.directory = (directory as NSString).expandingTildeInPath
            self.storeDirectory = (storeDirectory as NSString).expandingTildeInPath
            self.serveArguments = serveArguments
        }
    }

    private struct UnsupportedKey: Hashable, Sendable {
        let config: Config
        let modifiedAt: Date?
    }

    private var activeConfig: Config?
    private var session: DaemonSession?
    private var nextID: UInt64 = 1
    private var unsupported: Set<UnsupportedKey> = []

    /// Resolves `command` directly or relative to `directory` when it looks like a standalone
    /// binary rather than a shell command (such as `uv run session2memory`).
    static func resolveExecutable(command: String, directory: String) -> String? {
        let trimmed = command.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, !trimmed.hasPrefix("uv ") else { return nil }
        let expandedCommand = (trimmed as NSString).expandingTildeInPath
        let candidate: String
        if expandedCommand.hasPrefix("/") {
            candidate = expandedCommand
        } else if !directory.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            let expandedDir = (directory as NSString).expandingTildeInPath
            candidate = URL(fileURLWithPath: expandedDir)
                .appendingPathComponent(expandedCommand)
                .standardizedFileURL.path
        } else {
            return nil
        }
        var isDirectory: ObjCBool = false
        guard FileManager.default.fileExists(atPath: candidate, isDirectory: &isDirectory),
            !isDirectory.boolValue,
            FileManager.default.isExecutableFile(atPath: candidate)
        else {
            return nil
        }
        return candidate
    }

    /// PID of the currently running daemon, if alive. Useful for tests and diagnostics.
    func currentProcessIdentifier() -> Int32? {
        guard let session, session.isAlive else { return nil }
        return session.processIdentifier
    }

    /// Stops any active daemon process and clears the active configuration.
    func shutdown() {
        let previous = session
        session = nil
        activeConfig = nil
        previous?.stop()
    }

    /// Sends one NDJSON request and returns the raw JSON response line `Data`.
    func request(config: Config, args: [String]) async throws -> Data {
        let modDate = Self.modificationDate(of: config.executablePath)
        let unsupportedKey = UnsupportedKey(config: config, modifiedAt: modDate)
        if unsupported.contains(unsupportedKey) {
            throw DaemonError.unavailable("auto serve unavailable for \(config.executablePath)")
        }

        let currentSession = try ensureSession(for: config)
        let requestID = nextID
        nextID &+= 1
        if nextID == 0 { nextID = 1 }

        do {
            return try await currentSession.send(id: requestID, args: args)
        } catch let error as DaemonError {
            if session === currentSession {
                session = nil
                activeConfig = nil
            }
            if case .unavailable = error {
                unsupported.insert(unsupportedKey)
            }
            throw error
        }
    }

    private func ensureSession(for config: Config) throws -> DaemonSession {
        if activeConfig == config, let session, session.isAlive {
            return session
        }
        let previous = session
        session = nil
        activeConfig = nil
        previous?.stop()

        let started = try DaemonSession.start(config: config)
        activeConfig = config
        session = started
        return started
    }

    private static func modificationDate(of path: String) -> Date? {
        try? FileManager.default.attributesOfItem(atPath: path)[.modificationDate] as? Date
    }
}

private final class DaemonSession: @unchecked Sendable {
    private let process: Process
    private let stdinHandle: FileHandle
    private let stdoutHandle: FileHandle
    private let stderrHandle: FileHandle
    private let writeQueue = DispatchQueue(label: "com.session2memory.console.daemon.write")
    private let readQueue = DispatchQueue(label: "com.session2memory.console.daemon.read")
    private let stderrQueue = DispatchQueue(label: "com.session2memory.console.daemon.stderr")
    private let lock = NSLock()
    private var pending: [UInt64: CheckedContinuation<Data, Error>] = [:]
    private var closed = false
    private var hasServedResponse = false
    private var stderrData = Data()
    private let maxStderrBytes = 4096

    var processIdentifier: Int32 { process.processIdentifier }

    var isAlive: Bool {
        lock.withLock { !closed } && process.isRunning
    }

    private init(
        process: Process, stdinHandle: FileHandle, stdoutHandle: FileHandle,
        stderrHandle: FileHandle
    ) {
        self.process = process
        self.stdinHandle = stdinHandle
        self.stdoutHandle = stdoutHandle
        self.stderrHandle = stderrHandle
        startReaders()
    }

    static func start(config: PersistentConsole.Config) throws -> DaemonSession {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: config.executablePath)
        var arguments = config.serveArguments
        if !config.storeDirectory.isEmpty {
            arguments += ["--store", config.storeDirectory]
        }
        process.arguments = arguments
        if !config.directory.isEmpty {
            process.currentDirectoryURL = URL(fileURLWithPath: config.directory)
        }
        let stdinPipe = Pipe()
        let stdoutPipe = Pipe()
        let stderrPipe = Pipe()
        process.standardInput = stdinPipe
        process.standardOutput = stdoutPipe
        process.standardError = stderrPipe

        let writeFD = stdinPipe.fileHandleForWriting.fileDescriptor
        _ = fcntl(writeFD, F_SETNOSIGPIPE, 1)

        do {
            try process.run()
        } catch {
            throw DaemonError.unavailable(
                "Could not start auto serve (\(config.executablePath)): "
                    + error.localizedDescription)
        }
        return DaemonSession(
            process: process,
            stdinHandle: stdinPipe.fileHandleForWriting,
            stdoutHandle: stdoutPipe.fileHandleForReading,
            stderrHandle: stderrPipe.fileHandleForReading)
    }

    func send(id: UInt64, args: [String]) async throws -> Data {
        let payload: Data
        do {
            var encoded = try JSONEncoder().encode(DaemonRequest(id: id, args: args))
            encoded.append(0x0A)
            payload = encoded
        } catch {
            throw BackendError(
                message: "Could not encode session2memory request: \(error.localizedDescription)")
        }

        return try await withCheckedThrowingContinuation { continuation in
            let alreadyClosed = lock.withLock { () -> Bool in
                if closed { return true }
                pending[id] = continuation
                return false
            }
            if alreadyClosed {
                continuation.resume(throwing: makeExitError(detail: "daemon already stopped"))
                return
            }
            writeQueue.async { [self] in
                let isClosed = lock.withLock { closed }
                guard !isClosed else { return }
                do {
                    try stdinHandle.write(contentsOf: payload)
                } catch {
                    finishAll(detail: "write failed: \(error.localizedDescription)")
                }
            }
        }
    }

    func stop() {
        let shouldTerminate = lock.withLock { () -> Bool in
            if closed { return false }
            closed = true
            return true
        }
        guard shouldTerminate else { return }
        try? stdinHandle.close()
        if process.isRunning {
            process.terminate()
        }
        let waiters = lock.withLock { () -> [CheckedContinuation<Data, Error>] in
            let list = Array(pending.values)
            pending.removeAll()
            return list
        }
        let error = DaemonError.terminated("daemon restarted")
        for waiter in waiters {
            waiter.resume(throwing: error)
        }
    }

    private func startReaders() {
        stderrQueue.async { [self] in
            while true {
                let chunk = stderrHandle.availableData
                if chunk.isEmpty { break }
                lock.withLock {
                    stderrData.append(chunk)
                    if stderrData.count > maxStderrBytes {
                        stderrData.removeFirst(stderrData.count - maxStderrBytes)
                    }
                }
            }
        }

        readQueue.async { [self] in
            var buffer = Data()
            while true {
                let chunk = stdoutHandle.availableData
                if chunk.isEmpty { break }
                buffer.append(chunk)
                while let newlineIndex = buffer.firstIndex(of: 0x0A) {
                    let lineData = buffer.subdata(in: buffer.startIndex..<newlineIndex)
                    buffer.removeSubrange(buffer.startIndex...newlineIndex)
                    handleLine(lineData)
                }
            }
            let tail = buffer.trimmingCharacters(in: .whitespacesAndNewlines)
            if !tail.isEmpty {
                handleLine(tail)
            }
            process.waitUntilExit()
            let detail = stderrTail()
            let statusNote = "exit \(process.terminationStatus)"
            finishAll(detail: detail.isEmpty ? statusNote : "\(statusNote): \(detail)")
        }
    }

    private func handleLine(_ lineData: Data) {
        let trimmed = lineData.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty,
            let header = try? JSONDecoder().decode(DaemonResponseID.self, from: trimmed)
        else {
            return
        }
        let continuation = lock.withLock { () -> CheckedContinuation<Data, Error>? in
            hasServedResponse = true
            return pending.removeValue(forKey: header.id)
        }
        continuation?.resume(returning: trimmed)
    }

    private func finishAll(detail: String) {
        let (waiters, servedBefore) = lock.withLock {
            () -> ([CheckedContinuation<Data, Error>], Bool) in
            closed = true
            let list = Array(pending.values)
            pending.removeAll()
            return (list, hasServedResponse)
        }
        try? stdinHandle.close()
        let error: Error = servedBefore
            ? DaemonError.terminated(detail)
            : DaemonError.unavailable("auto serve exited (\(detail))")
        for waiter in waiters {
            waiter.resume(throwing: error)
        }
    }

    private func makeExitError(detail: String) -> Error {
        let servedBefore = lock.withLock { hasServedResponse }
        return servedBefore
            ? DaemonError.terminated(detail)
            : DaemonError.unavailable(detail)
    }

    private func stderrTail() -> String {
        let data = lock.withLock { stderrData }
        return (String(data: data, encoding: .utf8) ?? "")
            .trimmingCharacters(in: .whitespacesAndNewlines)
    }
}

private extension Data {
    func trimmingCharacters(in set: CharacterSet) -> Data {
        guard let text = String(data: self, encoding: .utf8) else { return self }
        return text.trimmingCharacters(in: set).data(using: .utf8) ?? self
    }
}

struct ShellResult {
    let status: Int32
    let output: String
    let errors: String
}

enum Shell {
    /// Single-quote a value for zsh.
    static func quote(_ value: String) -> String {
        "'" + value.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    /// Run a command line in a login shell, so PATH is the one the terminal has (uv, mise).
    static func run(_ command: String, directory: String) async throws -> ShellResult {
        try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                let process = Process()
                process.executableURL = URL(fileURLWithPath: "/bin/zsh")
                process.arguments = ["-lc", command]
                let expanded = (directory as NSString).expandingTildeInPath
                if !expanded.isEmpty {
                    process.currentDirectoryURL = URL(fileURLWithPath: expanded)
                }
                let outputPipe = Pipe()
                let errorPipe = Pipe()
                process.standardOutput = outputPipe
                process.standardError = errorPipe
                do {
                    try process.run()
                } catch {
                    continuation.resume(
                        throwing: BackendError(
                            message: "Could not start the command in \(expanded): "
                                + error.localizedDescription))
                    return
                }
                // Both pipes are drained while the process runs; a full pipe would block it.
                let errorBox = DataBox()
                let group = DispatchGroup()
                group.enter()
                DispatchQueue.global(qos: .utility).async {
                    errorBox.data = errorPipe.fileHandleForReading.readDataToEndOfFile()
                    group.leave()
                }
                let outputData = outputPipe.fileHandleForReading.readDataToEndOfFile()
                group.wait()
                process.waitUntilExit()
                continuation.resume(
                    returning: ShellResult(
                        status: process.terminationStatus,
                        output: String(data: outputData, encoding: .utf8) ?? "",
                        errors: String(data: errorBox.data, encoding: .utf8) ?? ""))
            }
        }
    }
}

/// Talks to the two command lines. It holds no state; settings are read at each call.
struct Backend {
    let s2mDirectory: String
    let s2mCommand: String
    let storeDirectory: String
    let hksDirectory: String
    let hksCommand: String
    let ksRoot: String
    /// False when no `ks` was found: a query then says how to get one.
    var hksFound = true

    /// The commands as last found (`AppState.detect`), with the settings that are not
    /// found automatically. Before the first check, what Settings holds is used as is.
    static func current() -> Backend {
        let defaults = UserDefaults.standard
        func value(_ key: String) -> String {
            (defaults.string(forKey: key) ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
        }
        let s2m = Detected.shared.s2m
        let hks = Detected.shared.hks
        let s2mCommand = value(SettingKey.s2mCommand)
        let hksCommand = value(SettingKey.hksCommand)
        return Backend(
            s2mDirectory: s2m?.directory ?? value(SettingKey.s2mDirectory),
            s2mCommand: s2m?.command ?? (s2mCommand.isEmpty ? "uv run session2memory" : s2mCommand),
            storeDirectory: value(SettingKey.storeDirectory),
            hksDirectory: hks?.directory ?? value(SettingKey.hksDirectory),
            hksCommand: hks?.command ?? (hksCommand.isEmpty ? "uv run ks" : hksCommand),
            ksRoot: value(SettingKey.ksRoot),
            hksFound: hks != nil || !Detected.shared.checked)
    }

    // MARK: session2memory

    private func console<T: Decodable>(_ arguments: [String]) async throws -> T {
        let data: Data
        if let executable = PersistentConsole.resolveExecutable(
            command: s2mCommand, directory: s2mDirectory)
        {
            let config = PersistentConsole.Config(
                executablePath: executable,
                directory: s2mDirectory,
                storeDirectory: storeDirectory)
            do {
                data = try await PersistentConsole.shared.request(config: config, args: arguments)
            } catch let error as DaemonError {
                switch error {
                case .unavailable:
                    data = try await runOneShotConsole(arguments)
                case .terminated(let message):
                    throw BackendError(message: "session2memory daemon stopped (\(message))")
                }
            }
        } else {
            data = try await runOneShotConsole(arguments)
        }
        return try decodeEnvelope(data)
    }

    private func runOneShotConsole(_ arguments: [String]) async throws -> Data {
        var parts = [s2mCommand, "auto", "console"] + arguments.map(Shell.quote)
        if !storeDirectory.isEmpty {
            parts += ["--store", Shell.quote((storeDirectory as NSString).expandingTildeInPath)]
        }
        let result = try await Shell.run(parts.joined(separator: " "), directory: s2mDirectory)
        guard let data = lastJSONLine(result.output) else {
            throw BackendError(message: failureText(result, what: "session2memory"))
        }
        return data
    }

    private func decodeEnvelope<T: Decodable>(_ data: Data) throws -> T {
        let envelope: Envelope<T>
        do {
            envelope = try JSONDecoder().decode(Envelope<T>.self, from: data)
        } catch {
            throw BackendError(
                message: "Unexpected answer from session2memory: \(error.localizedDescription)")
        }
        if envelope.ok, let payload = envelope.data {
            return payload
        }
        throw BackendError(message: envelope.error ?? "session2memory reported a failure")
    }

    func overview() async throws -> Overview { try await console(["overview"]) }

    func projects() async throws -> [Project] { try await console(["projects"]) }

    func memories(project: String, status: String) async throws -> [Memory] {
        try await console(["memories", "--project", project, "--status", status])
    }

    /// Every workspace's memory of one scope: coding to read by topic, openclaw by agent.
    func memories(scope: String, status: String) async throws -> [Memory] {
        try await console(["memories", "--scope", scope, "--status", status])
    }

    func memory(id: String) async throws -> MemoryDetail {
        try await console(["memory", "--id", id])
    }

    /// Memory whose text holds every word of `query`, in one workspace or (nil) in all.
    func search(
        query: String, project: String?, status: String, scope: String = ""
    ) async throws -> [Memory] {
        try await console(
            Self.searchArguments(query: query, project: project, status: status, scope: scope))
    }

    /// How many search results are asked for; as many shown means there may be more.
    static let searchLimit = 500

    static func searchArguments(
        query: String, project: String?, status: String, scope: String = ""
    ) -> [String] {
        var arguments = [
            "search", "--query", query, "--status", status, "--limit", String(searchLimit),
        ]
        if let project, !project.isEmpty { arguments += ["--project", project] }
        if !scope.isEmpty { arguments += ["--scope", scope] }
        return arguments
    }

    func sessions(
        project: String?, tool: String?, scope: String = "", query: String = "",
        pendingOnly: Bool = false, limit: Int
    ) async throws -> [SessionSummary] {
        try await console(
            Self.sessionsArguments(
                project: project, tool: tool, scope: scope, query: query,
                pendingOnly: pendingOnly, limit: limit))
    }

    static func sessionsArguments(
        project: String?, tool: String?, scope: String = "", query: String, pendingOnly: Bool,
        limit: Int
    ) -> [String] {
        var arguments = ["sessions", "--limit", String(limit)]
        if let project, !project.isEmpty { arguments += ["--project", project] }
        if let tool, !tool.isEmpty { arguments += ["--tool", tool] }
        if !scope.isEmpty { arguments += ["--scope", scope] }
        let words = query.trimmingCharacters(in: .whitespacesAndNewlines)
        if !words.isEmpty { arguments += ["--query", words] }
        if pendingOnly { arguments.append("--pending") }
        return arguments
    }

    func session(key: String) async throws -> SessionDetail {
        try await console(["session", "--key", key])
    }

    func runs(limit: Int) async throws -> [RunRecord] {
        try await console(["runs", "--limit", String(limit)])
    }

    func retire(id: String, reason: String) async throws -> MemoryDetail {
        try await console(["retire", "--id", id, "--reason", reason])
    }

    func restore(id: String, reason: String) async throws -> MemoryDetail {
        try await console(["restore", "--id", id, "--reason", reason])
    }

    /// Reword an active memory; the answer is the new entry, the old one is superseded.
    func edit(id: String, text: String, reason: String) async throws -> MemoryDetail {
        try await console(["edit", "--id", id, "--text", text, "--reason", reason])
    }

    /// Write a memory by hand, under a topic.
    func add(topic: String, kind: String, text: String, reason: String) async throws
        -> MemoryDetail
    {
        try await console(
            ["add", "--topic", topic, "--kind", kind, "--text", text, "--reason", reason])
    }

    // MARK: topics

    func topics(scope: String) async throws -> [Topic] {
        try await console(["topics", "--scope", scope])
    }

    /// File a memory under another topic.
    func move(id: String, topic: String, reason: String) async throws -> MemoryDetail {
        try await console(["move", "--id", id, "--topic", topic, "--reason", reason])
    }

    func addTopic(name: String, description: String, scope: String) async throws -> Topic {
        try await console(Self.topicArguments(
            ["topic-add", "--scope", scope], name: name, description: description))
    }

    func editTopic(id: String, name: String, description: String) async throws -> Topic {
        try await console(Self.topicArguments(
            ["topic-edit", "--topic", id], name: name, description: description))
    }

    /// Move everything filed under `id` to `into`; the emptied topic goes.
    func mergeTopic(id: String, into: String, reason: String) async throws -> Topic {
        try await console(["topic-merge", "--topic", id, "--into", into, "--reason", reason])
    }

    static func topicArguments(_ base: [String], name: String, description: String) -> [String] {
        base + ["--name", name, "--description", description]
    }

    /// Have the next run curate the session again.
    func requeue(key: String) async throws -> SessionDetail {
        try await console(["requeue", "--key", key])
    }

    /// Take the session out of the curation queue.
    func skip(key: String) async throws -> SessionDetail {
        try await console(["skip", "--key", key])
    }

    // MARK: HKS

    func query(_ question: String) async throws -> QueryResponse {
        guard hksFound else {
            throw BackendError(
                message: "HKS (`ks`) was not found. Install it in Terminal with: "
                    + CommandFinder.hksInstall
                    + " — then press Check Again in Settings. Queries are optional; the rest of the app does not need it."
            )
        }
        var command = ""
        if !ksRoot.isEmpty {
            command += "KS_ROOT=" + Shell.quote((ksRoot as NSString).expandingTildeInPath) + " "
        }
        command += hksCommand + " query " + Shell.quote(question) + " --writeback=no"
        let result = try await Shell.run(command, directory: hksDirectory)
        guard let start = result.output.firstIndex(of: "{"),
            let data = String(result.output[start...]).data(using: .utf8)
        else {
            throw BackendError(message: failureText(result, what: "ks"))
        }
        do {
            return try JSONDecoder().decode(QueryResponse.self, from: data)
        } catch {
            throw BackendError(message: "Unexpected answer from ks: \(error.localizedDescription)")
        }
    }

    // MARK: helpers

    /// The console prints exactly one JSON object; anything before it is tool chatter.
    private func lastJSONLine(_ output: String) -> Data? {
        let lines = output.split(separator: "\n").map(String.init)
        guard let line = lines.last(where: { $0.hasPrefix("{") }) else { return nil }
        return line.data(using: .utf8)
    }

    private func failureText(_ result: ShellResult, what: String) -> String {
        let detail = result.errors.trimmingCharacters(in: .whitespacesAndNewlines)
        let tail = String(detail.suffix(600))
        if tail.isEmpty {
            return "\(what) gave no answer (exit \(result.status)). Check the folder and command in Settings."
        }
        return "\(what) failed (exit \(result.status)): \(tail)"
    }
}
