import { parseOpenAiChatCall } from "./wire-apis/openai-chat"
import type { OpenAiChatPart, OpenAiChatResponse } from "./wire-apis/openai-chat/types"
import { asObject, parseJsonOrNull } from "./wire-apis/shared"

export interface CallOutcomeInput {
  is_stream: boolean
  status_code: number | null
  finish_reason: string | null
  wire_api?: string
  response_body?: string | null
}

export interface CallOutcome {
  streamState: "not-streaming" | "http-error" | "stream-error" | "incomplete" | "finished"
  finishReason: string | null
  error: unknown | null
  outputState: "unknown" | "empty" | "content"
}

export function deriveCallOutcome(input: CallOutcomeInput): CallOutcome {
  const body = asObject(parseJsonOrNull(input.response_body))
  const error = body?.error ?? null
  const outputState = input.wire_api === "openai-chat" && body
    ? hasOpenAiChatOutput(parseOpenAiChatCall(null, input.response_body).response) ? "content" : "empty"
    : "unknown"

  let streamState: CallOutcome["streamState"]
  if ((input.status_code ?? 0) >= 400) streamState = "http-error"
  else if (!input.is_stream) streamState = "not-streaming"
  else if (error !== null) streamState = "stream-error"
  else if (!input.finish_reason) streamState = "incomplete"
  else streamState = "finished"

  return { streamState, finishReason: input.finish_reason, error, outputState }
}

function hasText(value: string | null | undefined): boolean {
  return typeof value === "string" && value.trim().length > 0
}

function hasContentPart(part: OpenAiChatPart): boolean {
  switch (part.type) {
    case "text": return hasText(part.text)
    case "image_url": return hasText(part.image_url.url)
    case "input_audio": return hasText(part.input_audio.data)
    case "unknown": return part.raw != null
  }
}

export function hasOpenAiChatOutput(response: OpenAiChatResponse): boolean {
  return response.choices.some(({ message }) =>
    (typeof message.content === "string"
      ? hasText(message.content)
      : message.content?.some(hasContentPart) === true)
    || hasText(message.reasoning_content)
    || hasText(message.refusal)
    || message.tool_calls?.some((tool) =>
      hasText(tool.id) || hasText(tool.function.name) || hasText(tool.function.arguments),
    ) === true,
  )
}
