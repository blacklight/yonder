// Compact rendering of large follower/following-style counters.
//   < 10k    → exact number ("9999")
//   < 100k   → one decimal in thousands ("12.3k")
//   < 1M     → whole thousands ("123k")
//   < 100M   → one decimal in millions ("12.3M")
//   ≥ 100M   → whole millions ("123M"), same unit beyond a billion
//
// Values are truncated, not rounded: rounding 999,999 to "1000k"
// looks worse than showing "999k". A ".0" fraction is dropped
// ("12k", not "12.0k"). The decimal separator follows the active
// locale through Intl.NumberFormat.

function activeLocale(): string {
  return document.documentElement.lang || "en";
}

const FORMATTERS = new Map<string, Intl.NumberFormat>();

function numberFormat(locale: string, decimals: number): Intl.NumberFormat {
  const key = `${locale}:${decimals}`;
  let fmt = FORMATTERS.get(key);
  if (!fmt) {
    fmt = new Intl.NumberFormat(locale, {
      minimumFractionDigits: decimals,
      maximumFractionDigits: decimals,
    });
    FORMATTERS.set(key, fmt);
  }
  return fmt;
}

function render(value: number, locale: string): string {
  const decimals = Number.isInteger(value) ? 0 : 1;
  return numberFormat(locale, decimals).format(value);
}

/** Truncate `count / divisor` to one decimal. */
function scaledDecimal(count: number, divisor: number): number {
  return Math.floor((count / divisor) * 10) / 10;
}

/** Locale-grouped exact count — the tooltip behind a compact number. */
export function fullCount(count: number, locale = activeLocale()): string {
  return new Intl.NumberFormat(locale).format(count);
}

/** Compact form of a follower/following count; exact below 10k. */
export function compactCount(count: number, locale = activeLocale()): string {
  if (!Number.isFinite(count) || count < 10_000) {
    return String(count);
  }
  if (count < 100_000) {
    return `${render(scaledDecimal(count, 1_000), locale)}k`;
  }
  if (count < 1_000_000) {
    return `${render(Math.floor(count / 1_000), locale)}k`;
  }
  if (count < 100_000_000) {
    return `${render(scaledDecimal(count, 1_000_000), locale)}M`;
  }
  return `${render(Math.floor(count / 1_000_000), locale)}M`;
}
