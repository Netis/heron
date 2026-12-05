import { cn } from "@/lib/utils"
import { finishTone, TONE_CLASS } from "@/lib/finish-tone"
import { deriveCallOutcome } from "@/lib/call-outcome"

interface Props {
  reason: string | null
  isStream?: boolean
  statusCode?: number | null
}

export function FinishBadge({ reason, isStream = false, statusCode = null }: Props) {
  const outcome = deriveCallOutcome({ is_stream: isStream, status_code: statusCode, finish_reason: reason })
  if (!reason && outcome.streamState !== "incomplete") return <span className="text-muted-foreground">—</span>
  const incomplete = outcome.streamState === "incomplete"
  const tone = incomplete ? "warn" : finishTone(reason)
  return (
    <span
      title={incomplete ? "Stream has no finish reason; the cause is unknown." : undefined}
      className={cn(
        "inline-flex items-center rounded px-1.5 py-0.5 text-xs font-medium",
        TONE_CLASS[tone],
      )}
    >
      {incomplete ? "Incomplete" : reason}
    </span>
  )
}
