import { QRCodeSVG } from 'qrcode.react';
import { Component, type ReactNode } from 'react';

/** QR capacity guard: level M holds ~2331 bytes, L ~2953. Payloads
 * over 2000 chars (or multi-byte heavy) can make QRCodeSVG throw
 * during render and crash the whole payment page; fall back to a
 * copyable text block instead. */
export const QR_MAX_PAYLOAD = 2000;

class QrBoundary extends Component<
  { fallback: ReactNode; children: ReactNode },
  { failed: boolean }
> {
  state = { failed: false };
  static getDerivedStateFromError() {
    return { failed: true };
  }
  render() {
    return this.state.failed ? this.props.fallback : this.props.children;
  }
}

export function SafeQrCode({
  value,
  size,
  level,
}: {
  value: string;
  size: number;
  level?: 'L' | 'M' | 'Q' | 'H';
}) {
  const fallback = (
    <div className="max-w-full space-y-2">
      <p className="break-all rounded-lg bg-subtle/60 p-3 font-mono text-xs text-secondary">
        {value}
      </p>
      <button
        type="button"
        className="cursor-pointer rounded-lg border border-border px-3 py-1.5 text-xs font-medium"
        onClick={() => void navigator.clipboard?.writeText(value).catch(() => undefined)}
      >
        Copy
      </button>
    </div>
  );
  if (value.length > QR_MAX_PAYLOAD) return fallback;
  return (
    <QrBoundary key={value} fallback={fallback}>
      <QRCodeSVG value={value} size={size} level={level} />
    </QrBoundary>
  );
}
