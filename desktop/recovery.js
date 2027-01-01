// A last-mile write-ahead copy for renderer changes made while the local HTTP service is unavailable.
const fs = require("node:fs");
const path = require("node:path");
const allowed = (key) => key.startsWith("freehand.") || ["folded", "next", "noside"].includes(key);
const object = (value) => value && typeof value === "object" && !Array.isArray(value);
const cache = new Map();
function deepEqual(a, b) {
  if (a === b) return true;
  if (!a || !b || typeof a !== "object" || typeof b !== "object") return false;
  if (Array.isArray(a) !== Array.isArray(b)) return false;
  if (Array.isArray(a)) {
    if (a.length !== b.length) return false;
    for (let i = 0; i < a.length; i++) if (!deepEqual(a[i], b[i])) return false;
    return true;
  }
  const ak = Object.keys(a), bk = Object.keys(b);
  if (ak.length !== bk.length) return false;
  for (const k of ak) if (!Object.prototype.hasOwnProperty.call(b, k) || !deepEqual(a[k], b[k])) return false;
  return true;
}
function read(file) {
  let mtime = null;
  try { mtime = fs.statSync(file).mtimeMs; } catch { cache.delete(file); return {}; }
  const hit = cache.get(file);
  if (hit && hit.mtime === mtime) return structuredClone(hit.data);
  try {
    const data = JSON.parse(fs.readFileSync(file, "utf8"));
    const out = object(data) ? data : {};
    cache.set(file, { mtime, data: structuredClone(out) });
    return out;
  } catch { cache.delete(file); return {}; }
}
function write(file, data) {
  const encoded = JSON.stringify(data);
  if (Buffer.byteLength(encoded) > 96_000_000) throw new Error("Draft recovery storage exceeds 96 MB");
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file + ".tmp", encoded, { mode: 0o600 });
  fs.renameSync(file + ".tmp", file);
  try { cache.set(file, { mtime: fs.statSync(file).mtimeMs, data: structuredClone(data) }); } catch { cache.delete(file); }
}
function save(file, changes) {
  const data = read(file);
  for (const [key, value] of Object.entries(changes)) {
    if (!allowed(key) || key.length > 200) throw new Error("Invalid UI preference key");
    data[key] = object(value) ? { ...(object(data[key]) ? data[key] : {}), ...value } : value;
  }
  write(file, data);
}
function ack(file, changes) {
  const data = read(file);
  let changed = false;
  for (const [key, value] of Object.entries(changes)) {
    if (object(value) && object(data[key])) {
      for (const [part, entry] of Object.entries(value)) {
        if (deepEqual(data[key][part], entry)) { delete data[key][part]; changed = true; }
      }
      if (!Object.keys(data[key]).length) { delete data[key]; changed = true; }
    } else if (deepEqual(data[key], value)) { delete data[key]; changed = true; }
  }
  if (changed) write(file, data);
}
// Older versions wrote preview URLs alongside the image bytes. Keep the original patch for ack().
function forService(changes) {
  const images = changes["freehand.draftImages"];
  if (!object(images)) return changes;
  const drafts = { ...images };
  for (const [key, list] of Object.entries(images)) {
    if (!Array.isArray(list)) continue;                 // null deletes a draft
    drafts[key] = list.map(image => {
      if (!image?.data || !image.url) return image;
      const { url, ...stored } = image;
      return stored;
    });
  }
  return { ...changes, "freehand.draftImages": drafts };
}
// One draft at a time, text before attachments: text is small, and the service has a limit for all of them together.
function parts(changes) {
  const list = [];
  for (const [key, value] of Object.entries(changes)) {
    if (object(value)) for (const [name, entry] of Object.entries(value)) list.push({ [key]: { [name]: entry } });
    else list.push({ [key]: value });
  }
  const attachments = (part) => /^freehand\.draft(Images|Files)$/.test(Object.keys(part)[0]);
  return [...list.filter(part => !attachments(part)), ...list.filter(attachments)];
}
function preserve(file, changes) {
  const backup = path.join(path.dirname(file), `draft-recovery-${Date.now()}.json`);
  fs.writeFileSync(backup, JSON.stringify(changes), { flag: "wx", mode: 0o600 });
  return backup;
}
const SERVICE_MAX = 64_000_000;                       // BODY_LIMIT in src/web/http.rs
const fits = (body) => Buffer.byteLength(JSON.stringify(body)) <= SERVICE_MAX;
module.exports = { read, save, ack, forService, parts, preserve, fits, SERVICE_MAX };
