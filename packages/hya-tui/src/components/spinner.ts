import { createSignal, onCleanup } from "solid-js"

export const spinnerFrames = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"] as const
const [spinnerFrame, setSpinnerFrame] = createSignal(0); let spinnerUsers = 0, spinnerTimer: ReturnType<typeof setInterval> | undefined
export function useSpinner(): () => string {
  if (spinnerUsers++ === 0) spinnerTimer = setInterval(() => setSpinnerFrame((v) => (v + 1) % spinnerFrames.length), 100)
  onCleanup(() => { if (--spinnerUsers === 0 && spinnerTimer) { clearInterval(spinnerTimer); spinnerTimer = undefined } })
  return () => spinnerFrames[spinnerFrame()]!
}
