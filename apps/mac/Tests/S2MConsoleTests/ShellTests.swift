import XCTest

@testable import S2MConsole

final class ShellTests: XCTestCase {
    func testQuoteWrapsInSingleQuotes() {
        XCTAssertEqual(Shell.quote("plain"), "'plain'")
        XCTAssertEqual(Shell.quote(""), "''")
        XCTAssertEqual(Shell.quote("two words $HOME `id`"), "'two words $HOME `id`'")
    }

    func testQuoteEscapesSingleQuote() {
        XCTAssertEqual(Shell.quote("it's"), "'it'\\''s'")
    }

    /// What zsh hands to the command is the value itself, whatever it holds.
    func testQuotedValueSurvivesTheShell() async throws {
        let value = "a 'b' \"c\" $HOME; echo x \\ 中文"
        let result = try await Shell.run("printf %s " + Shell.quote(value), directory: "")
        XCTAssertEqual(result.status, 0)
        XCTAssertEqual(result.output, value)
    }
}

final class RepositoryFinderTests: XCTestCase {
    func testFindsTheCheckoutAboveAStartingFolder() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("s2m-finder-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: root) }
        let s2m = root.appendingPathComponent("checkout")
        let deep = s2m.appendingPathComponent("apps/mac/.build/debug")
        let hks = root.appendingPathComponent("Hybrid-Knowledge-System")
        for folder in [
            s2m.appendingPathComponent("src/session2memory"), deep,
            hks.appendingPathComponent("src/hks"),
        ] {
            try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        }

        let found = try XCTUnwrap(RepositoryFinder.session2memory(from: [deep.path]))
        XCTAssertEqual(
            URL(fileURLWithPath: found).resolvingSymlinksInPath(), s2m.resolvingSymlinksInPath())
        XCTAssertEqual(
            RepositoryFinder.hks(beside: found).map {
                URL(fileURLWithPath: $0).resolvingSymlinksInPath()
            }, hks.resolvingSymlinksInPath())
        XCTAssertNil(RepositoryFinder.session2memory(from: [root.path]))
        XCTAssertNil(RepositoryFinder.hks(beside: root.appendingPathComponent("alone/checkout").path))
    }
}

final class CommandFinderTests: XCTestCase {
    func testPrefersRustBinaryInCheckoutWhenExecutable() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("s2m-command-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: root) }
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)

        let fallback = CommandFinder.choose(
            savedCommand: "", savedDirectory: "", name: "session2memory",
            checkout: root.path, installed: false)
        XCTAssertEqual(
            fallback,
            CommandChoice(
                command: "uv run session2memory", directory: root.path, source: .checkout))

        let rustBinary = root.appendingPathComponent("rust/target/release/session2memory")
        try FileManager.default.createDirectory(
            at: rustBinary.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data("#!/bin/sh\n".utf8).write(to: rustBinary)
        try FileManager.default.setAttributes(
            [.posixPermissions: 0o755], ofItemAtPath: rustBinary.path)

        let preferred = CommandFinder.choose(
            savedCommand: "", savedDirectory: "", name: "session2memory",
            checkout: root.path, installed: false)
        XCTAssertEqual(
            preferred,
            CommandChoice(
                command: "./rust/target/release/session2memory",
                directory: root.path, source: .checkout))

        let hks = CommandFinder.choose(
            savedCommand: "", savedDirectory: "", name: "ks",
            checkout: root.path, installed: false)
        XCTAssertEqual(
            hks,
            CommandChoice(command: "uv run ks", directory: root.path, source: .checkout))
    }
}

final class PersistentConsoleTests: XCTestCase {
    private func makeTempDir() throws -> URL {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("s2m-daemon-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        return root
    }

    private func writeExecutable(_ url: URL, script: String) throws {
        try Data(script.utf8).write(to: url)
        try FileManager.default.setAttributes(
            [.posixPermissions: 0o755], ofItemAtPath: url.path)
    }

    func testResolveExecutableDetectsDirectAndRelativeBinaries() throws {
        let root = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: root) }
        let rustBinary = root.appendingPathComponent("rust/target/release/session2memory")
        try FileManager.default.createDirectory(
            at: rustBinary.deletingLastPathComponent(), withIntermediateDirectories: true)
        try writeExecutable(rustBinary, script: "#!/bin/sh\n")

