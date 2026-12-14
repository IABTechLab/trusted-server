type PollOptions = { maxAttempts?: number; intervalMs?: number }

/** Require a direct HTTP 200 from the application's fixed readiness endpoint. */
export function waitForReady(
  baseUrl: string,
  options: PollOptions = {}
): Promise<void> {
  return poll(baseUrl, '/ready', true, options)
}

/** Wait for a successful origin response, following framework redirects. */
export function waitForOrigin(
  baseUrl: string,
  path: string,
  options: PollOptions = {}
): Promise<void> {
  return poll(baseUrl, path, false, options)
}

async function poll(
  baseUrl: string,
  path: string,
  application: boolean,
  { maxAttempts = 30, intervalMs = 500 }: PollOptions
): Promise<void> {
  const url = `${baseUrl}${path}`
  for (let i = 0; i < maxAttempts; i++) {
    try {
      const response = await fetch(url, {
        redirect: application ? 'manual' : 'follow',
      })
      const ready = application ? response.status === 200 : response.ok
      await response.body?.cancel()
      if (ready) return
    } catch {
      // Retry connection failures while the service starts.
    }
    await new Promise((resolve) => setTimeout(resolve, intervalMs))
  }
  throw new Error(
    `Service at ${url} not ready after ${maxAttempts} attempts (${(maxAttempts * intervalMs) / 1000}s)`
  )
}
