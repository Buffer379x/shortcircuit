// Link targets that come from stored data, such as destinations, rule destinations, and short
// URLs built from a domain origin. The server validates them on every write and restore; this
// keeps the interface safe even if a value bypassed those checks.

/** `value` when it is an absolute `http:` or `https:` URL, otherwise `undefined`, so the link
 * renders without an `href` instead of with a script, data, or other URL. Bind every `href`
 * that is not a route of the interface through it. */
export function safeHref(value: string | null | undefined): string | undefined {
  if (!value) return undefined;
  try {
    const { protocol } = new URL(value);
    return protocol === 'http:' || protocol === 'https:' ? value : undefined;
  } catch {
    return undefined;
  }
}
