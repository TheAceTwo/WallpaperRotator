// Shared Immich logic for the ChromeOS extension.
// Mirrors crates/immich-core (Rust). Pure JS: no chrome.* APIs, so it can be
// unit-tested in Node (see test/immich.test.mjs).

/**
 * Parse https://host/share/<key> or https://host/s/<slug>, or an album picked
 * after signing in, https://host/albums/<id> (used with the account's API key,
 * set as `link.apiKey`).
 */
export function parseShareLink(input) {
  let url;
  try {
    url = new URL(String(input).trim());
  } catch {
    throw new Error("Not a valid link.");
  }
  if (url.protocol !== "https:" && url.protocol !== "http:") {
    throw new Error("The link must start with https://");
  }
  const segs = url.pathname.split("/").filter(Boolean);
  let auth;
  if (segs[0] === "share" && segs[1]) auth = ["key", segs[1]];
  else if (segs[0] === "s" && segs[1]) auth = ["slug", segs[1]];
  else if (segs[0] === "albums" && segs[1]) return { server: url.origin, authParam: null, authValue: null, albumId: segs[1] };
  else throw new Error("Expected a link like https://your-server/share/XXXX");
  return { server: url.origin, authParam: auth[0], authValue: auth[1] };
}

/** Immich's own port (what a LAN address answers on without a reverse proxy). */
export const IMMICH_PORT = 2283;

/** Home-network hosts: IPs, localhost, *.local, *.lan, single words. */
function isLocalHost(host) {
  const h = host.toLowerCase();
  return /^\d+\.\d+\.\d+\.\d+$/.test(h) || h.startsWith("[") || !h.includes(".") ||
    h.endsWith(".local") || h.endsWith(".lan") || h.endsWith(".home.arpa");
}

function serverUrl(input) {
  const raw = String(input || "").trim();
  let url;
  try {
    if (raw.includes("://")) url = new URL(raw);
    else {
      url = new URL(`http://${raw}`);
      if (!isLocalHost(url.hostname)) url = new URL(`https://${raw}`);
    }
  } catch {
    throw new Error("Not a valid address.");
  }
  if (url.protocol !== "https:" && url.protocol !== "http:") {
    throw new Error("The address must start with https:// or http://");
  }
  return url;
}

/**
 * Normalise a server address like "https://192.168.1.123:2283" to its origin.
 * Anything after the address is ignored. With no scheme, home-network
 * addresses (like a bare IP) get http://, anything else https://.
 */
export function parseServer(input) {
  return serverUrl(input).origin;
}

/**
 * Addresses worth trying for a typed server address: as given, plus
 * Immich's port 2283 when no port was typed (so a bare LAN IP just works).
 */
export function serverCandidates(input) {
  const url = serverUrl(input);
  const out = [url.origin];
  if (!url.port) out.push(`${url.protocol}//${url.hostname}:${IMMICH_PORT}`);
  return out;
}

/** The same album link on another server (only the address changes). */
export function withServer(link, server) {
  return { ...link, server: server.replace(/\/+$/, "") };
}

/** Album links to use: all of them, or just the chosen one. */
export function activeAlbumUrls(s) {
  const all = (s.albums || []).map((a) => String(a.url || "").trim()).filter(Boolean);
  if (s.albumMode !== "one") return all;
  const chosen = all.find((u) => u === String(s.selectedAlbum || "").trim()) || all[0];
  return chosen ? [chosen] : [];
}

/** One AssetResponseDto → {id, isImage, ratio, mime} */
export function assetFromDto(v) {
  if (!v || typeof v.id !== "string" || v.isTrashed === true) return null;
  const isImage = typeof v.type === "string" ? v.type.toUpperCase() === "IMAGE" : v.isImage !== false;
  const exif = v.exifInfo || {};
  const w = v.width ?? exif.exifImageWidth;
  const h = v.height ?? exif.exifImageHeight;
  const rotated = ["5", "6", "7", "8"].includes(String(exif.orientation ?? ""));
  const ratio = w > 0 && h > 0 ? (rotated ? h / w : w / h) : null;
  return { id: v.id, isImage, ratio, mime: v.originalMimeType ?? null };
}

/** Array of DTOs, or the columnar time-bucket shape {id:[], isImage:[], ratio:[]} */
export function parseAssetList(v) {
  if (Array.isArray(v)) return v.map(assetFromDto).filter(Boolean);
  if (!v || !Array.isArray(v.id)) return [];
  const out = [];
  v.id.forEach((id, i) => {
    if (typeof id !== "string" || v.isTrashed?.[i] === true) return;
    const r = v.ratio?.[i];
    out.push({ id, isImage: v.isImage?.[i] !== false, ratio: r > 0 ? r : null, mime: null });
  });
  return out;
}

