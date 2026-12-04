import { describe, expect, it } from "bun:test"
import { deriveCallOutcome, hasOpenAiChatOutput, type CallOutcome, type CallOutcomeInput } from "./call-outcome"
import { parseOpenAiChatCall } from "./wire-apis/openai-chat"

function input(overrides: Partial<CallOutcomeInput> = {}): CallOutcomeInput {
  return {
    is_stream: true,
    status_code: 200,
    finish_reason: null,
    wire_api: "openai-chat",
    ...overrides,
  }
}

function chatBody(message: unknown, finishReason: string | null = null): string {
  return JSON.stringify({ choices: [{ index: 0, message, finish_reason: finishReason }] })
}

describe("deriveCallOutcome stream evidence", () => {
  const cases: Array<{ name: string; given: Partial<CallOutcomeInput>; state: CallOutcome["streamState"] }> = [
    { name: "HTTP 200 without a finish reason is incomplete", given: {}, state: "incomplete" },
    { name: "missing HTTP status does not establish stream completion", given: { status_code: null }, state: "incomplete" },
    { name: "stop is a finished stream", given: { finish_reason: "stop" }, state: "finished" },
    { name: "tool_calls retains its provider finish reason", given: { finish_reason: "tool_calls" }, state: "finished" },
    { name: "unknown finish values are not rewritten", given: { finish_reason: "provider_terminal" }, state: "finished" },
    { name: "non-streaming missing finish keeps its existing treatment", given: { is_stream: false }, state: "not-streaming" },
    { name: "HTTP 400 keeps its HTTP error treatment", given: { status_code: 400 }, state: "http-error" },
    { name: "HTTP 503 with a finish reason is still an HTTP error", given: { status_code: 503, finish_reason: "stop" }, state: "http-error" },
    { name: "non-streaming HTTP 429 remains an HTTP error", given: { status_code: 429, is_stream: false }, state: "http-error" },
    { name: "captured top-level error establishes a stream error", given: { response_body: '{"error":{"message":"Synthetic stream failure"}}' }, state: "stream-error" },
    { name: "captured error takes precedence over a finish reason", given: { finish_reason: "stop", response_body: '{"error":"Synthetic stream failure"}' }, state: "stream-error" },
    { name: "non-streaming response error is not called a stream error", given: { is_stream: false, response_body: '{"error":{"message":"Synthetic request failure"}}' }, state: "not-streaming" },
    { name: "null error is not evidence of stream failure", given: { finish_reason: "stop", response_body: '{"error":null}' }, state: "finished" },
    { name: "malformed JSON does not invent a stream error", given: { response_body: '{"error":' }, state: "incomplete" },
    { name: "nested content error is not a provider error", given: { finish_reason: "stop", response_body: chatBody({ role: "assistant", content: '{"error":"sample"}' }, "stop") }, state: "finished" },
  ]

  for (const { name, given, state } of cases) {
    it(name, () => {
      const result = deriveCallOutcome(input(given))
      expect(result.streamState).toBe(state)
      expect(result.finishReason).toBe(given.finish_reason ?? null)
    })
  }

  for (const error of [
    { message: "Synthetic stream failure", type: "sample_error", code: "sample_overload", extra: { retryable: true } },
    "Synthetic stream failure",
    ["Synthetic stream failure", { detail: "retained" }],
    0,
    false,
    "",
  ]) {
    it(`retains the complete parsed error value ${JSON.stringify(error)}`, () => {
      const response_body = JSON.stringify({ error })
      const given = input({ response_body })
      const result = deriveCallOutcome(given)
      expect(result.error).toEqual(error)
      expect(result.streamState).toBe("stream-error")
      expect(given.response_body).toBe(response_body)
      expect(given.finish_reason).toBeNull()
    })
  }
})

