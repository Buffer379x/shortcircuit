// The only path for bundled SVG markup into {@html}. The admin CSP requires Trusted Types and
// admits this policy by name; it accepts nothing but the static icon and logo strings, so data
// from the API can never become markup.
import { icons } from './icons';
import { WORDMARK } from './ui/logo-paths';

interface Policy {
  createHTML(input: string): unknown;
}
interface PolicyFactory {
  createPolicy(name: string, rules: { createHTML(input: string): string }): Policy;
}

const allowed = new Set<string>([...Object.values(icons), WORDMARK.mark]);
const factory = (globalThis as { trustedTypes?: PolicyFactory }).trustedTypes;
const policy = factory?.createPolicy('shortcircuit-markup', {
  createHTML(input) {
    if (!allowed.has(input)) throw new TypeError('Only bundled markup is allowed.');
    return input;
  },
});

/** Bundled markup as a Trusted Types value, or the string where the browser has no Trusted Types. */
export function staticMarkup(markup: string): string {
  if (!allowed.has(markup)) throw new TypeError('Only bundled markup is allowed.');
  return (policy ? policy.createHTML(markup) : markup) as string;
}
