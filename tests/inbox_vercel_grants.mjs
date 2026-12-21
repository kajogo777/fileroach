// Opt-in v2 storage contract test. Run only against an isolated private development
// store. See docs/rfc-durable-sync.md for setup, costs and cleanup.
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { createHash, randomBytes } from 'node:crypto';
import { setTimeout as sleep } from 'node:timers/promises';
import { del, get, issueSignedToken, list, presignUrl } from '@vercel/blob';

function check(ok, reason) {
  if (!ok) throw new Error(reason);
}

const storeId = process.env.FILEROACH_VERCEL_TEST_STORE;
const auth = { storeId, oidcToken: process.env.VERCEL_OIDC_TOKEN };
check(/^store_[a-z0-9]+$/i.test(storeId) && auth.oidcToken && !process.env.BLOB_READ_WRITE_TOKEN,
  'Select a private test store and use development OIDC only');
const host = storeId.slice(6).toLowerCase() + '.private.blob.vercel-storage.com';
const prefix = 'fr2-check-' + randomBytes(16).toString('hex') + '-';
const wireLimit = 32 * 1024 * 1024 + 65536;
const stress = process.argv.includes('--stress');
const started = Date.now();
const log = (...args) => console.log(Math.round((Date.now() - started) / 1000) + 's', ...args);
const digest = bytes => createHash('sha256').update(bytes).digest('hex');
const receipts = new Map();

async function sign(name, limit = wireLimit, lifetime = 86400000) {
  const pathname = prefix + name;
  const start = Date.now();
  const token = await issueSignedToken({
    ...auth, pathname, operations: ['put'], maximumSizeInBytes: limit, validUntil: start + lifetime,
  });
  const { presignedUrl } = await presignUrl(token, {
    operation: 'put', pathname, access: 'private', addRandomSuffix: true, allowOverwrite: false,
  });
  const url = new URL(presignedUrl);
  check(url.origin === 'https://vercel.com' && url.pathname === '/api/blob/' &&
    url.searchParams.get('pathname') === pathname &&
    url.searchParams.get('vercel-blob-add-random-suffix') === 'true' &&
    url.searchParams.get('vercel-blob-allow-overwrite') === 'false', 'unexpected signed URL shape');
  log('issued', name, 'TTL (seconds)', (token.validUntil - start) / 1000);
  check(token.validUntil <= start + lifetime, 'longer than requested grant');
  return { url: presignedUrl, pathname, until: token.validUntil };
}

// The uploader only has the verbatim PUT URL. Never send receiver credentials.
async function request(url, body, method = 'PUT') {
  const response = await fetch(url, {
    method, body, redirect: 'error', signal: AbortSignal.timeout(90000),
    headers: { 'x-vercel-blob-access': 'private', 'x-api-version': '12',
      'content-type': 'application/octet-stream' },
  });
  const result = await response.json().catch(() => ({}));
  return { status: response.status, result };
}

function scoped(blob) {
  return blob.pathname.startsWith(prefix) &&
    blob.url === 'https://' + host + '/' + blob.pathname;
}

async function upload(grant, bytes) {
  const { status, result } = await request(grant.url, bytes);
  check([200, 201].includes(status), 'PUT failed HTTP ' + status);
  check(scoped(result) && result.pathname.startsWith(grant.pathname + '-'), 'invalid receipt');
  check(!receipts.has(result.pathname), 'duplicate pathname');
  receipts.set(result.pathname, { size: bytes.length, hash: digest(bytes) });
  return result;
}

async function verify(pathname) {
  const item = await get(pathname, { ...auth, access: 'private', useCache: false });
  check(item?.statusCode === 200, 'missing object');
  const hash = createHash('sha256');
  for await (const chunk of item.stream) hash.update(chunk);
  check(hash.digest('hex') === receipts.get(pathname).hash, 'contents changed');
}

async function inventory(scope = prefix, limit = 137) {
  const names = new Set();
  let cursor;
  let pages = 0;
  do {
    const page = await list({ ...auth, prefix: scope, limit, cursor });
    for (const blob of page.blobs) {
      check(scoped(blob) && blob.pathname.startsWith(scope), 'list escaped test prefix');
      check(!names.has(blob.pathname), 'duplicate in paginated listing');
      names.add(blob.pathname);
    }
    check(!page.hasMore || (page.cursor && page.cursor !== cursor), 'stalled listing');
    cursor = page.hasMore ? page.cursor : undefined;
    pages++;
  } while (cursor);
  return { names, pages };
}

// Keep requests below the documented per-minute rates. Finish in-flight calls
// before cleanup, including when one worker fails.
async function paced(items, rate, task) {
  for (let i = 0; i < items.length; i += rate) {
    const start = Date.now();
    const end = Math.min(i + rate, items.length);
    let next = i;
    const workers = Array.from({ length: Math.min(8, end - i) }, async () => {
      while (next < end) await task(items[next++]);
    });
    const results = await Promise.allSettled(workers);
    const failure = results.find(r => r.status === 'rejected');
    if (failure) throw failure.reason;
    if (end % (rate * 10) === 0 || end === items.length) log('progress', end, '/', items.length);
    await sleep(Math.max(0, 1000 - (Date.now() - start)));
  }
}

async function cleanup() {
  await sleep(1200);
  for (let attempt = 0; attempt < 3; attempt++) {
    const { names } = await inventory();
    if (names.size === 0) {
      await sleep(1200);
      if ((await inventory()).names.size === 0) return log('cleanup verified, empty prefix');
    }
    const paths = [...names];
    log('deleting only this test prefix', paths.length);
    const batch = stress ? 40 : 12;
    for (let i = 0; i < paths.length; i += batch) {
      await del(paths.slice(i, i + batch), auth);
      await sleep(1000);
    }
  }
  check((await inventory()).names.size === 0, 'cleanup incomplete');
}

