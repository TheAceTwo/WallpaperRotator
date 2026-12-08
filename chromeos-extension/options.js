import { accountAlbumUrl, activeAlbumUrls, listAccountAlbums, parseServer, parseShareLink, serverCandidates } from "./immich.js";
import { DEFAULTS, getSettings } from "./settings.js";

const $ = (id) => document.getElementById(id);

function msg(el, text, kind = "") {
  el.textContent = text;
  el.className = `${el.id === "status" ? "status" : "hint"} ${kind}`;
}

async function showStatus() {
  const { status } = await chrome.storage.local.get("status");
  if (!status) return;
  if (status.lastError) return msg($("status"), `Problem: ${status.lastError}`, "err");
  const parts = [];
  if (status.lastChanged) parts.push(`Last changed ${new Date(status.lastChanged).toLocaleTimeString()}`);
  if (status.photoCount != null) parts.push(`${status.photoCount} photos in album`);
  msg($("status"), parts.join(" · "));
}

/**
 * Ask for access to the user's server. Must be called synchronously inside a
 * click handler (before any await) so Chrome treats it as a user gesture.
 */
function requestHostAccess(albumUrls, backupDomain) {
  const servers = albumUrls.filter(Boolean).map((u) => parseShareLink(u).server);
  if (backupDomain) servers.push(...serverCandidates(backupDomain));
  const origins = [...new Set(servers)].map((s) => `${s}/*`);
  return chrome.permissions.request({ origins }).then((granted) => {
    if (!granted) throw new Error("Chrome needs permission to reach your photo server.");
  });
}

function send(message) {
  return chrome.runtime.sendMessage(message).then((r) => {
    if (!r?.ok) throw new Error(r?.error || "Unknown error");
    return r;
  });
}

async function init() {
  $("notChromeOS").hidden = !!chrome.wallpaper;
  $("osSettings").hidden = !chrome.wallpaper;
  const s = await getSettings();
  saved = s;
  albums = s.albums.map((a) => ({ ...a }));
  $("backupDomain").value = s.backupDomain;
  $("useBackupDomain").checked = s.useBackupDomain;
  $("alwaysUseBackup").checked = !!s.alwaysUseBackup;
  renderAlbums(s.albumMode, s.selectedAlbum);
  ({ account = null } = await chrome.storage.local.get("account"));
  showAccount();
  if (!account) showSignInProgress();
  showBackupRow();
  const interval = $("interval");
  if (![...interval.options].some((o) => Number(o.value) === s.intervalMinutes)) {
    interval.add(new Option(`${s.intervalMinutes} minutes`, s.intervalMinutes));
  }
  interval.value = String(s.intervalMinutes);
  $("orientation").value = s.orientation;
  $("preferOriginal").checked = s.preferOriginal;
  $("paused").checked = s.paused;
  $("changeOnStartup").checked = s.changeOnStartup;
  $("changeOnUnlock").checked = s.changeOnUnlock;
  $("dim").value = String(s.dimPercent);
  $("blur").value = String(s.blurLevel);
  showDimValue();
  await showStatus();
  chrome.storage.onChanged.addListener((c, area) => area === "local" && c.status && showStatus());
}

// ---- Albums ----
let albums = [];
const albumTitle = (a) => a.name?.trim() || a.url;
const currentMode = () => document.querySelector('input[name="albumMode"]:checked')?.value ?? "all";

function renderAlbums(mode, selected) {
  const list = $("albumList");
  list.replaceChildren();
  albums.forEach((a, i) => {
    const li = document.createElement("li");
    const text = document.createElement("div");
    text.className = "album-text";
    const name = document.createElement("div");
    name.className = "album-name";
    name.textContent = albumTitle(a);
    text.append(name);
    if (a.name?.trim()) {
      const url = document.createElement("div");
      url.className = "album-url";
      url.textContent = /^https?:\/\/[^/]+\/albums\//.test(a.url) ? "From your Immich account" : a.url;
      text.append(url);
    }
    const remove = document.createElement("button");
    remove.type = "button";
    remove.className = "icon-button";
    remove.title = "Remove album";
    remove.setAttribute("aria-label", `Remove ${albumTitle(a)}`);
    remove.textContent = "\u2715";
    remove.addEventListener("click", () => {
      albums.splice(i, 1);
      renderAlbums(currentMode(), $("selectedAlbum").value);
      msg($("testResult"), "Album removed.");
      saveNow();
    });
    li.append(text, remove);
    list.append(li);
  });
  const picker = $("selectedAlbum");
  picker.replaceChildren(...albums.map((a) => new Option(albumTitle(a), a.url)));
  if (albums.some((a) => a.url === selected)) picker.value = selected;
  const radio = document.querySelector(`input[name="albumMode"][value="${mode === "one" ? "one" : "all"}"]`);
  if (radio) radio.checked = true;
  $("albumModeRow").hidden = albums.length < 2;
  picker.disabled = currentMode() !== "one";
}
document.querySelectorAll('input[name="albumMode"]').forEach((r) =>
  r.addEventListener("change", () => ($("selectedAlbum").disabled = currentMode() !== "one")),
);

