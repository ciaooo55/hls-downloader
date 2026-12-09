export interface SendResetScheduler {
  setTimeout(callback: () => void, delayMs: number): ReturnType<typeof setTimeout> | number
  clearTimeout?(handle: any): void
}

export function createSendResetTracker(scheduler: SendResetScheduler = globalThis) {
  const generations = new Map<string, number>()
  const timers = new Map<string, ReturnType<typeof setTimeout> | number>()
  const clearTimer = (key: string) => {
    const existing = timers.get(key)
    if (existing !== undefined) {
      ;(scheduler.clearTimeout ?? clearTimeout)(existing as ReturnType<typeof setTimeout>)
      timers.delete(key)
    }
  }
  return {
    nextGeneration(key: string): number {
      clearTimer(key)
      const next = (generations.get(key) || 0) + 1
      generations.set(key, next)
      return next
    },
    isCurrent(key: string, generation: number): boolean {
      return generations.get(key) === generation
    },
    scheduleReset(key: string, generation: number, delayMs: number, reset: () => void): void {
      if (generations.get(key) !== generation) return
      clearTimer(key)
      const handle = scheduler.setTimeout(() => {
        if (timers.get(key) === handle) timers.delete(key)
        if (generations.get(key) !== generation) return
        reset()
      }, delayMs)
      timers.set(key, handle)
    },
    clear(key: string): void {
      clearTimer(key)
    },
  }
}
