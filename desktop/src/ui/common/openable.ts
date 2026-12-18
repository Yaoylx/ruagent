// Kept in exact sync with the opener:allow-open-url scope in
// src-tauri/capabilities/main.json: only full http(s) URLs, so malformed
// strings like `https:foo` and mailto/tel/custom/file schemes render as plain text.
const OPENABLE = /^https?:\/\//i;

/// True when the href may be handed to the opener plugin (http/https only).
export function isOpenableHref(href: string): boolean {
  return OPENABLE.test(href);
}

/// A single `/`-rooted link target is the ONLY local-path form that
/// reaches the Link component through the markdown pipeline: `file://`
/// and `~/` are blocked before it, and paths with spaces or non-ASCII
/// characters arrive percent-encoded. This decodes once — malformed
/// percent sequences throw inside decodeURIComponent and yield null, so
/// the caller renders the text plainly instead of erroring. A protocol-
/// relative `//host` href is never a local path. The decoded result must
/// still be a single-`/` absolute path.
export function parseLocalPathHref(href: string): string | null {
  if (!href.startsWith('/') || href.startsWith('//')) return null;
  let decoded: string;
  try {
    decoded = decodeURIComponent(href);
  } catch {
    return null;
  }
  if (!decoded.startsWith('/') || decoded.startsWith('//')) return null;
  return decoded;
}
