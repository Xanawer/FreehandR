// A last-mile write-ahead copy for renderer changes made while the local HTTP service is unavailable.
const crypto = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const MAX_BYTES = 96_000_000;
const WAL_THRESHOLD = 128_000;
const WAL_COMPACT_OPS = 256;
const WAL_COMPACT_BYTES = 512_000;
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
function statSig(p) {
  try {
    const s = fs.statSync(p);
    return `${s.ino}:${s.size}:${s.mtimeMs}`;
  } catch (err) {
    if (err && err.code === "ENOENT") return "";
    throw err;
  }
}
function applySave(prev, changes) {
  const data = { ...prev };
  for (const [key, value] of Object.entries(changes)) {
    data[key] = object(value) ? { ...(object(data[key]) ? data[key] : {}), ...value } : value;
  }
  return data;
}
function applyAck(prev, changes) {
  let data = null;
  for (const [key, value] of Object.entries(changes)) {
    if (object(value) && object(prev[key])) {
      let dict = null;
      for (const [part, entry] of Object.entries(value)) {
        const cur = dict ?? prev[key];
        if (deepEqual(cur[part], entry)) {
          if (!dict) dict = { ...prev[key] };
          delete dict[part];
        }
      }
      if (dict) {
        if (!data) data = { ...prev };
        if (Object.keys(dict).length) data[key] = dict; else delete data[key];
      }
    } else if (deepEqual(prev[key], value)) {
      if (!data) data = { ...prev };
      delete data[key];
    }
  }
  return data;
}
function readEntry(file) {
  const wal = file + ".log";
  const baseSig = statSig(file), walSig = statSig(wal);
  const hit = cache.get(file);
  if (hit && hit.baseSig === baseSig && hit.walSig === walSig) return hit;
  let data = {}, gen = "", baseBytes = 0, walOps = 0, walValidBytes = 0, walRawBytes = 0;
  if (baseSig) {
    let raw = null;
    try { raw = fs.readFileSync(file, "utf8"); }
    catch (err) { if (!err || err.code !== "ENOENT") throw err; }
    if (raw !== null) {
      baseBytes = Buffer.byteLength(raw);
      try {
        const parsed = JSON.parse(raw);
        if (object(parsed) && parsed.__recovery_v === 2 && typeof parsed.__gen === "string" && object(parsed.data)) {
          gen = parsed.__gen;
          data = parsed.data;
        } else if (object(parsed)) {
          // Legacy v1 base file with no generation tag; WAL records are never replayed against it.
          data = parsed;
        }
      } catch { data = {}; }
    }
  }
  if (walSig) {
    let buf = null;
    try { buf = fs.readFileSync(wal); }
    catch (err) { if (!err || err.code !== "ENOENT") throw err; }
    if (buf !== null) {
      walRawBytes = buf.length;
      if (gen) {
        // Replay only complete newline-terminated records tagged with the active base generation.
        let pos = 0;
        while (pos < buf.length) {
          const nl = buf.indexOf(0x0a, pos);
          if (nl < 0) break;
          const line = buf.subarray(pos, nl).toString("utf8");
          pos = nl + 1;
          if (!line) { walValidBytes = pos; continue; }
          let rec;
          try { rec = JSON.parse(line); } catch { break; }
          if (!rec || rec.g !== gen || !object(rec.c)) break;
          if (rec.op === "s") { data = applySave(data, rec.c); walOps++; walValidBytes = pos; }
          else if (rec.op === "a") {
            const next = applyAck(data, rec.c);
            if (next) data = next;
            walOps++;
            walValidBytes = pos;
          } else break;
        }
      }
    }
  }
  const entry = { baseSig, walSig, gen, data, baseBytes, walOps, walValidBytes, walRawBytes };
  if (baseSig || walSig) cache.set(file, entry);
  else cache.delete(file);
  return entry;
}
function read(file) {
  return structuredClone(readEntry(file).data);
}
function compact(file, data) {
  const wal = file + ".log";
  // A fresh generation inside the atomically-renamed base invalidates any leftover WAL if we crash before unlink.
  const gen = crypto.randomUUID();
  const encoded = JSON.stringify({ __recovery_v: 2, __gen: gen, data });
  const bytes = Buffer.byteLength(encoded);
  if (bytes > MAX_BYTES) throw new Error("Draft recovery storage exceeds 96 MB");
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file + ".tmp", encoded, { mode: 0o600 });
  fs.renameSync(file + ".tmp", file);
  try { fs.unlinkSync(wal); } catch { /* absent */ }
  cache.set(file, {
    baseSig: statSig(file),
    walSig: "",
    gen,
    data,
    baseBytes: bytes,
    walOps: 0,
    walValidBytes: 0,
    walRawBytes: 0,
  });
}
function appendWal(file, entry, op, changes, data) {
  if (!entry.gen) {
    compact(file, data);
    return;
  }
  const wal = file + ".log";
  const line = JSON.stringify({ g: entry.gen, op, c: changes }) + "\n";
  const lineBytes = Buffer.byteLength(line);
  if (entry.baseBytes + entry.walValidBytes + lineBytes > MAX_BYTES) {
    compact(file, data);
    return;
  }
  fs.mkdirSync(path.dirname(file), { recursive: true });
  // Repair any torn trailing record or stale-generation bytes before appending so the next save starts on a clean line.
  if (entry.walRawBytes > entry.walValidBytes) {
    fs.truncateSync(wal, entry.walValidBytes);
  }
  fs.appendFileSync(wal, line, { mode: 0o600 });
  const walOps = entry.walOps + 1;
  const walValidBytes = entry.walValidBytes + lineBytes;
  if (walOps >= WAL_COMPACT_OPS || walValidBytes >= WAL_COMPACT_BYTES || Object.keys(data).length === 0) {
    compact(file, data);
  } else {
    cache.set(file, {
      baseSig: entry.baseSig,
      walSig: statSig(wal),
      gen: entry.gen,
      data,
      baseBytes: entry.baseBytes,
      walOps,
      walValidBytes,
      walRawBytes: walValidBytes,
    });
  }
}
function save(file, changes) {
  for (const key of Object.keys(changes)) {
    if (!allowed(key) || key.length > 200) throw new Error("Invalid UI preference key");
  }
  const entry = readEntry(file);
  const data = applySave(entry.data, changes);
  if (entry.baseBytes >= WAL_THRESHOLD && entry.gen) appendWal(file, entry, "s", changes, data);
  else compact(file, data);
}
function ack(file, changes) {
  const entry = readEntry(file);
  const data = applyAck(entry.data, changes);
  if (!data) return;
  if (entry.baseBytes >= WAL_THRESHOLD && entry.gen && Object.keys(data).length > 0) {
    appendWal(file, entry, "a", changes, data);
  } else {
    compact(file, data);
  }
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
