/**
 * An address as a message may show it: where it leads, without what may sign
 * someone in. A password with a character of its own in it, such as a slash,
 * makes another address of it: an @ that is left over says that nobody knows
 * what is what.
 */
export function shownAddress(url: string): string {
  const read = URL.canParse(url) ? new URL(url) : undefined;
  if (read) {
    read.username = "";
    read.password = "";
  }
  const unsure = (read?.href ?? url).includes("@") || (read && !read.host);
  if (unsure) return "the configured address";
  return read ? `${read.protocol}//${read.host}${read.pathname}` : url.replace(/[?#].*$/s, "");
}

/** What fetch or a WebSocket says went wrong, which may quote the address. */
export function withoutAddress(text: string, url: string): string {
  const shown = () => shownAddress(url);
  const plain = text.replaceAll(url, shown);
  return URL.canParse(url) ? plain.replaceAll(new URL(url).href, shown) : plain;
}

/** What was thrown, unless it quotes the address: then an error that shows it as it may be shown. */
export function hidingAddress(err: unknown, url: string): unknown {
  const message = err instanceof Error ? err.message : String(err);
  const hidden = withoutAddress(message, url);
  return hidden === message ? err : new Error(hidden);
}