const backupIfOn = () => ($("useBackupDomain").checked ? $("backupDomain").value.trim() : "");

$("addAlbum").addEventListener("click", () => {
  const url = $("newAlbumUrl").value.trim();
  if (!url) return;
  if (albums.some((a) => a.url === url)) return msg($("testResult"), "That album is already in the list.", "err");
  let access;
  try {
    access = requestHostAccess([url], backupIfOn()); // must start before any await
  } catch (e) {
    return msg($("testResult"), e.message, "err");
  }
  msg($("testResult"), "Checking…");
  access
    .then(() => send({ type: "inspect", url, backupDomain: backupIfOn() }))
    .then((r) => {
      albums.push({ name: r.name ?? "", url });
      $("newAlbumUrl").value = "";
      renderAlbums(currentMode(), $("selectedAlbum").value);
      msg($("testResult"), `Added${r.name ? ` “${r.name}”` : ""}: ${r.count} photos.`, "ok");
      saveNow();
    })
    .catch((e) => msg($("testResult"), e.message, "err"));
});
$("newAlbumUrl").addEventListener("keydown", (e) => {
  if (e.key === "Enter") $("addAlbum").click();
});

function showBackupRow() {
  $("backupLinkRow").hidden = !$("useBackupDomain").checked;
  $("alwaysBackupRow").hidden = !$("useBackupDomain").checked;
}
$("useBackupDomain").addEventListener("change", showBackupRow);

$("testBackup").addEventListener("click", () => {
  if (!albums.length) return msg($("testBackupResult"), "Add an album first.", "err");
  const domain = $("backupDomain").value.trim();
  let access;
  try {
    access = requestHostAccess([], domain);
  } catch (e) {
    return msg($("testBackupResult"), e.message, "err");
  }
  msg($("testBackupResult"), "Checking…");
  access
    .then(() => send({ type: "testBackup", domain, url: albums[0].url }))
    .then((r) => {
      // Keep the address that actually worked (e.g. with Immich's port 2283).
      $("backupDomain").value = r.server;
      msg($("testBackupResult"), `Connected through ${r.server}: ${r.count} photos in “${albumTitle(albums[0])}”. Saved.`, "ok");
      saveNow();
    })
    .catch((e) => msg($("testBackupResult"), e.message, "err"));
});

// ---- Signing in to Immich and picking albums from the account ----
// The sign-in happens in a normal tab (so Google sign-in works); the
// extension then uses that sign-in once to make itself a read-only API key.
let account = null;
const isAccountAlbum = (url) => /^https?:\/\/[^/]+\/albums\//.test(url);
const signInMsg = (text, kind = "") => {
  msg($("signInResult"), text, kind);
  $("signInResult").hidden = !text;
};

function showAccount() {
  $("signedOut").hidden = !!account;
  $("signedIn").hidden = !account;
  if (account) {
    $("accountEmail").textContent = account.email || account.server;
  } else {
    $("albumChoices").hidden = true;
    const first = albums.find((a) => !isAccountAlbum(a.url));
    if (first && !$("signInServer").value) $("signInServer").value = new URL(first.url).origin;
  }
}

/** The typed server, with Chrome's permission to reach it (asked in the click). */
function serverWithAccess() {
  const server = parseServer($("signInServer").value);
  const access = chrome.permissions.request({ origins: [`${server}/*`] }).then((ok) => {
    if (!ok) throw new Error("Chrome needs permission to reach your photo server.");
  });
  return [server, access];
}

