// Run: node --test chromeos-extension/test/
import assert from "node:assert/strict";
import { test } from "node:test";
import { ImmichClient, UnauthorizedError, accountAlbumUrl, listAccountAlbums, activeAlbumUrls, linkOrder, parseServer, parseShareLink, pick, serverCandidates, tryLinks, withServer } from "../immich.js";

/** Fake fetch routing on pathname (+ optional query predicate). */
function fakeFetch(routes) {
  return async (url) => {
    const u = new URL(url);
    assert.equal(u.searchParams.get("key"), "k1", "share key must be sent");
    for (const [p, when, status, body, type = "application/json"] of routes) {
      if (u.pathname === p && when(u.searchParams)) {
        const payload = typeof body === "string" ? body : JSON.stringify(body);
        return new Response(payload, { status, headers: { "content-type": type } });
      }
    }
    return new Response("not found", { status: 404 });
  };
}
const any = () => true;
const link = parseShareLink("https://photos.example.com/share/k1");
const me = { album: { id: "al", assets: [] }, assets: [] };

test("parses share links", () => {
  assert.deepEqual(parseShareLink(" https://p.example.com:8443/s/fam/photos/1 "), {
    server: "https://p.example.com:8443",
    authParam: "slug",
    authValue: "fam",
  });
  assert.deepEqual(parseShareLink("https://p.example.com/albums/1"), {
    server: "https://p.example.com", authParam: null, authValue: null, albumId: "1",
  });
  assert.throws(() => parseShareLink("https://p.example.com/photos/1"));
});

test("lists via album endpoint", async () => {
  const c = new ImmichClient(link, fakeFetch([
    ["/api/shared-links/me", any, 200, me],
    ["/api/albums/al", any, 200, { assets: [
      { id: "a", type: "IMAGE", exifInfo: { exifImageWidth: 3000, exifImageHeight: 4000 } },
      { id: "v", type: "VIDEO" },
    ] }],
  ]));
  const list = await c.listAssets();
  assert.deepEqual(list.map((a) => [a.id, a.isImage]), [["a", true], ["v", false]]);
  assert.equal(list[0].ratio, 0.75);
});

test("falls back to columnar timeline, retrying with size=MONTH", async () => {
  const c = new ImmichClient(link, fakeFetch([
    ["/api/shared-links/me", any, 200, me],
    ["/api/albums/al", any, 200, { id: "al" }],
    ["/api/timeline/buckets", (q) => q.get("size") === "MONTH", 200, [{ timeBucket: "2025-01-01" }]],
    ["/api/timeline/buckets", any, 400, {}],
    ["/api/timeline/bucket", (q) => q.get("size") === "MONTH", 200, { id: ["t1", "t2"], isImage: [true, false], ratio: [1.5, 1] }],
  ]));
  assert.deepEqual((await c.listAssets()).map((a) => a.id), ["t1", "t2"]);
});

test("revoked link → UnauthorizedError", async () => {
  const c = new ImmichClient(link, fakeFetch([["/api/shared-links/me", any, 401, {}]]));
  await assert.rejects(c.listAssets(), UnauthorizedError);
});

test("download falls back to preview when original is forbidden", async () => {
  const c = new ImmichClient(link, fakeFetch([
    ["/api/assets/x/original", any, 403, ""],
    ["/api/assets/x/thumbnail", (q) => q.get("size") === "preview", 200, "PREV", "image/jpeg"],
  ]));
  const img = await c.download({ id: "x", isImage: true, mime: "image/jpeg" }, true);
  assert.equal(Buffer.from(img.bytes).toString(), "PREV");
});

test("pick avoids recent repeats and honors orientation", () => {
  const assets = Array.from({ length: 10 }, (_, i) => ({ id: String(i), isImage: true, ratio: 1.5 }));
  assets.push({ id: "tall", isImage: true, ratio: 0.5 });
  const history = [];
  const seq = Array.from({ length: 300 }, () => pick(assets, "landscape", history).id);
  assert.ok(!seq.includes("tall"));
  for (let i = 0; i + 6 <= seq.length; i++) {
    assert.equal(new Set(seq.slice(i, i + 6)).size, 6);
  }
  assert.equal(pick([], "any", []), null);
});

test("linkOrder: main first, backup second, last working link first", () => {
  const m = "https://public.example.com/share/k1";
  const b = "http://100.64.0.5:2283/share/k1";
  assert.deepEqual(linkOrder(m, ""), [m]);
  assert.deepEqual(linkOrder(m, b), [m, b]);
  assert.deepEqual(linkOrder(m, b, b), [b, m]);
  assert.deepEqual(linkOrder(m, m), [m]);
  assert.deepEqual(linkOrder(m, ["http://h", "http://h:2283"], null, true), ["http://h", "http://h:2283"], "backup only");
  assert.deepEqual(linkOrder(m, [], null, true), [m], "backup only, none set");
});