export class UnauthorizedError extends Error {
  constructor(message = "The share link was rejected (expired, revoked, or password-protected).") {
    super(message);
  }
}

export class ImmichClient {
  constructor(link, fetchImpl = globalThis.fetch.bind(globalThis)) {
    this.link = link;
    this.fetch = fetchImpl;
  }

  url(path, query = {}) {
    const u = new URL(this.link.server + path);
    if (this.link.authParam) u.searchParams.set(this.link.authParam, this.link.authValue);
    for (const [k, v] of Object.entries(query)) u.searchParams.set(k, v);
    return u.toString();
  }

  async get(path, query) {
    const headers = this.link.apiKey ? { "x-api-key": this.link.apiKey } : {};
    const res = await this.fetch(this.url(path, query), { credentials: "omit", headers });
    if ((res.status === 401 || res.status === 403) && this.link.albumId) {
      throw new UnauthorizedError("The Immich sign-in for this album no longer works. Sign in again.");
    }
    if (res.status === 401 || res.status === 403) throw new UnauthorizedError();
    if (!res.ok) {
      const err = new Error(`Server returned HTTP ${res.status} for ${path}`);
      err.status = res.status;
      throw err;
    }
    return res;
  }

  async json(path, query) {
    return (await this.get(path, query)).json();
  }

  /** The shared album's name, if the link is for an album. */
  async albumName() {
    if (this.link.albumId) return (await this.json(`/api/albums/${this.link.albumId}`, { withoutAssets: "true" }))?.albumName ?? null;
    const me = await this.json("/api/shared-links/me");
    const name = me?.album?.albumName;
    return typeof name === "string" && name.trim() ? name : null;
  }

  /** Same fallback chain as the Rust client. */
  async listAssets() {
    if (this.link.albumId) return this.albumAssets(this.link.albumId);
    const me = await this.json("/api/shared-links/me");
    const direct = parseAssetList(me.assets);
    if (direct.length) return direct;
    if (!me.album) throw new Error("The share link has no album.");
    const embedded = parseAssetList(me.album.assets);
    if (embedded.length) return embedded;
    return this.albumAssets(me.album.id);
  }

  /** From /api/albums/{id}, or (newer servers leave assets out) the timeline. */
  async albumAssets(albumId) {
    try {
      const full = await this.json(`/api/albums/${albumId}`);
      const list = parseAssetList(full.assets);
      if (list.length) return list;
    } catch (e) {
      if (e instanceof UnauthorizedError) throw e;
    }

    const extra = { albumId };
    let buckets;
    try {
      buckets = await this.json("/api/timeline/buckets", extra);
    } catch (e) {
      if (e.status !== 400) throw e;
      extra.size = "MONTH";
      buckets = await this.json("/api/timeline/buckets", extra);
    }
    const seen = new Set();
    const out = [];
    for (const b of buckets || []) {
      if (!b?.timeBucket) continue;
      const page = await this.json("/api/timeline/bucket", { ...extra, timeBucket: b.timeBucket });
      for (const a of parseAssetList(page)) {
        if (!seen.has(a.id)) {
          seen.add(a.id);
          out.push(a);
        }
      }
    }
    if (!out.length) throw new Error("The shared album has no photos.");
    return out;
  }

  /** Returns {bytes: ArrayBuffer, type: string}. */
  async download(asset, preferOriginal) {
    const safe = (t) => /^image\/(jpeg|jpg|png)\b/.test(t || "");
    if (preferOriginal && asset.isImage && (asset.mime == null || safe(asset.mime))) {
      try {
        const res = await this.get(`/api/assets/${asset.id}/original`);
        const type = res.headers.get("content-type") || "";
        if (safe(type)) return { bytes: await res.arrayBuffer(), type };
      } catch {
        // downloads disabled on the link, etc. → use the preview
      }
    }
    const res = await this.get(`/api/assets/${asset.id}/thumbnail`, { size: "preview" });
    return { bytes: await res.arrayBuffer(), type: res.headers.get("content-type") || "image/jpeg" };
  }
}

/**
 * Servers (or links) to try, in order: main, then the backup addresses (if
 * set and different), except that whichever worked last time goes first.
 * With `backupOnly` (and a backup set), only the backup addresses are used.
 */
export function linkOrder(main, backups, lastGood, backupOnly = false) {
  const bs = [].concat(backups || []).map((b) => String(b || "").trim()).filter(Boolean);
  const urls = backupOnly && bs.length ? [] : [String(main || "").trim()];
  for (const b of bs) if (!urls.includes(b)) urls.push(b);
  const i = lastGood ? urls.indexOf(lastGood) : -1;
  if (i > 0) [urls[0], urls[i]] = [urls[i], urls[0]];
  return urls;
}

