/**
 * An address as a message may show it: where it leads, without what may sign
 * someone in. A password with a character of its own in it can make an address
 * unreadable, and then nothing tells what is what.
 */
export function shownAddress(url: string): string {
  const read = URL.canParse(url) ? new URL(url) : undefined;
  if (read?.host) return `${read.protocol}//${read.host}${read.pathname.includes("@") ? "" : read.pathname}`;
  return read || url.includes("@") ? "an address that cannot be used" : url.replace(/[?#].*$/s, "");
}

/** What fetch or a WebSocket says went wrong, which may quote the address. */
export function withoutAddress(text: string, url: string): string {
  const shown = shownAddress(url);
  const plain = text.replaceAll(url, shown);
  return URL.canParse(url) ? plain.replaceAll(new URL(url).href, shown) : plain;
}

/** What was thrown, unless it quotes the address: then an error that shows it as it may be shown. */
export function hidingAddress(err: unknown, url: string): unknown {
  const message = err instanceof Error ? err.message : String(err);
  const hidden = withoutAddress(message, url);
  return hidden === message ? err : new Error(hidden);
}
