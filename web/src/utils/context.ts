// formatContextWindow renders a model context window size compactly:
// 128000 -> "128K", 200000 -> "200K", 1048576 -> "1M", 32768 -> "32.8K".
// Unknown or non-positive values render as an em dash.
export const formatContextWindow = (tokens?: number | null): string => {
  if (tokens === undefined || tokens === null || !Number.isFinite(tokens) || tokens <= 0) return '—'
  const compact = (value: number): string => {
    const rounded = Math.round(value * 10) / 10
    return Number.isInteger(rounded) ? String(rounded) : rounded.toFixed(1)
  }
  if (tokens >= 1_000_000) return `${compact(tokens / 1_000_000)}M`
  if (tokens >= 1_000) return `${compact(tokens / 1_000)}K`
  return String(Math.round(tokens))
}
