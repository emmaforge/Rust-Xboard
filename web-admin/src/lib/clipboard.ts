/**
 * Copy text to the clipboard, with a legacy fallback for non-secure
 * contexts (plain HTTP): `navigator.clipboard` requires HTTPS or
 * localhost, so on an HTTP staging host it is unavailable (or rejects)
 * and a bare `writeText` call always fails. Falls back to a temporary
 * textarea + `document.execCommand('copy')`, the same pattern already
 * used in web-user (`web-user/src/lib/clipboard.ts`) and in web-admin's
 * node list.
 *
 * Returns true when the text was copied by either path, false when
 * both paths fail. Never throws.
 */
export async function copyTextToClipboard(text: string): Promise<boolean> {
  try {
    if (navigator.clipboard?.writeText) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    // Fall through to the legacy path below.
  }
  try {
    const ta = document.createElement('textarea');
    ta.value = text;
    ta.style.position = 'fixed';
    ta.style.opacity = '0';
    document.body.appendChild(ta);
    ta.select();
    const ok = document.execCommand('copy');
    document.body.removeChild(ta);
    return ok;
  } catch {
    return false;
  }
}
