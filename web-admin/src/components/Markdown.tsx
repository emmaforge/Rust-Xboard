import ReactMarkdown from 'react-markdown';
import remarkGfm from 'remark-gfm';

/** M11: external links target/rel, images no-referrer (admin preview). */
export function Markdown({ children }: { children: string }) {
  return (
    <ReactMarkdown
      remarkPlugins={[remarkGfm]}
      components={{
        a: ({ href, children: c, ...props }) => {
          // R3 C-L4: same allowlist as user portal; protocol-relative
          // //host is external, not a relative path.
          const external = typeof href === 'string' && /^https?:\/\//i.test(href);
          const safeHref =
            typeof href === 'string' &&
            (external ||
              /^mailto:/i.test(href) ||
              (href.startsWith('/') && !href.startsWith('//') && !href.startsWith('/\\')) ||
              href.startsWith('#'))
              ? href
              : undefined;
          return (
            <a {...props} href={safeHref}
              {...(external ? { target: '_blank', rel: 'noopener noreferrer' } : {})}>{c}</a>
          );
        },
        img: ({ alt, src, ...props }) => {
          // R7/C2-L9: images only from http(s)/data:image/relative.
          const safeSrc =
            typeof src === 'string' &&
            (/^https?:\/\//i.test(src) || /^data:image\//i.test(src) || (src.startsWith('/') && !src.startsWith('//') && !src.startsWith('/\\')))
              ? src
              : undefined;
          if (!safeSrc) return null;
          return (
            <img {...props} src={safeSrc} alt={alt ?? ''} referrerPolicy="no-referrer" loading="lazy" />
          );
        },
      }}
    >
      {children}
    </ReactMarkdown>
  );
}
