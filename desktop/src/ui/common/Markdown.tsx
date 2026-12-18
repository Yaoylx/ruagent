import { openUrl } from '@tauri-apps/plugin-opener';
import { createContext, memo, useContext, type ComponentPropsWithoutRef } from 'react';
import { defaultRehypePlugins, Streamdown, type Components, type ExtraProps } from 'streamdown';
import { openLocalPath } from '../../kernel/client';
import { reportError } from '../../store/connections';
import { codePlugin } from './highlight';
import { isOpenableHref, parseLocalPathHref } from './openable';
import { t, useT } from '../../l10n/t';

// Model output: raw HTML is not rendered (no rehype-raw, `skipHtml`), and
// what remains is sanitized and hardened (plan §8.2).
type HastNode = {
  type?: string;
  tagName?: string;
  properties?: Record<string, unknown>;
  children?: HastNode[];
};

/// Tiny rehype plugin running AFTER sanitize and BEFORE harden, because
/// harden rewrites `//host/x`, `./x` and `../x` links into root-absolute
/// paths (`/x`) — indistinguishable from genuine single-`/` local links
/// by the time the Link component sees them. On the ORIGINAL href this
/// marks exactly two facts as internal data attributes:
///
///  - `data-local-href`: the original href is a single-`/` absolute path
///    (never `//`): the ONLY shape eligible for the local-open command.
///  - `data-inside-link` on every descendant `code`: even when harden
///    then replaces a blocked link with a plain `[blocked]` span, the
///    inline code inside it must never become a clickable path — the
///    label of a link-looking construct is never a file-open button.
function markLocalLinks() {
  return (tree: HastNode) => {
    const walk = (node: HastNode) => {
      if (node.type === 'element' && node.tagName === 'a') {
        const raw = node.properties?.href;
        if (typeof raw === 'string' && raw.startsWith('/') && !raw.startsWith('//')) {
          node.properties = { ...node.properties, 'data-local-href': '1' };
        }
        const markCode = (inside: HastNode) => {
          if (inside.type === 'element' && inside.tagName === 'code') {
            inside.properties = { ...inside.properties, 'data-inside-link': '1' };
          }
          inside.children?.forEach(markCode);
        };
        node.children?.forEach(markCode);
      }
      node.children?.forEach(walk);
    };
    walk(tree);
  };
}

const REHYPE = [
  defaultRehypePlugins.sanitize,
  [markLocalLinks],
  defaultRehypePlugins.harden,
].filter(
  (plugin): plugin is NonNullable<typeof plugin> => plugin !== undefined,
) as NonNullable<typeof defaultRehypePlugins.sanitize>[];

const openLocal = (path: string) => {
  openLocalPath(path).catch(error => reportError(t("打不开本地文件 {{v0}}：{{v1}}", { v0: path, v1: String(error) })));
};

/// True when the inline code is rendered inside a link: interactive
/// elements must not nest, so a path-looking inline code inside an `<a>`
/// is NOT clickable — the link itself already is.
const InsideLink = createContext(false);

function Link({
  href,
  children,
  node: _node,
  ...rest
}: ComponentPropsWithoutRef<'a'> & ExtraProps) {
  // The internal marker, never written to the DOM: only ORIGINAL
  // single-`/` hrefs (before harden's rewriting) may reach the
  // local-open command. `//host/x`, `./x` and `../x` arrive rewritten as
  // root paths WITHOUT the marker and render as plain text — a
  // host-bearing or relative link is never a local file.
  useT();
  const restProps = { ...(rest as Record<string, unknown>) };
  const localMarked = restProps['data-local-href'] === '1';
  delete restProps['data-local-href'];
  if (!href) return <span>{children}</span>;
  const local = localMarked ? parseLocalPathHref(href) : null;
  if (local !== null) {
    return (
      <InsideLink.Provider value={true}>
        <a
          href={href}
          title={local}
          onClick={event => {
            event.preventDefault();
            openLocal(local);
          }}
        >
          {children}
        </a>
      </InsideLink.Provider>
    );
  }
  if (!isOpenableHref(href)) return <span>{children}</span>;
  return (
    <InsideLink.Provider value={true}>
      <a
        href={href}
        title={href}
        onClick={event => {
          event.preventDefault();
          openUrl(href).catch(error => reportError(t("打不开链接 {{v0}}：{{v1}}", { v0: href, v1: String(error) })));
        }}
      >
        {children}
      </a>
    </InsideLink.Provider>
  );
}

