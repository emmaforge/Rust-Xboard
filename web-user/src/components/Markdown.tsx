import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';

/** M11: shared markdown renderer — external links open safely
 * (target/rel), images send no referrer and lazy-load. */
export function Markdown({ children }: { children: string }) {
  return (
    <ReactMarkdown
      remarkPlugins={[remarkGfm]}
      components={{
        a: ({ href, children: linkChildren, node: _node, ...props }) => {
          const external = typeof href === 'string' && /^https?:\/\//i.test(href);
          // R7/C2-L9: only http(s)/mailto/relative links render as href.
          const safeHref =
            typeof href === 'string' &&
            (/^https?:\/\//i.test(href) || /^mailto:/i.test(href) || (href.startsWith('/') && !href.startsWith('//') && !href.startsWith('/\\')) || href.startsWith('#'))
              ? href
              : undefined;
          return (
            <a
              {...props}
              href={safeHref}
              {...(external ? { target: '_blank', rel: 'noopener noreferrer' } : {})}
            >
              {linkChildren}
            </a>
          );
        },
        table: ({ children: tableChildren, node: _node, ...props }) => (
          <div className="overflow-x-auto">
            <table {...props}>{tableChildren}</table>
          </div>
        ),
        img: ({ alt, src, node: _node, ...props }) => {
          // R7/C2-L9: images only from http(s)/data:image/relative.
          const safeSrc =
            typeof src === 'string' &&
            (/^https?:\/\//i.test(src) || /^data:image\//i.test(src) || (src.startsWith('/') && !src.startsWith('//') && !src.startsWith('/\\')))
              ? src
              : undefined;
          if (!safeSrc) return null;
          return (
            <img {...props} src={safeSrc} alt={alt ?? ''} referrerPolicy="no-referrer" loading="lazy" className="max-w-full h-auto" />
          );
        },
      }}
    >
      {children}
    </ReactMarkdown>
  );
}