/**
 * Run `fn(client)` against each server until one succeeds. Calls
 * `onSuccess(server)` with the one that worked; if all fail, throws one
 * error naming each address's problem.
 */
export async function tryLinks(urls, main, fn, onSuccess = () => {}, makeClient = (u) => new ImmichClient(parseShareLink(u))) {
  const errors = [];
  for (const url of urls) {
    try {
      const result = await fn(makeClient(url));
      await onSuccess(url);
      return result;
    } catch (e) {
      errors.push([url, String(e.message || e)]);
    }
  }
  if (errors.length === 1) throw new Error(errors[0][1]);
  throw new Error(errors.map(([u, m]) => `${u === main ? "Main address" : "Backup address"}: ${m}`).join(" · "));
}

export function matchesOrientation(a, orientation) {
  if (orientation === "any" || a.ratio == null) return true;
  return orientation === "landscape" ? a.ratio >= 1 : a.ratio <= 1;
}

const MAX_HISTORY = 200;

/**
 * Pick a random asset, avoiding the most recent half of the pool.
 * `history` is an array of ids (oldest first) and is updated in place.
 */
export function pick(assets, orientation, history, random = Math.random) {
  const tiers = [
    (a) => a.isImage && matchesOrientation(a, orientation),
    (a) => a.isImage,
    () => true,
  ];
  let candidates = [];
  for (const t of tiers) {
    candidates = assets.filter(t);
    if (candidates.length) break;
  }
  if (!candidates.length) return null;

  const window = Math.min(Math.floor(candidates.length / 2), MAX_HISTORY);
  const blocked = new Set(window ? history.slice(-window) : []);
  const fresh = candidates.filter((a) => !blocked.has(a.id));
  const pool = fresh.length ? fresh : candidates;
  const chosen = pool[Math.floor(random() * pool.length)];

  const idx = history.indexOf(chosen.id);
  if (idx !== -1) history.splice(idx, 1);
  history.push(chosen.id);
  while (history.length > MAX_HISTORY) history.shift();
  return chosen;
}

// ---- Signed-in accounts (albums picked from a list) ----

/** What the extension's API key may do: read albums and download photos. */
export const KEY_PERMISSIONS = ["album.read", "asset.read", "asset.view", "asset.download", "timeline.read"];

async function accountJson(res, what) {
  if (res.status === 401 || res.status === 403) {
    const e = new UnauthorizedError(`${what}: not signed in`);
    e.status = res.status;
    throw e;
  }
  if (!res.ok) throw new Error(`${what}: server returned HTTP ${res.status}`);
  return res.json();
}

/**
 * Who's signed in to Immich in this browser (the web app's own sign-in
 * cookie), or null if nobody is.
 */
export async function browserUser(server, fetchImpl = globalThis.fetch.bind(globalThis)) {
  const res = await fetchImpl(`${server}/api/users/me`, { credentials: "include" });
  if (res.status === 401 || res.status === 403) return null;
  return accountJson(res, "Checking the sign-in");
}

/** Make a read-only API key with the browser's Immich sign-in. */
export async function createApiKey(server, name, fetchImpl = globalThis.fetch.bind(globalThis)) {
  const res = await fetchImpl(`${server}/api/api-keys`, {
    method: "POST",
    credentials: "include",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ name, permissions: KEY_PERMISSIONS }),
  });
  const body = await accountJson(res, "Making the extension's key");
  if (!body?.secret) throw new Error("The server didn't make a key.");
  return body.secret;
}

/**
 * Every album the account (`userId`, if known) owns or that's shared with it,
 * sorted by name: [{id, name, photoCount, owner}] (owner set for others' albums).
 */
export async function listAccountAlbums(server, apiKey, userId, fetchImpl = globalThis.fetch.bind(globalThis)) {
  const out = [];
  // Older servers list shared-with-me albums only with shared=true.
  for (const q of ["", "?shared=true"]) {
    const res = await fetchImpl(`${server}/api/albums${q}`, { credentials: "omit", headers: { "x-api-key": apiKey } });
    const list = await accountJson(res, "Listing albums");
    for (const a of list || []) {
      if (!a?.id || out.some((x) => x.id === a.id)) continue;
      out.push({
        id: a.id,
        name: a.albumName || "Untitled",
        photoCount: a.assetCount ?? 0,
        owner: userId && a.ownerId && a.ownerId !== userId ? a.owner?.name ?? "" : null,
      });
    }
  }
  return out.sort((a, b) => a.name.toLowerCase().localeCompare(b.name.toLowerCase()));
}

export const accountAlbumUrl = (server, id) => `${server.replace(/\/+$/, "")}/albums/${id}`;
