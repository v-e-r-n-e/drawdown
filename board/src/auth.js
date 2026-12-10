// Handle tokens and the admin token.
//
// A handle's token is 32 random bytes, returned once when the handle is claimed. The board keeps
// only its SHA-256 hash, so a copy of the database cannot be used to post as anyone.

const enc = new TextEncoder();
export const TOKEN_RE = /^ddb_[A-Za-z0-9_-]{43}$/;

function b64url(bytes) {
  let s = '';
  for (const b of bytes) s += String.fromCharCode(b);
  return btoa(s).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}
function hex(buf) {
  return Array.from(new Uint8Array(buf), b => b.toString(16).padStart(2, '0')).join('');
}

export function newToken() {
  return 'ddb_' + b64url(crypto.getRandomValues(new Uint8Array(32)));
}

export async function sha256Hex(s) {
  return hex(await crypto.subtle.digest('SHA-256', enc.encode(s)));
}

// Compares two strings in time that depends only on their lengths. Both sides here are always
// 64-character hex digests, so the length reveals nothing.
export function sameString(a, b) {
  if (typeof a !== 'string' || typeof b !== 'string') return false;
  const x = enc.encode(a), y = enc.encode(b);
  let diff = x.length ^ y.length;
  for (let i = 0; i < Math.max(x.length, y.length); i++) diff |= (x[i] ?? 0) ^ (y[i] ?? 0);
  return diff === 0;
}

// The token in `Authorization: Bearer <token>`, or null.
export function bearer(request) {
  const h = request.headers.get('authorization');
  if (!h || h.length > 200) return null;
  const m = /^Bearer\s+(\S+)\s*$/i.exec(h);
  return m ? m[1] : null;
}

// Whether `presented` is the token whose hash is `storedHash`.
export async function tokenMatches(presented, storedHash) {
  if (!presented || !TOKEN_RE.test(presented) || !storedHash) return false;
  return sameString(await sha256Hex(presented), storedHash);
}

// Admin actions need ADMIN_TOKEN set to at least 32 characters; with anything shorter they are off.
export function adminEnabled(env) {
  return typeof env.ADMIN_TOKEN === 'string' && env.ADMIN_TOKEN.length >= 32;
}
export async function isAdmin(request, env) {
  if (!adminEnabled(env)) return false;
  const t = bearer(request);
  if (!t) return false;
  const [a, b] = await Promise.all([sha256Hex(t), sha256Hex(env.ADMIN_TOKEN)]);
  return sameString(a, b);
}
