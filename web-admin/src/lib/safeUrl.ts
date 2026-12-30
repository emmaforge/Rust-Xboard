/** M10: only https URLs (no embedded credentials) may be opened as
 * payment redirect targets. Anything else is refused client-side too
 * (the backend already validates). */
export function isSafeHttpsUrl(raw: string): boolean {
  // Round-6 V7 (C-L1): browsers strip tab/CR/LF inside URLs, so
  // validate the stripped form an attacker would actually get.
  const cleaned = raw.replace(/[\t\r\n]/g, '');
  try {
    const u = new URL(cleaned);
    return u.protocol === 'https:' && u.hostname !== '' && u.username === '' && u.password === '';
  } catch {
    return false;
  }
}

/** Images/links from server payloads: https or same-origin relative only. */
export function isSafeImageUrl(raw: string | null | undefined): raw is string {
  if (!raw) return false;
  const cleaned = raw.replace(/[\t\r\n]/g, '');
  if (cleaned.startsWith('/') && !cleaned.startsWith('//') && !cleaned.startsWith('/\\')) {
    return true;
  }
  return isSafeHttpsUrl(cleaned);
}
