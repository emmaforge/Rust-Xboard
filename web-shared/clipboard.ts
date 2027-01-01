/** Prefer the Clipboard API. Plain HTTP and denied permissions need the legacy path. */
export async function copyTextToClipboard(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // Try the fallback below.
  }
  try {
    const ta = document.createElement('textarea');
    ta.value = text;
    ta.style.position = 'fixed';
    ta.style.opacity = '0';
    const body = document.body;
    body.appendChild(ta);
    try {
      ta.select();
      return document.execCommand('copy');
    } finally {
      body.removeChild(ta);
    }
  } catch {
    return false;
  }
}
