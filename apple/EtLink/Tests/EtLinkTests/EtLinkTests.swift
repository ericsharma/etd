import Foundation
import XCTest
@testable import EtLink

final class EtLinkTests: XCTestCase {
    func testOfflineAPI() throws {
        XCTAssertEqual(generateSecretKey().count, 32)
        XCTAssertThrowsError(try parseTicket(url: "https://example.com"))
    }

    /// The files that the Rust tests read too (crates/et-link/tests/contract.rs).
    private func fixture(_ name: String) throws -> Data {
        var root = URL(fileURLWithPath: #filePath)
        for _ in 0..<5 { root.deleteLastPathComponent() }
        return try Data(contentsOf: root.appendingPathComponent("crates/et-link/tests/fixtures/\(name)"))
    }

    func testTicketIsTheFixture() throws {
        struct Expected: Decodable {
            var url, host_name, endpoint_id, relay_url: String
            var expires: UInt64
        }
        let expected = try JSONDecoder().decode(Expected.self, from: fixture("ticket.json"))
        let info = try parseTicket(url: expected.url)
        XCTAssertEqual(info.hostName, expected.host_name)
        XCTAssertEqual(info.endpointId, expected.endpoint_id)
        XCTAssertEqual(info.relayUrl, expected.relay_url)
        XCTAssertEqual(info.expires, expected.expires)
    }

    func testAgentProfilesAreTheFixture() throws {
        struct Expected: Decodable {
            var id, name, mark, accent, multiline: String
            var launch, processes, version_args, keys, headless: [String]
            var mention, reply_marker: String?
        }
        let expected = try JSONDecoder().decode([Expected].self, from: fixture("agent-profiles.json"))
        XCTAssertEqual(agentProfiles(), expected.map {
            AgentProfile(
                id: $0.id, name: $0.name, mark: $0.mark, accent: $0.accent, launch: $0.launch,
                processes: $0.processes, versionArgs: $0.version_args, keys: $0.keys, multiline: $0.multiline,
                mention: $0.mention, replyMarker: $0.reply_marker, headless: $0.headless
            )
        })
    }

    /// What `network()` gives of a network with a managed machine: the app may
    /// not let that one stand in for its hub.
    func testNetworkMembersAreTheFixture() throws {
        struct Expected: Decodable {
            struct Member: Decodable {
                var endpoint_id, name: String
                var is_machine, managed: Bool
                var relay_urls: [String]
            }
            var members: [Member]
        }
        let members = try JSONDecoder().decode(Expected.self, from: fixture("network-info.json")).members.map {
            NetworkMember(
                endpointId: $0.endpoint_id, name: $0.name, isMachine: $0.is_machine, managed: $0.managed,
                relayUrls: $0.relay_urls
            )
        }
        XCTAssertEqual(members.filter(\.managed).map(\.name), ["dads-mac"])
        XCTAssertEqual(members.filter { $0.isMachine && !$0.managed }.map(\.name).sorted(), ["gmktec", "hub"])
    }

    func testLinkStarts() async throws {
        let start = Date()
        let link = try await Link.start(secretKey: generateSecretKey(), relays: [])
        print("Link.start took \(Date().timeIntervalSince(start)) s")
        XCTAssertEqual(link.endpointId().count, 64)
        await link.shutdown()
    }

    /// End to end against a real etd. Set ET_PAIR_URL to a fresh
    /// `etd pair --url` (valid 10 minutes, one use). With xcodebuild, pass
    /// it as TEST_RUNNER_ET_PAIR_URL. Only reads: exec `echo`, and
    /// `display-message` in the first tmux session.
    func testEndToEnd() async throws {
        guard let url = ProcessInfo.processInfo.environment["ET_PAIR_URL"], !url.isEmpty else {
            throw XCTSkip("set ET_PAIR_URL to run")
        }
        let info = try parseTicket(url: url)
        let link = try await Link.start(secretKey: generateSecretKey(), relays: [])
        let paired = try await link.pair(url: url, deviceName: "etlink-test")
        XCTAssertEqual(paired.endpointId, info.endpointId)

        let host = try await link.connect(endpointId: paired.endpointId, relayUrl: paired.relayUrl)
        let hello = try await host.hello(app: "EtLinkTests")
        XCTAssertNotNil(hello.tmux, hello.tmuxError ?? "")
        print("host \(hello.hostName), \(hello.os), etd \(hello.etdVersion), tmux \(hello.tmux?.version ?? "-")")

        let exec = try await host.exec(script: "echo etlink-ok")
        XCTAssertEqual(String(decoding: exec.output, as: UTF8.self), "etlink-ok\n")
        XCTAssertEqual(exec.exitCode, 0)

        let sessions = try await host.listSessions()
        if let first = sessions.first {
            let control = try await host.openControl(target: .attach(name: first.name))
            try await control.write(bytes: Data("display-message -p etlink-ok\n".utf8))
            var seen = ""
            while !seen.contains("etlink-ok") {
                if case .stdout(let bytes) = try await control.next() {
                    seen += String(decoding: bytes, as: UTF8.self)
                }
            }
            await control.finish()
            while true {
                if case .exit = try await control.next() { break }
            }
        }

        let ping = try await host.ping()
        let path = host.path()
        print("path \(path.kind), rtt \(path.rttMs) ms, ping \(ping) ms")
        host.close()
        await link.shutdown()
    }

    /// A transcript in chunks, as the archive sends it, and its turns (docs/TRANSCRIPTS.md).
    func testTranscriptsHaveTheFixturesTurns() throws {
        struct Chunk: Decodable {
            var offset: UInt64
            var lines: [String]
            var live: Bool
        }
        struct Case: Decodable {
            var name, agent: String
            var chunks: [Chunk]
            var resets: [Bool]?
            var next_offset: UInt64?
            var start_offset: UInt64?
            var turns: [Turn]?
        }
        struct Turn: Decodable, Equatable {
            var id, prompt: String
            var ended: Bool
            var time_ms: UInt64?
            var parts: [Part]
        }
        struct Part: Decodable, Equatable {
            var id, entry: String
            var time_ms: UInt64?
        }
        let key = LogKey(machine: "hub", sessionId: "s1")
        let cases = try JSONDecoder().decode([Case].self, from: fixture("transcripts/cases.json"))
        XCTAssertFalse(cases.isEmpty)
        for test in cases {
            guard let expected = test.turns else {
                XCTAssertNil(logReader(key: key, agent: test.agent), test.name)
                continue
            }
            let reader = try XCTUnwrap(logReader(key: key, agent: test.agent), test.name)
            var turns: [LogTurn] = []
            var resets: [Bool] = []
            for chunk in test.chunks {
                let change = reader.read(chunk: LogChunk(offset: chunk.offset, lines: chunk.lines, live: chunk.live))
                turns.replaceSubrange(Int(change.first)..., with: change.turns)
                resets.append(change.reset)
            }
            XCTAssertEqual(resets, test.resets, test.name)
            XCTAssertEqual(turns, reader.turns(), test.name)
            XCTAssertEqual(reader.startOffset(), test.start_offset, test.name)
            XCTAssertEqual(reader.nextOffset(), test.next_offset, test.name)
            XCTAssertEqual(turns.map { turn in
                Turn(id: turn.id, prompt: turn.prompt, ended: turn.ended, time_ms: turn.timeMs,
                     parts: turn.parts.map { Part(id: $0.id, entry: $0.entry, time_ms: $0.timeMs) })
            }, expected, test.name)
        }
    }

    /// Pi's `/tree` writes no line: the app selects the branch that
    /// `AgentProcess.leaf` names, and shows no other.
    func testPiShowsTheSelectedBranch() throws {
        let text = try String(decoding: fixture("transcripts/pi.jsonl"), as: UTF8.self)
        let lines = text.split(separator: "\n").map(String.init)
        let reader = try XCTUnwrap(logReader(key: LogKey(machine: "hub", sessionId: "s1"), agent: "pi"))
        _ = reader.read(chunk: LogChunk(offset: UInt64(text.utf8.count), lines: lines, live: true))
        XCTAssertEqual(reader.turns().map(\.prompt), ["Fix the build", "yes"])
        let change = reader.select(leaf: "a0000004")
        XCTAssertEqual(change.first, 0)
        XCTAssertEqual(reader.turns().map(\.prompt), ["Fix the build", "Try the other way"])
        XCTAssertNil(logReader(key: LogKey(machine: "hub", sessionId: "s1"), agent: "pipeline"))
    }
}
