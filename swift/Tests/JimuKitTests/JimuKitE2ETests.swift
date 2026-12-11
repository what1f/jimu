import CryptoKit
import Darwin
import Foundation
import Testing
@testable import JimuKit

// MARK: - Deterministic Synchronization Primitives (Zero Task.sleep)

private actor Signal {
    private var signalled = false
    private var waiters: [CheckedContinuation<Void, Never>] = []

    func fire() {
        signalled = true
        let pending = waiters
        waiters.removeAll()
        for waiter in pending {
            waiter.resume()
        }
    }

    func wait() async {
        if signalled { return }
        await withCheckedContinuation { continuation in
            if signalled {
                continuation.resume()
            } else {
                waiters.append(continuation)
            }
        }
    }
}

private final class CancellableGate: @unchecked Sendable {
    private let lock = NSLock()
    private var continuation: CheckedContinuation<Void, any Error>?
    private var cancelled = false

    func waitUntilCancelled() async throws {
        try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { (cont: CheckedContinuation<Void, any Error>) in
                lock.withLock {
                    if cancelled {
                        cont.resume(throwing: CancellationError())
                    } else {
                        continuation = cont
                    }
                }
            }
        } onCancel: {
            let cont = lock.withLock { () -> CheckedContinuation<Void, any Error>? in
                cancelled = true
                let c = continuation
                continuation = nil
                return c
            }
            cont?.resume(throwing: CancellationError())
        }
    }
}

// MARK: - Deterministic Mock OpenAI Completions SSE Client

actor MockSSEClient: JimuHTTPClient {
    typealias Handler = @Sendable (JimuHTTPRequest, Int) async throws -> JimuHTTPResponse

    private var requests: [JimuHTTPRequest] = []
    private var handlers: [Handler]

    init(handlers: [Handler]) {
        self.handlers = handlers
    }

    func recordedRequests() -> [JimuHTTPRequest] {
        requests
    }

    func send(_ request: JimuHTTPRequest) async throws -> JimuHTTPResponse {
        let index = requests.count
        requests.append(request)
        guard !handlers.isEmpty else {
            throw JimuError.transport("Unexpected HTTP request #\(index)")
        }
        let handler = handlers.removeFirst()
        return try await handler(request, index)
    }

    static func sseResponse(chunks: [String], statusCode: Int = 200) -> JimuHTTPResponse {
        let stream = AsyncThrowingStream<Data, any Error> { continuation in
            for chunk in chunks {
                continuation.yield(Data(chunk.utf8))
            }
            continuation.finish()
        }
        return JimuHTTPResponse(
            statusCode: statusCode,
            headers: [("content-type", "text/event-stream")],
            body: stream
        )
    }

    static func textChunks(
        text: String,
        thinking: String? = nil,
        promptTokens: Int = 40,
        completionTokens: Int = 12
    ) -> [String] {
        var chunks: [String] = []
        if let thinking {
            let escaped = jsonEscape(thinking)
            chunks.append(
                "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"reasoning_content\":\(escaped)},\"finish_reason\":null}]}\n\n"
            )
        }
        let mid = text.index(text.startIndex, offsetBy: max(1, text.count / 2), limitedBy: text.endIndex) ?? text.endIndex
        let part1 = String(text[..<mid])
        let part2 = String(text[mid...])
        if !part1.isEmpty {
            chunks.append(
                "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\(jsonEscape(part1))},\"finish_reason\":null}]}\n\n"
            )
        }
        if !part2.isEmpty {
            chunks.append(
                "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\(jsonEscape(part2))},\"finish_reason\":null}]}\n\n"
            )
        }
        let total = promptTokens + completionTokens
        chunks.append(
            "data: {\"id\":\"c1\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":\(promptTokens),\"completion_tokens\":\(completionTokens),\"total_tokens\":\(total)}}\n\n"
        )
        chunks.append("data: [DONE]\n\n")
        return chunks
    }

    static func toolCallChunks(
        id: String,
        name: String,
        argumentsJSON: String,
        promptTokens: Int = 50,
        completionTokens: Int = 15
    ) -> [String] {
        let total = promptTokens + completionTokens
        return [
            "data: {\"id\":\"c_tc\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"tool_calls\":[{\"index\":0,\"id\":\(jsonEscape(id)),\"type\":\"function\",\"function\":{\"name\":\(jsonEscape(name)),\"arguments\":\(jsonEscape(argumentsJSON))}}]},\"finish_reason\":null}]}\n\n",
            "data: {\"id\":\"c_tc\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}],\"usage\":{\"prompt_tokens\":\(promptTokens),\"completion_tokens\":\(completionTokens),\"total_tokens\":\(total)}}\n\n",
            "data: [DONE]\n\n",
        ]
    }

    private static func jsonEscape(_ value: String) -> String {
        let data = try! JSONEncoder().encode(value)
        return String(data: data, encoding: .utf8)!
    }
}

private actor DataCollector {
    private var items: [Data] = []
    func append(_ data: Data) { items.append(data) }
    func all() -> [Data] { items }
}

private actor ApprovalLog {
    private var decisions: [String] = []
    private var script: [JimuToolApproval.Decision]

    init(script: [JimuToolApproval.Decision]) {
        self.script = script
    }

    func next(for request: JimuToolApproval.Request) -> JimuToolApproval.Decision {
        decisions.append("\(request.pluginID):\(request.toolName):\(request.effect)")
        if script.isEmpty { return .deny }
        return script.removeFirst()
    }

    func recorded() -> [String] { decisions }
}

private func collectEvents(_ stream: AsyncThrowingStream<JimuEvent, any Error>) async throws -> [JimuEvent] {
    var events: [JimuEvent] = []
    for try await ev in stream {
        events.append(ev)
    }
    return events
}

private func canonicalJSON(_ value: Any) throws -> Data {
    try JSONSerialization.data(withJSONObject: value, options: [.sortedKeys])
}

func testModel(
    id: String = "mock-model-v1",
    contextWindow: UInt32 = 128_000,
    maxOutputTokens: UInt32 = 8_192
) -> JimuModel {
    JimuModel(
        id: id,
        name: id,
        provider: "mock",
        api: .openaiCompletions,
        baseURL: "https://mock.local/v1",
        contextWindow: contextWindow,
        maxOutputTokens: maxOutputTokens,
        supportsImages: true,
        supportsReasoning: true
    )
}

// MARK: - E2E Test Suite