test("tryLinks falls back to the backup when the main link can't be reached", async () => {
  const m = "https://public.example.com/share/k1";
  const b = "http://100.64.0.5:2283/share/k1";
  // Main server unreachable (fetch rejects, like a DNS/connection failure); backup works.
  const fetchFor = (url) =>
    url.startsWith("https://public") ? Promise.reject(new TypeError("Failed to fetch")) : fakeFetch([["/api/shared-links/me", any, 200, { assets: [{ id: "x", type: "IMAGE" }] }]])(url);
  let used = null;
  const assets = await tryLinks([m, b], m, (c) => c.listAssets(), (u) => { used = u; },
    (u) => new ImmichClient(parseShareLink(u), fetchFor));
  assert.equal(used, b);
  assert.deepEqual(assets.map((a) => a.id), ["x"]);
});

test("tryLinks names both links when neither works", async () => {
  const m = "https://a.example.com/share/k1";
  const b = "https://b.example.com/share/k1";
  const down = () => Promise.reject(new TypeError("Failed to fetch"));
  await assert.rejects(
    tryLinks([m, b], m, (c) => c.listAssets(), undefined, (u) => new ImmichClient(parseShareLink(u), down)),
    /Main address: Failed to fetch · Backup address: Failed to fetch/,
  );
});

test("parseServer keeps just the address", () => {
  assert.equal(parseServer("https://192.168.1.123:2283"), "https://192.168.1.123:2283");
  assert.equal(parseServer(" http://100.64.0.5:2283/s/album "), "http://100.64.0.5:2283");
  assert.equal(parseServer("192.168.1.123:2283"), "http://192.168.1.123:2283");
  assert.equal(parseServer("192.168.1.135"), "http://192.168.1.135");
  assert.equal(parseServer("photos.example.com"), "https://photos.example.com");
  assert.deepEqual(serverCandidates("192.168.1.135"), ["http://192.168.1.135", "http://192.168.1.135:2283"]);
  assert.deepEqual(serverCandidates("http://192.168.1.135:2283"), ["http://192.168.1.135:2283"]);
  assert.throws(() => parseServer("ftp://x"));
});

test("withServer swaps only the server, keeping /s/<slug>", () => {
  const l = withServer(parseShareLink("https://immich.theacetwo.net/s/thealbumiwannashare"), "https://192.168.1.123:2283");
  assert.deepEqual(l, { server: "https://192.168.1.123:2283", authParam: "slug", authValue: "thealbumiwannashare" });
});

test("activeAlbumUrls follows the album mode", () => {
  const albums = [{ url: "https://x/s/a" }, { url: "https://x/s/b" }];
  assert.deepEqual(activeAlbumUrls({ albums, albumMode: "all" }), ["https://x/s/a", "https://x/s/b"]);
  assert.deepEqual(activeAlbumUrls({ albums, albumMode: "one", selectedAlbum: "https://x/s/b" }), ["https://x/s/b"]);
  assert.deepEqual(activeAlbumUrls({ albums, albumMode: "one", selectedAlbum: "gone" }), ["https://x/s/a"]);
  assert.deepEqual(activeAlbumUrls({ albums: [] }), []);
});

test("account albums use the API key and list own + shared once", async () => {
  const seen = [];
  const fetchImpl = async (url, opts) => {
    const u = new URL(url);
    seen.push([u.pathname + u.search, opts.headers["x-api-key"]]);
    if (u.pathname === "/api/albums/a1") {
      return Response.json({ id: "a1", albumName: "Trips", assets: [{ id: "p", type: "IMAGE", originalMimeType: "image/jpeg" }] });
    }
    const own = { id: "a1", albumName: "Trips", assetCount: 5, ownerId: "u1" };
    const theirs = { id: "a2", albumName: "family", assetCount: 9, ownerId: "u2", owner: { name: "Mom" } };
    return Response.json(u.search ? [own, theirs] : [own]);
  };
  const link = { ...parseShareLink(accountAlbumUrl("https://p.example.com/", "a1")), apiKey: "K" };
  const c = new ImmichClient(link, fetchImpl);
  assert.equal((await c.listAssets()).length, 1);
  assert.equal(await c.albumName(), "Trips");
  const albums = await listAccountAlbums("https://p.example.com", "K", "u1", fetchImpl);
  assert.deepEqual(albums.map((a) => [a.name, a.owner]), [["family", "Mom"], ["Trips", null]]);
  assert.ok(seen.every(([, key]) => key === "K"), "API key sent on every call");
});

test("a removed key asks to sign in again", async () => {
  const link = { ...parseShareLink("https://p.example.com/albums/a1"), apiKey: "old" };
  const c = new ImmichClient(link, async () => new Response("", { status: 401 }));
  await assert.rejects(c.listAssets(), /Sign in again/);
});
