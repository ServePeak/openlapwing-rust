import type { ModelPrice } from '../api'

/**
 * Shared price formatting/selection helpers.
 *
 * Invariant: a known price is never hidden by a free/provider-free/model-free
 * toggle. "Free" is only used when no price is known, or when every known side
 * of the price is exactly zero. Free state is rendered as a separate badge.
 */
export type ModelPriceLike = Pick<ModelPrice, 'input_per_1m' | 'output_per_1m'>

/** True when at least one side of the price is known. */
export const hasKnownPrice = (price?: ModelPriceLike | null): price is ModelPriceLike =>
  !!price && (price.input_per_1m !== undefined || price.output_per_1m !== undefined)

/** True when at least one side is known and every known side is exactly 0. */
export const isZeroPrice = (price?: ModelPriceLike | null): boolean => {
  if (!hasKnownPrice(price)) return false
  const known = [price.input_per_1m, price.output_per_1m].filter((v): v is number => v !== undefined)
  return known.length > 0 && known.every((v) => v === 0)
}

/** Sum of the known sides (missing sides count as 0); undefined when unknown. */
export const priceSum = (price?: ModelPriceLike | null): number | undefined => {
  if (!hasKnownPrice(price)) return undefined
  return (price.input_per_1m ?? 0) + (price.output_per_1m ?? 0)
}

/**
 * Formats one price for display. Returns 'Free' only for a known all-zero
 * price, '—' when nothing is known, and "$input / $output" otherwise.
 */
export const formatModelPrice = (price?: ModelPriceLike | null): string => {
  if (!hasKnownPrice(price)) return '—'
  if (isZeroPrice(price)) return 'Free'
  const fmt = (v?: number) => (v === undefined ? '—' : `$${v}`)
  return `${fmt(price.input_per_1m)} / ${fmt(price.output_per_1m)}`
}

export interface CheapestPrices {
  /** Cheapest known price, including an all-zero (free) price. */
  cheapest?: ModelPriceLike
  /** Cheapest known price that is not all-zero, when one exists. */
  cheapestNonZero?: ModelPriceLike
}

/** Picks the cheapest known price and the cheapest non-zero price. */
export const pickCheapestPrices = (
  prices: Array<ModelPriceLike | undefined | null> | Record<string, ModelPriceLike | undefined>
): CheapestPrices => {
  const values = Array.isArray(prices) ? prices : Object.values(prices)
  let cheapest: ModelPriceLike | undefined
  let cheapestSum = Number.POSITIVE_INFINITY
  let cheapestNonZero: ModelPriceLike | undefined
  let cheapestNonZeroSum = Number.POSITIVE_INFINITY
  for (const value of values) {
    if (!hasKnownPrice(value)) continue
    const price = value
    const sum = priceSum(price)!
    if (sum < cheapestSum) {
      cheapestSum = sum
      cheapest = price
    }
    if (!isZeroPrice(price) && sum < cheapestNonZeroSum) {
      cheapestNonZeroSum = sum
      cheapestNonZero = price
    }
  }
  return { cheapest, cheapestNonZero }
}

export interface ModelPriceSummary {
  /** Main price text: a known price, 'Free' fallback, or '—'. */
  text: string
  /** Secondary "paid from" price shown when a free price would hide a real one. */
  fromText?: string
  /** Whether to render the separate Free badge next to the price text. */
  showFreeBadge: boolean
}

/**
 * Builds the main-row price presentation. A known price always wins over the
 * free state; when the cheapest known price is exactly zero but another
 * provider charges, the real price is surfaced as a secondary line instead of
 * being swallowed by "Free".
 */
export const summarizeModelPrice = (opts: {
  cheapest?: ModelPriceLike
  cheapestNonZero?: ModelPriceLike
  isFree: boolean
  hasExplicitFree?: boolean
}): ModelPriceSummary => {
  const { cheapest, cheapestNonZero, isFree, hasExplicitFree } = opts
  let text = formatModelPrice(cheapest)
  let fromText: string | undefined
  if (isZeroPrice(cheapest) && cheapestNonZero) {
    const paid = formatModelPrice(cheapestNonZero)
    if (paid !== 'Free' && paid !== '—') fromText = paid
  }
  if (text === '—' && isFree) text = 'Free'
  return {
    text,
    fromText,
    showFreeBadge: !!hasExplicitFree && text !== 'Free',
  }
}