@Suite("JimuKit End-to-End Tests")
struct JimuKitE2ETests {
    @Test
    func metaInputsReachModelAndMarkSessionEntriesWithoutSteeringEvent() async throws {
        let requested = Signal()
        let allowReply = Signal()
        let http = MockSSEClient(handlers: [
            { _, _ in
                await requested.fire()
                await allowReply.wait()
                return MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "First reply"))
            },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "After steer")) },
        ])
        let agent = try await JimuAgent.open(configuration: JimuConfiguration(
            model: testModel(), systemPrompt: "Base", httpClient: http
        ))
        try await agent.appendContext("named context", name: "fixture")
        try await agent.appendMeta("raw context")
        let stream = try await agent.prompt("hidden prompt", isMeta: true)
        await requested.wait()
        #expect(await agent.steer(text: "hidden steer", id: "meta-steer", isMeta: true))
        await allowReply.fire()

        let events = try await collectEvents(stream)
        #expect(!events.contains { if case .steered = $0 { true } else { false } })
        #expect(events.last == .turnEnded(stopReason: .stop, userMessageKept: true, errorMessage: nil))
        let entries = try await agent.entries()
        let context = try #require(entries.first { $0.type == "context_block" && $0.raw["name"]?.stringValue == "fixture" })
        #expect(context.isMeta)
        let users = entries.filter { $0.raw["message"]?["role"]?.stringValue == "user" }
        #expect(users.count == 3)
        #expect(users.allSatisfy { $0.isMeta })
        #expect(entries.contains { $0.raw["message"]?["role"]?.stringValue == "assistant" && !$0.isMeta })

        let requests = await http.recordedRequests()
        #expect(requests.count == 2)
        for request in requests {
            let body = String(decoding: request.body, as: UTF8.self)
            #expect(!body.contains("isMeta") && !body.contains("is_meta"))
        }
        let final = try #require(requests.last)
        let body = String(decoding: final.body, as: UTF8.self)
        for text in ["named context", "raw context", "hidden prompt", "hidden steer"] {
            #expect(body.contains(text))
        }
        await agent.close()
    }


    @Test("1. Multi-turn streaming, cache prefix stability, deferred tools, approval, codemode exec & auto-compaction")
    func multiTurnFullStackE2E() async throws {
        // Verify default URLSession client is strictly ephemeral (zero persistent disk state).
        #expect(JimuURLSessionHTTPClient().permitsPersistentHTTPState == false)

        let beforeRequestBodies = DataCollector()
        let approvalLog = ApprovalLog(script: [
            .deny,        // 1st write_note call denied
            .allowPlugin, // 2nd write_note call grants write plugin
            .allowOnce,   // dangerous_op always prompts and is not cached
            .allowOnce,   // write_note after revoke prompts again
        ])
        let approval = JimuToolApproval { request in
            await approvalLog.next(for: request)
        }

        let readTool = approval.wrap(
            tool: JimuTool(
                name: "read_val",
                description: "Reads a numeric value by key",
                parameters: [
                    "type": "object",
                    "properties": ["key": ["type": "string"]],
                    "required": ["key"],
                ],
                deferred: false
            ) { ctx, args in
                ctx.reportProgress(.text("reading..."))
                let key = args["key"]?.stringValue ?? "missing"
                return .json(["key": .string(key), "value": 21])
            },
            pluginID: "workspace",
            effect: .readOnly
        )

        let writeTool = approval.wrap(
            tool: JimuTool(
                name: "write_note",
                description: "Writes a note",
                parameters: [
                    "type": "object",
                    "properties": ["note": ["type": "string"]],
                    "required": ["note"],
                ],
                deferred: false
            ) { _, args in
                let note = args["note"]?.stringValue ?? ""
                return .text("wrote:\(note)")
            },
            pluginID: "workspace",
            effect: .write
        )

        let dangerousTool = approval.wrap(
            tool: JimuTool(
                name: "danger_op",
                description: "Dangerous operation",
                parameters: [
                    "type": "object",
                    "properties": ["target": ["type": "string"]],
                    "required": ["target"],
                ],
                deferred: false
            ) { _, args in
                .text("ran-danger:\(args["target"]?.stringValue ?? "")")
            },
            pluginID: "workspace",
            effect: .dangerous
        )

        let deferredMathTool = JimuTool(
            name: "multiply_deferred",
            description: "Multiplies two integers in a deferred tool",
            parameters: [
                "type": "object",
                "properties": [
                    "a": ["type": "integer"],
                    "b": ["type": "integer"],
                ],
                "required": ["a", "b"],
            ],
            deferred: true
        ) { _, args in
            let a = args["a"]?.intValue ?? 0
            let b = args["b"]?.intValue ?? 0
            return .json(["product": .number(Double(a * b))])
        }

        // Scripted responses across turns:
        // Req 0 (Turn 1): plain text + thinking
        // Req 1 (Turn 2): call write_note (denied) -> Req 2: call write_note (allowPlugin) -> Req 3: call write_note again (cached grant!) -> Req 4: call danger_op (always prompts) -> Req 5: final text
        // Req 6 (Turn 3 after upsertTools): call tool_search -> Req 7: call_tool(multiply_deferred) -> Req 8: call exec(codemode calling read_val + multiply_deferred + js_double) -> Req 9: final text with high usage triggering auto-compaction!
        // Req 10 (Auto-compaction summarization): summary text
        // Req 11 (Turn 4 after compaction + revoke): call write_note (re-prompts after revoke!) -> Req 12: final text
        let mockClient = MockSSEClient(handlers: [
            // Req 0: Turn 1
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Hello Turn 1", thinking: "pondering")) },
            // Req 1: Turn 2 step 1 -> write_note (will be denied)
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "tc_w1", name: "write_note", argumentsJSON: "{\"note\":\"first\"}")) },
            // Req 2: Turn 2 step 2 -> write_note (will be allowPlugin)
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "tc_w2", name: "write_note", argumentsJSON: "{\"note\":\"second\"}")) },
            // Req 3: Turn 2 step 3 -> write_note (uses cached write grant, no prompt!)
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "tc_w3", name: "write_note", argumentsJSON: "{\"note\":\"third\"}")) },
            // Req 4: Turn 2 step 4 -> danger_op (dangerous always prompts even with write grant)
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "tc_d1", name: "danger_op", argumentsJSON: "{\"target\":\"prod\"}")) },
            // Req 5: Turn 2 done
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Approval checks complete")) },
            // Req 6: Turn 3 step 1 -> tool_search for deferred tool
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "tc_s1", name: "tool_search", argumentsJSON: "{\"query\":\"multiply\"}")) },
            // Req 7: Turn 3 step 2 -> direct call_tool on deferred tool
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "tc_c1", name: "call_tool", argumentsJSON: "{\"name\":\"multiply_deferred\",\"arguments\":{\"a\":6,\"b\":7}}")) },
            // Req 8: Turn 3 step 3 -> codemode exec calling resident + deferred + native double tool
            { _, _ in
                let code = """
                const r = await tools.read_val({ key: "alpha" });
                const m = await tools.multiply_deferred({ a: r.value, b: 2 });
                const j = await tools.double_val({ n: m.product });
                return { read: r.value, mult: m.product, doubled: j };
                """
                let args = try String(data: JSONSerialization.data(withJSONObject: ["code": code]), encoding: .utf8)!
                return MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "tc_exec", name: "exec", argumentsJSON: args))
            },
            // Req 9: Turn 3 final text with prompt_tokens=1450 (> 1500 - 200) -> triggers auto-compaction!
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Codemode done: 84", promptTokens: 1450, completionTokens: 20)) },
            // Req 10: Auto-compaction summary response
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "## Goal\nVerified full stack.\n## Progress\n### Done\n- All checks passed", promptTokens: 200, completionTokens: 30)) },
            // Req 11: Turn 4 after compaction & revoke -> write_note prompts again
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "tc_w4", name: "write_note", argumentsJSON: "{\"note\":\"after_revoke\"}")) },
            // Req 12: Turn 4 done
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Post-compaction turn done")) },
        ])

        let doubleTool = JimuTool(
            name: "double_val",
            description: "Doubles an integer",
            parameters: .object([
                "type": .string("object"),
                "properties": .object(["n": .object(["type": .string("integer")])]),
                "required": .array([.string("n")]),
            ])
        ) { _, args in
            let n = args["n"]?.intValue ?? 0
            return .text(String(n * 2))
        }

        let config = JimuConfiguration(
            model: testModel(contextWindow: 1_500, maxOutputTokens: 200),
            systemPrompt: "You are Jimu test agent.",
            tools: [readTool, writeTool, dangerousTool, doubleTool],
            enableDeferredGateway: true,
            enableCodemode: true,
            compaction: JimuCompactionConfig(enabled: true, reserveTokens: 200, keepRecentTokens: 10),
            httpClient: mockClient,
            beforeRequest: { body in
                await beforeRequestBodies.append(body)
            }
        )

        let agent = try await JimuAgent.open(configuration: config)

        // Set named context before Turn 1
        let changed1 = try await agent.setContext(name: "env", text: "region=us-west")
        #expect(changed1 == true)

        let turn1Events = try await collectEvents(try await agent.prompt("Turn 1"))
        #expect(turn1Events.contains { if case .contextAppended(let n, _) = $0 { return n == "env" }; return false })
        #expect(turn1Events.contains { if case .thinkingDelta(_, let d) = $0 { return d == "pondering" }; return false })
        #expect(turn1Events.contains { if case .requestUsage = $0 { return true }; return false })
        #expect(turn1Events.last == .turnEnded(stopReason: .stop, userMessageKept: true, errorMessage: nil))

        // Duplicate setContext MUST be a no-op (preserving prompt cache prefix!)
        let changedDup = try await agent.setContext(name: "env", text: "region=us-west")
        #expect(changedDup == false)

        let turn2Events = try await collectEvents(try await agent.prompt("Turn 2"))
        // Verify no duplicate contextAppended on Turn 2
        #expect(!turn2Events.contains { if case .contextAppended = $0 { return true }; return false })
        // Verify approval deny + allowPlugin + cached grant + dangerous prompt
        let toolFinishesT2 = turn2Events.compactMap { ev -> (String, Bool, String)? in
            if case .toolFinished(_, let name, let res, let isErr) = ev {
                return (name, isErr, res.textOutput)
            }
            return nil
        }
        #expect(toolFinishesT2.count == 4)
        #expect(toolFinishesT2[0].0 == "write_note" && toolFinishesT2[0].1 == true) // denied
        #expect(toolFinishesT2[1].0 == "write_note" && toolFinishesT2[1].1 == false && toolFinishesT2[1].2 == "wrote:second")
        #expect(toolFinishesT2[2].0 == "write_note" && toolFinishesT2[2].1 == false && toolFinishesT2[2].2 == "wrote:third")
        #expect(toolFinishesT2[3].0 == "danger_op" && toolFinishesT2[3].1 == false && toolFinishesT2[3].2 == "ran-danger:prod")
        #expect(await approval.allowedPlugins == ["workspace"])

        // Dynamically upsert deferred tool while idle — resident `tools` MUST remain byte-identical!
        try await agent.upsertTools([deferredMathTool])

        let turn3Events = try await collectEvents(try await agent.prompt("Turn 3"))
        #expect(turn3Events.contains { if case .contextAppended(let n, _) = $0 { return n == "deferred_tools" }; return false })
        // Verify tool_search, call_tool, and exec codemode results
        let execFinish = turn3Events.compactMap { ev -> String? in
            if case .toolFinished(_, "exec", let res, let isErr) = ev, !isErr {
                return res.textOutput
            }
            return nil
        }.first
        #expect(execFinish?.contains("84") == true)
        #expect(execFinish?.contains("42") == true)
        // Turn 3 finishes over threshold with NO Post-Turn compaction; compaction fires Pre-Turn on Turn 4.
        #expect(!turn3Events.contains { if case .compactionStarted = $0 { return true }; return false })

        // Revoke write grant and run Turn 4 -> verifies Pre-Turn auto-compaction fires before Turn 4,
        // restores named context blocks, AND revoke re-prompts!
        await approval.revoke(pluginID: "workspace")
        #expect(await approval.allowedPlugins.isEmpty)

        let turn4Events = try await collectEvents(try await agent.prompt("Turn 4"))
        #expect(turn4Events.contains { if case .compactionStarted = $0 { return true }; return false })
        #expect(turn4Events.contains { if case .compactionEnded = $0 { return true }; return false })
        #expect(turn4Events.contains { if case .contextAppended(let n, let t) = $0 { return n == "env" && t == "region=us-west" }; return false })
        #expect(turn4Events.last == .turnEnded(stopReason: .stop, userMessageKept: true, errorMessage: nil))

        // Verify approval prompt sequence (3rd write_note skipped prompt; 4th re-prompted after revoke)
        let prompts = await approvalLog.recorded()
        #expect(prompts.count == 4)

        // Verify beforeRequest saw every request and resident `tools` + Turn 1->2 message prefix were byte-identical!
        let bodies = await beforeRequestBodies.all()
        #expect(bodies.count == 13)

        let req0 = try JSONSerialization.jsonObject(with: bodies[0]) as! [String: Any]
        let req1 = try JSONSerialization.jsonObject(with: bodies[1]) as! [String: Any]
        let req6 = try JSONSerialization.jsonObject(with: bodies[6]) as! [String: Any]

        // Exact byte-identical resident `tools` array across Turn 1, Turn 2, and Turn 3 (after upsertTools!)
        let tools0 = try canonicalJSON(req0["tools"]!)
        let tools1 = try canonicalJSON(req1["tools"]!)
        let tools6 = try canonicalJSON(req6["tools"]!)
        #expect(tools0 == tools1)
        #expect(tools0 == tools6)

        // Exact byte-identical message prefix between Turn 1 and Turn 2
        let msgs0 = req0["messages"] as! [[String: Any]]
        let msgs1 = req1["messages"] as! [[String: Any]]
        #expect(msgs1.count > msgs0.count)
        let prefix0 = try canonicalJSON(msgs0)
        let prefix1 = try canonicalJSON(Array(msgs1.prefix(msgs0.count)))
        #expect(prefix0 == prefix1)

        await agent.close()
    }

    @Test("2. Mid-turn steer + interrupt awaits Swift tool cancellation, drops unread steer, immediate setModel/setFast/prompt never busy")
    func steerAndInterruptTeardownE2E() async throws {
        let tool1Started = Signal()
        let tool1AllowFinish = Signal()
        let tool2Started = Signal()
        let tool2Cancelled = Signal()

        let step1Tool = JimuTool(
            name: "step_one",
            description: "First tool during which steer #1 arrives",
            parameters: ["type": "object", "properties": [:]]
        ) { _, _ in
            await tool1Started.fire()
            await tool1AllowFinish.wait()
            return .text("step1-done")
        }

        let slowTool = JimuTool(
            name: "slow_cancellable",
            description: "Slow tool that waits until cancelled by interrupt()",
            parameters: ["type": "object", "properties": [:]]
        ) { _, _ in
            await tool2Started.fire()
            let gate = CancellableGate()
            do {
                try await gate.waitUntilCancelled()
                return .text("unreachable")
            } catch {
                await tool2Cancelled.fire()
                throw error
            }
        }

        let mockClient = MockSSEClient(handlers: [
            // Req 0: Turn 1 invokes step_one
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "tc_s1", name: "step_one", argumentsJSON: "{}")) },
            // Req 1: After steer #1 is delivered, invokes slow_cancellable
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "tc_s2", name: "slow_cancellable", argumentsJSON: "{}")) },
            // Req 2: Next prompt after interrupt + setModel + setFast(true)
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Fresh turn after interrupt!")) },
        ])

        let agent = try await JimuAgent.open(
            configuration: JimuConfiguration(
                model: testModel(id: "model-a"),
                systemPrompt: "Interrupt test",
                tools: [step1Tool, slowTool],
                httpClient: mockClient
            )
        )

        // Idle steer must return false
        #expect(await agent.steer(text: "ignored-while-idle", id: "idle-1") == false)

        let stream = try await agent.prompt("Start work")
        let collectorTask = Task {
            try await collectEvents(stream)
        }

        // Wait until step_one is actively running, then queue steer #1 (will be consumed!)
        await tool1Started.wait()
        let acceptedSteer1 = await agent.steer(text: "Now call slow_cancellable", id: "steer-1")
        #expect(acceptedSteer1 == true)
        await tool1AllowFinish.fire()

        // Wait until slow_cancellable starts, queue steer #2 (unread — must be dropped on interrupt!), then interrupt()
        await tool2Started.wait()
        let acceptedSteer2 = await agent.steer(text: "Unread steer should be dropped", id: "steer-2")
        #expect(acceptedSteer2 == true)

        // interrupt() MUST wait until slow_cancellable observes cancellation and completes teardown!
        await agent.interrupt()
        await tool2Cancelled.wait()

        // Immediately mutate model + fast + start next prompt with ZERO `busy` error!
        try await agent.setModel(testModel(id: "model-b"))
        try await agent.setFast(true)
        try await agent.setReasoningEffort(.medium)

        #expect(try await agent.currentModel().id == "model-b")
        #expect(try await agent.isFast() == true)
        #expect(try await agent.currentReasoningEffort() == .medium)

        let nextEvents = try await collectEvents(try await agent.prompt("After interrupt"))
        #expect(nextEvents.last == .turnEnded(stopReason: .stop, userMessageKept: true, errorMessage: nil))

        let firstTurnEvents = try await collectorTask.value
        let steeredIDs = firstTurnEvents.compactMap { ev -> String? in
            if case .steered(let id, _) = ev { return id }
            return nil
        }
        #expect(steeredIDs == ["steer-1"]) // steer-1 consumed; steer-2 dropped unread!

        // Verify the third HTTP request used the switched model `model-b`
        let reqs = await mockClient.recordedRequests()
        #expect(reqs.count == 3)
        let req2Obj = try JSONSerialization.jsonObject(with: reqs[2].body) as! [String: Any]
        #expect(req2Obj["model"] as? String == "model-b")

        await agent.close()
    }

    @Test("3. JSONL session persistence, reopen & fork across JimuAgent instances")
    func jsonlPersistenceReopenE2E() async throws {
        let tmpDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("jimu-swift-e2e-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let journalURL = tmpDir.appendingPathComponent("session.jsonl")

        // Instance 1: write two turns
        let client1 = MockSSEClient(handlers: [
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Remembered secret: PINEAPPLE-42")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Second turn acknowledged")) },
        ])
        let agent1 = try await JimuAgent.open(
            configuration: JimuConfiguration(
                model: testModel(),
                systemPrompt: "Persistent session test",
                persistenceURL: journalURL,
                httpClient: client1
            )
        )
        let sessionID1 = try await agent1.sessionID()
        _ = try await collectEvents(try await agent1.prompt("Remember PINEAPPLE-42"))
        let leafAfterTurn1 = try await agent1.leafID()
        _ = try await collectEvents(try await agent1.prompt("Second message"))
        let entries1 = try await agent1.entries()
        #expect(entries1.count >= 5) // baseline + 2 user + 2 assistant
        await agent1.close()

        // Instance 2: reopen same JSONL file and verify history is sent on wire + fork works
        let client2 = MockSSEClient(handlers: [
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Confirmed PINEAPPLE-42")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Forked branch reply")) },
        ])
        let agent2 = try await JimuAgent.open(
            configuration: JimuConfiguration(
                model: testModel(),
                systemPrompt: "Different prompt ignored because baseline is persisted",
                persistenceURL: journalURL,
                httpClient: client2
            )
        )
        #expect(try await agent2.sessionID() == sessionID1)

        _ = try await collectEvents(try await agent2.prompt("What was the secret?"))
        let reqs2 = await client2.recordedRequests()
        let wireBody = String(data: reqs2[0].body, encoding: .utf8) ?? ""
        #expect(wireBody.contains("PINEAPPLE-42"))
        #expect(wireBody.contains("Persistent session test"))

        // Fork back to Turn 1 leaf and send a branched prompt
        let forkTarget = try #require(leafAfterTurn1)
        try await agent2.fork(entryID: forkTarget)
        _ = try await collectEvents(try await agent2.prompt("Branched prompt"))
        let reqsAfterFork = await client2.recordedRequests()
        let forkedWire = String(data: reqsAfterFork[1].body, encoding: .utf8) ?? ""
        #expect(forkedWire.contains("PINEAPPLE-42"))
        #expect(!forkedWire.contains("Second message"))

        await agent2.close()
    }

    @Test("4. Optional Live DeepSeek streaming + tool call E2E over JimuURLSessionHTTPClient")
    func liveDeepSeekE2E() async throws {
        guard let apiKey = ProcessInfo.processInfo.environment["DORA_TEST_DEEPSEEK_KEY"],
              !apiKey.isEmpty
        else {
            return
        }

        let liveClient = JimuURLSessionHTTPClient()
        #expect(liveClient.permitsPersistentHTTPState == false)

        let addTool = JimuTool(
            name: "add_numbers",
            description: "Adds two integers a and b and returns their sum.",
            parameters: [
                "type": "object",
                "properties": [
                    "a": ["type": "integer"],
                    "b": ["type": "integer"],
                ],
                "required": ["a", "b"],
            ]
        ) { _, args in
            let a = args["a"]?.intValue ?? 0
            let b = args["b"]?.intValue ?? 0
            return .text("\(a + b)")
        }

        let model = JimuModel(
            id: "deepseek-flash",
            name: "DeepSeek Flash",
            provider: "deepseek",
            api: .openaiCompletions,
            baseURL: "https://api.deepseek.com/v1",
            contextWindow: 64_000,
            maxOutputTokens: 4_096,
            supportsImages: false,
            supportsReasoning: false
        )

        let agent = try await JimuAgent.open(
            configuration: JimuConfiguration(
                model: model,
                systemPrompt: "Always call the add_numbers tool when asked to add numbers, then answer concisely with the result.",
                tools: [addTool],
                apiKey: apiKey,
                temperature: 0,
                maxTokens: 256,
                enableDeferredGateway: false,
                httpClient: liveClient
            )
        )

        let events = try await collectEvents(
            try await agent.prompt("Use add_numbers to compute 17 + 25 and tell me the answer.")
        )

        let streamedText = events.compactMap { ev -> String? in
            if case .textDelta(_, let delta) = ev { return delta }
            return nil
        }.joined()
        let calledTool = events.contains { ev in
            if case .toolFinished(_, "add_numbers", let res, false) = ev {
                return res.textOutput == "42"
            }
            return false
        }
        let sawUsage = events.contains { ev in
            if case .requestUsage(_, _, let u) = ev { return u.totalTokens > 0 }
            return false
        }

        #expect(calledTool)
        #expect(sawUsage)
        #expect(streamedText.contains("42"))
        #expect(events.last == .turnEnded(stopReason: .stop, userMessageKept: true, errorMessage: nil))

        await agent.close()
    }

    @Test("5. Codex OAuth PKCE, JWT claims, coalesced JimuCodexSubscription refresh & JimuAgent authorizeRequest")
    func codexOAuthAndAuthorizeRequestE2E() async throws {
        // Verify JimuThinkingLevel.none & JimuApiKind.openaiCodexResponses wire encoding.
        #expect(JimuThinkingLevel.off.rawValue == "off")
        #expect(JimuThinkingLevel.none.rawValue == "none")
        #expect(JimuApiKind.openaiCodexResponses.rawValue == "openai-codex-responses")
        #expect(JimuApiKind(rawValue: "openai-codex-responses") == .openaiCodexResponses)

        func makeJWT(claims: [String: Any]) throws -> String {
            func b64url(_ data: Data) -> String {
                data.base64EncodedString()
                    .replacingOccurrences(of: "+", with: "-")
                    .replacingOccurrences(of: "/", with: "_")
                    .replacingOccurrences(of: "=", with: "")
            }
            let header = try JSONSerialization.data(withJSONObject: ["alg": "none", "typ": "JWT"])
            let payload = try JSONSerialization.data(withJSONObject: claims)
            return "\(b64url(header)).\(b64url(payload)).sig"
        }

        let initialExp = Date().addingTimeInterval(60).timeIntervalSince1970 // within 300s leeway -> triggers refresh
        let refreshedExp = Date().addingTimeInterval(3600).timeIntervalSince1970
        let initialJWT = try makeJWT(claims: [
            "exp": initialExp,
            "https://api.openai.com/auth": ["chatgpt_account_id": "acct_initial_123"],
            "https://api.openai.com/profile": ["email": "alice@example.com"],
        ])
        let refreshedJWT = try makeJWT(claims: [
            "exp": refreshedExp,
            "email": "alice@example.com",
        ]) // intentionally omits chatgpt_account_id to test preservation on refresh

        let refreshStarted = Signal()
        let allowRefreshFinish = Signal()

        let oauthMockClient = MockSSEClient(handlers: [
            // Req 0: exchange authorization code (full URL callback)
            { req, _ in
                let bodyStr = String(data: req.body, encoding: .utf8) ?? ""
                #expect(bodyStr.contains("grant_type=authorization_code"))
                #expect(bodyStr.contains("code=auth_code_url"))
                let json = "{\"access_token\":\"\(initialJWT)\",\"refresh_token\":\"rt_initial\"}"
                return MockSSEClient.sseResponse(chunks: [json])
            },
            // Req 1: exchange authorization code (code#state format)
            { req, _ in
                let bodyStr = String(data: req.body, encoding: .utf8) ?? ""
                #expect(bodyStr.contains("code=auth_code_hash"))
                let json = "{\"access_token\":\"\(initialJWT)\",\"refresh_token\":\"rt_initial\"}"
                return MockSSEClient.sseResponse(chunks: [json])
            },
            // Req 2: coalesced token refresh (omits refresh_token & chatgpt_account_id)
            { req, _ in
                let bodyStr = String(data: req.body, encoding: .utf8) ?? ""
                #expect(bodyStr.contains("grant_type=refresh_token"))
                #expect(bodyStr.contains("refresh_token=rt_initial"))
                await refreshStarted.fire()
                await allowRefreshFinish.wait()
                let json = "{\"access_token\":\"\(refreshedJWT)\"}"
                return MockSSEClient.sseResponse(chunks: [json])
            },
            { request, _ in
                #expect(request.method == "GET")
                #expect(request.url.path.hasSuffix("/codex/models"))
                return MockSSEClient.sseResponse(chunks: [#"{"models":[{"slug":"model-a","context_window":48000,"visibility":"list"},{"slug":"hidden","visibility":"hide"}]}"#])
            },
        ])

        let oauth = JimuCodexOAuth(httpClient: oauthMockClient)
        let auth = try oauth.startAuthorization()
        let components = try #require(URLComponents(url: auth.url, resolvingAgainstBaseURL: false))
        let queryMap = Dictionary(
            uniqueKeysWithValues: (components.queryItems ?? []).compactMap { item -> (String, String)? in
                guard let v = item.value else { return nil }
                return (item.name, v)
            }
        )
        #expect(queryMap["client_id"] == JimuCodexOAuth.clientID)
        #expect(queryMap["response_type"] == "code")
        #expect(queryMap["code_challenge_method"] == "S256")
        #expect(queryMap["state"] == auth.state)
        #expect(queryMap["originator"] == "jimu")
        #expect(queryMap["codex_cli_simplified_flow"] == "true")

        // Verify S256 PKCE challenge matches verifier
        let expectedChallenge = Data(SHA256.hash(data: Data(auth.codeVerifier.utf8)))
            .base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
        #expect(queryMap["code_challenge"] == expectedChallenge)

        // State mismatch or missing state in callback URL must throw
        await #expect(throws: JimuCodexOAuthError.stateMismatch) {
            _ = try await oauth.completeAuthorization(auth, callback: "http://localhost:1455/auth/callback?code=abc&state=wrong")
        }
        await #expect(throws: JimuCodexOAuthError.stateMismatch) {
            _ = try await oauth.completeAuthorization(auth, callback: "http://localhost:1455/auth/callback?code=abc")
        }

        // Complete via full callback URL
        let exchanged = try await oauth.completeAuthorization(
            auth,
            callback: "http://localhost:1455/auth/callback?code=auth_code_url&state=\(auth.state)"
        )
        #expect(exchanged.accessToken == initialJWT)
        #expect(exchanged.refreshToken == "rt_initial")
        #expect(exchanged.accountID == "acct_initial_123")
        #expect(exchanged.email == "alice@example.com")
        #expect(exchanged.expiresAt != nil)

        // Complete via code#state format
        let exchangedHash = try await oauth.completeAuthorization(auth, callback: "auth_code_hash#\(auth.state)")
        #expect(exchangedHash.accountID == "acct_initial_123")

        // Coalesce concurrent refreshes through JimuCodexSubscription (persisting refreshed credentials in store)
        actor SavedCreds {
            var current: JimuCodexCredentials
            var list: [JimuCodexCredentials] = []
            init(initial: JimuCodexCredentials) { self.current = initial }
            func load() -> JimuCodexCredentials { current }
            func append(_ c: JimuCodexCredentials) {
                current = c
                list.append(c)
            }
            func all() -> [JimuCodexCredentials] { list }
        }
        let savedCreds = SavedCreds(initial: exchanged)
        let subscription = JimuCodexSubscription(
            credentials: { await savedCreds.load() },
            onRefresh: { updated in await savedCreds.append(updated) },
            httpClient: oauthMockClient
        )

        let task1 = Task { try await subscription.currentCredentials() }
        await refreshStarted.wait()
        let task2 = Task { try await subscription.currentCredentials() }
        await allowRefreshFinish.fire()

        let c1 = try await task1.value
        let c2 = try await task2.value
        #expect(c1 == c2)
        #expect(c1.accessToken == refreshedJWT)
        #expect(c1.refreshToken == "rt_initial")
        #expect(c1.accountID == "acct_initial_123")
        #expect(await savedCreds.all().count == 1)
        #expect(await oauthMockClient.recordedRequests().count == 3)

        let catalog = try await subscription.availableModels()
        #expect(catalog.map(\.id) == ["model-a"])
        #expect(catalog.first?.contextWindow == 48_000)

        // Wire subscription.requestAuthorizer into JimuAgent (Codex endpoint) and verify dynamic headers + cross-origin protection
        let codexChunks = [
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r_codex_1\"}}\n\n",
            #"data: {"type":"response.output_item.done","output_index":1,"item":{"type":"code_interpreter_call","id":"ci_1","status":"completed"}}"# + "\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"m_1\",\"content\":[{\"type\":\"output_text\",\"text\":\"Authorized ok\"}]}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r_codex_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":12,\"output_tokens\":4,\"total_tokens\":16}}}\n\n",
        ]
        let llmClient = MockSSEClient(handlers: [
            { _, _ in MockSSEClient.sseResponse(chunks: codexChunks) },
        ])
        let codexModel = JimuModel(
            id: "gpt-5.4",
            name: "GPT-5.4",
            provider: "openai-codex",
            api: .openaiCodexResponses,
            baseURL: JimuCodexOAuth.codexBaseURL,
            contextWindow: 128_000,
            maxOutputTokens: 8_192,
            supportsImages: true,
            supportsReasoning: true,
            serverTools: [["type": .string("code_interpreter"), "container": .object(["type": .string("auto")])]]
        )
        let agent = try await JimuAgent.open(
            configuration: JimuConfiguration(
                model: codexModel,
                systemPrompt: "Auth test",
                httpClient: llmClient,
                authorizeRequest: subscription.requestAuthorizer
            )
        )
        let events = try await collectEvents(try await agent.prompt("Ping"))
        #expect(events.last == .turnEnded(stopReason: .stop, userMessageKept: true, errorMessage: nil))

        let llmReqs = await llmClient.recordedRequests()
        #expect(llmReqs.count == 1)
        let body = try JSONDecoder().decode(JSONValue.self, from: llmReqs[0].body)
        #expect(body["tools"]?.arrayValue?.last?["type"]?.stringValue == "code_interpreter")
        #expect(events.contains { event in
            if case .providerOutput(_, let data) = event { return data["id"]?.stringValue == "ci_1" }
            return false
        })
        let headerMap = Dictionary(
            llmReqs[0].headers.map { ($0.0.lowercased(), $0.1) },
            uniquingKeysWith: { _, latest in latest }
        )
        #expect(headerMap["authorization"] == "Bearer \(refreshedJWT)")
        #expect(headerMap["chatgpt-account-id"] == "acct_initial_123")
        #expect(headerMap["openai-beta"] == "responses=experimental")
        #expect(headerMap["originator"] == "jimu")

        // Switching to a non-Codex host MUST reject attaching ChatGPT bearer tokens before hitting network
        try await agent.setModel(testModel())
        let blockedEvents = try await collectEvents(try await agent.prompt("Should not leak token"))
        if case .turnEnded(let reason, _, _) = blockedEvents.last {
            #expect(reason == .error)
        } else {
            Issue.record("Expected blocked cross-origin request to end in .error")
        }
        #expect(await llmClient.recordedRequests().count == 1)

        await agent.close()
    }

    @Test("6. Skill discovery via jimu_discover_skills & live JimuSkillCatalog directory watcher (zero Task.sleep)")
    func skillDiscoveryAndWatcherE2E() async throws {
        let tmpDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("jimu-skills-e2e-\(UUID().uuidString)", isDirectory: true)
        let alphaDir = tmpDir.appendingPathComponent("alpha", isDirectory: true)
        let hiddenDir = tmpDir.appendingPathComponent("hidden", isDirectory: true)
        try FileManager.default.createDirectory(at: alphaDir, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: hiddenDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let alphaSkill = alphaDir.appendingPathComponent("SKILL.md")
        let hiddenSkill = hiddenDir.appendingPathComponent("SKILL.md")
        try """
        ---
        name: alpha
        description: Alpha skill v1
        ---
        # Alpha
        Instructions v1.
        """.write(to: alphaSkill, atomically: true, encoding: .utf8)
        try """
        ---
        name: hidden
        description: Manual only skill
        disable-model-invocation: true
        ---
        # Hidden
        """.write(to: hiddenSkill, atomically: true, encoding: .utf8)

        let discovered = try JimuSkillDiscovery.discover(roots: [tmpDir])
        #expect(discovered.skills.count == 2)
        let alphaEntry = try #require(discovered.skills.first { $0.name == "alpha" })
        let hiddenEntry = try #require(discovered.skills.first { $0.name == "hidden" })
        #expect(alphaEntry.description == "Alpha skill v1")
        #expect(alphaEntry.disableModelInvocation == false)
        #expect(alphaEntry.revision.count == 16)
        #expect(hiddenEntry.disableModelInvocation == true)
        #expect(discovered.prompt.contains("<available_skills>"))
        #expect(discovered.prompt.contains("<name>alpha</name>"))
        #expect(discovered.prompt.contains("<description>Alpha skill v1</description>"))
        #expect(!discovered.prompt.contains("<name>hidden</name>"))

        // Empty root produces empty prompt
        let emptyDir = tmpDir.appendingPathComponent("empty", isDirectory: true)
        try FileManager.default.createDirectory(at: emptyDir, withIntermediateDirectories: true)
        let emptyCatalog = try JimuSkillDiscovery.discover(roots: [emptyDir])
        #expect(emptyCatalog.skills.isEmpty)
        #expect(emptyCatalog.prompt.isEmpty)

        // Live event-driven watcher (zero Task.sleep)
        let catalog = JimuSkillCatalog(roots: [tmpDir])
        let updateTask = Task { () -> Bool in
            var iter = catalog.updates.makeAsyncIterator()
            return await iter.next() != nil
        }

        // Modify SKILL.md and add a new skill directory to trigger kqueue watcher immediately
        try """
        ---
        name: alpha
        description: Alpha skill v2
        ---
        # Alpha
        Instructions v2.
        """.write(to: alphaSkill, atomically: true, encoding: .utf8)

        let sawUpdate = await updateTask.value
        #expect(sawUpdate == true)

        let refreshed = try await catalog.discover()
        let updatedAlpha = try #require(refreshed.skills.first { $0.name == "alpha" })
        #expect(updatedAlpha.description == "Alpha skill v2")
        #expect(updatedAlpha.revision != alphaEntry.revision)

        await catalog.close()
    }

    @Test("7. JimuWorkspaceTools (read, write, edit, find, bash) with JimuToolApproval E2E")
    func workspaceToolsE2E() async throws {
        let workspace = FileManager.default.temporaryDirectory
            .appendingPathComponent("jimu-ws-e2e-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: workspace, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: workspace) }

        // Seed an ignored .git file and a minimal valid 1x1 PNG
        let gitDir = workspace.appendingPathComponent(".git", isDirectory: true)
        try FileManager.default.createDirectory(at: gitDir, withIntermediateDirectories: true)
        try "ignored".write(to: gitDir.appendingPathComponent("config"), atomically: true, encoding: .utf8)
        let pngBytes = Data([
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A,
            0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
            0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01,
            0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
            0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41,
            0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
            0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
            0x42, 0x60, 0x82,
        ])
        let pngURL = workspace.appendingPathComponent("pixel.png")
        try pngBytes.write(to: pngURL)

        let approvalLog = ApprovalLog(script: [
            .allowPlugin, // write -> grants plugin write access so edit skips prompting
            .allowOnce,   // bash #1 (dangerous -> always prompts)
            .allowOnce,   // bash #2 (dangerous -> always prompts)
        ])
        let approval = JimuToolApproval { req in
            await approvalLog.next(for: req)
        }

        let wsTools = JimuWorkspaceTools(
            workspace: workspace,
            approval: approval,
            pluginID: "ws-plugin",
            environment: { ["JIMU_WS_ENV": "env_ok"] },
            shellOutputLimit: 32
        )
        let tools = wsTools.tools([.readFile, .writeFile, .editFile, .findFiles, .shell])

        let mockClient = MockSSEClient(handlers: [
            // 1. write nested file
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(
                    id: "tc_1",
                    name: "write",
                    argumentsJSON: "{\"path\":\"sub/notes.txt\",\"content\":\"line1\\nline2\\nline3\"}"
                ))
            },
            // 2. edit unique line (uses cached write grant!)
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(
                    id: "tc_2",
                    name: "edit",
                    argumentsJSON: "{\"path\":\"sub/notes.txt\",\"oldText\":\"line2\",\"newText\":\"LINE_TWO\"}"
                ))
            },
            // 3. read with offset & limit (readOnly -> no prompt)
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(
                    id: "tc_3",
                    name: "read",
                    argumentsJSON: "{\"path\":\"sub/notes.txt\",\"offset\":2,\"limit\":2}"
                ))
            },
            // 4. read PNG image (readOnly -> returns image content part)
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(
                    id: "tc_4",
                    name: "read",
                    argumentsJSON: "{\"path\":\"pixel.png\"}"
                ))
            },
            // 5. find files (skips .git)
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(
                    id: "tc_5",
                    name: "find",
                    argumentsJSON: "{\"pattern\":\"*.txt\"}"
                ))
            },
            // 6. bash success with custom env + truncation
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(
                    id: "tc_6",
                    name: "bash",
                    argumentsJSON: "{\"command\":\"printf '%s:%s' \\\"$JIMU_WS_ENV\\\" \\\"0123456789abcdefghijklmnopqrstuvwxyz\\\"\",\"timeout_ms\":2500}"
                ))
            },
            // 7. bash non-zero exit
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(
                    id: "tc_7",
                    name: "bash",
                    argumentsJSON: "{\"command\":\"echo boom && exit 7\",\"timeout_ms\":2000}"
                ))
            },
            // 8. final response
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Workspace tools verified"))
            },
        ])

        let agent = try await JimuAgent.open(
            configuration: JimuConfiguration(
                model: testModel(),
                systemPrompt: "Workspace tool test",
                tools: tools,
                enableDeferredGateway: false,
                httpClient: mockClient
            )
        )

        let events = try await collectEvents(try await agent.prompt("Run workspace tools"))
        #expect(events.last == .turnEnded(stopReason: .stop, userMessageKept: true, errorMessage: nil))

        let toolResults = events.compactMap { ev -> (String, String, JimuToolOutput, Bool)? in
            if case .toolFinished(let id, let name, let res, let isErr) = ev {
                return (id, name, res, isErr)
            }
            return nil
        }
        #expect(toolResults.count == 7)

        // 1. write created file with 0600 permissions
        #expect(toolResults[0].1 == "write" && toolResults[0].3 == false)
        var st = Darwin.stat()
        #expect(stat(workspace.appendingPathComponent("sub/notes.txt").path, &st) == 0)
        #expect((st.st_mode & 0o777) == 0o600)

        // 2. edit succeeded without re-prompting
        #expect(toolResults[1].1 == "edit" && toolResults[1].3 == false)

        // 3. read offset=2, limit=2
        #expect(toolResults[2].1 == "read" && toolResults[2].3 == false)
        #expect(toolResults[2].2.textOutput == "2: LINE_TWO\n3: line3")

        // 4. read image returns JimuContentPart.image
        #expect(toolResults[3].1 == "read" && toolResults[3].3 == false)
        #expect(toolResults[3].2.content == [
            .text("image/png, 1×1 pixels."),
            .image(data: pngBytes.base64EncodedString(), mimeType: "image/png"),
        ])

        // 5. find matched sub/notes.txt and skipped .git
        #expect(toolResults[4].1 == "find" && toolResults[4].3 == false)
        #expect(toolResults[4].2.textOutput == "sub/notes.txt")

        // 6. bash success with env & output_truncated
        #expect(toolResults[5].1 == "bash" && toolResults[5].3 == false)
        let bashOk = try #require(toolResults[5].2.structuredContent)
        #expect(bashOk["exit_code"]?.intValue == 0)
        #expect(bashOk["output_truncated"]?.boolValue == true)
        #expect(bashOk["output"]?.stringValue?.hasPrefix("env_ok:") == true)
        #expect((bashOk["output"]?.stringValue?.utf8.count ?? 0) <= 32)

        // 7. bash non-zero exit sets isError = true
        #expect(toolResults[6].1 == "bash" && toolResults[6].3 == true)
        let bashErr = try #require(toolResults[6].2.structuredContent)
        #expect(bashErr["exit_code"]?.intValue == 7)
        #expect(bashErr["output"]?.stringValue?.contains("boom") == true)
        var redacted = toolResults[6].2
        redacted.content = [.text(redacted.textOutput.replacingOccurrences(of: "boom", with: "[redacted]"))]
        #expect(redacted.structuredContent == nil)


        // Approval sequence: write (allowPlugin), bash #1 (allowOnce), bash #2 (allowOnce); read/find/edit skipped
        let recordedApprovals = await approvalLog.recorded()
        #expect(recordedApprovals == [
            "ws-plugin:write:write",
            "ws-plugin:bash:dangerous",
            "ws-plugin:bash:dangerous",
        ])

        await agent.close()
    }

    @Test("Scoped skills resolve explicit mentions and budgeted tools remain callable through the gateway")
    func scopedSkillsAndAutoDeferral() async throws {
        let workspace = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let cwd = workspace.appendingPathComponent("nested")
        defer { try? FileManager.default.removeItem(at: workspace) }
        for path in [cwd, workspace.appendingPathComponent(".git")] {
            try FileManager.default.createDirectory(at: path, withIntermediateDirectories: true)
        }
        for name in ["fixture-skill", "disabled-skill"] {
            let directory = workspace.appendingPathComponent(".agents/skills/\(name)")
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            try "---\nname: \(name)\ndescription: A project skill\n---\n# Fixture\n"
                .write(to: directory.appendingPathComponent("SKILL.md"), atomically: true, encoding: .utf8)
        }
        let discovery = JimuSkillDiscovery.Configuration(
            cwd: cwd, includeUserSkills: false, rules: [.init(.byName("disabled-skill"), enabled: false)]
        )
        let catalog = try JimuSkillDiscovery.discover(config: discovery)
        #expect(catalog.skills.map(\.name) == ["fixture-skill"])

        let mockClient = MockSSEClient(handlers: [
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(
                id: "delegation", name: "call_tool",
                argumentsJSON: #"{"name":"deferred_echo","arguments":{}}"#
            )) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Complete")) },
        ])
        let echo = JimuTool(name: "deferred_echo", description: "Echo", parameters: ["type": "object"]) {
            _, _ in .text("called directly")
        }
        let config = JimuConfiguration(
            model: testModel(),
            tools: [echo],
            skillDiscovery: discovery,
            autoDeferThresholdBytes: 0,
            httpClient: mockClient
        )
        let agent = try await JimuAgent.open(configuration: config)
        let events = try await collectEvents(try await agent.prompt("Use $fixture-skill"))
        let delegated = try #require(events.compactMap { event -> JimuToolOutput? in
            guard case .toolFinished(_, "call_tool", let output, false) = event else { return nil }
            return output
        }.first)
        #expect(delegated.textOutput == "called directly")
        #expect(delegated.details["delegated_tool"]?["name"] == "deferred_echo")
        let request = try #require(await mockClient.recordedRequests().first)
        let body = try JSONDecoder().decode(JSONValue.self, from: request.body)
        let toolNames = body["tools"]?.arrayValue?.compactMap { $0["function"]?["name"]?.stringValue }
        #expect(toolNames?.contains("call_tool") == true)
        #expect(toolNames?.contains("deferred_echo") == false)
        let userContent = body["messages"]?.arrayValue?.first?["content"]?.stringValue ?? ""
        #expect(userContent.contains(#"<skill name="fixture-skill""#))
        #expect(userContent.contains("# Fixture"))
        #expect(try await agent.removeTools(named: ["deferred_echo"]) == 1)
        await agent.close()
    }

    @Test("8. Review regressions: OAuth account-switch guard, lossless Int64 JSONValue, CRLF read, write cancellation, tool registry sync, skill removal & FFI persistence error")
    func reviewRegressionsE2E() async throws {
        // #35: Lossless Int64 round-trip in JSONValue (above IEEE-754 2^53 safe integer bound)
        let bigID: Int64 = 9_007_199_254_740_993
        let rawBigJSON = Data("{\"id\":\(bigID),\"flt\":1.5}".utf8)
        let decodedBig = try JSONDecoder().decode(JSONValue.self, from: rawBigJSON)
        #expect(decodedBig["id"] == .integer(bigID))
        #expect(decodedBig["id"]?.int64Value == bigID)
        #expect(decodedBig["id"]?.intValue == Int(bigID))
        #expect(decodedBig["flt"]?.doubleValue == 1.5)
        let reencodedBig = try JSONEncoder().encode(decodedBig)
        let roundTrippedBig = try JSONDecoder().decode(JSONValue.self, from: reencodedBig)
        #expect(roundTrippedBig["id"]?.int64Value == bigID)

        // #2: JimuCodexSubscription must not clobber Account B when Account A's refresh finishes late
        func makeExpJWT(accountID: String, expOffset: TimeInterval) throws -> String {
            func b64url(_ data: Data) -> String {
                data.base64EncodedString()
                    .replacingOccurrences(of: "+", with: "-")
                    .replacingOccurrences(of: "/", with: "_")
                    .replacingOccurrences(of: "=", with: "")
            }
            let header = try JSONSerialization.data(withJSONObject: ["alg": "none", "typ": "JWT"])
            let payload = try JSONSerialization.data(withJSONObject: [
                "exp": Date().addingTimeInterval(expOffset).timeIntervalSince1970,
                "https://api.openai.com/auth": ["chatgpt_account_id": accountID],
            ])
            return "\(b64url(header)).\(b64url(payload)).sig"
        }

        let acctAInitial = try JimuCodexCredentials(
            accessToken: makeExpJWT(accountID: "acct_A", expOffset: 30),
            refreshToken: "rt_A_old"
        ).normalized()
        let acctARefreshedJWT = try makeExpJWT(accountID: "acct_A", expOffset: 3600)
        let acctB = try JimuCodexCredentials(
            accessToken: makeExpJWT(accountID: "acct_B", expOffset: 3600),
            refreshToken: "rt_B"
        ).normalized()

        actor AccountStore {
            var active: JimuCodexCredentials
            var saved: [JimuCodexCredentials] = []
            init(_ initial: JimuCodexCredentials) { self.active = initial }
            func load() -> JimuCodexCredentials { active }
            func switchTo(_ next: JimuCodexCredentials) { active = next }
            func save(_ creds: JimuCodexCredentials) {
                active = creds
                saved.append(creds)
            }
            func history() -> [JimuCodexCredentials] { saved }
        }

        let store = AccountStore(acctAInitial)
        let refreshAStarted = Signal()
        let allowRefreshAFinish = Signal()
        let oauthClient = MockSSEClient(handlers: [
            { _, _ in
                await refreshAStarted.fire()
                await allowRefreshAFinish.wait()
                return MockSSEClient.sseResponse(chunks: [
                    "{\"access_token\":\"\(acctARefreshedJWT)\",\"refresh_token\":\"rt_A_new\"}"
                ])
            }
        ])
        let sub = JimuCodexSubscription(
            credentials: { await store.load() },
            onRefresh: { updated in await store.save(updated) },
            httpClient: oauthClient
        )

        let refreshATask = Task { try await sub.currentCredentials() }
        await refreshAStarted.wait()
        // Switch active account to B while A's refresh is suspended!
        await store.switchTo(acctB)
        let fetchedB = try await sub.currentCredentials()
        #expect(fetchedB.accountID == "acct_B")
        await allowRefreshAFinish.fire()
        _ = try await refreshATask.value
        // B must remain intact on disk and onRefresh(A) must NOT have been called!
        #expect(await store.load().accountID == "acct_B")
        #expect(await store.history().isEmpty)
        // Switching back to A retries saving A's pending rotated credentials!
        await store.switchTo(acctAInitial)
        let restoredA = try await sub.currentCredentials()
        #expect(restoredA.refreshToken == "rt_A_new")
        #expect(await store.load().refreshToken == "rt_A_new")

        // #36 & #37: CRLF read slicing + cancelled write must not execute
        let tmpDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("jimu-reg-e2e-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let crlfFile = tmpDir.appendingPathComponent("crlf.txt")
        try Data("alpha\r\nbeta\r\ngamma".utf8).write(to: crlfFile)

        let wsTools = JimuWorkspaceTools(workspace: tmpDir)
        let readTool = try #require(wsTools.tools([.readFile]).first)
        let writeTool = try #require(wsTools.tools([.writeFile]).first)
        let dummyCtx = JimuToolCallContext(toolCallID: "c1", toolName: "read") { _ in }

        let line2 = try await readTool.execute(dummyCtx, ["path": "crlf.txt", "offset": 2, "limit": 1])
        #expect(line2.textOutput == "2: beta\n[Showing lines 2-2 of 3. Use offset=3 to read more.]")
        let lines23 = try await readTool.execute(dummyCtx, ["path": "crlf.txt", "offset": 2, "limit": 2])
        #expect(lines23.textOutput == "2: beta\n3: gamma")

        let cancelledTarget = tmpDir.appendingPathComponent("should_not_exist.txt")
        let cancelledWriteTask = Task {
            try await writeTool.execute(dummyCtx, ["path": "should_not_exist.txt", "content": "nope"])
        }
        cancelledWriteTask.cancel()
        _ = try? await cancelledWriteTask.value
        #expect(!FileManager.default.fileExists(atPath: cancelledTarget.path))

        // #11 & #38 & #7: Resident tool collision/removal safety, skill deletion reload, and FFI persistence error
        let skillRoot = tmpDir.appendingPathComponent("skills", isDirectory: true)
        let oneSkillDir = skillRoot.appendingPathComponent("demo", isDirectory: true)
        try FileManager.default.createDirectory(at: oneSkillDir, withIntermediateDirectories: true)
        let skillFile = oneSkillDir.appendingPathComponent("SKILL.md")
        try "---\nname: demo\ndescription: Demo skill\n---\n# Demo\n".write(to: skillFile, atomically: true, encoding: .utf8)

        let journalURL = tmpDir.appendingPathComponent("ffi-reg.jsonl")
        let residentBusyStarted = Signal()
        let residentBusyRelease = Signal()

        let residentEcho = JimuTool(
            name: "res_echo",
            description: "Resident echo",
            parameters: ["type": "object", "properties": ["id": ["type": "integer"]], "required": ["id"]],
            deferred: false
        ) { _, args in
            let idVal = args["id"]?.int64Value ?? 0
            return .text("resident:\(idVal)")
        }
        let blockerTool = JimuTool(
            name: "blocker",
            description: "Blocks until released",
            parameters: ["type": "object", "properties": [:]],
            deferred: false
        ) { _, _ in
            await residentBusyStarted.fire()
            await residentBusyRelease.wait()
            return .text("unblocked")
        }
        let dynToolV1 = JimuTool(
            name: "dyn_tool",
            description: "Dynamic v1",
            parameters: ["type": "object", "properties": [:]],
            deferred: true
        ) { _, _ in .text("dyn:v1") }
        let dynToolV2 = JimuTool(
            name: "dyn_tool",
            description: "Dynamic v2",
            parameters: ["type": "object", "properties": [:]],
            deferred: true
        ) { _, _ in .text("dyn:v2") }

        let mockClient = MockSSEClient(handlers: [
            // Turn 1: call blocker (while running, test busy upsertTools rejection!) -> then call call_tool(dyn_tool) -> text
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "t1", name: "blocker", argumentsJSON: "{}")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "t2", name: "call_tool", argumentsJSON: "{\"name\":\"dyn_tool\",\"arguments\":{}}")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "t3", name: "res_echo", argumentsJSON: "{\"id\":\(bigID)}")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Turn 1 done")) },
            // Turn 2 (after deleting skill & calling reloadSkills + removeTools(["res_echo"])): call res_echo again!
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "t4", name: "res_echo", argumentsJSON: "{\"id\":\(bigID)}")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Turn 2 done")) },
            // Turn 3 (read-only journal -> persistence error!)
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Should fail persistence")) },
        ])

        let agent = try await JimuAgent.open(
            configuration: JimuConfiguration(
                model: testModel(),
                systemPrompt: "Regression test",
                tools: [residentEcho, blockerTool, dynToolV1],
                skillRoots: [skillRoot],
                enableDeferredGateway: true,
                persistenceURL: journalURL,
                httpClient: mockClient
            )
        )

        // Resident collision in upsertTools must be rejected
        await #expect(throws: JimuError.self) {
            try await agent.upsertTools([residentEcho])
        }

        // Start Turn 1; while blocker is active, upsertTools([dynToolV2]) must fail with .busy AND NOT overwrite dynToolV1!
        let t1Stream = try await agent.prompt("Run turn 1")
        let t1Task = Task { try await collectEvents(t1Stream) }
        await residentBusyStarted.wait()
        await #expect(throws: JimuError.busy) {
            try await agent.upsertTools([dynToolV2])
        }
        await residentBusyRelease.fire()
        let t1Events = try await t1Task.value
        let dynResult = t1Events.compactMap { ev -> String? in
            if case .toolFinished(_, "call_tool", let res, false) = ev { return res.textOutput }
            return nil
        }.first
        #expect(dynResult == "dyn:v1")
        let bigEchoResult = t1Events.compactMap { ev -> String? in
            if case .toolFinished(_, "res_echo", let res, false) = ev { return res.textOutput }
            return nil
        }.first
        #expect(bigEchoResult == "resident:\(bigID)")

        // #11: removeTools(["res_echo"]) returns 0 and must NOT remove res_echo from Swift bridge!
        let removedRes = try await agent.removeTools(named: ["res_echo"])
        #expect(removedRes == 0)

        // #38: Deleting the last skill sends an incremental removal reminder.
        try FileManager.default.removeItem(at: oneSkillDir)
        let skillChanged = try await agent.reloadSkills()
        #expect(skillChanged == true)

        let t2Events = try await collectEvents(try await agent.prompt("Run turn 2"))
        #expect(t2Events.contains { ev in
            if case .contextAppended(let name, let text) = ev {
                return name == "context" && text == "# Skills changed\nThe demo skill has been removed and is unavailable."
            }
            return false
        })
        #expect(t2Events.contains { ev in
            if case .toolFinished(_, "res_echo", let res, false) = ev {
                return res.textOutput == "resident:\(bigID)"
            }
            return false
        })

        // #7: Make journal read-only so append_message fails during Turn 3 -> TurnEnded must report .error!
        try FileManager.default.setAttributes([.posixPermissions: 0o444], ofItemAtPath: journalURL.path)
        defer {
            try? FileManager.default.setAttributes([.posixPermissions: 0o644], ofItemAtPath: journalURL.path)
        }
        let t3Events = try await collectEvents(try await agent.prompt("Run turn 3 unwritable"))
        if case .turnEnded(let reason, _, let errMsg) = t3Events.last {
            #expect(reason == .error)
            #expect(errMsg?.contains("failed to persist session message") == true)
        } else {
            Issue.record("Expected TurnEnded(.error) on persistence failure, got \(String(describing: t3Events.last))")
        }

        await agent.close()
    }

    @Test("Tool output redaction, workspace tool background lifecycle, reopen baseline and full skills catalog")
    func reviewBatch1SwiftRegressions() async throws {
        // 1. JimuToolOutput.content.didSet clears structuredContent on plain-text or truncated redaction,
        // while keeping JSON-preserving object redactions synchronized.
        var plainBacked = JimuToolOutput(
            content: [.text("secret=token123")],
            structuredContent: .object(["exit_code": .integer(0), "output": .string("secret=token123"), "output_truncated": .bool(false)])
        )
        plainBacked.content = [.text("secret=[REDACTED]")]
        #expect(plainBacked.structuredContent == nil)

        var jsonBacked = JimuToolOutput.json(.object(["exit_code": .integer(0), "output": .string("secret=token123"), "output_truncated": .bool(false)]))
        jsonBacked.content = [.text(jsonBacked.textOutput.replacingOccurrences(of: "token123", with: "[REDACTED]"))]
        #expect(jsonBacked.structuredContent?["output"]?.stringValue == "secret=[REDACTED]")

        jsonBacked.content = [.text("truncated non-json")]
        #expect(jsonBacked.structuredContent == nil)

        // 2. JimuWorkspaceTools(workspace:).tools([.execCommand, .monitor]) delivers backgroundEvents
        // through agent.backgroundEvents and shuts down background processes on agent.close().
        let tmpDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("jimu-batch1-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let pidFile = tmpDir.appendingPathComponent("bg.pid")
        let wsTools = JimuWorkspaceTools(workspace: tmpDir)
        let builtTools = wsTools.tools([.execCommand, .monitor])
        let mockClient = MockSSEClient(handlers: [
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(
                    id: "bg_quick",
                    name: "monitor",
                    argumentsJSON: "{\"action\":\"start\",\"name\":\"quick\",\"command\":\"printf 'done\\n'\",\"notify\":\"exit\"}"
                ))
            },
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(
                    id: "bg_hold",
                    name: "monitor",
                    argumentsJSON: "{\"action\":\"start\",\"name\":\"hold\",\"command\":\"echo $$ > bg.pid; tail -f /dev/null\",\"notify\":\"exit\"}"
                ))
            },
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Background started"))
            },
        ])
        let bgAgent = try await JimuAgent.open(
            configuration: JimuConfiguration(
                model: testModel(),
                systemPrompt: "Background lifecycle test",
                tools: builtTools,
                enableDeferredGateway: false,
                httpClient: mockClient
            )
        )
        let bgEventTask = Task { () -> JimuBackgroundEvent? in
            for await event in bgAgent.backgroundEvents {
                if event.type == .monitorExited {
                    return event
                }
            }
            return nil
        }
        let bgTurn = try await collectEvents(try await bgAgent.prompt("Start background"))
        #expect(bgTurn.last == .turnEnded(stopReason: .stop, userMessageKept: true, errorMessage: nil))
        let monitorEvent = await bgEventTask.value
        #expect(monitorEvent?.type == .monitorExited)
        #expect(monitorEvent?.reason == "exited")
        await bgAgent.close()
        if let pidText = try? String(contentsOf: pidFile, encoding: .utf8).trimmingCharacters(in: .whitespacesAndNewlines),
           let pid = Int32(pidText) {
            #expect(kill(pid, 0) != 0)
        }

        // 3. Reopening a persisted session keeps baseline.tools resident in original order despite
        // a smaller autoDeferThresholdBytes, and skillRoots-only sessions inject <available_skills> cleanly.
        let journalURL = tmpDir.appendingPathComponent("reopen.jsonl")
        let skillRoot = tmpDir.appendingPathComponent("skills", isDirectory: true)
        let demoSkillDir = skillRoot.appendingPathComponent("demo", isDirectory: true)
        try FileManager.default.createDirectory(at: demoSkillDir, withIntermediateDirectories: true)
        try """
        ---
        name: demo
        description: Demo skill
        ---
        # Demo
        """.write(to: demoSkillDir.appendingPathComponent("SKILL.md"), atomically: true, encoding: .utf8)

        let alphaTool = JimuTool(name: "alpha_tool", description: String(repeating: "a", count: 200)) { _, _ in .text("a") }
        let betaTool = JimuTool(name: "beta_tool", description: String(repeating: "b", count: 200)) { _, _ in .text("b") }

        let openMock = MockSSEClient(handlers: [
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "ok1")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "ok2")) },
        ])
        var firstConfig = JimuConfiguration(
            model: testModel(),
            systemPrompt: "Reopen baseline test",
            tools: [alphaTool, betaTool],
            skillRoots: [skillRoot],
            enableDeferredGateway: true,
            persistenceURL: journalURL,
            httpClient: openMock
        )
        firstConfig.autoDeferThresholdBytes = 100_000
        let first = try await JimuAgent.open(configuration: firstConfig)
        _ = try await collectEvents(try await first.prompt("turn 1"))
        await first.close()

        var reopenedConfig = JimuConfiguration(
            model: testModel(),
            systemPrompt: "Reopen baseline test",
            tools: [betaTool, alphaTool],
            skillRoots: [skillRoot],
            enableDeferredGateway: true,
            persistenceURL: journalURL,
            httpClient: openMock
        )
        reopenedConfig.autoDeferThresholdBytes = 1
        let reopened = try await JimuAgent.open(configuration: reopenedConfig)
        _ = try await collectEvents(try await reopened.prompt("turn 2"))
        await reopened.close()

        let bodies = await openMock.recordedRequests().map(\.body)
        #expect(bodies.count == 2)
        let extractToolNames: (Data) throws -> [String] = { body in
            ((try JSONDecoder().decode(JSONValue.self, from: body))["tools"]?.arrayValue ?? [])
                .compactMap { $0["function"]?["name"]?.stringValue ?? $0["name"]?.stringValue }
        }
        let firstNames = try extractToolNames(bodies[0])
        let secondNames = try extractToolNames(bodies[1])
        #expect(firstNames == ["alpha_tool", "beta_tool", "tool_search", "call_tool"])
        #expect(firstNames == secondNames)
        let firstBody = String(decoding: bodies[0], as: UTF8.self)
        #expect(firstBody.contains("<available_skills>") && firstBody.contains("<name>demo</name>"))
    }

    @Test("autoReloadSkills default true vs false opt-out E2E")
    func autoReloadSkillsToggleE2E() async throws {
        let tmpDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("jimu-autoreload-\(UUID().uuidString)", isDirectory: true)
        let skillRoot = tmpDir.appendingPathComponent("skills", isDirectory: true)
        try FileManager.default.createDirectory(at: skillRoot, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        func writeSkill(_ name: String) throws {
            let dir = skillRoot.appendingPathComponent(name, isDirectory: true)
            try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
            try "---\nname: \(name)\ndescription: Skill \(name)\n---\n# \(name)\n"
                .write(to: dir.appendingPathComponent("SKILL.md"), atomically: true, encoding: .utf8)
        }
        try writeSkill("alpha")

        // 1. Default autoReloadSkills == true picks up added skill automatically before turn 2.
        let autoMock = MockSSEClient(handlers: [
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "t1")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "t2")) },
        ])
        let autoAgent = try await JimuAgent.open(
            configuration: JimuConfiguration(
                model: testModel(),
                systemPrompt: "Auto reload test",
                skillRoots: [skillRoot],
                enableDeferredGateway: false,
                httpClient: autoMock
            )
        )
        _ = try await collectEvents(try await autoAgent.prompt("turn 1"))
        try writeSkill("beta")
        let autoTurn2 = try await collectEvents(try await autoAgent.prompt("turn 2"))
        #expect(autoTurn2.contains { ev in
            if case .contextAppended(let name, let text) = ev {
                return name == "context" && text.contains("# Skills changed") && text.contains("beta")
            }
            return false
        })
        await autoAgent.close()

        // 2. autoReloadSkills == false skips per-turn and post-compaction rescan until reloadSkills() is explicitly called.
        let manualMock = MockSSEClient(handlers: [
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "m1")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "m2")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "m3")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Compacted summary")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "m4")) },
        ])
        let manualAgent = try await JimuAgent.open(
            configuration: JimuConfiguration(
                model: testModel(),
                systemPrompt: "Manual reload test",
                skillRoots: [skillRoot],
                autoReloadSkills: false,
                enableDeferredGateway: false,
                compaction: JimuCompactionConfig(enabled: true, reserveTokens: 200, keepRecentTokens: 0),
                httpClient: manualMock
            )
        )
        _ = try await collectEvents(try await manualAgent.prompt("turn 1"))
        try writeSkill("gamma")
        let manualTurn2 = try await collectEvents(try await manualAgent.prompt("turn 2"))
        #expect(!manualTurn2.contains { ev in
            if case .contextAppended(_, let text) = ev { return text.contains("# Skills changed") }
            return false
        })
        #expect(try await manualAgent.reloadSkills() == true)
        let manualTurn3 = try await collectEvents(try await manualAgent.prompt("turn 3"))
        #expect(manualTurn3.contains { ev in
            if case .contextAppended(let name, let text) = ev {
                return name == "context" && text.contains("# Skills changed") && text.contains("gamma")
            }
            return false
        })

        // Add delta on disk before compaction; compaction must NOT silently rescan when autoReloadSkills == false.
        try writeSkill("delta")
        #expect(try await manualAgent.compact() != nil)
        _ = try await collectEvents(try await manualAgent.prompt("turn 4"))
        let postCompactBody = String(
            decoding: try #require(await manualMock.recordedRequests().last).body,
            as: UTF8.self
        )
        #expect(postCompactBody.contains("<available_skills>") && postCompactBody.contains("<name>gamma</name>"))
        #expect(!postCompactBody.contains("<name>delta</name>"))
        await manualAgent.close()
    }

    @Test("steer is rejected during auto-compaction and does not duplicate on next turn E2E")
    func steerRejectedDuringAutoCompactionE2E() async throws {
        let compactionEntered = Signal()
        let compactionRelease = Signal()
        let followupText = "Followup sent during auto compaction"

        let mockClient = MockSSEClient(handlers: [
            // Turn 1: high prompt token usage leaves history above threshold (no Post-Turn compaction).
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Turn 1 reply", promptTokens: 1_450))
            },
            // Turn 2 Pre-Turn auto-compaction summary request: pause deterministically until test invokes steer().
            { _, _ in
                await compactionEntered.fire()
                await compactionRelease.wait()
                return MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Summary of turn 1"))
            },
            // Turn 2 model response after Pre-Turn compaction completes.
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Turn 2 reply"))
            },
            // Turn 3: host sends the rejected message as a normal next turn.
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Turn 3 reply"))
            },
        ])

        let agent = try await JimuAgent.open(
            configuration: JimuConfiguration(
                model: testModel(contextWindow: 1_500, maxOutputTokens: 200),
                systemPrompt: "Compaction steer test",
                enableDeferredGateway: false,
                compaction: JimuCompactionConfig(enabled: true, reserveTokens: 200, keepRecentTokens: 0),
                httpClient: mockClient
            )
        )

        let t1Events = try await collectEvents(try await agent.prompt("Start turn 1"))
        #expect(!t1Events.contains { if case .compactionStarted = $0 { return true }; return false })

        let t2Stream = try await agent.prompt("Start turn 2")
        let t2Task = Task { try await collectEvents(t2Stream) }

        await compactionEntered.wait()
        let accepted = await agent.steer(text: followupText)
        #expect(accepted == false)
        await compactionRelease.fire()

        let t2Events = try await t2Task.value
        #expect(t2Events.contains { if case .compactionStarted = $0 { return true }; return false })
        #expect(t2Events.contains { if case .compactionEnded = $0 { return true }; return false })
        #expect(!t2Events.contains { if case .steered = $0 { return true }; return false })

        let t3Events = try await collectEvents(try await agent.prompt(followupText))
        #expect(t3Events.last == .turnEnded(stopReason: .stop, userMessageKept: true, errorMessage: nil))

        let requests = await mockClient.recordedRequests()
        #expect(requests.count == 4)
        let t3Body = String(decoding: requests[3].body, as: UTF8.self)
        let occurrences = t3Body.components(separatedBy: followupText).count - 1
        #expect(occurrences == 1)

        await agent.close()
    }

    @Test("17. Mid-turn multimodal steer delivers text + image in-turn while preserving request prefix")
    func steerMultimodalContentPreservesPrefixE2E() async throws {
        let toolStarted = Signal()
        let toolAllowFinish = Signal()
        let pngBase64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="

        let stepTool = JimuTool(
            name: "wait_step",
            description: "Tool during which multimodal steer arrives",
            parameters: ["type": "object", "properties": [:]]
        ) { _, _ in
            await toolStarted.fire()
            await toolAllowFinish.wait()
            return .text("step-finished")
        }

        let mockClient = MockSSEClient(handlers: [
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "tc_img_1", name: "wait_step", argumentsJSON: "{}")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Got your screenshot")) },
        ])

        let agent = try await JimuAgent.open(
            configuration: JimuConfiguration(
                model: testModel(),
                systemPrompt: "Multimodal steer test",
                tools: [stepTool],
                httpClient: mockClient
            )
        )

        #expect(await agent.steer(content: [.text("idle")], id: "idle-img") == false)
        #expect(await agent.steer(content: [], id: "empty-img") == false)

        let stream = try await agent.prompt("Run step")
        let collectorTask = Task { try await collectEvents(stream) }

        await toolStarted.wait()
        let accepted = await agent.steer(
            content: [
                .text("Can you hide this banner?"),
                .image(data: pngBase64, mimeType: "image/png"),
            ],
            id: "steer-img-1"
        )
        #expect(accepted == true)
        await toolAllowFinish.fire()

        let events = try await collectorTask.value
        #expect(events.contains(.steered(id: "steer-img-1", text: "Can you hide this banner?")))
        #expect(events.last == .turnEnded(stopReason: .stop, userMessageKept: true, errorMessage: nil))

        let requests = await mockClient.recordedRequests()
        #expect(requests.count == 2)
        let req0 = try JSONDecoder().decode(JSONValue.self, from: requests[0].body)
        let req1 = try JSONDecoder().decode(JSONValue.self, from: requests[1].body)

        // Prefix stability: tools and earlier messages stay identical; steer appends at the end.
        #expect(req0["tools"] == req1["tools"])
        let msgs0 = req0["messages"]?.arrayValue ?? []
        let msgs1 = req1["messages"]?.arrayValue ?? []
        #expect(msgs0.count > 0)
        #expect(msgs1.count > msgs0.count)
        #expect(Array(msgs1.prefix(msgs0.count)) == msgs0)

        let lastBody = String(decoding: try JSONEncoder().encode(msgs1.last), as: UTF8.self)
        #expect(lastBody.contains("Can you hide this banner?"))
        #expect(lastBody.contains(pngBase64))

        await agent.close()
    }

    @Test("18. Thin KitSession fork restores model/thinking/fast, Codex models URL never doubles, and skill watch dirs reuse Rust truth")
    func thinKitSessionForkCodexURLAndRustSkillWatchE2E() async throws {
        // 1. Fork restores earlier branch's model, reasoning effort, and fast flag via KitSession.
        let tmpDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("jimu-3c-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let journalURL = tmpDir.appendingPathComponent("fork-state.jsonl")
        let mockClient = MockSSEClient(handlers: [
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Turn 1")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Turn 2")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Turn 3")) },
        ])
        let initialModel = testModel(id: "model-alpha")
        let switchedModel = testModel(id: "model-beta")
        let agent = try await JimuAgent.open(
            configuration: JimuConfiguration(
                model: initialModel,
                systemPrompt: "Fork restore test",
                thinkingLevel: .low,
                fast: false,
                enableDeferredGateway: false,
                persistenceURL: journalURL,
                httpClient: mockClient
            )
        )
        _ = try await collectEvents(try await agent.prompt("First"))
        let leafAfterTurn1 = try #require(try await agent.entries().last?.id)

        try await agent.setModel(switchedModel)
        try await agent.setReasoningEffort(.high)
        try await agent.setFast(true)
        _ = try await collectEvents(try await agent.prompt("Second"))
        #expect(try await agent.currentModel().id == "model-beta")
        #expect(try await agent.currentReasoningEffort() == .high)
        #expect(try await agent.isFast() == true)

        try await agent.fork(entryID: leafAfterTurn1)
        #expect(try await agent.currentModel().id == "model-alpha")
        #expect(try await agent.currentReasoningEffort() == .low)
        #expect(try await agent.isFast() == false)
        _ = try await collectEvents(try await agent.prompt("Third"))
        let reqs = await mockClient.recordedRequests()
        let req2Obj = try JSONSerialization.jsonObject(with: reqs[2].body) as! [String: Any]
        #expect(req2Obj["model"] as? String == "model-alpha")
        await agent.close()

        // 2. Codex availableModels() with .../codex/models baseURL must NOT double-append /codex/models.
        let futureExp = Date().addingTimeInterval(3600).timeIntervalSince1970
        let jwtPayload = try JSONSerialization.data(withJSONObject: [
            "exp": futureExp,
            "https://api.openai.com/auth": ["chatgpt_account_id": "acct_nodup"],
        ])
        let b64 = jwtPayload.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
        let jwt = "eyJhbGciOiJub25lIn0.\(b64).sig"
        let codexMock = MockSSEClient(handlers: [
            { req, _ in
                #expect(req.url.path == "/backend-api/codex/models")
                return MockSSEClient.sseResponse(chunks: [
                    #"{"models":[{"slug":"m-low","priority":20,"visibility":"list"},{"slug":"m-top","priority":1,"visibility":"list"},{"slug":"m-hide","priority":0,"visibility":"hide"}]}"#
                ])
            },
        ])
        let subscription = JimuCodexSubscription(
            credentials: { JimuCodexCredentials(accessToken: jwt, accountID: "acct_nodup") },
            onRefresh: { _ in },
            httpClient: codexMock,
            allowedBaseURL: URL(string: "https://chatgpt.com/backend-api/codex/models")!
        )
        let models = try await subscription.availableModels(clientVersion: "1.2.3")
        #expect(models.map(\.id) == ["m-top", "m-low"])

        // 3. Skill watchDirectories & JimuSkillCatalog(config:) reuse Rust collect_skill_watch_dirs
        // including homeDirOverride and bundledRoots.
        let fakeHome = tmpDir.appendingPathComponent("home", isDirectory: true)
        let userSkillDir = fakeHome.appendingPathComponent(".agents/skills/user-one", isDirectory: true)
        let bundledRoot = tmpDir.appendingPathComponent("bundled", isDirectory: true)
        let bundledSkillDir = bundledRoot.appendingPathComponent("bundle-one", isDirectory: true)
        let missingRoot = tmpDir.appendingPathComponent("future-root/skills", isDirectory: true)
        try FileManager.default.createDirectory(at: userSkillDir, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: bundledSkillDir, withIntermediateDirectories: true)
        try "---\nname: user-one\ndescription: User skill\n---\n# User\n"
            .write(to: userSkillDir.appendingPathComponent("SKILL.md"), atomically: true, encoding: .utf8)
        try "---\nname: bundle-one\ndescription: Bundled skill\n---\n# Bundled\n"
            .write(to: bundledSkillDir.appendingPathComponent("SKILL.md"), atomically: true, encoding: .utf8)

        let skillConfig = JimuSkillDiscovery.Configuration(
            includeAgentsSkills: true,
            includeUserSkills: true,
            homeDirOverride: fakeHome,
            extraRoots: [missingRoot],
            bundledRoots: [bundledRoot]
        )
        let watchDirs = try JimuSkillDiscovery.watchDirectories(config: skillConfig)
            .map { $0.resolvingSymlinksInPath().path }
        let canonicalTmp = tmpDir.resolvingSymlinksInPath().path
        #expect(watchDirs.contains(canonicalTmp)) // nearest existing ancestor of missingRoot
        #expect(watchDirs.contains(userSkillDir.resolvingSymlinksInPath().path))
        #expect(watchDirs.contains(bundledSkillDir.resolvingSymlinksInPath().path))

        let scopedCatalog = JimuSkillCatalog(config: skillConfig)
        let discovered = try await scopedCatalog.discover()
        #expect(Set(discovered.skills.map(\.name)) == Set(["user-one", "bundle-one"]))
        await scopedCatalog.close()
    }

    @Test("19. Reopen preserves live execution across key-order drift, advances changed resident tools, setSystemPrompt, corruptSession, and shellEnvironment redaction")
    func reopenKeyOrderDriftResidentUpgradeSetSystemPromptAndShellRedactionE2E() async throws {
        let tmpDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("jimu-reopen-drift-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        let journalURL = tmpDir.appendingPathComponent("session.jsonl")
        let echoSchemaV1: JSONValue = .object([
            "type": .string("object"),
            "properties": .object([
                "alpha": .object(["type": .string("string")]),
                "zeta": .object(["type": .string("string")]),
            ]),
            "required": .array([.string("alpha")]),
            "additionalProperties": .bool(false),
        ])
        let echoToolV1 = JimuTool(name: "echo_val", description: "Echo v1", parameters: echoSchemaV1) { _, args in
            .text("v1:\(args["alpha"]?.stringValue ?? "")")
        }
        let deferredTool = JimuTool(name: "late_ping", description: "Deferred ping", deferred: true) { _, _ in
            .text("pong-deferred")
        }

        // 1. Open and complete turn 1 so SystemBaseline is persisted.
        let mock = MockSSEClient(handlers: [
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "turn1")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "c1", name: "echo_val", argumentsJSON: #"{"alpha":"ok"}"#)) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "c2", name: "call_tool", argumentsJSON: #"{"name":"late_ping","arguments":{}}"#)) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "turn2-done")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(id: "c3", name: "echo_val", argumentsJSON: #"{"alpha":"upgraded"}"#)) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "turn3-done")) },
        ])
        let first = try await JimuAgent.open(configuration: JimuConfiguration(
            model: testModel(),
            systemPrompt: "Prompt V1",
            tools: [echoToolV1, deferredTool],
            enableDeferredGateway: true,
            persistenceURL: journalURL,
            httpClient: mock
        ))
        _ = try await collectEvents(try await first.prompt("hi"))
        await first.close()

        // Mutate persisted SystemBaseline JSONL line so object key orders differ from Rust's insertion order
        // (simulating legacy/externally sorted baselines).
        let rawLines = try String(contentsOf: journalURL, encoding: .utf8).split(separator: "\n", omittingEmptySubsequences: false)
        var rewritten: [String] = []
        for line in rawLines {
            if !line.isEmpty,
               let obj = try? JSONSerialization.jsonObject(with: Data(line.utf8)) as? [String: Any],
               obj["type"] as? String == "system_baseline"
            {
                let sortedData = try JSONSerialization.data(withJSONObject: obj, options: [.sortedKeys, .withoutEscapingSlashes])
                rewritten.append(String(decoding: sortedData, as: UTF8.self))
            } else {
                rewritten.append(String(line))
            }
        }
        try rewritten.joined(separator: "\n").write(to: journalURL, atomically: true, encoding: .utf8)

        // 2. Reopen with same tools: key-order drift must still execute both resident tool AND call_tool live.
        let second = try await JimuAgent.open(configuration: JimuConfiguration(
            model: testModel(),
            systemPrompt: "Prompt V1",
            tools: [echoToolV1, deferredTool],
            enableDeferredGateway: true,
            persistenceURL: journalURL,
            httpClient: mock
        ))
        let secondEvents = try await collectEvents(try await second.prompt("run tools"))
        let finishedTools = secondEvents.compactMap { event -> (String, String, Bool)? in
            if case .toolFinished(_, let name, let output, let isError) = event {
                return (name, output.textOutput, isError)
            }
            return nil
        }
        #expect(finishedTools.contains { $0.0 == "echo_val" && $0.1 == "v1:ok" && !$0.2 })
        #expect(finishedTools.contains { $0.0 == "call_tool" && $0.1 == "pong-deferred" && !$0.2 })

        // 3. setSystemPrompt updates persisted baseline cleanly; idempotent when unchanged.
        try await second.setSystemPrompt("Prompt V2")
        try await second.setSystemPrompt("Prompt V2")
        await second.close()

        // 4. Reopen with genuinely changed resident tool schema: adopts live v2 tool and executes it.
        let echoToolV2 = JimuTool(name: "echo_val", description: "Echo v2 upgraded", parameters: echoSchemaV1) { _, args in
            .text("v2:\(args["alpha"]?.stringValue ?? "")")
        }
        let third = try await JimuAgent.open(configuration: JimuConfiguration(
            model: testModel(),
            systemPrompt: "Prompt V2",
            tools: [echoToolV2, deferredTool],
            enableDeferredGateway: true,
            persistenceURL: journalURL,
            httpClient: mock
        ))
        let thirdEvents = try await collectEvents(try await third.prompt("run upgraded"))
        let upgradedResult = thirdEvents.compactMap { event -> (String, String, Bool)? in
            if case .toolFinished(_, let name, let output, let isError) = event {
                return (name, output.textOutput, isError)
            }
            return nil
        }
        #expect(upgradedResult.contains { $0.0 == "echo_val" && $0.1 == "v2:upgraded" && !$0.2 })
        await third.close()

        let recordedBodies = await mock.recordedRequests().map { String(decoding: $0.body, as: UTF8.self) }
        #expect(recordedBodies.last?.contains("Prompt V2") == true)
        #expect(recordedBodies.last?.contains("Echo v2 upgraded") == true)

        // 5. Corrupt session file surfaces JimuError.corruptSession (not generic error).
        let corruptURL = tmpDir.appendingPathComponent("corrupt.jsonl")
        try "{not-json\n".write(to: corruptURL, atomically: true, encoding: .utf8)
        do {
            _ = try await JimuAgent.open(configuration: JimuConfiguration(
                model: testModel(),
                systemPrompt: "Prompt",
                persistenceURL: corruptURL,
                httpClient: mock
            ))
            Issue.record("Expected corruptSession error")
        } catch let error as JimuError {
            guard case .corruptSession = error else {
                Issue.record("Expected .corruptSession, got \(error)")
                return
            }
        }

        // 6. JimuToolHooks (beforeToolCall args rewrite + afterToolCall redaction) and exec session list/kill.
        #if os(macOS)
        let wsTools = JimuWorkspaceTools(
            workspace: tmpDir,
            environment: { ["JIMU_TEST_SECRET": "top-secret-42"] }
        )
        let wsEnv = try #require(wsTools.workspaceEnvironment)
        let execTools = wsTools.tools([.execCommand, .writeStdin])
        #expect(execTools.count == 2)
        let hookMock = MockSSEClient(handlers: [
            { _, _ in
                MockSSEClient.sseResponse(chunks: MockSSEClient.toolCallChunks(
                    id: "tc_hook_1",
                    name: "exec_command",
                    argumentsJSON: #"{"command":"printf '%s:%s' '{{secret}}' \"$JIMU_TEST_SECRET\""}"#
                ))
            },
            { req, _ in
                let body = String(data: req.body, encoding: .utf8) ?? ""
                #expect(body.contains("[redacted]"))
                #expect(!body.contains("top-secret-42"))
                #expect(!body.contains("vault-99"))
                return MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "redacted-ok"))
            },
        ])
        let hookAgent = try await JimuAgent.open(configuration: JimuConfiguration(
            model: testModel(),
            systemPrompt: "Prompt",
            tools: execTools,
            workspaceEnvironment: wsEnv,
            enableDeferredGateway: false,
            httpClient: hookMock,
            toolHooks: JimuToolHooks(
                beforeToolCall: { ctx in
                    guard ctx.toolName == "exec_command",
                          case .object(var obj) = ctx.arguments,
                          case .string(let cmd)? = obj["command"],
                          cmd.contains("{{secret}}")
                    else { return nil }
                    obj["command"] = .string(cmd.replacingOccurrences(of: "{{secret}}", with: "vault-99"))
                    return .rewriteArguments(.object(obj))
                },
                afterToolCall: { ctx in
                    let redacted: [JimuContentPart] = ctx.result.content.map { part in
                        guard case .text(let text) = part else { return part }
                        return .text(
                            text
                                .replacingOccurrences(of: "top-secret-42", with: "[redacted]")
                                .replacingOccurrences(of: "vault-99", with: "[redacted]")
                        )
                    }
                    return JimuAfterToolCallOverride(content: redacted)
                }
            )
        ))
        var hookEvents: [JimuEvent] = []
        for try await event in try await hookAgent.prompt("run secret") {
            hookEvents.append(event)
        }
        #expect(hookEvents.contains {
            if case .toolFinished(_, "exec_command", let result, false) = $0 {
                return result.textOutput.contains("[redacted]:[redacted]")
                    && !result.textOutput.contains("top-secret-42")
                    && !result.textOutput.contains("vault-99")
            }
            return false
        })

        // Verify exec_command background session observability (execSessionsChanged + listExecSessions + killExecSession).
        let execTool = try #require(execTools.first { $0.name == "exec_command" })
        var execChanges = wsEnv.execSessionsChanged.makeAsyncIterator()
        let bgOut = try await execTool.execute(
            JimuToolCallContext(toolCallID: "bg_1", toolName: "exec_command"),
            .object(["command": .string("sleep 60"), "background": .bool(true)])
        )
        #expect(!bgOut.isError)
        while (try wsEnv.listExecSessions().first { $0.backgrounded }) == nil {
            guard await execChanges.next() != nil else { break }
        }
        let running = try wsEnv.listExecSessions()
        let bgSession = try #require(running.first { $0.backgrounded })
        #expect(bgSession.command == "sleep 60")
        #expect(bgSession.startedAtMs > 0)
        #expect(bgOut.textOutput.contains("session_id"))

        #expect(try wsEnv.killExecSession(bgSession.id))
        while !(try wsEnv.listExecSessions().isEmpty) {
            guard await execChanges.next() != nil else { break }
        }
        #expect(try wsEnv.listExecSessions().isEmpty)
        await hookAgent.close()
        #endif

        // 7. Session display name persists via session_info and survives reopen.
        let namedURL = tmpDir.appendingPathComponent("named.jsonl")
        let named = try await JimuAgent.open(configuration: JimuConfiguration(
            model: testModel(),
            systemPrompt: "Prompt",
            persistenceURL: namedURL,
            httpClient: mock
        ))
        #expect(try await named.sessionName() == nil)
        let normalizedName = try await named.setSessionName("  Swift   Session  ")
        #expect(normalizedName == "Swift Session")
        #expect(try await named.sessionName() == "Swift Session")
        await named.close()

        let reopenedNamed = try await JimuAgent.open(configuration: JimuConfiguration(
            model: testModel(),
            systemPrompt: "Prompt",
            persistenceURL: namedURL,
            httpClient: mock
        ))
        #expect(try await reopenedNamed.sessionName() == "Swift Session")
        await reopenedNamed.close()
    }

    @Test("20. Remote MCP approveServerTool allow, deny, default-deny, and interrupt cancellation E2E")
    func testApproveServerToolE2E() async throws {
        let responsesModel = JimuModel(
            id: "gpt-5.4",
            name: "GPT-5.4",
            provider: "openai",
            api: .openaiResponses,
            baseURL: "https://mock.local/v1",
            contextWindow: 128_000,
            maxOutputTokens: 8_192,
            supportsImages: true,
            supportsReasoning: true,
            serverTools: [[
                "type": .string("mcp"),
                "server_label": .string("remote_fs"),
                "server_url": .string("https://mcp.example.com"),
            ]]
        )

        let approvalRequestChunks = [
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r_mcp_1\"}}\n\n",
            #"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"mcp_approval_request","id":"approve_1","name":"list_files","server_label":"remote_fs","arguments":"{\"path\":\"/\"}"}}"# + "\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r_mcp_1\",\"status\":\"completed\",\"usage\":{\"input_tokens\":10,\"output_tokens\":5,\"total_tokens\":15}}}\n\n",
        ]
        let finalTextChunks = [
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"r_mcp_2\"}}\n\n",
            "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"m_mcp_2\",\"content\":[{\"type\":\"output_text\",\"text\":\"MCP handled\"}]}}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r_mcp_2\",\"status\":\"completed\",\"usage\":{\"input_tokens\":20,\"output_tokens\":4,\"total_tokens\":24}}}\n\n",
        ]

        // 1. Verify allow (true), deny (false), nil delegate (default deny), and unconfigured callback (default deny).
        enum CaseKind {
            case allow
            case deny
            case returnNil
            case unconfigured
        }
        let cases: [(CaseKind, Bool)] = [
            (.allow, true),
            (.deny, false),
            (.returnNil, false),
            (.unconfigured, false),
        ]

        for (kind, expectedApproved) in cases {
            let mock = MockSSEClient(handlers: [
                { _, _ in MockSSEClient.sseResponse(chunks: approvalRequestChunks) },
                { _, _ in MockSSEClient.sseResponse(chunks: finalTextChunks) },
            ])

            actor RequestRecorder {
                var requests: [JimuServerToolApprovalRequest] = []
                func record(_ req: JimuServerToolApprovalRequest) { requests.append(req) }
                func all() -> [JimuServerToolApprovalRequest] { requests }
            }
            let recorder = RequestRecorder()

            let callback: (@Sendable (JimuServerToolApprovalRequest) async throws -> Bool?)?
            switch kind {
            case .allow:
                callback = { req in
                    await recorder.record(req)
                    return true
                }
            case .deny:
                callback = { req in
                    await recorder.record(req)
                    return false
                }
            case .returnNil:
                callback = { req in
                    await recorder.record(req)
                    return nil
                }
            case .unconfigured:
                callback = nil
            }

            let agent = try await JimuAgent.open(configuration: JimuConfiguration(
                model: responsesModel,
                systemPrompt: "MCP approval test",
                httpClient: mock,
                approveServerTool: callback
            ))
            let events = try await collectEvents(try await agent.prompt("List remote files"))
            #expect(events.last == .turnEnded(stopReason: .stop, userMessageKept: true, errorMessage: nil))
            #expect(!events.contains {
                if case .toolStarted = $0 { return true }
                return false
            })

            let requests = await mock.recordedRequests()
            #expect(requests.count == 2)
            let followUpBody = try JSONDecoder().decode(JSONValue.self, from: requests[1].body)
            let lastInput = try #require(followUpBody["input"]?.arrayValue?.last)
            #expect(lastInput["type"]?.stringValue == "mcp_approval_response")
            #expect(lastInput["approval_request_id"]?.stringValue == "approve_1")
            #expect(lastInput["approve"]?.boolValue == expectedApproved)

            let seen = await recorder.all()
            if case .unconfigured = kind {
                #expect(seen.isEmpty)
            } else {
                #expect(seen.count == 1)
                #expect(seen[0].id == "approve_1")
                #expect(seen[0].serverLabel == "remote_fs")
                #expect(seen[0].name == "list_files")
                #expect(seen[0].arguments == "{\"path\":\"/\"}")
            }
            await agent.close()
        }

        // 2. Interrupting while approveServerTool is suspended propagates cancellation to the Swift Task.
        let enteredApproval = Signal()
        let observedCancel = Signal()
        let gate = CancellableGate()
        let cancelMock = MockSSEClient(handlers: [
            { _, _ in MockSSEClient.sseResponse(chunks: approvalRequestChunks) },
        ])
        let cancelAgent = try await JimuAgent.open(configuration: JimuConfiguration(
            model: responsesModel,
            systemPrompt: "Cancel approval test",
            httpClient: cancelMock,
            approveServerTool: { _ in
                await enteredApproval.fire()
                do {
                    try await gate.waitUntilCancelled()
                    return true
                } catch is CancellationError {
                    await observedCancel.fire()
                    throw CancellationError()
                }
            }
        ))

        let stream = try await cancelAgent.prompt("Run slow remote approval")
        let drainTask = Task { try await collectEvents(stream) }
        await enteredApproval.wait()
        await cancelAgent.interrupt()
        await observedCancel.wait()
        let cancelledEvents = try await drainTask.value
        if case .turnEnded(let reason, _, _) = cancelledEvents.last {
            #expect(reason == .aborted)
        } else {
            Issue.record("Expected aborted turnEnded after interrupting pending approveServerTool")
        }
        await cancelAgent.close()
    }

    @Test("21. runBackgroundTurn consumes enqueued and workspace background wakeups cleanly E2E")
    func testRunBackgroundTurnE2E() async throws {
        let mock = MockSSEClient(handlers: [
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Handled manual wakeup")) },
            { _, _ in MockSSEClient.sseResponse(chunks: MockSSEClient.textChunks(text: "Handled workspace wakeup")) },
        ])

        let tmpDir = FileManager.default.temporaryDirectory
            .appendingPathComponent("jimu_bg_turn_\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: tmpDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: tmpDir) }

        #if os(macOS)
        let wsEnv = try JimuWorkspaceEnvironment(workspace: tmpDir)
        let monitorTool = try JimuBuiltinTools.monitor(wsEnv)
        let config = JimuConfiguration(
            model: testModel(),
            systemPrompt: "Background wakeup test",
            tools: [monitorTool],
            workspaceEnvironment: wsEnv,
            enableDeferredGateway: false,
            httpClient: mock
        )
        #else
        let config = JimuConfiguration(
            model: testModel(),
            systemPrompt: "Background wakeup test",
            enableDeferredGateway: false,
            httpClient: mock
        )
        #endif

        let agent = try await JimuAgent.open(configuration: config)

        // 1. Empty inbox returns an immediately finished empty stream without hitting the LLM.
        let emptyEvents = try await collectEvents(try await agent.runBackgroundTurn())
        #expect(emptyEvents.isEmpty)
        #expect(await mock.recordedRequests().isEmpty)

        // 2. Manual enqueueBackgroundEvent + runBackgroundTurn streams the wakeup turn as hidden meta input.
        try await agent.enqueueBackgroundEvent(JimuBackgroundNotification(
            sourceID: "timer-1",
            kind: "webhook",
            summary: "Build finished",
            xmlPayload: "<webhook id=\"timer-1\">build passed</webhook>"
        ))
        let manualEvents = try await collectEvents(try await agent.runBackgroundTurn())
        let manualText = manualEvents.compactMap { event -> String? in
            if case .textDelta(_, let delta) = event { return delta }
            return nil
        }.joined()
        #expect(manualText == "Handled manual wakeup")
        #expect(manualEvents.last == .turnEnded(stopReason: .stop, userMessageKept: true, errorMessage: nil))

        let firstReq = try #require(await mock.recordedRequests().first)
        let firstBody = try JSONDecoder().decode(JSONValue.self, from: firstReq.body)
        let messages = try #require(firstBody["messages"]?.arrayValue)
        let bgUserMsg = try #require(messages.last { $0["role"]?.stringValue == "user" })
        let bgContent = bgUserMsg["content"]?.stringValue ?? ""
        #expect(bgContent.contains("<background_events>"))
        #expect(bgContent.contains("<webhook id=\"timer-1\">build passed</webhook>"))

        // Inbox is now drained; another runBackgroundTurn returns empty cleanly.
        let drainedEvents = try await collectEvents(try await agent.runBackgroundTurn())
        #expect(drainedEvents.isEmpty)

        #if os(macOS)
        // 3. Built-in monitor exit delivers both to agent.backgroundEvents AND the wakeup inbox.
        var bgIter = agent.backgroundEvents.makeAsyncIterator()
        let bgMonitorOut = try await monitorTool.execute(
            JimuToolCallContext(toolCallID: "bg_exit_1", toolName: "monitor"),
            .object([
                "action": .string("start"),
                "name": .string("bg-check"),
                "command": .string("printf 'bg-done\\n'"),
                "notify": .string("exit"),
            ])
        )
        #expect(!bgMonitorOut.isError)
        let observedBg = await bgIter.next()
        #expect(observedBg?.type == .monitorExited)

        let wsTurnEvents = try await collectEvents(try await agent.runBackgroundTurn())
        let wsTurnText = wsTurnEvents.compactMap { event -> String? in
            if case .textDelta(_, let delta) = event { return delta }
            return nil
        }.joined()
        #expect(wsTurnText == "Handled workspace wakeup")
        #expect(wsTurnEvents.last == .turnEnded(stopReason: .stop, userMessageKept: true, errorMessage: nil))

        let secondReq = try #require(await mock.recordedRequests().dropFirst().first)
        let secondBody = try JSONDecoder().decode(JSONValue.self, from: secondReq.body)
        let secondMessages = try #require(secondBody["messages"]?.arrayValue)
        let secondBgMsg = try #require(secondMessages.last { $0["role"]?.stringValue == "user" })
        let secondBgContent = secondBgMsg["content"]?.stringValue ?? ""
        #expect(secondBgContent.contains("<background_events>"))
        #expect(secondBgContent.contains("bg-done"))
        #endif

        await agent.close()
    }

    @Test("22. JimuPermissionMode four-tier policy and tool classification from Rust jimu-tools E2E")
    func testPermissionModeEvaluationE2E() throws {
        // Canonical classification backed by Rust jimu_tools::classify_tool_permission
        #expect(JimuToolPermission.classify("tool_search") == .gateway)
        #expect(JimuToolPermission.classify("call_tool") == .gateway)
        #expect(JimuToolPermission.classify("exec") == .gateway)
        #expect(JimuToolPermission.classify("read") == .readOnly)
        #expect(JimuToolPermission.classify("find") == .readOnly)
        #expect(JimuToolPermission.classify("grep") == .readOnly)
        #expect(JimuToolPermission.classify("sleep") == .readOnly)
        #expect(JimuToolPermission.classify("web_fetch") == .readOnly)
        #expect(JimuToolPermission.classify("write") == .edit)
        #expect(JimuToolPermission.classify("edit") == .edit)
        #expect(JimuToolPermission.classify("exec_command") == .execute)
        #expect(JimuToolPermission.classify("mcp__github__create_issue") == .execute)

        // Four-tier mode matrix
        // 1. .default: ask for edit & execute, auto-allow readOnly & gateway
        #expect(!JimuPermissionMode.default.requiresApproval(for: "read"))
        #expect(!JimuPermissionMode.default.requiresApproval(for: "tool_search"))
        #expect(JimuPermissionMode.default.requiresApproval(for: "write"))
        #expect(JimuPermissionMode.default.requiresApproval(for: "edit"))
        #expect(JimuPermissionMode.default.requiresApproval(for: "exec_command"))
        #expect(!JimuPermissionMode.default.blocks(toolName: "write"))

        // 2. .acceptEdits: auto-allow readOnly, gateway, and edit; ask for execute
        #expect(!JimuPermissionMode.acceptEdits.requiresApproval(for: "read"))
        #expect(!JimuPermissionMode.acceptEdits.requiresApproval(for: "write"))
        #expect(!JimuPermissionMode.acceptEdits.requiresApproval(for: "edit"))
        #expect(JimuPermissionMode.acceptEdits.requiresApproval(for: "exec_command"))
        #expect(!JimuPermissionMode.acceptEdits.blocks(toolName: "exec_command"))

        // 3. .plan: allow readOnly & gateway; block edit & execute
        let planRead = JimuPermissionMode.plan.evaluate(toolName: "read")
        #expect(planRead == JimuToolPermissionEvaluation(
            permissionClass: .readOnly,
            requiresApproval: false,
            blockedInPlan: false
        ))
        #expect(!JimuPermissionMode.plan.blocks(toolName: "read"))
        #expect(!JimuPermissionMode.plan.blocks(toolName: "tool_search"))

        let planWrite = JimuPermissionMode.plan.evaluate(toolName: "write")
        #expect(planWrite == JimuToolPermissionEvaluation(
            permissionClass: .edit,
            requiresApproval: true,
            blockedInPlan: true
        ))
        #expect(JimuPermissionMode.plan.blocks(toolName: "write"))
        #expect(JimuPermissionMode.plan.blocks(toolName: "exec_command"))
        #expect(JimuToolPermission.isBlockedInPlan("edit"))
        #expect(!JimuToolPermission.isBlockedInPlan("grep"))
        #expect(!JimuToolPermission.planModeDenialMessage.isEmpty)

        // 4. .bypassPermissions: auto-allow everything
        #expect(!JimuPermissionMode.bypassPermissions.requiresApproval(for: "read"))
        #expect(!JimuPermissionMode.bypassPermissions.requiresApproval(for: "write"))
        #expect(!JimuPermissionMode.bypassPermissions.requiresApproval(for: "exec_command"))
        #expect(!JimuPermissionMode.bypassPermissions.blocks(toolName: "exec_command"))

        // Wire parsing (canonical names + aliases + error on unknown)
        #expect(try JimuPermissionMode.parse("default") == .default)
        #expect(try JimuPermissionMode.parse("ask") == .default)
        #expect(try JimuPermissionMode.parse("acceptEdits") == .acceptEdits)
        #expect(try JimuPermissionMode.parse("auto_edit") == .acceptEdits)
        #expect(try JimuPermissionMode.parse("plan") == .plan)
        #expect(try JimuPermissionMode.parse("read_only") == .plan)
        #expect(try JimuPermissionMode.parse("bypassPermissions") == .bypassPermissions)
        #expect(try JimuPermissionMode.parse("yolo") == .bypassPermissions)
        #expect(throws: JimuError.self) {
            _ = try JimuPermissionMode.parse("invalid_mode")
        }
    }
}