async function finishSignIn(server, apiKey, user) {
  account = { server, apiKey, email: user?.email ?? "", userId: user?.id ?? "" };
  await chrome.storage.local.set({ account });
  showAccount();
  signInMsg("");
  await loadChoices();
}

$("signIn").addEventListener("click", () => {
  let server, access;
  try {
    [server, access] = serverWithAccess(); // must start before any await
  } catch (e) {
    return signInMsg(e.message, "err");
  }
  // The background worker does the rest (see background.js signIn), so it
  // still finishes if this page is closed or left meanwhile.
  access
    .then(() => chrome.storage.local.remove("signIn"))
    .then(() => send({ type: "signIn", server }))
    .catch((e) => signInMsg(`Sign-in didn't work: ${e.message}`, "err"));
});

// Sign-in progress and the result arrive through storage.
async function showSignInProgress() {
  const { signIn } = await chrome.storage.local.get("signIn");
  if (signIn) signInMsg(signIn.text, signIn.kind);
}
chrome.storage.onChanged.addListener(async (c, area) => {
  if (area !== "local") return;
  if (c.signIn) {
    if (c.signIn.newValue) signInMsg(c.signIn.newValue.text, c.signIn.newValue.kind);
    $("signIn").disabled = !!c.signIn.newValue && c.signIn.newValue.kind !== "err";
  }
  if (c.account?.newValue && c.account.newValue.apiKey !== account?.apiKey) {
    account = c.account.newValue;
    $("signIn").disabled = false;
    showAccount();
    signInMsg("");
    await loadChoices();
  }
});

$("showKeyRow").addEventListener("click", () => ($("keyRow").hidden = !$("keyRow").hidden));
$("useKey").addEventListener("click", () => {
  let server, access;
  try {
    [server, access] = serverWithAccess();
  } catch (e) {
    return signInMsg(e.message, "err");
  }
  const key = $("apiKeyInput").value.trim();
  if (!key) return signInMsg("Paste an API key from Immich: Account settings → API keys.", "err");
  access
    .then(() => listAccountAlbums(server, key, ""))
    .then(() => finishSignIn(server, key, null))
    .then(() => ($("apiKeyInput").value = ""))
    .catch((e) => signInMsg(`That key didn't work: ${e.message}`, "err"));
});

async function loadChoices() {
  const list = $("albumChoices");
  list.hidden = false;
  list.replaceChildren(Object.assign(document.createElement("li"), { className: "muted", textContent: "Loading your albums…" }));
  let choices;
  try {
    choices = await listAccountAlbums(account.server, account.apiKey, account.userId);
  } catch (e) {
    list.hidden = true;
    return signInMsg(e.status ? "The extension's access to your Immich account was removed. Sign out and sign in again." : e.message, "err");
  }
  list.replaceChildren();
  if (!choices.length) list.append(Object.assign(document.createElement("li"), { className: "muted", textContent: "No albums in this account yet." }));
  for (const c of choices) {
    const url = accountAlbumUrl(account.server, c.id);
    const li = document.createElement("li");
    const label = document.createElement("label");
    label.className = "check";
    const box = document.createElement("input");
    box.type = "checkbox";
    box.checked = albums.some((a) => a.url === url);
    box.addEventListener("change", () => {
      if (box.checked) {
        if (!albums.some((a) => a.url === url)) albums.push({ name: c.name, url });
      } else {
        albums = albums.filter((a) => a.url !== url);
      }
      renderAlbums(currentMode(), $("selectedAlbum").value);
      saveNow();
    });
    const text = document.createElement("span");
    text.textContent = `${c.name} `;
    const detail = document.createElement("span");
    detail.className = "muted";
    detail.textContent = `${c.photoCount} items${c.owner != null ? ` · shared by ${c.owner || "someone"}` : ""}`;
    text.append(detail);
    label.append(box, text);
    li.append(label);
    list.append(li);
  }
}
$("chooseAlbums").addEventListener("click", () => {
  if ($("albumChoices").hidden) loadChoices();
  else $("albumChoices").hidden = true;
});

