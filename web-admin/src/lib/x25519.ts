const P = (1n << 255n) - 19n;
const A24 = 121665n;

function mod(a: bigint): bigint {
  const r = a % P;
  return r >= 0n ? r : r + P;
}

function modPow(base: bigint, exp: bigint): bigint {
  let result = 1n;
  let b = mod(base);
  let e = exp;
  while (e > 0n) {
    if ((e & 1n) === 1n) {
      result = mod(result * b);
    }
    b = mod(b * b);
    e >>= 1n;
  }
  return result;
}

function modInv(a: bigint): bigint {
  return modPow(a, P - 2n);
}

function decodeLittleEndian(bytes: Uint8Array): bigint {
  let acc = 0n;
  for (let i = 0; i < 32; i += 1) {
    acc |= BigInt(bytes[i] ?? 0) << BigInt(8 * i);
  }
  return acc;
}

function encodeLittleEndian(val: bigint): Uint8Array {
  const out = new Uint8Array(32);
  let v = mod(val);
  for (let i = 0; i < 32; i += 1) {
    out[i] = Number(v & 0xffn);
    v >>= 8n;
  }
  return out;
}

function cswap(
  swap: bigint,
  x2: bigint,
  x3: bigint,
): [bigint, bigint] {
  const mask = 0n - swap;
  const dummy = mask & (x2 ^ x3);
  return [x2 ^ dummy, x3 ^ dummy];
}

/**
 * Pure RFC 7748 X25519 scalar multiplication over GF(2^255 - 19).
 */
export function x25519ScalarMultBase(privateKeyRaw: Uint8Array): Uint8Array {
  const kBytes = new Uint8Array(privateKeyRaw);
  kBytes[0] = (kBytes[0] ?? 0) & 248;
  kBytes[31] = ((kBytes[31] ?? 0) & 127) | 64;

  const k = decodeLittleEndian(kBytes);
  const x1 = 9n;
  let x2 = 1n;
  let z2 = 0n;
  let x3 = x1;
  let z3 = 1n;
  let swap = 0n;

  for (let t = 254; t >= 0; t -= 1) {
    const kt = (k >> BigInt(t)) & 1n;
    swap ^= kt;
    [x2, x3] = cswap(swap, x2, x3);
    [z2, z3] = cswap(swap, z2, z3);
    swap = kt;

    const A = mod(x2 + z2);
    const AA = mod(A * A);
    const B = mod(x2 - z2);
    const BB = mod(B * B);
    const E = mod(AA - BB);
    const C = mod(x3 + z3);
    const D = mod(x3 - z3);
    const DA = mod(D * A);
    const CB = mod(C * B);
    const sum = mod(DA + CB);
    const diff = mod(DA - CB);
    x3 = mod(sum * sum);
    z3 = mod(x1 * mod(diff * diff));
    x2 = mod(AA * BB);
    z2 = mod(E * mod(AA + mod(A24 * E)));
  }

  [x2, x3] = cswap(swap, x2, x3);
  [z2, z3] = cswap(swap, z2, z3);

  const res = mod(x2 * modInv(z2));
  return encodeLittleEndian(res);
}

function toBase64UrlNoPad(bytes: Uint8Array): string {
  let binary = '';
  for (const b of bytes) {
    binary += String.fromCharCode(b);
  }
  return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

export interface RealityKeyPair {
  privateKey: string;
  publicKey: string;
  shortId: string;
}

/**
 * Generates an Xray / Sing-box compatible VLESS Reality X25519 keypair and random hex `short_id`.
 */
export function generateRealityKeyPair(): RealityKeyPair {
  const priv = new Uint8Array(32);
  window.crypto.getRandomValues(priv);
  priv[0] = (priv[0] ?? 0) & 248;
  priv[31] = ((priv[31] ?? 0) & 127) | 64;

  const pub = x25519ScalarMultBase(priv);
  const shortBytes = new Uint8Array(8);
  window.crypto.getRandomValues(shortBytes);
  const shortId = Array.from(shortBytes)
    .map((b) => b.toString(16).padStart(2, '0'))
    .join('');

  return {
    privateKey: toBase64UrlNoPad(priv),
    publicKey: toBase64UrlNoPad(pub),
    shortId,
  };
}

export function generateRandomHex(byteLen = 16): string {
  const bytes = new Uint8Array(byteLen);
  window.crypto.getRandomValues(bytes);
  return Array.from(bytes)
    .map((b) => b.toString(16).padStart(2, '0'))
    .join('');
}
