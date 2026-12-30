/** A FIFO semaphore that hands a released slot straight to the next waiter. */
export function semaphore(max: number) {
  let active = 0
  const waiters: (() => void)[] = []
  return {
    async run<T>(task: () => Promise<T>): Promise<T> {
      if (active < max) {
        active += 1
      } else {
        await new Promise<void>((resolve) => waiters.push(resolve))
      }
      try {
        return await task()
      } finally {
        const next = waiters.shift()
        if (next === undefined) active -= 1
        else next()
      }
    },
  }
}
