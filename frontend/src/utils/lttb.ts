/** Largest-Triangle-Three-Buckets downsampling (self-implemented per AGENT_PROMPT §1).
 *
 *  Returns the indices to keep so every series (and the illegal-value mask) can be reduced
 *  with the same x positions. Nulls (gaps) are treated as the previous finite value while
 *  selecting a representative; the caller keeps the original null afterwards.
 */
export function lttbIndices(x: number[], y: (number | null)[], threshold: number): number[] {
  const n = x.length
  if (threshold >= n || threshold < 3) {
    return Array.from({ length: n }, (_, i) => i)
  }

  const filled = new Array<number>(n)
  let last = 0
  for (let i = 0; i < n; i++) {
    const v = y[i]
    if (v != null && Number.isFinite(v)) last = v
    filled[i] = last
  }

  const indices: number[] = [0]
  const every = (n - 2) / (threshold - 2)
  let a = 0

  for (let i = 0; i < threshold - 2; i++) {
    const avgStart = Math.floor((i + 1) * every) + 1
    const avgEnd = Math.min(Math.floor((i + 2) * every) + 1, n)
    let avgX = 0
    let avgY = 0
    let count = 0
    for (let j = avgStart; j < avgEnd; j++) {
      avgX += x[j]
      avgY += filled[j]
      count++
    }
    if (count === 0) {
      const j = Math.min(avgStart, n - 1)
      avgX = x[j]
      avgY = filled[j]
    } else {
      avgX /= count
      avgY /= count
    }

    const rangeStart = Math.floor(i * every) + 1
    const rangeEnd = Math.min(Math.floor((i + 1) * every) + 1, n)
    const ax = x[a]
    const ay = filled[a]
    let maxArea = -1
    let chosen = rangeStart
    for (let j = rangeStart; j < rangeEnd; j++) {
      const area = Math.abs((ax - avgX) * (filled[j] - ay) - (ax - x[j]) * (avgY - ay)) * 0.5
      if (area > maxArea) {
        maxArea = area
        chosen = j
      }
    }
    indices.push(chosen)
    a = chosen
  }

  indices.push(n - 1)
  return indices
}