        XCTAssertEqual(
            PersistentConsole.resolveExecutable(
                command: "./rust/target/release/session2memory", directory: root.path),
            rustBinary.standardizedFileURL.path)
        XCTAssertEqual(
            PersistentConsole.resolveExecutable(command: rustBinary.path, directory: ""),
            rustBinary.standardizedFileURL.path)
        XCTAssertNil(
            PersistentConsole.resolveExecutable(
                command: "uv run session2memory", directory: root.path))
        XCTAssertNil(
            PersistentConsole.resolveExecutable(command: "session2memory", directory: ""))
    }

    func testMultiRequestRoundtripAndRestartOnConfigChange() async throws {
        let root = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: root) }
        let mock = root.appendingPathComponent("mock-serve")
        try writeExecutable(
            mock,
            script: """
                #!/usr/bin/env python3
                import json, os, sys
                store = ""
                if "--store" in sys.argv:
                    store = sys.argv[sys.argv.index("--store") + 1]
                for line in sys.stdin:
                    line = line.strip()
                    if not line:
                        continue
                    req = json.loads(line)
                    if req.get("args") == ["fail"]:
                        resp = {"id": req["id"], "ok": False, "error": "boom"}
                    else:
                        resp = {
                            "id": req["id"],
                            "ok": True,
                            "data": {"pid": os.getpid(), "store": store, "args": req["args"]},
                        }
                    sys.stdout.write(json.dumps(resp) + "\\n")
                    sys.stdout.flush()
                """)

        let daemon = PersistentConsole()
        let configA = PersistentConsole.Config(
            executablePath: mock.path, directory: root.path, storeDirectory: "/tmp/store-a")
        let firstData = try await daemon.request(config: configA, args: ["overview"])
        let secondData = try await daemon.request(config: configA, args: ["fail"])

        let first = try JSONSerialization.jsonObject(with: firstData) as? [String: Any]
        let firstPayload = first?["data"] as? [String: Any]
        let pidA = try XCTUnwrap(firstPayload?["pid"] as? Int)
        XCTAssertEqual(firstPayload?["store"] as? String, "/tmp/store-a")

        let second = try JSONSerialization.jsonObject(with: secondData) as? [String: Any]
        XCTAssertEqual(second?["ok"] as? Bool, false)
        XCTAssertEqual(second?["error"] as? String, "boom")
        let currentPidAfterSecond = await daemon.currentProcessIdentifier()
        XCTAssertEqual(currentPidAfterSecond, Int32(pidA))

        let configB = PersistentConsole.Config(
            executablePath: mock.path, directory: root.path, storeDirectory: "/tmp/store-b")
        let thirdData = try await daemon.request(config: configB, args: ["projects"])
        let third = try JSONSerialization.jsonObject(with: thirdData) as? [String: Any]
        let thirdPayload = third?["data"] as? [String: Any]
        let pidB = try XCTUnwrap(thirdPayload?["pid"] as? Int)
        XCTAssertEqual(thirdPayload?["store"] as? String, "/tmp/store-b")
        XCTAssertNotEqual(pidA, pidB)

        await daemon.shutdown()
    }

    func testUnavailableWhenBinaryDoesNotSupportServe() async throws {
        let root = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: root) }
        let oldBinary = root.appendingPathComponent("old-s2m")
        try writeExecutable(
            oldBinary,
            script: """
                #!/bin/sh
                echo "unknown subcommand: serve" >&2
                exit 2
                """)

        let daemon = PersistentConsole()
        let config = PersistentConsole.Config(
            executablePath: oldBinary.path, directory: root.path, storeDirectory: "")
        do {
            _ = try await daemon.request(config: config, args: ["overview"])
            XCTFail("Expected DaemonError.unavailable")
        } catch DaemonError.unavailable(let detail) {
            XCTAssertTrue(detail.contains("exit 2"), detail)
        }
        await daemon.shutdown()
    }

    func testRestartsAfterUnexpectedExit() async throws {
        let root = try makeTempDir()
        defer { try? FileManager.default.removeItem(at: root) }
        let flaky = root.appendingPathComponent("flaky-serve")
        try writeExecutable(
            flaky,
            script: """
                #!/usr/bin/env python3
                import json, os, sys
                for line in sys.stdin:
                    line = line.strip()
                    if not line:
                        continue
                    req = json.loads(line)
                    if req.get("args") == ["crash"]:
                        sys.stderr.write("fatal crash\\n")
                        sys.stderr.flush()
                        sys.exit(1)
                    resp = {"id": req["id"], "ok": True, "data": {"pid": os.getpid()}}
                    sys.stdout.write(json.dumps(resp) + "\\n")
                    sys.stdout.flush()
                """)

        let daemon = PersistentConsole()
        let config = PersistentConsole.Config(
            executablePath: flaky.path, directory: root.path, storeDirectory: "")
        let firstData = try await daemon.request(config: config, args: ["overview"])
        let first = try JSONSerialization.jsonObject(with: firstData) as? [String: Any]
        let pid1 = try XCTUnwrap((first?["data"] as? [String: Any])?["pid"] as? Int)

        do {
            _ = try await daemon.request(config: config, args: ["crash"])
            XCTFail("Expected DaemonError.terminated")
        } catch DaemonError.terminated(let detail) {
            XCTAssertTrue(detail.contains("exit 1"), detail)
        }

        let thirdData = try await daemon.request(config: config, args: ["overview"])
        let third = try JSONSerialization.jsonObject(with: thirdData) as? [String: Any]
        let pid2 = try XCTUnwrap((third?["data"] as? [String: Any])?["pid"] as? Int)
        XCTAssertNotEqual(pid1, pid2)
        await daemon.shutdown()
    }
}