// A listing cursor is not a delivery sequence. Observe what happens if a
// second batch of random names appears after we read the first page.
async function concurrentListing() {
  const grant = await sign('paging', 1024, 120000);
  const send = () => upload(grant, randomBytes(128));
  await paced(Array.from({ length: 8 }), 8, send);
  const first = await list({ ...auth, prefix: grant.pathname, limit: 5 });
  check(first.hasMore && first.cursor, 'expected a second page');
  await paced(Array.from({ length: 32 }), 8, send);
  const seen = new Set(first.blobs.map(b => b.pathname));
  let cursor = first.cursor;
  while (cursor) {
    const page = await list({ ...auth, prefix: grant.pathname, limit: 5, cursor });
    for (const blob of page.blobs) seen.add(blob.pathname);
    check(!page.hasMore || (page.cursor && cursor !== page.cursor), 'stalled listing');
    cursor = page.hasMore ? page.cursor : undefined;
  }
  const fresh = await inventory(grant.pathname, 5);
  const expected = [...receipts.keys()].filter(p => p.startsWith(grant.pathname + '-'));
  check(fresh.names.size === 40 && expected.every(p => fresh.names.has(p)), 'incomplete fresh scan');
  log('concurrent listing unique', seen.size, 'fresh scan', fresh.names.size,
      'pages', fresh.pages, 'missed by cursor', expected.filter(p => !seen.has(p)).length);
}

async function interruptedUpload() {
  const grant = await sign('interrupt', 65536, 120000);
  const bytes = randomBytes(65536);
  const fixture = fileURLToPath(new URL('./inbox_interrupted.py', import.meta.url));
  const child = spawnSync('python3', [fixture], {
    input: JSON.stringify([grant.url, bytes.toString('hex')]),
    env: { PATH: process.env.PATH }, timeout: 15000,
  });
  check(child.status === 0, 'could not send partial PUT');
  await sleep(1500);
  check((await inventory(grant.pathname)).names.size === 0, 'partial object visible');
  await upload(grant, bytes);
  log('interrupted upload invisible, complete retry accepted');
}

async function test() {
  log('test prefix', prefix);
  check((await inventory()).names.size === 0, 'prefix already in use');
  try {
    const data = await sign('data');
    const commit = await sign('commit');
    const retry = randomBytes(256);
    const original = await upload(data, retry);
    await upload(data, retry);
    await verify(original.pathname);
    const anonymous = await fetch(original.url, { redirect: 'manual' });
    await anonymous.body?.cancel();
    log('anonymous GET', anonymous.status);
    check([401, 403].includes(anonymous.status), 'unexpected private access result');
    for (const method of ['GET', 'DELETE']) {
      const { status } = await request(data.url, undefined, method);
      log(method, 'with PUT URL', status);
      check([401, 403].includes(status), 'unexpected PUT URL access result');
    }
    for (const [name, value] of [
      ['pathname', original.pathname],
      ['vercel-blob-add-random-suffix', 'false'],
      ['vercel-blob-allow-overwrite', 'true'],
    ]) {
      const changed = new URL(data.url);
      changed.searchParams.set(name, value);
      const { status } = await request(changed, retry);
      log('changed', name, status);
      check([401, 403].includes(status), 'unexpected change accepted');
    }
    const short = await sign('expiry', 256, 6000);
    await upload(short, retry);
    const over = await request(short.url, randomBytes(257));
    log('over size limit', over.status);
    check(over.status === 403 && /length|size/i.test(over.result.error?.message), 'size check failed');
    await sleep(Math.max(0, short.until - Date.now() + 2000));
    const expired = await request(short.url, retry);
    log('after expiration', expired.status);
    check(expired.status === 403 && /expired/i.test(expired.result.error?.message), 'expiry check failed');
    await upload(await sign('expiry', 256, 120000), retry);
    if (stress) {
      const large = await upload(data, randomBytes(wireLimit));
      await verify(large.pathname);
      log('verified wire limit in bytes', wireLimit);
    }
    for (const [grant, count] of [[data, stress ? 2048 : 4], [commit, stress ? 300 : 4]]) {
      log('reusing one URL for', count, 'uploads');
      await paced(Array.from({ length: count }), stress ? 32 : 4, () => upload(grant, randomBytes(256)));
      const { names, pages } = await inventory(grant.pathname);
      const expected = [...receipts.keys()].filter(p => p.startsWith(grant.pathname + '-'));
      log('scope inventory', names.size, 'expected', expected.length, 'pages', pages);
      check(names.size === expected.length && expected.every(p => names.has(p)), 'prefix listing differs');
    }
    if (process.argv.includes('--recovery')) {
      await interruptedUpload();
      await concurrentListing();
    }
    const { names, pages } = await inventory();
    log('total inventory', names.size, 'expected', receipts.size, 'pages', pages);
    check(names.size === receipts.size && [...receipts.keys()].every(p => names.has(p)), 'missing receipts');
    await paced([...names], stress ? 48 : 8, verify);
    log('verified all payloads', receipts.size, 'bytes', [...receipts.values()].reduce((n, r) => n + r.size, 0));
  } finally {
    await cleanup();
  }
}

test().catch(error => {
  // Keep signed URLs and provider credentials out of diagnostics.
  log('FAILED', error.name, String(error.message).replace(/https?:\S+|[\w_-]{22,}/g, '[redacted]').slice(0, 160));
  process.exitCode = 1;
});