$("signOut").addEventListener("click", async () => {
  const server = account?.server;
  account = null;
  await chrome.storage.local.remove("account");
  albums = albums.filter((a) => !(isAccountAlbum(a.url) && new URL(a.url).origin === server));
  renderAlbums(currentMode(), $("selectedAlbum").value);
  saveNow();
  showAccount();
  signInMsg("Signed out. To remove the extension's access completely, delete its key in Immich: Account settings → API keys.");
});

// Settings save as soon as they change (no Save button).
let saved = null;
function readForm() {
  return {
    ...DEFAULTS,
    ...saved,
    albums: albums.map((a) => ({ ...a })),
    albumMode: currentMode(),
    selectedAlbum: $("selectedAlbum").value,
    useBackupDomain: $("useBackupDomain").checked,
    backupDomain: $("backupDomain").value.trim(),
    alwaysUseBackup: $("alwaysUseBackup").checked,
    intervalMinutes: Number($("interval").value),
    orientation: $("orientation").value,
    preferOriginal: $("preferOriginal").checked,
    paused: $("paused").checked,
    changeOnStartup: $("changeOnStartup").checked,
    changeOnUnlock: $("changeOnUnlock").checked,
    dimPercent: Number($("dim").value),
    blurLevel: Number($("blur").value),
  };
}

/** Only changes to which photos are shown bring a new photo right away. */
function needsNewPhoto(old, now) {
  return (
    JSON.stringify(activeAlbumUrls(old)) !== JSON.stringify(activeAlbumUrls(now)) ||
    old.orientation !== now.orientation ||
    (!(old.useBackupDomain && old.alwaysUseBackup) && now.useBackupDomain && now.alwaysUseBackup)
  );
}

let saving = Promise.resolve();
function saveNow() {
  saving = saving.then(async () => {
    const settings = readForm();
    const newPhoto = needsNewPhoto(saved ?? DEFAULTS, settings);
    try {
      await chrome.storage.sync.set(settings);
      saved = settings;
      if (newPhoto && settings.albums.length && !settings.paused && chrome.wallpaper) {
        msg($("status"), "Saved. Changing wallpaper…", "ok");
        await send({ type: "next" });
        await showStatus();
      } else {
        msg($("status"), "Saved.", "ok");
      }
    } catch (e) {
      msg($("status"), e.message, "err");
    }
  });
}
for (const id of ["useBackupDomain", "alwaysUseBackup", "selectedAlbum", "interval", "orientation", "preferOriginal", "paused", "changeOnStartup", "changeOnUnlock"]) {
  $(id).addEventListener("change", saveNow);
}
document.querySelectorAll('input[name="albumMode"]').forEach((r) => r.addEventListener("change", saveNow));
$("backupDomain").addEventListener("change", () => {
  // Chrome needs permission to reach a new address (asked right away, while
  // this still counts as something the user did).
  const domain = $("backupDomain").value.trim();
  if (domain && $("useBackupDomain").checked) {
    try {
      requestHostAccess([], domain).catch(() => {});
    } catch (e) {
      return msg($("testBackupResult"), e.message, "err");
    }
  }
  saveNow();
});

$("next").addEventListener("click", () => {
  msg($("status"), "Fetching a new photo…");
  send({ type: "next" }).catch((e) => msg($("status"), e.message, "err"));
});

function showDimValue() {
  const d = Number($("dim").value);
  const b = Number($("blur").value);
  $("dimValue").textContent = d === 0 ? "Off" : `${d}%`;
  $("blurValue").textContent = b === 0 ? "Off" : `${b}`;
}

async function applyEffects() {
  const dimPercent = Number($("dim").value);
  const blurLevel = Number($("blur").value);
  await chrome.storage.sync.set({ dimPercent, blurLevel });
  if (!chrome.wallpaper) return msg($("dimResult"), "Saved.", "ok");
  msg($("dimResult"), "Updating the wallpaper…");
  send({ type: "redim" })
    .then(() => msg($("dimResult"), "Wallpaper updated.", "ok"))
    .catch((e) => msg($("dimResult"), e.message, "err"));
}

for (const id of ["dim", "blur"]) {
  $(id).addEventListener("input", showDimValue);
  $(id).addEventListener("change", applyEffects);
}

$("openWallpaper").addEventListener("click", () => {
  chrome.tabs
    .create({ url: "chrome://personalization/wallpaper" })
    .catch(() => msg($("status"), "Open the ChromeOS launcher and search for “Wallpaper”.", "err"));
});

init();