describe("Chat effective output", () => {
  const cases: Array<{ name: string; message: unknown; content: boolean }> = [
    { name: "role-only assistant shell is empty", message: { role: "assistant" }, content: false },
    { name: "null content shell is empty", message: { role: "assistant", content: null }, content: false },
    { name: "empty content shell is empty", message: { role: "assistant", content: "" }, content: false },
    { name: "whitespace-only content is empty", message: { role: "assistant", content: " \n\t" }, content: false },
    { name: "empty content parts are empty", message: { role: "assistant", content: [] }, content: false },
    { name: "empty text part is empty", message: { role: "assistant", content: [{ type: "text", text: "" }] }, content: false },
    { name: "empty reasoning and tools do not establish output", message: { role: "assistant", content: "", reasoning_content: "", tool_calls: [] }, content: false },
    { name: "empty tool shell is empty", message: { role: "assistant", tool_calls: [{}] }, content: false },
    { name: "partial text establishes output", message: { role: "assistant", content: "Synthetic partial answer" }, content: true },
    { name: "reasoning-only response establishes output", message: { role: "assistant", reasoning_content: "Synthetic reasoning" }, content: true },
    { name: "reasoning alias establishes output", message: { role: "assistant", reasoning: "Synthetic reasoning alias" }, content: true },
    { name: "tool-only response establishes output", message: { role: "assistant", tool_calls: [{ id: "sample-call", type: "function", function: { name: "sample_tool", arguments: "{}" } }] }, content: true },
    { name: "partial tool arguments establish output", message: { role: "assistant", tool_calls: [{ function: { arguments: '{"partial":' } }] }, content: true },
    { name: "refusal establishes output", message: { role: "assistant", refusal: "Synthetic refusal" }, content: true },
    { name: "text content part establishes output", message: { role: "assistant", content: [{ type: "text", text: "Synthetic answer" }] }, content: true },
    { name: "image content establishes output", message: { role: "assistant", content: [{ type: "image_url", image_url: { url: "data:image/png;base64,c2FtcGxl" } }] }, content: true },
  ]

  for (const { name, message, content } of cases) {
    it(name, () => {
      const response_body = chatBody(message, "stop")
      const response = parseOpenAiChatCall(null, response_body).response
      expect(hasOpenAiChatOutput(response)).toBe(content)
      const outcome = deriveCallOutcome(input({ response_body, finish_reason: "stop" }))
      expect(outcome.outputState).toBe(content ? "content" : "empty")
      expect(outcome.streamState).toBe("finished")
      expect(outcome.error).toBeNull()
    })
  }

  it("usage-only synthetic JSON has no effective output", () => {
    const result = deriveCallOutcome(input({ response_body: '{"choices":[],"usage":{"completion_tokens":8}}' }))
    expect(result.outputState).toBe("empty")
    expect(result.streamState).toBe("incomplete")
  })

  it("checks all choices rather than just the first", () => {
    const response_body = JSON.stringify({ choices: [
      { index: 0, message: { role: "assistant", content: "" }, finish_reason: "stop" },
      { index: 1, message: { role: "assistant", reasoning_content: "Synthetic reasoning" }, finish_reason: "stop" },
    ] })
    expect(deriveCallOutcome(input({ response_body, finish_reason: "stop" })).outputState).toBe("content")
  })

  it("retains partial output alongside stream errors", () => {
    const response_body = JSON.stringify({
      choices: [{ index: 0, message: { role: "assistant", content: "Synthetic partial answer" }, finish_reason: null }],
      error: { message: "Synthetic stream failure" },
    })
    expect(deriveCallOutcome(input({ response_body }))).toEqual({
      streamState: "stream-error",
      finishReason: null,
      error: { message: "Synthetic stream failure" },
      outputState: "content",
    })
  })

  for (const response_body of [undefined, null, "", "not JSON", "null", "[]"]) {
    it(`does not infer empty output from unavailable or unparsed body ${String(response_body)}`, () => {
      expect(deriveCallOutcome(input({ response_body })).outputState).toBe("unknown")
    })
  }

  it("does not apply Chat empty-output inference to other wire APIs", () => {
    const result = deriveCallOutcome(input({ wire_api: "openai-responses", finish_reason: "completed", response_body: '{"output":[{"type":"message"}]}' }))
    expect(result.outputState).toBe("unknown")
    expect(result.streamState).toBe("finished")
  })

  it("uses the shared top-level error contract for Responses details", () => {
    const result = deriveCallOutcome(input({ wire_api: "openai-responses", response_body: '{"error":{"code":"sample_error","message":"Synthetic response failure"}}' }))
    expect(result.streamState).toBe("stream-error")
    expect(result.error).toEqual({ code: "sample_error", message: "Synthetic response failure" })
  })
})