/// A pure inline absolute path: a single leading `/` (never `//` — a
/// protocol-relative or server-share text is not a local path), at least
/// two `/` (two path levels, so slash commands like /model or /clear are
/// never mistaken for paths), no whitespace, an optional trailing
/// `:line(:column)` as editors print them. The text is the markdown
/// source verbatim — NEVER passed through decodeURIComponent:
/// percent-encoding only exists in link hrefs, and a literal `%20` in a
/// file name must stay literal.
const INLINE_PATH = /^\/(?!\/)\S+$/;
const inlineLocalPath = (text: string): string | null => {
  if (!INLINE_PATH.test(text)) return null;
  const body = text.replace(/:\d+(:\d+)?$/, '');
  if ((body.match(/\//g) ?? []).length < 2) return null;
  return text;
};

function InlineCode({ children, className, node: _node, ...props }: ComponentPropsWithoutRef<'code'> & ExtraProps) {
  // `data-inside-link` is the pre-harden marker: an inline code inside a
  // BLOCKED link (replaced by a plain span, so the InsideLink context is
  // gone) stays inert exactly like one inside a live link. Never written
  // to the DOM. `node` is the AST object — never a DOM attribute either.
  useT();
  const rest = { ...(props as Record<string, unknown>) };
  const markedInsideLink = rest['data-inside-link'] === '1';
  delete rest['data-inside-link'];
  const insideLink = useContext(InsideLink) || markedInsideLink;
  const text = typeof children === 'string' ? children : null;
  const path = insideLink || text === null ? null : inlineLocalPath(text);
  // Streamdown's default inline-code classes and marker attribute are
  // preserved verbatim (rounded bg-muted px-1.5 py-0.5 font-mono text-sm
  // + data-streamdown=inline-code) so an ordinary inline code renders
  // exactly like the unmodified component.
  const classes = ['rounded bg-muted px-1.5 py-0.5 font-mono text-sm', className]
    .filter(Boolean)
    .join(' ');
  const code = (
    <code className={classes} data-streamdown="inline-code" {...rest}>
      {children}
    </code>
  );
  if (path !== null) {
    return (
      <a
        href={path}
        title={path}
        onClick={event => {
          event.preventDefault();
          openLocal(path);
        }}
      >
        {code}
      </a>
    );
  }
  return code;
}

/// The CSP loads no remote images; show where the image would be.
function Image({ src, alt }: ComponentPropsWithoutRef<'img'> & ExtraProps) {
  useT();
  return (
    <span className="md-muted" title={typeof src === 'string' ? src : undefined}>
      {t("[图片{{v0}}]", { v0: alt ? `：${alt}` : '' })}
    </span>
  );
}

// `inlineCode` is streamdown's dedicated hook for INLINE code only — its
// dispatch is `code = props => 'data-block' in props ? code : inlineCode`.
// Overriding `code` instead would hijack block code rendering (shiki
// highlighting, copy controls), so it is never touched here.
const COMPONENTS = { a: Link, img: Image, inlineCode: InlineCode } satisfies Components;

export const Markdown = memo(function Markdown({ text, streaming = false }: { text: string; streaming?: boolean }) {
  return (
    <Streamdown
      className="md selectable"
      mode={streaming ? 'streaming' : 'static'}
      parseIncompleteMarkdown={streaming}
      skipHtml
      rehypePlugins={REHYPE}
      components={COMPONENTS}
      plugins={{ code: codePlugin }}
      controls={{ code: true, table: false, mermaid: false, image: false }}
      lineNumbers={false}
    >
      {text}
    </Streamdown>
  );
});
